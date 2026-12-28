//! The state of `NFSv4` belongs to whoever made it (ADR-059 D3), and a lock is of a range of
//! one file, for one owner, until it is given back or its client is gone (RFC 8881 §8, §9).
#![cfg(feature = "native")]
#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;
#[path = "common/records.rs"]
mod records;

use kiseki_common::rights::{AppliesTo, Entry, Requester, Right, Source, Who};
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs4_server::{handle_nfs4_first_compound, SessionManager};
use kiseki_gateway::nfs_ops::{FileHandle, NfsContext};
use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
use kiseki_gateway::ops::GatewayOps as _;
use kiseki_gateway::pnfs::{PnfsFhMacKey, PnfsFileHandle};
use kiseki_gateway::pnfs_ds_server::{default_now_ms, dispatch_ds_compound, DsContext};
use lists::{
    anybody_does_everything, entry, makes, person, put, who, Cluster, Kept, ALL_OF_IT, NS, TENANT,
};

const CLOSE: u32 = 4;
const LOCK: u32 = 12;
const LOCKT: u32 = 13;
const LOCKU: u32 = 14;
const OPEN: u32 = 18;
const OPEN_DOWNGRADE: u32 = 21;
const PUTFH: u32 = 22;
const READ: u32 = 25;
const WRITE: u32 = 38;
const BIND_CONN_TO_SESSION: u32 = 41;
const EXCHANGE_ID: u32 = 42;
const CREATE_SESSION: u32 = 43;
const DESTROY_SESSION: u32 = 44;
const FREE_STATEID: u32 = 45;
const SEQUENCE: u32 = 53;
const TEST_STATEID: u32 = 55;
const DESTROY_CLIENTID: u32 = 57;

const OK: u32 = 0;
const ACCES: u32 = 13;
const ISDIR: u32 = 21;
const INVAL: u32 = 22;
const STALE: u32 = 70;
const DENIED: u32 = 10_010;
const STALE_CLIENTID: u32 = 10_012;
const OLD_STATEID: u32 = 10_024;
const BAD_STATEID: u32 = 10_025;
const NO_GRACE: u32 = 10_033;
const BADXDR: u32 = 10_036;
const LOCKS_HELD: u32 = 10_037;
const BADSESSION: u32 = 10_052;
const BADSLOT: u32 = 10_053;
const MISORDERED: u32 = 10_063;
const SEQUENCE_POS: u32 = 10_064;
const UNCACHED: u32 = 10_068;
const NOT_IN_SESSION: u32 = 10_071;
const CLIENTID_BUSY: u32 = 10_074;

/// Of a lock: `READ_LT`, `WRITE_LT`.
const SHARED: u32 = 1;
const ALONE: u32 = 2;
const TO_THE_END: u64 = u64::MAX;

type Id = [u8; 16];

struct There {
    gw: Arc<InMemoryGateway>,
    nfs: NfsContext<Arc<InMemoryGateway>>,
    sessions: SessionManager,
}

/// A client with a session.
struct Client {
    by: Requester,
    id: u64,
    session: Id,
    /// The number of its last call.
    calls: AtomicU32,
}

impl Client {
    fn call(&self) -> Vec<u8> {
        let last = self.calls.fetch_add(1, Ordering::Relaxed);
        in_session(&self.session, last + 1, 0, true)
    }
}

fn there() -> There {
    there_with(vec![anybody_does_everything()])
}

fn there_with(mut list: Vec<Entry>) -> There {
    list.push(makes("alice"));
    there_of(&Kept::stored(list))
}

fn there_of(kept: &Arc<Kept>) -> There {
    let gw = Arc::new(Cluster::new().live(kept));
    let nfs = NfsContext::new(NfsGateway::new(Arc::clone(&gw)), person("alice"), NS);
    let sessions = SessionManager::new();
    There { gw, nfs, sessions }
}

fn args(write: impl FnOnce(&mut XdrWriter)) -> Vec<u8> {
    let mut w = XdrWriter::new();
    write(&mut w);
    w.into_bytes()
}

fn status(answer: &[u8]) -> u32 {
    XdrReader::new(answer).read_u32().unwrap()
}

/// The stateid in the answer of a LOCK, a LOCKU or an OPEN.
fn id(answer: &[u8]) -> Id {
    assert_eq!(status(answer), OK);
    answer[4..20].try_into().unwrap()
}

/// Where the lock is that is in the way, and of what kind.
fn denied(answer: &[u8]) -> (u64, u64, u32) {
    let mut r = XdrReader::new(answer);
    assert_eq!(r.read_u32().unwrap(), DENIED);
    let held = (r.read_u64(), r.read_u64(), r.read_u32());
    // Not whose it is.
    assert_eq!(
        (r.read_u64().unwrap(), r.read_opaque().unwrap()),
        (0, vec![])
    );
    (held.0.unwrap(), held.1.unwrap(), held.2.unwrap())
}

impl There {
    /// What a COMPOUND answers after its header: the status of all, and of each operation.
    async fn sent(&self, by: &Requester, ops: &[(u32, Vec<u8>)]) -> Vec<u8> {
        let mut w = XdrWriter::new();
        for word in [7, 0, 2, 100_003, 4, 1, 0, 0, 0, 0] {
            w.write_u32(word);
        }
        w.write_opaque(&[]); // tag
        w.write_u32(1); // minor version
        w.write_u32(u32::try_from(ops.len()).unwrap());
        let mut bytes = w.into_bytes();
        for (op, args) in ops {
            bytes.extend(op.to_be_bytes());
            bytes.extend(args);
        }
        let header = RpcCallHeader::decode(&mut XdrReader::new(&bytes)).unwrap();
        let nfs = self.nfs.asked_by(by.clone());
        let answer = handle_nfs4_first_compound(&header, &bytes, &nfs, &self.sessions).await;
        answer[24 + 12..].to_vec()
    }

    /// The answer of one operation that needs no session.
    async fn one(&self, by: &Requester, op: u32, args: Vec<u8>) -> Vec<u8> {
        self.sent(by, &[(op, args)]).await[4..].to_vec()
    }

    async fn named(&self, by: &Requester, name: &str, start: u8) -> u64 {
        let asked = args(|w| {
            w.write_opaque_fixed(&[start; 8]);
            w.write_opaque(name.as_bytes());
            for word in [0, 0, 0] {
                w.write_u32(word);
            }
        });
        let answer = self.one(by, EXCHANGE_ID, asked).await;
        assert_eq!(status(&answer), OK);
        XdrReader::new(&answer[4..]).read_u64().unwrap()
    }

    async fn create_session(&self, by: &Requester, client: u64) -> Result<Id, u32> {
        let asked = args(|w| {
            w.write_u64(client);
            for word in [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0] {
                w.write_u32(word);
            }
        });
        let answer = self.one(by, CREATE_SESSION, asked).await;
        match status(&answer) {
            OK => Ok(id(&answer)),
            status => Err(status),
        }
    }

    /// The machine `name`, started for the `start`th time.
    async fn client(&self, by: &Requester, name: &str, start: u8) -> Client {
        let id = self.named(by, name, start).await;
        let session = self.create_session(by, id).await.unwrap();
        let by = by.clone();
        let calls = AtomicU32::new(0);
        Client {
            by,
            id,
            session,
            calls,
        }
    }

    /// An operation of `client` on a file: its answer, or that of what comes before it.
    async fn on(&self, client: &Client, file: &FileHandle, op: u32, args: Vec<u8>) -> Vec<u8> {
        let ops = [
            (SEQUENCE, client.call()),
            (PUTFH, self::args(|w| w.write_opaque(file))),
            (op, args),
        ];
        let answer = self.sent(&client.by, &ops).await;
        match status(&answer[4..]) {
            OK => answer[44 + 8 + 4..].to_vec(),
            _ => answer[4..].to_vec(),
        }
    }

    async fn file(&self, name: &str) -> FileHandle {
        put(&self.gw, &person("alice"), name).await;
        self.gw.posix_read_floor(NS).await.unwrap();
        self.nfs.lookup_by_name(name).await.unwrap().unwrap().0
    }

    /// What the layout calls the file that has this name now.
    async fn layout(&self, by: &Requester, name: &str) -> Vec<u8> {
        self.gw.posix_read_floor(NS).await.unwrap();
        let object = self.gw.lookup_object_by_name(by, NS, name).await;
        let object = object.unwrap().unwrap();
        let key = PnfsFhMacKey::from_bytes([7; 32]);
        let handle = PnfsFileHandle::issue(&key, TENANT, NS, object, 0, u64::MAX);
        handle.encode().to_vec()
    }

    /// The status of a READ at a data server.
    async fn data_server(&self, by: &Requester, layout: &[u8], read: &[u8]) -> u32 {
        let ds = DsContext {
            tenant_id: TENANT,
            gateway: Arc::clone(&self.gw),
            mac_key: PnfsFhMacKey::from_bytes([7; 32]),
            stripe_size_bytes: 1_048_576,
            rt: tokio::runtime::Handle::current(),
            now_ms: Arc::new(default_now_ms),
            mds_layout_manager: None,
            recording: None,
        };
        let header = args(|w| {
            for word in [7, 0, 2, 100_003, 4, 1, 0, 0, 0, 0] {
                w.write_u32(word);
            }
        });
        let header = RpcCallHeader::decode(&mut XdrReader::new(&header)).unwrap();
        let mut body = args(|w| {
            for word in [0, 1, 2, PUTFH] {
                w.write_u32(word);
            }
            w.write_opaque(layout);
            w.write_u32(READ);
        });
        body.extend(read);
        let mut body = XdrReader::new(&body);
        let answer = dispatch_ds_compound(&header, &mut body, &ds, &self.sessions, by).await;
        status(&answer[24..])
    }

    async fn open(&self, client: &Client, file: &FileHandle) -> Id {
        id(&self.on(client, file, OPEN, claims(4)).await)
    }

    /// LOCK by a file that is open, for `owner`.
    async fn lock(
        &self,
        client: &Client,
        file: &FileHandle,
        (open, owner): (Id, &str),
        kind: u32,
        (offset, length): (u64, u64),
    ) -> Vec<u8> {
        let asked = args(|w| {
            w.write_u32(kind);
            w.write_bool(false);
            w.write_u64(offset);
            w.write_u64(length);
            w.write_bool(true);
            w.write_u32(0);
            w.write_opaque_fixed(&open);
            w.write_u32(0);
            w.write_u64(client.id);
            w.write_opaque(owner.as_bytes());
        });
        self.on(client, file, LOCK, asked).await
    }

    async fn more(
        &self,
        client: &Client,
        file: &FileHandle,
        lock: Id,
        kind: u32,
        range: (u64, u64),
    ) -> Vec<u8> {
        let asked = with_lock(lock, kind, range, false);
        self.on(client, file, LOCK, asked).await
    }

    async fn unlock(
        &self,
        client: &Client,
        file: &FileHandle,
        lock: Id,
        at: (u64, u64),
    ) -> Vec<u8> {
        let asked = args(|w| {
            w.write_u32(ALONE);
            w.write_u32(0);
            w.write_opaque_fixed(&lock);
            w.write_u64(at.0);
            w.write_u64(at.1);
        });
        self.on(client, file, LOCKU, asked).await
    }

    async fn test(
        &self,
        client: &Client,
        file: &FileHandle,
        owner: &str,
        kind: u32,
        at: (u64, u64),
    ) -> Vec<u8> {
        let asked = args(|w| {
            w.write_u32(kind);
            w.write_u64(at.0);
            w.write_u64(at.1);
            w.write_u64(client.id);
            w.write_opaque(owner.as_bytes());
        });
        self.on(client, file, LOCKT, asked).await
    }

    async fn free(&self, client: &Client, file: &FileHandle, state: Id) -> u32 {
        let asked = args(|w| w.write_opaque_fixed(&state));
        status(&self.on(client, file, FREE_STATEID, asked).await)
    }

    async fn close(&self, client: &Client, file: &FileHandle, open: Id) -> u32 {
        let asked = args(|w| {
            w.write_u32(0);
            w.write_opaque_fixed(&open);
        });
        status(&self.on(client, file, CLOSE, asked).await)
    }

    /// Its session goes on.
    async fn is_there(&self, client: &Client) -> bool {
        let answer = self.one(&client.by, SEQUENCE, client.call());
        let status = status(&answer.await);
        assert!([OK, BADSESSION].contains(&status));
        status == OK
    }
}

/// The call `number` in a slot; whether its answer is to be kept.
fn in_session(session: &Id, number: u32, slot: u32, keep: bool) -> Vec<u8> {
    args(|w| {
        w.write_opaque_fixed(session);
        for word in [number, slot, 0] {
            w.write_u32(word);
        }
        w.write_bool(keep);
    })
}

/// An OPEN of a file that is there, by its handle (4) or as one had before a restart (1).
fn claims(claim: u32) -> Vec<u8> {
    opens(claim, b"open owner")
}

fn opens(claim: u32, owner: &[u8]) -> Vec<u8> {
    args(|w| {
        for word in [0, 3, 0] {
            w.write_u32(word);
        }
        w.write_u64(0);
        w.write_opaque(owner);
        w.write_u32(0); // no create
        w.write_u32(claim);
        if claim == 1 {
            w.write_u32(0); // no delegation
        }
    })
}

fn with_lock(lock: Id, kind: u32, range: (u64, u64), reclaim: bool) -> Vec<u8> {
    args(|w| {
        w.write_u32(kind);
        w.write_bool(reclaim);
        w.write_u64(range.0);
        w.write_u64(range.1);
        w.write_bool(false);
        w.write_opaque_fixed(&lock);
        w.write_u32(0);
    })
}

fn nobody() -> Requester {
    Requester::unidentified(TENANT)
}

#[tokio::test]
async fn a_lock_is_of_one_file() {
    let there = there();
    let (f, g) = (there.file("f").await, there.file("g").await);
    let a = there.client(&nobody(), "a", 1).await;
    let b = there.client(&nobody(), "b", 1).await;
    let (af, bf, bg) = (
        there.open(&a, &f).await,
        there.open(&b, &f).await,
        there.open(&b, &g).await,
    );
    id(&there.lock(&a, &f, (af, "x"), ALONE, (0, 10)).await);
    let got = there.lock(&b, &f, (bf, "x"), SHARED, (5, 10)).await;
    assert_eq!(denied(&got), (0, 10, ALONE));
    let got = there.test(&b, &f, "x", SHARED, (9, 1)).await;
    assert_eq!(denied(&got), (0, 10, ALONE));
    // Beside it, and in another file.
    id(&there.lock(&b, &f, (bf, "x"), ALONE, (10, TO_THE_END)).await);
    id(&there.lock(&b, &g, (bg, "x"), ALONE, (0, TO_THE_END)).await);
    let got = there.test(&a, &f, "x", SHARED, (3, 100)).await;
    assert_eq!(denied(&got), (10, TO_THE_END, ALONE));
}

#[tokio::test]
async fn a_lock_is_of_one_owner() {
    let there = there();
    let f = there.file("f").await;
    let a = there.client(&nobody(), "a", 1).await;
    let open = there.open(&a, &f).await;
    let lock = id(&there.lock(&a, &f, (open, "x"), SHARED, (0, 10)).await);
    // The same one again gets the same state, in its next version.
    let again = id(&there.lock(&a, &f, (open, "x"), ALONE, (0, 4)).await);
    assert_eq!((&again[4..], again[3]), (&lock[4..], lock[3] + 1));
    let other = there.lock(&a, &f, (open, "y"), SHARED, (0, 10)).await;
    assert_eq!(denied(&other), (0, 4, ALONE));
    let other = id(&there.lock(&a, &f, (open, "y"), SHARED, (4, 6)).await);
    assert_ne!(other[4..], lock[4..]);
    assert_eq!(status(&there.test(&a, &f, "x", ALONE, (0, 4)).await), OK);
    assert_eq!(
        status(&there.test(&a, &f, "y", ALONE, (4, 4)).await),
        DENIED
    );
    // An earlier version does: the client had no answer.
    assert_eq!(status(&there.more(&a, &f, lock, SHARED, (20, 1)).await), OK);
}

/// LOCKU frees the range that it names and nothing else.
#[tokio::test]
async fn what_is_given_back_is_free() {
    let there = there();
    let f = there.file("f").await;
    let a = there.client(&nobody(), "a", 1).await;
    let b = there.client(&nobody(), "b", 1).await;
    let (ours, theirs) = (there.open(&a, &f).await, there.open(&b, &f).await);
    let lock = id(&there.lock(&a, &f, (ours, "x"), ALONE, (0, 30)).await);
    assert_eq!(there.free(&a, &f, lock).await, LOCKS_HELD);
    let lock = id(&there.unlock(&a, &f, lock, (10, 10)).await);
    id(&there.lock(&b, &f, (theirs, "x"), ALONE, (10, 10)).await);
    for (at, held) in [(9, (0, 10, ALONE)), (20, (20, 10, ALONE))] {
        let got = there.test(&b, &f, "x", SHARED, (at, 1)).await;
        assert_eq!(denied(&got), held);
    }
    // Twice is as good as once: the client may have had no answer.
    id(&there.unlock(&a, &f, lock, (10, 10)).await);
    id(&there.unlock(&a, &f, lock, (0, TO_THE_END)).await);
    assert_eq!(there.free(&a, &f, lock).await, OK);
    assert_eq!(there.free(&a, &f, lock).await, BAD_STATEID);
    let gone = there.unlock(&a, &f, lock, (0, 1)).await;
    assert_eq!(status(&gone), BAD_STATEID);
}

#[tokio::test]
async fn a_lock_ends_with_its_file_and_its_client() {
    let there = there();
    let f = there.file("f").await;
    let (a, b) = (
        there.client(&nobody(), "a", 1).await,
        there.client(&nobody(), "b", 1).await,
    );
    let all = (0, TO_THE_END);
    let open = there.open(&a, &f).await;
    id(&there.lock(&a, &f, (open, "x"), ALONE, all).await);
    // Not by somebody who heard of the state.
    assert_eq!(there.close(&b, &f, open).await, BAD_STATEID);
    assert_eq!(status(&there.test(&b, &f, "x", SHARED, all).await), DENIED);
    assert_eq!(there.close(&a, &f, open).await, OK);
    assert_eq!(status(&there.test(&b, &f, "x", SHARED, all).await), OK);

    // The machine starts again: what it had is free once it has a session.
    let open = there.open(&a, &f).await;
    id(&there.lock(&a, &f, (open, "x"), ALONE, all).await);
    let known = there.named(&nobody(), "a", 1).await;
    assert_eq!(known, a.id);
    let next = there.named(&nobody(), "a", 2).await;
    assert_ne!(next, a.id);
    assert_eq!(status(&there.test(&b, &f, "x", SHARED, all).await), DENIED);
    there.create_session(&nobody(), next).await.unwrap();
    assert_eq!(status(&there.test(&b, &f, "x", SHARED, all).await), OK);
    assert!(!there.is_there(&a).await);

    // It says goodbye.
    let a = there.client(&nobody(), "a", 3).await;
    let open = there.open(&a, &f).await;
    id(&there.lock(&a, &f, (open, "x"), ALONE, all).await);
    let goodbye = args(|w| w.write_u64(a.id));
    let answer = there.one(&a.by, DESTROY_CLIENTID, goodbye.clone()).await;
    assert_eq!(status(&answer), CLIENTID_BUSY);
    assert_eq!(there.close(&a, &f, open).await, OK);
    let still_open = there.open(&a, &f).await;
    assert_eq!(there.close(&a, &f, still_open).await, OK);
    let session = args(|w| w.write_opaque_fixed(&a.session));
    let answer = there.one(&a.by, DESTROY_SESSION, session).await;
    assert_eq!(status(&answer), OK);
    let answer = there.one(&a.by, DESTROY_CLIENTID, goodbye).await;
    assert_eq!(status(&answer), OK);
    assert_eq!(status(&there.test(&b, &f, "x", SHARED, all).await), OK);
}

/// A client that says nothing for longer than its lease has what it has until somebody
/// wants it. Then it starts anew.
#[tokio::test(start_paused = true)]
async fn a_silent_client_makes_way() {
    let there = there();
    let f = there.file("f").await;
    let a = there.client(&nobody(), "a", 1).await;
    let b = there.client(&nobody(), "b", 1).await;
    let (ours, theirs) = (there.open(&a, &f).await, there.open(&b, &f).await);
    id(&there.lock(&a, &f, (ours, "x"), ALONE, (0, 1)).await);
    tokio::time::advance(Duration::from_secs(80)).await;
    assert!(there.is_there(&a).await);
    tokio::time::advance(Duration::from_secs(80)).await;
    let got = there.lock(&b, &f, (theirs, "x"), ALONE, (0, 1)).await;
    assert_eq!(denied(&got), (0, 1, ALONE));
    tokio::time::advance(Duration::from_secs(600)).await;
    assert!(there.is_there(&a).await, "nobody wanted it");
    tokio::time::advance(Duration::from_secs(91)).await;
    id(&there.lock(&b, &f, (theirs, "x"), ALONE, (0, 1)).await);
    assert!(!there.is_there(&a).await);
    let again = there.create_session(&nobody(), a.id).await;
    assert_eq!(again, Err(STALE_CLIENTID));
}

/// For anybody else a client, a session and a lock are not there, whatever name the client
/// gives itself.
#[tokio::test]
async fn the_state_belongs_to_whoever_made_it() {
    let there = there();
    let f = there.file("f").await;
    let all = (0, TO_THE_END);
    let alice = there.client(&person("alice"), "host", 1).await;
    let open = there.open(&alice, &f).await;
    let lock = id(&there.lock(&alice, &f, (open, "x"), ALONE, all).await);
    for other in [person("bob"), nobody()] {
        // The same name, and a later start.
        let theirs = there.client(&other, "host", 2).await;
        assert_ne!(theirs.id, alice.id);
        assert!(there.is_there(&alice).await);
        let as_alice = Client {
            by: other.clone(),
            id: alice.id,
            session: alice.session,
            calls: AtomicU32::new(100),
        };
        assert!(!there.is_there(&as_alice).await);
        let got = there.unlock(&as_alice, &f, lock, all).await;
        assert_eq!(status(&got), BADSESSION);
        let session = there.create_session(&other, alice.id).await;
        assert_eq!(session, Err(STALE_CLIENTID));
        let session = args(|w| w.write_opaque_fixed(&alice.session));
        let gone = there.one(&other, DESTROY_SESSION, session.clone()).await;
        assert_eq!(status(&gone), BADSESSION);
        let direction = args(|w| [1, 0].into_iter().for_each(|n| w.write_u32(n)));
        let bound = [session, direction];
        let bound = there
            .one(&other, BIND_CONN_TO_SESSION, bound.concat())
            .await;
        assert_eq!(status(&bound), BADSESSION);
        let gone = args(|w| w.write_u64(alice.id));
        let gone = there.one(&other, DESTROY_CLIENTID, gone).await;
        assert_eq!(status(&gone), STALE_CLIENTID);
        // In their own session the lock is not theirs either.
        let got = there.unlock(&theirs, &f, lock, all).await;
        assert_eq!(status(&got), BAD_STATEID);
        let got = there.more(&theirs, &f, lock, SHARED, (0, 1)).await;
        assert_eq!(status(&got), BAD_STATEID);
        assert_eq!(there.free(&theirs, &f, lock).await, BAD_STATEID);
        let got = there.lock(&theirs, &f, (open, "x"), ALONE, all).await;
        assert_eq!(status(&got), BAD_STATEID);
        assert_eq!(
            status(&there.test(&theirs, &f, "x", SHARED, all).await),
            DENIED
        );
    }
    assert!(there.is_there(&alice).await);
}

/// @lemma I-Acc3. To lock is to say that one reads or writes, and needs what that needs: D6.
#[tokio::test]
async fn a_lock_needs_the_right_to_what_it_is_for() {
    let there = there_with(vec![
        entry(Who::Every, Right::Pass, AppliesTo::ITSELF),
        entry(who("bob"), Right::Read, ALL_OF_IT),
        entry(who("dave"), Right::Write, ALL_OF_IT),
    ]);
    let f = there.file("f").await;
    // Whoever may lock is told that there is no such state.
    for (name, reads, writes) in [
        ("alice", BAD_STATEID, BAD_STATEID),
        ("bob", BAD_STATEID, ACCES),
        ("dave", STALE, BAD_STATEID),
        ("carol", STALE, STALE),
    ] {
        let client = there.client(&person(name), "host", 1).await;
        for (kind, want) in [(SHARED, reads), (ALONE, writes)] {
            let got = there.more(&client, &f, [0; 16], kind, (0, 1)).await;
            assert_eq!(status(&got), want, "{name} {kind}");
            let want = if want == BAD_STATEID { OK } else { want };
            let got = there.test(&client, &f, "x", kind, (0, 1)).await;
            assert_eq!(status(&got), want, "{name} {kind}");
        }
    }
}

/// @lemma I-Acc2, I-Acc3. An open file is no way around its rights: who loses them neither
/// reads nor writes by the stateid, the session and the layout that they have.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_file_is_no_way_around_its_rights() {
    let rights = [Right::Pass, Right::List, Right::Read, Right::Write];
    let list = rights.map(|right| entry(who("bob"), right, ALL_OF_IT));
    let there = there_with(list.into());
    there.gw.set_rights_records(Arc::new(records::Records));
    let f = there.file("f").await;
    let bob = there.client(&person("bob"), "host", 1).await;
    let open = there.open(&bob, &f).await;
    let reads = args(|w| {
        w.write_opaque_fixed(&open);
        w.write_u64(0);
        w.write_u32(1);
    });
    let writes = |what: &[u8]| {
        args(|w| {
            w.write_opaque_fixed(&open);
            w.write_u64(0);
            w.write_u32(2); // to the disk
            w.write_opaque(what);
        })
    };
    let told = async |layout: &[u8]| {
        [
            status(&there.on(&bob, &f, READ, reads.clone()).await),
            there.data_server(&bob.by, layout, &reads).await,
        ]
    };
    assert_eq!(status(&there.on(&bob, &f, WRITE, writes(b"his")).await), OK);
    let layout = there.layout(&bob.by, "f").await;
    assert_eq!(told(&layout).await, [OK, OK]);

    let alice = person("alice");
    let hers = there.nfs.asked_by(alice.clone());
    hers.setattr(&f, Some(0o600), None).await.unwrap();
    assert_eq!(told(&layout).await, [ACCES, ACCES]);
    let refused = there.on(&bob, &f, WRITE, writes(b"new")).await;
    assert_eq!(status(&refused), ACCES);
    // The layout still leads to the file, and Alice sees that he has not written.
    assert_eq!(there.data_server(&alice, &layout, &reads).await, OK);
    assert_eq!(hers.read(&f, 0, 3).await.unwrap().data, b"his");
}

/// To give a lock back asks for nothing.
#[tokio::test]
async fn a_lock_can_always_be_given_back() {
    let rights = [Right::Pass, Right::List, Right::Read];
    let list: Vec<_> = rights
        .map(|right| entry(Who::Every, right, ALL_OF_IT))
        .into();
    let kept = Kept::stored([list, vec![makes("alice")]].concat());
    let there = there_of(&kept);
    let f = there.file("f").await;
    let carol = there.client(&person("carol"), "host", 1).await;
    let open = there.open(&carol, &f).await;
    let lock = id(&there.lock(&carol, &f, (open, "x"), SHARED, (0, 1)).await);
    // Not even that Carol may pass is left.
    kept.set(Some((vec![makes("alice")], Source::Stored)));
    let more = there.more(&carol, &f, lock, SHARED, (1, 1)).await;
    assert_ne!(status(&more), OK);
    id(&there.unlock(&carol, &f, lock, (0, 1)).await);
}

#[tokio::test]
async fn what_is_no_lock_is_refused() {
    let there = there();
    let f = there.file("f").await;
    let a = there.client(&nobody(), "a", 1).await;
    let open = there.open(&a, &f).await;
    let owner = (open, "x");
    for range in [(3, 0), (9, TO_THE_END - 1)] {
        let got = there.lock(&a, &f, owner, SHARED, range).await;
        assert_eq!(status(&got), INVAL);
        let got = there.test(&a, &f, "x", SHARED, range).await;
        assert_eq!(status(&got), INVAL);
        let got = there.unlock(&a, &f, open, range).await;
        assert_eq!(status(&got), INVAL);
    }
    let root = there.nfs.handles.root_handle();
    let got = there.lock(&a, &root, owner, SHARED, (0, 1)).await;
    assert_eq!(status(&got), ISDIR);
    // The open is of another file.
    let g = there.file("g").await;
    let got = there.lock(&a, &g, owner, SHARED, (0, 1)).await;
    assert_eq!(status(&got), BAD_STATEID);
    let lock = id(&there.lock(&a, &f, owner, SHARED, (0, 1)).await);
    let got = there.more(&a, &g, lock, SHARED, (0, 1)).await;
    assert_eq!(status(&got), BAD_STATEID);
    let got = there.on(&a, &f, LOCK, vec![0, 0, 0, 1]).await;
    assert_eq!(status(&got), BADXDR);
    // Without a session nobody holds a lock.
    let alone = [
        (PUTFH, args(|w| w.write_opaque(&f))),
        (LOCK, with_lock(lock, SHARED, (0, 1), false)),
    ];
    let got = there.sent(&a.by, &alone).await;
    assert_eq!(status(&got[12..]), NOT_IN_SESSION);
}

/// The server knows nothing from before it started, and says so: the client opens its files
/// anew, and knows that its locks are lost.
#[tokio::test]
async fn nothing_from_before_a_restart_can_be_claimed() {
    let there = there();
    let f = there.file("f").await;
    let a = there.client(&nobody(), "a", 1).await;
    let got = there.on(&a, &f, OPEN, claims(1)).await;
    assert_eq!(status(&got), NO_GRACE);
    let reclaim = with_lock([7; 16], ALONE, (0, 1), true);
    let got = there.on(&a, &f, LOCK, reclaim).await;
    assert_eq!(status(&got), NO_GRACE);
}

/// Linux counts how often it opened a file, and opens it again while it holds a lock. The
/// open that it has is the one that it locked through, and must stay.
#[tokio::test]
async fn a_file_that_is_opened_again_is_one_open() {
    let there = there();
    let f = there.file("f").await;
    let a = there.client(&nobody(), "a", 1).await;
    let b = there.client(&nobody(), "b", 1).await;
    let first = there.open(&a, &f).await;
    assert_eq!(first[..4], [0, 0, 0, 1]);
    let lock = id(&there.lock(&a, &f, (first, "x"), ALONE, (0, 10)).await);
    let second = there.open(&a, &f).await;
    assert_eq!(
        (&second[4..], &second[..4]),
        (&first[4..], &[0, 0, 0, 2][..])
    );
    // Another program of the same machine has an open of its own, and so has another file.
    let other = there.on(&a, &f, OPEN, opens(4, b"another")).await;
    assert_ne!(id(&other)[4..], first[4..]);
    let g = there.file("g").await;
    assert_ne!(there.open(&a, &g).await[4..], first[4..]);

    // A CLOSE that was sent before the second OPEN was answered closes nothing.
    assert_eq!(there.close(&a, &f, first).await, OLD_STATEID);
    let got = there.test(&b, &f, "x", SHARED, (0, 1)).await;
    assert_eq!(status(&got), DENIED);
    // Through whichever version, and by the lock's own state.
    id(&there.lock(&a, &f, (first, "x"), ALONE, (0, 20)).await);
    id(&there.more(&a, &f, lock, ALONE, (0, 30)).await);
    assert_eq!(there.close(&a, &f, second).await, OK);
    let got = there.test(&b, &f, "x", SHARED, (0, 30)).await;
    assert_eq!(status(&got), OK);
    assert_eq!(there.close(&a, &f, second).await, BAD_STATEID);
    // Opened after that it is new.
    assert_eq!(there.open(&a, &f).await[..4], [0, 0, 0, 1]);
}

/// A program that read the file closes it while another one writes.
#[tokio::test]
async fn a_file_can_be_open_for_less() {
    let there = there();
    let f = there.file("f").await;
    let a = there.client(&nobody(), "a", 1).await;
    let b = there.client(&nobody(), "b", 1).await;
    let open = there.open(&a, &f).await;
    id(&there.lock(&a, &f, (open, "x"), ALONE, (0, 1)).await);
    let less = |open: Id| {
        args(|w| {
            w.write_opaque_fixed(&open);
            for word in [0, 2, 0] {
                w.write_u32(word);
            }
        })
    };
    let next = id(&there.on(&a, &f, OPEN_DOWNGRADE, less(open)).await);
    assert_eq!((&next[4..], &next[..4]), (&open[4..], &[0, 0, 0, 2][..]));
    let got = there.on(&a, &f, OPEN_DOWNGRADE, less(open)).await;
    assert_eq!(status(&got), OLD_STATEID);
    let got = there.on(&b, &f, OPEN_DOWNGRADE, less(next)).await;
    assert_eq!(status(&got), BAD_STATEID);
    let got = there.test(&b, &f, "x", SHARED, (0, 1)).await;
    assert_eq!(status(&got), DENIED);
    assert_eq!(there.close(&a, &f, next).await, OK);
}

/// Linux asks which of its states are there still, and forgets the others.
#[tokio::test]
async fn a_client_hears_which_state_it_has() {
    let there = there();
    let f = there.file("f").await;
    let a = there.client(&nobody(), "a", 1).await;
    let b = there.client(&nobody(), "b", 1).await;
    let open = there.open(&a, &f).await;
    let lock = id(&there.lock(&a, &f, (open, "x"), ALONE, (0, 1)).await);
    let ask = args(|w| {
        w.write_u32(3);
        for id in [open, lock, [7; 16]] {
            w.write_opaque_fixed(&id);
        }
    });
    let words = |words: &[u32]| {
        words
            .iter()
            .flat_map(|n| n.to_be_bytes())
            .collect::<Vec<_>>()
    };
    let got = there.on(&a, &f, TEST_STATEID, ask.clone()).await;
    assert_eq!(got, words(&[OK, 3, OK, OK, BAD_STATEID]));
    let got = there.on(&b, &f, TEST_STATEID, ask).await;
    assert_eq!(got, words(&[OK, 3, BAD_STATEID, BAD_STATEID, BAD_STATEID]));
    // More than are there.
    let got = there.on(&a, &f, TEST_STATEID, words(&[u32::MAX])).await;
    assert_eq!(status(&got), BADXDR);
}

/// Without this Linux refuses every `fcntl` lock itself.
#[tokio::test]
async fn an_open_says_that_locks_are_as_posix_has_them() {
    let there = there();
    let f = there.file("f").await;
    let a = there.client(&nobody(), "a", 1).await;
    let got = there.on(&a, &f, OPEN, claims(4)).await;
    // After the state: whether it was atomic, two numbers of the directory, the flags.
    let flags = 4 + 16 + 4 + 8 + 8;
    assert_eq!(got[flags..flags + 4], [0, 0, 0, 4]);
}

/// A client that had no answer sends its call again. What it asked for is not done twice:
/// here somebody else has locked the range in between.
#[tokio::test]
async fn a_call_is_done_once() {
    let there = there();
    let f = there.file("f").await;
    let a = there.client(&nobody(), "a", 1).await;
    let b = there.client(&nobody(), "b", 1).await;
    let (ours, theirs) = (there.open(&a, &f).await, there.open(&b, &f).await);
    let lock = id(&there.lock(&a, &f, (ours, "x"), ALONE, (0, 1)).await);
    let call = |number, slot, keep| (SEQUENCE, in_session(&a.session, number, slot, keep));
    let there_is = (PUTFH, args(|w| w.write_opaque(&f)));
    let give_back = (
        LOCKU,
        args(|w| {
            w.write_u32(ALONE);
            w.write_u32(0);
            w.write_opaque_fixed(&lock);
            w.write_u64(0);
            w.write_u64(1);
        }),
    );
    let asked = [call(1, 5, true), there_is.clone(), give_back.clone()];
    let first = there.sent(&a.by, &asked).await;
    assert_eq!(status(&first[4..]), OK);
    let again = id(&there.more(&a, &f, lock, ALONE, (0, 1)).await);
    assert_ne!(again, lock);
    assert_eq!(there.sent(&a.by, &asked).await, first);
    let got = there.lock(&b, &f, (theirs, "x"), ALONE, (0, 1)).await;
    assert_eq!(denied(&got), (0, 1, ALONE), "it is locked again");

    // The answer is kept if the client says so. It hears that it has to ask anew.
    let asked = [call(2, 5, false), there_is.clone()];
    assert_eq!(status(&there.sent(&a.by, &asked).await[4..]), OK);
    // SEQUENCE itself is right, and what it began is not done (RFC 8881 §2.10.6.1.3).
    let again = there.sent(&a.by, &asked).await;
    assert_eq!((status(&again), status(&again[4..])), (SEQUENCE, OK));
    assert_eq!(
        &again[again.len() - 8..],
        [PUTFH, UNCACHED].map(u32::to_be_bytes).concat()
    );
    let alone = [call(3, 5, false)];
    for _ in 0..2 {
        assert_eq!(status(&there.sent(&a.by, &alone).await[4..]), OK);
    }
    for (number, slot, want) in [
        (1, 5, MISORDERED),
        (5, 5, MISORDERED),
        (0, 6, MISORDERED),
        (2, 6, MISORDERED),
        (1, 8, BADSLOT),
        (4, 5, OK),
        (1, 7, OK),
    ] {
        let got = there.sent(&a.by, &[call(number, slot, true)]).await;
        assert_eq!(status(&got[4..]), want, "{number} in {slot}");
    }
    let late = [there_is, call(5, 5, true)];
    assert_eq!(status(&there.sent(&a.by, &late).await[12..]), SEQUENCE_POS);
}

/// A client may end its session in a call of that session, and one that asks for a session
/// again has the one that it asked for, so that it can go when it has ended that.
#[tokio::test]
async fn a_session_ends_in_its_own_call() {
    let there = there();
    let a = there.client(&nobody(), "a", 1).await;
    let again = there.create_session(&a.by, a.id).await;
    assert_eq!(again, Ok(a.session));
    let end = (DESTROY_SESSION, args(|w| w.write_opaque_fixed(&a.session)));
    let answer = there.sent(&a.by, &[(SEQUENCE, a.call()), end]).await;
    assert_eq!(status(&answer[44 + 4..]), OK);
    assert!(!there.is_there(&a).await);
    let goodbye = args(|w| w.write_u64(a.id));
    let answer = there.one(&a.by, DESTROY_CLIENTID, goodbye).await;
    assert_eq!(status(&answer), OK);
}

/// A name is kept, so it has an end (RFC 8881 §3.2: 1024 bytes).
#[tokio::test]
async fn a_name_has_an_end() {
    let there = there();
    let f = there.file("f").await;
    let named = |length| {
        args(|w| {
            w.write_opaque_fixed(&[1; 8]);
            w.write_opaque(&vec![b'n'; length]);
            for word in [0; 3] {
                w.write_u32(word);
            }
        })
    };
    let a = there.client(&nobody(), "a", 1).await;
    let open = there.open(&a, &f).await;
    for (length, want) in [(1024, OK), (1025, BADXDR)] {
        let name = "n".repeat(length);
        let got = there.one(&nobody(), EXCHANGE_ID, named(length)).await;
        assert_eq!(status(&got), want);
        let got = there.on(&a, &f, OPEN, opens(4, name.as_bytes())).await;
        assert_eq!(status(&got), want);
        let got = there.lock(&a, &f, (open, &name), SHARED, (0, 1)).await;
        assert_eq!(status(&got), want);
        let got = there.test(&a, &f, &name, SHARED, (0, 1)).await;
        assert_eq!(status(&got), want);
    }
}

/// An open belongs to a client, so without a session there is none.
#[tokio::test]
async fn a_file_is_opened_in_a_session() {
    let there = there();
    let f = there.file("f").await;
    let ops = [(PUTFH, args(|w| w.write_opaque(&f))), (OPEN, claims(4))];
    let got = there.sent(&nobody(), &ops).await;
    assert_eq!(status(&got[12..]), NOT_IN_SESSION);
}

/// Its number is confirmed by a session (RFC 8881 §18.35.4).
#[tokio::test]
async fn a_client_hears_whether_it_is_known() {
    const CONFIRMED: u32 = 0x8000_0000;
    let there = there();
    let asked = args(|w| {
        w.write_opaque_fixed(&[1; 8]);
        w.write_opaque(b"a");
        for word in [0; 3] {
            w.write_u32(word);
        }
    });
    let flags = |answer: Vec<u8>| status(&answer[4 + 8 + 4..]);
    let first = flags(there.one(&nobody(), EXCHANGE_ID, asked.clone()).await);
    assert_eq!(first & CONFIRMED, 0);
    there.client(&nobody(), "a", 1).await;
    let then = flags(there.one(&nobody(), EXCHANGE_ID, asked).await);
    assert_eq!(then, first | CONFIRMED);
}
