#![allow(clippy::unwrap_used)]

use super::*;
use crate::cluster_control::by_itself::Change;
use crate::cluster_control::commands::{NamespaceFidelity, ShardRecord};
use crate::cluster_control::merges::PreparedMerge;
use crate::cluster_control::splits::PreparedSplit;
use crate::cluster_control::store::ShardStoreApplyHook;
use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};

use kiseki_composition::composition::{CompositionOps as _, CompositionStore};

pub(super) const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));

pub(super) fn sid(n: u128) -> ShardId {
    ShardId(uuid::Uuid::from_u128(n))
}

pub(super) fn ns(n: u128) -> NamespaceId {
    NamespaceId(uuid::Uuid::from_u128(n))
}

/// An audit log that takes a while for the first record: something happens to the control plane
/// meanwhile.
struct Slow {
    log: Arc<AuditLog>,
    control: Arc<OpenRaftControlStore>,
    meanwhile: std::sync::Mutex<Option<ControlCommand>>,
}

impl AuditOps for Slow {
    fn append(&self, event: kiseki_audit::event::AuditEvent) {
        self.log.append(event);
    }

    fn query(&self, q: &AuditQuery) -> Vec<kiseki_audit::event::AuditEvent> {
        self.log.query(q)
    }

    fn tip(&self, tenant_id: Option<OrgId>) -> kiseki_common::ids::SequenceNumber {
        self.log.tip(tenant_id)
    }

    fn total_events(&self) -> usize {
        self.log.total_events()
    }

    fn tenant_export(&self, tenant_id: OrgId) -> Vec<kiseki_audit::event::AuditEvent> {
        self.log.tenant_export(tenant_id)
    }

    fn append_committed<'a>(
        &'a self,
        event: kiseki_audit::event::AuditEvent,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<(), kiseki_audit::error::AuditError>>
                + Send
                + 'a,
        >,
    > {
        let meanwhile = self.meanwhile.lock().unwrap().take();
        Box::pin(async move {
            self.log.append(event);
            if let Some(cmd) = meanwhile {
                let done = self.control.submit(cmd).await.unwrap();
                let refused = matches!(done, ControlResponse::SplitRejected { .. });
                assert!(!refused, "{done:?}");
            }
            Ok(())
        })
    }
}

/// A control plane and shards of one node, with limits that ten objects reach.
pub(crate) struct There {
    pub(crate) by: SplitsByItself,
    pub(super) memory: Memory,
    pub(crate) audit: Arc<AuditLog>,
    _dir: tempfile::TempDir,
}

impl There {
    pub(crate) async fn new() -> Self {
        // In memory if it can: none of this is about the disk, and beside a build a slow one has
        // taken longer than the control plane waits.
        let dir = tempfile::tempdir_in("/dev/shm").or_else(|_| tempfile::tempdir());
        let dir = dir.unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = port.local_addr().unwrap().to_string();
        drop(port);
        let peers: BTreeMap<u64, String> = [(1, addr.clone())].into();
        let store = RaftShardStore::new(1, peers.clone(), Some(dir.path().join("shards")));
        let store = Arc::new(store);
        let listener = store.ensure_listener_started(&addr);
        let hook = Arc::new(ShardStoreApplyHook::new(Arc::clone(&store), 1));
        let at = dir.path().join("control");
        let control = OpenRaftControlStore::new(
            1,
            &peers,
            Some(&at),
            &listener,
            hook,
            true,
            None,
            None,
            None,
        );
        let control = Arc::new(control.await.expect("control plane"));
        let audit = Arc::new(AuditLog::new());
        let by = SplitsByItself {
            store,
            registry: Arc::new(ControlRaftRegistry::new(Arc::clone(&control), 1)),
            control,
            audit: Arc::clone(&audit) as _,
            room: Room {
                compositions: Arc::new(CompositionStore::new()),
                dirs: vec![dir.path().to_path_buf()],
                soft_pct: 100,
                quiet: Pace::scaled(1, 100_000).quiet(),
                votes: moves::Here::new(Some(true), false, 1),
            },
            node_id: 1,
            gauges: Gauges::register(&Registry::new()).unwrap(),
            pace: Pace::scaled(1, 100_000),
            off: false,
            unfinished: mover::Unfinished::default(),
        };
        let there = Self {
            memory: Memory::new(&Topology::default(), 1),
            by,
            audit,
            _dir: dir,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while there.by.registry.leads().await.is_err() {
            assert!(Instant::now() < deadline, "never: a leader");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        there
    }

    pub(crate) fn settings(&self) -> Settings {
        Settings {
            control: Arc::clone(&self.by.control),
            registry: Arc::clone(&self.by.registry),
        }
    }

    pub(super) async fn until(&self, what: &str, holds: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !holds(self) {
            assert!(Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub(super) async fn submit(&self, cmd: ControlCommand) {
        let done = self.by.control.submit(cmd).await.unwrap();
        let ok = matches!(
            done,
            ControlResponse::Applied | ControlResponse::NamespaceCreated { .. }
        );
        assert!(ok, "{done:?}");
        // The control plane answers before its node acts on what it has applied.
        let set = self.by.control.state().in_maintenance().await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while *self.by.store.maintenance().now() != set {
            assert!(Instant::now() < deadline, "never: the mark");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// The namespace `n`, with the shard `n + 100` and so many objects.
    pub(super) async fn with(self, n: u128, objects: usize) -> Self {
        self.of(n, n + 100, TENANT, objects).await
    }

    async fn of(self, n: u128, shard: u128, tenant_id: OrgId, objects: usize) -> Self {
        let record = ShardRecord {
            shard_id: sid(shard),
            range_start: [0; 32],
            range_end: [0xff; 32],
            leader_node: NodeId(1),
            members: vec![NodeId(1)],
        };
        self.with_shards(n, sid(shard), vec![record], tenant_id, objects)
            .await
    }

    pub(super) async fn with_shards(
        self,
        n: u128,
        own: ShardId,
        shards: Vec<ShardRecord>,
        tenant_id: OrgId,
        objects: usize,
    ) -> Self {
        let id = ns(n);
        let ids: Vec<ShardId> = shards.iter().map(|record| record.shard_id).collect();
        self.submit(ControlCommand::CreateNamespace {
            namespace_id: id.0.to_string(),
            tenant_id,
            shards,
            fidelity: NamespaceFidelity::default(),
        })
        .await;
        self.until("the shards have leaders", |t| {
            ids.iter().all(|shard| t.by.store.is_shard_leader(*shard))
        })
        .await;
        let compositions = &self.by.room.compositions;
        compositions.add_namespace(kiseki_composition::namespace::Namespace {
            id,
            tenant_id,
            shard_id: own,
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        for _ in 0..objects {
            compositions.create(id, vec![], 0).unwrap();
        }
        self
    }

    pub(super) async fn map(&self) -> Topology {
        self.by.control.state().topology().await
    }

    pub(super) async fn decides(&mut self) {
        let map = self.map().await;
        self.by.look(&mut self.memory, &map).await;
        self.by.decide(&mut self.memory, &map).await;
    }

    /// This happens while the next request is put on record.
    pub(super) fn meanwhile(&mut self, cmd: ControlCommand) {
        self.by.audit = Arc::new(Slow {
            log: Arc::clone(&self.audit),
            control: Arc::clone(&self.by.control),
            meanwhile: std::sync::Mutex::new(Some(cmd)),
        });
    }

    /// What is on record, without the ids.
    pub(super) fn ends(&self) -> Vec<String> {
        let said = self.records().into_iter();
        said.map(|text| text.split_once(": ").unwrap().1.to_owned())
            .collect()
    }

    /// Which shards are reserved to be split.
    pub(super) async fn split(&self) -> Vec<ShardId> {
        let splits = self.map().await.splits;
        splits.iter().map(|p| p.source).collect()
    }

    fn held(&self, shard: u128) -> Option<Held> {
        self.memory.held.get(&sid(shard)).map(|(_, by)| *by)
    }

    pub(crate) fn records(&self) -> Vec<String> {
        let all = self.audit.query(&AuditQuery {
            tenant_id: None,
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 100,
            event_type: None,
        });
        all.iter().map(|e| e.description.to_string()).collect()
    }
}

/// ADR-034 §2b: its log would refuse the split, and an id and two hours would be lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_that_is_taking_counts_is_not_split_yet() {
    std::env::set_var("KISEKI_MIN_ACKS", "1");
    let mut there = There::new().await.with(1, 0).await.with(2, 10).await;
    let (lower, upper) = (sid(101), sid(102));
    let store = Arc::clone(&there.by.store);
    let mut middle = [0; 32];
    middle[0] = 0x80;
    store.tell_range(lower, [0; 32], middle).await.unwrap();
    store.tell_range(upper, middle, [0xff; 32]).await.unwrap();
    store.begin_merge(lower, 1, upper).await.unwrap();
    // What is settled lags the clock.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !store.has_joined(upper, lower).await {
        assert!(Instant::now() < deadline, "never: the join");
        let _ = store.join(upper, lower).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(store.counts(upper).await.unwrap().taking().is_some());
    there.decides().await;
    assert_eq!((there.split().await, there.records().len()), (vec![], 0));
    store.seal_counts(lower, 1).await.unwrap();
    store.take_counts(upper).await.unwrap();
    assert!(store.counts(upper).await.unwrap().taking().is_none());
    there.decides().await;
    assert_eq!(there.split().await, [upper]);
}

/// `I-L6`, `I-A7`: with the voters and the leader that it has, and on record before.
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_with_too_much_is_split_once() {
    let mut there = There::new().await.with(1, 9).await.with(2, 10).await;
    there.decides().await;
    let splits = there.map().await.splits;
    let [split] = &splits[..] else {
        panic!("{splits:?}");
    };
    assert_eq!((split.source, split.leader), (sid(102), NodeId(1)));
    assert_eq!(split.members, [NodeId(1)]);
    assert_eq!(split.midpoint[..2], [0x7f, 0xff]);
    let records = there.records();
    let [record] = &records[..] else {
        panic!("{records:?}");
    };
    let said = "requested by the cluster itself, because of its objects";
    assert!(record.ends_with(said), "{record}");
    there.decides().await;
    assert_eq!(there.split().await, [sid(102)]);
    assert_eq!(
        there.by.gauges.begun.with_label_values(&["objects"]).get(),
        1
    );
}

/// The cluster's own records of operations stay in one shard.
#[tokio::test(flavor = "multi_thread")]
async fn the_segments_of_the_audit_log_are_left_alone() {
    let own = NamespaceId::AUDIT_SEGMENTS.0.as_u128();
    let mut there = There::new().await.of(own, 500, OrgId::CLUSTER, 10).await;
    there.decides().await;
    assert_eq!((there.split().await, there.held(500)), (vec![], None));
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_split_that_is_not_on_record() {
    let mut there = There::new().await.with(1, 10).await;
    there.by.audit = Arc::new(kiseki_audit::testing::RefusingAudit);
    there.decides().await;
    assert_eq!(there.split().await, []);
    there.by.audit = Arc::clone(&there.audit) as _;
    there.decides().await;
    assert_eq!(there.split().await, [sid(101)], "nothing to wait after");
}

/// The switch of the cluster, and that of the node.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_split_while_it_is_off() {
    let mut there = There::new().await.with(1, 10).await;
    let turn = |on| ControlCommand::SetSplitsByItself {
        change: Change {
            on: Some(on),
            ..Change::default()
        },
    };
    there.submit(turn(false)).await;
    there.decides().await;
    assert_eq!(there.split().await, []);
    there.submit(turn(true)).await;
    there.by.off = true;
    there.decides().await;
    assert_eq!(there.split().await, []);
    there.by.off = false;
    there.decides().await;
    assert_eq!(there.split().await, [sid(101)]);
}

/// The limits that are set are those that count.
#[tokio::test(flavor = "multi_thread")]
async fn a_limit_that_is_set_counts() {
    let mut there = There::new().await.with(1, 1).await;
    // For one node there would be two shards.
    let change = Change {
        objects: Some(200_000),
        floor_from: Some(10_000_000),
        ..Change::default()
    };
    there
        .submit(ControlCommand::SetSplitsByItself { change })
        .await;
    there.decides().await;
    assert_eq!(there.split().await, []);
    let change = Change {
        objects: Some(100_000),
        ..Change::default()
    };
    there
        .submit(ControlCommand::SetSplitsByItself { change })
        .await;
    there.decides().await;
    assert_eq!(there.split().await, [sid(101)]);
}

/// Each is said, and nothing is on record.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_against_it_holds_it_back() {
    let mut there = There::new().await.with(1, 10).await;
    there.by.room.soft_pct = 0;
    there.decides().await;
    assert_eq!(there.held(101), Some(Held::Node));
    let shown = |by| there.by.gauges.held.with_label_values(&[by]).get();
    assert_eq!((shown("node"), shown("file_system")), (1, 0));
    there.by.room.soft_pct = 100;
    let drain = |draining| ControlCommand::SetNodeDraining {
        node_id: NodeId(1),
        draining,
    };
    there.submit(drain(true)).await;
    there.decides().await;
    assert_eq!(there.held(101), Some(Held::Drains));
    there.submit(drain(false)).await;
    let elsewhere = Voters {
        leader: Some(2),
        all: vec![1, 3],
    };
    let map = there.map().await;
    assert_eq!(SplitsByItself::may(&elsewhere, &map), Err(Held::NoLeader));
    // The cluster, or the shard alone.
    for shard_id in [None, Some(sid(101))] {
        let set = |on| ControlCommand::SetMaintenance { shard_id, on };
        there.submit(set(true)).await;
        there.decides().await;
        assert_eq!(there.held(101), Some(Held::Maintenance), "{shard_id:?}");
        there.submit(set(false)).await;
    }
    // A vote is to be given up there first.
    there.by.unfinished.are([sid(101)].into());
    there.decides().await;
    assert_eq!(there.held(101), Some(Held::Votes));
    there.by.unfinished.are(HashSet::new());
    assert_eq!(there.records(), Vec::<String>::new());
    there.decides().await;
    assert_eq!(
        (there.held(101), there.split().await),
        (None, vec![sid(101)])
    );
}

/// One at a time with fewer than ten nodes, unless the one before is stuck.
#[tokio::test(flavor = "multi_thread")]
async fn only_so_many_at_a_time() {
    let mut there = There::new().await.with(1, 10).await.with(2, 10).await;
    there.decides().await;
    let first = there.split().await;
    assert_eq!(first.len(), 1);
    there.decides().await;
    assert_eq!(there.split().await, first);
    assert_eq!(there.by.gauges.stuck.get(), 0);
    there.by.pace.stuck = Duration::ZERO;
    there.decides().await;
    assert_eq!(there.split().await.len(), 2);
    assert_eq!(there.by.gauges.stuck.get(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_who_has_led_for_a_while_decides() {
    let mut there = There::new().await;
    let start = Instant::now();
    let mut due = |leads, minutes: u32| {
        let now = start + Duration::from_secs(60) * minutes;
        there.by.is_due(&mut there.memory, leads, now)
    };
    assert_eq!([due(true, 0), due(true, 9)], [false, false]);
    assert_eq!(
        [due(true, 10), due(true, 10), due(true, 11)],
        [true, false, true]
    );
    assert_eq!([due(false, 12), due(true, 13), due(true, 22)], [false; 3]);
    assert!(due(true, 23));
}

/// Every node has a say; one that is silent only for a while, unless it votes.
#[tokio::test(flavor = "multi_thread")]
async fn one_node_is_enough_to_hold_it_back() {
    let mut there = There::new().await;
    let voters = Voters {
        leader: Some(1),
        all: vec![1, 2, 3],
    };
    let says = |room, as_files| {
        Answer::Says(Says {
            votes: None,
            room,
            as_files,
            pairs: vec![],
        })
    };
    let (yes, full) = (says(true, vec![ns(2)]), says(false, vec![]));
    let files = says(true, vec![ns(1)]);
    let now = Instant::now();
    let silent = |minutes: u64| now.checked_sub(Duration::from_secs(minutes * 60)).unwrap();
    let mut agree = |last: (u64, Answer), since: Option<u64>| {
        let since = since.map(|m| (last.0, (silent(m), now)));
        there.memory.silent = since.into_iter().collect();
        let mut says: BTreeMap<u64, Answer> = (1..5).map(|n| (n, yes.clone())).collect();
        says.insert(last.0, last.1);
        there.by.agree(ns(1), &says, &voters, &there.memory)
    };
    assert_eq!(agree((4, yes.clone()), None), None);
    assert_eq!(agree((4, full), None), Some(Held::Node));
    assert_eq!(agree((4, files), None), Some(Held::Files));
    assert_eq!(agree((4, Answer::IsOlder), Some(100)), Some(Held::Node));
    assert_eq!(agree((4, Answer::Silent), None), Some(Held::Node));
    assert_eq!(agree((4, Answer::Silent), Some(59)), Some(Held::Node));
    assert_eq!(agree((4, Answer::Silent), Some(60)), None);
    assert_eq!(agree((3, Answer::Silent), Some(100)), Some(Held::Node));
}

/// A node that was silent once, and is not asked again until much later, has not been silent
/// all the time.
#[tokio::test(flavor = "multi_thread")]
async fn who_was_silent_long_ago_is_not_away() {
    let there = There::new().await;
    let ago = |minutes: u64| {
        let ago = Duration::from_secs(minutes * 60);
        Instant::now().checked_sub(ago).unwrap()
    };
    let mut silent = HashMap::from([(2, (ago(70), ago(1))), (3, (ago(70), ago(11)))]);
    let says = there.by.ask(vec![], &there.map().await, &mut silent).await;
    assert_eq!(says.len(), 1, "this one");
    assert_eq!(silent.keys().collect::<Vec<_>>(), [&2]);
}

/// A split that is given up before the next look is not tried again at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_that_was_given_up_quickly_is_not_tried_again_at_once() {
    let mut there = There::new().await.with(1, 10).await;
    there.decides().await;
    let [split] = &there.map().await.splits[..] else {
        panic!("one");
    };
    there
        .submit(ControlCommand::AbandonSplit {
            source_shard_id: split.source,
            new_shard_id: split.new,
        })
        .await;
    there.decides().await;
    assert_eq!(
        (there.split().await, there.held(101)),
        (vec![], Some(Held::Waits))
    );
    assert_eq!(there.records().len(), 1);
}

/// To ask the nodes takes time.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_is_decided_by_the_map_of_that_moment() {
    let mut there = There::new().await.with(1, 10).await;
    let map = there.map().await;
    let turn = Change {
        on: Some(false),
        ..Change::default()
    };
    there
        .submit(ControlCommand::SetSplitsByItself { change: turn })
        .await;
    there.by.decide(&mut there.memory, &map).await;
    assert_eq!(there.split().await, [], "it was turned off meanwhile");
}

const ASKED: &str = "requested by the cluster itself, because of its objects";

/// As many as there may be, and each only while there is room for it.
#[tokio::test(flavor = "multi_thread")]
async fn one_round_asks_for_no_more_than_there_may_be() {
    let mut there = There::new().await;
    for n in 1..=4 {
        there = there.with(n, 10).await;
    }
    there.by.pace.at_once = |_| 3;
    let admins = ControlCommand::PrepareSplit {
        namespace_id: ns(4).0.to_string(),
        source_shard_id: sid(104),
        new_shard_id: sid(200),
        midpoint: kiseki_log::auto_split::compute_midpoint(&[0; 32], &[0xff; 32]).unwrap(),
        new_leader: NodeId(1),
        new_members: vec![NodeId(1)],
    };
    there.meanwhile(admins);
    there.decides().await;
    assert_eq!(there.split().await.len(), 3, "an admin's is one of them");
    // The admin's may be of the shard that was about to be split.
    let ends = there.ends();
    let asked = ends.iter().filter(|end| *end == ASKED).count();
    assert_eq!(asked - (ends.len() - asked), 2, "{ends:?}");
}

/// To put it on record takes time, too.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_that_was_turned_off_meanwhile_is_not_asked_for() {
    let mut there = There::new().await.with(1, 10).await;
    let turn = |on| Change {
        on: Some(on),
        ..Change::default()
    };
    there.meanwhile(ControlCommand::SetSplitsByItself {
        change: turn(false),
    });
    there.decides().await;
    assert_eq!(there.split().await, []);
    assert_eq!(
        there.ends(),
        [ASKED, "not asked for, as things have changed since"]
    );
    there
        .submit(ControlCommand::SetSplitsByItself { change: turn(true) })
        .await;
    there.decides().await;
    assert_eq!(there.split().await, [sid(101)], "nothing to wait after");
}

/// Its end is seen by the round that would split the shard again.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_that_ends_during_a_round_is_waited_after() {
    let mut there = There::new().await.with(1, 10).await;
    there.decides().await;
    let map = there.map().await;
    there.by.look(&mut there.memory, &map).await;
    let split = map.splits[0].clone();
    there
        .submit(ControlCommand::AbandonSplit {
            source_shard_id: split.source,
            new_shard_id: split.new,
        })
        .await;
    // As if another shard of the bucket were the one that is free.
    let said = Said {
        asked: [ns(1)].into(),
        says: BTreeMap::new(),
    };
    let moment = there.by.moment(&mut there.memory, &said).await;
    assert_eq!(moment.free, []);
    assert_eq!(moment.held[&sid(101)], (Why::Objects, Held::Waits));
}

/// What the control plane says to a request, and what is left of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_comes_to_nothing_leaves_no_wait() {
    let mut there = There::new().await.with(1, 10).await;
    let said = Said {
        asked: [ns(1)].into(),
        says: BTreeMap::new(),
    };
    let next = there.by.moment(&mut there.memory, &said).await.free;
    let refused = ControlResponse::SplitRejected {
        reason: "a merge".into(),
    };
    let elsewhere = std::io::Error::other("has to forward request to: 2");
    let unknown = std::io::Error::other("gone");
    let reserved = ControlResponse::SplitPrepared { number: 9 };
    let mut goes_on = Vec::new();
    for (n, done) in [Ok(refused), Err(elsewhere), Err(unknown), Ok(reserved)]
        .into_iter()
        .enumerate()
    {
        let map = there.map().await;
        there.memory.waits = Waits::new(seen(&map), 1);
        let what = audit_text!["split of a shard"];
        let new = sid(300 + n as u128);
        let on = there
            .by
            .asked(&next[0], new, what, done, &mut there.memory.waits);
        goes_on.push(on.await);
        there.by.look(&mut there.memory, &map).await;
        let waits = there.memory.waits.waits(sid(101), Instant::now());
        // It was made or may have been, and is given up already.
        assert_eq!(waits.1, n >= 2, "{n}");
    }
    assert_eq!(goes_on, [true, false, false, true]);
    let ends = there.ends();
    let ends: Vec<&str> = ends.iter().map(String::as_str).collect();
    assert_eq!(
        ends,
        [
            "refused by the control plane",
            "not asked for, as this node does not lead any more"
        ]
    );
}

/// What a merge has left open counts, and what a split will make.
#[test]
fn shards_that_are_in_no_map_count() {
    let shard = |n| crate::cluster_control::state_machine::ShardSnapshot {
        shard_id: sid(n),
        range_start: [0; 32],
        range_end: [0xff; 32],
        leader_node: NodeId(1),
        members: vec![],
        split_from: (n == 2).then(|| sid(1)),
    };
    let other = OrgId(uuid::Uuid::from_u128(8));
    let map = Topology {
        namespaces: vec![
            ("a".into(), TENANT, vec![shard(1), shard(2)]),
            ("b".into(), other, vec![shard(3), shard(4), shard(5)]),
        ],
        splits: vec![PreparedSplit {
            number: 1,
            namespace_id: "b".into(),
            source: sid(3),
            new: sid(6),
            midpoint: [0x80; 32],
            leader: NodeId(1),
            members: vec![],
        }],
        merges: vec![PreparedMerge {
            number: 2,
            namespace_id: "b".into(),
            lower: sid(4),
            upper: sid(5),
        }],
        merged_in: vec!["a".into(), "a".into(), "gone".into()],
        ..Topology::default()
    };
    let shards = Shards::of(&map);
    assert_eq!(shards.all, 9);
    assert_eq!(
        (shards.of_tenant[&TENANT], shards.of_tenant[&other]),
        (4, 4)
    );
    assert_eq!(shards.busy, [3, 4, 5].map(sid).into());
    let seen = seen(&map);
    assert_eq!(
        (seen.mapped[&sid(1)], seen.mapped[&sid(2)]),
        (None, Some(sid(1)))
    );
    assert_eq!(seen.reserved[&sid(6).0], sid(3));
    // One tenant does not take all the room.
    let many = Topology {
        merged_in: vec!["a".into(); 500],
        ..map
    };
    let shards = Shards::of(&many);
    assert_eq!((shards.all, shards.of_tenant[&TENANT]), (128 + 4, 502));
}

/// `I-L10`: whether there is room for one says nothing about many.
#[test]
fn a_node_that_was_not_asked_that_question_is_older() {
    let says = |shards| pb::RoomForAShardResponse {
        room: true,
        shards,
        ..Default::default()
    };
    let asked = |shards| Question {
        shards,
        ..Question::default()
    };
    let room = Answer::Says(Says {
        room: true,
        ..Says::default()
    });
    assert_eq!(Answer::of(says(7), &asked(7)), room);
    assert_eq!(Answer::of(says(0), &asked(0)), room);
    assert_eq!(Answer::of(says(0), &asked(7)), Answer::IsOlder);
}

/// `I-L10`: a tenant's admin leaves the last quarter to the splits.
#[test]
fn the_shards_that_a_tenants_admin_makes_are_counted_with_all_others() {
    let shard = |n| crate::cluster_control::state_machine::ShardSnapshot {
        shard_id: sid(n),
        range_start: [0; 32],
        range_end: [0xff; 32],
        leader_node: NodeId(1),
        members: Vec::new(),
        split_from: None,
    };
    let other = OrgId(uuid::Uuid::from_u128(8));
    let third = OrgId(uuid::Uuid::from_u128(9));
    let map = |own: u128, others: u128| Topology {
        namespaces: vec![
            ("a".into(), TENANT, (0..own).map(shard).collect()),
            ("b".into(), other, (0..others).map(shard).collect()),
        ],
        ..Topology::default()
    };
    let takes = |map: &Topology, tenant, more| takes_more(map, tenant, more, Most::default());
    let of_tenant = |has| Err(Full::Tenant { has, most: 128 });
    let of_cluster = |has| Err(Full::Cluster { has, most: 192 });
    assert_eq!(takes(&map(120, 0), TENANT, 8), Ok(()));
    assert_eq!(takes(&map(120, 0), TENANT, 9), of_tenant(120));
    assert_eq!(takes(&map(100, 84), TENANT, 8), Ok(()));
    assert_eq!(takes(&map(100, 84), TENANT, 9), of_cluster(184));
    // Nobody counts for more than 128.
    assert_eq!(takes(&map(300, 60), third, 4), Ok(()));
    assert_eq!(takes(&map(300, 60), third, 5), of_cluster(188));
    // One that a merge has left open is still there.
    let mut left_open = map(120, 0);
    left_open.merged_in.push("a".into());
    assert_eq!(takes(&left_open, TENANT, 8), of_tenant(121));
}
