//! Internal-mode tenant keys (GH #332).
//!
//! ADR-028 §6 (amended 2026-12-16) keeps Internal-mode tenant KEKs in a
//! Raft group of their own inside `kiseki-keyserver`, separate from the
//! system master keys: its own group id, log directory and at-rest
//! sealing key. ADR-044 rev 3 gives each tenant a **tenant root**, 32
//! CSPRNG bytes stored only wrapped under the tenant's KEK; the dedup key
//! and ADR-003 Rev 2's chunk-secret scope key derive from it.
//!
//! The root is generated once and never changes. KEK rotation adds a KEK
//! epoch and re-wraps the root (`I-K20`); earlier KEKs stay for objects
//! wrapped under them. Crypto-shred removes a tenant's KEKs and root and
//! leaves a tombstone, so the id cannot be re-created (`I-K5`), and erases
//! what they are sealed under on each member's disk (ADR-003, "Destroying
//! the key").

use std::collections::BTreeMap;

use kiseki_common::ids::OrgId;
use zeroize::Zeroizing;

use crate::error::KeyManagerError;
use crate::internal_provider::InternalProvider;
use crate::own_key::{Adopted, OwnKey, Step};
use crate::provider::TenantKmsProvider;
use crate::raft::openraft_store::GroupKind;
use crate::raft::types::KeyResponse;
use crate::raft::{KeyGroupStorage, KeyGroupTls, OpenRaftKeyStore};
use crate::raft_store::KeyCommand;

/// AAD binding a wrapped root to its tenant (`I-K17`).
#[must_use]
pub fn root_aad(tenant: OrgId) -> Vec<u8> {
    let mut aad = b"kiseki 2026-12-16 tenant-root v1/".to_vec();
    aad.extend_from_slice(tenant.0.as_bytes());
    aad
}

fn wrap_root(kek: &[u8; 32], tenant: OrgId, root: &[u8; 32]) -> Result<Vec<u8>, KeyManagerError> {
    InternalProvider::new(kek.to_vec())
        .wrap(root, &root_aad(tenant))
        .map_err(|_| KeyManagerError::KeyGenerationFailed)
}

/// A node fetches all KEKs of a tenant each time, and every member keeps them for good. A tenant's
/// admin may rotate, so this is what one tenant can cost the others. At one rotation a week it
/// lasts for 19 years.
const MOST_KEKS: u64 = 1000;

/// Its key opens the audit log's segments of every tenant, and no tenant could ask for it
/// to be destroyed.
fn not_the_cluster(tenant: OrgId) -> Result<(), KeyManagerError> {
    if tenant == OrgId::CLUSTER {
        let why = "the cluster's own key opens the audit log of all tenants";
        return Err(KeyManagerError::ShredRefused(why.to_owned()));
    }
    Ok(())
}

fn random32() -> Result<Zeroizing<[u8; 32]>, KeyManagerError> {
    let mut k = Zeroizing::new([0u8; 32]);
    aws_lc_rs::rand::fill(&mut *k).map_err(|_| KeyManagerError::KeyGenerationFailed)?;
    Ok(k)
}

/// One tenant's key material: every KEK epoch and the root wrapped under
/// the newest. Tenant key material (`I-K15`): hold it only under the
/// crypto-shred cache TTL.
pub struct TenantKeys {
    tenant: OrgId,
    /// Ascending by epoch; never empty.
    keks: Vec<(u64, Zeroizing<[u8; 32]>)>,
    wrapped_root: Vec<u8>,
    /// The tenant has a key of its own, and what is above is only half of each key
    /// (ADR-028, "As built", P1).
    own: Option<Adopted>,
}

impl std::fmt::Debug for TenantKeys {
    // I-K8: never print key material.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantKeys")
            .field("tenant", &self.tenant)
            .field("current_epoch", &self.current_epoch())
            .finish_non_exhaustive()
    }
}

impl TenantKeys {
    /// Assemble from delivered parts (the storage node's client).
    ///
    /// # Errors
    /// `TenantNotFound` if `keks` is empty or a KEK is not 32 bytes.
    pub fn from_parts(
        tenant: OrgId,
        keks: impl IntoIterator<Item = (u64, Vec<u8>)>,
        wrapped_root: Vec<u8>,
        own: Option<Adopted>,
    ) -> Result<Self, KeyManagerError> {
        let mut out = Vec::new();
        for (epoch, k) in keks {
            let k = Zeroizing::new(k);
            let arr: [u8; 32] = k
                .as_slice()
                .try_into()
                .map_err(|_| KeyManagerError::TenantNotFound)?;
            out.push((epoch, Zeroizing::new(arr)));
        }
        if out.is_empty() {
            return Err(KeyManagerError::TenantNotFound);
        }
        out.sort_by_key(|(e, _)| *e);
        Ok(Self {
            tenant,
            keks: out,
            wrapped_root,
            own,
        })
    }

    /// The tenant.
    #[must_use]
    pub fn tenant(&self) -> OrgId {
        self.tenant
    }

    /// What opens the other half of each key, if these are halves. Nothing may be
    /// sealed or opened with them then.
    #[must_use]
    pub fn own(&self) -> Option<&Adopted> {
        self.own.as_ref()
    }

    /// The newest KEK epoch.
    #[must_use]
    pub fn current_epoch(&self) -> u64 {
        self.keks.last().map_or(0, |(e, _)| *e)
    }

    /// The newest KEK.
    #[must_use]
    pub fn current_kek(&self) -> &[u8; 32] {
        // `keks` is never empty (constructors guarantee it).
        &self.keks[self.keks.len() - 1].1
    }

    /// The KEK of `epoch`, if retained.
    #[must_use]
    pub fn kek(&self, epoch: u64) -> Option<&[u8; 32]> {
        self.keks
            .iter()
            .find(|(e, _)| *e == epoch)
            .map(|(_, k)| &**k)
    }

    /// Every retained KEK epoch, ascending.
    pub fn keks(&self) -> impl Iterator<Item = (u64, &[u8; 32])> {
        self.keks.iter().map(|(e, k)| (*e, &**k))
    }

    /// The root, wrapped under the newest KEK.
    #[must_use]
    pub fn wrapped_root(&self) -> &[u8] {
        &self.wrapped_root
    }

    /// Unwrap the tenant root.
    ///
    /// # Errors
    /// `TenantNotFound` if the wrapped root does not open under the
    /// newest KEK for this tenant.
    pub fn unwrap_root(&self) -> Result<Zeroizing<[u8; 32]>, KeyManagerError> {
        let plain = Zeroizing::new(
            InternalProvider::new(self.current_kek().to_vec())
                .unwrap(&self.wrapped_root, &root_aad(self.tenant))
                .map_err(|_| KeyManagerError::TenantNotFound)?,
        );
        let arr: [u8; 32] = plain
            .as_slice()
            .try_into()
            .map_err(|_| KeyManagerError::TenantNotFound)?;
        Ok(Zeroizing::new(arr))
    }
}

/// One member of the tenant key group.
pub struct TenantKeyGroup {
    store: OpenRaftKeyStore,
}

impl TenantKeyGroup {
    /// Start this member. Arguments as [`OpenRaftKeyStore::new`]; with
    /// `registry`, a multi-member group registers on that shared Raft
    /// listener (the keyserver's, alongside the system group). Returns
    /// once the group has a leader.
    ///
    /// # Errors
    /// As [`OpenRaftKeyStore::new`].
    pub async fn start(
        node_id: u64,
        peers: &BTreeMap<u64, String>,
        storage: Option<KeyGroupStorage<'_>>,
        tls: Option<KeyGroupTls>,
        registry: Option<kiseki_raft::RegistryHandle>,
    ) -> Result<Self, KeyManagerError> {
        let store =
            OpenRaftKeyStore::start(GroupKind::Tenant, node_id, peers, storage, tls, registry)
                .await?;
        Ok(Self { store })
    }

    /// The tenant's keys as the group has committed them. Only this may
    /// answer another process: a member that lags or is cut off does not
    /// know that a tenant was shredded, and would hand its keys out past
    /// every bound of I-K15 and I-CC12.
    ///
    /// # Errors
    /// `TenantShredded`, `TenantNotFound`; `Unavailable` if this member
    /// does not lead or has no quorum.
    pub async fn committed(&self, tenant: OrgId) -> Result<TenantKeys, KeyManagerError> {
        // A shred is final, so this member's own word is enough for one.
        if self.store.state.lock().await.shredded.contains(&tenant.0) {
            return Err(KeyManagerError::TenantShredded);
        }
        self.confirm_leadership().await?;
        self.fetch(tenant).await
    }

    /// Every entry committed before this call is applied here once it
    /// returns `Ok`.
    async fn confirm_leadership(&self) -> Result<(), KeyManagerError> {
        const LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
        let read = self
            .store
            .raft
            .ensure_linearizable(openraft::ReadPolicy::ReadIndex);
        match tokio::time::timeout(LIMIT, read).await {
            Ok(Ok(_)) => Ok(()),
            _ => Err(KeyManagerError::Unavailable),
        }
    }

    /// This member's own view of a tenant's keys, which may lag the group:
    /// see [`Self::committed`].
    ///
    /// # Errors
    /// `TenantShredded` or `TenantNotFound`.
    pub async fn fetch(&self, tenant: OrgId) -> Result<TenantKeys, KeyManagerError> {
        let inner = self.store.state.lock().await;
        if inner.shredded.contains(&tenant.0) {
            return Err(KeyManagerError::TenantShredded);
        }
        let entry = inner
            .tenants
            .get(&tenant.0)
            .ok_or(KeyManagerError::TenantNotFound)?;
        // One without is of a tenant whose shred this member has read only in part yet.
        let keks = entry.keks.iter();
        let keks = keks.map(|(e, k)| Some((*e, Zeroizing::new(*k.as_ref()?.as_bytes()))));
        let keks = keks.collect::<Option<Vec<_>>>();
        let keks = keks.ok_or(KeyManagerError::TenantShredded)?;
        Ok(TenantKeys {
            tenant,
            keks,
            wrapped_root: entry.wrapped_root.clone(),
            own: (inner.own_keys.get(&tenant.0))
                .and_then(OwnKey::in_force)
                .cloned(),
        })
    }

    /// What the group has committed about a key of the tenant's own. `None`: it is not marked.
    /// Whether it has keys.
    ///
    /// # Errors
    /// `TenantShredded`; `Unavailable` if this member does not lead or has no quorum.
    pub async fn own_key(&self, tenant: OrgId) -> Result<(Option<OwnKey>, bool), KeyManagerError> {
        self.confirm_leadership().await?;
        let inner = self.store.state.lock().await;
        if inner.shredded.contains(&tenant.0) {
            return Err(KeyManagerError::TenantShredded);
        }
        let has_keys = inner.tenants.contains_key(&tenant.0);
        let own = inner.own_keys.get(&tenant.0).filter(|own| own.is_marked);
        Ok((own.cloned(), has_keys))
    }

    /// A step towards a key of the tenant's own (ADR-028, "As built").
    ///
    /// # Errors
    /// `OwnKeyRefused`, `TenantShredded`; `Unavailable` off the leader or without quorum.
    pub async fn take_step(&self, tenant: OrgId, step: Step) -> Result<(), KeyManagerError> {
        let taken = |answer| match answer {
            KeyResponse::Shredded => Err(KeyManagerError::TenantShredded),
            KeyResponse::OwnKeyRefused(why) => Err(KeyManagerError::OwnKeyRefused(why)),
            _ => Ok(()),
        };
        // The log only grows, so what changes nothing does not go into it: a tenant could fill
        // the disks of all with steps that are refused. It is judged again when it is applied.
        if !step.is_whole() {
            let why = "that is no wrapped share";
            return Err(KeyManagerError::OwnKeyRefused(why.into()));
        }
        self.confirm_leadership().await?;
        {
            let inner = self.store.state.lock().await;
            let now = inner.own_keys.get(&tenant.0).cloned().unwrap_or_default();
            match inner.after(tenant.0, &step) {
                Err(not) => return taken(not),
                Ok(own) if own == now => return Ok(()),
                Ok(_) => {}
            }
        }
        let step = KeyCommand::OwnKey {
            tenant: tenant.0,
            step,
        };
        let done = self.store.raft.client_write(step).await;
        taken(done.map_err(|_| KeyManagerError::Unavailable)?.data)
    }

    /// The tenant's keys, creating them if it has none: a fresh KEK
    /// (epoch 1) and a fresh root wrapped under it. Idempotent: the first
    /// committed create wins. Answered by the leader only.
    ///
    /// # Errors
    /// `TenantShredded`; `Unavailable` off the leader or without quorum.
    pub async fn ensure(&self, tenant: OrgId) -> Result<TenantKeys, KeyManagerError> {
        match self.committed(tenant).await {
            Err(KeyManagerError::TenantNotFound) => {}
            other => return other,
        }
        let kek = random32()?;
        let root = random32()?;
        let wrapped_root = wrap_root(&kek, tenant, &root)?;
        let resp = self
            .store
            .raft
            .client_write(KeyCommand::CreateTenant {
                tenant: tenant.0,
                kek: kek.to_vec(),
                wrapped_root,
            })
            .await
            .map_err(|_| KeyManagerError::Unavailable)?;
        match resp.data {
            KeyResponse::Shredded => return Err(KeyManagerError::TenantShredded),
            KeyResponse::OwnKeyAwaited => return Err(KeyManagerError::OwnKeyAwaited),
            _ => {}
        }
        self.fetch(tenant).await
    }

    /// The tenant's keys as the group has committed them, if they can be rotated.
    ///
    /// # Errors
    /// `RotationRefused` for the cluster's own tenant, and for one that has all the KEKs that it
    /// can have; otherwise as [`Self::committed`].
    pub async fn may_rotate(&self, tenant: OrgId) -> Result<TenantKeys, KeyManagerError> {
        if tenant == OrgId::CLUSTER {
            let why = "the key of the audit log is the cluster's own, and no tenant's";
            return Err(KeyManagerError::RotationRefused(why.to_owned()));
        }
        let keys = self.committed(tenant).await?;
        if keys.current_epoch() >= MOST_KEKS {
            return Err(KeyManagerError::RotationRefused(format!(
                "the tenant has {MOST_KEKS} keys, and cannot have more"
            )));
        }
        Ok(keys)
    }

    /// Rotate the tenant's KEK: a new current KEK, the root re-wrapped
    /// under it, earlier KEKs kept. Returns the new epoch.
    ///
    /// # Errors
    /// As [`Self::may_rotate`]; `RotationInProgress` when a concurrent
    /// rotation took the epoch.
    pub async fn rotate_kek(&self, tenant: OrgId) -> Result<u64, KeyManagerError> {
        let current = self.may_rotate(tenant).await?;
        let root = current.unwrap_root()?;
        let epoch = current.current_epoch() + 1;
        let kek = random32()?;
        let wrapped_root = wrap_root(&kek, tenant, &root)?;
        let resp = self
            .store
            .raft
            .client_write(KeyCommand::RotateTenantKek {
                tenant: tenant.0,
                epoch,
                kek: kek.to_vec(),
                wrapped_root,
            })
            .await
            .map_err(|_| KeyManagerError::Unavailable)?;
        match resp.data {
            KeyResponse::Shredded => Err(KeyManagerError::TenantShredded),
            // Lost a race to the same epoch, or the tenant went away:
            // the KEK proposed here was not installed (#373 item 4).
            KeyResponse::RotationRefused { current: 0 } => Err(KeyManagerError::TenantNotFound),
            KeyResponse::RotationRefused { .. } => Err(KeyManagerError::RotationInProgress),
            _ => Ok(epoch),
        }
    }

    /// Crypto-shred the tenant (`I-K5`). Irreversible.
    ///
    /// # Errors
    /// `ShredRefused` for the cluster's own tenant. `Unavailable` off the leader or without quorum.
    pub async fn shred(&self, tenant: OrgId) -> Result<(), KeyManagerError> {
        not_the_cluster(tenant)?;
        self.store
            .raft
            .client_write(KeyCommand::ShredTenant { tenant: tenant.0 })
            .await
            .map_err(|_| KeyManagerError::Unavailable)?;
        Ok(())
    }

    async fn break_glass(&self, cmd: KeyCommand) -> Result<KeyResponse, KeyManagerError> {
        let resp = self
            .store
            .raft
            .client_write(cmd)
            .await
            .map_err(|_| KeyManagerError::Unavailable)?;
        match resp.data {
            KeyResponse::Shredded => Err(KeyManagerError::TenantShredded),
            KeyResponse::ShredRefused(why) => Err(KeyManagerError::ShredRefused(why)),
            other => Ok(other),
        }
    }

    /// D26a: record a cluster admin's break-glass shred proposal; returns
    /// its id. `at_ms` is this leader's clock; `window_ms` is fixed for
    /// the request here.
    ///
    /// # Errors
    /// `ShredRefused` for a blank reason, `TenantShredded`, `Unavailable`.
    pub async fn propose_shred(
        &self,
        tenant: OrgId,
        reason: String,
        proposer: String,
        at_ms: u64,
        window_ms: u64,
        without_hold_check: bool,
    ) -> Result<u64, KeyManagerError> {
        not_the_cluster(tenant)?;
        let tenant = tenant.0;
        let proposal = if without_hold_check {
            KeyCommand::ProposeTenantShredUnchecked {
                tenant,
                reason,
                proposer,
                at_ms,
                window_ms,
            }
        } else {
            KeyCommand::ProposeTenantShred {
                tenant,
                reason,
                proposer,
                at_ms,
                window_ms,
            }
        };
        match self.break_glass(proposal).await? {
            KeyResponse::ShredProposed(id) => Ok(id),
            other => Err(KeyManagerError::ShredRefused(format!(
                "unexpected response {other}"
            ))),
        }
    }

    /// D26a: a second cluster admin approves request `id`.
    ///
    /// # Errors
    /// `ShredRefused` (unknown, closed, the proposer, already approved by
    /// another admin), `Unavailable`.
    pub async fn approve_shred(&self, id: u64, approver: String) -> Result<(), KeyManagerError> {
        self.break_glass(KeyCommand::ApproveTenantShred { id, approver })
            .await
            .map(|_| ())
    }

    /// D26a: the tenant `tenant` answers request `id`.
    ///
    /// # Errors
    /// `ShredRefused` (unknown, another tenant's, closed, answered
    /// otherwise), `Unavailable`.
    pub async fn respond_shred(
        &self,
        id: u64,
        tenant: OrgId,
        response: crate::break_glass::TenantResponse,
    ) -> Result<(), KeyManagerError> {
        self.break_glass(KeyCommand::RespondTenantShred {
            id,
            tenant: tenant.0,
            response,
        })
        .await
        .map(|_| ())
    }

    /// D26a: run request `id` if it may run at `at_ms`; returns whether the
    /// tenant acknowledged it (false: a force override).
    ///
    /// # Errors
    /// `ShredRefused` with the reason it may not run, `Unavailable`.
    pub async fn execute_shred(&self, id: u64, at_ms: u64) -> Result<bool, KeyManagerError> {
        match self
            .break_glass(KeyCommand::ExecuteTenantShred { id, at_ms })
            .await?
        {
            KeyResponse::ShredExecuted { acknowledged } => Ok(acknowledged),
            other => Err(KeyManagerError::ShredRefused(format!(
                "unexpected response {other}"
            ))),
        }
    }

    /// Break-glass request `id`, after a linearizable read: every request
    /// the group has committed is visible, on a leader elected a moment ago
    /// too.
    ///
    /// # Errors
    /// `ShredRefused` if there is none; `Unavailable` if this member does
    /// not lead or has no quorum.
    pub async fn committed_shred_request(
        &self,
        id: u64,
    ) -> Result<crate::break_glass::BreakGlassShred, KeyManagerError> {
        self.confirm_leadership().await?;
        self.shred_request(id)
            .await
            .ok_or_else(|| KeyManagerError::ShredRefused(format!("no shred request {id}")))
    }

    /// A break-glass request as this member has applied it.
    pub async fn shred_request(&self, id: u64) -> Option<crate::break_glass::BreakGlassShred> {
        self.store
            .state
            .lock()
            .await
            .shred_requests
            .get(&id)
            .cloned()
    }

    /// Whether this member currently leads the group.
    pub async fn is_leader(&self) -> bool {
        self.store.is_leader().await
    }

    /// This member as it would be if another led the group.
    #[cfg(test)]
    pub(crate) fn led_by_another(self) -> Self {
        Self {
            store: self.store.led_by_another(),
        }
    }

    /// As [`OpenRaftKeyStore::is_voter`].
    #[must_use]
    pub fn is_voter(&self) -> bool {
        self.store.is_voter()
    }

    /// As [`OpenRaftKeyStore::has_ended`].
    pub async fn has_ended(&self) -> String {
        self.store.has_ended().await
    }

    /// Stop this member.
    pub async fn shutdown(self) {
        self.store.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The log of this group is kept for ever, and each tenant's admin may ask for steps.
    #[tokio::test]
    async fn a_step_that_changes_nothing_is_no_entry() {
        let alone = BTreeMap::new();
        let g = TenantKeyGroup::start(1, &alone, None, None, None);
        let g = g.await.unwrap();
        let t = OrgId(uuid::Uuid::from_u128(7));
        let propose = |address: &str| Step::Propose {
            id: uuid::Uuid::from_u128(70),
            config: crate::own_key::Config {
                address: address.into(),
                login: "cert".into(),
                role: "kiseki".into(),
                mount: "transit".into(),
                key: "a".into(),
                ..Default::default()
            },
            secret_hash: [5; 32],
            at_ms: 1,
        };
        let entries = || async { g.store.state.lock().await.last_applied_log };
        let before = entries().await;
        assert!(g.take_step(t, propose("https://vault")).await.is_err());
        g.take_step(t, Step::Unmark).await.unwrap();
        assert_eq!(entries().await, before, "nobody marked it");

        g.take_step(t, Step::Mark { at_ms: 1 }).await.unwrap();
        let marked = entries().await;
        assert_ne!(marked, before);
        g.take_step(t, Step::Mark { at_ms: 2 }).await.unwrap();
        for _ in 0..3 {
            assert!(g.take_step(t, propose("http://vault")).await.is_err());
        }
        assert_eq!(entries().await, marked);
        g.take_step(t, propose("https://vault")).await.unwrap();
        assert_ne!(entries().await, marked);
        g.shutdown().await;
    }
}
