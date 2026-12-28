//! @lemma I-Acc7. Over NFS too, owner, group and mode are a view of a file's rights list, and
//! setting them, or its ACL, changes that list. What cannot be set is refused: somebody who
//! closes a file must not believe that it is closed. ADR-059 D5, D6.
#![cfg(feature = "native")]
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use kiseki_common::rights::view::{group, mode, owner};
use kiseki_common::rights::{Entry, Identity, Requester, Right, Rights, Who};
use kiseki_control::control_audit::{AuditPhase, ControlAuditAction, ControlAuditRecorder};
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs3_server::handle_nfs3_first_message;
use kiseki_gateway::nfs4_server::{handle_nfs4_first_compound, SessionManager};
use kiseki_gateway::nfs_ops::{FileHandle, NfsContext};
use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
use kiseki_gateway::ops::{FileRef, GatewayOps as _};
use lists::{
    anybody_does_everything, makes, person, put, who, Cluster, Kept, ALL_OF_IT, NS, TENANT,
};

type Nfs = NfsContext<Arc<InMemoryGateway>>;

const IDP: &str = "https://login.example";
/// The same in both versions of the protocol.
const OK: u32 = 0;
const PERM: u32 = 1;
const ACCES: u32 = 13;
/// Of an RPC that cannot be read.
const GARBAGE_ARGS: u32 = 4;
const INVAL: u32 = 22;
const ATTRNOTSUPP: u32 = 10_032;
const BADXDR: u32 = 10_036;
const BADOWNER: u32 = 10_039;

/// Bits of `fattr4`: in the first word, in the second.
const SIZE: u32 = 1 << 4;
const ACL: u32 = 1 << 12;
const MODE: u32 = 1 << 1;
const OWNER: u32 = 1 << 4;
const GROUP: u32 = 1 << 5;
const TIME_MODIFY_SET: u32 = 1 << 22;
/// In the third.
const SUPPATTR_EXCLCREAT: u32 = 1 << 11;

/// The audit log takes everything.
struct Records;

#[async_trait::async_trait]
impl ControlAuditRecorder for Records {
    async fn commit(
        &self,
        _: &str,
        _: &ControlAuditAction,
        _: &AuditPhase,
    ) -> Result<(), tonic::Status> {
        Ok(())
    }
}

struct Files {
    gw: Arc<InMemoryGateway>,
    nfs: Nfs,
}

fn of_the_team(name: &str) -> Requester {
    let identity = Identity {
        issuer: IDP.into(),
        subject: name.into(),
        groups: vec!["team".into()],
    };
    Requester::identified(TENANT, identity)
}

fn team() -> Who {
    Who::Group {
        issuer: IDP.into(),
        name: "team".into(),
    }
}

fn lets(whom: Who, rights: &[Right]) -> Entry {
    Entry {
        who: whom,
        allow: true,
        rights: Rights::of(rights),
        applies_to: ALL_OF_IT,
    }
}

fn files(mut list: Vec<Entry>) -> Files {
    list.push(makes("alice"));
    let cluster = Cluster::new();
    let gw = Arc::new(cluster.live(&Kept::stored(list)));
    gw.set_rights_records(Arc::new(Records));
    let nfs = NfsContext::new(NfsGateway::new(Arc::clone(&gw)), person("alice"), NS);
    Files { gw, nfs }
}

/// Everybody of the tenant may read what is made here.
fn shared() -> Files {
    files(vec![lets(
        Who::Every,
        &[Right::Read, Right::Pass, Right::List],
    )])
}

fn nobody() -> Requester {
    Requester::unidentified(TENANT)
}

impl Files {
    fn root(&self) -> FileHandle {
        self.nfs.handles.root_handle()
    }

    async fn file(&self, name: &str) -> FileHandle {
        put(&self.gw, &person("alice"), name).await;
        self.handle(name).await
    }

    async fn handle(&self, name: &str) -> FileHandle {
        self.gw.posix_read_floor(NS).await.unwrap();
        let found = self.nfs.lookup_by_name(name).await.unwrap();
        found.expect("Alice made it").0
    }

    async fn list(&self, name: &str) -> Vec<Entry> {
        let alice = person("alice");
        let list = self.gw.file_list(&alice, NS, FileRef::Name(name)).await;
        list.unwrap().unwrap().list
    }

    async fn mode(&self, name: &str) -> u32 {
        let alice = person("alice");
        let list = self.gw.file_list(&alice, NS, FileRef::Name(name));
        let list = list.await.unwrap().unwrap();
        mode(&list.list, list.directory)
    }

    /// Whether they may read it, by the list that counts.
    async fn reads(&self, by: &Requester, name: &str) -> bool {
        let file = self.handle(name).await;
        self.nfs
            .asked_by(by.clone())
            .read(&file, 0, 1)
            .await
            .is_ok()
    }

    async fn v3(&self, by: &Requester, procedure: u32, args: XdrWriter) -> Vec<u32> {
        words(&self.sent3(by, 7, procedure, args).await)
    }

    async fn sent3(&self, by: &Requester, xid: u32, procedure: u32, args: XdrWriter) -> Vec<u8> {
        let nfs = self.nfs.asked_by(by.clone());
        let (header, bytes) = call(xid, 3, procedure, &args.into_bytes());
        handle_nfs3_first_message(&header, &bytes, &nfs).await
    }

    /// The status of a SETATTR of `NFSv3` as `chmod` sends it: the mode alone.
    async fn chmod3(&self, by: &Requester, fh: &FileHandle, mode: u32) -> u32 {
        self.setattr3(by, fh, [Some(mode), None, None]).await
    }

    async fn setattr3(&self, by: &Requester, fh: &FileHandle, set: [Option<u32>; 3]) -> u32 {
        let mut w = XdrWriter::new();
        w.write_opaque(fh);
        sattr3(&mut w, set, false);
        w.write_bool(false); // no guard
        self.v3(by, 2, w).await[0]
    }

    /// The SETATTR that Linux sends right after an exclusive create: with both times.
    async fn mode_of_new3(&self, by: &Requester, xid: u32, fh: &FileHandle, mode: u32) -> u32 {
        let mut w = XdrWriter::new();
        w.write_opaque(fh);
        sattr3(&mut w, [Some(mode), None, None], true);
        w.write_bool(false);
        words(&self.sent3(by, xid, 2, w).await)[0]
    }

    /// Mode, uid and gid that `NFSv3` shows.
    async fn stat3(&self, by: &Requester, fh: &FileHandle) -> [u32; 3] {
        let mut w = XdrWriter::new();
        w.write_opaque(fh);
        let answer = self.v3(by, 1, w).await;
        assert_eq!(answer[0], OK);
        [answer[2], answer[4], answer[5]]
    }

    /// A CREATE of `NFSv3`: its status.
    async fn create3(&self, by: &Requester, name: &str, how: impl FnOnce(&mut XdrWriter)) -> u32 {
        let mut w = XdrWriter::new();
        w.write_opaque(&self.root());
        w.write_string(name);
        how(&mut w);
        self.v3(by, 8, w).await[0]
    }

    /// One operation of `NFSv4` on a file: what it answers after its number.
    async fn v4(&self, by: &Requester, fh: &FileHandle, op: u32, args: XdrWriter) -> Vec<u8> {
        let mut w = XdrWriter::new();
        w.write_opaque(&[]); // tag
        w.write_u32(1); // minor version
        w.write_u32(2);
        w.write_u32(22); // PUTFH
        w.write_opaque(fh);
        w.write_u32(op);
        let mut body = w.into_bytes();
        body.extend_from_slice(&args.into_bytes());
        let (header, bytes) = call(7, 4, 1, &body);
        let nfs = self.nfs.asked_by(by.clone());
        let sessions = SessionManager::new();
        let answer = handle_nfs4_first_compound(&header, &bytes, &nfs, &sessions);
        // The header, the status and the tag, how many, PUTFH, the number.
        answer.await[24 + 12 + 8 + 4..].to_vec()
    }

    /// A SETATTR of `NFSv4`: its status, and what it says that it set.
    async fn set4(
        &self,
        by: &Requester,
        fh: &FileHandle,
        words: [u32; 2],
        values: impl FnOnce(&mut XdrWriter),
    ) -> (u32, Vec<u32>) {
        let mut w = XdrWriter::new();
        w.write_opaque_fixed(&[0; 16]);
        fattr4(&mut w, words, values);
        let answer = self.v4(by, fh, 34, w).await;
        let mut r = XdrReader::new(&answer);
        let status = r.read_u32().unwrap();
        let set = r.read_u32().unwrap();
        (status, (0..set).map(|_| r.read_u32().unwrap()).collect())
    }

    /// A GETATTR of `NFSv4`: the values of these attributes.
    async fn get4(&self, by: &Requester, fh: &FileHandle, words: [u32; 2]) -> Result<Vec<u8>, u32> {
        let mut w = XdrWriter::new();
        w.write_u32(2);
        for word in words {
            w.write_u32(word);
        }
        let answer = self.v4(by, fh, 9, w).await;
        let mut r = XdrReader::new(&answer);
        match r.read_u32().unwrap() {
            OK => {}
            status => return Err(status),
        }
        for _ in 0..r.read_u32().unwrap() {
            r.read_u32().unwrap();
        }
        Ok(r.read_opaque().unwrap())
    }

    /// The names of the owner and the group.
    async fn whose4(&self, by: &Requester, fh: &FileHandle) -> [String; 2] {
        let values = self.get4(by, fh, [0, OWNER | GROUP]).await.unwrap();
        let mut r = XdrReader::new(&values);
        [r.read_string().unwrap(), r.read_string().unwrap()]
    }

    async fn acl4(&self, by: &Requester, fh: &FileHandle) -> Result<Vec<Ace>, u32> {
        let values = self.get4(by, fh, [ACL, 0]).await?;
        let mut r = XdrReader::new(&values);
        let aces = 0..r.read_u32().unwrap();
        let mut acl = Vec::new();
        for _ in aces {
            let head = [r.read_u32(), r.read_u32(), r.read_u32()].map(Result::unwrap);
            acl.push((head, r.read_string().unwrap()));
        }
        Ok(acl)
    }

    async fn set_acl4(&self, by: &Requester, fh: &FileHandle, acl: &[Ace]) -> u32 {
        let set = self.set4(by, fh, [ACL, 0], |w| {
            w.write_u32(u32::try_from(acl.len()).unwrap());
            for (head, who) in acl {
                for word in head {
                    w.write_u32(*word);
                }
                w.write_string(who);
            }
        });
        set.await.0
    }
}

/// Its kind, flags and mask, and whom it is for.
type Ace = ([u32; 3], String);

fn fattr4(w: &mut XdrWriter, words: [u32; 2], values: impl FnOnce(&mut XdrWriter)) {
    w.write_u32(2);
    for word in words {
        w.write_u32(word);
    }
    let mut v = XdrWriter::new();
    values(&mut v);
    w.write_opaque(&v.into_bytes());
}

/// A `sattr3` with a mode, a uid and a gid, and perhaps the times.
fn sattr3(w: &mut XdrWriter, set: [Option<u32>; 3], times: bool) {
    for word in set {
        w.write_bool(word.is_some());
        if let Some(word) = word {
            w.write_u32(word);
        }
    }
    w.write_bool(false); // size
    if !times {
        w.write_u32(0);
        w.write_u32(0);
        return;
    }
    w.write_u32(1); // atime: the server's
    w.write_u32(2); // mtime: this one
    w.write_u32(1_000_000_000);
    w.write_u32(0);
}

/// An RPC call without credentials, and what follows its header.
fn call(xid: u32, version: u32, procedure: u32, body: &[u8]) -> (RpcCallHeader, Vec<u8>) {
    let mut w = XdrWriter::new();
    for word in [xid, 0, 2, 100_003, version, procedure, 0, 0, 0, 0] {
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

/// `chmod` over either version decides for everybody at once.
#[tokio::test]
async fn a_mode_that_is_set_decides() {
    let there = shared();
    let (alice, bob) = (person("alice"), person("bob"));
    let f = there.file("f").await;
    assert!(there.reads(&bob, "f").await);
    assert_eq!(there.chmod3(&alice, &f, 0o600).await, OK);
    assert!(!there.reads(&bob, "f").await);
    assert_eq!(there.stat3(&alice, &f).await[0], 0o600);

    let open = there.set4(&alice, &f, [0, MODE], |w| w.write_u32(0o644));
    assert_eq!(open.await, (OK, vec![0, MODE]));
    assert!(there.reads(&bob, "f").await);
    assert_eq!(there.stat3(&bob, &f).await[0], 0o644);

    // Bob may read it, and that is all.
    assert_eq!(there.chmod3(&bob, &f, 0o666).await, PERM);
    let his = there.set4(&bob, &f, [0, MODE], |w| w.write_u32(0o666));
    assert_eq!(his.await, (PERM, vec![]));
    assert_eq!(there.mode("f").await, 0o644);
}

/// Without an identity there is nobody to have a file alone. `chmod 600` says so and does
/// not only look as if it had worked.
#[tokio::test]
async fn who_cannot_close_a_file_is_told() {
    let there = files(vec![anybody_does_everything()]);
    put(&there.gw, &nobody(), "f").await;
    let f = there.handle("f").await;
    let shown = there.stat3(&nobody(), &f).await[0];
    assert_ne!(shown, 0o600);
    assert_eq!(there.chmod3(&nobody(), &f, 0o600).await, PERM);
    let four = there
        .set4(&nobody(), &f, [0, MODE], |w| w.write_u32(0o600))
        .await;
    assert_eq!(four, (PERM, vec![]));
    // What is there already can be set.
    assert_eq!(there.chmod3(&nobody(), &f, shown).await, OK);
    assert!(there.reads(&nobody(), "f").await);
}

/// An exclusive create of `NFSv3`.
fn exclusive(w: &mut XdrWriter) {
    w.write_u32(2);
    w.write_opaque_fixed(b"verifier");
}

/// An exclusive create has no room for a mode, and the client sends it next. If that were
/// refused, `open` with `O_EXCL` would fail.
#[tokio::test]
async fn the_mode_after_an_exclusive_create_is_that_of_the_new_file() {
    let there = files(vec![lets(who("bob"), &[Right::Read, Right::Pass])]);
    let (alice, bob, carol) = (person("alice"), person("bob"), person("carol"));
    // Whoever makes a file has it, and `0644` opens nothing.
    assert_eq!(there.create3(&alice, "open", exclusive).await, OK);
    let open = there.handle("open").await;
    assert_eq!(there.mode_of_new3(&alice, 1, &open, 0o644).await, OK);
    assert!(!everybody_reads(&there.list("open").await));
    assert!(there.reads(&bob, "open").await);

    assert_eq!(there.create3(&alice, "own", exclusive).await, OK);
    let own = there.handle("own").await;
    // Somebody else's is not the mode it waits for.
    assert_ne!(there.mode_of_new3(&carol, 2, &own, 0o666).await, OK);
    assert_eq!(there.mode_of_new3(&alice, 3, &own, 0o600).await, OK);
    assert!(!there.reads(&bob, "own").await);
}

/// Somebody else who may change the rights, and does before the maker has sent the mode,
/// changes them.
#[tokio::test]
async fn the_mode_that_a_new_file_waits_for_is_its_makers() {
    let every = [Right::Read, Right::Pass, Right::ChangeRights];
    let there = files(vec![lets(Who::Every, &every)]);
    let (alice, bob, carol) = (person("alice"), person("bob"), person("carol"));
    assert_eq!(there.create3(&alice, "f", exclusive).await, OK);
    let f = there.handle("f").await;
    assert!(there.reads(&carol, "f").await);
    assert_eq!(there.mode_of_new3(&bob, 1, &f, 0o600).await, OK);
    assert!(!there.reads(&carol, "f").await);
}

/// Whoever may write a file and not see it learns nothing of it by emptying it.
#[tokio::test]
async fn a_create_that_empties_a_file_does_not_show_it() {
    let there = files(vec![lets(who("bob"), &[Right::Write, Right::Pass])]);
    let (alice, bob) = (person("alice"), person("bob"));
    let f = there.file("f").await;
    let mut w = XdrWriter::new();
    w.write_opaque(&there.root());
    w.write_string("f");
    // UNCHECKED, no mode, uid or gid, a size of 0, no times.
    for word in [0, 0, 0, 0, 1, 0, 0, 0, 0] {
        w.write_u32(word);
    }
    let made = there.v3(&bob, 8, w).await;
    // The status, the handle with its length, and whether attributes follow.
    assert_eq!((made[0], made[1], made[2]), (OK, 1, 32));
    assert_eq!(made[3 + 8], 0);
    let now = there.nfs.asked_by(alice).getattr(&f).await.unwrap();
    assert_eq!(now.size, 0);
}

fn everybody_reads(list: &[Entry]) -> bool {
    let every = list.iter().filter(|e| e.who == Who::Every && e.allow);
    every.into_iter().any(|e| e.rights.has(Right::Read))
}

/// What the maker of a new file does with its mode after that counts, however soon it comes
/// and whatever mode it had.
#[tokio::test]
async fn a_chmod_of_a_new_file_is_a_chmod() {
    let there = files(vec![lets(
        team(),
        &[Right::Read, Right::Write, Right::Pass],
    )]);
    let alice = person("alice");
    let dave = of_the_team("dave");
    let writes = |name: &'static str| {
        let (there, dave) = (&there, dave.clone());
        async move {
            let list = there.gw.file_list(&dave, NS, FileRef::Name(name)).await;
            let list = list.unwrap().unwrap().list;
            let team = list.iter().find(|e| e.who == team()).unwrap();
            team.rights.has(Right::Write)
        }
    };
    // Before the mode that it waits for, or without one.
    assert_eq!(there.create3(&alice, "soon", exclusive).await, OK);
    let soon = there.handle("soon").await;
    assert!(writes("soon").await);
    assert_eq!(there.chmod3(&alice, &soon, 0o644).await, OK);
    assert!(!writes("soon").await);

    // `cp --preserve=mode` sets the mode that it asked for before.
    assert_eq!(there.create3(&alice, "copy", exclusive).await, OK);
    let copy = there.handle("copy").await;
    assert_eq!(there.mode_of_new3(&alice, 1, &copy, 0o644).await, OK);
    assert!(writes("copy").await);
    assert_eq!(there.chmod3(&alice, &copy, 0o644).await, OK);
    assert!(!writes("copy").await);

    // The first request had no answer and is sent again, after a change: that stays.
    assert_eq!(there.chmod3(&alice, &copy, 0o664).await, OK);
    let list = there.list("copy").await;
    assert_eq!(there.mode_of_new3(&alice, 1, &copy, 0o644).await, OK);
    assert_eq!(there.list("copy").await, list);
    assert_eq!(there.create3(&alice, "late", exclusive).await, OK);
    let late = there.handle("late").await;
    assert_eq!(there.mode_of_new3(&alice, 3, &late, 0o600).await, OK);
    assert_eq!(there.chmod3(&alice, &late, 0o644).await, OK);
    assert_eq!(there.mode_of_new3(&alice, 3, &late, 0o600).await, OK);
    assert!(there.reads(&dave, "late").await);
    // One with the times that is not that one is another change.
    assert_eq!(there.mode_of_new3(&alice, 2, &copy, 0o644).await, OK);
    assert!(!writes("copy").await);

    // An OPEN of NFSv4 can bring the mode, so nothing waits for one.
    let (alice, root) = (person("alice"), there.root());
    let bare = open4("four", 3, |w| fattr4(w, [0, 0], |_| {}));
    let made = there.v4(&alice, &root, 18, bare).await;
    assert_eq!(made[..4], [0; 4]);
    let four = there.handle("four").await;
    assert_eq!(there.mode_of_new3(&alice, 1, &four, 0o644).await, OK);
    assert!(!writes("four").await);
}

/// Without an identity there is nobody to have the new file alone. The client is told that
/// the mode is set, or `open` would fail; a `chmod` is not.
#[tokio::test]
async fn a_new_file_of_nobody_can_be_opened_and_not_closed() {
    let there = files(vec![anybody_does_everything()]);
    assert_eq!(there.create3(&nobody(), "tmp", exclusive).await, OK);
    let tmp = there.handle("tmp").await;
    assert_eq!(there.chmod3(&nobody(), &tmp, 0o600).await, PERM);
    assert_eq!(there.mode_of_new3(&nobody(), 1, &tmp, 0o600).await, OK);
    // Once more: it had no answer.
    assert_eq!(there.mode_of_new3(&nobody(), 1, &tmp, 0o600).await, OK);
    assert_eq!(there.chmod3(&nobody(), &tmp, 0o600).await, PERM);
    assert_eq!(there.mode_of_new3(&nobody(), 2, &tmp, 0o600).await, PERM);
}

/// What a client does not know that it can send with an exclusive create, it leaves out, and
/// tells nobody.
#[tokio::test]
async fn an_exclusive_open_can_bring_a_mode() {
    let there = shared();
    let alice = person("alice");
    let f = there.file("f").await;
    let asks = |words: [u32; 3]| {
        let mut w = XdrWriter::new();
        w.write_u32(3);
        for word in words {
            w.write_u32(word);
        }
        there.v4(&alice, &f, 9, w)
    };
    let three = |r: &mut XdrReader<'_>| {
        assert_eq!(r.read_u32().unwrap(), 3);
        [r.read_u32(), r.read_u32(), r.read_u32()].map(Result::unwrap)
    };
    let supported = asks([1, 0, 0]).await;
    // The status, the bitmap of the one attribute, its length.
    let mut r = XdrReader::new(&supported[4 + 8 + 4..]);
    assert_eq!(three(&mut r)[2], SUPPATTR_EXCLCREAT);
    let brings = asks([0, 0, SUPPATTR_EXCLCREAT]).await;
    let mut r = XdrReader::new(&brings[4..]);
    assert_eq!(three(&mut r), [0, 0, SUPPATTR_EXCLCREAT]);
    let value = r.read_opaque().unwrap();
    let mut r = XdrReader::new(&value);
    let words = [r.read_u32(), r.read_u32(), r.read_u32()].map(Result::unwrap);
    assert_eq!(words, [2, 0, MODE]);
}

/// Whoever may not change the rights hears what `chmod` says of a file of somebody else,
/// unless there is nothing to change.
#[tokio::test]
async fn who_may_not_change_a_mode_can_set_what_is_shown() {
    let there = shared();
    let bob = person("bob");
    let f = there.file("f").await;
    let list = there.list("f").await;
    let shown = there.stat3(&bob, &f).await[0];
    let four = |mode| there.set4(&bob, &f, [0, MODE], move |w| w.write_u32(mode));
    assert_eq!(there.chmod3(&bob, &f, shown).await, OK);
    assert_eq!(four(shown).await, (OK, vec![0, MODE]));
    assert_eq!(there.chmod3(&bob, &f, 0o600).await, PERM);
    assert_eq!(four(0o600).await, (PERM, vec![]));
    assert_eq!(there.list("f").await, list);
}

/// What is cut off is not guessed.
#[tokio::test]
async fn half_a_request_changes_nothing() {
    let there = shared();
    let alice = person("alice");
    let f = there.file("f").await;
    assert_eq!(there.chmod3(&alice, &f, 0o600).await, OK);
    let list = there.list("f").await;
    let half = |rest: &[u32]| {
        let mut w = XdrWriter::new();
        w.write_opaque(&f);
        for word in rest {
            w.write_u32(*word);
        }
        there.sent3(&alice, 1, 2, w)
    };
    // The mode follows, but does not. Then something that is no bool.
    for rest in [&[1][..], &[1, 0o644, 0, 0, 0, 0], &[5, 0, 0, 0, 0, 0, 0]] {
        let answer = half(rest).await;
        assert_eq!(answer[answer.len() - 4..], GARBAGE_ARGS.to_be_bytes());
    }
    let answer = {
        let mut w = XdrWriter::new();
        w.write_opaque(&there.root());
        w.write_string("half");
        w.write_u32(0);
        w.write_u32(1);
        there.sent3(&alice, 1, 8, w).await
    };
    assert_eq!(answer[answer.len() - 4..], GARBAGE_ARGS.to_be_bytes());
    assert!(there.nfs.lookup_by_name("half").await.unwrap().is_none());
    assert_eq!(there.list("f").await, list);

    // Numbers of attributes that there are not.
    let mut w = XdrWriter::new();
    w.write_opaque_fixed(&[0; 16]);
    for word in [4, 0, MODE, 0, 1] {
        w.write_u32(word);
    }
    w.write_opaque(&0o644u32.to_be_bytes());
    let answer = there.v4(&alice, &f, 34, w).await;
    assert_eq!(answer[..4], ATTRNOTSUPP.to_be_bytes());
    // A count without the words.
    let mut w = XdrWriter::new();
    w.write_u32(u32::MAX);
    w.write_u32(1 << 3);
    let answer = there.v4(&alice, &f, 9, w).await;
    assert_eq!(answer[..4], [0; 4]);
}

/// The mode comes first and the ACL decides, whatever the order that they are in (RFC 8881
/// §6.4.1.3).
#[tokio::test]
async fn an_acl_counts_more_than_the_mode_beside_it() {
    let there = shared();
    let (alice, bob) = (person("alice"), person("bob"));
    let f = there.file("f").await;
    let both = there.set4(&alice, &f, [ACL, MODE], |w| {
        w.write_u32(1);
        for word in [0, 0, 1] {
            w.write_u32(word);
        }
        w.write_string(&format!("alice@{IDP}"));
        w.write_u32(0o644);
    });
    assert_eq!(both.await, (OK, vec![ACL, MODE]));
    assert!(!there.reads(&bob, "f").await);
    assert!(there.reads(&alice, "f").await);
}

/// An entry of an ACL that gives a group nothing does not make it the group of the file: a
/// `chmod` would take the group's denials for its own and drop them.
#[tokio::test]
async fn an_entry_without_rights_does_not_choose_the_group() {
    let there = shared();
    let alice = person("alice");
    let f = there.file("f").await;
    let named = |kind, mask, who: &str| ([kind, 0x40, mask], format!("{who}@{IDP}"));
    let mut acl = there.acl4(&alice, &f).await.unwrap();
    acl.truncate(1);
    acl.extend([
        named(0, 0x80, "interns"),
        named(1, 1, "interns"),
        named(0, 1, "team"),
    ]);
    assert_eq!(there.set_acl4(&alice, &f, &acl).await, OK);
    assert_eq!(group(&there.list("f").await), Some(&team()));
    assert_eq!(there.chmod3(&alice, &f, 0o640).await, OK);
    let intern = Identity {
        issuer: IDP.into(),
        subject: "erin".into(),
        groups: vec!["interns".into(), "team".into()],
    };
    let intern = Requester::identified(TENANT, intern);
    assert!(there.reads(&of_the_team("dave"), "f").await);
    assert!(!there.reads(&intern, "f").await);
}

/// A mode in the request that makes something, whatever else is in that request.
#[tokio::test]
async fn what_is_made_private_is_private() {
    let there = shared();
    let (alice, bob) = (person("alice"), person("bob"));
    let with = |mode| {
        move |w: &mut XdrWriter| {
            w.write_u32(0);
            sattr3(w, [Some(mode), None, None], true);
        }
    };
    assert_eq!(there.create3(&alice, "own", with(0o600)).await, OK);
    assert_eq!(there.create3(&alice, "shown", with(0o644)).await, OK);
    assert!(!there.reads(&bob, "own").await);
    assert!(there.reads(&bob, "shown").await);

    let mut w = XdrWriter::new();
    w.write_opaque(&there.root());
    w.write_string("dir");
    sattr3(&mut w, [Some(0o700), None, None], false);
    assert_eq!(there.v3(&alice, 9, w).await[0], OK);
    assert_eq!(there.mode("dir").await, 0o700);

    // The target comes after the times.
    let mut w = XdrWriter::new();
    w.write_opaque(&there.root());
    w.write_string("link");
    sattr3(&mut w, [Some(0o777), None, None], true);
    w.write_string("shown");
    assert_eq!(there.v3(&alice, 10, w).await[0], OK);
    let link = there.handle("link").await;
    assert_eq!(there.nfs.readlink(&link).await.unwrap(), "shown");

    let mut w = XdrWriter::new();
    w.write_u32(2); // a directory
    w.write_string("dir4");
    fattr4(&mut w, [0, MODE], |w| w.write_u32(0o700));
    let made = there.v4(&alice, &there.root(), 6, w).await;
    assert_eq!(made[..4], [0; 4]);
    assert_eq!(there.mode("dir4").await, 0o700);
}

/// An OPEN of `NFSv4` that makes a file, with one of the kinds of `createhow4`.
fn open4(name: &str, kind: u32, attributes: impl FnOnce(&mut XdrWriter)) -> XdrWriter {
    let mut w = XdrWriter::new();
    for word in [0, 3, 0, 0, 0] {
        w.write_u32(word); // seqid, access, deny, client
    }
    w.write_opaque(b"owner");
    w.write_u32(1); // OPEN4_CREATE
    w.write_u32(kind);
    if kind >= 2 {
        w.write_opaque_fixed(b"verifier");
    }
    attributes(&mut w);
    w.write_u32(0); // CLAIM_NULL
    w.write_string(name);
    w
}

#[tokio::test]
async fn a_file_that_is_opened_private_is_private() {
    let there = shared();
    let (alice, bob) = (person("alice"), person("bob"));
    let private = |w: &mut XdrWriter| {
        fattr4(w, [0, MODE | TIME_MODIFY_SET], |w| {
            w.write_u32(0o600);
            w.write_u32(1);
            w.write_opaque_fixed(&[1; 12]);
        });
    };
    let root = there.root();
    for (name, kind) in [("unchecked", 0), ("guarded", 1), ("exclusive", 3)] {
        let made = there
            .v4(&alice, &root, 18, open4(name, kind, private))
            .await;
        assert_eq!(made[..4], [0; 4], "{name}");
        // The status, a stateid, two numbers and a bool, the flags: then what was set.
        let set = &made[4 + 16 + 20 + 4..][..12];
        assert_eq!(set, [[0, 0, 0, 2], [0; 4], [0, 0, 0, 2]].concat(), "{name}");
        assert!(!there.reads(&bob, name).await, "{name}");
        assert_eq!(there.mode(name).await, 0o600, "{name}");
    }
    // It has its mode, so the next one is a `chmod`.
    let f = there.handle("exclusive").await;
    let open = there.set4(&alice, &f, [0, MODE], |w| w.write_u32(0o644));
    assert_eq!(open.await.0, OK);
    assert!(there.reads(&bob, "exclusive").await);

    // Whose it is, is who makes it. Nothing is made then.
    let given = |w: &mut XdrWriter| fattr4(w, [0, OWNER], |w| w.write_string("bob@idp"));
    let made = there.v4(&alice, &root, 18, open4("given", 1, given));
    assert_eq!(made.await[..4], ATTRNOTSUPP.to_be_bytes());
    assert!(there.nfs.lookup_by_name("given").await.unwrap().is_none());
}

/// Nothing that a client asks for is dropped without a word.
#[tokio::test]
async fn attributes_that_are_not_known_are_refused() {
    let there = shared();
    let alice = person("alice");
    let f = there.file("f").await;
    // `hidden`, after a mode: neither is set.
    let hidden = there.set4(&alice, &f, [1 << 25, MODE], |w| {
        w.write_bool(true);
        w.write_u32(0o600);
    });
    assert_eq!(hidden.await, (ATTRNOTSUPP, vec![]));
    assert_eq!(
        there.set4(&alice, &f, [0, MODE], |_| {}).await,
        (BADXDR, vec![])
    );
    assert_eq!(there.mode("f").await, 0o644);
    // Both sizes and modes, and the times.
    let both = there.set4(&alice, &f, [SIZE, MODE | TIME_MODIFY_SET], |w| {
        w.write_u64(1);
        w.write_u32(0o600);
        w.write_u32(0);
    });
    assert_eq!(both.await, (OK, vec![SIZE, MODE]));
    assert_eq!(there.mode("f").await, 0o600);
    assert_eq!(there.nfs.getattr(&f).await.unwrap().size, 1);
    // Times only: as before, whoever may write is not told that they are not kept.
    let touch = |by| there.set4(by, &f, [0, TIME_MODIFY_SET], |w| w.write_u32(0));
    assert_eq!(touch(&alice).await, (OK, vec![]));
    assert_eq!(touch(&person("bob")).await.0, ACCES);
}

/// The size needs `write`, which the mode can take from who asks for both.
#[tokio::test]
async fn the_size_comes_before_the_mode() {
    let there = files(vec![
        lets(
            who("bob"),
            &[Right::Read, Right::Write, Right::ChangeRights, Right::Pass],
        ),
        lets(team(), &[Right::Read, Right::Pass]),
    ]);
    let f = there.file("f").await;
    let bob = person("bob");
    let both = there.set4(&bob, &f, [SIZE, MODE], |w| {
        w.write_u64(1);
        w.write_u32(0o600);
    });
    assert_eq!(both.await, (OK, vec![SIZE, MODE]));
    assert!(!there.reads(&bob, "f").await);
}

#[tokio::test]
async fn owner_and_group_are_set_by_name() {
    let there = files(vec![
        lets(team(), &[Right::Read, Right::Pass]),
        lets(Who::Every, &[Right::Pass]),
    ]);
    let (alice, dave) = (person("alice"), of_the_team("dave"));
    let f = there.file("f").await;
    let [owned, grouped] = there.whose4(&alice, &f).await;
    assert_eq!(owned, format!("alice@{IDP}"));
    assert_eq!(grouped, format!("team@{IDP}"));
    // To set what is shown is nothing to ask a right for, as `cp -p` does.
    let same = |w: &mut XdrWriter| {
        w.write_string(&format!("alice@{IDP}"));
        w.write_string(&format!("team@{IDP}"));
    };
    let done = there.set4(&dave, &f, [0, OWNER | GROUP], same).await;
    assert_eq!(done, (OK, vec![0, OWNER | GROUP]));

    let chgrp = |name: String| {
        let (there, alice) = (&there, &alice);
        async move {
            let set = there.set4(alice, &f, [0, GROUP], |w| w.write_string(&name));
            set.await.0
        }
    };
    // A number is of the client's machine. This answer makes Linux send names from then on.
    assert_eq!(chgrp("1000".into()).await, BADOWNER);
    assert_eq!(chgrp("nobody@nowhere".into()).await, BADOWNER);
    assert_eq!(chgrp(format!("interns@{IDP}")).await, OK);
    let interns = Who::Group {
        issuer: IDP.into(),
        name: "interns".into(),
    };
    assert_eq!(group(&there.list("f").await), Some(&interns));
    assert!(!there.reads(&dave, "f").await);

    // All at once: who gives it away sets the rest first.
    let give = there.set4(&alice, &f, [SIZE, MODE | OWNER], |w| {
        w.write_u64(2);
        w.write_u32(0o600);
        w.write_string(&format!("bob@{IDP}"));
    });
    assert_eq!(give.await, (OK, vec![SIZE, MODE | OWNER]));
    let bob = person("bob");
    let list = there.gw.file_list(&bob, NS, FileRef::Name("f")).await;
    let list = list.unwrap().unwrap().list;
    assert_eq!(
        (owner(&list), mode(&list, false)),
        (Some(&who("bob")), 0o600)
    );
    assert_eq!(there.whose4(&bob, &f).await[0], format!("bob@{IDP}"));
}

/// Whoever sees a file in a listing but not its list learns that it is somebody's, and
/// not whose.
#[tokio::test]
async fn a_name_is_shown_to_who_may_see_the_list() {
    let there = files(vec![
        lets(who("bob"), &[Right::List, Right::Pass]),
        lets(team(), &[Right::Read, Right::Pass]),
    ]);
    let f = there.file("f").await;
    let bob = person("bob");
    assert_eq!(there.whose4(&bob, &f).await, ["nobody@kiseki.local"; 2]);
    let same = |w: &mut XdrWriter| w.write_string("nobody@kiseki.local");
    let same = there.set4(&bob, &f, [0, OWNER], same).await;
    assert_eq!(same, (BADOWNER, vec![]));
    assert_eq!(there.acl4(&bob, &f).await, Err(ACCES));
    assert_eq!(
        there.acl4(&of_the_team("dave"), &f).await.map(|_| ()),
        Ok(())
    );
}

/// Where the list names nobody the client shows root, and `tar` as root sets that.
#[tokio::test]
async fn root_is_who_is_shown_where_nobody_is() {
    let by_nobody = nobody();
    let there = files(vec![anybody_does_everything()]);
    put(&there.gw, &nobody(), "f").await;
    let f = there.handle("f").await;
    assert_eq!(there.whose4(&nobody(), &f).await, ["root@kiseki.local"; 2]);
    let chown = |to: &'static str| {
        let set = move |w: &mut XdrWriter| {
            w.write_string(to);
            w.write_string(to);
        };
        there.set4(&by_nobody, &f, [0, OWNER | GROUP], set)
    };
    let shown = (OK, vec![0, OWNER | GROUP]);
    assert_eq!(chown("0").await, shown);
    assert_eq!(chown("root@kiseki.local").await, shown);
    assert_eq!(chown("1").await, (BADOWNER, vec![]));
    // Alice's is not root's.
    let shared = shared();
    let (alice, f) = (person("alice"), shared.file("f").await);
    let root = shared.set4(&alice, &f, [0, OWNER], |w| w.write_string("0"));
    assert_eq!(root.await, (BADOWNER, vec![]));
}

/// `NFSv3` has numbers only: what is shown can be set, and nothing else.
#[tokio::test]
async fn numbers_name_nobody() {
    let there = files(vec![lets(team(), &[Right::Read, Right::Pass])]);
    let alice = person("alice");
    let f = there.file("f").await;
    let [_, uid, gid] = there.stat3(&alice, &f).await;
    assert_eq!(uid, 65534);
    assert!(gid >= 1 << 30, "{gid}");
    let set = |uid, gid| there.setattr3(&alice, &f, [Some(0o600), uid, gid]);
    assert_eq!(set(None, Some(1000)).await, PERM);
    assert_eq!(set(Some(1000), None).await, PERM);
    // That is many people.
    assert_eq!(set(Some(uid), None).await, PERM);
    assert_ne!(there.mode("f").await, 0o600);
    // Who may only read it can set what is shown.
    let dave = of_the_team("dave");
    let same = there.setattr3(&dave, &f, [None, None, Some(gid)]);
    assert_eq!(same.await, OK);
    assert_eq!(set(None, Some(gid)).await, OK);
    assert_eq!(there.mode("f").await, 0o600);
}

#[tokio::test]
async fn an_acl_is_the_rights_list() {
    let there = shared();
    let (alice, bob, carol) = (person("alice"), person("bob"), person("carol"));
    let f = there.file("f").await;
    let was = there.list("f").await;
    let acl = there.acl4(&alice, &f).await.unwrap();
    assert_eq!(acl[0].1, format!("alice@{IDP}"));
    assert_eq!(there.set_acl4(&alice, &f, &acl).await, OK);
    let itself = |list: &[Entry]| -> Vec<_> {
        let here = list.iter().filter(|e| e.applies_to.itself);
        here.map(|e| (e.who.clone(), e.allow, e.rights)).collect()
    };
    assert_eq!(itself(&there.list("f").await), itself(&was));

    // `nfs4_setfacl -a D::carol@…:r`.
    let deny = ([1, 0, 1], format!("carol@{IDP}"));
    let shut = [std::slice::from_ref(&deny), &acl].concat();
    assert_eq!(there.set_acl4(&bob, &f, &shut).await, PERM);
    assert!(there.reads(&carol, "f").await);
    assert_eq!(there.set_acl4(&alice, &f, &shut).await, OK);
    assert!(!there.reads(&carol, "f").await);
    assert!(there.reads(&bob, "f").await);

    // What it cannot keep changes nothing.
    let now = there.list("f").await;
    for (status, ace) in [
        (ATTRNOTSUPP, ([2, 0, 1], format!("carol@{IDP}"))),
        (BADOWNER, ([0, 0, 1], "1000".to_owned())),
        (INVAL, ([0, 1, 1], format!("carol@{IDP}"))),
    ] {
        let acl = [&acl[..], &[ace]].concat();
        assert_eq!(there.set_acl4(&alice, &f, &acl).await, status);
    }
    assert_eq!(there.set_acl4(&alice, &f, &[]).await, INVAL);
    // Nor one of which nothing would be left.
    let nothing = ([0, 0, 0x80], "EVERYONE@".to_owned());
    assert_eq!(there.set_acl4(&alice, &f, &[nothing]).await, INVAL);
    assert_eq!(there.list("f").await, now);
}
