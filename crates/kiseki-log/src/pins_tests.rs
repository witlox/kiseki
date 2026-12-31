use super::*;
use crate::raft::state_machine::{ClusterChunkStateEntry, ShardSmInner, ShardStateMachine};
use crate::raft::types::LogResponse;
use crate::raft_store::{LogCommand, NewChunkMeta};
use kiseki_common::ids::ChunkRef;
use kiseki_common::placement_overrides::PlacementOverrides;
use openraft::storage::RaftStateMachine as _;
use openraft::RaftSnapshotBuilder as _;
use std::sync::Arc;

const TENANT: OrgId = OrgId(Uuid::from_u128(7));
const CHUNK: ChunkId = ChunkId([3; 32]);

fn asked(n: u128) -> AskedPin {
    AskedPin {
        id: Uuid::from_u128(n),
        tenant: TENANT,
        namespace: NamespaceId(Uuid::from_u128(1)),
        ttl_ms: 12_000,
    }
}

/// A shard with its log.
struct Shard {
    state: ShardSmInner,
    index: u64,
}

impl Shard {
    fn new() -> Self {
        Self {
            state: ShardSmInner::new(ShardId(Uuid::from_u128(9)), TENANT),
            index: 0,
        }
    }

    fn apply(&mut self, command: &LogCommand) -> LogResponse {
        self.index += 1;
        self.state.apply_command(command, self.index)
    }

    /// An object with this chunk.
    fn create(&mut self, chunk: ChunkId) {
        self.apply(&LogCommand::ChunkAndDelta {
            tenant_id_bytes: *TENANT.0.as_bytes(),
            operation: 0,
            hashed_key: [1; 32],
            chunk_refs: vec![ChunkRef::without_secret(chunk)],
            payload: Vec::new(),
            has_inline_data: false,
            new_chunks: vec![NewChunkMeta {
                chunk_id: chunk.0,
                placement: vec![1, 2, 3],
                original_len: 10,
            }],
            inline_payloads: Vec::new(),
        });
    }

    /// The object's reference is given up. The tip stays.
    fn give_up(&mut self, chunk: ChunkId) -> LogResponse {
        self.apply(&LogCommand::DecrementChunkRefcount {
            tenant_id_bytes: *TENANT.0.as_bytes(),
            chunk_id: chunk.0,
        })
    }

    fn pin(&mut self, n: u128) -> Option<PinEntry> {
        let asked = vec![asked(n)];
        let LogResponse::Pinned(mut made) = self.apply(&LogCommand::MakePins { asked }) else {
            panic!("no pin");
        };
        made.remove(0)
    }

    fn release(&mut self, tenant: OrgId, n: u128) {
        let id = Uuid::from_u128(n);
        let which = vec![(tenant, id)];
        self.apply(&LogCommand::ReleasePins { which });
    }

    fn pass(&mut self, ms: u64) {
        let after = self.state.pins.additions;
        self.apply(&LogCommand::AgePins { after, ms });
    }

    fn row(&self, chunk: ChunkId) -> ClusterChunkStateEntry {
        self.state.chunk_row(&(TENANT, chunk)).unwrap()
    }

    /// Whether the chunk's row says that nobody needs it.
    fn is_free(&self, chunk: ChunkId) -> bool {
        let free = self.row(chunk).tombstoned;
        let needed = self.state.needed_chunks().contains(&chunk);
        assert_ne!(free, needed, "the two ways to ask");
        free
    }

    /// What the reclaim sweep hears of.
    fn told(&mut self) -> Vec<ChunkId> {
        let told = std::mem::take(&mut self.state.newly_tombstoned);
        told.into_iter().map(|(_, chunk)| chunk).collect()
    }

    /// Everybody has applied all that is there.
    fn all_have_passed(&mut self) {
        let position = self.state.tip;
        let consumer = "hydrator".to_owned();
        self.apply(&LogCommand::AdvanceWatermark { consumer, position });
    }

    fn first(&self) -> Option<u64> {
        self.state.deltas().first().map(|d| d.header.sequence.0)
    }
}

/// Clause (I), second line. The tip does not move with the reference, so it cannot tell.
#[test]
fn a_pin_keeps_a_chunk_whose_object_was_deleted_since() {
    let mut shard = Shard::new();
    shard.create(CHUNK);
    assert_eq!(shard.pin(1).unwrap().position, SequenceNumber(1));
    assert_eq!(shard.give_up(CHUNK), LogResponse::DecrementOutcome(false));
    assert!(!shard.is_free(CHUNK));
    assert_eq!(shard.row(CHUNK).refcount, 0);
    assert_eq!(shard.told(), []);
    shard.release(OrgId(Uuid::from_u128(8)), 1);
    assert!(!shard.is_free(CHUNK), "it is not that tenant's pin");
    shard.release(TENANT, 1);
    assert!(shard.is_free(CHUNK));
    // Now its grace begins, on every node.
    assert_eq!(shard.told(), [CHUNK]);
    assert_eq!(shard.told(), []);
}

#[test]
fn a_pin_does_not_keep_what_was_dropped_before_it() {
    let mut shard = Shard::new();
    shard.create(CHUNK);
    shard.give_up(CHUNK);
    assert_eq!(shard.told(), [CHUNK]);
    shard.pin(1).unwrap();
    assert!(shard.is_free(CHUNK));
    // It is used again, and given up again: the pin was there then.
    shard.create(CHUNK);
    assert!(!shard.is_free(CHUNK));
    shard.give_up(CHUNK);
    assert!(!shard.is_free(CHUNK));
    // And once more. What was noted of the first time does not count.
    shard.create(CHUNK);
    shard.release(TENANT, 1);
    assert_eq!(shard.told(), []);
    assert!(!shard.is_free(CHUNK));
}

#[test]
fn the_last_pin_that_keeps_a_chunk_lets_it_go() {
    let mut shard = Shard::new();
    let other = ChunkId([4; 32]);
    shard.create(CHUNK);
    shard.create(other);
    shard.pin(1).unwrap();
    shard.give_up(CHUNK);
    shard.pin(2).unwrap();
    shard.give_up(other);
    shard.release(TENANT, 1);
    assert_eq!(shard.told(), [CHUNK], "the second pin came later");
    assert!(!shard.is_free(other));
    shard.release(TENANT, 2);
    assert_eq!(shard.told(), [other]);
}

/// A drain moves what a pin keeps, as if it had a reference.
#[test]
fn a_chunk_that_only_a_pin_keeps_is_moved() {
    let mut shard = Shard::new();
    shard.create(CHUNK);
    shard.pin(1).unwrap();
    shard.give_up(CHUNK);
    let places = places();
    shard.state.attach_placement_overrides(Arc::clone(&places));
    let relocate = |from, to| LogCommand::RelocateChunkFragment {
        tenant_id_bytes: *TENANT.0.as_bytes(),
        chunk_id: CHUNK.0,
        slot: 0,
        from,
        to,
    };
    assert_eq!(
        shard.apply(&relocate(1, 5)),
        LogResponse::DecrementOutcome(true)
    );
    assert_eq!(shard.row(CHUNK).placement, [5, 2, 3]);
    assert_eq!(places.get(&CHUNK), Some(vec![5, 2, 3]));
    shard.release(TENANT, 1);
    assert_eq!(
        shard.apply(&relocate(5, 6)),
        LogResponse::DecrementOutcome(false)
    );
}

/// By the leader's clock, which may only be added up.
#[test]
fn a_pin_ends_when_its_time_is_over_and_not_before() {
    let mut shard = Shard::new();
    shard.create(CHUNK);
    shard.pin(1).unwrap();
    shard.give_up(CHUNK);
    // It covers time from before the pin.
    shard.pass(100_000);
    assert!(!shard.is_free(CHUNK));
    shard.pass(12_000);
    assert!(!shard.is_free(CHUNK));
    // Two leaders have counted the same time, or one has sent it twice.
    let after = shard.state.pins.additions - 1;
    shard.apply(&LogCommand::AgePins { after, ms: 5000 });
    let after = after + 2;
    shard.apply(&LogCommand::AgePins { after, ms: 5000 });
    assert!(!shard.is_free(CHUNK));
    shard.pass(1);
    assert!(shard.is_free(CHUNK));
    assert_eq!(shard.told(), [CHUNK]);
    assert_eq!(shard.state.pins.get(&Uuid::from_u128(1)), None);
}

#[test]
fn no_pin_holds_longer_than_five_minutes() {
    let mut shard = Shard::new();
    let long = AskedPin {
        ttl_ms: u64::MAX,
        ..asked(1)
    };
    let made = shard.apply(&LogCommand::MakePins { asked: vec![long] });
    let LogResponse::Pinned(made) = made else {
        panic!("{made:?}");
    };
    assert_eq!(made[0].as_ref().unwrap().asked.ttl_ms, 300_000);
}

/// `I-L4`: a pin is a consumer at its position. Another node may answer by it for a while after
/// its end.
#[test]
fn the_log_is_not_pruned_past_a_pin() {
    let mut shard = Shard::new();
    for n in 1..=3 {
        shard.create(ChunkId([n; 32]));
    }
    shard.pin(1).unwrap();
    for n in 4..=6 {
        shard.create(ChunkId([n; 32]));
    }
    shard.all_have_passed();
    assert_eq!(shard.first(), Some(3));
    assert_eq!(shard.state.gc_boundary(), Some(SequenceNumber(3)));
    shard.release(TENANT, 1);
    // The first covers time from before the end.
    for ms in [100_000, 10_000] {
        shard.pass(ms);
        shard.all_have_passed();
        assert_eq!(shard.first(), Some(3));
    }
    shard.pass(1);
    shard.all_have_passed();
    assert_eq!(shard.first(), Some(6));
    assert_eq!(
        shard.state.pins.counting(),
        None,
        "nothing is left to count"
    );
}

/// Half of what is free is the most that a tenant gets.
#[test]
fn a_tenant_leaves_room_for_others() {
    let mut pins = Pins::default();
    let mut index = 0;
    let mut make = |pins: &mut Pins, tenant: u128, n: u128| {
        index += 1;
        let asked = AskedPin {
            tenant: OrgId(Uuid::from_u128(tenant)),
            ..asked(tenant << 32 | n)
        };
        let at = || (SequenceNumber(1), ([0; 32], [255; 32]), Vec::new());
        pins.make(asked, at, index)
    };
    let mut all = |pins: &mut Pins, tenant| {
        (0..2000)
            .take_while(|n| make(pins, tenant, *n).is_some())
            .count()
    };
    assert_eq!(all(&mut pins, 1), 512);
    assert_eq!(all(&mut pins, 2), 256);
    assert_eq!(all(&mut pins, 1), 512, "the same again are the same");
    for tenant in 3..2000 {
        all(&mut pins, tenant);
    }
    assert_eq!(pins.iter().count(), MOST_PINS - 1);
    // Nobody gets the pin of another tenant by its id.
    let theirs = pins.iter().next().unwrap().asked;
    let at = || (SequenceNumber(1), ([0; 32], [255; 32]), Vec::new());
    let mine = AskedPin {
        tenant: TENANT,
        ..theirs
    };
    assert_eq!(pins.make(mine, at, 9999), None);
}

fn places() -> Arc<PlacementOverrides> {
    Arc::new(PlacementOverrides::beside(|_| vec![1, 2, 3]))
}

/// The bytes of `from`'s snapshot, as `change` leaves them, become the state of `to`.
async fn installed(from: &Shard, to: Shard, change: impl FnOnce(&mut Vec<u8>)) -> Shard {
    let mut state = Shard::new().state;
    state.pins = from.state.pins.clone();
    state.tip = from.state.tip;
    state.cluster_chunk_state = from.state.cluster_chunk_state.clone();
    state.born = from.state.born.clone();
    let machine = |state| ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(state)));
    let snapshot = machine(state).build_snapshot().await.unwrap();
    let mut data = snapshot.snapshot.into_inner();
    change(&mut data);
    let there = Arc::new(parking_lot::Mutex::new(to.state));
    let mut machine = ShardStateMachine::new(Arc::clone(&there));
    let done = machine.install_snapshot(&snapshot.meta, std::io::Cursor::new(data));
    done.await.unwrap();
    let state = std::mem::replace(&mut *there.lock(), Shard::new().state);
    let index = from.index;
    Shard { state, index }
}

/// A chunk that is not at its computed place has to be found by the node's index as long as a
/// pin keeps it, and not longer.
#[tokio::test]
async fn a_node_that_gets_the_state_whole_knows_where_kept_chunks_are() {
    let mut shard = Shard::new();
    shard.create(CHUNK);
    let row = shard.state.cluster_chunk_state.get_mut(&(TENANT, CHUNK));
    row.unwrap().placement = vec![4, 5, 6];
    shard.pin(1).unwrap();
    shard.give_up(CHUNK);

    let mut behind = Shard::new();
    let here = places();
    behind.state.attach_placement_overrides(Arc::clone(&here));
    let behind = installed(&shard, behind, |_| ()).await;
    assert_eq!(here.get(&CHUNK), Some(vec![4, 5, 6]));

    shard.release(TENANT, 1);
    installed(&shard, behind, |_| ()).await;
    assert_eq!(here.get(&CHUNK), None);
}

/// What a server wrote that had no pins yet.
#[tokio::test]
async fn a_snapshot_without_pins_is_read() {
    let mut shard = Shard::new();
    shard.create(CHUNK);
    let of = ShardId(Uuid::from_u128(5));
    let at = SequenceNumber(1);
    let whole = false;
    shard.state.born = vec![crate::splitting::Born {
        of,
        cut: at,
        at,
        whole,
    }];
    // The leases and the counts come after the pins.
    let mut none = postcard::to_stdvec(&shard.state.pins).unwrap();
    none.extend(postcard::to_stdvec(&shard.state.leases).unwrap());
    none.extend(postcard::to_stdvec(&shard.state.counts).unwrap());
    let mut to = Shard::new();
    to.pin(1).unwrap();
    let cut = |data: &mut Vec<u8>| {
        assert!(data.ends_with(&none));
        data.truncate(data.len() - none.len());
    };
    let to = installed(&shard, to, cut).await;
    assert_eq!(to.state.pins, Pins::default());
    assert_eq!(to.state.born, shard.state.born);
    assert_eq!(to.state.tip, shard.state.tip);
}

/// What a server wrote that had pins but no leases yet.
#[tokio::test]
async fn a_snapshot_without_leases_is_read() {
    let mut shard = Shard::new();
    shard.create(CHUNK);
    shard.pin(1).unwrap();
    let mut none = postcard::to_stdvec(&shard.state.leases).unwrap();
    none.extend(postcard::to_stdvec(&shard.state.counts).unwrap());
    let cut = |data: &mut Vec<u8>| {
        assert!(data.ends_with(&none));
        data.truncate(data.len() - none.len());
    };
    let to = installed(&shard, Shard::new(), cut).await;
    assert_eq!(to.state.pins, shard.state.pins);
    assert_eq!(to.state.leases, shard.state.leases);
}

/// Of the pins that ended, only those count that hold the log back longer than another one.
#[test]
fn many_ended_pins_leave_little_behind() {
    let mut shard = Shard::new();
    shard.create(CHUNK);
    for n in 1..=100 {
        shard.pin(n).unwrap();
        shard.release(TENANT, n);
    }
    assert_eq!(shard.state.pins.ended.len(), 1);
    // One lower down holds it back for longer than those above it.
    shard.pin(101).unwrap();
    shard.create(ChunkId([4; 32]));
    shard.pin(102).unwrap();
    shard.release(TENANT, 102);
    assert_eq!(shard.state.pins.ended.len(), 2);
    shard.release(TENANT, 101);
    assert_eq!(shard.state.pins.ended.len(), 1);
    assert_eq!(shard.state.pins.bound(SequenceNumber(9)), SequenceNumber(1));
}

/// The one that was made first keeps the most. When it ends, what only it kept is free, and
/// what the next one keeps is not.
#[test]
fn each_pin_keeps_what_was_dropped_after_it() {
    let mut shard = Shard::new();
    let chunks = [1, 2, 3].map(|n| ChunkId([n; 32]));
    for (n, chunk) in (1..).zip(chunks) {
        shard.create(chunk);
        shard.pin(n).unwrap();
        shard.give_up(chunk);
    }
    let free = |shard: &Shard| chunks.map(|chunk| shard.is_free(chunk));
    shard.release(TENANT, 2);
    assert_eq!(free(&shard), [false; 3]);
    shard.release(TENANT, 1);
    assert_eq!(free(&shard), [true, true, false]);
    assert_eq!(shard.told(), chunks[..2]);
    shard.release(TENANT, 3);
    assert_eq!(free(&shard), [true; 3]);
}

/// A node that gets the state whole goes on as the others.
#[tokio::test]
async fn a_snapshot_has_the_pins() {
    let mut shard = Shard::new();
    shard.create(CHUNK);
    shard.pin(1).unwrap();
    shard.give_up(CHUNK);
    shard.pin(2).unwrap();
    shard.release(TENANT, 2);
    shard.pass(5);
    let (pins, index) = (shard.state.pins.clone(), shard.index);
    let machine = |state| ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(state)));
    let snapshot = machine(shard.state).build_snapshot().await.unwrap();
    let there = Arc::new(parking_lot::Mutex::new(Shard::new().state));
    let mut to = ShardStateMachine::new(Arc::clone(&there));
    let installed = to.install_snapshot(&snapshot.meta, snapshot.snapshot);
    installed.await.unwrap();
    let state = std::mem::replace(&mut *there.lock(), Shard::new().state);
    assert_eq!(state.pins, pins);
    let mut copy = Shard { state, index };
    assert!(!copy.is_free(CHUNK));
    copy.release(TENANT, 1);
    assert!(copy.is_free(CHUNK));
}
