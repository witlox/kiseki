//! @lemma I-NG7. What a client asks over NFS leaves one record for each procedure of `NFSv3`,
//! for each operation in a COMPOUND of `NFSv4` and for each READ at a data server. It says
//! what it was about and how it ended, and never a name.
#![cfg(feature = "native")]
#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::sync::Arc;

#[path = "common/edge.rs"]
mod edge;
#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/limit.rs"]
mod limit;
#[path = "common/lists.rs"]
mod lists;
#[path = "common/nfs_door.rs"]
mod nfs_door;
#[path = "common/records.rs"]
mod records;
#[path = "common/session.rs"]
mod session;
#[path = "common/tls.rs"]
mod tls_client;

use edge::Records;
use kiseki_audit::operations::{Operation as Op, Outcome, Record, Surface};
use kiseki_common::ids::CompositionId;
use kiseki_common::rights::{Requester, Right, Source, Who};
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs3_server::handle_nfs3_first_message;
use kiseki_gateway::nfs4_server::SessionManager;
use kiseki_gateway::nfs_ops::{file_handle, FileHandle, NfsContext};
use kiseki_gateway::nfs_pass::NfsTls;
use kiseki_gateway::nfs_recording::NfsEdges;
use kiseki_gateway::nfs_server::{files, serve_files};
use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
use kiseki_gateway::pnfs::PnfsFhMacKey;
use kiseki_gateway::pnfs_ds_server::{default_now_ms, serve_ds_listener, DsContext};
use limit::Limit;
use lists::{entry, person, Cluster, Kept, ALL_OF_IT, NS, TENANT};
use Outcome::Done;

const OK: u32 = 0;
const NOENT: u32 = 2;
const ACCES: u32 = 13;
const DQUOT: u32 = 69;
const STALE: u32 = 70;
/// `NFS4ERR_DELAY` has the same number.
const JUKEBOX: u32 = 10_008;
const NOTSUPP: u32 = 10_004;

/// What this server has and does not record.
const ABOUT_NO_DATA: [u32; 20] = [
    10, 22, 24, 31, 32, // GETFH, PUTFH, PUTROOTFH, RESTOREFH, SAVEFH: which file is next
    14, 21, 45, 51, 55, // LOCKU, OPEN_DOWNGRADE, FREE_STATEID, LAYOUTRETURN, TEST_STATEID
    41, 42, 43, 44, 53, 57, 58, // of sessions
    47, 52, // GETDEVICEINFO, SECINFO_NO_NAME: the same for every file
    63, // IO_ADVISE, a hint that this server does nothing with
];

struct There {
    _cluster: Cluster,
    rights: Arc<Kept>,
    records: Records,
    gw: Arc<InMemoryGateway>,
    nfs: NfsContext<Arc<InMemoryGateway>>,
    limit: Arc<Limit>,
    sessions: SessionManager,
}

/// Reads are switched on.
fn there() -> There {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![lists::anybody_does_everything()]);
    let gw = Arc::new(cluster.live(&rights));
    gw.set_rights_records(Arc::new(records::Records));
    let records = Records::new();
    records.reads(true);
    let limit = Arc::new(Limit::on(NS));
    gw.set_control_read_index(Arc::clone(&limit) as _);
    let nfs = NfsContext::new(NfsGateway::new(Arc::clone(&gw)), person("alice"), NS);
    There {
        gw,
        limit,
        _cluster: cluster,
        rights,
        nfs: nfs.with_recording(Some(edges(&records))),
        records,
        sessions: SessionManager::new(),
    }
}

fn edges(records: &Records) -> NfsEdges {
    NfsEdges {
        v3: records.edge(Surface::Nfs3),
        v4: records.edge(Surface::Nfs4),
    }
}

/// What a record says of the call.
type Is = (Op, Outcome, u64);

fn says(record: &Record) -> Is {
    assert!(!format!("{record:?}").contains("secret"));
    (record.operation, record.outcome, record.bytes)
}

fn arguments(write: impl FnOnce(&mut XdrWriter)) -> Vec<u8> {
    let mut w = XdrWriter::new();
    write(&mut w);
    w.into_bytes()
}

fn write_words(w: &mut XdrWriter, words: &[u32]) {
    for word in words {
        w.write_u32(*word);
    }
}

/// `sattr3` with a mode, an owner and a size, and no times.
fn sattr3(w: &mut XdrWriter, mode: Option<u32>, uid: Option<u32>, size: Option<u64>) {
    write_sattr3(w, [mode, uid, None], size);
}

fn write_sattr3(w: &mut XdrWriter, mode_uid_gid: [Option<u32>; 3], size: Option<u64>) {
    for word in mode_uid_gid {
        w.write_bool(word.is_some());
        if let Some(word) = word {
            w.write_u32(word);
        }
    }
    w.write_bool(size.is_some());
    if let Some(size) = size {
        w.write_u64(size);
    }
    write_words(w, &[0; 2]);
}

/// `fattr4` with a size and a mode.
fn fattr4(w: &mut XdrWriter, size: Option<u64>, mode: Option<u32>) {
    w.write_u32(2);
    w.write_u32(u32::from(size.is_some()) << 4);
    w.write_u32(u32::from(mode.is_some()) << 1);
    let values = arguments(|w| {
        if let Some(size) = size {
            w.write_u64(size);
        }
        if let Some(mode) = mode {
            w.write_u32(mode);
        }
    });
    w.write_opaque(&values);
}

impl There {
    /// The status of a call of `NFSv3`.
    async fn v3(&self, procedure: u32, arguments: &[u8]) -> u32 {
        let call = tls_client::call(0, tls_client::NFS, 3, procedure, arguments);
        let header = RpcCallHeader::decode(&mut XdrReader::new(&call)).unwrap();
        let answer = handle_nfs3_first_message(&header, &call, &self.nfs).await;
        // It has none if there is no such procedure.
        answer
            .get(24..28)
            .map_or(OK, |status| u32::from_be_bytes(status.try_into().unwrap()))
    }

    /// The status of `operations` of `NFSv4`, which are so many.
    async fn v4(&self, count: u32, operations: &[u8]) -> u32 {
        let head = arguments(|w| write_words(w, &[0, 1, count]));
        let body = [head, operations.to_vec()].concat();
        let answer = session::in_session(&body, &self.nfs, &self.sessions).await;
        u32::from_be_bytes(answer[24..28].try_into().unwrap())
    }

    /// The same for one at `handle`.
    async fn at(&self, handle: &FileHandle, op: u32, arguments: &[u8]) -> u32 {
        let operations = self::arguments(|w| {
            w.write_u32(22); // PUTFH
            w.write_opaque(handle);
            w.write_u32(op);
        });
        self.v4(2, &[operations, arguments.to_vec()].concat()).await
    }

    /// Everybody has these rights to everything, and nobody has others.
    fn may(&self, rights: &[Right]) {
        let list = rights
            .iter()
            .map(|right| entry(Who::Anyone, *right, ALL_OF_IT));
        self.rights.set(Some((list.collect(), Source::Stored)));
    }

    /// Carol makes a file, which leaves no record.
    async fn of_carol(&self, name: &str) -> CompositionId {
        let carol = self.nfs.asked_by(person("carol"));
        let made = carol.write_named(name, b"content".to_vec()).await;
        made.unwrap().1.composition_id
    }

    /// The one record that was left since the last call.
    fn one(&self) -> Record {
        let mut records = self.records.take();
        assert_eq!(records.len(), 1, "{records:?}");
        let record = records.remove(0);
        assert_eq!(record.namespace, Some(NS), "{record:?}");
        assert_eq!(&*record.who.principal, "unauthenticated");
        assert!(record.who.identity.is_some());
        record
    }

    /// The handle of what is at `name`, and the object that it leads to.
    async fn named(&self, name: &str) -> (FileHandle, Option<CompositionId>) {
        // Not over the wire, so it has no record.
        let (handle, _) = self.nfs.lookup_by_name(name).await.unwrap().unwrap();
        let id = handle[16..].try_into().ok().map(uuid::Uuid::from_bytes);
        (handle, id.map(CompositionId))
    }
}

/// The numbers of what the server's code dispatches, from the table of `names`.
fn numbers(source: &str, names: &str) -> Vec<u32> {
    let table = source.split(names).nth(1).unwrap();
    let table = table.split("\n}").next().unwrap();
    let number = |line: &str| {
        let line = line.trim().strip_prefix("pub const ")?;
        line.split(" = ").nth(1)?.trim_end_matches(';').parse().ok()
    };
    table.lines().filter_map(number).collect()
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)] // Every procedure once.
async fn each_procedure_of_nfsv3_leaves_one_record() {
    let there = there();
    let root = there.nfs.handles.root_handle();
    let mut asked = BTreeSet::new();
    let in_root = |name: &str| {
        arguments(|w| {
            w.write_opaque(&root);
            w.write_string(name);
        })
    };
    let of = |handle: &FileHandle, more: &[u32]| {
        arguments(|w| {
            w.write_opaque(handle);
            write_words(w, more);
        })
    };
    let plain = |w: &mut XdrWriter| sattr3(w, None, None, None);

    // What makes something.
    let create = [in_root("secret-file"), arguments(|w| w.write_u32(0))].concat();
    let making: [(u32, Vec<u8>); 3] = [
        (8, [create, arguments(plain)].concat()),
        (9, [in_root("secret-dir"), arguments(plain)].concat()),
        (
            10,
            [
                in_root("secret-link"),
                arguments(plain),
                arguments(|w| w.write_string("secret-target")),
            ]
            .concat(),
        ),
    ];
    for (procedure, arguments) in making {
        asked.insert(procedure);
        assert_eq!(there.v3(procedure, &arguments).await, OK, "{procedure}");
        let record = there.one();
        assert_eq!(says(&record), (Op::Create, Done, 0), "{procedure}");
        assert_eq!(record.surface, Surface::Nfs3);
        assert!(record.object.is_some(), "{procedure}");
    }
    let (file, _) = there.named("secret-file").await;
    let (link, _) = there.named("secret-link").await;

    // What is about something that is there.
    let write = arguments(|w| {
        w.write_opaque(&file);
        w.write_u64(0);
        write_words(w, &[7, 0]); // UNSTABLE
        w.write_opaque(b"1234567");
    });
    let set = |mode, uid, size| {
        arguments(|w| {
            w.write_opaque(&file);
            sattr3(w, mode, uid, size);
            w.write_bool(false);
        })
    };
    let owned = there.nfs.getattr(&file).await.unwrap();
    let uid = owned.uid;
    let group = arguments(|w| {
        w.write_opaque(&file);
        write_sattr3(w, [None, None, Some(owned.gid)], None);
        w.write_bool(false);
    });
    let about: [(u32, Vec<u8>, Is); 15] = [
        (2, group, (Op::ChangeRights, Done, 0)),
        (1, of(&file, &[]), (Op::Look, Done, 0)),
        (3, in_root("secret-file"), (Op::Look, Done, 0)),
        (4, of(&file, &[0x3F]), (Op::Look, Done, 0)),
        (5, of(&link, &[]), (Op::Look, Done, 0)),
        (7, write, (Op::Write, Done, 7)),
        (21, of(&file, &[0, 0, 0]), (Op::Write, Done, 0)),
        (6, of(&file, &[0, 2, 3]), (Op::Read, Done, 3)),
        (16, of(&root, &[0, 0, 0, 0, 4096]), (Op::List, Done, 0)),
        (
            17,
            of(&root, &[0, 0, 0, 0, 4096, 4096]),
            (Op::List, Done, 0),
        ),
        (2, set(None, None, Some(3)), (Op::SetAttributes, Done, 0)),
        (2, set(Some(0o640), None, None), (Op::ChangeRights, Done, 0)),
        (
            2,
            set(Some(0o600), None, Some(2)),
            (Op::ChangeRights, Done, 0),
        ),
        (
            2,
            set(None, Some(uid + 1), None),
            // Owners have names here.
            (Op::ChangeRights, Outcome::Invalid, 0),
        ),
        (3, in_root("secret-none"), (Op::Look, Outcome::NotThere, 0)),
    ];
    for (procedure, arguments, is) in about {
        asked.insert(procedure);
        there.v3(procedure, &arguments).await;
        let record = there.one();
        assert_eq!(says(&record), is, "{procedure}");
        let object = !matches!(is.0, Op::List) && is.1 != Outcome::NotThere;
        assert_eq!(record.object.is_some(), object, "{procedure} {is:?}");
    }
    let to = [in_root("secret-file"), in_root("secret-moved")].concat();
    for (procedure, arguments, operation) in [
        (14, to, Op::Rename),
        (12, in_root("secret-moved"), Op::Delete),
        (13, in_root("secret-dir"), Op::Delete),
    ] {
        asked.insert(procedure);
        assert_eq!(there.v3(procedure, &arguments).await, OK, "{procedure}");
        let record = there.one();
        assert_eq!(says(&record), (operation, Done, 0));
        assert!(record.object.is_some(), "{procedure}");
    }

    // The others are about no data, or are not there.
    let all = numbers(include_str!("../src/nfs3_server.rs"), "mod proc {");
    assert_eq!(all.len(), 22);
    for procedure in all {
        if !asked.contains(&procedure) {
            there.v3(procedure, &of(&root, &[0; 8])).await;
            assert_eq!(there.records.take(), [], "{procedure}");
        }
    }
    let rest = [0, 11, 15, 18, 19, 20].map(|n| !asked.contains(&n));
    assert_eq!((asked.len(), rest), (16, [true; 6]));
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)] // Every operation once.
async fn each_operation_of_nfsv4_leaves_one_record() {
    let there = there();
    let root = there.nfs.handles.root_handle();
    let mut asked = BTreeSet::new();
    let name = |name: &str| arguments(|w| w.write_string(name));
    let words = |words: &[u32]| arguments(|w| write_words(w, words));
    let open = |make: bool, name: &str| {
        arguments(|w| {
            write_words(w, &[0, 3, 0, 0, 0]);
            w.write_opaque(b"owner");
            w.write_u32(u32::from(make));
            if make {
                w.write_u32(0); // UNCHECKED4
                fattr4(w, None, None);
            }
            w.write_u32(0); // CLAIM_NULL
            w.write_string(name);
        })
    };
    let made = |kind: u32, target: Option<&str>, name: &str| {
        arguments(|w| {
            w.write_u32(kind);
            if let Some(to) = target {
                w.write_string(to);
            }
            w.write_string(name);
            fattr4(w, None, None);
        })
    };

    for (op, arguments) in [
        (18, open(true, "secret-file")),
        (6, made(2, None, "secret-dir")),
        (6, made(5, Some("secret-target"), "secret-link")),
    ] {
        asked.insert(op);
        assert_eq!(there.at(&root, op, &arguments).await, OK, "{op}");
        let record = there.one();
        assert_eq!(says(&record), (Op::Create, Done, 0), "{op}");
        assert_eq!(record.surface, Surface::Nfs4);
        assert!(record.object.is_some(), "{op}");
    }
    let (file, _) = there.named("secret-file").await;
    let (link, _) = there.named("secret-link").await;
    let write = arguments(|w| {
        w.write_opaque_fixed(&[0; 16]);
        w.write_u64(0);
        w.write_u32(0); // UNSTABLE4
        w.write_opaque(b"1234567");
    });
    let set = |size, mode| {
        arguments(|w| {
            w.write_opaque_fixed(&[0; 16]);
            fattr4(w, size, mode);
        })
    };
    let read_dir = words(&[0, 0, 0, 0, 4096, 4096, 0]);
    let lock_test = [words(&[1, 0, 0, 0, 1, 0, 0]), name("owner")].concat();
    let layout = words(&[0, 4, 1, 0, 0, 0, 4096, 0, 0, 0, 0, 0, 0, 4096]);
    let about: [(&FileHandle, u32, Vec<u8>, Is); 17] = [
        (&file, 9, words(&[1, 1 << 4]), (Op::Look, Done, 0)),
        (&root, 15, name("secret-file"), (Op::Look, Done, 0)),
        (&file, 3, words(&[0x3F]), (Op::Look, Done, 0)),
        (&link, 27, vec![], (Op::Look, Done, 0)),
        (&root, 33, name("secret-file"), (Op::Look, Done, 0)),
        (&root, 18, open(false, "secret-file"), (Op::Look, Done, 0)),
        (&file, 38, write, (Op::Write, Done, 7)),
        (&file, 5, words(&[0, 0, 0]), (Op::Write, Done, 0)),
        (
            &file,
            25,
            words(&[0, 0, 0, 0, 0, 2, 3]),
            (Op::Read, Done, 3),
        ),
        (&root, 26, read_dir, (Op::List, Done, 0)),
        (&file, 13, lock_test, (Op::Look, Done, 0)),
        // The state that it names is nobody's.
        (
            &file,
            12,
            words(&[1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]),
            (Op::Look, Outcome::Invalid, 0),
        ),
        (&file, 50, layout, (Op::Look, Done, 0)),
        (&file, 34, set(Some(3), None), (Op::SetAttributes, Done, 0)),
        (
            &file,
            34,
            set(None, Some(0o640)),
            (Op::ChangeRights, Done, 0),
        ),
        (
            &file,
            34,
            set(Some(2), Some(0o600)),
            (Op::ChangeRights, Done, 0),
        ),
        (
            &root,
            15,
            name("secret-none"),
            (Op::Look, Outcome::NotThere, 0),
        ),
    ];
    for (handle, op, arguments, is) in about {
        asked.insert(op);
        let status = there.at(handle, op, &arguments).await;
        let records = there.records.take();
        let told: Vec<_> = records.iter().map(says).collect();
        assert_eq!(told, [is], "{op} {status}");
        assert_eq!(records[0].namespace, Some(NS), "{op}");
    }
    asked.insert(4);
    there.at(&file, 4, &words(&[0; 5])).await;
    assert_eq!(there.records.take()[0].operation, Op::Look);
    let rename = arguments(|w| {
        w.write_u32(22);
        w.write_opaque(&root);
        w.write_u32(32); // SAVEFH
        w.write_u32(29);
        w.write_string("secret-file");
        w.write_string("secret-moved");
    });
    asked.insert(29);
    assert_eq!(there.v4(3, &rename).await, OK);
    assert_eq!(says(&there.one()), (Op::Rename, Done, 0));
    for gone in ["secret-moved", "secret-dir"] {
        asked.insert(28);
        assert_eq!(there.at(&root, 28, &name(gone)).await, OK);
        let record = there.one();
        assert_eq!(says(&record), (Op::Delete, Done, 0));
        assert!(record.object.is_some());
    }

    let all = numbers(include_str!("../src/nfs4_server.rs"), "pub mod op {");
    let rest: Vec<_> = all.into_iter().filter(|op| !asked.contains(op)).collect();
    let mut have = BTreeSet::new();
    for op in &rest {
        let status = there.at(&root, *op, &words(&[0; 8])).await;
        assert_eq!(there.records.take(), [], "{op}");
        if status != NOTSUPP {
            have.insert(*op);
        }
    }
    // All others are answered with "not supported".
    assert_eq!(have, BTreeSet::from(ABOUT_NO_DATA));
}

/// Each operation of a COMPOUND has its own, as far as it came.
#[tokio::test(flavor = "multi_thread")]
async fn a_compound_leaves_a_record_for_each_operation() {
    let there = there();
    let operations = arguments(|w| {
        w.write_u32(24); // PUTROOTFH
        for name in ["secret-none", "secret-other"] {
            w.write_u32(9); // GETATTR
            write_words(w, &[1, 1 << 4]);
            w.write_u32(15); // LOOKUP
            w.write_string(name);
        }
    });
    assert_eq!(there.v4(5, &operations).await, NOENT);
    let records = there.records.take();
    let told: Vec<_> = records.iter().map(says).collect();
    let none = (Op::Look, Outcome::NotThere, 0);
    assert_eq!(told, [(Op::Look, Done, 0), none]);
}

/// Reads are switched off. Whoever may not know that a thing is there is told that it is not,
/// and the tenant's records say how it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_is_recorded_also_if_the_client_is_told_something_else() {
    let there = there();
    there.records.reads(false);
    for (name, rights, told) in [
        ("shown", vec![Right::List], ACCES),
        ("hidden", vec![], STALE),
    ] {
        let rights = [vec![Right::Pass, Right::Add], rights].concat();
        let list = rights
            .iter()
            .map(|right| entry(Who::Anyone, *right, ALL_OF_IT));
        there.rights.set(Some((list.collect(), Source::Stored)));
        // Somebody else's.
        let bob = there.nfs.asked_by(Requester::unidentified(TENANT));
        let (_, made) = bob.write_named(name, b"content".to_vec()).await.unwrap();
        let made = made.composition_id;
        let file = file_handle(made);
        let v3 = arguments(|w| {
            w.write_opaque(&file);
            write_words(w, &[0, 0, 4096]);
        });
        assert_eq!(there.v3(6, &v3).await, told, "{name}");
        let refused = (Op::Read, Outcome::NotPermitted, 0);
        let record = there.one();
        assert_eq!((says(&record), record.object), (refused, Some(made)));
        let v4 = arguments(|w| write_words(w, &[0; 7]));
        assert_eq!(there.at(&file, 25, &v4).await, told, "{name}");
        let record = there.one();
        assert_eq!((says(&record), record.object), (refused, Some(made)));
    }
}

/// `I-T2`, G63: what the quota refuses is counted, whichever step of a write it is.
#[tokio::test(flavor = "multi_thread")]
async fn what_the_quota_refuses_is_counted() {
    let there = there();
    let write = |file: &FileHandle, len: usize| {
        let count = u32::try_from(len).unwrap();
        arguments(|w| {
            w.write_opaque(file);
            w.write_u64(0);
            write_words(w, &[count, 0]); // UNSTABLE
            w.write_opaque(&vec![1; len]);
        })
    };
    let commit = |file: &FileHandle| {
        arguments(|w| {
            w.write_opaque(file);
            write_words(w, &[0, 0, 0]);
        })
    };
    let refused = |operation| {
        let record = there.one();
        assert_eq!(says(&record), (operation, Outcome::OverQuota, 1));
    };
    // Another server, which has buffers of its own.
    let elsewhere = NfsContext::new(NfsGateway::new(Arc::clone(&there.gw)), person("bob"), NS);
    there.limit.set(100);
    let made = elsewhere.write_named("secret-file", vec![1; 80]).await;
    let file = file_handle(made.unwrap().1.composition_id);
    assert_eq!(there.v3(7, &write(&file, 101)).await, DQUOT);
    refused(Op::Write);
    assert_eq!(there.v3(7, &write(&file, 80)).await, OK);
    assert_eq!(says(&there.one()), (Op::Write, Done, 80));
    assert_eq!(there.v3(7, &write(&file, 101)).await, DQUOT);
    refused(Op::Write);
    // Somebody else makes the file shorter, and takes the room.
    elsewhere.set_size(&file, 0).await.unwrap();
    let other = elsewhere.write_named("secret-other", vec![1; 80]).await;
    other.unwrap();
    assert_eq!(there.v3(21, &commit(&file)).await, DQUOT);
    refused(Op::Write);
}

const ALL_BUT_TO_CHANGE_THEM: [Right; 5] = [
    Right::Pass,
    Right::List,
    Right::Read,
    Right::Write,
    Right::Add,
];

/// `fattr4` with one attribute of the second word, or the ACL, and the owner after it.
fn owner_after(w: &mut XdrWriter, mode: Option<u32>, acl: bool, owner: &str) {
    write_words(w, &[2, u32::from(acl) << 12]);
    w.write_u32(u32::from(mode.is_some()) << 1 | 1 << 4);
    let values = arguments(|w| {
        if acl {
            write_words(w, &[1, 0, 0, 0x0012_0089]);
            w.write_string("EVERYONE@");
        }
        if let Some(mode) = mode {
            w.write_u32(mode);
        }
        w.write_string(owner);
    });
    w.write_opaque(&values);
}

/// Everybody has all rights but the one to change them. The client is told "not permitted" by
/// the number that also says that a mode is one that cannot be set.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_change_of_rights_is_recorded_as_a_refusal() {
    let there = there();
    there.records.reads(false);
    there.may(&ALL_BUT_TO_CHANGE_THEM);
    let made = there.of_carol("f").await;
    let file = file_handle(made);
    let v3 = |mode, size| {
        arguments(|w| {
            w.write_opaque(&file);
            sattr3(w, mode, None, size);
            w.write_bool(false);
        })
    };
    let v4 = |mode: Option<u32>, acl: bool, owner: Option<&str>| {
        arguments(|w| {
            w.write_opaque_fixed(&[0; 16]);
            match owner {
                Some(owner) => owner_after(w, mode, acl, owner),
                None => fattr4(w, None, mode),
            }
        })
    };
    let refused = (Op::ChangeRights, Outcome::NotPermitted, 0);
    assert_ne!(there.v3(2, &v3(Some(0o777), None)).await, OK);
    let record = there.one();
    assert_eq!((says(&record), record.object), (refused, Some(made)));
    let bob = "bob@https://idp";
    for arguments in [
        v4(Some(0o777), false, None),
        v4(None, false, Some(bob)),
        v4(None, true, Some(bob)),
    ] {
        assert_ne!(there.at(&file, 34, &arguments).await, OK);
        let record = there.one();
        assert_eq!((says(&record), record.object), (refused, Some(made)));
    }
}

/// A SETATTR sets one thing after another. If one of them fails, the record does not say that
/// nothing was done.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_took_effect_in_part_is_recorded_as_that() {
    let there = there();
    let in_part = (Op::ChangeRights, Outcome::InPart, 0);
    there.may(&ALL_BUT_TO_CHANGE_THEM);
    for (name, v4) in [("three", false), ("four", true)] {
        let file = file_handle(there.of_carol(name).await);
        let told = if v4 {
            let set = arguments(|w| {
                w.write_opaque_fixed(&[0; 16]);
                fattr4(w, Some(2), Some(0o777));
            });
            there.at(&file, 34, &set).await
        } else {
            let set = arguments(|w| {
                w.write_opaque(&file);
                sattr3(w, Some(0o777), None, Some(2));
                w.write_bool(false);
            });
            there.v3(2, &set).await
        };
        assert_ne!(told, OK, "{v4}");
        assert_eq!(says(&there.one()), in_part, "{v4}");
        assert_eq!(there.nfs.getattr(&file).await.unwrap().size, 2, "{v4}");
    }
    // The mode of alice's own file, and then an owner whom the provider never names so.
    let made = there.nfs.write_named("own", b"content".to_vec()).await;
    let file = file_handle(made.unwrap().1.composition_id);
    let set = arguments(|w| {
        w.write_opaque_fixed(&[0; 16]);
        owner_after(w, Some(0o600), false, "Bob@https://idp");
    });
    assert_ne!(there.at(&file, 34, &set).await, OK);
    assert_eq!(says(&there.one()), in_part);
}

/// The one that was renamed, and not the one that it took the name of.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_is_recorded_with_what_was_renamed() {
    let there = there();
    let mut made = vec![];
    for name in ["a", "b"] {
        let written = there.nfs.write_named(name, b"content".to_vec()).await;
        made.push(written.unwrap().1.composition_id);
    }
    let root = there.nfs.handles.root_handle();
    let rename = arguments(|w| {
        for name in ["a", "b"] {
            w.write_opaque(&root);
            w.write_string(name);
        }
    });
    assert_eq!(there.v3(14, &rename).await, OK);
    let record = there.one();
    assert_eq!(says(&record), (Op::Rename, Done, 0));
    assert_eq!(record.object, Some(made[0]));
}

/// It has no record, so it has no effect, whatever the rights are.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_must_be_recorded_first_and_cannot_be_is_not_carried_out() {
    let there = there();
    let write = there.nfs.write_named("k", b"content".to_vec()).await;
    write.unwrap();
    there.records.first(true);
    let root = there.nfs.handles.root_handle();
    let k = arguments(|w| {
        w.write_opaque(&root);
        w.write_string("k");
    });
    let (told, ()) = tokio::join!(there.v3(12, &k), there.records.nobody_records());
    assert_eq!(told, JUKEBOX);
    let k = arguments(|w| w.write_string("k"));
    let remove = there.at(&root, 28, &k);
    let (told, ()) = tokio::join!(remove, there.records.nobody_records());
    assert_eq!(told, JUKEBOX);
    assert!(there.nfs.lookup_by_name("k").await.unwrap().is_some());
}

/// `I-T2`: a READ at the data server counts as one at the metadata server does.
async fn there_are_too_many(
    door: &nfs_door::There,
    alice: &mut nfs_door::Stream,
    records: &Records,
) {
    // It counted what was read so far, and began a second then.
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    records.few(1, 0);
    assert_eq!(nfs_door::read(door, alice).await, OK);
    assert_eq!(nfs_door::read(door, alice).await, JUKEBOX);
    let told: Vec<_> = records.take().iter().map(|r| r.outcome).collect();
    assert_eq!(told, [Done, Outcome::OverQuota]);
}

/// The certificate or the pass, and the identity in the pass, sealed. The data server says
/// the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_says_what_the_client_showed() {
    let door = nfs_door::There::new().await;
    let records = Records::new();
    records.reads(true);
    let tls = NfsTls {
        config: Arc::clone(&door.authority.server),
        passes: Arc::clone(&door.passes) as _,
        gss: None,
    };
    let listen = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (nfs, data) = (listen(), listen());
    let at = (nfs.local_addr().unwrap(), data.local_addr().unwrap());
    let gateway = NfsGateway::new(Arc::clone(&door.gw));
    let all = files(gateway, TENANT, NS, vec![], None);
    let all = all.asked_by(Requester::unidentified(TENANT));
    let all = Arc::new(all.with_recording(Some(edges(&records))));
    tokio::spawn(serve_files(nfs, all, None, Some(tls.clone())));
    let ds = DsContext {
        tenant_id: TENANT,
        gateway: Arc::clone(&door.gw),
        mac_key: PnfsFhMacKey::from_bytes(nfs_door::MAC),
        stripe_size_bytes: 1 << 20,
        rt: tokio::runtime::Handle::current(),
        now_ms: Arc::new(default_now_ms),
        mds_layout_manager: None,
        recording: Some(records.edge(Surface::DataServer)),
    };
    tokio::spawn(serve_ds_listener(data, Arc::new(ds), None, Some(tls)));

    let of_the_tenant = door.authority.signed(&tls_client::of_the_tenant());
    let mut plain = nfs_door::connect(at.0, of_the_tenant.clone()).await;
    assert_eq!(nfs_door::create(&mut plain, "secret-1").await, ACCES);
    let mut alice = nfs_door::connect(at.0, door.pass_of("alice")).await;
    assert_eq!(nfs_door::create(&mut alice, "secret-2").await, OK);
    let mut plain = nfs_door::connect(at.1, of_the_tenant).await;
    assert_ne!(nfs_door::read(&door, &mut plain).await, OK);
    let mut alice = nfs_door::connect(at.1, door.pass_of("alice")).await;
    assert_eq!(nfs_door::read(&door, &mut alice).await, OK);
    let forged = nfs_door::read_call_by(&door, [9; 32]);
    let answer = nfs_door::asks(&mut alice, &forged).await;
    assert_ne!(answer[20..24], [0; 4]);

    let shared = records;
    let records = shared.take();
    let told: Vec<_> = records
        .iter()
        .map(|r| {
            (
                r.surface,
                says(r),
                &*r.who.principal,
                r.who.identity.is_some(),
            )
        })
        .collect();
    let certificate = format!("tenant:{}", TENANT.0);
    let content = records[3].bytes;
    assert!(content > 0);
    let not = Outcome::NotPermitted;
    assert_eq!(
        told,
        [
            (Surface::Nfs3, (Op::Create, not, 0), &*certificate, false),
            (Surface::Nfs3, (Op::Create, Done, 0), "nfs-pass", true),
            (
                Surface::DataServer,
                (Op::Read, not, 0),
                &*certificate,
                false
            ),
            (
                Surface::DataServer,
                (Op::Read, Done, content),
                "nfs-pass",
                true
            ),
            // The handle is not one that the metadata server gave.
            (Surface::DataServer, (Op::Read, not, 0), "nfs-pass", true),
        ]
    );
    assert_eq!(records[3].object, Some(door.file));
    there_are_too_many(&door, &mut alice, &shared).await;
    let sealed = records[1].who.identity.as_deref().unwrap();
    assert!(!sealed.contains("alice"));
}

/// `I-T2`: what is too much for this second is not carried out, and the client is told to ask
/// later. In a COMPOUND each operation counts, but for a look at what the one before it made.
#[tokio::test(flavor = "multi_thread")]
async fn too_many_in_a_second_are_told_to_ask_later() {
    let there = there();
    let root = there.nfs.handles.root_handle();
    there.of_carol("secret-1").await;
    let (file, _) = there.named("secret-1").await;
    let getattr3 = arguments(|w| w.write_opaque(&root));
    there.records.few(1, 1);
    assert_eq!(there.v3(1, &getattr3).await, OK);
    assert_eq!(there.v3(1, &getattr3).await, JUKEBOX);
    let told: Vec<_> = there.records.take().iter().map(says).collect();
    let refused = |of| (of, Outcome::OverQuota, 1);
    assert_eq!(told, [(Op::Look, Done, 0), refused(Op::Look)]);

    // PUTFH, a GETATTR of the size, and three READs.
    let many = arguments(|w| {
        w.write_u32(22);
        w.write_opaque(&file);
        write_words(w, &[9, 1, 1 << 4]);
        for _ in 0..3 {
            write_words(w, &[25, 0, 0, 0, 0, 0, 0, 7]);
        }
    });
    // It was asked a moment ago, and maybe in this second.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(there.v4(5, &many).await, JUKEBOX);
    let told: Vec<_> = there.records.take().iter().map(says).collect();
    let read = (Op::Read, Done, 7);
    assert_eq!(told, [(Op::Look, Done, 0), read, refused(Op::Read)]);
    // A client can read again, so a GETATTR behind a READ is a request like others.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let look = [9, 1, 1 << 4];
    let read_and_look = arguments(|w| {
        w.write_u32(22);
        w.write_opaque(&file);
        write_words(w, &[25, 0, 0, 0, 0, 0, 0, 7]);
        write_words(w, &look);
        write_words(w, &look);
    });
    assert_eq!(there.v4(4, &read_and_look).await, JUKEBOX);
    // Behind a removal it is not, and the next removal is.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    there.of_carol("secret-2").await;
    there.records.take();
    let remove = |name: &str| {
        arguments(|w| {
            w.write_u32(22);
            w.write_opaque(&root);
            w.write_u32(28);
            w.write_string(name);
            write_words(w, &look);
        })
    };
    let (first, second) = (remove("secret-1"), remove("secret-2"));
    assert_eq!(there.v4(3, &first).await, OK);
    assert_eq!(there.v4(3, &second).await, JUKEBOX);
    let told: Vec<_> = there.records.take().iter().map(says).collect();
    let done = [(Op::Delete, Done, 0), (Op::Look, Done, 0)];
    assert_eq!(told, [done[0], done[1], refused(Op::Delete)]);
    there.records.few(0, 0);
    assert_eq!(there.v4(3, &second).await, OK);
}
