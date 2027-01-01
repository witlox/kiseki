//! Storage-node client for `kiseki-keyserver` (GH #109, ADR-007
//! amendment 2026-12-16).
//!
//! A storage node presents its `fabric` certificate and fetches the
//! current system master key. The connection is mTLS, and the client
//! requires the **server** certificate to carry the `keyserver` role, so
//! a node never accepts a key from anything else that answers at a
//! keyserver's address (a key it did not get from the key group would
//! seal data no other node can open).
//!
//! TLS is done in a custom connector (tonic's own `ClientTlsConfig`
//! cannot add a role check), the same shape as `kiseki-client`'s native
//! transport: tonic dials `http://`, the connector does the handshake.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt as _};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_proto::v1::key_manager_service_client::KeyManagerServiceClient;
use kiseki_proto::v1::{
    CurrentEpochRequest, FetchMasterKeyRequest, ReportRetirementRequest, SystemKeyRetirement,
};
use kiseki_transport::config::TlsConfig;
use kiseki_transport::roles::ROLE_KEYSERVER;
use rustls::pki_types::ServerName;
use tonic::transport::{Channel, Endpoint};
use zeroize::Zeroize;

/// How long a call waits for its answer, unless the caller says otherwise.
pub(crate) const CALL_LIMIT: Duration = Duration::from_secs(10);

/// Where the keyservers are and how this node authenticates to them.
#[derive(Debug, Clone)]
pub struct KeyserverClientConfig {
    /// `host:port` of each keyserver's `KeyManagerService`.
    pub addrs: Vec<String>,
    /// Cluster CA PEM.
    pub ca_path: PathBuf,
    /// This node's certificate PEM (must carry the `fabric` role).
    pub cert_path: PathBuf,
    /// This node's private key PEM.
    pub key_path: PathBuf,
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))
}

pub(crate) fn server_name(addr: &str) -> Result<ServerName<'static>, String> {
    let host = addr
        .rsplit_once(':')
        .map_or(addr, |(h, _)| h)
        .trim_start_matches('[')
        .trim_end_matches(']');
    ServerName::try_from(host.to_owned()).map_err(|e| format!("address {addr}: {e}"))
}

/// An mTLS channel to one keyserver that refuses any server certificate
/// without the `keyserver` role.
///
/// # Errors
/// TLS material unreadable, or the connection or handshake failed.
pub async fn connect(
    cfg: &KeyserverClientConfig,
    addr: &str,
) -> Result<KeyManagerServiceClient<Channel>, String> {
    Ok(KeyManagerServiceClient::new(channel(cfg, addr).await?))
}

async fn channel(cfg: &KeyserverClientConfig, addr: &str) -> Result<Channel, String> {
    channel_waiting(cfg, addr, CALL_LIMIT).await
}

/// As [`connect`], for either of a keyserver's services, each call waiting
/// up to `limit` for its answer. An operator's change waits for two audit
/// records and the change itself.
///
/// # Errors
/// As [`connect`].
pub async fn channel_waiting(
    cfg: &KeyserverClientConfig,
    addr: &str,
    limit: Duration,
) -> Result<Channel, String> {
    mtls_channel(cfg, addr, ROLE_KEYSERVER, limit)
        .await
        .map_err(|e| format!("keyserver {e}"))
}

/// An mTLS channel to `addr`, whose certificate must carry `server_role`.
/// The PEM files are read on every call, so a renewed certificate is used.
///
/// # Errors
/// As [`connect`].
pub async fn mtls_channel(
    cfg: &KeyserverClientConfig,
    addr: &str,
    server_role: &'static str,
    limit: Duration,
) -> Result<Channel, String> {
    let (channel, _) = mtls_channel_to(cfg, addr, server_role, limit).await?;
    Ok(channel)
}

/// As [`mtls_channel`], with the certificate (DER) that the server showed.
///
/// # Errors
/// As [`connect`].
pub async fn mtls_channel_to(
    cfg: &KeyserverClientConfig,
    addr: &str,
    server_role: &'static str,
    limit: Duration,
) -> Result<(Channel, Vec<u8>), String> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let (ca, cert, key) = (
        read(&cfg.ca_path)?,
        read(&cfg.cert_path)?,
        read(&cfg.key_path)?,
    );
    let mut tls = TlsConfig::client_config_requiring_server_role(&ca, &cert, &key, server_role)
        .map_err(|e| e.to_string())?;
    tls.alpn_protocols = vec![b"h2".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
    let name = server_name(addr)?;
    let target = addr.to_owned();
    let shown = Arc::new(std::sync::OnceLock::new());
    let told = Arc::clone(&shown);
    let channel = Endpoint::from_shared(format!("http://{addr}"))
        .map_err(|e| e.to_string())?
        .connect_timeout(Duration::from_secs(3))
        .timeout(limit)
        .connect_with_connector(tower::service_fn(move |_uri| {
            let (connector, name, target) = (connector.clone(), name.clone(), target.clone());
            let told = Arc::clone(&told);
            async move {
                let tcp = tokio::net::TcpStream::connect(&target).await?;
                let tls = connector.connect(name, tcp).await?;
                let certs = tls.get_ref().1.peer_certificates();
                if let Some(leaf) = certs.and_then(|certs| certs.first()) {
                    let _ = told.set(leaf.to_vec());
                }
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
            }
        }))
        .await
        .map_err(|e| format!("{addr}: {e}"))?;
    let leaf = shown.get().cloned();
    let leaf = leaf.ok_or_else(|| format!("{addr}: no certificate"))?;
    Ok((channel, leaf))
}

/// Fetch the group's current master key from the first keyserver in
/// `cfg.addrs` that answers.
///
/// # Errors
/// No keyserver answered, or one answered without usable key material;
/// the error names every attempt.
pub async fn fetch_current_master_key(
    cfg: &KeyserverClientConfig,
) -> Result<SystemMasterKey, String> {
    let mut errors = Vec::new();
    for addr in &cfg.addrs {
        match fetch_from(cfg, addr).await {
            Ok(k) => return Ok(k),
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() {
        errors.push("no keyserver address configured".into());
    }
    Err(errors.join("; "))
}

async fn fetch_from(cfg: &KeyserverClientConfig, addr: &str) -> Result<SystemMasterKey, String> {
    let mut client = connect(cfg, addr).await?;
    let epoch = client
        .current_epoch(CurrentEpochRequest {})
        .await
        .map_err(|s| format!("keyserver {addr}: CurrentEpoch: {}", s.message()))?
        .into_inner()
        .current
        .ok_or_else(|| format!("keyserver {addr}: no current epoch"))?;
    let mut resp = client
        .fetch_master_key(FetchMasterKeyRequest { epoch: Some(epoch) })
        .await
        .map_err(|s| format!("keyserver {addr}: FetchMasterKey: {}", s.message()))?
        .into_inner();
    let result = <[u8; 32]>::try_from(resp.key_material.as_slice())
        .map(|m| SystemMasterKey::new(m, KeyEpoch(epoch.value)))
        .map_err(|_| {
            format!(
                "keyserver {addr}: key material is {} bytes, not 32",
                resp.key_material.len()
            )
        });
    resp.key_material.zeroize();
    result
}

/// The key group's epochs and the master keys this node lacks (GH #358).
#[derive(Debug)]
pub struct MasterKeyEpochs {
    /// The epoch new data is sealed under.
    pub current: KeyEpoch,
    /// Every epoch the group still retains, the current one included.
    pub retained: Vec<KeyEpoch>,
    /// The keys for retained epochs not in the caller's `have` list.
    pub fetched: Vec<SystemMasterKey>,
    /// D26c-ii: the key group's deployment profile; empty if the
    /// keyserver did not report one.
    pub profile: String,
    /// Which key each epoch has at the group
    /// (`kiseki_crypto::hkdf::master_key_check`, `I-K6`); empty if the
    /// keyserver did not say.
    pub checks: Vec<(KeyEpoch, Vec<u8>)>,
    /// The epoch up to which all are being retired (ADR-003 Rev 3), and by
    /// which request.
    pub retiring: Option<Retiring>,
    /// All that the group says of that request.
    pub retirement: Option<SystemKeyRetirement>,
}

/// What the key group says of a [`crate::retirement::Retirement`] to a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retiring {
    /// The request's id.
    pub id: uuid::Uuid,
    /// This epoch and all before it.
    pub up_to: KeyEpoch,
}

/// How long an answer waits for those of the other keyservers.
const OTHERS_LIMIT: Duration = Duration::from_secs(2);

/// Ask all keyservers for the current and retained epochs and for the keys of
/// those not in `have`, and take the newest answer whole, so that it is
/// consistent. A keyserver that lags answers from an older state (I-K6). One
/// answer is enough; the others have [`OTHERS_LIMIT`] from then on.
///
/// # Errors
/// No keyserver answered completely; the error names every attempt.
pub async fn fetch_master_key_epochs(
    cfg: &KeyserverClientConfig,
    have: &[KeyEpoch],
) -> Result<MasterKeyEpochs, String> {
    let asked = cfg.addrs.iter().map(|addr| epochs_from(cfg, addr, have));
    let mut asked: FuturesUnordered<_> = asked.collect();
    let mut errors = Vec::new();
    let mut newest: Option<MasterKeyEpochs> = None;
    let others = tokio::time::sleep(CALL_LIMIT * 4);
    tokio::pin!(others);
    loop {
        let answer = tokio::select! {
            answer = asked.next() => answer,
            () = &mut others => None,
        };
        match answer {
            Some(Ok(k)) => {
                if newest.is_none() {
                    others
                        .as_mut()
                        .reset(tokio::time::Instant::now() + OTHERS_LIMIT);
                }
                if newest.as_ref().is_none_or(|n| k.current.0 > n.current.0) {
                    newest = Some(k);
                }
            }
            Some(Err(e)) => errors.push(e),
            None => break,
        }
    }
    if errors.is_empty() {
        errors.push("no keyserver address configured, or none answered in time".into());
    }
    newest.ok_or_else(|| {
        format!(
            "{} (a keyserver answers only while a majority of them is up)",
            errors.join("; ")
        )
    })
}

/// Tell the key group whether the storage nodes have nothing any more under the
/// epochs of the retirement `id`. Only its leader takes that.
///
/// # Errors
/// Nobody took it; the error names every attempt.
pub async fn report_retirement(
    cfg: &KeyserverClientConfig,
    id: uuid::Uuid,
    has_nothing: bool,
) -> Result<(), String> {
    let mut errors = Vec::new();
    for addr in &cfg.addrs {
        let request = ReportRetirementRequest {
            id: id.as_bytes().to_vec(),
            has_nothing,
        };
        let answer = match connect(cfg, addr).await {
            Ok(mut client) => client.report_retirement(request).await,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        match answer {
            Ok(_) => return Ok(()),
            Err(s) => errors.push(format!("keyserver {addr}: {}", s.message())),
        }
    }
    Err(errors.join("; "))
}

fn check_of(key: &SystemMasterKey) -> Result<[u8; 16], String> {
    kiseki_crypto::hkdf::master_key_check(key).map_err(|e| e.to_string())
}

async fn epochs_from(
    cfg: &KeyserverClientConfig,
    addr: &str,
    have: &[KeyEpoch],
) -> Result<MasterKeyEpochs, String> {
    let mut client = connect(cfg, addr).await?;
    let resp = client
        .current_epoch(CurrentEpochRequest {})
        .await
        .map_err(|s| format!("keyserver {addr}: CurrentEpoch: {}", s.message()))?
        .into_inner();
    let profile = resp.profile.clone();
    let retirement = resp.retirement.clone();
    let retiring = resp.retirement.as_ref().and_then(|r| {
        Some(Retiring {
            id: uuid::Uuid::from_slice(&r.id).ok()?,
            up_to: KeyEpoch(r.up_to),
        })
    });
    let checks = resp.checks.iter();
    let checks = checks.map(|c| (KeyEpoch(c.epoch), c.check.clone()));
    let checks: Vec<(KeyEpoch, Vec<u8>)> = checks.collect();
    let current = resp
        .current
        .ok_or_else(|| format!("keyserver {addr}: no current epoch"))?;
    let mut retained: Vec<KeyEpoch> = resp.retained.iter().map(|e| KeyEpoch(e.value)).collect();
    if !retained.iter().any(|e| e.0 == current.value) {
        retained.push(KeyEpoch(current.value));
    }
    retained.sort_by_key(|e| e.0);
    retained.dedup();
    let mut fetched = Vec::new();
    for epoch in retained.iter().filter(|e| !have.contains(e)) {
        let mut resp = client
            .fetch_master_key(FetchMasterKeyRequest {
                epoch: Some(kiseki_proto::v1::KeyEpoch { value: epoch.0 }),
            })
            .await
            .map_err(|s| {
                format!(
                    "keyserver {addr}: FetchMasterKey {}: {}",
                    epoch.0,
                    s.message()
                )
            })?
            .into_inner();
        let key = <[u8; 32]>::try_from(resp.key_material.as_slice())
            .map(|m| SystemMasterKey::new(m, *epoch))
            .map_err(|_| {
                format!(
                    "keyserver {addr}: epoch {} key material is {} bytes, not 32",
                    epoch.0,
                    resp.key_material.len()
                )
            });
        resp.key_material.zeroize();
        let key = key?;
        let check = check_of(&key)?;
        if checks.iter().any(|(e, c)| e == epoch && c[..] != check[..]) {
            return Err(format!(
                "keyserver {addr}: the key of epoch {} is not the one it named",
                epoch.0
            ));
        }
        fetched.push(key);
    }
    Ok(MasterKeyEpochs {
        current: KeyEpoch(current.value),
        retained,
        fetched,
        profile,
        checks,
        retiring,
        retirement,
    })
}

/// Ask the keyservers in turn until one leads the tenant key group.
async fn of_the_leader<T, Fut>(
    cfg: &KeyserverClientConfig,
    ask: impl Fn(
        kiseki_proto::v1::tenant_key_store_service_client::TenantKeyStoreServiceClient<
            tonic::transport::Channel,
        >,
    ) -> Fut,
) -> Result<T, tonic::Status>
where
    Fut: std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>,
{
    use kiseki_proto::v1::tenant_key_store_service_client::TenantKeyStoreServiceClient;
    let mut none = tonic::Status::unavailable("no keyserver answers");
    for addr in &cfg.addrs {
        let ch = match channel(cfg, addr).await {
            Ok(ch) => ch,
            Err(e) => {
                tracing::warn!(keyserver = %addr, error = %e, "own key: connect failed");
                continue;
            }
        };
        match ask(TenantKeyStoreServiceClient::new(ch)).await {
            Ok(answer) => return Ok(answer.into_inner()),
            Err(e) if e.code() == tonic::Code::Unavailable => none = e,
            Err(e) => return Err(e),
        }
    }
    Err(none)
}

/// What the key group has about a key of the tenant's own (ADR-028).
///
/// # Errors
/// As the group's leader answers; `UNAVAILABLE` if there is none.
pub async fn own_key(
    cfg: &KeyserverClientConfig,
    tenant: kiseki_common::ids::OrgId,
) -> Result<kiseki_proto::v1::GetOwnKeyResponse, tonic::Status> {
    let ask = kiseki_proto::v1::TenantKeysRequest {
        tenant_id: Some(kiseki_proto::v1::OrgId {
            value: tenant.0.to_string(),
        }),
    };
    let ask = &ask;
    of_the_leader(cfg, |mut c| async move { c.get_own_key(ask.clone()).await }).await
}

/// Give the key group a share that the tenant's provider has wrapped.
///
/// # Errors
/// As [`own_key`].
pub async fn fill_own_key(
    cfg: &KeyserverClientConfig,
    share: kiseki_proto::v1::FillOwnKeyRequest,
) -> Result<(), tonic::Status> {
    let share = &share;
    let done = of_the_leader(
        cfg,
        |mut c| async move { c.fill_own_key(share.clone()).await },
    );
    done.await.map(drop)
}

/// The keys in an answer, or the halves of them.
fn read_keys(
    tenant: kiseki_common::ids::OrgId,
    resp: kiseki_proto::v1::TenantKeysResponse,
) -> Result<crate::tenant_keys::TenantKeys, crate::KeyManagerError> {
    let (keks, root, own) = match resp.own {
        None => (resp.keks, resp.wrapped_root, None),
        Some(mut halves) => {
            let own = halves.in_force.take();
            let own = own.and_then(crate::own_key::Adopted::read);
            // A half that is taken for a key would be used as one.
            if own.is_none() || !resp.keks.is_empty() || !resp.wrapped_root.is_empty() {
                tracing::error!(tenant = %tenant.0, "tenant keys: an answer that is neither whole keys nor halves");
                return Err(crate::KeyManagerError::Unavailable);
            }
            (halves.keks, halves.wrapped_root, own)
        }
    };
    let keks = keks.into_iter().map(|k| (k.epoch, k.key_material));
    let keks: Vec<(u64, Vec<u8>)> = keks.collect();
    crate::tenant_keys::TenantKeys::from_parts(tenant, keks, root, own)
}

/// A tenant's Internal-mode keys (GH #332), created on first use, from
/// the first keyserver that answers. Writes go to the tenant key group's
/// leader, so a follower's `UNAVAILABLE` moves on to the next address.
///
/// # Errors
/// `TenantShredded` as soon as any keyserver says so (permanent);
/// otherwise `Unavailable` once every keyserver failed. Each failure is
/// logged.
pub async fn ensure_tenant_keys(
    cfg: &KeyserverClientConfig,
    tenant: kiseki_common::ids::OrgId,
) -> Result<crate::tenant_keys::TenantKeys, crate::KeyManagerError> {
    use crate::KeyManagerError;
    use kiseki_proto::v1::tenant_key_store_service_client::TenantKeyStoreServiceClient;
    use kiseki_proto::v1::{OrgId as ProtoOrgId, TenantKeysRequest};

    for addr in &cfg.addrs {
        let ch = match channel(cfg, addr).await {
            Ok(ch) => ch,
            Err(e) => {
                tracing::warn!(keyserver = %addr, error = %e, "tenant keys: connect failed");
                continue;
            }
        };
        let req = TenantKeysRequest {
            tenant_id: Some(ProtoOrgId {
                value: tenant.0.to_string(),
            }),
        };
        match TenantKeyStoreServiceClient::new(ch)
            .ensure_tenant_keys(req)
            .await
        {
            Ok(resp) => {
                return read_keys(tenant, resp.into_inner());
            }
            Err(s) if s.code() == tonic::Code::FailedPrecondition => {
                return Err(KeyManagerError::TenantShredded);
            }
            Err(s) => {
                tracing::warn!(keyserver = %addr, code = ?s.code(), error = %s.message(), "tenant keys: EnsureTenantKeys failed");
            }
        }
    }
    Err(KeyManagerError::Unavailable)
}

#[cfg(test)]
mod tests {
    use kiseki_common::ids::OrgId;
    use kiseki_proto::v1 as pb;

    use super::*;

    /// `I-K16`: halves come with the configuration that is in force, and nothing else does. An
    /// answer that leaves any of it out is taken for no keys, or a half would be used as one.
    #[test]
    fn halves_are_told_from_keys() {
        let keks = || {
            let kek = pb::TenantKek {
                epoch: 1,
                key_material: vec![1; 32],
            };
            vec![kek]
        };
        let in_force = || pb::OwnKeyInForce {
            id: vec![1; 16],
            config: Some(pb::OwnKeyConfig {
                address: "https://vault.example.org".into(),
                login: "cert".into(),
                role: "kiseki".into(),
                mount: "transit".into(),
                key: "share".into(),
                ..Default::default()
            }),
            wrapped_share: vec![2; 8],
            check: vec![3; 32],
            since_ms: 1,
        };
        let halves = |in_force| pb::OwnKeyHalves {
            keks: keks(),
            wrapped_root: vec![4; 60],
            in_force,
        };
        let read = |own, keks, root: &[u8]| {
            let wrapped_root = root.to_vec();
            let answer = pb::TenantKeysResponse {
                keks,
                wrapped_root,
                own,
            };
            read_keys(OrgId(uuid::Uuid::from_u128(7)), answer)
        };
        let whole = read(None, keks(), &[4; 60]).unwrap();
        assert!(whole.own().is_none());
        let half = read(Some(halves(Some(in_force()))), Vec::new(), &[]).unwrap();
        assert_eq!(half.own().unwrap().share.check, [3; 32]);

        let mut no_check = in_force();
        no_check.check.clear();
        for (own, keks, root) in [
            (halves(None), Vec::new(), &[][..]),
            (halves(Some(no_check)), Vec::new(), &[]),
            (halves(Some(in_force())), keks(), &[]),
            (halves(Some(in_force())), Vec::new(), &[4; 60]),
        ] {
            let refused = read(Some(own), keks, root);
            assert!(matches!(refused, Err(crate::KeyManagerError::Unavailable)));
        }
    }
}
