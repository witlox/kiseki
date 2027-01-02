#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::time::Instant;

use kiseki_audit::store::{AuditLog, AuditOps as _, AuditQuery};
use kiseki_common::ids::{NamespaceId, OrgId, SequenceNumber};
use kiseki_composition::hydrator_registry::HydratorRegistry;
use kiseki_log::pins::{AskedPin, PinAnswer, PinCall, PinId};

use super::*;
use crate::cluster_control::commands::{NamespaceFidelity, ShardRecord};
use crate::cluster_control::store::{ApplyHook as _, ShardStoreApplyHook};

const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));

fn sid(n: u128) -> ShardId {
    ShardId(uuid::Uuid::from_u128(n))
}

/// One node with the shards 10 to 13, whose driver carries merges through.
struct There {
    by: Closing,
    hook: Arc<ShardStoreApplyHook>,
    hydrators: Arc<HydratorRegistry>,
    audit: Arc<AuditLog>,
    dir: tempfile::TempDir,
}

impl There {
    /// `asked`: the other nodes.
    async fn new(asked: &[(u64, String)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = port.local_addr().unwrap().to_string();
        drop(port);
        let peers: BTreeMap<u64, String> = [(1, addr.clone())].into();
        // Of one voter nobody can ask for more.
        std::env::set_var("KISEKI_MIN_ACKS", "1");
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
            Arc::clone(&hook) as _,
            true,
            None,
            None,
            None,
        );
        let control = Arc::new(control.await.expect("control plane"));
        let compositions = Arc::new(CompositionStore::new());
        let log = Arc::clone(&store) as Arc<dyn LogOps + Send + Sync>;
        let hydrators = HydratorRegistry::new(Arc::clone(&compositions), log, None);
        let hydrators = Arc::new(hydrators.with_poll_interval(Duration::from_millis(20)));
        let audit = Arc::new(AuditLog::new());
        let registry = ControlRaftRegistry::new(Arc::clone(&control), 1);
        let registry = Arc::new(
            registry.with_forwarding(crate::cluster_nodes::answering(asked.to_vec()), None),
        );
        let driver = crate::split_driver::SplitDriver {
            store: Arc::clone(&store),
            control: Arc::clone(&control),
            registry: Arc::clone(&registry),
            audit: Arc::new(AuditLog::new()),
            node_id: 1,
        };
        driver.spawn();
        let by = Closing {
            here: Here {
                store,
                control,
                compositions,
            },
            registry,
            audit: Arc::clone(&audit) as _,
            node_id: 1,
            gauges: Gauges::register(&Registry::new()).unwrap(),
            waits: Waits::default(),
            faster: 1,
        };
        let there = Self {
            by,
            hook,
            hydrators,
            audit,
            dir,
        };
        while there.by.registry.leads().await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let edge = |at: u8| {
            let first = if at == 4 { 0xff } else { at * 0x10 };
            std::array::from_fn(|i| if i == 0 || at == 4 { first } else { 0 })
        };
        let shards = (0u8..4).map(|at| ShardRecord {
            shard_id: sid(10 + u128::from(at)),
            range_start: edge(at),
            range_end: edge(at + 1),
            leader_node: NodeId(1),
            members: vec![NodeId(1)],
        });
        let create = ControlCommand::CreateNamespace {
            namespace_id: "ns".into(),
            tenant_id: TENANT,
            shards: shards.collect(),
            fidelity: NamespaceFidelity::default(),
        };
        there.by.here.control.submit(create).await.unwrap();
        for shard in 10..14 {
            there
                .until("a leader", |t| t.by.here.store.is_shard_leader(sid(shard)))
                .await;
        }
        there
    }

    fn attach(&self) {
        self.hook
            .attach_hydrator_registry(Arc::clone(&self.hydrators));
        for shard in 10..14 {
            self.hydrators.register(sid(shard));
        }
    }

    async fn until(&self, what: &str, holds: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !holds(self) {
            assert!(Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn submit(&self, cmd: ControlCommand) {
        let done = self.by.here.control.submit(cmd).await.unwrap();
        let ok = matches!(
            done,
            ControlResponse::Applied | ControlResponse::MergePrepared { .. }
        );
        assert!(ok, "{done:?}");
    }

    async fn says(&self, shard: u128) -> String {
        let says = self.by.here.lets_go_of(sid(shard)).await;
        says.err().unwrap_or_else(|| "yes".into())
    }

    async fn until_it_says(&self, shard: u128, wanted: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let says = self.says(shard).await;
            if says == wanted {
                return;
            }
            assert!(Instant::now() < deadline, "{says}, never: {wanted}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Merge, up to where nobody here needs the lower one's log.
    async fn merge(&self, lower: u128, upper: u128) {
        self.submit(ControlCommand::PrepareMerge {
            lower_shard_id: sid(lower),
            upper_shard_id: sid(upper),
        })
        .await;
        self.until_it_says(lower, "yes").await;
    }

    /// As [`Self::merge`], up to where only the rows are missing.
    async fn merge_without_hydrators(&self, lower: u128, upper: u128) {
        self.submit(ControlCommand::PrepareMerge {
            lower_shard_id: sid(lower),
            upper_shard_id: sid(upper),
        })
        .await;
        let says = "the other shard has not taken its rows";
        self.until_it_says(lower, says).await;
    }

    async fn pin(&self, shard: u128, call: PinCall) -> PinAnswer {
        let store = &self.by.here.store;
        store.pin_call(sid(shard), call).await.unwrap()
    }

    fn records(&self) -> Vec<String> {
        let all = self.audit.query(&AuditQuery {
            tenant_id: None,
            from: SequenceNumber(0),
            limit: 100,
            event_type: None,
        });
        let texts = all.iter().map(|e| e.description.to_string());
        texts
            .map(|text| text.split_once(", merged").unwrap().1.to_owned())
            .collect()
    }

    fn is_open(&self, shard: u128) -> bool {
        self.by.here.store.has_shard(sid(shard))
    }
}

impl Drop for There {
    fn drop(&mut self) {
        // Its runtime must not end in async code.
        std::mem::forget(Arc::clone(&self.by.here.store));
    }
}

/// Its group ends, its files go, and what is left of it answers. The one that took it can be
/// merged and closed in turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_merged_shard_leaves_the_node() {
    let there = There::new(&[]).await;
    there.attach();
    let store = &there.by.here.store;
    assert_eq!(there.says(10).await, "the merge is not in the map here");
    there.by.look().await;
    assert_eq!(there.by.gauges.closed.get(), 0);
    for (shard, into) in [(10, 11), (11, 12)] {
        there.merge(shard, into).await;
        there.by.look().await;
        there
            .until("it is gone", |t| {
                let files = t.by.here.store.leftovers().unwrap();
                !t.is_open(shard) && files.is_empty()
            })
            .await;
        let left = ClosedShard {
            tenant: TENANT,
            gave_to: vec![sid(into)],
        };
        assert_eq!(store.closed(sid(shard)), Some(left));
        assert_eq!(
            there.says(shard).await,
            format!("shard not found: {:?}", sid(shard))
        );
    }
    assert!(there.is_open(12) && there.is_open(13));
    assert_eq!(there.records().len(), 2, "each before it happens");
    let gauges = &there.by.gauges;
    assert_eq!((gauges.closed.get(), gauges.waiting.get()), (2, 0));
    there.by.look().await;
    assert_eq!(there.records().len(), 2);
}

/// Whatever can still need its log on this node keeps it.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_keeps_what_it_needs() {
    let there = There::new(&[]).await;
    let asked = AskedPin {
        id: PinId::from_u128(1),
        tenant: TENANT,
        namespace: NamespaceId(uuid::Uuid::from_u128(1)),
        ttl_ms: 60_000,
    };
    for shard in [10, 11] {
        let made = there.pin(shard, PinCall::Make(asked)).await;
        assert!(matches!(made, PinAnswer::Made(Some(_))), "{made:?}");
    }
    there
        .submit(ControlCommand::PrepareMerge {
            lower_shard_id: sid(10),
            upper_shard_id: sid(11),
        })
        .await;
    there.until_it_says(10, "somebody reads by a pin").await;
    let id = PinId::from_u128(1);
    let released = PinCall::Release { tenant: TENANT, id };
    there.pin(10, released).await;
    // One that was cut off may still read by it.
    assert_eq!(there.says(10).await, "somebody reads by a pin");

    // Nothing has read the logs here yet.
    there.merge_without_hydrators(12, 13).await;
    there.attach();
    there.until_it_says(12, "yes").await;

    let store = &there.by.here.store;
    store.owe_payloads(sid(12), SequenceNumber(9)).unwrap();
    assert_eq!(there.says(12).await, "bytes of small objects are missing");
    store.payloads_settled(sid(12), 9).unwrap();
    assert_eq!(there.says(12).await, "yes");

    let compositions = &there.by.here.compositions;
    compositions.add_namespace(kiseki_composition::namespace::Namespace {
        id: NamespaceId(uuid::Uuid::from_u128(1)),
        tenant_id: TENANT,
        shard_id: sid(12),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    assert_eq!(there.says(12).await, "it is the own shard of a namespace");
}

/// The pin keeps what is deleted only where the chunk is counted.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_waits_for_a_pin_that_the_other_shard_does_not_have() {
    let there = There::new(&[]).await;
    there.attach();
    let id = PinId::from_u128(1);
    let asked = AskedPin {
        id,
        tenant: TENANT,
        namespace: NamespaceId(uuid::Uuid::from_u128(1)),
        ttl_ms: 60_000,
    };
    let made = there.pin(10, PinCall::Make(asked)).await;
    assert!(matches!(made, PinAnswer::Made(Some(_))), "{made:?}");
    there
        .submit(ControlCommand::PrepareMerge {
            lower_shard_id: sid(10),
            upper_shard_id: sid(11),
        })
        .await;
    there
        .until_it_says(10, "its merge is not over in its log")
        .await;
    // The driver looks several times a second.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let store = &there.by.here.store;
    assert!(!store.counts(sid(10)).await.unwrap().sealed());
    // Later ones do not count: there would always be a new one.
    let later = AskedPin {
        id: PinId::from_u128(2),
        ttl_ms: 200_000,
        ..asked
    };
    let made = there.pin(10, PinCall::Make(later)).await;
    assert!(matches!(made, PinAnswer::Made(Some(_))), "{made:?}");
    let released = PinCall::Release { tenant: TENANT, id };
    there.pin(10, released).await;
    there.until_it_says(10, "somebody reads by a pin").await;
    assert!(store.has_counts_of(sid(11), sid(10)).await);
}

/// What cannot be deleted now is deleted later.
#[tokio::test(flavor = "multi_thread")]
async fn files_that_stay_are_tried_again() {
    use std::os::unix::fs::PermissionsExt as _;
    let there = There::new(&[]).await;
    there.attach();
    there.merge(10, 11).await;
    let dir = there.dir.path().join("shards").join("raft");
    let may = |mode| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
    may(0o500);
    there.by.look().await;
    there.until("its group has ended", |t| !t.is_open(10)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let store = &there.by.here.store;
    let stay = !store.leftovers().unwrap().is_empty();
    may(0o700);
    assert!(stay, "whoever runs this may delete everything");
    there
        .until("its files go", |t| {
            t.by.here.store.leftovers().unwrap().is_empty()
        })
        .await;
}

/// A replica that is behind does not know yet that the merge of another one into it is over.
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_waits_for_those_that_were_merged_into_it() {
    let there = There::new(&[]).await;
    there.attach();
    there.merge(10, 11).await;
    let state = there.by.here.control.state();
    state.merged_for_tests(sid(13), sid(10)).await;
    let says = there.says(10).await;
    assert!(says.ends_with("into it is not over"), "{says}");
}

/// A node that says nothing may need it, until it is evicted.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_silent_keeps_a_merged_shard() {
    let there = There::new(&[(9, "127.0.0.1:1".into())]).await;
    there.attach();
    there.merge(10, 11).await;
    there.by.look().await;
    assert_eq!(there.by.gauges.waiting.get(), 1);
    assert!(there.is_open(10) && there.records().is_empty());
    let node_id = NodeId(9);
    let draining = true;
    there
        .submit(ControlCommand::SetNodeDraining { node_id, draining })
        .await;
    there.by.look().await;
    assert_eq!(there.by.gauges.waiting.get(), 1, "it still serves");
    there
        .submit(ControlCommand::SetNodeEvicted { node_id })
        .await;
    there.by.look().await;
    assert_eq!(there.by.gauges.waiting.get(), 0);
    there.until("it is gone", |t| !t.is_open(10)).await;
}

/// What is not on record does not happen.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_closed_that_is_not_on_record() {
    let mut there = There::new(&[]).await;
    there.attach();
    there.merge(10, 11).await;
    there.by.audit = Arc::new(kiseki_audit::testing::RefusingAudit);
    there.by.look().await;
    let state = there.by.here.control.state();
    assert!(state.closed_shards().await.is_empty() && there.is_open(10));
    there.by.audit = Arc::clone(&there.audit) as _;
    there.by.look().await;
    assert_eq!(there.records().len(), 1);
}

/// What a hydrator still stores would come after others have dropped what is left of the shard.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_shard_waits_for_its_hydrator() {
    let there = There::new(&[]).await;
    let log = Arc::clone(&there.by.here.store) as Arc<dyn LogOps + Send + Sync>;
    let hydrators = HydratorRegistry::new(Arc::clone(&there.by.here.compositions), log, None);
    // It sees that it is to end when it looks the next time.
    let hydrators = Arc::new(hydrators.with_poll_interval(Duration::from_secs(5)));
    there.hook.attach_hydrator_registry(Arc::clone(&hydrators));
    hydrators.register(sid(10));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let left = ClosedShard {
        tenant: TENANT,
        gave_to: vec![sid(11)],
    };
    there.hook.on_close_merged(sid(10), &left);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!hydrators.has_ended(sid(10)));
    assert!(there.is_open(10));
    there.until("it is gone", |t| !t.is_open(10)).await;
    assert!(hydrators.has_ended(sid(10)));
}

/// The hydrators come after the control plane's log is read. Until then its rows may be read in.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_shard_waits_for_the_hydrators() {
    let there = There::new(&[]).await;
    let left = ClosedShard {
        tenant: TENANT,
        gave_to: vec![sid(11)],
    };
    let hook = &there.hook;
    hook.on_close_merged(sid(10), &left);
    // One that was split from it is opened all the same.
    hook.on_prepare_split(sid(10), sid(20));
    there.until("the new one", |t| t.is_open(20)).await;
    assert!(there.is_open(10));
    there.attach();
    there.until("it is gone", |t| !t.is_open(10)).await;
    hook.on_prepare_split(sid(10), sid(21));
    there.until("its tenant is known", |t| t.is_open(21)).await;
    assert_eq!(there.by.here.store.shard_tenant(sid(21)), Some(TENANT));
}

/// Once a day, of one that has been open for a day: nothing else says which shard holds back all
/// merges that would begin by themselves.
#[test]
fn a_shard_that_stays_open_is_told_once_a_day() {
    let start = Instant::now();
    let hour = Duration::from_secs(3600);
    let waits = Waits::default();
    let shard = |n| ShardId(uuid::Uuid::from_u128(n));
    let tells = |n, hours| waits.is_to_tell(shard(n), DAY, start + hour * hours);
    let is = [0, 23, 24, 25, 47, 48].map(|hours| tells(1, hours));
    assert_eq!(is, [false, false, true, false, false, true]);
    assert!(!tells(2, 48), "each has its own time");
    waits.keep(|open| *open == shard(2));
    assert!(tells(2, 72) && !tells(1, 72), "it was closed meanwhile");
}
