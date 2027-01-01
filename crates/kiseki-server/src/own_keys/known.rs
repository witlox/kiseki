//! Which shares the storage nodes know of (ADR-028, "As built", P3). The keyservers have one half
//! of a tenant's keys and say what the other is: without this they could name one that they know,
//! or keys that are not halves at all.

use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_keymanager::own_key::Adopted;
use tonic::Status;

use crate::cluster_control::commands::ControlCommand;
use crate::cluster_control::current::Current;
use crate::cluster_control::hold_registry::ControlRaftRegistry;

/// How recent the answer has to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    /// What this node has, whatever that is.
    AsItIs,
    /// Not older than a minute, as the rights that a request is judged by. Who records a share
    /// counts on it. This waits for nobody: the copy is confirmed all the time, and a start waits
    /// for that once for all tenants.
    Recent,
    /// All that is recorded by now.
    Now,
}

/// This node cannot tell now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CannotTell;

/// What the tenant's admin has recorded in the control plane.
#[async_trait::async_trait]
pub trait Known: Send + Sync {
    /// What tells the shares of `tenant`. `None`: a server of one node, which has no control plane
    /// to record them in.
    async fn shares(&self, tenant: OrgId, when: When) -> Result<Option<Vec<[u8; 32]>>, CannotTell>;
}

/// By this node's copy. `None`: a server of one node.
pub struct ByTheControlPlane(pub Option<Arc<Current>>);

#[async_trait::async_trait]
impl Known for ByTheControlPlane {
    async fn shares(&self, tenant: OrgId, when: When) -> Result<Option<Vec<[u8; 32]>>, CannotTell> {
        let Self(Some(copy)) = self else {
            return Ok(None);
        };
        match when {
            When::AsItIs => {}
            When::Recent if copy.is_recent() => {}
            When::Recent => return Err(CannotTell),
            When::Now => copy.confirm_now().await.map_err(|_| CannotTell)?,
        }
        let shares = copy.store().state().key_shares(tenant).await;
        Ok(Some(shares.into_iter().map(|(check, _)| check).collect()))
    }
}

/// Whether the keyserver may be believed that this is what there is of `tenant`: `own` is what it
/// says is in force, `None` that the tenant has Internal keys.
///
/// # Errors
/// It cannot be told now.
pub async fn may_be(
    known: &dyn Known,
    tenant: OrgId,
    own: Option<&Adopted>,
    when: When,
) -> Result<bool, CannotTell> {
    let Some(shares) = known.shares(tenant, when).await? else {
        return Ok(true);
    };
    let Some(own) = own else {
        return Ok(shares.is_empty());
    };
    if shares.contains(&own.share.check) {
        return Ok(true);
    }
    // It may have been recorded a moment ago.
    let now = known.shares(tenant, When::Now).await?;
    Ok(now.is_none_or(|shares| shares.contains(&own.share.check)))
}

/// Records what tells a share.
#[async_trait::async_trait]
pub trait Records: Send + Sync {
    /// Whether this node may: it leads the control plane.
    async fn ready(&self) -> Result<(), Status>;

    /// Every node takes the tenant's keys with this share, or one that was recorded before. For how
    /// long it has been so.
    async fn record(&self, tenant: OrgId, check: [u8; 32]) -> Result<Duration, Status>;
}

#[async_trait::async_trait]
impl Records for ControlRaftRegistry {
    async fn ready(&self) -> Result<(), Status> {
        self.leads().await
    }

    async fn record(&self, tenant_id: OrgId, check: [u8; 32]) -> Result<Duration, Status> {
        let at_ms = super::now_ms();
        let cmd = ControlCommand::RecordKeyShare {
            tenant_id,
            check,
            at_ms,
        };
        self.at_leader("RecordKeyShare", cmd).await?;
        // It may have been there already, as when an answer was lost.
        let shares = self.state().key_shares(tenant_id).await;
        let since = shares.iter().find(|(there, _)| *there == check);
        let since = since.map_or(at_ms, |(_, since)| *since);
        Ok(Duration::from_millis(super::now_ms().saturating_sub(since)))
    }
}

#[cfg(test)]
mod tests {
    use openraft::storage::RaftStateMachine as _;
    use openraft::RaftSnapshotBuilder as _;

    use super::*;
    use crate::cluster_control::access_keys::tests::{access_keys_from, OTHER, TENANT};
    use crate::cluster_control::ControlStateMachine;

    /// What was recorded stays, and each node has it: a share that goes missing would be a tenant
    /// without its data.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_recorded_stays() {
        let made = access_keys_from(Arc::default()).await;
        let (registry, store) = (made.registry, made.store);
        let known = ByTheControlPlane(Some(Current::unconfirmed(Arc::clone(&store))));
        let state = store.state();
        let snapshot = || async { state.clone().build_snapshot().await.unwrap() };
        // Until then a node of the version before can read the snapshots.
        let text = String::from_utf8(snapshot().await.snapshot.into_inner()).unwrap();
        assert!(!text.contains("key_shares"), "{text}");

        let long_ago = ControlCommand::RecordKeyShare {
            tenant_id: TENANT,
            check: [1; 32],
            at_ms: 1,
        };
        registry.at_leader("test", long_ago).await.unwrap();
        for (check, before) in [([1; 32], true), ([2; 32], false)] {
            let since = registry.record(TENANT, check).await.unwrap();
            assert_eq!(since > Duration::from_secs(3600), before, "{since:?}");
        }
        assert_eq!(
            known.shares(TENANT, When::Recent).await,
            Err(CannotTell),
            "the copy may lack it"
        );
        assert!(known.shares(TENANT, When::Now).await.is_ok());
        let both = Ok(Some(vec![[1; 32], [2; 32]]));
        assert_eq!(known.shares(TENANT, When::Recent).await, both);
        assert_eq!(known.shares(OTHER, When::Now).await, Ok(Some(Vec::new())));
        assert_eq!(
            ByTheControlPlane(None).shares(TENANT, When::Now).await,
            Ok(None)
        );

        let taken = snapshot().await;
        let mut other = ControlStateMachine::new();
        let installed = other.install_snapshot(&taken.meta, taken.snapshot).await;
        installed.unwrap();
        assert_eq!(
            other.key_shares(TENANT).await,
            state.key_shares(TENANT).await
        );

        for n in 3..=64 {
            registry.record(TENANT, [n; 32]).await.unwrap();
        }
        registry.record(TENANT, [65; 32]).await.unwrap_err();
        registry
            .record(TENANT, [1; 32])
            .await
            .expect("there already");
        registry.record(OTHER, [65; 32]).await.expect("it has none");
    }
}
