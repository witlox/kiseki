//! @lemma I-Acc2, I-Acc3, I-Acc5. Leases on files (`I-NG10`, `I-NG12`, `I-NG18`, ADR-042
//! §9.1) over the native API, on a real Raft log: two servers that share nothing but the log.
#![cfg(feature = "native")]
#![allow(
    clippy::unwrap_used,
    clippy::many_single_char_names,
    clippy::unnecessary_wraps
)]

use std::sync::Arc;
use std::time::Duration;

#[path = "common/edge.rs"]
#[allow(dead_code)]
mod edge;
#[path = "common/hydrate.rs"]
#[allow(dead_code)]
mod hydrate;
#[path = "common/lists.rs"]
mod lists;
#[path = "common/shards.rs"]
mod shards;

use kiseki_common::ids::{CompositionId, OrgId};
use kiseki_common::rights::{Entry, Right, Rights, Source, Who};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::hydrator_registry::set_hydrator_paused;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::native::signing_keys::SigningKeys;
use kiseki_gateway::native::tcp_framed::dispatch::dispatch_verb;
use kiseki_gateway::native::tcp_framed::TcpFramedPrincipal;
use kiseki_gateway::native::ServerImpl;
use kiseki_proto::native_contract::posix_errno::Fenced;
use kiseki_proto::native_contract::wire_tcp_framed::WireStatus;
use kiseki_proto::native_contract::ConnectionId;
use kiseki_proto::v1::native as np;
use lists::{entry, makes, person, NS, TENANT};
use np::acquire_lease_response::Outcome;
use np::under_lease_request::Request;
use shards::{There, NEW};
use tonic::{Code, Status};

const LONG: u64 = 30_000;
/// The shard counts its age, and the first time that it adds something does not count.
const SHORT: u64 = 300;
const CHANGED: &str = "ECHANGED";

/// A server with a file layer of its own.
struct Node {
    server: ServerImpl,
}

fn control(key: u8) -> Option<np::ControlFields> {
    Some(np::ControlFields {
        tenant_id: Some(kiseki_proto::v1::OrgId {
            value: TENANT.0.to_string(),
        }),
        idempotency_key: vec![key; 8],
        ..Default::default()
    })
}

fn namespace() -> Option<kiseki_proto::v1::NamespaceId> {
    let value = NS.0.to_string();
    Some(kiseki_proto::v1::NamespaceId { value })
}

fn of(tenant: OrgId) -> TcpFramedPrincipal {
    let san = format!("spiffe://kiseki/tenant/{}", tenant.0);
    TcpFramedPrincipal::new(san.as_str(), ConnectionId(1))
}

fn a_node(kind: np::NodeKind, id: CompositionId) -> np::Node {
    np::Node {
        kind: kind.into(),
        id: id.0.as_bytes().to_vec(),
    }
}

fn root() -> Option<np::Node> {
    Some(np::Node {
        kind: np::NodeKind::Root.into(),
        id: vec![],
    })
}

fn proof(file: &np::Node, lease: &np::LeaseGrant) -> np::LeaseProof {
    np::LeaseProof {
        node: Some(file.clone()),
        lease_id: lease.lease_id.clone(),
        fencing_token: lease.fencing_token,
    }
}

fn write(file: &np::Node, offset: u64, data: &[u8], key: u8) -> Request {
    Request::Write(np::WriteRequest {
        control: control(key),
        namespace_id: namespace(),
        node: Some(file.clone()),
        offset,
        data: data.to_vec(),
        stable: false,
    })
}

fn fsync(file: &np::Node, key: u8) -> Request {
    Request::Fsync(np::FsyncRequest {
        control: control(key),
        namespace_id: namespace(),
        node: Some(file.clone()),
    })
}

fn cut(file: &np::Node, size: Option<u64>, mode: Option<u32>) -> Request {
    Request::Setattr(np::SetattrRequest {
        control: control(3),
        namespace_id: namespace(),
        node: Some(file.clone()),
        update: Some(np::AttrUpdate { size, mode }),
    })
}

fn create(name: &str, mode: np::CreateMode) -> Request {
    Request::Create(np::CreateRequest {
        control: control(4),
        namespace_id: namespace(),
        parent: root(),
        name: name.into(),
        mode: mode.into(),
        ..Default::default()
    })
}

fn unlink(name: &str, key: u8) -> Request {
    Request::Unlink(np::UnlinkRequest {
        control: control(key),
        namespace_id: namespace(),
        parent: root(),
        name: name.into(),
    })
}

fn rename(from: &str, to: &str, key: u8) -> Request {
    Request::Rename(np::RenameRequest {
        control: control(key),
        namespace_id: namespace(),
        src_parent: root(),
        src_name: from.into(),
        dst_parent: root(),
        dst_name: to.into(),
    })
}

impl Node {
    fn of(there: &There) -> Self {
        let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
        let keys = Arc::new(SigningKeys::new(&key, 60_000));
        let server = ServerImpl::new(Arc::clone(&there.gw) as _, keys);
        Self { server }
    }

    async fn ask(&self, file: &np::Node, ttl_ms: u64) -> Result<Outcome, Status> {
        self.ask_as(TENANT, file, ttl_ms).await
    }

    async fn ask_as(
        &self,
        tenant: OrgId,
        file: &np::Node,
        requested_ttl_ms: u64,
    ) -> Result<Outcome, Status> {
        let mut control = control(1);
        control.as_mut().unwrap().tenant_id.as_mut().unwrap().value = tenant.0.to_string();
        let req = np::AcquireLeaseRequest {
            control,
            namespace_id: namespace(),
            node: Some(file.clone()),
            mode: np::LeaseMode::Write.into(),
            requested_ttl_ms,
        };
        let answer = self.server.acquire_lease(&of(tenant), req).await?;
        Ok(answer.outcome.unwrap())
    }

    async fn take(&self, file: &np::Node, ttl_ms: u64) -> np::LeaseGrant {
        match self.ask(file, ttl_ms).await.unwrap() {
            Outcome::Grant(lease) => lease,
            other => panic!("no lease: {other:?}"),
        }
    }

    /// Wait until the lease of somebody else is over.
    async fn take_after(&self, file: &np::Node) -> np::LeaseGrant {
        for _ in 0..600 {
            match self.ask(file, LONG).await.unwrap() {
                Outcome::Grant(lease) => return lease,
                Outcome::Held(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                other @ Outcome::Draining(_) => panic!("{other:?}"),
            }
        }
        panic!("the lease never ended");
    }

    async fn renew(&self, file: &np::Node, lease_id: &[u8]) -> Result<np::LeaseGrant, Status> {
        let req = np::RenewFileLeaseRequest {
            control: control(1),
            namespace_id: namespace(),
            node: Some(file.clone()),
            lease_id: lease_id.to_vec(),
            ttl_ms: LONG,
        };
        let answer = self.server.renew_file_lease(&of(TENANT), req).await?;
        match answer.outcome.unwrap() {
            np::renew_lease_response::Outcome::Grant(lease) => Ok(lease),
            other @ np::renew_lease_response::Outcome::Expired(_) => panic!("{other:?}"),
        }
    }

    async fn release(&self, file: &np::Node, lease_id: &[u8]) -> Result<(), Status> {
        let req = np::ReleaseFileLeaseRequest {
            control: control(1),
            namespace_id: namespace(),
            node: Some(file.clone()),
            lease_id: lease_id.to_vec(),
        };
        let answer = self.server.release_file_lease(&of(TENANT), req).await;
        answer.map(|_| ())
    }

    async fn under(&self, proofs: &[np::LeaseProof], request: Request) -> Result<(), Status> {
        let req = np::UnderLeaseRequest {
            proofs: proofs.to_vec(),
            request: Some(request),
        };
        let answer = self.server.under_lease(&of(TENANT), req).await?;
        assert!(answer.response.is_some());
        Ok(())
    }

    /// The same without a lease.
    async fn write(&self, file: &np::Node, data: &[u8]) {
        let (Request::Write(write), Request::Fsync(fsync)) =
            (write(file, 0, data, 90), fsync(file, 91))
        else {
            unreachable!()
        };
        self.server.write(&of(TENANT), write).await.unwrap();
        self.server.fsync(&of(TENANT), fsync).await.unwrap();
    }

    async fn read(&self, file: &np::Node) -> Vec<u8> {
        let req = np::ReadRequest {
            control: control(1),
            namespace_id: namespace(),
            node: Some(file.clone()),
            offset: 0,
            length: 1 << 20,
        };
        self.server.read(&of(TENANT), req).await.unwrap().data
    }

    async fn has(&self, name: &str) -> bool {
        let req = np::PathLookupRequest {
            control: control(1),
            namespace_id: namespace(),
            parent: root(),
            name: name.into(),
        };
        match self.server.path_lookup(&of(TENANT), req).await {
            Ok(_) => true,
            Err(e) if e.code() == Code::NotFound => false,
            Err(e) => panic!("{e:?}"),
        }
    }
}

async fn file(there: &There, name: &str, data: &[u8]) -> np::Node {
    a_node(np::NodeKind::File, there.put(name, data).await)
}

/// Three names that one shard has: nothing is renamed to another one.
async fn names_together(there: &There, begin: &str) -> [String; 3] {
    let mut found = Vec::new();
    let shard = there.mapped(begin).await.0;
    for n in 0..1_000 {
        let name = format!("{begin}{n}");
        if there.mapped(&name).await.0 == shard {
            found.push(name);
        }
        if let [a, b, c] = &found[..] {
            return [a.clone(), b.clone(), c.clone()];
        }
    }
    panic!("no names in {shard:?}");
}

fn fenced(answer: &Result<(), Status>) -> Fenced {
    let refused = answer.as_ref().unwrap_err();
    assert_eq!(refused.code(), Code::Aborted, "{refused:?}");
    Fenced::read(refused.message()).unwrap_or_else(|| panic!("{refused:?}"))
}

fn why(answer: &Result<(), Status>) -> (Code, &str) {
    let refused = answer.as_ref().unwrap_err();
    (refused.code(), refused.message())
}

/// What A wrote under a lease that is over does not come after what B wrote under the next one,
/// although they are at two servers and A had an answer to its write.
#[tokio::test(flavor = "multi_thread")]
async fn who_lost_the_lease_changes_nothing() {
    let there = There::new().await;
    let (one, two) = (Node::of(&there), Node::of(&there));
    let f = file(&there, "f", b"before").await;
    let a = one.take(&f, SHORT).await;
    assert_eq!(a.fencing_token, 1);
    let held = two.ask(&f, LONG).await.unwrap();
    assert!(matches!(held, Outcome::Held(_)), "{held:?}");
    one.under(&[proof(&f, &a)], write(&f, 0, b"late A", 10))
        .await
        .unwrap();

    let b = two.take_after(&f).await;
    assert_eq!(b.fencing_token, 2);
    two.under(&[proof(&f, &b)], write(&f, 0, b"by B!!", 11))
        .await
        .unwrap();
    two.under(&[proof(&f, &b)], fsync(&f, 12)).await.unwrap();

    // It cannot know whether this server stored a part of it before.
    let told = Fenced {
        current: 2,
        taken: None,
    };
    let flushed = one.under(&[proof(&f, &a)], fsync(&f, 13)).await;
    assert_eq!(fenced(&flushed), told);
    // It holds nothing for it any more, and says so again.
    let again = one.under(&[proof(&f, &a)], fsync(&f, 14)).await;
    assert_eq!(fenced(&again), told);
    assert_eq!(two.read(&f).await, b"by B!!");
}

/// A lease that is over, and that nobody has got since, still lets its holder finish.
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_that_nobody_took_since_is_good() {
    let there = There::new().await;
    let node = Node::of(&there);
    let f = file(&there, "f", b"before").await;
    let a = node.take(&f, 1).await;
    // The shard adds to the age every 5 s, and the first time does not count.
    tokio::time::sleep(Duration::from_secs(12)).await;
    let by = [proof(&f, &a)];
    node.under(&by, write(&f, 0, b"after!", 10)).await.unwrap();
    node.under(&by, fsync(&f, 11)).await.unwrap();
    assert_eq!(node.read(&f).await, b"after!");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renewed_lease_keeps_its_token_and_a_released_one_is_over() {
    let there = There::new().await;
    let node = Node::of(&there);
    let f = file(&there, "f", b"before").await;
    let a = node.take(&f, LONG).await;
    let renewed = node.renew(&f, &a.lease_id).await.unwrap();
    assert_eq!(renewed.fencing_token, a.fencing_token);
    assert_eq!(renewed.lease_id, a.lease_id);

    node.release(&f, &a.lease_id).await.unwrap();
    // The answer may have been lost.
    node.release(&f, &a.lease_id).await.unwrap();
    for refused in [
        node.release(&f, &[9; 16]).await,
        node.renew(&f, &[9; 16]).await.map(|_| ()),
    ] {
        assert_eq!(why(&refused), (Code::NotFound, "lease_id not found"));
    }
    let late = node.under(&[proof(&f, &a)], cut(&f, Some(0), None)).await;
    fenced(&late);
    assert_eq!(node.take(&f, LONG).await.fencing_token, 2);
    let refused = node.release(&f, &a.lease_id).await;
    assert_eq!(why(&refused), (Code::NotFound, "lease_id not found"));
}

/// A token is a small number that anybody can guess. The id is not.
#[tokio::test(flavor = "multi_thread")]
async fn the_right_number_with_another_id_is_nothing() {
    let there = There::new().await;
    let node = Node::of(&there);
    let f = file(&there, "f", b"before").await;
    let a = node.take(&f, LONG).await;
    let guessed = np::LeaseProof {
        lease_id: vec![9; 16],
        ..proof(&f, &a)
    };
    let refused = node.under(&[guessed], cut(&f, Some(0), None)).await;
    assert_eq!(fenced(&refused).taken, Some(false));
    let other = np::LeaseProof {
        fencing_token: a.fencing_token + 1,
        ..proof(&f, &a)
    };
    fenced(&node.under(&[other], cut(&f, Some(0), None)).await);
    assert_eq!(node.read(&f).await, b"before");
}

#[tokio::test(flavor = "multi_thread")]
async fn every_change_is_judged() {
    let there = There::new().await;
    let node = Node::of(&there);
    for (n, stale) in [true, false].into_iter().enumerate() {
        let [f, g, h] = names_together(&there, &format!("f{n}-")).await;
        let (a, b) = (
            file(&there, &f, b"one").await,
            file(&there, &g, b"two").await,
        );
        let (of_a, of_b) = (node.take(&a, LONG).await, node.take(&b, LONG).await);
        if stale {
            node.release(&a, &of_a.lease_id).await.unwrap();
        }
        let (by_a, by_b) = (proof(&a, &of_a), proof(&b, &of_b));
        let check = |answer: Result<(), Status>, what: &str| {
            if stale {
                assert_eq!(fenced(&answer).taken, Some(false), "{what}");
            } else {
                answer.unwrap_or_else(|e| panic!("{what}: {e:?}"));
            }
        };
        let one = std::slice::from_ref(&by_a);
        let flushed = node.under(one, fsync(&a, 20)).await;
        if stale {
            assert_eq!(fenced(&flushed).taken, None);
        } else {
            flushed.unwrap();
        }
        check(node.under(one, cut(&a, Some(2), None)).await, "size");
        let to_nothing = create(&f, np::CreateMode::Truncate);
        check(node.under(one, to_nothing).await, "truncate");
        let mut stable = write(&a, 0, b"new", 21);
        if let Request::Write(write) = &mut stable {
            write.stable = true;
        }
        check(node.under(one, stable).await, "write");
        let left: &[u8] = if stale { b"one" } else { b"new" };
        assert_eq!(node.read(&a).await, left);

        // The record says the token of the first.
        let mixed = [by_a.clone(), by_b.clone()];
        let refused = node.under(&mixed, rename(&g, &f, 25)).await;
        assert_eq!(why(&refused).0, Code::InvalidArgument, "{refused:?}");
        // Over another one: the lease of either file can be the one that is over.
        let both = [by_b.clone(), by_a.clone()];
        check(
            node.under(&both, rename(&g, &f, 22)).await,
            "rename over it",
        );
        if stale {
            assert_eq!(node.read(&b).await, b"two");
            check(node.under(one, rename(&f, &h, 23)).await, "rename");
            check(node.under(one, unlink(&f, 24)).await, "unlink");
            assert!(node.has(&f).await && node.has(&g).await);
        } else {
            assert!(!node.has(&g).await);
            let by_b = std::slice::from_ref(&by_b);
            check(node.under(by_b, rename(&f, &h, 23)).await, "rename");
            check(node.under(by_b, unlink(&h, 24)).await, "unlink");
            assert!(!node.has(&h).await);
        }
    }
}

/// A lease that is not looked at would be the worst answer.
#[tokio::test(flavor = "multi_thread")]
async fn what_nobody_could_judge_is_refused() {
    let there = There::new().await;
    let node = Node::of(&there);
    let f = file(&there, "f", b"before").await;
    let g = file(&there, "g", b"other").await;
    let a = proof(&f, &node.take(&f, LONG).await);
    let b = proof(&g, &node.take(&g, LONG).await);
    let one = std::slice::from_ref(&a);
    let of_none = np::LeaseProof {
        fencing_token: 0,
        ..a.clone()
    };
    let short = np::LeaseProof {
        lease_id: vec![1; 15],
        ..a.clone()
    };
    let of_root = np::LeaseProof {
        node: root(),
        ..a.clone()
    };
    let refused = node.under(&[of_root], unlink("f", 1)).await;
    assert_eq!(why(&refused), (Code::FailedPrecondition, "EISDIR"));
    let both = [a.clone(), b.clone()];
    let twice = [a.clone(), a.clone()];
    for (what, proofs, request) in [
        ("no proof", &[][..], write(&f, 0, b"x", 1)),
        ("no token", &[of_none], write(&f, 0, b"x", 1)),
        ("a short id", &[short], write(&f, 0, b"x", 1)),
        ("of another file", &both[1..], write(&f, 0, b"x", 1)),
        ("two for one", &both, fsync(&f, 1)),
        ("twice the same", &twice, rename("f", "h", 1)),
        ("two to remove one", &both, unlink("f", 1)),
        ("a mode", one, cut(&f, Some(1), Some(0o600))),
        ("no size", one, cut(&f, None, None)),
        ("no change", one, create("f", np::CreateMode::Open)),
        ("a new one", one, create("f", np::CreateMode::Exclusive)),
    ] {
        let refused = node.under(proofs, request).await;
        assert_eq!(
            why(&refused).0,
            Code::InvalidArgument,
            "{what}: {refused:?}"
        );
    }
    let nothing = np::UnderLeaseRequest {
        proofs: one.to_vec(),
        request: None,
    };
    let refused = node.server.under_lease(&of(TENANT), nothing).await;
    assert_eq!(refused.unwrap_err().code(), Code::InvalidArgument);

    // It makes no file, and touches none that is not the lease's.
    let made = node.under(one, create("h", np::CreateMode::Truncate)).await;
    assert_eq!(why(&made).0, Code::NotFound);
    assert!(!node.has("h").await);
    for other in [create("g", np::CreateMode::Truncate), unlink("g", 2)] {
        assert_eq!(why(&node.under(one, other).await), (Code::Aborted, CHANGED));
    }
    assert_eq!(node.read(&f).await, b"before");
    assert_eq!(node.read(&g).await, b"other");
}

/// Somebody without a lease is not held up. The holder read what was there before, so what
/// follows from that does not go on top.
#[tokio::test(flavor = "multi_thread")]
async fn a_holder_hears_that_somebody_changed_the_file() {
    let there = There::new().await;
    let (one, two) = (Node::of(&there), Node::of(&there));
    let f = file(&there, "f", b"before").await;
    let by = [proof(&f, &one.take(&f, LONG).await)];
    one.under(&by, write(&f, 0, b"A", 10)).await.unwrap();
    two.write(&f, b"BBBBBB").await;

    let changed = (Code::Aborted, CHANGED);
    let flushed = one.under(&by, fsync(&f, 11)).await;
    assert_eq!(why(&flushed), changed);
    // The answer may have been lost.
    assert_eq!(why(&one.under(&by, fsync(&f, 11)).await), changed);
    assert_eq!(one.read(&f).await, b"BBBBBB");
    one.under(&by, write(&f, 1, b"A", 12)).await.unwrap();
    one.under(&by, fsync(&f, 13)).await.unwrap();
    assert_eq!(two.read(&f).await, b"BABBBB");
}

/// Until this is dropped, the server does not see what the log took.
struct Behind;

impl Behind {
    fn now() -> Self {
        set_hydrator_paused(true);
        Self
    }
}

impl Drop for Behind {
    fn drop(&mut self) {
        set_hydrator_paused(false);
    }
}

/// The token comes first: a repeat is not told that all is well by a server that remembers it.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeat_is_judged_too() {
    // Each change has a cluster of its own. In one, the second to come waits until the server
    // sees the first, which it does not here, and does not get into the log.
    let (there, other) = (There::new().await, There::new().await);
    let (one, two) = (Node::of(&there), Node::of(&there));
    let (three, four) = (Node::of(&other), Node::of(&other));
    let [f_name, g_name, _] = names_together(&there, "f").await;
    let f = file(&there, &f_name, b"before").await;
    let h = file(&other, "h", b"before").await;
    let by = [proof(&f, &one.take(&f, SHORT).await)];
    let to_flush = [proof(&h, &three.take(&h, SHORT).await)];
    three
        .under(&to_flush, write(&h, 0, b"after!", 10))
        .await
        .unwrap();
    let renamed = || rename(&f_name, &g_name, 11);
    let flushed = || fsync(&h, 12);
    {
        let _behind = Behind::now();
        let (first, second) =
            tokio::join!(one.under(&by, renamed()), three.under(&to_flush, flushed()));
        assert_eq!(why(&first).0, Code::Unavailable, "{first:?}");
        assert_eq!(why(&second).0, Code::Unavailable, "{second:?}");
    }
    // Both were made.
    assert!(two.has(&g_name).await && !two.has(&f_name).await);
    assert_eq!(four.read(&h).await, b"after!");
    let done = |now: np::LeaseGrant| Fenced {
        current: now.fencing_token,
        taken: Some(true),
    };
    let of_f = done(two.take_after(&f).await);
    let of_h = done(four.take_after(&h).await);

    assert_eq!(fenced(&one.under(&by, renamed()).await), of_f);
    assert_eq!(fenced(&three.under(&to_flush, flushed()).await), of_h);
}

/// A server stores what it holds when somebody reads the file. The holder does not hear of it,
/// so it is not told later that nothing was done.
#[tokio::test(flavor = "multi_thread")]
async fn a_flush_does_not_say_that_nothing_was_stored() {
    let there = There::new().await;
    let (one, two) = (Node::of(&there), Node::of(&there));
    let f = file(&there, "f", b"before").await;
    let by = [proof(&f, &one.take(&f, LONG).await)];
    one.under(&by, write(&f, 0, b"by A!!", 10)).await.unwrap();
    assert_eq!(one.read(&f).await, b"by A!!");
    one.release(&f, &by[0].lease_id).await.unwrap();
    two.take(&f, LONG).await;
    let told = Fenced {
        current: 2,
        taken: None,
    };
    assert_eq!(fenced(&one.under(&by, fsync(&f, 11)).await), told);
}

/// A refusal is an answer: nothing goes on waiting for a change that the log does not have.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_refused_leaves_nothing_behind() {
    let there = There::new().await;
    let node = Node::of(&there);
    let f = file(&there, "f", b"before").await;
    let by = [np::LeaseProof {
        lease_id: vec![9; 16],
        ..proof(&f, &node.take(&f, LONG).await)
    }];
    let tasks = || {
        let now = tokio::runtime::Handle::current().metrics();
        now.num_alive_tasks()
    };
    fenced(&node.under(&by, unlink("f", 1)).await);
    let before = tasks();
    for key in 2..42 {
        fenced(&node.under(&by, unlink("f", key)).await);
    }
    let after = tasks();
    assert!(after < before + 20, "{before} tasks, then {after}");
}

/// Nobody has to say how long. Whoever does not gets half a minute, and not a lease that is
/// over at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_lasts_half_a_minute_if_nobody_says_how_long() {
    let there = There::new().await;
    let node = Node::of(&there);
    let f = file(&there, "f", b"before").await;
    let a = node.take(&f, 0).await;
    tokio::time::sleep(Duration::from_secs(12)).await;
    let held = node.ask(&f, LONG).await.unwrap();
    assert!(matches!(held, Outcome::Held(_)), "{held:?}");
    let by = [proof(&f, &a)];
    node.under(&by, cut(&f, Some(1), None)).await.unwrap();
}

/// `I-NG14`: the client hears how long the shard's leader still serves.
#[tokio::test(flavor = "multi_thread")]
async fn a_leader_that_goes_gives_no_long_lease() {
    let there = There::new().await;
    let node = Node::of(&there);
    let f = file(&there, "f", b"before").await;
    *there.drains.lock().unwrap() = Some(1_000);
    let refused = node.ask(&f, LONG).await.unwrap();
    assert!(matches!(refused, Outcome::Draining(_)), "{refused:?}");
    let short = node.ask(&f, 900).await.unwrap();
    assert!(matches!(short, Outcome::Grant(_)), "{short:?}");
}

/// What is dropped is the holder's, and nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn others_lose_nothing_when_a_holder_is_refused() {
    let there = There::new().await;
    let node = Node::of(&there);
    let (f, g) = (
        file(&there, "f", b"before").await,
        file(&there, "g", b"other").await,
    );
    let a = node.take(&f, LONG).await;
    let by = [proof(&f, &a)];
    let Request::Write(beside) = write(&g, 0, b"OTHER", 10) else {
        unreachable!()
    };
    let before = node.server.write(&of(TENANT), beside).await.unwrap();
    node.under(&by, write(&f, 0, b"A", 11)).await.unwrap();
    node.release(&f, &a.lease_id).await.unwrap();
    // Nobody waits for this one.
    assert_eq!(node.read(&f).await, b"before");
    let Request::Fsync(beside) = fsync(&g, 13) else {
        unreachable!()
    };
    let after = node.server.fsync(&of(TENANT), beside).await.unwrap();
    assert_eq!(before.verifier, after.verifier);
    assert_eq!(node.read(&g).await, b"OTHER");
    fenced(&node.under(&by, fsync(&f, 12)).await);
}

/// The shard that has the file after a split has its lease.
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_goes_where_the_file_goes() {
    let there = There::new().await;
    let (one, two) = (Node::of(&there), Node::of(&there));
    let f = file(&there, "f", b"before").await;
    let a = one.take(&f, LONG).await;
    let by = [proof(&f, &a)];
    let (from, key) = there.cut_at("f").await;
    there.record(from, key);
    assert_eq!(there.mapped("f").await.0, NEW);
    let held = two.ask(&f, LONG).await.unwrap();
    assert!(matches!(held, Outcome::Held(_)), "{held:?}");
    one.under(&by, write(&f, 0, b"after!", 10)).await.unwrap();
    one.under(&by, fsync(&f, 11)).await.unwrap();
    assert_eq!(two.read(&f).await, b"after!");
    let renewed = one.renew(&f, &a.lease_id).await.unwrap();
    assert_eq!(renewed.fencing_token, a.fencing_token);
    one.release(&f, &a.lease_id).await.unwrap();
    let b = two.take(&f, LONG).await;
    assert!(b.fencing_token > a.fencing_token);
    fenced(&one.under(&by, cut(&f, Some(0), None)).await);
}

/// The next shard has it when the lowest one is merged into it.
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_survives_a_merge() {
    let there = There::new().await;
    let (one, two) = (Node::of(&there), Node::of(&there));
    let lowest = there.mapped_shards()[0];
    let mut name = String::new();
    for n in 0..1_000 {
        name = format!("n{n}");
        if there.mapped(&name).await.0 == lowest {
            break;
        }
    }
    let g = file(&there, &name, b"before").await;
    let c = one.take(&g, LONG).await;
    there.merge().await;
    assert_ne!(there.mapped(&name).await.0, lowest);
    let by = [proof(&g, &c)];
    one.under(&by, cut(&g, Some(1), None)).await.unwrap();
    let held = two.ask(&g, LONG).await.unwrap();
    assert!(matches!(held, Outcome::Held(_)), "{held:?}");
    assert_eq!(two.read(&g).await, b"b");
}

/// In the framed protocol the data of a write comes beside the message.
#[tokio::test(flavor = "multi_thread")]
async fn a_framed_write_under_a_lease_has_its_data() {
    let there = There::new().await;
    let node = Node::of(&there);
    let f = file(&there, "f", b"before").await;
    let by = proof(&f, &node.take(&f, LONG).await);
    let send = |request, bulk: &'static [u8]| {
        let req = np::UnderLeaseRequest {
            proofs: vec![by.clone()],
            request: Some(request),
        };
        let asked = postcard::to_allocvec(&req).unwrap();
        let node = &node;
        async move { dispatch_verb(&node.server, &of(TENANT), "under_lease", &asked, bulk).await }
    };
    let (status, ..) = send(write(&f, 0, b"", 10), b"framed").await;
    assert_eq!(status, WireStatus::Ok);
    let (status, ..) = send(fsync(&f, 11), b"").await;
    assert_eq!(status, WireStatus::Ok);
    assert_eq!(node.read(&f).await, b"framed");

    // The ones that did not say which file.
    for old in ["renew_lease", "release_lease"] {
        let (status, ..) = dispatch_verb(&node.server, &of(TENANT), old, &[], &[]).await;
        assert_eq!(status, WireStatus::UnknownVerb, "{old}");
    }
}

fn trail(audit: &kiseki_audit::store::AuditLog) -> Vec<String> {
    use kiseki_audit::store::{AuditOps as _, AuditQuery};
    let events = audit.query(&AuditQuery {
        tenant_id: Some(TENANT),
        from: kiseki_common::ids::SequenceNumber(0),
        limit: 100,
        event_type: Some(kiseki_audit::event::AuditEventType::NativeLease),
    });
    let said = events.iter().map(|e| e.description.as_str().to_owned());
    said.collect()
}

/// `I-NG23`: to get a lease and to give it back leave a record of the request and one of the
/// outcome. A renewal is counted.
#[tokio::test(flavor = "multi_thread")]
async fn lease_grant_and_release_are_audited() {
    let there = There::new().await;
    let audit = Arc::new(kiseki_audit::store::AuditLog::new());
    let labels = &["tenant", "namespace"];
    let opts = prometheus::Opts::new("renewals", "of leases");
    let renewed = prometheus::IntCounterVec::new(opts, labels).unwrap();
    let node = Node::of(&there);
    let node = Node {
        server: (node.server)
            .with_audit(Arc::clone(&audit) as _)
            .with_renewed_leases_counter(renewed.clone()),
    };
    let f = file(&there, "f", b"before").await;
    let a = node.take(&f, LONG).await;
    let held = node.ask(&f, LONG).await.unwrap();
    assert!(matches!(held, Outcome::Held(_)));
    node.renew(&f, &a.lease_id).await.unwrap();
    node.release(&f, &a.lease_id).await.unwrap();
    node.release(&f, &[9; 16]).await.unwrap_err();

    let id = uuid::Uuid::from_slice(&f.id).unwrap();
    let lease = uuid::Uuid::from_slice(&a.lease_id).unwrap();
    let other = uuid::Uuid::from_bytes([9; 16]);
    let begins = [
        format!("AcquireLease requested: namespace {} object {id}", NS.0),
        format!(
            "AcquireLease granted: namespace {} object {id} lease {lease} fencing 1 ",
            NS.0
        ),
        format!("AcquireLease requested: namespace {} object {id}", NS.0),
        format!("AcquireLease refused: object {id} held, "),
        format!("ReleaseLease requested: lease {lease}"),
        format!("ReleaseLease released: lease {lease}"),
        format!("ReleaseLease requested: lease {other}"),
        format!("ReleaseLease refused: lease {other} not found"),
    ];
    let said = trail(&audit);
    assert_eq!(said.len(), begins.len(), "{said:?}");
    for (said, begin) in said.iter().zip(&begins) {
        assert!(said.starts_with(begin), "{said} / {begin}");
    }
    let of = [TENANT.0.to_string(), NS.0.to_string()];
    let count = renewed.with_label_values(&[&of[0], &of[1]]).get();
    assert_eq!(count, 1);
}

/// `I-NG12`: who reads the records can tell under which lease each change was made, or was
/// refused, and one that nobody could judge is there too.
#[tokio::test(flavor = "multi_thread")]
async fn the_record_of_a_change_says_its_token() {
    use kiseki_audit::operations::{Operation as Op, Outcome as Is, Surface};
    let there = There::new().await;
    let records = edge::Records::new();
    let node = Node::of(&there);
    let node = Node {
        server: (node.server).with_recording(Some(records.edge(Surface::Native))),
    };
    let f = file(&there, "f", b"before").await;
    let a = node.take(&f, LONG).await;
    let by = [proof(&f, &a)];
    node.under(&by, write(&f, 0, b"after!", 1)).await.unwrap();
    node.under(&by, fsync(&f, 2)).await.unwrap();
    node.under(&by, cut(&f, None, Some(0o600)))
        .await
        .unwrap_err();
    node.release(&f, &a.lease_id).await.unwrap();
    fenced(&node.under(&by, unlink("f", 3)).await);
    node.write(&f, b"nobody").await;
    let left = records.take().into_iter();
    let left: Vec<_> = left.map(|r| (r.operation, r.outcome, r.token)).collect();
    let wanted = [
        (Op::Write, Is::Done, Some(1)),
        (Op::Write, Is::Done, Some(1)),
        (Op::SetAttributes, Is::Invalid, Some(1)),
        (Op::Delete, Is::Failed, Some(1)),
        (Op::Write, Is::Done, None),
        (Op::Write, Is::Done, None),
    ];
    assert_eq!(left, wanted);
}

/// `I-T2`: a lease costs the shard a change and the audit log two records, so to take one counts.
/// To keep it and to give it back does not: it would run out while its holder waits.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_takes_no_more_leases_than_operations() {
    use kiseki_audit::operations::Surface;
    let there = There::new().await;
    let records = edge::Records::new();
    let node = Node::of(&there);
    let node = Node {
        server: (node.server).with_recording(Some(records.edge(Surface::Native))),
    };
    let f = file(&there, "f", b"before").await;
    let g = file(&there, "g", b"before").await;
    let first = node.take(&f, LONG).await;
    // One in a second.
    records.few(0, 1);
    let mut refused = 0;
    for _ in 0..3 {
        if let Err(why) = node.ask(&g, LONG).await {
            assert_eq!((why.code(), why.message()), (Code::Unavailable, "ETOOMANY"));
            refused += 1;
        }
        node.renew(&f, &first.lease_id).await.unwrap();
    }
    assert!(refused >= 1);
    node.release(&f, &first.lease_id).await.unwrap();
}

/// D29d(d), route (a): a lease that the audit log cannot record is not given.
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_the_audit_log_cannot_record_is_not_granted() {
    let there = There::new().await;
    let f = file(&there, "f", b"before").await;
    let (deaf, node) = (Node::of(&there), Node::of(&there));
    let refusing = Arc::new(kiseki_audit::testing::RefusingAudit);
    let deaf = Node {
        server: deaf.server.with_audit(refusing as _),
    };
    let refused = deaf.ask(&f, LONG).await.unwrap_err();
    assert_eq!(refused.code(), Code::Unavailable);
    let a = node.take(&f, LONG).await;
    let refused = deaf.release(&f, &a.lease_id).await.unwrap_err();
    assert_eq!(refused.code(), Code::Unavailable);
    node.renew(&f, &a.lease_id).await.unwrap();
}

/// Alice makes things here, and anyone may do this with what she makes.
fn lets_anyone(rights: &[Right]) -> Vec<Entry> {
    let anyone = Entry {
        rights: Rights::of(rights),
        ..entry(Who::Anyone, Right::Read, lists::ALL_OF_IT)
    };
    vec![makes("alice"), anyone]
}

/// A file of alice's, with which anyone may do this.
async fn of_alice(there: &There, name: &str, rights: &[Right]) -> np::Node {
    let list = lets_anyone(rights);
    there.kept.set(Some((list, Source::Stored)));
    let alice = person("alice");
    let id = lists::write(&there.gw, &alice, name, None).await.unwrap();
    lists::list_of(&there.gw, name, Some(id)).await;
    a_node(np::NodeKind::File, id)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_needs_the_right_to_write() {
    let there = There::new().await;
    let node = Node::of(&there);
    let read = of_alice(&there, "read", &[Right::Pass, Right::Read]).await;
    let refused = node.ask(&read, LONG).await.unwrap_err();
    assert_eq!(refused.code(), Code::PermissionDenied);

    let written = of_alice(&there, "written", &[Right::Pass, Right::Write]).await;
    let a = node.take(&written, LONG).await;
    assert_eq!(a.ttl_ms, LONG);

    // A file that nobody may know of is not there, held or not.
    let hidden = of_alice(&there, "hidden", &[Right::Pass]).await;
    let nothing = a_node(np::NodeKind::File, CompositionId(uuid::Uuid::from_u128(99)));
    let told = node.ask(&hidden, LONG).await.unwrap_err();
    let of_nothing = node.ask(&nothing, LONG).await.unwrap_err();
    assert_eq!(told.code(), Code::NotFound);
    let said = (told.code(), told.message());
    assert_eq!(said, (of_nothing.code(), of_nothing.message()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_ends_with_the_right_to_write() {
    let there = There::new().await;
    let node = Node::of(&there);
    let f = of_alice(&there, "f", &[Right::Pass, Right::Write]).await;
    let a = node.take(&f, LONG).await;
    node.renew(&f, &a.lease_id).await.unwrap();

    // The file keeps the list it was made with, so this closes the way to it.
    let list = lets_anyone(&[Right::Write]);
    there.kept.set(Some((list, Source::Stored)));
    let refused = node.renew(&f, &a.lease_id).await.unwrap_err();
    assert_eq!(refused.code(), Code::PermissionDenied);
    // Giving it back takes nothing from anybody.
    node.release(&f, &a.lease_id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_is_nothing_to_another_tenant() {
    let there = There::new().await;
    let node = Node::of(&there);
    let f = file(&there, "f", b"before").await;
    let rival = OrgId(uuid::Uuid::from_u128(8));
    let refused = node.ask_as(rival, &f, LONG).await.unwrap_err();
    assert_eq!(refused.code(), Code::NotFound);
    let a = node.take(&f, LONG).await;
    let mut control = control(1);
    control.as_mut().unwrap().tenant_id.as_mut().unwrap().value = rival.0.to_string();
    let req = np::ReleaseFileLeaseRequest {
        control,
        namespace_id: namespace(),
        node: Some(f.clone()),
        lease_id: a.lease_id.clone(),
    };
    let refused = node.server.release_file_lease(&of(rival), req).await;
    assert_eq!(refused.unwrap_err().code(), Code::NotFound);
    node.renew(&f, &a.lease_id).await.unwrap();
}

/// It is the requester's, and to anybody else of the tenant it is not there.
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_is_its_holders() {
    use kiseki_gateway::ops::{GatewayOps as _, LeaseWish};
    use kiseki_log::leases::{LeaseAnswer, LeasedFile};
    use kiseki_log::raft_shard_store::LeaseSaid;
    let there = There::new().await;
    let id = there.put("f", b"x").await;
    lists::list_of(&there.gw, "f", Some(id)).await;
    let (file, lease) = (LeasedFile::new(NS, id.0), uuid::Uuid::from_u128(5));
    let (alice, bob) = (person("alice"), person("bob"));
    let ask = |who, wish| there.gw.change_lease(who, file, lease, wish);
    let holds = LeaseSaid::Is(LeaseAnswer::Holds {
        token: 1,
        ttl_ms: LONG,
    });
    assert_eq!(ask(&alice, LeaseWish::Take(LONG)).await.unwrap(), holds);
    for wish in [LeaseWish::Renew(LONG), LeaseWish::Release] {
        let told = ask(&bob, wish).await.unwrap();
        assert_eq!(told, LeaseSaid::Is(LeaseAnswer::NoSuch));
    }
    assert_eq!(ask(&alice, LeaseWish::Renew(LONG)).await.unwrap(), holds);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_is_on_a_file_and_to_write() {
    let there = There::new().await;
    let node = Node::of(&there);
    let a_directory = a_node(
        np::NodeKind::Directory,
        CompositionId(uuid::Uuid::from_u128(5)),
    );
    for on in [root().unwrap(), a_directory] {
        let refused = node.ask(&on, LONG).await.unwrap_err();
        let said = (refused.code(), refused.message());
        assert_eq!(said, (Code::FailedPrecondition, "EISDIR"), "{on:?}");
    }
    let req = np::AcquireLeaseRequest {
        control: control(1),
        namespace_id: namespace(),
        node: Some(file(&there, "f", b"x").await),
        mode: np::LeaseMode::Unspecified.into(),
        requested_ttl_ms: LONG,
    };
    let refused = node.server.acquire_lease(&of(TENANT), req).await;
    assert_eq!(refused.unwrap_err().code(), Code::InvalidArgument);
}
