//! Fills and checks a tenant's proposal for a key of its own (ADR-028, "As built", P3 to P5), for
//! the tenant's admin, who chooses the node.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_control::own_keys::{Opened, OwnKeyAtNode, OwnKeySeen, SeenConfig};
use kiseki_crypto::keys::LockedSecret32;
use kiseki_gateway::tenant_key_cache::{clamp_ttl, MIN_TTL_OWN_KEY};
use kiseki_keymanager::keyserver_client::{fill_own_key, own_key, KeyserverClientConfig};
use kiseki_keymanager::own_key::{Adopted, Config, Share};
use kiseki_proto::v1 as pb;
use tonic::Status;
use uuid::Uuid;

use super::known::{CannotTell, Known, Records, When};
use super::{check_of, Failure, OwnKeys, Vault, IN_ALL};
use crate::cluster_control::current::MAX_AGE;

/// A new leader of the control plane may have another time than the one that recorded a share.
const CLOCKS_DIFFER: Duration = Duration::from_secs(5);

/// This node's part in it.
pub struct Filling {
    /// Asks providers.
    pub vault: Arc<Vault>,
    /// How this node fares with them.
    pub keys: Arc<OwnKeys>,
    /// The keyservers.
    pub group: Arc<dyn KeyGroup>,
    /// Which shares were recorded.
    pub known: Arc<dyn Known>,
    /// Records one. `None`: a server of one node has nowhere to.
    pub records: Option<Arc<dyn Records>>,
    /// For so long a node may work with the keys that it has.
    pub ttl: Duration,
    /// The name in this node's certificate.
    pub me: String,
}

/// What the tenant's admin is told. Whether a role or a key is not there or belongs to somebody
/// else is the provider's to say.
fn told(why: Failure) -> String {
    match why {
        Failure::Status(500..) => "the provider cannot answer now".into(),
        Failure::Status(_) => "the provider refused; its audit log says why".into(),
        other => other.to_string(),
    }
}

fn refused(why: Failure) -> Status {
    Status::failed_precondition(told(why))
}

/// # Errors
/// What `question` ends with, or that it took too long.
async fn within<T>(question: impl Future<Output = Result<T, Failure>>) -> Result<T, Status> {
    let answer = tokio::time::timeout(IN_ALL, question).await;
    let answer = answer.unwrap_or(Err(Failure::NoAnswer("it took too long")));
    answer.map_err(refused)
}

/// The configuration of the proposal `id`, if it is the one that the admin means. Who runs a
/// keyserver could put another one there, and would have the share.
fn meant(
    there: &pb::GetOwnKeyResponse,
    id: Uuid,
    digest: &[u8; 32],
) -> Result<(pb::OwnKeyProposal, Config), Status> {
    let proposal = there.proposal.clone();
    let proposal = proposal.filter(|p| p.id == id.as_bytes());
    let proposal =
        proposal.ok_or_else(|| Status::failed_precondition("there is no such proposal"))?;
    let config = Config::from(proposal.config.clone().unwrap_or_default());
    config.check().map_err(Status::failed_precondition)?;
    if config.digest() != *digest {
        return Err(Status::failed_precondition(
            "the key group has another configuration under this id",
        ));
    }
    Ok((proposal, config))
}

/// What tells the share that is in `proposal`.
fn check_in(proposal: &pb::OwnKeyProposal) -> Result<[u8; 32], Status> {
    let check = proposal.check.as_slice().try_into();
    check.map_err(|_| Status::failed_precondition("no node has filled the proposal"))
}

/// What the keyservers have of it.
#[async_trait::async_trait]
pub trait KeyGroup: Send + Sync {
    /// The proposal of `tenant`, and what was adopted.
    async fn there(&self, tenant: OrgId) -> Result<pb::GetOwnKeyResponse, Status>;

    /// Add a wrapped share to a proposal.
    async fn fill(&self, filled: pb::FillOwnKeyRequest) -> Result<(), Status>;
}

#[async_trait::async_trait]
impl KeyGroup for KeyserverClientConfig {
    async fn there(&self, tenant: OrgId) -> Result<pb::GetOwnKeyResponse, Status> {
        own_key(self, tenant).await
    }

    async fn fill(&self, filled: pb::FillOwnKeyRequest) -> Result<(), Status> {
        fill_own_key(self, filled).await
    }
}

impl Filling {
    /// The share that the tenant's keys come from, or a new one if there are none yet.
    async fn share(
        &self,
        tenant: OrgId,
        there: &pb::GetOwnKeyResponse,
    ) -> Result<LockedSecret32, Status> {
        if !there.has_keys {
            let share = kiseki_crypto::object_key::ObjectSecret::random();
            let share = share.map_err(|_| refused(Failure::Derivation))?;
            return Ok(LockedSecret32::new(*share.as_bytes()));
        }
        // Who runs a keyserver could say that a share of its own is in force, and would have the
        // tenant's for good.
        let known = self.known.shares(tenant, When::Now).await;
        let known = known.map_err(|CannotTell| {
            Status::unavailable("this node cannot tell now which shares are recorded")
        })?;
        let is_known = |of: &Adopted| {
            let known = known.as_ref();
            known.is_none_or(|known| known.contains(&of.share.check))
        };
        // The last is in force. An earlier one helps if that one does not open any more.
        let all = there.adopted.iter().rev().cloned();
        let mut why = Status::failed_precondition(
            "no configuration that is in force has a share that was recorded",
        );
        for of in all.filter_map(Adopted::read).filter(is_known) {
            match within(self.vault.open(tenant, &of.config, &of.share)).await {
                Ok(share) => return Ok(share),
                Err(not) => why = not,
            }
        }
        Err(Status::failed_precondition(format!(
            "the tenant's share opens with no configuration that there is: {}",
            why.message()
        )))
    }

    fn opened(&self, check: [u8; 32]) -> Opened {
        Opened {
            node: self.me.clone(),
            check,
        }
    }

    fn permitted(&self, config: &Config) -> Result<(), Status> {
        let permits = self.vault.permits(config);
        permits
            .then_some(())
            .ok_or_else(|| refused(Failure::NotPermitted))
    }
}

#[async_trait::async_trait]
impl OwnKeyAtNode for Filling {
    async fn fill(
        &self,
        tenant: OrgId,
        id: Uuid,
        digest: [u8; 32],
        secret: [u8; 32],
    ) -> Result<Opened, Status> {
        let there = self.group.there(tenant).await?;
        let (_, config) = meant(&there, id, &digest)?;
        self.permitted(&config)?;
        let share = self.share(tenant, &there).await?;
        let wrapped = within(self.vault.wrap(tenant, &config, share.as_bytes())).await?;
        let share = Share {
            check: check_of(tenant, share.as_bytes()).map_err(refused)?,
            wrapped,
        };
        within(self.vault.open(tenant, &config, &share)).await?;
        within(self.vault.is_bound(tenant, &config, &share)).await?;
        let request = pb::FillOwnKeyRequest {
            tenant_id: Some(pb::OrgId {
                value: tenant.0.to_string(),
            }),
            id: id.as_bytes().to_vec(),
            secret: secret.to_vec(),
            wrapped_share: share.wrapped,
            check: share.check.to_vec(),
        };
        self.group.fill(request).await?;
        Ok(self.opened(share.check))
    }

    async fn check(&self, tenant: OrgId, id: Uuid, digest: [u8; 32]) -> Result<Opened, Status> {
        let there = self.group.there(tenant).await?;
        let (proposal, config) = meant(&there, id, &digest)?;
        self.permitted(&config)?;
        let check = check_in(&proposal)?;
        let share = Share {
            wrapped: proposal.wrapped_share,
            check,
        };
        within(self.vault.open(tenant, &config, &share)).await?;
        Ok(self.opened(check))
    }

    async fn records(&self) -> Result<(), Status> {
        match &self.records {
            Some(records) => records.ready().await,
            None => Ok(()),
        }
    }

    async fn record(
        &self,
        tenant: OrgId,
        id: Uuid,
        digest: [u8; 32],
        check: [u8; 32],
    ) -> Result<Duration, Status> {
        let Some(records) = &self.records else {
            return Ok(Duration::ZERO);
        };
        // No node takes Internal keys for the tenant from then on, so it has to be meant.
        let there = self.group.there(tenant).await?;
        let (proposal, _) = meant(&there, id, &digest)?;
        if check_in(&proposal)? != check {
            return Err(Status::failed_precondition(
                "the proposal has another share than the one that was opened",
            ));
        }
        // A node goes by a copy of the control plane that is as old as this, and after that by the
        // keys that it has got so.
        let settles = MAX_AGE + clamp_ttl(self.ttl).max(MIN_TTL_OWN_KEY) + CLOCKS_DIFFER;
        let since = records.record(tenant, check).await?;
        Ok(settles.saturating_sub(since))
    }

    async fn seen(&self, tenant: OrgId) -> Result<OwnKeySeen, Status> {
        let there = self.group.there(tenant).await?;
        let read = there.adopted.iter().cloned().filter_map(Adopted::read);
        Ok(OwnKeySeen {
            node: self.me.clone(),
            marked: there.marked,
            has_keys: there.has_keys,
            adopted: read
                .map(|of| SeenConfig {
                    id: of.id,
                    since_ms: of.since_ms,
                    address: of.config.address,
                    key: of.config.key,
                })
                .collect(),
            last: self.keys.last(tenant).map(|ended| {
                let how = ended.how.map_err(told);
                (ended.config, ended.at_ms, how)
            }),
        })
    }
}
