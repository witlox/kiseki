use super::*;

const GB: u64 = 1 << 30;

/// A disk of 100 GB that is `full` percent full.
fn disk(full: u64) -> Disk {
    let used = full * GB;
    Disk {
        used,
        soft_limit: 50 * GB,
        hard_limit: 75 * GB,
        budget: (50 * GB).saturating_sub(used),
    }
}

fn of(disks: &[Disk], deltas: u64, mbps: u64) -> (u64, Reason) {
    decide(disks, deltas, &ShardConfig::default(), mbps, 10).expect("a disk is known")
}

#[test]
fn room_on_every_disk_gives_the_largest() {
    let voters = [disk(10), disk(20), disk(30)];
    assert_eq!(of(&voters, 1000, 0), (65536, Reason::Normal));
}

#[test]
fn what_is_used_is_not_there_for_more() {
    // 1 GB of room for a million objects.
    let voters = [disk(10), disk(49), disk(10)];
    assert_eq!(of(&voters, 1 << 20, 0), (1024, Reason::Normal));
    // It does not change with every write.
    assert_eq!(of(&voters, (1 << 20) - 5000, 0).0, 1024);
}

#[test]
fn a_disk_at_its_soft_limit_takes_no_more_of_them() {
    let voters = [disk(10), disk(50), disk(10)];
    assert_eq!(of(&voters, 1, 0), (128, Reason::SoftLimit));
}

/// Small objects are kept by every member, and one that has left keeps none.
#[test]
fn a_member_without_a_vote_has_a_disk_too() {
    let view = MembershipView {
        voters: [1, 2, 3].into(),
        learners: [4, 5].into(),
        ..MembershipView::default()
    };
    let now = Instant::now();
    let full = [(1, 10), (2, 20), (3, 30), (4, 80), (6, 90)];
    let disks = full.map(|(node, full)| (NodeId(node), (disk(full), now)));
    let of_shard = of_members(&view, &disks.into());
    assert_eq!(of_shard, [10, 20, 30, 80].map(disk));
    assert_eq!(of(&of_shard, 1, 0), (128, Reason::HardLimit));
}

#[test]
fn a_disk_over_its_hard_limit_is_an_alert() {
    assert_eq!(of(&[disk(10), disk(75)], 1, 0), (128, Reason::SoftLimit));
    assert_eq!(of(&[disk(10), disk(76)], 1, 0), (128, Reason::HardLimit));
    // Whatever the node says of its budget.
    let says = Disk {
        budget: 50 * GB,
        ..disk(76)
    };
    assert_eq!(of(&[says], 1, 0), (128, Reason::HardLimit));
}

#[test]
fn no_room_without_a_full_disk() {
    let small = [disk(49)];
    assert_eq!(of(&small, 1 << 30, 0), (128, Reason::Floor));
}

#[test]
fn a_log_that_takes_in_too_much_takes_less() {
    let voters = [disk(10)];
    assert_eq!(of(&voters, 1, 10), (65536, Reason::Normal));
    assert_eq!(of(&voters, 1, 11), (128, Reason::LogRate));
}

#[test]
fn without_a_disk_only_the_rate_decides() {
    let config = ShardConfig::default();
    assert_eq!(decide(&[], 1, &config, 10, 10), None);
    let floor = Some((128, Reason::LogRate));
    assert_eq!(decide(&[], 1, &config, 11, 10), floor);
}

/// `I-SF7`: a load that does not end does not get back in every ten seconds.
#[test]
fn who_comes_back_too_soon_stays_out_longer() {
    const MB: u64 = 1_000_000;
    let start = Instant::now();
    let mut rate = Rate::new(10, 0);
    let (mut counted, mut turns) = (0, Vec::new());
    // Fifty a second whenever they may.
    for second in 0..3600 {
        let now = start + Duration::from_secs(second);
        rate.counts(counted, now);
        if rate.turns(now) {
            rate.was_out = !rate.was_out;
            turns.push(second);
        }
        if !rate.was_out {
            counted += 50 * MB;
        }
    }
    assert!(counted < 3600 * 2 * MB, "{counted}");
    assert!(turns.len() < 30, "{turns:?}");
    let out: Vec<u64> = turns.chunks_exact(2).map(|t| t[1] - t[0]).collect();
    assert_eq!(out[..4], [11, 22, 44, 88], "{turns:?}");
    assert_eq!(out.iter().max(), Some(&600));
    // After a quiet time it begins anew.
    let later = start + Duration::from_secs(3600 + 2000);
    rate.counts(counted, later);
    rate.was_out = false;
    assert!(!rate.turns(later));
    rate.counts(counted + 200 * MB, later);
    assert!(rate.turns(later));
    assert_eq!(rate.out_for, SHORTEST);
}

/// What one node writes, another one reads.
#[test]
fn a_disk_goes_over_the_metrics() {
    let metrics = KisekiMetrics::new();
    assert_eq!(Disk::from_metrics(&metrics.encode()), None);
    assert_eq!(Disk::of_this_node(&metrics), None);
    let there = disk(60);
    let said = [
        ("used", there.used),
        ("soft_limit", there.soft_limit),
        ("hard_limit", there.hard_limit),
        ("small_file_budget", there.budget),
    ];
    for (kind, bytes) in said {
        let gauge = &metrics.node_metadata_capacity_bytes;
        gauge
            .with_label_values(&[kind])
            .set(i64::try_from(bytes).unwrap());
    }
    assert_eq!(Disk::from_metrics(&metrics.encode()), Some(there));
    assert_eq!(Disk::of_this_node(&metrics), Some(there));
}

fn say(metrics: &KisekiMetrics, disk: Disk) {
    let said = [
        ("used", disk.used),
        ("soft_limit", disk.soft_limit),
        ("hard_limit", disk.hard_limit),
        ("small_file_budget", disk.budget),
    ];
    for (kind, bytes) in said {
        let gauge = &metrics.node_metadata_capacity_bytes;
        let gauge = gauge.with_label_values(&[kind]);
        gauge.set(i64::try_from(bytes).unwrap());
    }
}

const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(7));

/// The shard's only voter is node 1. The thresholds are decided at node 9, so what it says of
/// its own disk has no say, and node 1 is asked over HTTP.
struct There {
    log: Arc<RaftShardStore>,
    of_voter: KisekiMetrics,
    here: KisekiMetrics,
    gateway: Arc<kiseki_gateway::InMemoryGateway>,
    _dir: tempfile::TempDir,
}

impl There {
    async fn new(of_voter: Disk) -> Self {
        Self::looking_every(Duration::from_secs(1), of_voter).await
    }

    async fn looking_every(every: Duration, of_voter: Disk) -> Self {
        Self::beside(every, of_voter, None).await
    }

    /// With another node, which says how full its disk is there.
    async fn beside(every: Duration, of_voter: Disk, other: Option<String>) -> Self {
        let peers = std::collections::BTreeMap::new();
        let dir = tempfile::tempdir().unwrap();
        let small = kiseki_chunk::SmallObjectStore::open(dir.path()).unwrap();
        let log = RaftShardStore::new(1, peers, None).with_inline_store(Arc::new(small));
        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::nil());
        log.create_shard(SHARD, tenant, NodeId(1), ShardConfig::default(), None);
        log.initialize_shard(SHARD).unwrap();
        let log = Arc::new(log);
        // Its runtime must not end in async code.
        std::mem::forget(Arc::clone(&log));
        let there = Self {
            log,
            of_voter: KisekiMetrics::new(),
            here: KisekiMetrics::new(),
            gateway: Arc::new(kiseki_gateway::InMemoryGateway::new(
                kiseki_composition::composition::CompositionStore::new(),
                kiseki_chunk::arc_async(kiseki_chunk::store::ChunkStore::new()),
                kiseki_crypto::keys::SystemMasterKey::new(
                    [0xAB; 32],
                    kiseki_common::tenancy::KeyEpoch(1),
                ),
            )),
            _dir: dir,
        };
        say(&there.of_voter, of_voter);
        say(&there.here, disk(99));
        let metrics = there.of_voter.clone();
        let says = axum::routing::get(move || std::future::ready(metrics.encode()));
        let app = axum::Router::new().route("/metrics", says);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/metrics", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let thresholds = InlineThresholds {
            log: Arc::clone(&there.log),
            metrics: there.here.clone(),
            gateway: Arc::new(parking_lot::RwLock::new(Some(Arc::downgrade(
                &there.gateway,
            )))),
            node: NodeId(9),
            others: Box::new(move || {
                let other = other.clone().map(|url| (NodeId(2), url));
                other
                    .into_iter()
                    .chain([(NodeId(1), url.clone())])
                    .collect()
            }),
            mbps_limit: 1,
            every,
        };
        tokio::spawn(thresholds.run());
        there
    }

    async fn until(&self, threshold: u64, reason: Reason) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let info = self.log.shard_health(SHARD).await.unwrap();
            let now = info.config.inline_threshold_bytes;
            let shards = &self.here.shard_inline_threshold_reason;
            let shards = Reason::ALL.map(|r| shards.with_label_values(&[r.as_str()]).get());
            let wanted = Reason::ALL.map(|r| i64::from(r == reason));
            let gateway = self.gateway.effective_inline_threshold(SHARD);
            if now == threshold && shards == wanted && gateway == threshold {
                return;
            }
            assert!(Instant::now() < deadline, "{now} {shards:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn write_inline(&self, n: u8, bytes: usize) {
        let delta = kiseki_log::traits::AppendDeltaRequest {
            shard_id: SHARD,
            tenant_id: kiseki_common::ids::OrgId(uuid::Uuid::nil()),
            operation: kiseki_log::delta::OperationType::Create,
            timestamp: kiseki_common::time::DeltaTimestamp {
                hlc: kiseki_common::time::HybridLogicalClock {
                    physical_ms: 1,
                    logical: 0,
                    node_id: NodeId(1),
                },
                wall: kiseki_common::time::WallTime {
                    millis_since_epoch: 1,
                    timezone: "UTC".into(),
                },
                quality: kiseki_common::time::ClockQuality::Ntp,
            },
            hashed_key: [n; 32],
            chunk_refs: Vec::new(),
            payload: Vec::new(),
            has_inline_data: false,
        };
        let request = kiseki_log::traits::AppendChunkAndDeltaRequest {
            delta,
            new_chunks: Vec::new(),
            inline_payloads: vec![(kiseki_common::ids::ChunkId([n; 32]), vec![n; bytes])],
        };
        self.log.append_chunk_and_delta(request).await.unwrap();
    }
}

/// `I-SF1`, `I-SF2`: the disk of a voter decides, also if it is another node's.
#[tokio::test(flavor = "multi_thread")]
async fn the_log_has_what_the_disk_of_a_voter_affords() {
    let there = There::new(disk(10)).await;
    there.until(65536, Reason::Normal).await;
    say(&there.of_voter, disk(76));
    there.until(128, Reason::HardLimit).await;
    say(&there.of_voter, disk(60));
    there.until(128, Reason::SoftLimit).await;
    // It rises by itself.
    say(&there.of_voter, disk(10));
    there.until(65536, Reason::Normal).await;
}

/// Somebody else decided: a node that does not lead the shard learns it from the log only.
#[tokio::test(flavor = "multi_thread")]
async fn a_gateway_does_what_the_log_says_before_the_next_look_at_the_disks() {
    let there = There::looking_every(Duration::from_secs(3600), disk(10)).await;
    there.until(65536, Reason::Normal).await;
    let mut config = there.log.shard_health(SHARD).await.unwrap().config;
    config.inline_threshold_bytes = 777;
    let change = there.log.submit_shard_config(SHARD, config);
    change.await.unwrap();
    there.until(777, Reason::Normal).await;
}

/// `I-SF7`.
#[tokio::test(flavor = "multi_thread")]
async fn a_log_that_takes_in_too_much_takes_less_until_that_is_over() {
    let there = There::new(disk(10)).await;
    there.until(65536, Reason::Normal).await;
    for n in 1..=24 {
        there.write_inline(n, 1 << 20).await;
    }
    there.until(128, Reason::LogRate).await;
    there.until(65536, Reason::Normal).await;
}

/// A node whose process hangs takes connections and answers nothing.
#[tokio::test(flavor = "multi_thread")]
async fn who_never_answers_holds_up_nobody() {
    let hangs = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/metrics", hangs.local_addr().unwrap());
    let there = There::beside(Duration::from_secs(1), disk(10), Some(url)).await;
    there.until(65536, Reason::Normal).await;
    say(&there.of_voter, disk(60));
    there.until(128, Reason::SoftLimit).await;
}

/// A shard without a majority takes no change, and is given no second one meanwhile. One that
/// failed is made again.
#[tokio::test]
async fn a_change_that_is_not_taken_is_waited_for_and_made_again() {
    let mut changes = Changes::default();
    assert_eq!(changes.settled(SHARD).await, Some(true), "none");
    let (say, says) = tokio::sync::oneshot::channel();
    let change = tokio::spawn(async move { says.await.unwrap() });
    changes.0.insert(SHARD, change);
    assert_eq!(changes.settled(SHARD).await, None);
    say.send(false).unwrap();
    while !changes.0.get(&SHARD).is_none_or(Change::is_finished) {
        tokio::task::yield_now().await;
    }
    assert_eq!(changes.settled(SHARD).await, Some(false));
    assert_eq!(changes.settled(SHARD).await, Some(true));
}
