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
use kiseki_transport::config::TlsConfig;
use rcgen::{CertificateParams, Issuer, KeyPair};

/// A test cluster CA: its PEM and the issuer that signs member certs.
struct TestCa {
    pem: String,
    issuer: Issuer<'static, KeyPair>,
}

fn test_ca(name: &str) -> TestCa {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, name);
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    TestCa {
        pem: cert.pem(),
        issuer: Issuer::new(params, key),
    }
}

/// mTLS for one member: a 127.0.0.1 certificate signed by `signer`,
/// trusting `trust` as the cluster CA.
fn member_tls(signer: &TestCa, trust: &TestCa, cn: &str) -> KeyGroupTls {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, cn);
    params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress("127.0.0.1".parse().unwrap()));
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &signer.issuer).unwrap();
    let (cert_pem, key_pem) = (cert.pem(), key.serialize_pem());
    let (client, _) = TlsConfig::client_config(
        trust.pem.as_bytes(),
        cert_pem.as_bytes(),
        key_pem.as_bytes(),
    )
    .unwrap();
    let server = TlsConfig::server_config(
        trust.pem.as_bytes(),
        cert_pem.as_bytes(),
        key_pem.as_bytes(),
    )
    .unwrap();
    KeyGroupTls {
        client: std::sync::Arc::new(client),
        server: std::sync::Arc::new(server),
    }
}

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

fn free_addr() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().to_string()
}

/// Three members form one group and hold one epoch-1 key between them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_members_agree_on_one_key() {
    let ca = test_ca("kiseki test cluster CA");
    let peers: BTreeMap<u64, String> = (1..=3).map(|id| (id, free_addr())).collect();
    let build = |id: u64| {
        let peers = peers.clone();
        let tls = member_tls(&ca, &ca, &format!("keyserver-{id}"));
        async move { OpenRaftKeyStore::new(id, &peers, None, Some(tls)).await }
    };
    let formed = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(build(1), build(2), build(3))
    })
    .await
    .expect("a 3-member key group did not form within 20s");
    let stores = [formed.0.unwrap(), formed.1.unwrap(), formed.2.unwrap()];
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

/// A member whose certificate the cluster CA did not sign cannot join:
/// the other two form the group, and it never receives a key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn member_with_a_foreign_certificate_gets_no_key() {
    let ca = test_ca("kiseki test cluster CA");
    let rogue_ca = test_ca("some other CA");
    let peers: BTreeMap<u64, String> = (1..=3).map(|id| (id, free_addr())).collect();
    let good = |id: u64| {
        let peers = peers.clone();
        let tls = member_tls(&ca, &ca, &format!("keyserver-{id}"));
        async move { OpenRaftKeyStore::new(id, &peers, None, Some(tls)).await }
    };
    // Member 3 trusts the real CA but presents a certificate from another.
    let rogue_tls = member_tls(&rogue_ca, &ca, "keyserver-3");
    let rogue_peers = peers.clone();
    let rogue = tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_secs(8),
            OpenRaftKeyStore::new(3, &rogue_peers, None, Some(rogue_tls)),
        )
        .await
    });
    let (a, b) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(good(1), good(2))
    })
    .await
    .expect("the two trusted members did not form a group within 20s");
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(
        rogue.await.unwrap().is_err(),
        "a member with a foreign certificate obtained the group's key"
    );
    a.shutdown().await;
    b.shutdown().await;
}
