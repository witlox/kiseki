use super::*;

use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::Mutex;

use kiseki_common::cluster_nodes::NodeAddresses;
use kiseki_common::ids::NodeId;
use kiseki_log::old_keys::StillOld;
use kiseki_log::shard::ShardConfig;

use crate::cluster_control::commands::ControlCommand;
use crate::cluster_control::NoopApplyHook;
use crate::first_touch::tests::control_with;
use crate::reseal::tests::{retiring, walk, There};
use crate::small_reclaim::tests::SHARD;

/// Of the rows in [`crate::small_reclaim::tests::Log`].
const LIVING: OrgId = OrgId(uuid::Uuid::from_u128(5));
const SHREDDED: OrgId = OrgId(uuid::Uuid::from_u128(6));

const SOON: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Said {
    counts: Mutex<Vec<Counted>>,
    is_away: Mutex<bool>,
    asked: AtomicU64,
}

#[async_trait]
impl Counts for Said {
    async fn say(&self, counted: Counted) -> Result<(), String> {
        self.asked.fetch_add(1, SeqCst);
        if *self.is_away.lock().unwrap() {
            return Err("no leader".into());
        }
        self.counts.lock().unwrap().push(counted);
        Ok(())
    }
}

#[derive(Default)]
struct Files(Mutex<Option<Closed>>);

#[async_trait]
impl Leftovers for Files {
    async fn look(&self) -> Result<Closed, String> {
        self.0.lock().unwrap().ok_or_else(|| "a bad disk".into())
    }
}

fn closed(unexplained: u64, going: u64) -> Closed {
    Closed { unexplained, going }
}

struct Node {
    there: There,
    said: Arc<Said>,
    files: Arc<Files>,
    status: Arc<KeyStatus>,
    seen: watch::Sender<Option<Seen>>,
    request: Retiring,
}

/// Has chunks 1 and 10 under epoch 1.
async fn node() -> Node {
    let (there, _) = walk(&[]).await;
    let said = Arc::new(Said::default());
    let files = Arc::new(Files(Mutex::new(Some(closed(0, 0)))));
    let (tx, seen) = watch::channel(None);
    let status = Arc::<KeyStatus>::default();
    Counting {
        chunks: Arc::clone(&there.chunks),
        log: Arc::clone(&there.log) as _,
        sealing: Arc::clone(&there.keys) as _,
        hosts: Arc::new(|| vec![SHARD]),
        leftovers: Arc::clone(&files) as _,
        seen,
        counts: Arc::clone(&said) as _,
        status: Arc::clone(&status),
        between: Duration::from_millis(5),
    }
    .spawn();
    Node {
        there,
        said,
        files,
        status,
        seen: tx,
        request: retiring(1),
    }
}

/// Something that a shard's log still has.
fn old_log() -> StillOld {
    StillOld {
        in_state: 1,
        ..StillOld::default()
    }
}

fn nothing() -> Left {
    Left {
        small: Some(0),
        ..Left::default()
    }
}

impl Node {
    fn sees(&self, began_ms: u64, left: Left) {
        let request = self.request;
        self.seen.send_replace(Some(Seen {
            request,
            began_ms,
            left,
        }));
    }

    async fn loses(&self, n: u8) {
        let chunks = &self.there.chunks;
        chunks.decrement_refcount(&ChunkId([n; 32])).await.unwrap();
        assert_eq!(chunks.gc().await, 1);
    }

    async fn says(&self, found: KeyCount) -> Counted {
        let begin = Instant::now();
        loop {
            let last = self.said.counts.lock().unwrap().last().copied();
            if let Some(last) = last.filter(|last| last.found == found) {
                assert_eq!(last.retirement, self.request.id);
                return last;
            }
            assert!(begin.elapsed() < SOON, "{last:?}, not {found:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// What it counts itself, and what the worker of step 5 has seen.
#[tokio::test]
async fn a_node_says_what_its_disks_have() {
    let node = node().await;
    let living = [1, 10].map(|n| (ChunkId([n; 32]), true));
    *node.there.log.chunks.lock().unwrap() = living.to_vec();
    let mut found = KeyCount {
        parts: 2,
        ..KeyCount::default()
    };
    node.sees(5, nothing());
    assert_eq!(node.says(found).await.began_ms, 5);

    // The rest of it, one after the other.
    let left = Left {
        shards: vec![(SHARD, Some(old_log()))],
        ..Left::default()
    };
    node.sees(6, left);
    found.logs = 1;
    node.says(found).await;
    let left = Left {
        small: Some(3),
        of_shredded: 2,
        ..Left::default()
    };
    node.sees(7, left);
    (found.logs, found.small, found.of_shredded) = (0, 3, 2);
    node.says(found).await;
    *node.files.0.lock().unwrap() = Some(closed(4, 0));
    found.leftovers = 4;
    node.says(found).await;

    node.sees(8, nothing());
    *node.files.0.lock().unwrap() = Some(closed(0, 0));
    for n in [1, 10] {
        node.loses(n).await;
    }
    let last = node.says(KeyCount::default()).await;
    assert!(last.found.is_nothing());
    assert_eq!(last.began_ms, 8);
}

/// What could not be looked at may have anything.
#[tokio::test]
async fn a_count_that_lacks_something_has_failed() {
    let node = node().await;
    for n in [1, 10] {
        node.loses(n).await;
    }
    let failed = KeyCount {
        failed: true,
        ..KeyCount::default()
    };
    // The pass came to nothing.
    node.sees(5, Left::default());
    node.says(failed).await;
    node.sees(6, nothing());
    node.says(KeyCount::default()).await;
    let left = Left {
        shards: vec![(SHARD, None)],
        ..Left::default()
    };
    node.sees(7, left);
    node.says(failed).await;
    // Another one has something all the same.
    let left = Left {
        shards: vec![(SHARD, None), (SHARD, Some(old_log()))],
        ..Left::default()
    };
    node.sees(8, left);
    node.says(KeyCount { logs: 1, ..failed }).await;
    node.sees(9, nothing());
    node.says(KeyCount::default()).await;
    *node.files.0.lock().unwrap() = None;
    node.says(failed).await;
}

/// A node that starts again has not found anything. Nobody may take its word for a yes or a no.
#[tokio::test]
async fn what_is_not_known_yet_is_not_something() {
    let node = node().await;
    for n in [1, 10] {
        node.loses(n).await;
    }
    let failed = KeyCount {
        failed: true,
        ..KeyCount::default()
    };
    // Its logs have nothing, and old writes can still come.
    let undecided = Left {
        shards: vec![(SHARD, Some(StillOld::default()))],
        ..Left::default()
    };
    // Or its snapshot can have any, for all that the member knows.
    let guess = StillOld {
        in_snapshot: true,
        is_guess: true,
        ..StillOld::default()
    };
    let unread = Left {
        shards: vec![(SHARD, Some(guess))],
        ..Left::default()
    };
    let on_their_way = Left {
        small: Some(1),
        is_guess: true,
        ..Left::default()
    };
    for (n, left) in [(5, undecided), (7, unread), (9, on_their_way)] {
        node.sees(n, left);
        assert!(!node.says(failed).await.found.is_something());
        node.sees(n + 1, nothing());
        node.says(KeyCount::default()).await;
    }
    // The files of a split that was given up are being deleted.
    *node.files.0.lock().unwrap() = Some(closed(0, 2));
    node.says(failed).await;
}

/// What a keyserver hears that is to destroy the keys: this node's own last yes or no, and how old
/// it is.
#[tokio::test]
async fn a_node_gives_a_keyserver_its_own_last_count() {
    let node = node().await;
    let id = node.request.id;
    let last = || node.status.last_count(id);
    assert_eq!(last(), None, "it has just started");
    let began = wall_clock_ms() - 7_200_000;
    node.sees(began, nothing());
    let some = KeyCount {
        parts: 2,
        ..KeyCount::default()
    };
    node.says(some).await;
    assert!(!last().unwrap().has_nothing);
    for n in [1, 10] {
        node.loses(n).await;
    }
    node.sees(began + 1, nothing());
    node.says(KeyCount::default()).await;
    let count = last().unwrap();
    assert!(count.has_nothing);
    assert!((7_190_000..7_290_000).contains(&count.age_ms), "{count:?}");
    let other = uuid::Uuid::from_u128(99);
    assert_eq!(node.status.last_count(other), None, "of another retirement");
    // One that came to nothing leaves what was known, and that gets older.
    node.sees(began + 3_600_000, Left::default());
    let failed = KeyCount {
        failed: true,
        ..KeyCount::default()
    };
    node.says(failed).await;
    let later = last().unwrap();
    assert!(
        later.has_nothing && later.age_ms >= count.age_ms,
        "{later:?}"
    );
}

/// A clock that was put back makes no count younger.
#[test]
fn a_count_gets_older_whatever_the_clock_says() {
    let status = KeyStatus::default();
    let counted = Counted {
        retirement: uuid::Uuid::from_u128(1),
        began_ms: wall_clock_ms() + 60_000,
        found: KeyCount::default(),
    };
    status.counts(counted);
    std::thread::sleep(Duration::from_millis(20));
    let count = status.last_count(counted.retirement).unwrap();
    assert!(count.age_ms >= 20, "{count:?}");
}

/// Those that hold data, each with its address where it has one, and no others.
#[tokio::test]
async fn a_node_gives_a_keyserver_the_nodes_that_it_knows() {
    let status = KeyStatus::default();
    let id = uuid::Uuid::from_u128(1);
    let at = [(1, "n1:9100".to_owned()), (9, "gone:9100".to_owned())];
    let some = crate::cluster_nodes::answering(at[1..].to_vec()).who_can_have();
    let at = crate::cluster_nodes::answering(at).who_can_have();
    let alone = status.left(id, 1, &at).await;
    assert!(alone.unwrap_err().contains("no control plane"));
    let control = control_with(Arc::new(NoopApplyHook), None).await;
    let (there, _) = walk(&[]).await;
    let _ = status
        .cluster
        .set((Arc::clone(&control), Arc::clone(&there.keys) as _));
    for (at, addr) in [(&at, "n1:9100"), (&some, "")] {
        let said = status.left(id, 4, at).await.unwrap();
        assert_eq!((said.node_id, said.last_count), (4, None));
        let named = said.nodes.iter().map(|n| (n.node_id, n.addr.as_str()));
        assert_eq!(named.collect::<Vec<_>>(), [(1, addr)]);
    }
    // One that cannot tell whether its copy is the last word does not speak.
    control.raft().shutdown().await.unwrap();
    assert!(status.left(id, 4, &at).await.is_err());
}

/// Nobody can read them, with the key or without. One that a living tenant has too counts.
#[tokio::test]
async fn parts_of_shredded_tenants_are_apart() {
    let node = node().await;
    let log = &node.there.log;
    *node.there.keys.shredded_one.lock().unwrap() = Some(SHREDDED);
    // Chunk 10 has no row at all.
    *log.of_another.lock().unwrap() = vec![ChunkId([1; 32])];
    node.sees(5, nothing());
    let mut found = KeyCount {
        parts: 1,
        of_shredded: 1,
        ..KeyCount::default()
    };
    node.says(found).await;
    node.loses(10).await;
    found.parts = 0;
    assert!(node.says(found).await.found.is_nothing());

    log.chunks.lock().unwrap().push((ChunkId([1; 32]), true));
    (found.parts, found.of_shredded) = (1, 0);
    node.sees(5 + SAYS_AGAIN_MS, nothing());
    node.says(found).await;
}

/// It says so once, and once more when its last word gets old. One that nobody took is said again.
#[tokio::test]
async fn a_node_says_the_same_again_only_after_a_while() {
    let node = node().await;
    let said = || node.said.counts.lock().unwrap().len();
    *node.said.is_away.lock().unwrap() = true;
    node.sees(5, nothing());
    let begin = Instant::now();
    while node.said.asked.load(SeqCst) < 3 {
        assert!(begin.elapsed() < SOON);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    *node.said.is_away.lock().unwrap() = false;
    let found = KeyCount {
        parts: 2,
        ..KeyCount::default()
    };
    node.says(found).await;
    for later in 6..12 {
        node.sees(later, nothing());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(said(), 1);
    node.sees(5 + SAYS_AGAIN_MS, nothing());
    while said() < 2 {
        assert!(begin.elapsed() < SOON);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(node.says(found).await.began_ms, 5 + SAYS_AGAIN_MS);
}

#[derive(Default)]
struct Group(Mutex<Vec<(uuid::Uuid, bool)>>);

#[async_trait]
impl KeyGroup for Group {
    async fn hears(&self, retirement: uuid::Uuid, has_nothing: bool) -> Result<(), String> {
        self.0.lock().unwrap().push((retirement, has_nothing));
        Ok(())
    }
}

impl Group {
    async fn has_heard(&self, all: &[(uuid::Uuid, bool)]) {
        let begin = Instant::now();
        while *self.0.lock().unwrap() != all {
            assert!(begin.elapsed() < SOON, "{:?}", self.0.lock().unwrap());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // And nothing more.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*self.0.lock().unwrap(), all);
    }
}

/// The leader of the control plane tells the key group when it changes, for the retirement that
/// goes on. A node that does not lead says nothing.
#[tokio::test]
async fn the_key_group_hears_what_all_nodes_have() {
    let control = control_with(Arc::new(NoopApplyHook), None).await;
    let (there, _) = walk(&[]).await;
    let group = Arc::new(Group::default());
    let other = Arc::new(Group::default());
    for (node, group) in [(1, &group), (2, &other)] {
        Deciding {
            control: Arc::clone(&control),
            node,
            sealing: Arc::clone(&there.keys) as _,
            retiring: there.retiring.subscribe(),
            group: Arc::clone(group) as _,
            between: Duration::from_millis(5),
        }
        .spawn();
    }
    let says = |retirement, found| {
        let counted = Counted {
            retirement,
            began_ms: wall_clock_ms(),
            found,
        };
        let node = NodeId(1);
        let control = Arc::clone(&control);
        async move {
            let command = ControlCommand::RecordKeyCount {
                node,
                counted,
                at_ms: counted.began_ms,
            };
            control.submit(command).await.unwrap();
        }
    };
    let (request, before) = (retiring(1), retiring(1));
    says(before.id, KeyCount::default()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    there.retiring.send_replace(Some(request));
    // The count is that of another one, so nobody knows anything.
    group.has_heard(&[]).await;
    says(request.id, KeyCount::default()).await;
    let mut all = vec![(request.id, true)];
    group.has_heard(&all).await;
    let left = KeyCount {
        small: 1,
        ..KeyCount::default()
    };
    says(request.id, left).await;
    all.push((request.id, false));
    group.has_heard(&all).await;
    assert!(other.0.lock().unwrap().is_empty());
}

/// Only those of shards that were given up, or merged and closed, go. The others count and stay.
#[tokio::test(flavor = "multi_thread")]
async fn the_files_of_a_shard_that_is_gone_go() {
    let dir = tempfile::tempdir().unwrap();
    let id = |n| ShardId(uuid::Uuid::from_u128(n));
    let shards = kiseki_log::RaftShardStore::new(
        1,
        std::collections::BTreeMap::new(),
        Some(dir.path().to_path_buf()),
    );
    let shards = Arc::new(shards);
    for shard in [id(1), id(2), id(3), id(4)] {
        let config = ShardConfig::default();
        shards.create_shard(shard, LIVING, NodeId(1), config, None);
    }
    shards.retire_shard(id(2));
    shards.retire_shard(id(3));
    shards.retire_shard(id(4));
    let control = control_with(Arc::new(NoopApplyHook), None).await;
    control.state().given_up_for_tests(id(2)).await;
    control.state().closed_for_tests(id(4)).await;
    let files = OnThisDisk {
        shards: Arc::clone(&shards),
        control,
        opener: Arc::new(ShardStoreApplyHook::new(Arc::clone(&shards), 1)),
    };
    let found = |unexplained, going| Ok(closed(unexplained, going));
    assert_eq!(files.look().await, found(1, 2));
    let begin = Instant::now();
    while files.look().await != found(1, 0) {
        assert!(begin.elapsed() < SOON);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let left = shards.leftovers().unwrap();
    assert_eq!(left.keys().collect::<Vec<_>>(), [&id(3).0]);
    // Its runtime must not end in async code.
    std::mem::forget(shards);
}

/// For `kiseki-admin keys status`.
#[tokio::test]
async fn the_status_names_the_nodes_and_what_they_have() {
    let status = KeyStatus::default();
    assert!(status.json().await.is_null());
    let request = retiring(1);
    status.said.store(Some(Arc::new(SystemKeyRetirement {
        id: request.id.as_bytes().to_vec(),
        up_to: 1,
        by: "an admin".into(),
        reason: "each quarter".into(),
        ..SystemKeyRetirement::default()
    })));
    let alone = status.json().await;
    assert_eq!(alone["up_to"], 1);
    assert!(alone["why"].as_str().unwrap().contains("a server alone"));

    let control = control_with(Arc::new(NoopApplyHook), None).await;
    let (there, _) = walk(&[]).await;
    let sealing = Arc::clone(&there.keys) as _;
    let _ = status.cluster.set((Arc::clone(&control), sealing));
    let all = status.json().await;
    assert_eq!(all["waits_for_words_only"], true);
    assert_eq!(all["nodes"][0]["state"], "not known");
    let found = KeyCount {
        parts: 7,
        ..KeyCount::default()
    };
    let counted = Counted {
        retirement: request.id,
        began_ms: wall_clock_ms(),
        found,
    };
    let node = NodeId(1);
    let command = ControlCommand::RecordKeyCount {
        node,
        counted,
        at_ms: counted.began_ms,
    };
    control.submit(command).await.unwrap();
    let all = status.json().await;
    assert_eq!(all["waits_for_words_only"], false);
    assert_eq!(all["nodes"][0]["chunk_parts"], 7);
}

/// A key that a node still needs is not given up because the node came late (`I-K6`).
#[tokio::test]
async fn a_node_that_came_later_is_asked_what_it_has() {
    let nodes = crate::cluster_nodes::numbered([1, 2]);
    let control = control_with(Arc::new(NoopApplyHook), None).await;
    let holds = async || super::super::who_can_hold(&nodes, 4, Some(&control)).await;
    assert_eq!(holds().await, [1, 2, 4]);
    nodes.replace((2..=3).map(|id| (id, NodeAddresses::default())).collect());
    // Node 1 votes in the control plane.
    assert_eq!(holds().await, [1, 2, 3, 4]);
}
