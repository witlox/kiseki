#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! GH #109 phase 1: the key manager's Raft group as `kiseki-keyserver`
//! will run it (ADR-007, I-K12, I-K21).
//!
//! Two properties the single-node tests in `openraft_integration.rs` never
//! exercised:
//!
//! - **Sealed at rest.** System master keys are never written to disk in
//!   plaintext (ADR-007 "encrypted with node-local key"; the #109 decision
//!   "never written unsealed").
//! - **One group, one key, over mTLS only.** Three members agree on the
//!   same epoch key and survive losing their leader; a group without
//!   mTLS refuses to start, and a member whose certificate the cluster CA
//!   did not sign never receives a key.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use kiseki_common::tenancy::KeyEpoch;
use kiseki_keymanager::epoch::KeyManagerOps;
use kiseki_keymanager::node_identity::TestIdentitySource;
use kiseki_keymanager::{KeyGroupStorage, KeyGroupTls, KeyManagerError, OpenRaftKeyStore};
use kiseki_transport::roles::ROLE_FABRIC;

mod common;
use common::{member_tls, role_cert, test_ca, tls_from, TestCa};

/// Every regular file under `dir`, recursively.
fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// A key written through the Raft log must not appear in any file under
/// the data dir. fjall's journal is not compressed, so a plaintext key in
/// a log entry is visible to this scan as soon as the write is durable.
#[tokio::test]
async fn key_material_never_reaches_disk_in_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let identity = TestIdentitySource::new(vec![9u8; 32]);
    let storage = || KeyGroupStorage {
        data_dir: dir.path(),
        identity: &identity,
    };
    let keys = {
        let store = OpenRaftKeyStore::new(1, &BTreeMap::new(), Some(storage()), None)
            .await
            .unwrap();
        let e2 = store.rotate().await.unwrap();
        let keys = [
            *store
                .fetch_master_key(KeyEpoch(1))
                .await
                .unwrap()
                .material(),
            *store.fetch_master_key(e2).await.unwrap().material(),
        ];
        store.shutdown().await;
        keys
    };

    // Restart on the same sealed log: both epochs come back unchanged.
    {
        let store = tokio::time::timeout(
            Duration::from_secs(20),
            OpenRaftKeyStore::new(1, &BTreeMap::new(), Some(storage()), None),
        )
        .await
        .expect("a restarted member did not recover within 20s")
        .unwrap();
        for (i, k) in keys.iter().enumerate() {
            let got = store
                .fetch_master_key(KeyEpoch(i as u64 + 1))
                .await
                .unwrap();
            assert_eq!(got.material(), k, "epoch {} changed on restart", i + 1);
        }
    }

    let files = files_under(dir.path());
    assert!(!files.is_empty(), "the persistent store wrote nothing");
    for f in files {
        let bytes = std::fs::read(&f).unwrap();
        for (i, k) in keys.iter().enumerate() {
            assert!(
                !contains(&bytes, k),
                "epoch key {} is in plaintext in {}",
                i + 1,
                f.display()
            );
        }
    }
}

/// A port that nobody has, and another one at each call: a member that got the address of another
/// would send itself what is meant for that one.
fn free_addr() -> String {
    static GIVEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut given = GIVEN.lock().unwrap();
    loop {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        if !given.contains(&addr) {
            given.push(addr.clone());
            return addr;
        }
    }
}

/// Three members of one group. Another process can take a port between
/// `free_addr` and the member that wants it; the group is then tried again.
async fn form(ca: &TestCa) -> [OpenRaftKeyStore; 3] {
    for _ in 0..5 {
        let peers: BTreeMap<u64, String> = (1..=3).map(|id| (id, free_addr())).collect();
        let build = |id: u64| {
            let peers = peers.clone();
            let tls = member_tls(ca, ca, &format!("keyserver-{id}"));
            async move { OpenRaftKeyStore::new(id, &peers, None, Some(tls)).await }
        };
        let formed = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::try_join!(build(1), build(2), build(3))
        });
        match formed.await.expect("no 3-member key group within 20s") {
            Ok((a, b, c)) => return [a, b, c],
            Err(e) => eprintln!("trying other ports: {e}"),
        }
    }
    panic!("no free ports in five attempts");
}

/// A member whose address is taken says so, and does not wait for ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_that_cannot_listen_does_not_start() {
    let ca = test_ca("kiseki test cluster CA");
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peers: BTreeMap<u64, String> = (2..=3).map(|id| (id, free_addr())).collect();
    peers.insert(1, taken.local_addr().unwrap().to_string());
    let tls = member_tls(&ca, &ca, "keyserver-1");
    let start = OpenRaftKeyStore::new(1, &peers, None, Some(tls));
    let started = tokio::time::timeout(Duration::from_secs(10), start).await;
    assert!(started.expect("it waits for ever").is_err());
}

/// Three members form one group and hold one epoch-1 key between them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_members_agree_on_one_key() {
    let ca = test_ca("kiseki test cluster CA");
    let stores = form(&ca).await;
    let k1 = *stores[0]
        .fetch_master_key(KeyEpoch(1))
        .await
        .unwrap()
        .material();
    for s in &stores[1..] {
        let k = *s.fetch_master_key(KeyEpoch(1)).await.unwrap().material();
        assert_eq!(k, k1, "members disagree on the epoch-1 key");
    }

    // Lose the leader: the two survivors elect a new one, rotate, and
    // agree on the new epoch's key.
    let mut stores: Vec<OpenRaftKeyStore> = stores.into();
    let leader = {
        let mut found = None;
        for (i, s) in stores.iter().enumerate() {
            if s.is_leader().await {
                found = Some(i);
            }
        }
        found.expect("no member is leader after formation")
    };
    stores.remove(leader).shutdown().await;
    let e2 = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            for s in &stores {
                if let Ok(e) = s.rotate().await {
                    return e;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the two survivors did not rotate within 20s of losing the leader");
    assert_eq!(e2, KeyEpoch(2));
    let k2 = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let a = stores[0].fetch_master_key(e2).await;
            let b = stores[1].fetch_master_key(e2).await;
            if let (Ok(a), Ok(b)) = (a, b) {
                return (*a.material(), *b.material());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("epoch 2 did not reach both survivors within 10s");
    assert_eq!(k2.0, k2.1, "survivors disagree on the epoch-2 key");
    assert_ne!(k2.0, k1, "rotation reused the epoch-1 key");
    for s in stores {
        s.shutdown().await;
    }
}

/// There is no plaintext multi-member mode: without mTLS the group
/// refuses to start rather than replicate master keys in the clear.
#[tokio::test]
async fn multi_member_group_without_mtls_is_refused() {
    let peers: BTreeMap<u64, String> = (1..=3).map(|id| (id, free_addr())).collect();
    let r = OpenRaftKeyStore::new(1, &peers, None, None).await;
    assert!(
        matches!(r, Err(KeyManagerError::Misconfigured(_))),
        "a multi-member group started without mTLS"
    );
}

/// Members 1 and 2 are proper keyservers; member 3 uses `rogue_tls`.
/// The two form the group, and member 3 never receives a key. As in [`form`], a port
/// can be taken by another process. A member that did not start for that says nothing
/// about its certificate.
async fn assert_member_3_excluded(ca: &TestCa, rogue_tls: impl Fn() -> KeyGroupTls, what: &str) {
    for _ in 0..5 {
        let peers: BTreeMap<u64, String> = (1..=3).map(|id| (id, free_addr())).collect();
        if excluded(ca, &peers, rogue_tls(), what).await {
            return;
        }
    }
    panic!("no free ports in five attempts");
}

/// Whether member 3 waited for the key in vain. `false`: a member could not start.
async fn excluded(
    ca: &TestCa,
    peers: &BTreeMap<u64, String>,
    rogue_tls: KeyGroupTls,
    what: &str,
) -> bool {
    let good = |id: u64| {
        let peers = peers.clone();
        let tls = member_tls(ca, ca, &format!("keyserver-{id}"));
        async move { OpenRaftKeyStore::new(id, &peers, None, Some(tls)).await }
    };
    let rogue_peers = peers.clone();
    let rogue = tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_secs(8),
            OpenRaftKeyStore::new(3, &rogue_peers, None, Some(rogue_tls)),
        )
        .await
    });
    let formed = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::try_join!(good(1), good(2))
    });
    let formed = formed.await;
    let formed = formed.expect("the two trusted members did not form a group within 20s");
    let waited = match rogue.await.unwrap() {
        Ok(Ok(_)) => panic!("a member with {what} obtained the group's key"),
        Ok(Err(e)) => {
            eprintln!("trying other ports: {e}");
            false
        }
        Err(_) => true,
    };
    let Ok((a, b)) = formed else {
        return false;
    };
    a.shutdown().await;
    b.shutdown().await;
    waited
}

/// The check above does not take a member that cannot listen for one that is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_without_a_port_is_not_one_that_was_excluded() {
    let ca = test_ca("kiseki test cluster CA");
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peers: BTreeMap<u64, String> = (1..=2).map(|id| (id, free_addr())).collect();
    peers.insert(3, taken.local_addr().unwrap().to_string());
    let tls = member_tls(&test_ca("some other CA"), &ca, "keyserver-3");
    assert!(!excluded(&ca, &peers, tls, "a foreign certificate").await);
}

/// A certificate the cluster CA did not sign cannot join.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn member_with_a_foreign_certificate_gets_no_key() {
    let ca = test_ca("kiseki test cluster CA");
    let rogue_ca = test_ca("some other CA");
    let rogue_tls = || member_tls(&rogue_ca, &ca, "keyserver-3");
    assert_member_3_excluded(&ca, rogue_tls, "a foreign certificate").await;
}

/// A cluster certificate of the wrong role (a storage node's) cannot
/// join either: the CA signature alone does not admit a key-group member.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn member_with_a_storage_node_certificate_gets_no_key() {
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = role_cert(&ca, "node-3", Some(ROLE_FABRIC));
    let rogue_tls = || tls_from(&ca, &cert, &key);
    assert_member_3_excluded(&ca, rogue_tls, "a storage-node certificate").await;
}

/// I-K21: no epoch is lost to log compaction. The key group's state
/// machine lives in memory and is rebuilt from the log on restart, so a
/// snapshot followed by a purge would drop every purged epoch on the next
/// restart. openraft keeps 1,000 entries behind a snapshot before it
/// purges, so with snapshots forced every 3 entries (the shared Raft
/// config's override) it takes more than 1,000 rotations to purge.
/// `ROTATIONS` rotations and a restart must still serve every epoch,
/// byte for byte.
#[tokio::test]
#[ignore = "slow: 1,100 fsynced Raft writes (~20 s) to get past openraft's 1,000-entry purge margin"]
async fn compaction_never_loses_an_epoch() {
    const ROTATIONS: u64 = 1_100;
    // Process-wide, but nextest runs each test in its own process and
    // every other test here uses the key group's config too.
    std::env::set_var("KISEKI_RAFT_SNAPSHOT_LOGS", "3");
    let dir = tempfile::tempdir().unwrap();
    let identity = TestIdentitySource::new(vec![7u8; 32]);
    let storage = || KeyGroupStorage {
        data_dir: dir.path(),
        identity: &identity,
    };
    let keys: Vec<[u8; 32]> = {
        let store = OpenRaftKeyStore::new(1, &BTreeMap::new(), Some(storage()), None)
            .await
            .unwrap();
        for _ in 0..ROTATIONS {
            store.rotate().await.unwrap();
        }
        let mut keys = Vec::new();
        for e in 1..=ROTATIONS + 1 {
            keys.push(
                *store
                    .fetch_master_key(KeyEpoch(e))
                    .await
                    .unwrap()
                    .material(),
            );
        }
        store.shutdown().await;
        keys
    };
    let store = tokio::time::timeout(
        Duration::from_secs(20),
        OpenRaftKeyStore::new(1, &BTreeMap::new(), Some(storage()), None),
    )
    .await
    .expect("a restarted member did not recover within 20s")
    .unwrap();
    for (i, k) in keys.iter().enumerate() {
        let e = KeyEpoch(i as u64 + 1);
        let got = store
            .fetch_master_key(e)
            .await
            .unwrap_or_else(|err| panic!("epoch {} lost on restart: {err:?}", e.0));
        assert_eq!(got.material(), k, "epoch {} changed on restart", e.0);
    }
    store.shutdown().await;
}

/// Rotate on whichever live member leads; bounded at 20 s.
async fn rotate_somewhere(stores: &[Option<OpenRaftKeyStore>]) -> KeyEpoch {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            for s in stores.iter().flatten() {
                if let Ok(e) = s.rotate().await {
                    return e;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("no member rotated within 20s")
}

/// Wait until `s` holds epoch `e` and return its key; bounded at 10 s.
async fn wait_for(s: &OpenRaftKeyStore, e: KeyEpoch) -> [u8; 32] {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(k) = s.fetch_master_key(e).await {
                return *k.material();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("epoch {} did not arrive within 10s", e.0))
}

/// A leader whose peers are gone does not know yet that it no longer leads.
/// It must say so before a rotation is recorded, not after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_leader_without_a_majority_says_that_it_does_not_lead() {
    let ca = test_ca("kiseki test cluster CA");
    let peers: BTreeMap<u64, String> = (1..=3).map(|id| (id, free_addr())).collect();
    let start = |id: u64| {
        let tls = member_tls(&ca, &ca, &format!("keyserver-{id}"));
        let peers = peers.clone();
        async move { OpenRaftKeyStore::new(id, &peers, None, Some(tls)).await }
    };
    let formed = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(start(1), start(2), start(3))
    })
    .await
    .expect("a 3-member key group did not form within 20s");
    let mut stores = vec![formed.0.unwrap(), formed.1.unwrap(), formed.2.unwrap()];
    let leader = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            for (i, s) in stores.iter().enumerate() {
                if s.leads().await {
                    return i;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("nobody leads");
    let leader = stores.remove(leader);
    for other in stores {
        other.shutdown().await;
    }
    assert!(leader.is_leader().await, "it still takes itself for it");
    assert!(!leader.leads().await);
    leader.shutdown().await;
}

/// I-K21 "restored to full redundancy": a member that loses its disk
/// rejoins empty, recovers every epoch from the group, and is again a
/// voting replica — with it and one survivor the group still commits a
/// rotation. The wiped member is id 1, the one that initializes a fresh
/// group, so this also checks that it does not start a second group.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn member_that_lost_its_disk_is_restored() {
    let ca = test_ca("kiseki test cluster CA");
    let peers: BTreeMap<u64, String> = (1..=3).map(|id| (id, free_addr())).collect();
    let dirs: Vec<tempfile::TempDir> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let ids: Vec<TestIdentitySource> = (1..=3u8)
        .map(|i| TestIdentitySource::new(vec![i; 32]))
        .collect();
    let start = |id: u64| {
        let peers = peers.clone();
        let tls = member_tls(&ca, &ca, &format!("keyserver-{id}"));
        let dir = dirs[usize::try_from(id).unwrap() - 1].path().to_path_buf();
        let identity = &ids[usize::try_from(id).unwrap() - 1];
        async move {
            OpenRaftKeyStore::new(
                id,
                &peers,
                Some(KeyGroupStorage {
                    data_dir: &dir,
                    identity,
                }),
                Some(tls),
            )
            .await
        }
    };
    let formed = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(start(1), start(2), start(3))
    })
    .await
    .expect("a 3-member key group did not form within 20s");
    let mut stores = vec![
        Some(formed.0.unwrap()),
        Some(formed.1.unwrap()),
        Some(formed.2.unwrap()),
    ];
    assert_eq!(rotate_somewhere(&stores).await, KeyEpoch(2));
    let k1 = wait_for(stores[1].as_ref().unwrap(), KeyEpoch(1)).await;
    let k2 = wait_for(stores[1].as_ref().unwrap(), KeyEpoch(2)).await;

    // Member 1 loses its disk and comes back empty.
    stores[0].take().unwrap().shutdown().await;
    std::fs::remove_dir_all(dirs[0].path()).unwrap();
    std::fs::create_dir_all(dirs[0].path()).unwrap();
    let rejoined = tokio::time::timeout(Duration::from_secs(20), start(1))
        .await
        .expect("the wiped member did not rejoin within 20s")
        .unwrap();
    assert_eq!(
        wait_for(&rejoined, KeyEpoch(1)).await,
        k1,
        "epoch 1 differs"
    );
    assert_eq!(
        wait_for(&rejoined, KeyEpoch(2)).await,
        k2,
        "epoch 2 differs"
    );
    // It votes again: with member 3 gone, {1, 2} must still commit.
    let votes = async {
        while !rejoined.is_voter() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let votes = tokio::time::timeout(Duration::from_secs(20), votes).await;
    votes.expect("it is no voter again within 20s");
    stores[0] = Some(rejoined);
    stores[2].take().unwrap().shutdown().await;
    let e3 = rotate_somewhere(&stores).await;
    assert_eq!(e3, KeyEpoch(3));
    let a = wait_for(stores[0].as_ref().unwrap(), e3).await;
    let b = wait_for(stores[1].as_ref().unwrap(), e3).await;
    assert_eq!(a, b, "members disagree on epoch 3");
    for s in stores.into_iter().flatten() {
        s.shutdown().await;
    }
}
