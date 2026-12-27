//! @lemma I-Acc2, I-Acc4, I-Acc5. A file system client is told of a file what its user has a
//! right to, by a handle, by a name and in a directory. ADR-059 D6, D7.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use kiseki_common::ids::CompositionId;
use kiseki_common::rights::{
    AppliesTo, Entry, Identity, Names, Policy, Requester, Right, Rights, Source, Statement, Who,
};
use kiseki_composition::rights::JudgedBy;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs3_server::handle_nfs3_first_message;
use kiseki_gateway::nfs4_server::{handle_nfs4_first_compound, SessionManager};
use kiseki_gateway::nfs_ops::{FileHandle, NfsContext};
use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
use kiseki_gateway::ops::{FileRef, GatewayOps as _, ReadSurface, Tells};
use kiseki_gateway::pnfs::{MdsLayoutConfig, MdsLayoutManager, PnfsFhMacKey};
use lists::{
    entry, list_of, makes, mkdir, person, put, rename, who, Cluster, Kept, ALL_OF_IT, BELOW, FILES,
    NS, SHARD, TENANT,
};

type Nfs = NfsContext<Arc<InMemoryGateway>>;

/// What is below a directory, and are directories themselves.
const DIRECTORIES: AppliesTo = AppliesTo {
    itself: false,
    files: false,
    directories: true,
};

/// The same in both versions of the protocol.
const STALE: u32 = 70;
const ACCES: u32 = 13;
const INVAL: u32 = 22;
const ASK_AGAIN: u32 = 10_008;

fn lets(whom: Who, rights: &[Right], applies_to: AppliesTo) -> Entry {
    Entry {
        rights: Rights::of(rights),
        ..entry(whom, Right::Read, applies_to)
    }
}

/// Anyone gets as far as a name. What they may do there, a list has to say.
fn through() -> Entry {
    lets(Who::Anyone, &[Right::Pass], ALL_OF_IT)
}

struct Files {
    cluster: Cluster,
    gw: Arc<InMemoryGateway>,
    rights: Arc<Kept>,
    alice: Nfs,
    bob: Nfs,
}

/// Files of Alice's, in a namespace with this list, and where she may make things.
fn files(mut list: Vec<Entry>) -> Files {
    list.push(makes("alice"));
    let cluster = Cluster::new();
    let rights = Kept::stored(list);
    let gw = Arc::new(cluster.live(&rights));
    let alice = NfsContext::new(NfsGateway::new(Arc::clone(&gw)), person("alice"), NS);
    let bob = alice.asked_by(person("bob"));
    Files {
        cluster,
        gw,
        rights,
        alice,
        bob,
    }
}

impl Files {
    fn root(&self) -> FileHandle {
        self.alice.handles.root_handle()
    }

    async fn file(&self, name: &str) -> FileHandle {
        put(&self.gw, &person("alice"), name).await;
        self.handle(name).await
    }

    async fn directory(&self, name: &str) -> FileHandle {
        mkdir(&self.gw, &person("alice"), name).await;
        self.handle(name).await
    }

    async fn handle(&self, name: &str) -> FileHandle {
        let found = self.alice.lookup_by_name(name).await.unwrap();
        found.expect("Alice made it").0
    }
}

#[allow(clippy::needless_pass_by_value)] // It is what the call answers
fn gone<T>(answer: Result<T, GatewayError>) {
    let why = answer.err().expect("an answer to somebody without a right");
    assert!(matches!(why, GatewayError::NotFound(_)), "{why:?}");
}

#[allow(clippy::needless_pass_by_value)] // As above
fn denied<T>(answer: Result<T, GatewayError>) {
    let why = answer.err().expect("an answer to somebody without a right");
    assert!(matches!(why, GatewayError::AccessDenied), "{why:?}");
}

async fn names(nfs: &Nfs, dir: &FileHandle) -> Result<Vec<String>, GatewayError> {
    let entries = nfs.readdir(dir).await?;
    Ok(entries.into_iter().map(|entry| entry.name).collect())
}

#[tokio::test]
async fn who_may_not_know_of_a_file_is_told_that_it_is_gone() {
    let there = files(vec![through()]);
    let f = there.file("f").await;
    let (link, _) = there.alice.symlink("l", "/target").await.unwrap();
    let (empty, _) = there.alice.write_named("e", Vec::new()).await.unwrap();
    let bob = &there.bob;
    for name in ["f", "l", "e"] {
        assert!(bob.lookup_by_name(name).await.unwrap().is_none());
    }
    for fh in [&f, &link, &empty] {
        gone(bob.getattr(fh).await);
        gone(bob.access(fh).await);
    }
    gone(bob.readlink(&link).await);
    gone(bob.read(&f, 0, 9).await);
    gone(bob.read(&empty, 0, 9).await);
    let nobody = bob.asked_by(Requester::unidentified(TENANT));
    gone(nobody.getattr(&f).await);

    let alice = &there.alice;
    assert_eq!(alice.getattr(&f).await.unwrap().size, 4);
    assert_eq!(alice.readlink(&link).await.unwrap(), "/target");
    assert!(alice.read(&empty, 0, 9).await.unwrap().eof);
    // MODIFY, EXTEND, READ, EXECUTE and DELETE.
    assert_eq!(alice.access(&f).await.unwrap(), 0x3D);
}

/// They see it in the directory, with its size. What is in it is another matter, and
/// that there is nothing in it or where a symlink leads is content too.
#[tokio::test]
async fn who_may_list_the_directory_sees_attributes_and_no_content() {
    let list = vec![through(), lets(who("bob"), &[Right::List], ALL_OF_IT)];
    let there = files(list);
    let f = there.file("f").await;
    let (link, _) = there.alice.symlink("l", "/target").await.unwrap();
    let (empty, _) = there.alice.write_named("e", Vec::new()).await.unwrap();
    let bob = &there.bob;
    assert_eq!(bob.getattr(&f).await.unwrap().size, 4);
    assert_eq!(bob.lookup_by_name("f").await.unwrap().unwrap().0, f);
    assert_eq!(bob.access(&f).await.unwrap(), 0);
    denied(bob.read(&f, 0, 9).await);
    denied(bob.read(&empty, 0, 9).await);
    denied(bob.readlink(&link).await);
}

/// What the answer tells is what is asked for, by a name and by an id.
#[tokio::test]
async fn the_server_finds_a_file_that_its_client_may_not_know() {
    let there = files(vec![through()]);
    there.file("f").await;
    let bob = person("bob");
    let surface = ReadSurface::PosixFloorMet;
    let own = there
        .gw
        .file_now(&bob, NS, FileRef::Name("f"), surface, Tells::Nothing);
    let id = own.await.unwrap().unwrap().file;
    for which in [FileRef::Name("f"), FileRef::Id(id)] {
        for tells in [Tells::Attributes, Tells::Content] {
            let told = there.gw.file_now(&bob, NS, which, surface, tells);
            assert_eq!(told.await.unwrap(), None);
        }
        assert_eq!(there.gw.file_rights(&bob, NS, which).await.unwrap(), None);
    }
}

/// D6: the names in a directory need `list` on it. To get into it is not enough, and
/// is not asked for either.
#[tokio::test]
async fn the_names_in_a_directory_need_the_right_to_list_it() {
    let there = files(vec![
        lets(who("bob"), &[Right::Pass], ALL_OF_IT),
        lets(who("alice"), &[Right::Pass], AppliesTo::ITSELF),
        lets(who("carol"), &[Right::List], ALL_OF_IT),
        lets(who("carol"), &[Right::Pass], AppliesTo::ITSELF),
    ]);
    let d = there.directory("d").await;
    there.file("d/f").await;
    there.directory("d/sub").await;
    there.file("d/sub/deep").await;
    there.file("e").await;
    let root = there.alice.handles.root_handle();
    assert_eq!(names(&there.alice, &d).await.unwrap(), ["f", "sub"]);
    // Alice's own list is on what she made. The root has the namespace's.
    denied(names(&there.alice, &root).await);

    denied(names(&there.bob, &d).await);
    let carol = there.bob.asked_by(person("carol"));
    assert_eq!(names(&carol, &d).await.unwrap(), ["f", "sub"]);
    assert_eq!(names(&carol, &root).await.unwrap(), ["d", "e"]);
    let dave = there.bob.asked_by(person("dave"));
    denied(names(&dave, &root).await);
}

/// I-Acc5: a directory that is hidden is listed as one that is gone.
#[tokio::test]
async fn a_directory_that_nobody_may_know_of_is_gone() {
    let there = files(vec![lets(Who::Anyone, &[Right::Pass], AppliesTo::ITSELF)]);
    let d = there.directory("d").await;
    there.file("d/f").await;
    gone(names(&there.bob, &d).await);
    gone(there.bob.getattr(&d).await);
    gone(there.bob.access(&d).await);
    // Whether something has the name or not.
    for name in ["d/f", "d/missing", "missing"] {
        assert!(there.bob.lookup_by_name(name).await.unwrap().is_none());
    }
    // By its handle: nor whether a name is one.
    let too_long = "x".repeat(300);
    for name in ["f", "missing", "a/b", &too_long] {
        for status in found(&there.bob, &d, name).await {
            assert_eq!(status, STALE, "{name:.9}");
        }
    }
    assert_eq!(found(&there.alice, &there.root(), "a/b").await, [INVAL; 2]);
    assert_eq!(found(&there.bob, &there.root(), "missing").await, [2; 2]);
}

/// Who may know of a directory and not get to it is refused.
#[tokio::test]
async fn a_directory_behind_a_shut_one_refuses() {
    let there = files(vec![lets(Who::Anyone, &[Right::Pass], AppliesTo::ITSELF)]);
    there.directory("d").await;
    let below = there.directory("d/e").await;
    let list = vec![
        lets(Who::Anyone, &[Right::Pass], AppliesTo::ITSELF),
        lets(who("bob"), &[Right::List], ALL_OF_IT),
    ];
    there.rights.set(Some((list, Source::Stored)));
    denied(there.bob.getattr(&below).await);
    assert_eq!(found(&there.bob, &below, "f").await, [ACCES; 2]);
    // SETATTR of the mode: that it is no file is no answer to this.
    assert_eq!(v4_setattr(&there.bob, &below).await, ACCES);
    there.rights.set(None);
    assert_eq!(v4_setattr(&there.bob, &there.root()).await, ASK_AGAIN);
}

/// D6: the answer to a change shows what was changed to whoever changed it. Here
/// anyone may add things, and nobody may see them.
#[tokio::test]
async fn who_makes_a_thing_is_shown_it() {
    const ATTRIBUTES: usize = 21; // `fattr3`
    let list = vec![lets(
        Who::Anyone,
        &[Right::Pass, Right::Add],
        AppliesTo::ITSELF,
    )];
    let there = files(list);
    let root = there.root();
    let nobody = there.bob.asked_by(Requester::unidentified(TENANT));
    // Six attributes of a new thing that are not set.
    let unset = [0; 6];
    for procedure in [8, 9, 10] {
        let mut w = XdrWriter::new();
        w.write_opaque(&root);
        w.write_string(&format!("v3-{procedure}"));
        if procedure == 8 {
            w.write_u32(0); // Also if it is there
        }
        for word in unset {
            w.write_u32(word);
        }
        if procedure == 10 {
            w.write_string("target");
        }
        let (header, bytes) = call(3, procedure, &w.into_bytes());
        let answer = words(&handle_nfs3_first_message(&header, &bytes, &nobody).await);
        // The status, a handle, the attributes, and nothing of the directory.
        assert_eq!(answer[..3], [0, 1, 32], "{procedure}");
        assert_eq!(answer[11], 1, "{procedure}: no attributes");
        assert_eq!(answer.len(), 12 + ATTRIBUTES + 2, "{procedure}");
        // Afterwards it is as hidden from them as from anybody.
        let handle: Vec<u8> = answer[3..11].iter().flat_map(|w| w.to_be_bytes()).collect();
        gone(nobody.getattr(&handle.try_into().unwrap()).await);
    }
    // `NFSv4`: the client asks in the same COMPOUND.
    let ask = |what: &dyn Fn(&mut XdrWriter)| {
        let mut w = XdrWriter::new();
        what(&mut w);
        w.write_u32(3); // ACCESS
        w.write_u32(0x3F);
        w.write_u32(9); // GETATTR of the size
        w.write_u32(1);
        w.write_u32(1 << 4);
        w.into_bytes()
    };
    let open = ask(&|w| {
        for word in [18, 0, 3, 0, 0, 0, 0, 1, 0, 0, 0, 0] {
            w.write_u32(word);
        }
        w.write_string("v4-open");
    });
    let directory = ask(&|w| {
        w.write_u32(6);
        w.write_u32(2);
        w.write_string("v4-dir");
        w.write_u32(0);
        w.write_u32(0);
    });
    for made in [open, directory] {
        let answer = v4_all(&nobody, &root, 4, &made).await;
        assert_eq!(answer[..3], [0, 0, 4], "{answer:?}");
    }
    // One that was there already is not theirs, and they may not know of it.
    let mut again = XdrWriter::new();
    again.write_opaque(&root);
    again.write_string("v3-8");
    for word in [0].iter().chain(&unset) {
        again.write_u32(*word);
    }
    let (header, bytes) = call(3, 8, &again.into_bytes());
    let answer = words(&handle_nfs3_first_message(&header, &bytes, &nobody).await);
    assert_eq!(answer, [ACCES, 0, 0]);
}

/// I-Acc9: a node that has not seen the latest change of a file does not say what
/// the file was before it.
#[tokio::test]
async fn a_node_that_is_behind_is_asked_again() {
    let there = files(vec![lets(
        Who::Every,
        &[Right::Pass, Right::List],
        ALL_OF_IT,
    )]);
    let f = there.file("f").await;
    let late = Arc::new(there.cluster.node());
    late.set_rights_source(Arc::clone(&there.rights) as _);
    there.cluster.catch_up(&late).await;
    let late = NfsContext::new(NfsGateway::new(late), person("bob"), NS);
    assert_eq!(v3(&late, 20, &f, 0).await[..2], [0, 1]);
    rename(&there.gw, &person("alice"), "f", "g").await;
    // PATHCONF leaves the attributes out, GETATTR and SETATTR have nothing else.
    assert_eq!(v3(&late, 20, &f, 0).await[..2], [0, 0]);
    for procedure in [1, 2] {
        assert_eq!(
            v3(&late, procedure, &f, 0).await[0],
            ASK_AGAIN,
            "{procedure}"
        );
    }
}

/// The same for one that they may know of: what is in it is no more there than what
/// is not.
#[tokio::test]
async fn a_shut_directory_says_the_same_of_every_name_in_it() {
    let there = files(vec![
        lets(Who::Anyone, &[Right::Pass], AppliesTo::ITSELF),
        lets(who("bob"), &[Right::List], AppliesTo::ITSELF),
    ]);
    there.directory("d").await;
    there.file("d/f").await;
    for name in ["d/f", "d/missing"] {
        denied(there.bob.lookup_by_name(name).await);
    }
}

#[tokio::test]
async fn the_root_shows_itself_to_who_may_get_into_it() {
    let there = files(vec![lets(who("alice"), &[Right::Pass], AppliesTo::ITSELF)]);
    let root = there.alice.handles.root_handle();
    there.alice.getattr(&root).await.unwrap();
    denied(there.bob.getattr(&root).await);
    denied(there.bob.access(&root).await);
    assert_eq!(there.alice.access(&root).await.unwrap(), 0x3E);
    // PATHCONF leaves the attributes out instead of making them up.
    assert_eq!(v3(&there.alice, 20, &root, 0).await[..2], [0, 1]);
    assert_eq!(v3(&there.bob, 20, &root, 0).await[..2], [0, 0]);
}

/// READ 1, LOOKUP 2, MODIFY 4, EXTEND 8, DELETE 16, EXECUTE 32.
#[tokio::test]
async fn the_access_bits_are_the_rights() {
    let of_itself = |rights: &[Right]| vec![lets(Who::Every, rights, AppliesTo::ITSELF)];
    let there = files(Vec::new());
    let root = there.alice.handles.root_handle();
    for (list, bits) in [
        (of_itself(&[Right::Pass]), 0x22),
        (of_itself(&[Right::Pass, Right::List]), 0x23),
        (of_itself(&[Right::Pass, Right::Add]), 0x3E),
        // To remove the directory itself says nothing of what is in it.
        (of_itself(&[Right::Pass, Right::Delete]), 0x22),
        (
            vec![
                lets(Who::Every, &[Right::Pass], AppliesTo::ITSELF),
                lets(Who::Every, &[Right::Delete], FILES),
            ],
            0x3E,
        ),
        (
            vec![
                lets(Who::Every, &[Right::Pass], AppliesTo::ITSELF),
                lets(Who::Every, &[Right::Delete], DIRECTORIES),
            ],
            0x3E,
        ),
    ] {
        there.rights.set(Some((list, Source::Stored)));
        assert_eq!(there.bob.access(&root).await.unwrap(), bits, "{bits:#x}");
    }
    there.rights.set(Some((
        vec![
            through(),
            lets(who("bob"), &[Right::Read], BELOW),
            lets(who("carol"), &[Right::Write, Right::Read], FILES),
            lets(who("dave"), &[Right::Delete, Right::Read], FILES),
            makes("alice"),
        ],
        Source::Stored,
    )));
    let f = there.file("f").await;
    for (name, bits) in [("bob", 0x21), ("carol", 0x2D), ("dave", 0x31)] {
        let whom = there.bob.asked_by(person(name));
        assert_eq!(whom.access(&f).await.unwrap(), bits, "{name}");
    }
}

/// D7: a node finds the name of a handle, and has to wait before it can look at what
/// the lists there say. By then something else has the name.
#[tokio::test]
async fn a_handle_leads_to_its_own_file_after_a_rename() {
    let cluster = Cluster::new();
    let every = lets(Who::Every, &[Right::Pass, Right::List], ALL_OF_IT);
    let rights = Kept::stored(vec![every, makes("alice")]);
    let there = cluster.live(&rights);
    let alice = person("alice");
    put(&there, &alice, "f").await;
    mkdir(&there, &alice, "d").await;
    let behind = Arc::new(cluster.node());
    behind.set_rights_source(Arc::clone(&rights) as _);
    cluster.catch_up(&behind).await;
    let nfs = NfsContext::new(NfsGateway::new(Arc::clone(&behind)), alice.clone(), NS);
    let (d, _) = nfs.lookup_by_name("d").await.unwrap().unwrap();
    let whom = person("bob");
    let surface = ReadSurface::PosixFloorMet;
    let told = |which| behind.file_now(&whom, NS, which, surface, Tells::Attributes);
    let file = told(FileRef::Name("f")).await.unwrap().unwrap().file;

    for (from, to) in [("f", "g"), ("d", "e")] {
        rename(&there, &alice, from, to).await;
    }
    put(&there, &alice, "f").await;
    mkdir(&there, &alice, "d").await;
    put(&there, &alice, "d/x").await;
    let seen = there.compositions_handle().applied(SHARD).unwrap();
    *rights.judged_by.lock().unwrap() = JudgedBy::of([(SHARD, seen)]);
    let later = async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cluster.catch_up(&behind).await;
    };
    let (now, listed, ()) = tokio::join!(told(FileRef::Id(file)), names(&nfs, &d), later);
    let now = now.unwrap().unwrap();
    assert_eq!((now.file, now.name.as_str()), (file, "g"));
    assert_eq!(listed.unwrap(), Vec::<String>::new());
}

/// Whoever changed a file is told what came of it.
#[tokio::test]
async fn the_answer_to_a_change_shows_what_was_changed() {
    let there = files(vec![
        through(),
        lets(who("bob"), &[Right::Write], ALL_OF_IT),
    ]);
    let f = there.file("f").await;
    let size = there.bob.setattr(&f, None, Some(2)).await.unwrap().size;
    assert_eq!(size, 2);
    let of_mode = there.bob.setattr(&f, Some(0o600), None).await.unwrap();
    assert_eq!(of_mode.size, 2);
    gone(there.bob.getattr(&f).await);
}

/// I-Acc9: a node that does not know the rights does not answer.
#[tokio::test]
async fn nothing_is_told_when_the_rights_are_not_known() {
    let every = lets(Who::Every, &[Right::Pass, Right::List], ALL_OF_IT);
    let there = files(vec![every]);
    let f = there.file("f").await;
    let root = there.alice.handles.root_handle();
    there.rights.set(None);
    let unsure = |why: GatewayError| {
        assert!(
            matches!(why, GatewayError::ServiceUnavailable(_)),
            "{why:?}"
        );
    };
    let alice = &there.alice;
    unsure(alice.getattr(&f).await.err().unwrap());
    unsure(alice.getattr(&root).await.err().unwrap());
    unsure(alice.access(&f).await.err().unwrap());
    unsure(alice.lookup_by_name("f").await.err().unwrap());
    unsure(alice.readdir(&root).await.err().unwrap());
}

/// Without a source of rights, as in the tests of everything else, all is told.
#[tokio::test]
async fn a_gateway_without_rights_shows_a_directory_whole() {
    let cluster = Cluster::new();
    let gw = Arc::new(cluster.node());
    cluster.follow(&gw);
    let alice = person("alice");
    mkdir(&gw, &alice, "d").await;
    put(&gw, &alice, "d/f").await;
    put(&gw, &alice, "d2").await;
    let nfs = NfsContext::new(NfsGateway::new(Arc::clone(&gw)), alice, NS);
    let (d, _) = nfs.lookup_by_name("d").await.unwrap().unwrap();
    assert_eq!(names(&nfs, &d).await.unwrap(), ["f"]);
    let root = nfs.handles.root_handle();
    assert_eq!(names(&nfs, &root).await.unwrap(), ["d", "d2"]);
    assert_eq!(nfs.access(&d).await.unwrap(), 0x3F);
    list_of(&gw, "d/f", None).await;
    let (f, _) = nfs.lookup_by_name("d/f").await.unwrap().unwrap();
    let no_handle = nfs.access(&[0; 32]).await.err().unwrap();
    assert!(matches!(no_handle, GatewayError::ProtocolError(_)));
    assert!(matches!(
        nfs.readdir(&f).await.err().unwrap(),
        GatewayError::NotADirectory
    ));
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

fn words(reply: &[u8]) -> Vec<u32> {
    let words = reply[24..].chunks_exact(4);
    words
        .map(|w| u32::from_be_bytes(w.try_into().unwrap()))
        .collect()
}

/// An `NFSv3` call with a handle, and a word after it.
async fn v3(nfs: &Nfs, procedure: u32, fh: &FileHandle, word: u32) -> Vec<u32> {
    let mut w = XdrWriter::new();
    w.write_opaque(fh);
    w.write_u32(word);
    let (header, bytes) = call(3, procedure, &w.into_bytes());
    words(&handle_nfs3_first_message(&header, &bytes, nfs).await)
}

/// The same for an operation of `NFSv4`, which comes after a PUTFH.
async fn v4(nfs: &Nfs, op: u32, fh: &FileHandle, word: u32) -> Vec<u32> {
    v4_of(nfs, op, fh, &word.to_be_bytes()).await
}

async fn v4_of(nfs: &Nfs, op: u32, fh: &FileHandle, args: &[u8]) -> Vec<u32> {
    let after = [&op.to_be_bytes(), args].concat();
    v4_all(nfs, fh, 2, &after).await
}

/// The status of a LOOKUP of a name in a directory: `NFSv3`, `NFSv4`.
async fn found(nfs: &Nfs, dir: &FileHandle, name: &str) -> [u32; 2] {
    let mut w = XdrWriter::new();
    w.write_opaque(dir);
    w.write_string(name);
    let (header, bytes) = call(3, 3, &w.into_bytes());
    let v3 = words(&handle_nfs3_first_message(&header, &bytes, nfs).await);
    let mut w = XdrWriter::new();
    w.write_string(name);
    [v3[0], v4_of(nfs, 15, dir, &w.into_bytes()).await[0]]
}

/// The status of a SETATTR without a size.
async fn v4_setattr(nfs: &Nfs, fh: &FileHandle) -> u32 {
    // A stateid, no attributes.
    v4_of(nfs, 34, fh, &[0; 24]).await[0]
}

/// A COMPOUND of `ops` operations: a PUTFH and what is in `after`.
async fn v4_all(nfs: &Nfs, fh: &FileHandle, ops: u32, after: &[u8]) -> Vec<u32> {
    let mut w = XdrWriter::new();
    w.write_opaque(&[]); // tag
    w.write_u32(1); // minor version
    w.write_u32(ops);
    w.write_u32(22); // PUTFH
    w.write_opaque(fh);
    let mut body = w.into_bytes();
    body.extend_from_slice(after);
    let (header, bytes) = call(4, 1, &body);
    let sessions = SessionManager::new();
    words(&handle_nfs4_first_compound(&header, &bytes, nfs, &sessions).await)
}

/// D6: a lock needs what the reads or the writes need that it is for.
#[tokio::test]
async fn a_lock_needs_the_right_to_what_it_is_for() {
    let there = files(vec![
        through(),
        lets(who("bob"), &[Right::Read], FILES),
        lets(who("dave"), &[Right::Write], FILES),
    ]);
    let f = there.file("f").await;
    let args = |write: bool| {
        let mut w = XdrWriter::new();
        w.write_u32(1 + u32::from(write));
        w.write_bool(false);
        w.write_u64(0);
        w.write_u64(u64::MAX);
        w.write_bool(false);
        w.write_opaque_fixed(&[0; 16]);
        w.write_u32(1);
        w.into_bytes()
    };
    for (name, reads, writes) in [
        ("alice", 0, 0),
        ("bob", 0, ACCES),
        ("dave", STALE, 0),
        ("carol", STALE, STALE),
    ] {
        let whom = there.bob.asked_by(person(name));
        assert_eq!(v4_of(&whom, 12, &f, &args(false)).await[0], reads, "{name}");
        assert_eq!(v4_of(&whom, 12, &f, &args(true)).await[0], writes, "{name}");
    }
}

/// D6: a client asks in the same COMPOUND what came of its change. Bob may write to
/// the file, and not see it.
#[tokio::test]
async fn who_changes_a_file_is_shown_it_in_the_same_compound() {
    const HOW_LONG: [u32; 3] = [9, 1, 1 << 4]; // GETATTR of the size
    let there = files(vec![through(), lets(who("bob"), &[Right::Write], FILES)]);
    let f = there.file("f").await;
    let then_ask = |mut w: XdrWriter| {
        for word in HOW_LONG {
            w.write_u32(word);
        }
        w.into_bytes()
    };
    let mut set = XdrWriter::new();
    set.write_u32(34);
    set.write_opaque_fixed(&[0; 16]);
    set.write_u32(1);
    set.write_u32(1 << 4);
    set.write_opaque(&2_u64.to_be_bytes());
    let mut write = XdrWriter::new();
    write.write_u32(38);
    write.write_opaque_fixed(&[0; 16]);
    write.write_u64(0);
    write.write_u32(2);
    write.write_opaque(b"XX");
    for change in [set, write].map(then_ask) {
        let answer = v4_all(&there.bob, &f, 3, &change).await;
        assert_eq!(answer[..3], [0, 0, 3], "{answer:?}");
        assert_eq!(answer.last(), Some(&2), "the size: {answer:?}");
    }
    assert_eq!(v4(&there.bob, 9, &f, 0).await[0], STALE);
    // `NFSv3`: refused when it arrives.
    let mut w = XdrWriter::new();
    w.write_opaque(&f);
    w.write_u64(0);
    w.write_u32(1);
    w.write_u32(0);
    w.write_opaque(b"X");
    let (header, bytes) = call(3, 7, &w.into_bytes());
    for (name, status) in [("bob", 0), ("carol", STALE)] {
        let whom = there.bob.asked_by(person(name));
        let answer = words(&handle_nfs3_first_message(&header, &bytes, &whom).await);
        assert_eq!(answer[0], status, "{name}");
    }
}

/// Both versions of the protocol: the bits, a file that is gone for whoever asks
/// (`STALE`), and one that they may know of and not read (`ACCES`).
#[tokio::test]
async fn a_client_is_told_by_the_protocol() {
    let list = vec![
        through(),
        lets(who("bob"), &[Right::List], ALL_OF_IT),
        lets(who("eve"), &[Right::List, Right::Read], ALL_OF_IT),
    ];
    let there = files(list);
    let f = there.file("f").await;
    let (link, _) = there.alice.symlink("l", "/target").await.unwrap();
    let carol = there.bob.asked_by(person("carol"));
    let eve = there.bob.asked_by(person("eve"));

    // ACCESS: the status, whether attributes follow, the bits.
    assert_eq!(v3(&eve, 4, &f, 0x3F).await, [0, 0, 0x21]);
    assert_eq!(v3(&there.bob, 4, &f, 0x3F).await, [0, 0, 0]);
    assert_eq!(v3(&carol, 4, &f, 0x3F).await, [STALE, 0]);
    // The status of all, the tag, how many answers, those to PUTFH and to ACCESS: what
    // the server can tell of, and what it grants.
    let answers = |last: &[u32]| [&[0, 0, 2, 22, 0, 3], last].concat();
    assert_eq!(v4(&eve, 3, &f, 0x3F).await, answers(&[0, 0x3F, 0x21]));
    assert_eq!(v4(&there.bob, 3, &f, 0x3F).await, answers(&[0, 0x3F, 0]));
    assert_eq!(v4(&carol, 3, &f, 0x3F).await[0], STALE);

    // READLINK.
    for (nfs, status) in [(&there.bob, ACCES), (&carol, STALE), (&eve, 0)] {
        assert_eq!(v3(nfs, 5, &link, 0).await[0], status);
        assert_eq!(v4(nfs, 27, &link, 0).await[0], status);
    }
    assert_eq!(v3(&eve, 5, &f, 0).await[0], INVAL);
    assert_eq!(v4(&eve, 27, &f, 0).await[0], INVAL);

    // GETATTR.
    for (nfs, status) in [(&there.bob, 0), (&carol, STALE), (&eve, 0)] {
        assert_eq!(v3(nfs, 1, &f, 0).await[0], status);
        assert_eq!(v4(nfs, 9, &f, 0).await[0], status);
    }
    let none = there.root();
    assert_eq!(found(&carol, &none, "f").await, [2; 2]);
    assert_eq!(found(&there.bob, &none, "f").await, [0; 2]);

    // PATHCONF leaves out what it may not show.
    assert_eq!(v3(&carol, 20, &f, 0).await[..2], [0, 0]);
    assert_eq!(v3(&there.bob, 20, &f, 0).await[..2], [0, 1]);
}

/// A layout for reading says which object holds the content. Who may not read is told
/// so, and not that there is no layout.
#[tokio::test]
async fn a_layout_is_for_who_may_read() {
    const NO_LAYOUT: u32 = 10_059;
    let list = vec![
        through(),
        lets(who("bob"), &[Right::List], ALL_OF_IT),
        lets(who("eve"), &[Right::Read], ALL_OF_IT),
    ];
    let there = files(list);
    let f = there.file("f").await;
    let config = MdsLayoutConfig {
        storage_ds_addrs: vec!["10.0.0.1:2052".into()],
        ..MdsLayoutConfig::default()
    };
    let layouts = MdsLayoutManager::new(PnfsFhMacKey::from_bytes([1; 32]), config);
    let mds = NfsContext::with_storage_nodes_and_mgr(
        NfsGateway::new(Arc::clone(&there.gw)),
        person("eve"),
        NS,
        vec![],
        Some(Arc::new(layouts)),
    );
    let mut w = XdrWriter::new();
    w.write_bool(false);
    w.write_u32(4); // flexible files
    w.write_u32(1); // for reading
    w.write_u64(0);
    w.write_u64(u64::MAX);
    w.write_u64(0);
    w.write_opaque_fixed(&[0; 16]);
    w.write_u32(65_536);
    let layoutget = w.into_bytes();
    for (name, status) in [("eve", 0), ("bob", 13), ("carol", NO_LAYOUT)] {
        let whom = mds.asked_by(person(name));
        assert_eq!(v4_of(&whom, 50, &f, &layoutget).await[0], status, "{name}");
    }
}

/// `I-Acc5`: a WRITE of nothing is one, too. After a change a COMPOUND shows the file.
#[tokio::test]
async fn a_write_of_nothing_shows_nothing() {
    let there = files(vec![through()]);
    let f = there.file("f").await;
    let carol = there.bob.asked_by(person("carol"));
    for stable in [0, 2] {
        let mut w = XdrWriter::new();
        w.write_u32(38);
        w.write_opaque_fixed(&[0; 16]);
        w.write_u64(0);
        w.write_u32(stable);
        w.write_opaque(b"");
        for word in [9, 1, 1 << 4] {
            w.write_u32(word); // GETATTR of the size
        }
        let answer = v4_all(&carol, &f, 3, &w.into_bytes()).await;
        assert_eq!(answer[0], STALE, "{answer:?}");
        let mut w = XdrWriter::new();
        w.write_opaque(&f);
        w.write_u64(0);
        w.write_u32(0);
        w.write_u32(stable);
        w.write_opaque(b"");
        let (header, bytes) = call(3, 7, &w.into_bytes());
        let answer = words(&handle_nfs3_first_message(&header, &bytes, &carol).await);
        assert_eq!(answer[0], STALE, "{answer:?}");
        there.alice.write_at(&f, 0, b"", stable).await.unwrap();
    }
}

/// The object that the name leads to. It is another one once what was written is stored.
async fn stored(there: &Files, name: &str) -> CompositionId {
    let surface = ReadSurface::PosixFloorMet;
    let alice = person("alice");
    let now = there
        .gw
        .file_now(&alice, NS, FileRef::Name(name), surface, Tells::Nothing);
    now.await.unwrap().unwrap().object
}

/// `I-Acc5`: what is held back of a file is stored for whoever may know of it. For
/// anybody else that would take its time, or not work now, and so tell of the file.
#[tokio::test]
async fn nothing_is_stored_for_who_may_not_know_of_the_file() {
    let there = files(vec![
        through(),
        lets(who("eve"), &[Right::Read], FILES),
        lets(who("dave"), &[Right::Write], FILES),
    ]);
    let f = there.file("f").await;
    let before = stored(&there, "f").await;
    there.alice.write_at(&f, 0, b"new", 0).await.unwrap();

    let bob = &there.bob;
    gone(bob.read(&f, 0, 9).await);
    gone(bob.commit_writes(&f).await);
    // LAYOUTGET for reading, from a server without data servers.
    let layoutget = [&[0; 4], &[0, 0, 0, 4, 0, 0, 0, 1][..], &[0; 44]].concat();
    assert_eq!(v4_of(bob, 50, &f, &layoutget).await[0], STALE);
    // CLOSE is no question about the file, and stores nothing of somebody else's.
    v4_of(bob, 4, &f, &[0; 20]).await;
    assert_eq!(stored(&there, "f").await, before);
    // The same is said when nothing is held.
    let other = there.file("g").await;
    gone(bob.commit_writes(&other).await);

    let dave = bob.asked_by(person("dave"));
    dave.commit_writes(&f).await.unwrap();
    let after = stored(&there, "f").await;
    assert_ne!(after, before, "who writes to it asks for all of it");
    there.alice.write_at(&f, 0, b"NEW", 0).await.unwrap();
    let eve = bob.asked_by(person("eve"));
    assert_eq!(&eve.read(&f, 0, 3).await.unwrap().data, b"NEW");
    there.alice.write_at(&f, 0, b"old", 0).await.unwrap();
    eve.commit_writes(&f).await.unwrap();
    assert_eq!(&eve.read(&f, 0, 3).await.unwrap().data, b"old");
}

/// A provider may name other groups in a person's next token. They go on writing as the
/// same one: what is held is theirs, and is not stored in between as somebody else's.
#[tokio::test]
async fn who_gets_another_group_goes_on_writing() {
    let there = files(vec![through()]);
    let f = there.file("f").await;
    let regrouped = Identity {
        groups: vec!["night shift".into()],
        ..person("alice").identity().unwrap().clone()
    };
    let later = there.bob.asked_by(Requester::identified(TENANT, regrouped));
    let before = stored(&there, "f").await;
    there.alice.write_at(&f, 0, b"one", 0).await.unwrap();
    later.write_at(&f, 3, b"two", 0).await.unwrap();
    assert_eq!(stored(&there, "f").await, before, "nothing was stored");
    later.commit_writes(&f).await.unwrap();
    assert_ne!(stored(&there, "f").await, before);
    assert_eq!(&there.alice.read(&f, 0, 6).await.unwrap().data, b"onetwo");
}

/// D6: to open a file by its handle asks what LOOKUP asks.
#[tokio::test]
async fn a_handle_is_opened_by_who_may_know_of_the_file() {
    let there = files(vec![through(), lets(who("eve"), &[Right::Read], FILES)]);
    let f = there.file("f").await;
    let mut w = XdrWriter::new();
    for word in [0, 1, 0, 0, 0] {
        w.write_u32(word); // seqid, to read, deny nothing, client
    }
    w.write_opaque(b"o");
    w.write_u32(0); // do not make it
    w.write_u32(4); // by the handle
    let open = w.into_bytes();
    for (name, status) in [("alice", 0), ("eve", 0), ("bob", STALE)] {
        let whom = there.bob.asked_by(person(name));
        assert_eq!(v4_of(&whom, 18, &f, &open).await[0], status, "{name}");
    }
}

/// ADR-059 D9: the list gives everybody everything, and the policy takes some of it from
/// Bob, and so from whoever does not say who they are.
#[tokio::test]
async fn a_policy_narrows_what_the_list_gives() {
    let there = files(vec![lists::anybody_does_everything()]);
    there.directory("secret").await;
    for name in ["secret/k", "locked", "free"] {
        there.file(name).await;
    }
    let says = |who, allow, rights: &[Right], names: Vec<Names>| Statement {
        label: None,
        who: vec![who],
        allow,
        rights: Rights::of(rights),
        names,
    };
    let everything = Statement {
        rights: Rights::ALL,
        ..says(
            Who::Anyone,
            true,
            &[],
            vec![Names::Namespace, Names::StartingWith(String::new())],
        )
    };
    let in_secret = Statement {
        rights: Rights::ALL,
        ..says(
            who("bob"),
            false,
            &[],
            vec![Names::StartingWith("secret/".into())],
        )
    };
    let locked = vec![Names::Exactly("locked".into())];
    let locked = says(who("bob"), false, &[Right::Write, Right::Delete], locked);
    let policy = Policy {
        label: None,
        statements: vec![everything, in_secret, locked],
    };
    *there.rights.policy.lock().unwrap() = Some(policy);

    let nobody = there.bob.asked_by(Requester::unidentified(TENANT));
    let theirs = [
        (&there.bob, person("bob")),
        (&nobody, Requester::unidentified(TENANT)),
    ];
    let (secret, hidden) = (there.handle("secret").await, there.handle("secret/k").await);
    let f = there.handle("locked").await;
    for (nfs, whom) in &theirs {
        gone(nfs.read(&hidden, 0, 9).await);
        denied(nfs.readdir(&secret).await);
        denied(nfs.write_named("secret/new", b"x".to_vec()).await);
        assert_eq!(nfs.read(&f, 0, 9).await.unwrap().data, b"data");
        denied(nfs.write_at(&f, 0, b"x", 2).await);
        denied(nfs.remove_file("locked").await);
        denied(nfs.rename_file("locked", "mine").await);
        denied(nfs.rename_file("free", "locked").await);
        denied(lists::write(&there.gw, whom, "locked", None).await);
        denied(there.gw.delete_by_name(whom, NS, "locked").await);
        // Everything else is as the list has it.
        lists::write(&there.gw, whom, "free", None).await.unwrap();
    }
    let alice = &there.alice;
    assert_eq!(alice.read(&hidden, 0, 9).await.unwrap().data, b"data");
    alice.rename_file("locked", "secret/locked").await.unwrap();
    alice.remove_file("secret/k").await.unwrap();
}
