#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! GH #332 phase 1: Internal-mode tenant KEKs in a second Raft group of
//! `kiseki-keyserver` (ADR-028 §6 as amended 2026-12-16), each tenant
//! with a tenant root stored only wrapped under its KEK (ADR-044 rev 3).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_keymanager::node_identity::TestIdentitySource;
use kiseki_keymanager::tenant_keys::TenantKeyGroup;
use kiseki_keymanager::{KeyGroupStorage, KeyManagerError};

mod common;
use common::{member_tls, test_ca, TestCa};

fn tenant(n: u128) -> OrgId {
    OrgId(uuid::Uuid::from_u128(n))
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

/// A tenant's keys are created once, survive a restart unchanged, and
/// never reach the disk in plaintext. The root is stored only wrapped.
#[tokio::test]
async fn tenant_keys_are_created_once_and_survive_restart_sealed() {
    let dir = tempfile::tempdir().unwrap();
    let identity = TestIdentitySource::new(vec![5u8; 32]);
    let storage = || KeyGroupStorage {
        data_dir: dir.path(),
        identity: &identity,
    };
    let t = tenant(7);
    let (kek, root, wrapped) = {
        let g = TenantKeyGroup::start(1, &BTreeMap::new(), Some(storage()), None, None)
            .await
            .unwrap();
        let first = g.ensure(t).await.unwrap();
        let again = g.ensure(t).await.unwrap();
        assert_eq!(first.current_kek(), again.current_kek(), "ensure re-keyed");
        assert_eq!(first.current_epoch(), 1);
        let root = first.unwrap_root().unwrap();
        assert_ne!(*root, [0u8; 32]);
        assert_ne!(
            first.wrapped_root(),
            &root[..],
            "the root is stored unwrapped"
        );
        let out = (*first.current_kek(), *root, first.wrapped_root().to_vec());
        g.shutdown().await;
        out
    };
    let g = tokio::time::timeout(
        Duration::from_secs(20),
        TenantKeyGroup::start(1, &BTreeMap::new(), Some(storage()), None, None),
    )
    .await
    .expect("restart did not finish within 20s")
    .unwrap();
    let back = g.fetch(t).await.unwrap();
    assert_eq!(*back.current_kek(), kek, "KEK changed on restart");
    assert_eq!(
        *back.unwrap_root().unwrap(),
        root,
        "root changed on restart"
    );
    g.shutdown().await;

    for f in files_under(dir.path()) {
        let bytes = std::fs::read(&f).unwrap();
        for (what, needle) in [("KEK", &kek[..]), ("root", &root[..])] {
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle),
                "tenant {what} in plaintext in {}",
                f.display()
            );
        }
    }
    let _ = wrapped;
}

/// KEK rotation re-wraps the root and never changes it (ADR-044 rev 3,
/// I-K20); the old KEK stays available for objects wrapped under it.
#[tokio::test]
async fn kek_rotation_keeps_the_root_and_the_old_kek() {
    let g = TenantKeyGroup::start(1, &BTreeMap::new(), None, None, None)
        .await
        .unwrap();
    let t = tenant(8);
    let k1 = g.ensure(t).await.unwrap();
    let e2 = g.rotate_kek(t).await.unwrap();
    assert_eq!(e2, 2);
    let k2 = g.fetch(t).await.unwrap();
    assert_eq!(k2.current_epoch(), 2);
    assert_ne!(
        k2.current_kek(),
        k1.current_kek(),
        "rotation reused the KEK"
    );
    assert_eq!(k2.kek(1), Some(k1.current_kek()), "epoch-1 KEK lost");
    assert_ne!(k2.wrapped_root(), k1.wrapped_root(), "root not re-wrapped");
    assert_eq!(
        *k2.unwrap_root().unwrap(),
        *k1.unwrap_root().unwrap(),
        "rotation changed the root"
    );
    g.shutdown().await;
}

/// Shred removes a tenant's keys; a shredded id cannot be re-created,
/// and other tenants are untouched.
#[tokio::test]
async fn shred_removes_keys_and_cannot_be_undone() {
    let g = TenantKeyGroup::start(1, &BTreeMap::new(), None, None, None)
        .await
        .unwrap();
    let (a, b) = (tenant(1), tenant(2));
    g.ensure(a).await.unwrap();
    let kb = g.ensure(b).await.unwrap();
    g.shred(a).await.unwrap();
    assert!(matches!(
        g.fetch(a).await,
        Err(KeyManagerError::TenantShredded)
    ));
    assert!(matches!(
        g.ensure(a).await,
        Err(KeyManagerError::TenantShredded)
    ));
    assert_eq!(
        g.fetch(b).await.unwrap().current_kek(),
        kb.current_kek(),
        "shredding one tenant touched another"
    );
    assert!(matches!(
        g.fetch(tenant(3)).await,
        Err(KeyManagerError::TenantNotFound)
    ));
    g.shutdown().await;
}

/// Whichever of the two the log has first: the shred stands, and a rotation that comes after it
/// makes no key. One that read the old key before the shred must not put a new one in its place.
#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_does_not_bring_back_what_is_shredded() {
    let g = TenantKeyGroup::start(1, &BTreeMap::new(), None, None, None)
        .await
        .unwrap();
    for n in 1..=40 {
        let t = tenant(n);
        g.ensure(t).await.unwrap();
        // Both are on their way before either is applied, in this order or the other.
        let (rotated, shredded) = if n % 2 == 0 {
            tokio::join!(g.rotate_kek(t), g.shred(t))
        } else {
            let (shredded, rotated) = tokio::join!(g.shred(t), g.rotate_kek(t));
            (rotated, shredded)
        };
        shredded.unwrap();
        match rotated {
            Ok(epoch) => assert_eq!(epoch, 2),
            Err(e) => assert!(matches!(e, KeyManagerError::TenantShredded), "{e:?}"),
        }
        let gone = |e| matches!(e, KeyManagerError::TenantShredded);
        assert!(gone(g.fetch(t).await.map(drop).unwrap_err()), "tenant {n}");
        assert!(gone(g.rotate_kek(t).await.unwrap_err()), "tenant {n}");
    }
    g.shutdown().await;
}

/// Under the cluster's own key are the audit log's segments of all tenants.
#[tokio::test]
async fn the_clusters_own_key_is_never_destroyed() {
    let g = TenantKeyGroup::start(1, &BTreeMap::new(), None, None, None)
        .await
        .unwrap();
    let there = g.ensure(OrgId::CLUSTER).await.unwrap();
    let refused = |e| matches!(e, KeyManagerError::ShredRefused(_));
    assert!(refused(g.shred(OrgId::CLUSTER).await.unwrap_err()));
    let why = || "a mistake".to_owned();
    let proposed = g.propose_shred(OrgId::CLUSTER, why(), "CN=eve".into(), 1, 1, false);
    assert!(refused(proposed.await.unwrap_err()));
    let still = g.fetch(OrgId::CLUSTER).await.unwrap();
    assert_eq!(still.current_kek(), there.current_kek());
    g.shutdown().await;
}

/// Three members of one group. Another process can take a port between
/// `free_addr` and the member that wants it; the group is then tried again.
async fn form(ca: &TestCa) -> [TenantKeyGroup; 3] {
    for _ in 0..5 {
        let peers: BTreeMap<u64, String> = (1..=3).map(|id| (id, free_addr())).collect();
        let start = |id: u64| {
            let peers = peers.clone();
            let tls = member_tls(ca, ca, &format!("keyserver-{id}"));
            async move { TenantKeyGroup::start(id, &peers, None, Some(tls), None).await }
        };
        let formed = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::try_join!(start(1), start(2), start(3))
        });
        match formed.await.expect("no 3-member tenant group within 20s") {
            Ok((a, b, c)) => return [a, b, c],
            Err(e) => eprintln!("trying other ports: {e}"),
        }
    }
    panic!("no free ports in five attempts");
}

/// Three members agree on a tenant's keys; the group shares one Raft
/// port with nothing else here, but runs its own group id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_members_agree_on_a_tenant() {
    let ca = test_ca("kiseki test cluster CA");
    let groups = form(&ca).await;
    let t = tenant(9);
    let created = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            for g in &groups {
                if let Ok(k) = g.ensure(t).await {
                    return k;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("no member created the tenant within 20s");
    for g in &groups {
        let k = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(k) = g.fetch(t).await {
                    return k;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("tenant keys did not replicate within 10s");
        assert_eq!(k.current_kek(), created.current_kek());
        assert_eq!(*k.unwrap_root().unwrap(), *created.unwrap_root().unwrap());
    }
    for g in groups {
        g.shutdown().await;
    }
}

/// I-K15, I-CC12: a member cut off from its group cannot know whether a
/// tenant has been shredded since, so it hands out no keys.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_cut_off_from_its_group_hands_out_no_keys() {
    let ca = test_ca("kiseki test cluster CA");
    let [a, b, c] = form(&ca).await;
    let t = tenant(9);
    tokio::time::timeout(Duration::from_secs(20), async {
        while a.ensure(t).await.is_err() && b.ensure(t).await.is_err() && c.ensure(t).await.is_err()
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        while c.fetch(t).await.is_err() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the tenant did not reach every member within 20s");
    a.shutdown().await;
    b.shutdown().await;
    assert!(
        matches!(c.ensure(t).await, Err(KeyManagerError::Unavailable)),
        "a member without a quorum handed out a tenant's keys"
    );
    c.shutdown().await;
}

mod own_key {
    use super::*;
    use kiseki_crypto::chunk_id::digest_of;
    use kiseki_keymanager::own_key::{Config, Share, Step};
    use uuid::Uuid;

    const SECRET: [u8; 32] = [5; 32];

    fn config() -> Config {
        let text = str::to_owned;
        Config {
            address: text("https://vault"),
            login: text("cert"),
            role: text("kiseki"),
            mount: text("transit"),
            key: text("a"),
            ..Config::default()
        }
    }

    /// Everything from the mark to a configuration in force.
    async fn take_one(g: &TenantKeyGroup, t: OrgId, id: Uuid) -> Result<(), KeyManagerError> {
        let at_ms = 1;
        for step in [
            Step::Mark { at_ms: 1 },
            Step::Propose {
                id,
                config: config(),
                secret_hash: digest_of(&SECRET),
                at_ms,
            },
            Step::Fill {
                id,
                secret: SECRET,
                share: Share {
                    wrapped: b"vault:v1:x".to_vec(),
                    check: [3; 32],
                },
                by: "node-1".into(),
                at_ms,
            },
            Step::Adopt {
                id,
                digest: config().digest(),
                at_ms,
            },
        ] {
            g.take_step(t, step).await?;
        }
        Ok(())
    }

    /// The request of a mount must not decide that the tenant has Internal keys.
    #[tokio::test]
    async fn a_tenant_that_takes_its_own_key_has_none_before_it_is_in_force() {
        let dir = tempfile::tempdir().unwrap();
        let identity = TestIdentitySource::new(vec![5u8; 32]);
        let storage = || KeyGroupStorage {
            data_dir: dir.path(),
            identity: &identity,
        };
        let nobody = BTreeMap::new();
        let start = || TenantKeyGroup::start(1, &nobody, Some(storage()), None, None);
        let (t, id) = (tenant(7), Uuid::from_u128(70));
        let g = start().await.unwrap();
        g.take_step(t, Step::Mark { at_ms: 1 }).await.unwrap();
        let none = |e| matches!(e, Err(KeyManagerError::OwnKeyAwaited));
        assert!(none(g.ensure(t).await));
        assert!(none(g.ensure(t).await));
        let (own, has_keys) = g.own_key(t).await.unwrap();
        assert!(own.is_some() && !has_keys);

        take_one(&g, t, id).await.unwrap();
        let halves = g.ensure(t).await.unwrap();
        assert_eq!(halves.own().map(|own| own.id), Some(id));
        g.shutdown().await;

        let g = start().await.unwrap();
        let back = g.fetch(t).await.unwrap();
        assert_eq!(back.own(), halves.own());
        assert_eq!(back.current_kek(), halves.current_kek());
        // Names and credentials come from the root, so it stays at a rotation.
        g.rotate_kek(t).await.unwrap();
        let rotated = g.fetch(t).await.unwrap();
        assert_eq!(rotated.own(), halves.own());
        assert_eq!(
            *rotated.unwrap_root().unwrap(),
            *halves.unwrap_root().unwrap()
        );
        g.shutdown().await;
    }

    #[tokio::test]
    async fn who_has_keys_or_lost_them_takes_none() {
        let nobody = BTreeMap::new();
        let g = TenantKeyGroup::start(1, &nobody, None, None, None);
        let g = g.await.unwrap();
        g.ensure(tenant(7)).await.unwrap();
        for t in [tenant(7), OrgId::CLUSTER, OrgId::BOOTSTRAP] {
            let refused = g.take_step(t, Step::Mark { at_ms: 1 }).await;
            assert!(
                matches!(refused, Err(KeyManagerError::OwnKeyRefused(_))),
                "{t:?}"
            );
            assert!(g.ensure(t).await.unwrap().own().is_none());
        }

        let t = tenant(8);
        take_one(&g, t, Uuid::from_u128(80)).await.unwrap();
        g.ensure(t).await.unwrap();
        g.shred(t).await.unwrap();
        let gone = |e: KeyManagerError| matches!(e, KeyManagerError::TenantShredded);
        assert!(gone(g.own_key(t).await.map(drop).unwrap_err()));
        assert!(gone(
            take_one(&g, t, Uuid::from_u128(81)).await.unwrap_err()
        ));
        assert!(gone(g.ensure(t).await.map(drop).unwrap_err()));
        g.shutdown().await;
    }
}
