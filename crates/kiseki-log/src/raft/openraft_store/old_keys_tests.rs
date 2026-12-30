//! What a member still has under old system keys (ADR-003 Rev 3, step 5), with its Raft log and
//! its snapshot on a disk.

use std::collections::HashMap;
use std::path::Path;

use kiseki_common::inline_store::{InlineKey, InlineStore};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::aead::Aead;
use kiseki_crypto::delta_payload::seal_delta_payload;
use kiseki_crypto::keys::{SystemMasterKey, TenantKek};

use kiseki_crypto::envelope::Envelope;

use super::*;
use crate::raft_store::{IncorporateItem, InlinePayloadEntry};
use crate::traits::HYDRATOR_CONSUMER;

const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(0x365));
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));

#[derive(Default)]
struct Bytes(std::sync::Mutex<HashMap<InlineKey, Vec<u8>>>);

impl InlineStore for Bytes {
    fn put(&self, key: &InlineKey, data: &[u8]) -> std::io::Result<bool> {
        Ok(self.0.lock().unwrap().insert(*key, data.to_vec()).is_none())
    }
    fn get(&self, key: &InlineKey) -> std::io::Result<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn delete(&self, key: &InlineKey) -> std::io::Result<bool> {
        Ok(self.0.lock().unwrap().remove(key).is_some())
    }
}

fn payload(epoch: u64) -> Vec<u8> {
    let master = SystemMasterKey::new([0x11; 32], KeyEpoch(epoch));
    let kek = TenantKek::new([0x22; 32], KeyEpoch(1));
    seal_delta_payload(&Aead::new(), &master, &kek, b"a name").unwrap()
}

fn object(epoch: u64) -> Vec<u8> {
    let sealed = Envelope {
        chunk_id: kiseki_common::ids::ChunkId([9; 32]),
        ciphertext: vec![1; 8],
        auth_tag: [0; 16],
        nonce: [0; 12],
        system_epoch: KeyEpoch(epoch),
        tenant_epoch: None,
        tenant_wrapped_material: None,
    };
    postcard::to_stdvec(&sealed).unwrap()
}

fn append(payload: Vec<u8>, has_inline_data: bool) -> LogCommand {
    LogCommand::AppendDelta {
        tenant_id_bytes: *TENANT.0.as_bytes(),
        operation: OperationType::Create.code(),
        hashed_key: [3; 32],
        chunk_refs: Vec::new(),
        payload,
        has_inline_data,
    }
}

async fn open(dir: &Path, bytes: &Arc<Bytes>, is_new: bool) -> OpenRaftLogStore {
    let peers = BTreeMap::from([(1, "127.0.0.1:1".to_owned())]);
    let bytes = Arc::clone(bytes) as _;
    let store = OpenRaftLogStore::new(1, SHARD, TENANT, &peers, Some(dir), Some(bytes));
    let store = store.await.unwrap();
    if is_new {
        store.initialize_membership(&peers).await.unwrap();
    }
    let soon = Some(std::time::Duration::from_secs(20));
    let led = store.raft.wait(soon);
    led.current_leader(1, "elected").await.unwrap();
    // The entry of its term.
    let begin = std::time::Instant::now();
    while store
        .commit(LogCommand::SetMaintenance { enabled: false })
        .await
        .is_err()
    {
        assert!(begin.elapsed().as_secs() < 20);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    store
}

async fn tip(store: &OpenRaftLogStore) -> SequenceNumber {
    store.current_tip().await
}

/// Every consumer has all.
async fn consumed(store: &OpenRaftLogStore) {
    let at = tip(store).await;
    store
        .advance_watermark(HYDRATOR_CONSUMER, at)
        .await
        .unwrap();
}

/// Asked again and again, while the consumers go on.
async fn lets_all_go(store: &OpenRaftLogStore, up_to: u64) {
    let begin = std::time::Instant::now();
    loop {
        let left = store.let_go(up_to, true).await.unwrap();
        if left.is_nothing() {
            return;
        }
        assert!(begin.elapsed().as_secs() < 20, "{left:?}");
        consumed(store).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// What is in the Raft log on the disk, and in the snapshot.
fn on_disk(store: &OpenRaftLogStore, dir: &Path, needle: &[u8]) -> (bool, bool) {
    let has = |bytes: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    let entries = store.entries.as_ref().unwrap();
    let entries = entries.read_apart(0, u64::MAX, usize::MAX).unwrap();
    let in_log = entries.iter().any(|entry| match &entry.payload {
        openraft::EntryPayload::Normal(command) => has(&postcard::to_stdvec(command).unwrap()),
        _ => false,
    });
    let path = super::on_disk(dir, SHARD).unwrap().0;
    let in_snapshot = std::fs::read(path).is_ok_and(|bytes| has(&bytes));
    (in_log, in_snapshot)
}

/// The state, the snapshot and the raw log have it at first. The last entry stays until another
/// one comes, and here nobody writes any more.
#[tokio::test]
async fn a_shard_that_nobody_writes_to_lets_go_of_what_is_old() {
    let (dir, bytes) = (tempfile::tempdir().unwrap(), Arc::new(Bytes::default()));
    let store = open(dir.path(), &bytes, true).await;
    // Not all keys are this shard's.
    let range = LogCommand::UpdateShardRange {
        range_start: [1; 32],
        range_end: [0xFF; 32],
    };
    store.commit(range).await.unwrap();
    let (first, last) = (payload(1), payload(1));
    store.commit(append(first.clone(), false)).await.unwrap();
    // This one's bytes are not in the state itself.
    store.commit(append(last.clone(), true)).await.unwrap();
    store.raft.trigger().snapshot().await.unwrap();

    let left = store.let_go(1, true).await.unwrap();
    assert_eq!(
        (left.in_state, left.in_snapshot, left.in_log),
        (2, true, true)
    );
    assert!(left.is_something());
    let nothing = store
        .state()
        .await
        .deltas()
        .last()
        .unwrap()
        .header
        .operation;
    assert_eq!(nothing, OperationType::Nothing);
    let at = tip(&store).await;
    // It says this once, however often it is asked.
    store.let_go(1, true).await.unwrap();
    assert_eq!(tip(&store).await, at);

    lets_all_go(&store, 1).await;
    assert_eq!(tip(&store).await, at);
    for old in [&first, &last] {
        assert_eq!(on_disk(&store, dir.path(), old), (false, false));
    }
    assert!(bytes.0.lock().unwrap().is_empty());

    // And so it is after a restart.
    store.shutdown().await;
    let store = open(dir.path(), &bytes, false).await;
    // It has to look anew, and that it does not know yet is nothing that it has found.
    let left = store.let_go(1, true).await.unwrap();
    assert_eq!((left.in_state, left.in_snapshot), (0, true));
    assert!(!left.is_nothing() && !left.is_something(), "{left:?}");
    lets_all_go(&store, 1).await;
}

/// It stays while a consumer lacks it, however often the member is asked.
#[tokio::test]
async fn what_a_consumer_lacks_stays() {
    let (dir, bytes) = (tempfile::tempdir().unwrap(), Arc::new(Bytes::default()));
    let store = open(dir.path(), &bytes, true).await;
    store
        .advance_watermark(HYDRATOR_CONSUMER, SequenceNumber(0))
        .await
        .unwrap();
    let old = payload(1);
    store.commit(append(old.clone(), false)).await.unwrap();
    store.commit(append(payload(2), false)).await.unwrap();
    for _ in 0..5 {
        let left = store.let_go(1, true).await.unwrap();
        assert_eq!((left.in_state, left.in_log), (1, true));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let first = store
        .state()
        .await
        .deltas()
        .first()
        .unwrap()
        .payload
        .ciphertext
        .clone();
    assert_eq!(first, old);
}

/// Payloads and small objects of a later epoch are no reason for anything.
#[tokio::test]
async fn what_is_under_a_later_key_stays() {
    let (dir, bytes) = (tempfile::tempdir().unwrap(), Arc::new(Bytes::default()));
    let store = open(dir.path(), &bytes, true).await;
    store.commit(append(payload(1), false)).await.unwrap();
    let new = payload(2);
    store.commit(append(new.clone(), false)).await.unwrap();
    let at = tip(&store).await;
    lets_all_go(&store, 1).await;
    assert_eq!(tip(&store).await, at);
    assert!(on_disk(&store, dir.path(), &new).1);
    assert_eq!(store.let_go(2, true).await.unwrap().in_state, 1);
}

/// One that comes after the member had none, and leaves the state before anybody looks: the
/// snapshot from between has it. Raft may have dropped the entry by then.
#[tokio::test]
async fn one_that_came_and_went_is_noticed() {
    for is_purged in [false, true] {
        one_comes_and_goes(is_purged).await;
    }
}

async fn one_comes_and_goes(is_purged: bool) {
    let (dir, bytes) = (tempfile::tempdir().unwrap(), Arc::new(Bytes::default()));
    let store = open(dir.path(), &bytes, true).await;
    store.commit(append(payload(2), false)).await.unwrap();
    lets_all_go(&store, 1).await;

    let late = payload(1);
    store.commit(append(late.clone(), false)).await.unwrap();
    let begin = std::time::Instant::now();
    store.raft.trigger().snapshot().await.unwrap();
    while !on_disk(&store, dir.path(), &late).1 {
        assert!(begin.elapsed().as_secs() < 20);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    if is_purged {
        let upto = store.raft.metrics().borrow_watched().snapshot.unwrap();
        store.raft.trigger().purge_log(upto.index).await.unwrap();
        while on_disk(&store, dir.path(), &late).0 {
            assert!(begin.elapsed().as_secs() < 20);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    store.commit(append(payload(2), false)).await.unwrap();
    consumed(&store).await;
    let left = store.let_go(1, true).await.unwrap();
    assert_eq!(
        (left.in_state, left.in_snapshot, left.in_log),
        (0, true, !is_purged)
    );
    // It cannot know what was in an entry that it has not read.
    assert_eq!(left.is_something(), !is_purged);
    lets_all_go(&store, 1).await;
    assert_eq!(on_disk(&store, dir.path(), &late), (false, false));
}

/// The bytes of a small object are in the log only, and in no payload of the state.
#[tokio::test]
async fn small_objects_leave_the_raw_log_too() {
    let (dir, bytes) = (tempfile::tempdir().unwrap(), Arc::new(Bytes::default()));
    let store = open(dir.path(), &bytes, true).await;
    let old = object(1);
    let command = LogCommand::ChunkAndDelta {
        tenant_id_bytes: *TENANT.0.as_bytes(),
        operation: OperationType::Create.code(),
        hashed_key: [3; 32],
        chunk_refs: Vec::new(),
        payload: payload(2),
        has_inline_data: false,
        new_chunks: Vec::new(),
        inline_payloads: vec![InlinePayloadEntry::from(([9; 32], old.clone()))],
    };
    store.commit(command).await.unwrap();
    let left = store.let_go(1, true).await.unwrap();
    assert_eq!((left.in_state, left.in_log), (0, true));
    lets_all_go(&store, 1).await;
    assert_eq!(on_disk(&store, dir.path(), &old), (false, false));
}

/// Each kind of command that can bring something sealed.
#[test]
fn every_command_that_brings_something_old_is_known() {
    let item = |payload, object| IncorporateItem {
        payload,
        inline_payloads: vec![InlinePayloadEntry::from(([9; 32], object))],
        ..crate::committer_pipeline::intent_to_item(&crate::intent::test_intent(5))
    };
    let commands = |payload: Vec<u8>, object: Vec<u8>| {
        let one = item(payload.clone(), object.clone());
        let intent = LogCommand::IncorporateIntent {
            tenant_id_bytes: one.tenant_id_bytes,
            operation: one.operation,
            hashed_key: one.hashed_key,
            chunk_refs: Vec::new(),
            payload: payload.clone(),
            has_inline_data: false,
            new_chunks: Vec::new(),
            perspective_seq: one.perspective_seq,
            inline_payloads: one.inline_payloads.clone(),
        };
        let both = LogCommand::ChunkAndDelta {
            tenant_id_bytes: one.tenant_id_bytes,
            operation: one.operation,
            hashed_key: one.hashed_key,
            chunk_refs: Vec::new(),
            payload,
            has_inline_data: false,
            new_chunks: Vec::new(),
            inline_payloads: one.inline_payloads.clone(),
        };
        let items = vec![item(self::payload(3), self::object(3)), one.clone()];
        let fenced = LogCommand::FencedOnce {
            item: one.clone(),
            proofs: Vec::new(),
        };
        [
            intent,
            both,
            LogCommand::IncorporateIntents { items },
            LogCommand::Once { item: one },
            fenced,
        ]
    };
    for command in commands(payload(1), object(3)) {
        assert!(brings_old(&command, 1), "{command:?}");
    }
    for command in commands(payload(3), object(2)) {
        assert!(brings_old(&command, 2), "{command:?}");
        assert!(!brings_old(&command, 1), "{command:?}");
    }
    assert!(brings_old(&append(payload(1), false), 1));
    assert!(!brings_old(&append(payload(2), false), 1));
    // The notes of a split are not sealed.
    assert!(!brings_old(&append(vec![1; 200], false), u64::MAX));
}

/// Another leader can put others in the place of entries that the state does not have yet. The last
/// one that it has stays known then.
#[test]
fn entries_that_can_be_replaced_do_not_count_for_long() {
    let mut looked = Looked::default();
    assert_eq!(looked.found(&[7, 90, 105], 104), Some(105));
    assert_eq!(looked.last_old, Some(90));
    // They were replaced.
    assert_eq!(looked.found(&[], 106), None);
    assert_eq!(looked.last_old, Some(90));
    assert_eq!(looked.found(&[107], 107), None);
    assert_eq!(looked.last_old, Some(107));
}

/// A snapshot is not begun without room for it. What is in one already can leave the raw log.
#[tokio::test]
async fn without_room_the_raw_log_still_gets_shorter() {
    let (dir, bytes) = (tempfile::tempdir().unwrap(), Arc::new(Bytes::default()));
    let store = open(dir.path(), &bytes, true).await;
    let old = payload(1);
    store.commit(append(old.clone(), false)).await.unwrap();
    store.commit(append(payload(2), false)).await.unwrap();
    consumed(&store).await;
    for _ in 0..3 {
        let left = store.let_go(1, false).await.unwrap();
        assert_eq!((left.in_snapshot, left.in_log), (true, true));
    }
    let snapshot = || store.raft.metrics().borrow_watched().snapshot;
    assert!(snapshot().is_none());

    store.let_go(1, true).await.unwrap();
    assert!(snapshot().is_some());
    let begin = std::time::Instant::now();
    while !store.let_go(1, false).await.unwrap().is_nothing() {
        assert!(begin.elapsed().as_secs() < 20);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(on_disk(&store, dir.path(), &old), (false, false));
}

/// The entry that lets the last one go is refused then. Whoever asks hears why.
#[tokio::test]
async fn a_shard_in_maintenance_says_why_it_keeps_its_last_entry() {
    let (dir, bytes) = (tempfile::tempdir().unwrap(), Arc::new(Bytes::default()));
    let store = open(dir.path(), &bytes, true).await;
    store.commit(append(payload(1), false)).await.unwrap();
    let set = |enabled| store.commit(LogCommand::SetMaintenance { enabled });
    set(true).await.unwrap();
    let refused = store.let_go(1, true).await;
    assert!(matches!(refused, Err(LogError::MaintenanceMode(SHARD))));
    set(false).await.unwrap();
    lets_all_go(&store, 1).await;
}

/// The next shard's snapshot comes after this one's.
#[tokio::test]
async fn its_snapshot_is_there_when_it_has_answered() {
    let (dir, bytes) = (tempfile::tempdir().unwrap(), Arc::new(Bytes::default()));
    let store = open(dir.path(), &bytes, true).await;
    let old = payload(1);
    store.commit(append(old.clone(), false)).await.unwrap();
    store.raft.trigger().snapshot().await.unwrap();
    store.commit(append(payload(2), false)).await.unwrap();
    consumed(&store).await;
    assert!(store.let_go(1, true).await.unwrap().in_snapshot);
    assert!(!store.let_go(1, true).await.unwrap().in_snapshot);
}
