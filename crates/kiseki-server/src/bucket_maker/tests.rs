#![allow(clippy::unwrap_used)]

use std::sync::Mutex;

use kiseki_common::cluster_nodes::NodeAddresses;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_control::control_audit::{AuditPhase, ControlAuditRecorder};
use tonic::Code;

use super::*;
use crate::by_itself::room::Says;
use crate::by_itself::tests::There;
use crate::cluster_control::access_keys::tests::{access_keys_from, OTHER, TENANT};
use crate::cluster_control::current::Current;

/// What is on record, and what happens to the control plane once a request is.
#[derive(Default)]
struct Trail {
    seen: Mutex<Vec<(String, usize, AuditPhase)>>,
    meanwhile: Mutex<Option<(Arc<OpenRaftControlStore>, ControlCommand)>>,
    /// For so long each record is on its way.
    takes: Duration,
}

#[tonic::async_trait]
impl ControlAuditRecorder for Trail {
    async fn commit(
        &self,
        actor: &str,
        action: &ControlAuditAction,
        phase: &AuditPhase,
    ) -> Result<(), Status> {
        let ControlAuditAction::CreateNamespace { shards, tenant, .. } = action else {
            panic!("{action:?}");
        };
        assert_eq!(*tenant, TENANT);
        let one = (actor.to_owned(), *shards, phase.clone());
        self.seen.lock().unwrap().push(one);
        tokio::time::sleep(self.takes).await;
        let meanwhile = self.meanwhile.lock().unwrap().take();
        if let Some((control, cmd)) = meanwhile {
            control.submit(cmd).await.unwrap();
        }
        Ok(())
    }
}

struct Maker {
    by: BucketMaker,
    trail: Arc<Trail>,
    _there: There,
}

impl Maker {
    /// On a cluster of one node, with room.
    async fn new() -> Self {
        let there = There::new().await;
        let control = Arc::clone(&there.by.control);
        let keys = access_keys_from(Arc::default()).await.tenant_keys;
        let rights = KeptRights::new(
            Current::watch(Arc::clone(&control)),
            Arc::clone(&keys) as _,
            None,
        );
        let maker = BucketMaker {
            control,
            registry: Arc::clone(&there.by.registry),
            shards: Arc::clone(&there.by.store),
            raft_runtime: there.by.store.raft_runtime_handle(),
            keys,
            rights: Arc::new(rights),
            room: there.by.room.clone(),
            nodes: crate::cluster_nodes::numbered([1]),
            node_id: 1,
            wait: Duration::from_secs(30),
            silent: Arc::default(),
            making: Arc::default(),
            off: false,
            most: Most::default(),
        };
        Self {
            by: maker,
            trail: Arc::default(),
            _there: there,
        }
    }

    async fn bounds(self, min: u32, max: u32) -> Self {
        let bounds = Some(Bounds { min, max });
        self.by.set(TENANT, bounds).await.unwrap();
        self
    }

    async fn make(&self, name: &str, shards: u32) -> Result<Made, Status> {
        let asked = Asked {
            tenant: TENANT,
            name: name.to_owned(),
            shards,
            // Each has one action at a time.
            actor: format!("CN=alice-{name}"),
            recorder: Arc::clone(&self.trail) as _,
        };
        self.by.make(asked).await
    }

    async fn refused(&self, name: &str, shards: u32, code: Code, why: &str) {
        let refused = self.make(name, shards).await.unwrap_err();
        assert_eq!(refused.code(), code, "{refused}");
        assert!(refused.message().contains(why), "{refused}");
    }

    async fn submit(&self, cmd: ControlCommand) {
        let done = self.by.control.submit(cmd).await.unwrap();
        refused_by_control_plane("test", &done).unwrap();
    }

    async fn shards_of(&self, name: &str) -> Option<usize> {
        let id = namespace_from_bucket(name).0.to_string();
        let map = self.by.control.state().namespace(&id).await;
        map.map(|map| map.shards.len())
    }

    fn on_record(&self) -> usize {
        self.trail.seen.lock().unwrap().len()
    }
}

/// `I-L10`, `I-A7`.
#[tokio::test(flavor = "multi_thread")]
async fn a_bucket_begins_with_what_is_asked_for_within_the_bounds() {
    let mut there = Maker::new().await;
    assert_eq!(there.by.bounds(TENANT).await.unwrap(), None);
    let why = "a cluster admin sets them";
    there
        .refused("none", 1, Code::FailedPrecondition, why)
        .await;
    there = there.bounds(2, 4).await;
    let set = there.by.bounds(TENANT).await.unwrap();
    assert_eq!(set, Some(Bounds { min: 2, max: 4 }));
    assert_eq!(there.by.bounds(OTHER).await.unwrap(), None);
    there
        .refused("many", 5, Code::FailedPrecondition, "at most 4 shards")
        .await;
    assert_eq!(there.on_record(), 0, "nothing was to be made");

    for (name, asked, shards) in [("few", 1, 2), ("some", 3, 3)] {
        let made = there.make(name, asked).await.unwrap();
        let namespace = namespace_from_bucket(name);
        let want = Made {
            namespace,
            shards,
            without_leader: Vec::new(),
            merged_after_hours: Some(24),
        };
        assert_eq!(made, want);
        let state = there.by.control.state();
        let map = state.namespace(&namespace.0.to_string()).await.unwrap();
        assert_eq!((map.tenant_id, map.shards.len()), (TENANT, shards as usize));
        for shard in &map.shards {
            assert_eq!(shard.members, [NodeId(1)]);
            assert!(there.by.shards.is_shard_leader(shard.shard_id));
        }
        // The buckets of the tenant can be listed by name.
        assert!(state.namespace_made_by(namespace).await.is_some());
        let seen = std::mem::take(&mut *there.trail.seen.lock().unwrap());
        let of = |phase| (format!("CN=alice-{name}"), shards as usize, phase);
        assert_eq!(seen, [of(AuditPhase::Requested), of(AuditPhase::Applied)]);
    }
    there.by.off = true;
    let made = there.make("more", 2).await.unwrap();
    assert_eq!(made.merged_after_hours, None, "this node merges none");
    there.by.set(TENANT, None).await.unwrap();
    assert_eq!(there.by.bounds(TENANT).await.unwrap(), None);
    assert_eq!(there.shards_of("some").await, Some(3), "that stays");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_is_taken_or_is_none_gets_no_bucket() {
    let there = Maker::new().await.bounds(1, 4).await;
    for name in ["ab", "Trials", "a..b", "-ab"] {
        there.refused(name, 2, Code::InvalidArgument, "S3").await;
    }
    let first = "the name is not available";
    there
        .refused("default", 2, Code::AlreadyExists, first)
        .await;

    there.make("trials", 2).await.unwrap();
    let namespace = namespace_from_bucket("trials");
    for (below_pct, says) in [
        (None, "with 2 shards; they are merged as the cluster"),
        (Some(0), "with 2 shards; they are kept"),
        (Some(7), "with 2 shards; they are merged only below 7"),
    ] {
        let keep = ControlCommand::KeepShards {
            tenant_id: TENANT,
            namespace,
            below_pct,
        };
        there.submit(keep).await;
        there.refused("trials", 3, Code::AlreadyExists, says).await;
    }
    // Whose it is, and what it has, is nobody else's business.
    let others = ControlCommand::CreateNamespace {
        namespace_id: namespace_from_bucket("theirs").0.to_string(),
        tenant_id: OTHER,
        shards: Vec::new(),
        fidelity: NamespaceFidelity::default(),
    };
    there.submit(others).await;
    there.refused("theirs", 2, Code::AlreadyExists, first).await;
    assert_eq!(there.on_record(), 2, "of the one that was made");
}

/// The nodes were asked, and the request was put on record, before this happened.
#[tokio::test(flavor = "multi_thread")]
async fn what_changes_meanwhile_counts() {
    let there = Maker::new().await;
    let bounds = |min, max| ControlCommand::SetShardBounds {
        tenant_id: TENANT,
        bounds: Some(Bounds { min, max }),
    };
    let maintenance = |on| ControlCommand::SetMaintenance { shard_id: None, on };
    for (cmd, why) in [
        (bounds(1, 2), "at most 2 shards"),
        (bounds(4, 5), "changed meanwhile"),
        (maintenance(true), IN_MAINTENANCE),
    ] {
        there.submit(bounds(1, 8)).await;
        let control = Arc::clone(&there.by.control);
        *there.trail.meanwhile.lock().unwrap() = Some((control, cmd));
        there
            .refused("trials", 3, Code::FailedPrecondition, why)
            .await;
        let seen = std::mem::take(&mut *there.trail.seen.lock().unwrap());
        assert!(
            matches!(
                &seen[..],
                [
                    (_, 3, AuditPhase::Requested),
                    (_, 3, AuditPhase::Refused(_))
                ]
            ),
            "{seen:?}"
        );
        assert_eq!(there.shards_of("trials").await, None);
    }
    let shut = "maintenance";
    there
        .refused("trials", 3, Code::FailedPrecondition, shut)
        .await;
    assert_eq!(there.on_record(), 0, "it is known from the start now");
    there.submit(maintenance(false)).await;
    there.make("trials", 3).await.unwrap();
}

/// A node that is drained and evicted meanwhile would never begin the shards that it is to lead.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_drains_meanwhile_gets_no_shards() {
    let there = Maker::new().await.bounds(1, 4).await;
    let drain = ControlCommand::SetNodeDraining {
        node_id: NodeId(1),
        draining: true,
    };
    let control = Arc::clone(&there.by.control);
    *there.trail.meanwhile.lock().unwrap() = Some((control, drain));
    let why = "node 1 is drained by now";
    there
        .refused("trials", 2, Code::FailedPrecondition, why)
        .await;
    assert_eq!(
        (there.on_record(), there.shards_of("trials").await),
        (2, None)
    );
}

/// All shards of the tenant count, also those that an operator makes meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_gets_no_more_shards_than_it_may_have() {
    let mut there = Maker::new().await.bounds(1, 8).await;
    there.by.most.of_tenant = 5;
    there.make("first", 3).await.unwrap();
    let full = "your tenant has 3 shards, and at most 5";
    there
        .refused("second", 3, Code::FailedPrecondition, full)
        .await;
    assert_eq!(there.on_record(), 2, "of the first");
    let ranges = compute_shard_ranges(1, &[NodeId(1)]);
    let by_an_operator = ControlCommand::CreateNamespace {
        namespace_id: Uuid::from_u128(99).to_string(),
        tenant_id: TENANT,
        shards: ranges.into_iter().map(record).collect(),
        fidelity: NamespaceFidelity::default(),
    };
    let control = Arc::clone(&there.by.control);
    *there.trail.meanwhile.lock().unwrap() = Some((control, by_an_operator));
    let full = "your tenant has 4 shards, and at most 5";
    there
        .refused("second", 2, Code::FailedPrecondition, full)
        .await;
    there.by.most.of_cluster = 4;
    let full = "nearly as many shards";
    there
        .refused("second", 1, Code::FailedPrecondition, full)
        .await;
    there.by.most.of_cluster = 5;
    there.make("second", 1).await.unwrap();
}

/// Else both would look before either is there.
#[tokio::test(flavor = "multi_thread")]
async fn two_at_once_do_not_pass_the_limit_together() {
    let mut there = Maker::new().await.bounds(1, 8).await;
    there.by.most.of_tenant = 5;
    there.trail = Arc::new(Trail {
        takes: Duration::from_millis(300),
        ..Trail::default()
    });
    let (a, b) = tokio::join!(there.make("first", 3), there.make("second", 3));
    assert_eq!(
        usize::from(a.is_ok()) + usize::from(b.is_ok()),
        1,
        "{a:?} {b:?}"
    );
}

/// Whoever is asked twice learns the same as if they had come later.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_is_taken_meanwhile_says_what_is_there() {
    let there = Maker::new().await.bounds(1, 4).await;
    let of = |tenant_id| ControlCommand::CreateNamespace {
        namespace_id: namespace_from_bucket("trials").0.to_string(),
        tenant_id,
        shards: compute_shard_ranges(1, &[NodeId(1)])
            .into_iter()
            .map(record)
            .collect(),
        fidelity: NamespaceFidelity::default(),
    };
    let control = Arc::clone(&there.by.control);
    *there.trail.meanwhile.lock().unwrap() = Some((control, of(TENANT)));
    let says = "with 1 shards; they are merged as";
    there.refused("trials", 2, Code::AlreadyExists, says).await;
}

/// Its maker gets no data by making it: the list is the one that the tenant's settings give.
#[tokio::test(flavor = "multi_thread")]
async fn a_bucket_gets_the_list_of_an_operators() {
    let there = Maker::new().await.bounds(1, 4).await;
    let state = there.by.control.state();
    there.make("before", 1).await.unwrap();
    let list = state.namespace_rights(namespace_from_bucket("before"));
    assert_eq!(list.await, (Some(TENANT), None), "there are no settings");
    let set = |rights, replaces| ControlCommand::SetTenantRights {
        tenant_id: TENANT,
        replaces,
        rights,
    };
    let key = there.by.keys.name_key(TENANT).await.unwrap();
    let change = Uuid::from_u128(5);
    let shut = kiseki_common::rights::TenantRights::default();
    let shut = SealedRecord::of_tenant(TENANT, &shut, change, key.as_ref()).unwrap();
    there.submit(set(shut, None)).await;
    there.make("after", 1).await.unwrap();
    let (_, list) = state.namespace_rights(namespace_from_bucket("after")).await;
    assert!(list.is_some(), "without what the settings give");
}

/// `I-K16`, ADR-028 P8. What the tenant's settings give is sealed too: nobody waits for the key
/// once it is its turn, when others wait for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_bucket_asks_for_the_key_once() {
    let mut there = Maker::new().await.bounds(1, 4).await;
    let key = there.by.keys.name_key(TENANT).await.unwrap();
    let shut = kiseki_common::rights::TenantRights::default();
    let shut = SealedRecord::of_tenant(TENANT, &shut, Uuid::from_u128(5), key.as_ref()).unwrap();
    let set = ControlCommand::SetTenantRights {
        tenant_id: TENANT,
        replaces: None,
        rights: shut,
    };
    there.submit(set).await;
    let none = Arc::new(NoAnswer(tokio::sync::Semaphore::new(0)));
    let copy = Current::watch(Arc::clone(&there.by.control));
    there.by.rights = Arc::new(KeptRights::new(copy, none, None));
    let made = tokio::time::timeout(Duration::from_secs(40), there.make("trials", 1)).await;
    made.expect("it asked again").unwrap();
}

/// A node refuses writes until its copy of the control plane has been confirmed. What it catches up
/// with here is confirmed.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_has_just_started_makes_one() {
    let there = Maker::new().await.bounds(1, 4).await;
    there.by.shards.maintenance().go_by(|| false);
    assert!(there.by.shards.maintenance().refuses_all());
    there.make("trials", 2).await.unwrap();
}

/// Each opens all of the shards when it applies the command, and one that cannot stops.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_without_room_gets_no_shards() {
    let mut there = Maker::new().await.bounds(1, 4).await;
    there.by.room.soft_pct = 0;
    let full = "node 1 has no room";
    there
        .refused("trials", 2, Code::FailedPrecondition, full)
        .await;
    there.by.room.soft_pct = 100;
    let first = NamespaceId(Uuid::from_u128(3));
    assert_eq!(there.by.who_takes(first, 64).await.unwrap(), [NodeId(1)]);
    let too_many = there.by.who_takes(first, u32::MAX).await.unwrap_err();
    assert!(
        too_many.message().contains(full),
        "it is asked for all: {too_many}"
    );
    // It is started with another node, which is not there.
    let two = (1..=2).map(|id| (id, NodeAddresses::default())).collect();
    there.by.nodes.replace(two);
    let away = "node 2 does not answer";
    for _ in 0..2 {
        there
            .refused("trials", 2, Code::FailedPrecondition, away)
            .await;
    }
    assert_eq!(
        (there.on_record(), there.shards_of("trials").await),
        (0, None)
    );
    // It has not answered for so long, and does not vote.
    let long_ago = Instant::now().checked_sub(AWAY).unwrap();
    there.by.silent.lock().unwrap().insert(2, long_ago);
    let few = "1 nodes take shards now, and 2 are needed";
    there
        .refused("trials", 2, Code::FailedPrecondition, few)
        .await;
    // One that was evicted does not count, and is not asked.
    there.by.silent.lock().unwrap().clear();
    let node_id = NodeId(2);
    let draining = true;
    there
        .submit(ControlCommand::SetNodeDraining { node_id, draining })
        .await;
    there
        .submit(ControlCommand::SetNodeEvicted { node_id })
        .await;
    there.make("trials", 2).await.unwrap();
    let map = there.by.control.state().topology().await;
    let mut shards = map.namespaces.iter().flat_map(|(_, _, shards)| shards);
    assert!(shards.all(|s| s.leader_node == NodeId(1) && s.members == [NodeId(1)]));
}

/// With one voter less each shard would stop with the first node that does.
#[tokio::test(flavor = "multi_thread")]
async fn shards_begin_with_three_voters() {
    let mut there = Maker::new().await;
    let nodes = |n: u64| (1..=n).map(NodeId).collect::<Vec<_>>();
    for (known, take, are) in [
        (1, 0, false),
        (1, 1, true),
        (2, 1, false),
        (2, 2, true),
        (3, 2, false),
        (3, 3, true),
        (9, 2, false),
        (9, 3, true),
    ] {
        there.by.nodes = crate::cluster_nodes::numbered(1..=known);
        let enough = there.by.are_enough(&nodes(take)).await;
        assert_eq!(enough.is_ok(), are, "{take} of {known}: {enough:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn who_votes_is_never_left_out() {
    let there = Maker::new().await;
    let says = |room| {
        Answer::Says(Says {
            room,
            ..Says::default()
        })
    };
    let now = Instant::now();
    let fit = |second: Answer, votes: &[u64], after: Duration| {
        let says = [(1, says(true)), (2, second)].into();
        let votes = votes.iter().copied().collect();
        let fit = there.by.fit(&says, &votes, now + after);
        fit.map_err(|refused| refused.message().to_owned())
    };
    let none = Duration::ZERO;
    let refused = |why: &str| Err(format!("nothing was made: node 2 {why}"));
    assert_eq!(fit(says(true), &[1, 2], none), Ok([1, 2].into()));
    assert_eq!(
        fit(says(false), &[1], none),
        refused("has no room for them")
    );
    let older = refused("has an older version");
    assert_eq!(fit(Answer::IsOlder, &[1], none), older);
    let silent = |votes: &[u64], after| fit(Answer::Silent, votes, after);
    let away = || refused("does not answer");
    assert_eq!(silent(&[1], none), away());
    let nearly = AWAY.checked_sub(Duration::from_secs(1)).unwrap();
    assert_eq!(silent(&[1], nearly), away());
    assert_eq!(silent(&[1, 2], AWAY), away(), "it votes");
    assert_eq!(silent(&[1], AWAY), Ok([1].into()));
    // It was there meanwhile.
    fit(says(true), &[1], AWAY).unwrap();
    assert_eq!(silent(&[1], AWAY * 2), away());
}

/// The turn begins at another node for another bucket.
#[tokio::test(flavor = "multi_thread")]
async fn the_nodes_that_take_shards_take_turns() {
    let mut there = Maker::new().await;
    there.by.nodes = crate::cluster_nodes::numbered([3, 1, 2]);
    // Two that are away, and one drains by now.
    let long_ago = Instant::now().checked_sub(AWAY).unwrap();
    there
        .by
        .silent
        .lock()
        .unwrap()
        .extend([(2, long_ago), (3, long_ago)]);
    let first = NamespaceId(Uuid::from_u128(3));
    let who = there.by.who_takes(first, 2).await.unwrap();
    assert_eq!(who, [NodeId(1)]);
    let map = there.by.control.state().topology().await;
    let places = |map: &Topology, n| {
        let all = [1, 2, 3].into();
        let who = there.by.places(map, &all, NamespaceId(Uuid::from_u128(n)));
        who.into_iter().map(|node| node.0).collect::<Vec<_>>()
    };
    assert_eq!(
        (places(&map, 3), places(&map, 4)),
        (vec![1, 2, 3], vec![2, 3, 1])
    );
    let drain = ControlCommand::SetNodeDraining {
        node_id: NodeId(1),
        draining: true,
    };
    there.submit(drain).await;
    assert_eq!(there.by.who_takes(first, 2).await.unwrap(), []);

    let nodes = || [NodeId(3), NodeId(1), NodeId(2)].into_iter();
    let turns = [3, 4, 5].map(|n| in_turn(nodes(), NamespaceId(Uuid::from_u128(n))));
    let want = [[1, 2, 3], [2, 3, 1], [3, 1, 2]].map(|nodes| nodes.map(NodeId).to_vec());
    assert_eq!(turns, want);
}

#[tokio::test(flavor = "multi_thread")]
async fn shards_without_a_leader_are_named() {
    let mut there = Maker::new().await;
    there.by.wait = Duration::ZERO;
    let nowhere = ShardId(Uuid::from_u128(77));
    assert_eq!(there.by.without_leader(vec![nowhere]).await, [nowhere]);
}

/// A key that does not come, as from a provider of the tenant's own.
struct NoAnswer(tokio::sync::Semaphore);

#[tonic::async_trait]
impl NameKeySource for NoAnswer {
    async fn name_key(&self, _: OrgId) -> Result<Arc<dyn NameKey>, DeltaCodecError> {
        self.0.add_permits(1);
        std::future::pending().await
    }
}

/// `I-K16`, ADR-028 P7. Nobody waits for the provider of another tenant.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_does_not_come_holds_up_nobody_else() {
    let there = Maker::new().await.bounds(1, 4).await;
    let asked = Arc::new(NoAnswer(tokio::sync::Semaphore::new(0)));
    let mut stuck = there.by.clone();
    stuck.keys = Arc::clone(&asked) as _;
    let stuck = tokio::spawn(async move {
        let recorder = Arc::<Trail>::default();
        let (name, actor) = ("theirs".to_owned(), "CN=bob".to_owned());
        let asked = Asked {
            tenant: OTHER,
            name,
            shards: 1,
            actor,
            recorder,
        };
        stuck.make(asked).await
    });
    let _ = asked.0.acquire().await.unwrap();
    let made = tokio::time::timeout(Duration::from_secs(40), there.make("ours", 1)).await;
    made.expect("it waits for the other").unwrap();
    stuck.abort();
}

/// A node that came later counts: with one that takes shards out of two, a bucket waits.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_came_later_is_to_have_its_part() {
    let maker = Maker::new().await;
    let one = [NodeId(1)];
    maker.by.are_enough(&one).await.unwrap();
    let map = maker.by.control.state().topology().await;
    let places = || {
        let bucket = NamespaceId(Uuid::from_u128(0));
        maker.by.places(&map, &[1, 2].into(), bucket)
    };
    assert_eq!(places(), one);
    let two = (1..=2).map(|id| (id, NodeAddresses::default())).collect();
    maker.by.nodes.replace(two);
    let refused = maker.by.are_enough(&one).await.unwrap_err();
    assert!(refused.message().contains("and 2 are needed"), "{refused}");
    assert_eq!(places(), [NodeId(1), NodeId(2)]);
}
