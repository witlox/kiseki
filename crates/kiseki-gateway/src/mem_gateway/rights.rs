//! What a change is judged by (ADR-059 D7): this node has to know every change
//! of rights, and every new object, that was acknowledged before the change
//! began, as far as it is about the name or a directory above it.

use std::collections::{BTreeSet, HashMap};

use futures::future::join_all;
use kiseki_common::ids::{NamespaceId, OrgId, SequenceNumber, ShardId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_log::error::LogError;
use kiseki_log::traits::LogOps;

use super::{gateway_read_retry_budget, same_tenant, unconfirmed_namespace, InMemoryGateway};
use crate::error::GatewayError;
use crate::ops::path_fits;

/// The name and those of the directories above it, whether somebody made them or
/// not. The namespace's root has no name.
fn names_down_to(name: &str) -> impl Iterator<Item = &str> {
    let above = name.match_indices('/').map(|(at, _)| &name[..at]);
    above.filter(|dir| !dir.is_empty()).chain([name])
}

impl InMemoryGateway {
    /// Wait until this node has applied every change about `name`, and about the
    /// directories above it, that was acknowledged before this call (`I-Acc3`).
    /// The leader of each shard that has one of them says up to where that is, and
    /// refuses if it does not have it now. Then the control plane is asked and the
    /// names are routed anew.
    ///
    /// No operation calls it yet: the step that decides does (ADR-059, step 3e).
    ///
    /// # Errors
    /// `ServiceUnavailable` if that takes longer than a read may, or the
    /// tenant's key is missing, or this node does not know the namespace as one of
    /// the tenant's. Then nobody can say what the change may do. `NameTooLong`:
    /// there is nothing of that name.
    pub async fn await_rights_barrier(
        &self,
        tenant: OrgId,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<(), GatewayError> {
        path_fits(name)?;
        let Some(log) = self.compositions.log() else {
            return Ok(());
        };
        let deadline = std::time::Instant::now() + gateway_read_retry_budget();
        let ns = self.compositions.namespace(namespace_id);
        let ns = ns.filter(|ns| same_tenant(ns.tenant_id, tenant));
        let ns = ns.ok_or_else(|| unconfirmed_namespace(namespace_id))?;
        let key = self.tenant_name_key(tenant).await?;
        // All that the log says about a name later is in the shard of that name's
        // key: what is said about the file goes by the key of the name that it was
        // made with, and that is in the same shard (ADR-033 §3a).
        let mut left: BTreeSet<[u8; 32]> = names_down_to(name)
            .map(|name| key.token(namespace_id, name).0)
            .collect();
        loop {
            let mut ask: HashMap<ShardId, Vec<[u8; 32]>> = HashMap::new();
            for key in &left {
                let shard = self.write_shard(tenant, namespace_id, ns.shard_id, key)?;
                ask.entry(shard).or_default().push(*key);
            }
            let asked = ask.iter().map(|(shard, keys)| {
                let log = log.as_ref();
                async move {
                    (
                        keys,
                        self.await_rights_of(log, *shard, keys, deadline).await,
                    )
                }
            });
            for (keys, answer) in join_all(asked).await {
                if answer? {
                    left.retain(|key| !keys.contains(key));
                }
            }
            if left.is_empty() {
                return Ok(());
            }
            self.await_new_map(deadline).await?;
        }
    }

    /// One shard's part. `false`: it does not have one of the keys.
    async fn await_rights_of(
        &self,
        log: &(dyn LogOps + Send + Sync),
        shard: ShardId,
        keys: &[[u8; 32]],
        deadline: std::time::Instant,
    ) -> Result<bool, GatewayError> {
        let gone = std::sync::atomic::AtomicBool::new(false);
        let ask = || async {
            match log.rights_barrier(shard, keys).await {
                Err(LogError::KeyOutOfRange(_) | LogError::ShardNotFound(_)) => {
                    gone.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(SequenceNumber(0))
                }
                answer => answer,
            }
        };
        let what = "ADR-059: rights barrier";
        self.await_applied(shard, deadline, what, ask).await?;
        Ok(!gone.into_inner())
    }

    /// A shard was split or merged, and this node's map does not say so.
    async fn await_new_map(&self, deadline: std::time::Instant) -> Result<(), GatewayError> {
        let control = self
            .control_read
            .read()
            .lock_or_die("mem_gateway.control_read")
            .clone();
        if let Some(control) = control {
            self.confirm_control_now(control.as_ref(), deadline).await?;
        }
        // The map follows the log: the shard knows before the control plane does.
        self.pause_before_again(deadline).await
    }
}

#[cfg(test)]
mod tests {
    use super::names_down_to;

    #[test]
    fn a_name_has_the_directories_above_it() {
        let all = |name| names_down_to(name).collect::<Vec<_>>();
        assert_eq!(all("f"), ["f"]);
        assert_eq!(all("a/b/c"), ["a", "a/b", "a/b/c"]);
        // S3 takes such keys.
        assert_eq!(all("/a//b/"), ["/a", "/a/", "/a//b", "/a//b/"]);
    }
}
