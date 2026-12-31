#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use kiseki_common::ids::{NodeId, OrgId};
use openraft::storage::{RaftSnapshotBuilder as _, RaftStateMachine as _};

use super::super::commands::ControlCommand;
use super::super::merges::tests::{
    create, key, mapped, reserved, sid, split, unchanged, with_nodes,
};
use super::super::state_machine::ShardOwner;
use super::super::store::ApplyHook;
use super::*;

fn left(gave_to: &[u128]) -> ClosedShard {
    ClosedShard {
        tenant: OrgId(uuid::Uuid::from_u128(7)),
        gave_to: gave_to.iter().copied().map(sid).collect(),
    }
}

fn close(shard: u128, gave_to: &[u128]) -> ControlCommand {
    ControlCommand::CloseMerged {
        shard_id: sid(shard),
        left: left(gave_to),
    }
}

/// Only what was merged is closed, once, and with what it was merged into.
#[test]
fn a_merged_shard_is_closed_once() {
    let mut sm = mapped();
    unchanged(&mut sm, &close(10, &[11]));
    let merge = reserved(&mut sm, 10, 11);
    unchanged(&mut sm, &close(10, &[11]));
    sm.apply_outcome(&merge.record());
    unchanged(&mut sm, &close(10, &[11, 12]));
    unchanged(&mut sm, &close(10, &[]));
    sm.shard_disks.entry(sid(10).0).or_default();

    let closes = close(10, &[30, 11]);
    assert_eq!(sm.apply_outcome(&closes), (ControlResponse::Applied, true));
    assert_eq!(sm.apply_outcome(&closes), (ControlResponse::Applied, false));
    assert!(sm.merged_shards.is_empty() && sm.shard_disks.is_empty());
    assert_eq!(sm.closed_shards[&sid(10).0].left, left(&[30, 11]));
}

/// What was said of it stays true: where its keys are, and that its id is taken.
#[test]
fn what_is_known_of_a_closed_shard_stays() {
    let mut sm = mapped();
    let merge = reserved(&mut sm, 10, 11);
    sm.apply_outcome(&merge.record());
    sm.apply_outcome(&close(10, &[11]));
    assert_eq!(sm.owner_of(sid(10)), ShardOwner::Merged(sid(11)));
    // A leader that did not hear of the first answer asks again.
    let again = sm.apply_outcome(&merge.record());
    assert_eq!(again, (ControlResponse::Applied, false));
    unchanged(&mut sm, &split(12, 10, key(0x50))[0]);
}

#[derive(Default)]
struct Calls(Mutex<Vec<String>>);

impl ApplyHook for Calls {
    fn on_create_namespace(&self, _: &str, _: OrgId, shard: ShardId, _: NodeId) {
        let call = format!("create {}", shard.0.as_u128());
        self.0.lock().unwrap().push(call);
    }
    fn on_prepare_split(&self, parent: ShardId, new: ShardId) {
        let call = format!("{} of {}", new.0.as_u128(), parent.0.as_u128());
        self.0.lock().unwrap().push(call);
    }
    fn on_close_merged(&self, shard: ShardId, left: &ClosedShard) {
        let into = left.counts_in().unwrap().0.as_u128();
        let call = format!("close {} into {into}", shard.0.as_u128());
        self.0.lock().unwrap().push(call);
    }
}

/// A node that takes a snapshot hears of a closed shard first, and never opens it, not even for
/// one that was split from it.
#[tokio::test]
async fn a_snapshot_closes_what_is_closed_and_does_not_open_it() {
    let mut leader = ControlStateMachine::new();
    with_nodes(&mut *leader.inner.write().await, 1);
    let [prepare, record] = split(10, 9, key(0x10));
    for cmd in [create("ns", &[10, 11, 12]), prepare, record] {
        leader.apply_for_tests(&cmd).await;
    }
    // 9 came from 10, and takes it back.
    let merge = reserved(&mut *leader.inner.write().await, 10, 9);
    leader.apply_for_tests(&merge.record()).await;
    let before = leader.build_snapshot().await.unwrap();
    let before = String::from_utf8(before.snapshot.into_inner()).unwrap();
    assert!(!before.contains("closed_shards"), "for nodes before this");
    leader.apply_for_tests(&close(10, &[9])).await;
    let snap = leader.build_snapshot().await.unwrap();

    let hook = Arc::new(Calls::default());
    let mut follower = ControlStateMachine::with_apply_hook(hook.clone());
    let installed = follower.install_snapshot(&snap.meta, snap.snapshot);
    installed.await.unwrap();
    let mut calls = hook.0.lock().unwrap().clone();
    assert_eq!(calls.remove(0), "close 10 into 9");
    assert_eq!(calls.pop().as_deref(), Some("9 of 10"));
    calls.sort();
    assert_eq!(calls, ["create 11", "create 12"]);
    assert_eq!(follower.closed_shards().await, [sid(10).0].into());
    assert_eq!(follower.merged_shards().await, []);
    assert_eq!(follower.merged_into(sid(9)).await, []);
    let mut open = follower.shards_and_splits().await.0;
    open.sort_by_key(|s| s.0);
    assert_eq!(open, [9, 11, 12].map(sid));
}
