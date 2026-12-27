//! @lemma I-Acc2, I-Acc5. Nobody is answered what they have no right to, nor told that
//! it is there. ADR-059 D6, D7.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::{Entry, Requester, Right, Rights, Source, Who};
use kiseki_composition::rights::JudgedBy;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs3_server::handle_nfs3_first_message;
use kiseki_gateway::nfs4_server::{handle_nfs4_first_compound, SessionManager};
use kiseki_gateway::nfs_ops::NfsContext;
use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
use kiseki_gateway::ops::{GatewayOps as _, ReadRequest, ReadSurface};
use lists::{
    entry, list_of, makes, mkdir, person, put, rename, who, write, Cluster, Kept, ALL_OF_IT, BELOW,
    NS, SHARD, TENANT,
};

fn lets(whom: Who, rights: &[Right]) -> Entry {
    Entry {
        rights: Rights::of(rights),
        ..entry(whom, Right::Read, ALL_OF_IT)
    }
}

/// This list, and Alice may make things.
fn kept(mut list: Vec<Entry>) -> Arc<Kept> {
    list.push(makes("alice"));
    Kept::stored(list)
}

/// Anyone gets as far as a name. What they may do there, a list has to say.
fn through() -> Entry {
    lets(Who::Anyone, &[Right::Pass])
}

async fn read(
    gw: &InMemoryGateway,
    whom: &Requester,
    id: CompositionId,
    surface: ReadSurface,
) -> Result<Vec<u8>, GatewayError> {
    let all = ReadRequest {
        who: whom.clone(),
        namespace_id: NS,
        composition_id: id,
        offset: 0,
        length: u64::MAX,
        surface,
    };
    gw.read(all).await.map(|read| read.data)
}

async fn names(gw: &InMemoryGateway, whom: &Requester, prefix: &str) -> Vec<String> {
    let listed = gw.list_named(whom, NS, Some(prefix)).await.unwrap();
    listed.into_iter().map(|object| object.key).collect()
}

async fn made(gw: &InMemoryGateway, whom: &Requester, name: &str) -> CompositionId {
    let id = write(gw, whom, name, Some("text/plain")).await.unwrap();
    list_of(gw, name, Some(id)).await;
    id
}

const SURFACES: [ReadSurface; 3] = [
    ReadSurface::Object,
    ReadSurface::Posix,
    ReadSurface::PosixFloorMet,
];

#[allow(clippy::needless_pass_by_value)] // It is what the call answers
fn missing<T: std::fmt::Debug>(answer: Result<T, GatewayError>) {
    assert!(
        matches!(answer, Err(GatewayError::NotFound(_))),
        "{answer:?}"
    );
}

#[allow(clippy::needless_pass_by_value)] // As above
fn denied<T: std::fmt::Debug>(answer: Result<T, GatewayError>) {
    assert!(
        matches!(answer, Err(GatewayError::AccessDenied)),
        "{answer:?}"
    );
}

#[tokio::test]
async fn who_has_no_right_to_an_object_does_not_learn_of_it() {
    let cluster = Cluster::new();
    let gw = cluster.live(&kept(vec![through()]));
    let [alice, bob] = ["alice", "bob"].map(person);
    let id = made(&gw, &alice, "f").await;
    for whom in [&bob, &Requester::unidentified(TENANT)] {
        for surface in SURFACES {
            missing(read(&gw, whom, id, surface).await);
        }
        missing(gw.attributes(whom, NS, id).await);
        assert_eq!(gw.lookup_object_by_name(whom, NS, "f").await.unwrap(), None);
    }
    for surface in SURFACES {
        assert_eq!(read(&gw, &alice, id, surface).await.unwrap(), b"data");
    }
    let of_f = gw.attributes(&alice, NS, id).await.unwrap();
    assert_eq!(
        (of_f.size, of_f.content_type.as_deref()),
        (4, Some("text/plain"))
    );
    let found = gw.lookup_object_by_name(&alice, NS, "f").await.unwrap();
    assert_eq!(found, Some(id));
}

/// Bob sees it in the listing, so there is nothing to hide.
#[tokio::test]
async fn who_may_list_a_directory_is_told_no() {
    let cluster = Cluster::new();
    let list = vec![through(), lets(who("bob"), &[Right::List])];
    let gw = cluster.live(&kept(list));
    let [alice, bob] = ["alice", "bob"].map(person);
    let id = made(&gw, &alice, "f").await;
    for surface in SURFACES {
        denied(read(&gw, &bob, id, surface).await);
    }
    assert_eq!(gw.attributes(&bob, NS, id).await.unwrap().size, 4);
    assert_eq!(names(&gw, &bob, "").await, ["f"]);
}

#[tokio::test]
async fn a_way_that_is_shut_hides_what_is_behind_it() {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![makes("alice")]);
    let gw = cluster.live(&rights);
    let [alice, bob] = ["alice", "bob"].map(person);
    // Only Alice gets into `d`, and everybody may read what is in it.
    mkdir(&gw, &alice, "d").await;
    let id = made(&gw, &alice, "d/f").await;
    let mut store = lets(Who::Every, &[Right::Pass, Right::Read]);
    store.applies_to = ALL_OF_IT;
    rights.set(Some((vec![store], Source::Stored)));
    missing(read(&gw, &bob, id, ReadSurface::Object).await);
    assert_eq!(
        gw.lookup_object_by_name(&bob, NS, "d/f").await.unwrap(),
        None
    );
    assert!(read(&gw, &alice, id, ReadSurface::Object).await.is_ok());

    // The namespace itself lets nobody in: that is no secret in its tenant.
    rights.set(Some((vec![], Source::Stored)));
    denied(read(&gw, &alice, id, ReadSurface::Object).await);
}

/// D7: the id that a client keeps leads to where the object is now.
#[tokio::test]
async fn an_id_is_judged_by_the_name_it_has_now() {
    let cluster = Cluster::new();
    let gw = cluster.live(&kept(vec![lets(Who::Every, &[Right::Pass, Right::Read])]));
    let [alice, bob] = ["alice", "bob"].map(person);
    let id = made(&gw, &alice, "f").await;
    assert!(read(&gw, &bob, id, ReadSurface::Object).await.is_ok());
    let shut = Kept::stored(vec![makes("alice")]);
    gw.set_rights_source(Arc::clone(&shut) as _);
    mkdir(&gw, &alice, "alices").await;
    let open = Kept::stored(vec![through(), makes("alice")]);
    gw.set_rights_source(open as _);
    rename(&gw, &alice, "f", "alices/f").await;
    list_of(&gw, "alices/f", Some(id)).await;
    missing(read(&gw, &bob, id, ReadSurface::Object).await);
    assert!(read(&gw, &alice, id, ReadSurface::Object).await.is_ok());
}

/// What a listing leaves out is left out before a page is made up of it.
#[tokio::test]
async fn a_listing_shows_what_each_directory_lets_it() {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![makes("alice")]);
    let gw = cluster.live(&rights);
    let [alice, bob] = ["alice", "bob"].map(person);
    mkdir(&gw, &alice, "a").await;
    rights.set(Some((
        vec![
            lets(Who::Every, &[Right::Pass, Right::List]),
            makes("alice"),
        ],
        Source::Stored,
    )));
    mkdir(&gw, &alice, "b").await;
    // Nobody makes `c`: what is in it is under the namespace's own list.
    for name in ["a/x", "b/x", "c/x", "z"] {
        made(&gw, &alice, name).await;
    }
    assert_eq!(names(&gw, &bob, "").await, ["b/x", "c/x", "z"]);
    assert_eq!(names(&gw, &alice, "").await, ["a/x", "b/x", "c/x", "z"]);
    assert_eq!(names(&gw, &bob, "b/").await, ["b/x"]);
    assert_eq!(names(&gw, &bob, "a").await, [""; 0]);
    // He may list what `a` is in, so he may know that it is there.
    denied(gw.list_named(&bob, NS, Some("a/")).await);
    assert_eq!(names(&gw, &bob, "none/").await, [""; 0]);

    // Who may not list the namespace is told so, not that it is empty.
    rights.set(Some((vec![through()], Source::Stored)));
    denied(gw.list_named(&bob, NS, None).await);
}

/// An object from before there were lists has what it would inherit now.
#[tokio::test]
async fn an_object_without_a_list_has_what_it_would_inherit() {
    let cluster = Cluster::new();
    let gw = cluster.node();
    cluster.follow(&gw);
    let [alice, bob] = ["alice", "bob"].map(person);
    assert_eq!(put(&gw, &alice, "old").await, None);
    let id = made(&gw, &alice, "old").await;
    let bobs = entry(who("bob"), Right::Read, BELOW);
    gw.set_rights_source(Kept::stored(vec![through(), bobs]) as _);
    assert!(read(&gw, &bob, id, ReadSurface::Object).await.is_ok());
    missing(read(&gw, &alice, id, ReadSurface::Object).await);
}

#[tokio::test]
async fn nothing_is_answered_when_the_rights_are_not_known() {
    let cluster = Cluster::new();
    let rights = kept(vec![lets(Who::Every, &[Right::Pass, Right::List])]);
    let gw = cluster.live(&rights);
    let alice = person("alice");
    let id = made(&gw, &alice, "f").await;
    rights.set(None);
    let late = |e: GatewayError| assert!(matches!(e, GatewayError::ServiceUnavailable(_)), "{e:?}");
    late(
        read(&gw, &alice, id, ReadSurface::Object)
            .await
            .unwrap_err(),
    );
    late(gw.attributes(&alice, NS, id).await.unwrap_err());
    late(gw.lookup_object_by_name(&alice, NS, "f").await.unwrap_err());
    late(gw.list_named(&alice, NS, None).await.unwrap_err());
}

/// D7: whoever set the namespace's rights had seen a change that this node has not
/// heard of. By its own store it would let somebody read.
#[tokio::test]
async fn a_node_that_is_behind_does_not_answer() {
    let cluster = Cluster::new();
    let every = lets(Who::Every, &[Right::Pass, Right::Read, Right::List]);
    let rights = Kept::stored(vec![every, makes("alice")]);
    let gw = cluster.live(&rights);
    let alice = person("alice");
    let id = made(&gw, &alice, "f").await;
    let behind = cluster.node();
    behind.set_rights_source(Arc::clone(&rights) as _);
    cluster.catch_up(&behind).await;
    assert!(read(&behind, &alice, id, ReadSurface::PosixFloorMet)
        .await
        .is_ok());
    // From now on a listing is recent enough by its floor.
    assert_eq!(names(&behind, &alice, "").await, ["f"]);
    mkdir(&gw, &alice, "d").await;
    let seen = gw.compositions_handle().applied(SHARD).unwrap();
    *rights.judged_by.lock().unwrap() = JudgedBy::of([(SHARD, seen)]);
    let late = |e: GatewayError| assert!(matches!(e, GatewayError::ServiceUnavailable(_)), "{e:?}");
    late(
        read(&behind, &alice, id, ReadSurface::PosixFloorMet)
            .await
            .unwrap_err(),
    );
    late(behind.list_named(&alice, NS, None).await.unwrap_err());
    cluster.follow(&behind);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(read(&behind, &alice, id, ReadSurface::PosixFloorMet)
        .await
        .is_ok());
    assert_eq!(names(&behind, &alice, "").await, ["f"]);
}

/// D6: the server reads the rest of the file for itself. Bob is not shown it, and
/// it is not lost.
#[tokio::test]
async fn who_may_only_write_changes_a_part_of_a_file() {
    let cluster = Cluster::new();
    let bobs = lets(who("bob"), &[Right::List, Right::Write]);
    let gw = Arc::new(cluster.live(&kept(vec![through(), bobs])));
    let [alice, bob] = ["alice", "bob"].map(person);
    made(&gw, &alice, "f").await;
    let bobs = NfsContext::new(NfsGateway::new(Arc::clone(&gw)), bob, NS);
    let (fh, _) = bobs.lookup_by_name("f").await.unwrap().unwrap();
    bobs.write_at(&fh, 1, b"UT", 2).await.unwrap();
    denied(bobs.read(&fh, 0, 9).await.map(|read| read.data));
    let read = bobs.asked_by(alice).read(&fh, 0, 9).await.unwrap();
    assert_eq!(read.data, b"dUTa");
}

/// That a name is hidden from somebody who may delete it does not turn their DELETE
/// into one that says "done" and does nothing.
#[tokio::test]
async fn a_delete_does_not_look_as_a_reader_does() {
    let cluster = Cluster::new();
    let list = vec![through(), lets(who("bob"), &[Right::Delete])];
    let gw = cluster.live(&kept(list));
    let [alice, bob] = ["alice", "bob"].map(person);
    made(&gw, &alice, "f").await;
    assert_eq!(gw.lookup_object_by_name(&bob, NS, "f").await.unwrap(), None);
    assert!(gw.delete_by_name(&bob, NS, "f").await.unwrap());
    assert_eq!(
        gw.lookup_object_by_name(&alice, NS, "f").await.unwrap(),
        None
    );
}

/// Clause (R): the version that an NFS read has found can be replaced before it is
/// read, and no name leads to it then. The file was there all the time.
#[tokio::test]
async fn an_nfs_read_finds_a_file_that_is_replaced_meanwhile() {
    let cluster = Cluster::new();
    let rights = kept(vec![lets(Who::Every, &[Right::Pass, Right::Read])]);
    let gw = Arc::new(cluster.live(&rights));
    let alice = person("alice");
    made(&gw, &alice, "f").await;
    let nfs = NfsContext::new(NfsGateway::new(Arc::clone(&gw)), alice.clone(), NS);
    let (fh, _) = nfs.lookup_by_name("f").await.unwrap().unwrap();
    let there = Arc::clone(&gw);
    let replaced = async move {
        put(&there, &alice, "f").await;
    };
    *rights.meanwhile.lock().unwrap() = Some(Box::pin(replaced));
    let read = nfs.read(&fh, 0, 9).await.unwrap();
    assert!(rights.meanwhile.lock().unwrap().is_none(), "it was asked");
    assert_eq!(read.data, b"data");
}

/// I-T1: whoever asks for another tenant's namespace learns nothing, not even that
/// there is one. With and without rights to go by.
#[tokio::test]
async fn a_foreign_namespace_is_listed_as_one_that_is_not_there() {
    let cluster = Cluster::new();
    let gw = cluster.live(&kept(vec![lets(
        Who::Anyone,
        &[Right::Pass, Right::List, Right::Read],
    )]));
    made(&gw, &person("alice"), "f").await;
    let plain = cluster.node();
    cluster.follow(&plain);
    list_of(&plain, "f", None).await;
    let foreign = Requester::unidentified(OrgId(uuid::Uuid::from_u128(8)));
    let own = Requester::unidentified(TENANT);
    let nowhere = NamespaceId(uuid::Uuid::from_u128(99));
    for gw in [&gw, &plain] {
        for (whom, ns) in [(&foreign, NS), (&own, nowhere)] {
            let said = |answer: Result<usize, GatewayError>| {
                let told = matches!(&answer, Err(GatewayError::NamespaceNotFound(what))
                    if what.contains(&ns.0.to_string()));
                assert!(told, "{answer:?}");
            };
            said(gw.list_named(whom, ns, None).await.map(|l| l.len()));
            said(gw.list(whom, ns).await.map(|l| l.len()));
        }
        assert_eq!(gw.list(&own, NS).await.unwrap().len(), 1);
    }
}

/// An RPC call without credentials, and what follows its header in the answer.
fn call(version: u32, procedure: u32, body: &[u8]) -> (RpcCallHeader, Vec<u8>) {
    let mut w = XdrWriter::new();
    for word in [7, 0, 2, 100_003, version, procedure, 0, 0, 0, 0] {
        w.write_u32(word);
    }
    let mut bytes = w.into_bytes();
    bytes.extend_from_slice(body);
    let header = RpcCallHeader::decode(&mut XdrReader::new(&bytes)).unwrap();
    (header, bytes)
}

/// `NFSERR_ACCES`, in both versions of the protocol.
const ACCESS: u32 = 13;

/// A client that is told "I/O error" takes the disk for broken.
#[tokio::test]
async fn an_nfs_client_is_told_that_it_may_not_read() {
    let cluster = Cluster::new();
    let bobs = lets(who("bob"), &[Right::List]);
    let gw = Arc::new(cluster.live(&kept(vec![through(), bobs])));
    let [alice, bob] = ["alice", "bob"].map(person);
    made(&gw, &alice, "f").await;
    let bobs = NfsContext::new(NfsGateway::new(Arc::clone(&gw)), bob, NS);
    let (fh, _) = bobs.lookup_by_name("f").await.unwrap().unwrap();
    let status = |reply: Vec<u8>| u32::from_be_bytes(reply[24..28].try_into().unwrap());
    let ask = |nfs: NfsContext<Arc<InMemoryGateway>>| async move {
        let mut w = XdrWriter::new();
        w.write_opaque(&fh);
        w.write_u64(0);
        w.write_u32(9);
        let (header, bytes) = call(3, 6, &w.into_bytes());
        let v3 = handle_nfs3_first_message(&header, &bytes, &nfs).await;

        let mut w = XdrWriter::new();
        w.write_opaque(&[]); // tag
        w.write_u32(1); // minor version
        w.write_u32(2);
        w.write_u32(22); // PUTFH
        w.write_opaque(&fh);
        w.write_u32(25); // READ
        w.write_opaque_fixed(&[0; 16]);
        w.write_u64(0);
        w.write_u32(9);
        let (header, bytes) = call(4, 1, &w.into_bytes());
        let sessions = SessionManager::new();
        let v4 = handle_nfs4_first_compound(&header, &bytes, &nfs, &sessions).await;
        [status(v3), status(v4)]
    };
    assert_eq!(ask(bobs.asked_by(alice)).await, [0, 0]);
    assert_eq!(ask(bobs).await, [ACCESS, ACCESS]);
}
