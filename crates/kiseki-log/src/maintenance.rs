//! Whether a node takes new writes, or the cluster or a shard is in maintenance (`I-O6`; ADR-025).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use kiseki_common::ids::{OrgId, ShardId};
use serde::{Deserialize, Serialize};

use crate::error::LogError;

/// What an admin has set.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InMaintenance {
    /// The whole cluster.
    pub all: bool,
    /// These shards.
    pub shards: BTreeSet<uuid::Uuid>,
}

impl InMaintenance {
    /// Whether nothing is.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.all && self.shards.is_empty()
    }

    /// Whether this shard is.
    #[must_use]
    pub fn has(&self, shard: ShardId) -> bool {
        self.all || self.shards.contains(&shard.0)
    }
}

type IsRecent = Box<dyn Fn() -> bool + Send + Sync>;

/// What is set, and what was taken under it and before. Changed together, so that whoever sees the
/// setting also sees what is still on its way.
#[derive(Debug, Default)]
struct Now {
    set: Arc<InMaintenance>,
    /// What was taken and is not in a log or a buffer yet, since `set` was changed last,
    open: Arc<AtomicUsize>,
    /// and before each change.
    before: Vec<Arc<AtomicUsize>>,
}

/// One for all shards of a node. The control plane has the setting, and this follows the node's
/// copy of it. It is asked where the node takes a write, before anything is fanned out, proposed or
/// forwarded. What was taken before goes into the log whatever it says.
#[derive(Default)]
pub struct Maintenance {
    now: parking_lot::RwLock<Now>,
    /// Whether the node's copy of the control plane was confirmed a short time ago.
    is_recent: OnceLock<IsRecent>,
}

/// Something that was taken. It is on its way for as long as this is there.
#[must_use]
#[derive(Debug)]
pub struct Taken(Arc<AtomicUsize>);

impl Drop for Taken {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Maintenance {
    /// What the control plane says, as this node has applied it.
    pub fn set(&self, set: InMaintenance) {
        let mut now = self.now.write();
        if *now.set == set {
            return;
        }
        now.set = Arc::new(set);
        let open = std::mem::take(&mut now.open);
        now.before.retain(is_open);
        now.before.push(open);
    }

    /// This node has a control plane, and `is_recent` tells whether its copy is. While it is not,
    /// no write is taken: this node may have missed what an admin has set.
    pub fn go_by(&self, is_recent: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.is_recent.set(Box::new(is_recent));
    }

    /// What is set, as far as this node knows.
    #[must_use]
    pub fn now(&self) -> Arc<InMaintenance> {
        Arc::clone(&self.now.read().set)
    }

    /// Whether this node refuses the new writes of every tenant into every shard: the whole cluster
    /// is in maintenance, or this node cannot tell.
    #[must_use]
    pub fn refuses_all(&self) -> bool {
        self.now().all || self.is_unsure()
    }

    fn is_unsure(&self) -> bool {
        self.is_recent.get().is_some_and(|recent| !recent())
    }

    /// Whether a new write of `tenant` into `shard` is refused.
    #[must_use]
    pub fn refuses(&self, shard: ShardId, tenant: OrgId) -> bool {
        self.refuses_into(tenant, || Some(shard))
    }

    fn refuses_into(&self, tenant: OrgId, shard: impl FnOnce() -> Option<ShardId>) -> bool {
        if tenant == OrgId::CLUSTER {
            return false;
        }
        let now = self.now();
        now.all
            || self.is_unsure()
            || (!now.shards.is_empty() && shard().is_some_and(|shard| now.has(shard)))
    }

    /// Take a new write.
    ///
    /// # Errors
    /// [`LogError::MaintenanceMode`]: it is refused.
    pub fn take(&self, shard: ShardId, tenant: OrgId) -> Result<Taken, LogError> {
        let taken = self.lets(tenant, || Some(shard));
        taken.ok_or(LogError::MaintenanceMode(shard))
    }

    /// Take something new of `tenant`, or `None`: it is refused. `shard` says where it goes, as far
    /// as that is known, and is asked only while a shard is in maintenance. The audit log's own is
    /// taken always.
    pub fn lets(&self, tenant: OrgId, shard: impl FnOnce() -> Option<ShardId>) -> Option<Taken> {
        // Counted first: whoever sets this and then finds none on its way has missed none.
        let taken = self.goes_on();
        (!self.refuses_into(tenant, shard)).then_some(taken)
    }

    /// The same for one that was taken before, and goes a step further now.
    pub fn goes_on(&self) -> Taken {
        // Counted before `set` can put these aside, or it could forget them.
        let now = self.now.read();
        now.open.fetch_add(1, Ordering::SeqCst);
        Taken(Arc::clone(&now.open))
    }

    /// What is set, and whether anything is still on its way that was taken before. While the whole
    /// cluster is in maintenance, whether anything is at all.
    #[must_use]
    pub fn stands(&self) -> (Arc<InMaintenance>, bool) {
        let now = self.now.read();
        let before = now.before.iter().any(is_open);
        let any = before || (now.set.all && is_open(&now.open));
        (Arc::clone(&now.set), any)
    }

    /// The second half of [`Self::stands`].
    #[must_use]
    pub fn is_any_on_its_way(&self) -> bool {
        self.stands().1
    }
}

fn is_open(taken: &Arc<AtomicUsize>) -> bool {
    taken.load(Ordering::SeqCst) > 0
}

impl std::fmt::Debug for Maintenance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut f = f.debug_struct("Maintenance");
        f.field("now", &self.now);
        f.finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    const TENANT: OrgId = OrgId(Uuid::from_u128(7));

    fn shard(n: u128) -> ShardId {
        ShardId(Uuid::from_u128(n))
    }

    fn of(all: bool, shards: &[u128]) -> InMaintenance {
        let shards = shards.iter().map(|n| Uuid::from_u128(*n)).collect();
        InMaintenance { all, shards }
    }

    /// W4: what was taken before it was set is waited for. What other shards take afterwards is not,
    /// or a busy cluster would never be done.
    #[test]
    fn what_was_taken_before_is_waited_for() {
        let mark = Maintenance::default();
        let before = mark.take(shard(1), TENANT).unwrap();
        assert!(!mark.is_any_on_its_way(), "nothing is set");
        mark.set(of(false, &[1]));
        assert!(mark.is_any_on_its_way());
        // Set again by a snapshot, it is no change.
        mark.set(of(false, &[1]));
        assert!(mark.take(shard(1), TENANT).is_err());
        let elsewhere = mark.take(shard(2), TENANT).unwrap();
        drop(before);
        assert!(!mark.is_any_on_its_way());
        // Now that one was before, and what a node stores that it had taken counts too.
        mark.set(of(true, &[1]));
        assert!(mark.is_any_on_its_way());
        drop(elsewhere);
        assert!(!mark.is_any_on_its_way());
        let stored = mark.goes_on();
        assert!(mark.is_any_on_its_way());
        drop(stored);
        assert!(!mark.is_any_on_its_way());
    }

    /// Whoever asks while it is being set either does not see the setting yet, or sees the write that
    /// was taken before.
    #[test]
    fn the_setting_is_not_seen_without_what_was_before() {
        for round in 0..2_000 {
            let mark = Maintenance::default();
            let before = mark.take(shard(1), TENANT).unwrap();
            let set = of(round % 2 == 0, &[1]);
            std::thread::scope(|scope| {
                scope.spawn(|| mark.set(set.clone()));
                loop {
                    let (now, any) = mark.stands();
                    if *now == set {
                        assert!(any, "round {round}");
                        break;
                    }
                }
            });
            drop(before);
        }
    }

    /// W2: a node that cannot tell takes nothing, and the audit log's own is always taken.
    #[test]
    fn a_node_that_cannot_tell_refuses() {
        let mark = Maintenance::default();
        let recent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tells = Arc::clone(&recent);
        mark.go_by(move || tells.load(Ordering::SeqCst));
        assert!(mark.refuses(shard(1), TENANT));
        assert!(mark.take(shard(1), OrgId::CLUSTER).is_ok());
        recent.store(true, Ordering::SeqCst);
        assert!(!mark.refuses(shard(1), TENANT));
        mark.set(of(true, &[]));
        assert!(mark.take(shard(1), TENANT).is_err());
        assert!(mark.take(shard(1), OrgId::CLUSTER).is_ok());
    }
}
