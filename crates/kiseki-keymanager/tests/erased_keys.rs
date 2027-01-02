#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! ADR-003, "Destroying the key" (D26b, GH #362): with a shred the keys of a tenant go from the
//! keyservers' disks, where their log stays for ever.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::aead::Aead;
use kiseki_keymanager::epoch::KeyManagerOps;
use kiseki_keymanager::node_identity::{derive_at_rest_key, TestIdentitySource};
use kiseki_keymanager::retirement::Retirement;
use kiseki_keymanager::tenant_keys::{TenantKeyGroup, TenantKeys};
use kiseki_keymanager::{KeyGroupStorage, KeyManagerError, OpenRaftKeyStore};
use kiseki_raft::{FjallLogStore, RecordSealer};

mod common;
use common::{member_tls, test_ca};

/// Long, as these tests sync a lot: on a disk that is full of work one of them took 21 s, and not 0.6 s.
const LIMIT: Duration = Duration::from_secs(60);

fn tenant(n: u128) -> OrgId {
    OrgId(uuid::Uuid::from_u128(n))
}

/// The only member of a group, on the files in `dir`.
async fn alone(dir: &Path) -> Result<TenantKeyGroup, KeyManagerError> {
    let identity = TestIdentitySource::new(vec![5u8; 32]);
    let storage = KeyGroupStorage {
        data_dir: dir,
        identity: &identity,
    };
    let nobody = BTreeMap::new();
    let start = TenantKeyGroup::start(1, &nobody, Some(storage), None, None);
    let started = tokio::time::timeout(LIMIT, start).await;
    started.expect("it neither started nor refused in time")
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// Of the one group that has its files there.
fn slots_in(dir: &Path) -> PathBuf {
    let files = std::fs::read_dir(dir.join("raft")).unwrap();
    let files = files.map(|file| file.unwrap().path());
    let slots: Vec<PathBuf> = files
        .filter(|path| path.extension().is_some_and(|e| e == "slots"))
        .collect();
    assert_eq!(slots.len(), 1, "{slots:?}");
    slots[0].clone()
}

fn slot_files(dir: &Path) -> Vec<PathBuf> {
    let files = std::fs::read_dir(slots_in(dir)).unwrap();
    files.map(|file| file.unwrap().path()).collect()
}

/// What is sealed with the identity of a keyserver alone, as it is read.
struct Opened {
    key: zeroize::Zeroizing<[u8; 32]>,
    records: Mutex<Vec<Vec<u8>>>,
}

impl RecordSealer for Opened {
    fn seal(&self, _: &[u8], _: &[u8]) -> std::io::Result<Vec<u8>> {
        unreachable!("nothing is written here")
    }

    fn open(&self, aad: &[u8], sealed: &[u8]) -> std::io::Result<Vec<u8>> {
        let (nonce, text) = sealed.split_first_chunk().unwrap();
        let record = Aead::new().open(&self.key, nonce, text, aad).unwrap();
        self.records.lock().unwrap().push(record);
        Err(std::io::Error::other("it is only looked at"))
    }
}

fn has(text: &[u8], what: &[u8]) -> bool {
    text.windows(what.len()).any(|part| part == what)
}

/// Whoever has the files of member `id` in `dir` and its identity finds none of `keks`, which are
/// all that `of` ever had. Its slot is erased, and nothing is there that does not need it.
fn assert_none_left(dir: &Path, id: u64, of: OrgId, keks: &[[u8; 32]]) {
    let identity = TestIdentitySource::new(vec![5u8; 32]);
    let salt = [
        b"kiseki-keyserver/tenant-raft-log/v2/",
        &id.to_be_bytes()[..],
    ]
    .concat();
    let opened = Arc::new(Opened {
        key: derive_at_rest_key(&identity, &salt).unwrap(),
        records: Mutex::default(),
    });
    // Of a copy: a member that has just ended may still hold its own.
    let copied = tempfile::tempdir().unwrap();
    copy(dir, copied.path());
    let log = FjallLogStore::open(&copied.path().join("raft").join("tenantkeys")).unwrap();
    let log = log.with_sealer(Arc::clone(&opened) as Arc<dyn RecordSealer>);
    for index in 0..200 {
        let _ = log.get::<()>(index);
    }
    let records = opened.records.lock().unwrap();
    let of_the_tenant = records.iter().filter(|r| has(r, of.0.as_bytes()));
    // Each epoch came with an entry.
    assert!(of_the_tenant.count() >= keks.len(), "the log is not read");
    for (epoch, kek) in (1..).zip(keks) {
        let found = records.iter().any(|record| has(record, kek));
        assert!(!found, "the key of epoch {epoch} is in the log");
    }
    let slots = slot_files(dir);
    let erased = |slot: &PathBuf| std::fs::read(slot).unwrap()[8] == 2;
    assert_eq!(slots.iter().filter(|slot| erased(slot)).count(), 1);
}

async fn keks(group: &TenantKeyGroup, of: OrgId) -> Vec<[u8; 32]> {
    let keys = group.fetch(of).await.unwrap();
    keys.keks().map(|(_, kek)| *kek).collect()
}

/// Whoever gets the disk and the keyserver's identity after a shred finds no key of the tenant,
/// even in an earlier state of the log: what the store wrote once it can still have somewhere.
#[tokio::test]
async fn after_a_shred_an_old_log_opens_no_key_of_the_tenant() {
    let (dir, old) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (gone, stays) = (tenant(1), tenant(2));
    let group = alone(dir.path()).await.unwrap();
    group.ensure(gone).await.unwrap();
    group.rotate_kek(gone).await.unwrap();
    group.rotate_kek(gone).await.unwrap();
    let all = keks(&group, gone).await;
    assert_eq!(all.len(), 3);
    let kept = *group.ensure(stays).await.unwrap().current_kek();
    group.shutdown().await;
    copy(dir.path(), old.path());
    // It opens while the slots are there.
    let group = alone(old.path()).await.unwrap();
    group.fetch(gone).await.unwrap();
    group.shutdown().await;

    let group = alone(dir.path()).await.unwrap();
    group.shred(gone).await.unwrap();
    group.shutdown().await;

    let slots_then = slots_in(old.path());
    std::fs::remove_dir_all(&slots_then).unwrap();
    copy(&slots_in(dir.path()), &slots_then);
    for dir in [old.path(), dir.path()] {
        let group = alone(dir).await.unwrap();
        let shredded = group.fetch(gone).await;
        assert!(matches!(shredded, Err(KeyManagerError::TenantShredded)));
        assert_eq!(*group.fetch(stays).await.unwrap().current_kek(), kept);
        group.shutdown().await;
        assert_none_left(dir, 1, gone, &all);
    }
}

/// The power can go in the middle of an erasure. All members erase at about the same time, so none
/// may stay away for it.
#[tokio::test]
async fn a_member_starts_after_an_erasure_that_was_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    let group = alone(dir.path()).await.unwrap();
    group.ensure(tenant(1)).await.unwrap();
    group.shred(tenant(1)).await.unwrap();
    group.shutdown().await;
    let slots = slot_files(dir.path());
    assert_eq!(slots.len(), 1);
    std::fs::write(&slots[0], [7; 700]).unwrap();

    let group = alone(dir.path()).await.unwrap();
    let keys = group.ensure(tenant(1)).await;
    assert!(matches!(keys, Err(KeyManagerError::TenantShredded)));
    let slot = std::fs::read(&slots[0]).unwrap();
    assert!(slot.starts_with(b"KSKslot1\x02\0\0"), "{:?}", &slot[..12]);
    group.shutdown().await;
}

/// A broken disk is not a shred.
#[tokio::test]
async fn a_member_that_lost_a_slot_does_not_start() {
    for is_there in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let group = alone(dir.path()).await.unwrap();
        group.ensure(tenant(1)).await.unwrap();
        group.shutdown().await;
        let slots = slot_files(dir.path());
        std::fs::remove_file(&slots[0]).unwrap();
        if is_there {
            std::fs::write(&slots[0], [7; 4096]).unwrap();
        }
        let refused = alone(dir.path()).await;
        assert!(matches!(refused, Err(KeyManagerError::Unavailable)));
    }
}

fn free_addr() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().to_string()
}

/// D26b: a member that was away erases when it hears of the shred, and has the tenant's key
/// nowhere then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_that_was_away_erases_when_it_is_back() {
    let ca = test_ca("kiseki test cluster CA");
    let peers: BTreeMap<u64, String> = (1..=3).map(|id| (id, free_addr())).collect();
    let dirs: Vec<tempfile::TempDir> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let start = |id: u64| {
        let (peers, tls) = (peers.clone(), member_tls(&ca, &ca, &format!("ks-{id}")));
        let dir = dirs[usize::try_from(id).unwrap() - 1].path();
        async move {
            let identity = TestIdentitySource::new(vec![5u8; 32]);
            let storage = KeyGroupStorage {
                data_dir: dir,
                identity: &identity,
            };
            let start = TenantKeyGroup::start(id, &peers, Some(storage), Some(tls), None);
            let started = tokio::time::timeout(LIMIT, start).await;
            started.expect("no group in time").unwrap()
        }
    };
    let erased = |id: usize| {
        let slots = slot_files(dirs[id - 1].path());
        let slots = slots.iter().map(|slot| std::fs::read(slot).unwrap()[8]);
        slots.filter(|mark| *mark == 2).count()
    };
    let (a, b, c) = tokio::join!(start(1), start(2), start(3));
    let mut all = Vec::new();
    let wait = Duration::from_millis(50);
    tokio::time::timeout(LIMIT, async {
        while a.ensure(tenant(1)).await.is_err()
            && b.ensure(tenant(1)).await.is_err()
            && c.ensure(tenant(1)).await.is_err()
        {
            tokio::time::sleep(wait).await;
        }
        while a.rotate_kek(tenant(1)).await.is_err()
            && b.rotate_kek(tenant(1)).await.is_err()
            && c.rotate_kek(tenant(1)).await.is_err()
        {
            tokio::time::sleep(wait).await;
        }
        let has_both = |keys: Result<TenantKeys, _>| keys.is_ok_and(|k| k.current_epoch() == 2);
        while !has_both(c.fetch(tenant(1)).await) {
            tokio::time::sleep(wait).await;
        }
        all = keks(&c, tenant(1)).await;
        c.shutdown().await;
        while a.shred(tenant(1)).await.is_err() && b.shred(tenant(1)).await.is_err() {
            tokio::time::sleep(wait).await;
        }
        // Who answers has erased, and the other one hears it with the next heartbeat.
        assert!(erased(1) + erased(2) >= 1);
        while erased(1) + erased(2) < 2 {
            tokio::time::sleep(wait).await;
        }
        assert_eq!(erased(3), 0);
    })
    .await
    .expect("no shred in time");
    let c = start(3).await;
    tokio::time::timeout(LIMIT, async {
        while erased(3) == 0 {
            tokio::time::sleep(wait).await;
        }
    })
    .await
    .expect("the member that was away did not erase in time");
    let shredded = c.fetch(tenant(1)).await;
    assert!(matches!(shredded, Err(KeyManagerError::TenantShredded)));
    for group in [a, b, c] {
        group.shutdown().await;
    }
    for (id, dir) in (1..).zip(&dirs) {
        assert_none_left(dir.path(), id, tenant(1), &all);
    }
}

async fn system(dir: &Path) -> Result<OpenRaftKeyStore, KeyManagerError> {
    let identity = TestIdentitySource::new(vec![5u8; 32]);
    let storage = KeyGroupStorage {
        data_dir: dir,
        identity: &identity,
    };
    OpenRaftKeyStore::new(1, &BTreeMap::new(), Some(storage), None).await
}

/// Retire the epochs up to this one and destroy them, as when no node has anything under them.
async fn destroy(group: &OpenRaftKeyStore, up_to: u64) -> Result<u64, KeyManagerError> {
    let id = uuid::Uuid::from_u128(up_to.into());
    let wanted = Retirement {
        id,
        up_to,
        by: "CN=ops".into(),
        reason: "old".into(),
        at_ms: 1,
    };
    group.retire(wanted).await?;
    group.storage_said(id, true, 2).await?;
    group.destroy_epochs(id, 2).await
}

/// As for a tenant. A later retirement goes on from there, and the rest stays.
#[tokio::test]
async fn after_epochs_are_destroyed_an_old_log_opens_none_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let group = system(dir.path()).await.unwrap();
    let mut keys = Vec::new();
    for epoch in 1..=4 {
        if epoch > 1 {
            group.rotate().await.unwrap();
        }
        let key = group.fetch_master_key(KeyEpoch(epoch)).await.unwrap();
        keys.push(*key.material());
    }
    group.shutdown().await;
    let old = tempfile::tempdir().unwrap();
    copy(dir.path(), old.path());

    let group = system(dir.path()).await.unwrap();
    assert_eq!(destroy(&group, 2).await.unwrap(), 2);
    assert!(destroy(&group, 2).await.is_err(), "they are gone already");
    assert_eq!(destroy(&group, 3).await.unwrap(), 3);
    group.shutdown().await;
    let erased = slot_files(dir.path()).into_iter();
    let erased = erased.filter(|slot| std::fs::read(slot).unwrap()[8] == 2);
    assert_eq!(erased.count(), 3);

    let has = async |dir: &Path| {
        let group = system(dir).await.unwrap();
        for epoch in 1..=3 {
            let gone = group.fetch_master_key(KeyEpoch(epoch)).await;
            let is_gone = matches!(
                gone,
                Err(KeyManagerError::EpochDestroyed(_) | KeyManagerError::EpochNotFound(_))
            );
            assert!(is_gone, "epoch {epoch}: {gone:?}");
        }
        let key = group.fetch_master_key(KeyEpoch(4)).await.unwrap();
        assert_eq!(*key.material(), keys[3]);
        group.shutdown().await;
    };
    has(dir.path()).await;
    // Somebody kept the log as it was before, and the disk has the slots of today.
    let slots = slots_in(dir.path());
    let slots_then = slots_in(old.path());
    std::fs::remove_dir_all(&slots_then).unwrap();
    copy(&slots, &slots_then);
    has(old.path()).await;
}

/// A log of an older version has its keys in it, and no slots.
#[tokio::test]
async fn a_log_without_slots_is_refused_and_says_what_to_do() {
    let dir = tempfile::tempdir().unwrap();
    alone(dir.path()).await.unwrap().shutdown().await;
    std::fs::remove_dir_all(slots_in(dir.path())).unwrap();
    let Err(KeyManagerError::Misconfigured(why)) = alone(dir.path()).await else {
        panic!("it has to say why");
    };
    // Nobody else has its keys.
    assert!(why.contains("DO NOT empty"), "{why}");
    let (ca, me) = (
        test_ca("kiseki test cluster CA"),
        TestIdentitySource::new(vec![5u8; 32]),
    );
    let storage = KeyGroupStorage {
        data_dir: dir.path(),
        identity: &me,
    };
    let peers: BTreeMap<u64, String> = (1..=3).map(|id| (id, free_addr())).collect();
    let tls = member_tls(&ca, &ca, "ks-1");
    let of_three = TenantKeyGroup::start(1, &peers, Some(storage), Some(tls), None).await;
    let Err(KeyManagerError::Misconfigured(why)) = of_three else {
        panic!("it has to say why");
    };
    assert!(why.contains("they take it in again"), "{why}");
}

/// Who asked for a shred does not hear that it is done while the key is still on the disk, and the
/// member ends.
#[tokio::test]
async fn a_shred_that_the_disk_does_not_take_is_not_answered_as_done() {
    let dir = tempfile::tempdir().unwrap();
    let group = alone(dir.path()).await.unwrap();
    group.ensure(tenant(1)).await.unwrap();
    let slot = slot_files(dir.path()).remove(0);
    let kept = std::fs::read(&slot).unwrap();
    std::fs::remove_file(&slot).unwrap();
    std::fs::create_dir(&slot).unwrap();
    let shred = tokio::time::timeout(LIMIT, group.shred(tenant(1)));
    assert!(shred.await.expect("no answer in time").is_err());
    let ended = tokio::time::timeout(LIMIT, group.has_ended());
    assert_ne!(ended.await.expect("it goes on"), "");
    group.shutdown().await;

    // The disk is well again: the shred is done at the start.
    std::fs::remove_dir(&slot).unwrap();
    std::fs::write(&slot, kept).unwrap();
    let group = alone(dir.path()).await.unwrap();
    let keys = group.fetch(tenant(1)).await;
    assert!(matches!(keys, Err(KeyManagerError::TenantShredded)));
    assert_eq!(std::fs::read(&slot).unwrap()[8], 2);
    group.shutdown().await;
}
