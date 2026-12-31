//! NFSv4.2 COMPOUND server (RFC 7862).
//!
//! Handles NFSv4.2 COMPOUND requests — each RPC contains a sequence
//! of operations processed in order. Session and lease management
//! for stateful file access.
//!
//! Program: 100003, Version: 4 (minor version 2).

// NFSv4 ops use match on Result for status tracking — clearer than if-let chains.
#![allow(clippy::single_match_else)]
// COMPOUND op handlers + helpers all share an `async fn` shape so
// `process_op` / `process_compound` can `.await` them uniformly.
// Handlers that don't currently need to await (PUTROOTFH, GETFH,
// etc.) stay async to preserve dispatch uniformity and to leave
// room for future gateway-side `.await`s.
#![allow(clippy::unused_async)]

use std::io;

use crate::nfs4_acl::{self, Ace, Unfit};
use crate::nfs4_state::{digest, Begun, By, Call, Locker, NoLock, SessionId, Turn, User};
pub use crate::nfs4_state::{SessionManager, StateId};
use crate::nfs4_state::{LEASE, MAX_KEPT, SLOTS};
use crate::nfs_lock::Range;
use crate::nfs_ops::{AclRefused, CreateHow, FileHandle, HandleKind, NfsContext, Place};
use crate::nfs_recording::{operation4, recorded, Compound};
use crate::nfs_xdr::{encode_reply_accepted, RpcCallHeader, XdrReader, XdrWriter};
use crate::ops::{GatewayOps, NewRights};
use crate::recording::moved;
use kiseki_common::ids::CompositionId;
use kiseki_common::locks::LockOrDie;
use kiseki_common::rights::{Groups, Identity, Who};

/// NFSv4 program/version constants.
pub(crate) const NFS4_PROGRAM: u32 = 100003;
/// RFC 8881 §20 — NFSv4 callback program. Linux 6.x clients send
/// CB_NULL on this program (version 1, procedure 0) over the SAME
/// TCP socket as the forward NFS channel to verify the back-channel
/// framing decode. kiseki accepts CB_NULL with ACCEPT_OK (empty body)
/// — it doesn't actually dispatch CB_COMPOUND, but it must not
/// reject the framing or the kernel marks the back channel broken
/// and the mount fails with "Operation not supported" (Phase 15
/// e2e blocker, 2026-04-27).
pub(crate) const NFS4_CB_PROGRAM: u32 = 400122;
const NFS4_VERSION: u32 = 4;

/// NFSv4 operation codes (RFC 7530 + RFC 7862).
#[allow(dead_code)]
pub mod op {
    pub const ACCESS: u32 = 3;
    pub const CLOSE: u32 = 4;
    pub const COMMIT: u32 = 5;
    pub const CREATE: u32 = 6;
    pub const GETATTR: u32 = 9;
    pub const GETFH: u32 = 10;
    pub const LINK: u32 = 11;
    pub const LOCK: u32 = 12;
    pub const LOCKT: u32 = 13;
    pub const LOCKU: u32 = 14;
    pub const LOOKUP: u32 = 15;
    pub const OPEN: u32 = 18;
    pub const PUTFH: u32 = 22;
    pub const PUTROOTFH: u32 = 24;
    pub const READ: u32 = 25;
    pub const READDIR: u32 = 26;
    pub const READLINK: u32 = 27;
    pub const REMOVE: u32 = 28;
    pub const RENAME: u32 = 29;
    pub const RESTOREFH: u32 = 31;
    pub const SAVEFH: u32 = 32;
    pub const SETATTR: u32 = 34;
    pub const WRITE: u32 = 38;
    pub const EXCHANGE_ID: u32 = 42;
    pub const CREATE_SESSION: u32 = 43;
    pub const DESTROY_SESSION: u32 = 44;
    pub const RECLAIM_COMPLETE: u32 = 58;
    pub const LAYOUTGET: u32 = 50;
    pub const LAYOUTRETURN: u32 = 51;
    pub const GETDEVICEINFO: u32 = 47;
    pub const SEQUENCE: u32 = 53;
    pub const IO_ADVISE: u32 = 63;
    // RFC 8881 v4.1 ops the kernel mount.nfs4 sequence requires:
    // BIND_CONN_TO_SESSION + SECINFO_NO_NAME + DESTROY_CLIENTID.
    // Without these, OP_ILLEGAL aborts the kernel's session bring-up
    // (Phase 15 e2e blocker, surfaced 2026-04-27).
    pub const BIND_CONN_TO_SESSION: u32 = 41;
    pub const SECINFO: u32 = 33;
    pub const SECINFO_NO_NAME: u32 = 52;
    /// The client needs an owner of locks no more. Linux says so when a file is closed.
    pub const FREE_STATEID: u32 = 45;
    pub const DESTROY_CLIENTID: u32 = 57;
    /// Which of its states the server still has. Linux asks after a new session.
    pub const TEST_STATEID: u32 = 55;
    /// One of the ways in which the client had the file open is closed.
    pub const OPEN_DOWNGRADE: u32 = 21;
    // RFC 7862 v4.2 ops kiseki recognizes (mostly stubs that emit
    // typed errors; the wire surface area must reach a per-op handler
    // so the dispatcher can return spec-aligned status codes per
    // §15.5 instead of catch-all NFS4ERR_NOTSUPP / OP_ILLEGAL).
    pub const ALLOCATE: u32 = 59;
    pub const COPY: u32 = 60;
    pub const DEALLOCATE: u32 = 62;
    pub const LAYOUTERROR: u32 = 64;
    pub const READ_PLUS: u32 = 68;
    pub const SEEK: u32 = 69;
}

/// NFSv4 status codes.
pub mod nfs4_status {
    pub const NFS4_OK: u32 = 0;
    pub const NFS4ERR_NOENT: u32 = 2;
    pub const NFS4ERR_IO: u32 = 5;
    pub const NFS4ERR_EXIST: u32 = 17;
    pub const NFS4ERR_XDEV: u32 = 18;
    /// RFC 8881 §15.1.1.6: an error with no more specific status.
    pub const NFS4ERR_SERVERFAULT: u32 = 10006;
    /// RFC 8881 §15.1.1.3: the server cannot answer now; retry later.
    /// I-V3 answers it when a POSIX read floor is not yet reached.
    pub const NFS4ERR_DELAY: u32 = 10008;
    pub const NFS4ERR_SYMLINK: u32 = 10029;
    pub const NFS4ERR_NOTDIR: u32 = 20;
    pub const NFS4ERR_ISDIR: u32 = 21;
    pub const NFS4ERR_PERM: u32 = 1;
    pub const NFS4ERR_INVAL: u32 = 22;
    pub const NFS4ERR_ATTRNOTSUPP: u32 = 10032;
    pub const NFS4ERR_BADOWNER: u32 = 10039;
    pub const NFS4ERR_FBIG: u32 = 27;
    pub const NFS4ERR_NOSPC: u32 = 28;
    pub const NFS4ERR_DQUOT: u32 = 69;
    pub const NFS4ERR_ACCESS: u32 = 13;
    pub const NFS4ERR_ROFS: u32 = 30;
    pub const NFS4ERR_NAMETOOLONG: u32 = 63;
    pub const NFS4ERR_NOTEMPTY: u32 = 66;
    pub const NFS4ERR_STALE: u32 = 70;
    pub const NFS4ERR_NOTSUPP: u32 = 10004;
    pub const NFS4ERR_BADHANDLE: u32 = 10001;
    pub const NFS4ERR_STALE_CLIENTID: u32 = 10012;
    pub const NFS4ERR_BADSESSION: u32 = 10052;
    pub const NFS4ERR_BADSLOT: u32 = 10053;
    pub const NFS4ERR_CONN_NOT_BOUND_TO_SESSION: u32 = 10055;
    pub const NFS4ERR_SEQ_MISORDERED: u32 = 10063;
    pub const NFS4ERR_SEQ_FALSE_RETRY: u32 = 10076;
    pub const NFS4ERR_SEQUENCE_POS: u32 = 10064;
    pub const NFS4ERR_RETRY_UNCACHED_REP: u32 = 10068;
    pub const NFS4ERR_EXPIRED: u32 = 10011;
    pub const NFS4ERR_OLD_STATEID: u32 = 10024;
    pub const NFS4ERR_BAD_STATEID: u32 = 10025;
    pub const NFS4ERR_DENIED: u32 = 10010;
    pub const NFS4ERR_NO_GRACE: u32 = 10033;
    pub const NFS4ERR_LOCKS_HELD: u32 = 10037;
    pub const NFS4ERR_OP_NOT_IN_SESSION: u32 = 10071;
    pub const NFS4ERR_CLIENTID_BUSY: u32 = 10074;
    pub const NFS4ERR_NOFILEHANDLE: u32 = 10020;
    pub const NFS4ERR_MINOR_VERS_MISMATCH: u32 = 10021;
    pub const NFS4ERR_BADXDR: u32 = 10036;
    pub const NFS4ERR_OP_ILLEGAL: u32 = 10044;
    pub const NFS4ERR_BADIOMODE: u32 = 10049;
    pub const NFS4ERR_LAYOUTUNAVAILABLE: u32 = 10059;
    pub const NFS4ERR_UNION_NOTSUPP: u32 = 10090;
}

/// Per-connection NFSv4 COMPOUND state.
struct CompoundState {
    current_fh: Option<FileHandle>,
    saved_fh: Option<FileHandle>,
    current_stateid: Option<StateId>,
    /// What this COMPOUND has made or changed. Who did is shown it, whatever else they may
    /// see (ADR-059 D6), and the GETATTR after the change is how a client asks.
    changed: Option<FileHandle>,
    /// Who asks in a session of whom, as SEQUENCE said.
    client: Option<User>,
}

/// Process a single already-decoded NFSv4 COMPOUND and return the reply bytes.
pub async fn handle_nfs4_first_compound<G: GatewayOps>(
    header: &RpcCallHeader,
    raw_msg: &[u8],
    ctx: &NfsContext<G>,
    sessions: &SessionManager,
) -> Vec<u8> {
    // RFC 7530 §15.1: NFSv4 only defines two procedures — NULL (0)
    // and COMPOUND (1). Linux `mount.nfs4` pings with NULL before
    // any COMPOUND; if we don't reply with an empty ACCEPT_OK the
    // client gives up with EIO at the mount syscall.
    //
    // Also accept the back-channel CB_NULL (program=400122,
    // procedure=0). See the longer comment in
    // handle_nfs4_connection.
    if header.procedure == 0 {
        let mut w = XdrWriter::new();
        encode_reply_accepted(&mut w, header.xid, 0); // SUCCESS, no body
        return w.into_bytes();
    }
    if header.procedure != 1 {
        let mut w = XdrWriter::new();
        encode_reply_accepted(&mut w, header.xid, 3); // PROC_UNAVAIL
        return w.into_bytes();
    }
    let mut reader = XdrReader::new(raw_msg);
    // Skip past the RPC header (already decoded by caller).
    let _ = RpcCallHeader::decode(&mut reader);
    dispatch_compound(header, &mut reader, ctx, sessions).await
}

/// The answer to a COMPOUND that this node cannot judge now: nothing of it was done, and the
/// client sends it again. Its slot has not seen it.
pub(crate) fn later(header: &RpcCallHeader, message: &[u8]) -> Vec<u8> {
    let mut reader = XdrReader::new(message);
    let _ = RpcCallHeader::decode(&mut reader);
    let _tag = reader.read_opaque();
    let _minor_version = reader.read_u32();
    let first = reader
        .read_u32()
        .is_ok_and(|ops| ops > 0)
        .then(|| reader.read_u32());
    let first = first.and_then(Result::ok);
    let results = first.map(|op| refused(op, nfs4_status::NFS4ERR_DELAY).1);
    compound_answer(header, nfs4_status::NFS4ERR_DELAY, results.as_slice(), None)
}

/// The status of an operation on a name: only a gateway that says there
/// is nothing is "no such file" (I-V3, I-L7).
fn absent_or_retry(e: &crate::error::GatewayError) -> u32 {
    use crate::error::GatewayError as E;
    match e {
        E::NotFound(_) | E::NamespaceNotFound(_) | E::ProtocolError(_) | E::InvalidArgument(_) => {
            nfs4_status::NFS4ERR_NOENT
        }
        E::AlreadyExists(_) => nfs4_status::NFS4ERR_EXIST,
        E::CrossShardRename => nfs4_status::NFS4ERR_XDEV,
        E::NotADirectory => nfs4_status::NFS4ERR_NOTDIR,
        E::DirectoryNotEmpty => nfs4_status::NFS4ERR_NOTEMPTY,
        E::NameTooLong => nfs4_status::NFS4ERR_NAMETOOLONG,
        E::RightsListFull => nfs4_status::NFS4ERR_NOSPC,
        E::QuotaExceeded => nfs4_status::NFS4ERR_DQUOT,
        E::AccessDenied => nfs4_status::NFS4ERR_ACCESS,
        E::OperationNotSupported(_) => nfs4_status::NFS4ERR_NOTSUPP,
        _ => io_or_retry(e),
    }
}

/// The path of `name` in the directory `dir`, or the status that says why
/// there is none.
async fn path_in<G: GatewayOps>(
    ctx: &NfsContext<G>,
    dir: Option<FileHandle>,
    name: &str,
) -> Result<Place, u32> {
    let dir = dir.ok_or(nfs4_status::NFS4ERR_NOFILEHANDLE)?;
    let path = ctx.path_in(&dir, name).await;
    path.map_err(|e| path_failure(&e))
}

/// The status of a directory and a name in it that lead nowhere.
fn path_failure(e: &crate::error::GatewayError) -> u32 {
    match e {
        crate::error::GatewayError::NotFound(_) => nfs4_status::NFS4ERR_STALE,
        crate::error::GatewayError::InvalidArgument(_) => nfs4_status::NFS4ERR_INVAL,
        e => absent_or_retry(e),
    }
}

/// The result of an op that is only its status.
fn failed(mut w: XdrWriter, status: u32) -> (u32, Vec<u8>) {
    w.write_u32(status);
    (status, w.into_bytes())
}

/// The status of a question about an open file that failed: the file may be
/// gone.
fn open_failure(e: &crate::error::GatewayError) -> u32 {
    match e {
        crate::error::GatewayError::NotFound(_) => nfs4_status::NFS4ERR_STALE,
        e => absent_or_retry(e),
    }
}

/// The status of a READ that failed.
fn read_failure(e: &crate::error::GatewayError) -> u32 {
    match e {
        crate::error::GatewayError::NotFound(_) => nfs4_status::NFS4ERR_STALE,
        crate::error::GatewayError::AccessDenied => nfs4_status::NFS4ERR_ACCESS,
        e => io_or_retry(e),
    }
}

/// The status of a change of a file that failed.
fn write_failure(e: &crate::error::GatewayError) -> u32 {
    use crate::error::GatewayError as E;
    match e {
        E::FileTooLarge => nfs4_status::NFS4ERR_FBIG,
        E::NotFound(_) => nfs4_status::NFS4ERR_STALE,
        E::InvalidArgument(_) => nfs4_status::NFS4ERR_INVAL,
        E::AlreadyExists(_) => nfs4_status::NFS4ERR_EXIST,
        E::QuotaExceeded => nfs4_status::NFS4ERR_DQUOT,
        E::InsufficientStorage(_) | E::RightsListFull => nfs4_status::NFS4ERR_NOSPC,
        E::ReadOnlyNamespace => nfs4_status::NFS4ERR_ROFS,
        E::NotADirectory => nfs4_status::NFS4ERR_NOTDIR,
        E::NameTooLong => nfs4_status::NFS4ERR_NAMETOOLONG,
        E::AccessDenied => nfs4_status::NFS4ERR_ACCESS,
        E::OperationNotSupported(_) => nfs4_status::NFS4ERR_NOTSUPP,
        _ => io_or_retry(e),
    }
}

/// [`write_failure`] for a change of `fh`, which may be no file.
fn failure_on<G: GatewayOps>(
    ctx: &NfsContext<G>,
    fh: &FileHandle,
    e: &crate::error::GatewayError,
) -> u32 {
    use crate::error::GatewayError as E;
    // These say something else than that it is no file.
    let otherwise = matches!(
        e,
        E::NotFound(_) | E::AccessDenied | E::ServiceUnavailable(_)
    );
    if ctx.handles.is_directory(fh) && !otherwise {
        return nfs4_status::NFS4ERR_ISDIR;
    }
    write_failure(e)
}

/// A `bitmap4`. There is nothing beyond the third word, however many the client says.
fn read_bitmap(reader: &mut XdrReader<'_>) -> [u32; 3] {
    let mut bitmap = [0; 3];
    for word in 0..reader.read_u32().unwrap_or(0) {
        let Ok(bits) = reader.read_u32() else {
            break;
        };
        if let Some(word) = bitmap.get_mut(word as usize) {
            *word = bits;
        }
    }
    bitmap
}

/// `fattr4`: what a client can set. The times are dropped.
#[derive(Default)]
struct Asked {
    size: Option<u64>,
    acl: Option<Vec<Ace>>,
    mode: Option<u32>,
    owner: Option<String>,
    group: Option<String>,
}

/// Its values follow each other in the order of their numbers. After one that this server
/// does not know nobody could tell where the next begins.
fn read_fattr4(reader: &mut XdrReader<'_>) -> Result<Asked, u32> {
    const BAD: u32 = nfs4_status::NFS4ERR_BADXDR;
    let words = reader.read_u32().map_err(|_| BAD)?;
    let mut set = [0; 3];
    for word in 0..words {
        let bits = reader.read_u32().map_err(|_| BAD)?;
        match set.get_mut(word as usize) {
            Some(set) => *set = bits,
            None if bits == 0 => {}
            None => return Err(nfs4_status::NFS4ERR_ATTRNOTSUPP),
        }
    }
    let values = reader.read_opaque().map_err(|_| BAD)?;
    let mut values = XdrReader::new(&values);
    let mut asked = Asked::default();
    let numbers = (0u32..).zip(set);
    let numbers = numbers.flat_map(|(word, bits)| {
        let set = (0..32).filter(move |bit| bits & 1 << bit != 0);
        set.map(move |bit| word * 32 + bit)
    });
    for number in numbers {
        read_attribute(number, &mut values, &mut asked)?.map_err(|_| BAD)?;
    }
    Ok(asked)
}

fn read_attribute(
    number: u32,
    values: &mut XdrReader<'_>,
    asked: &mut Asked,
) -> Result<std::io::Result<()>, u32> {
    const MODE: u32 = 32 + fattr4::MODE_W1;
    const OWNER: u32 = 32 + fattr4::OWNER_W1;
    const GROUP: u32 = 32 + fattr4::OWNER_GROUP_W1;
    let read = match number {
        fattr4::SIZE => values.read_u64().map(|size| asked.size = Some(size)),
        fattr4::ACL => read_acl(values).map(|acl| asked.acl = Some(acl)),
        MODE => values.read_u32().map(|mode| asked.mode = Some(mode)),
        OWNER => values.read_string().map(|owner| asked.owner = Some(owner)),
        GROUP => values.read_string().map(|group| asked.group = Some(group)),
        // `settime4`: 1 if a time follows, else it is the server's.
        fattr4::TIME_ACCESS_SET | fattr4::TIME_MODIFY_SET => values.read_u32().and_then(|how| {
            if how == 1 {
                values.read_opaque_fixed(12)?;
            }
            Ok(())
        }),
        _ => return Err(nfs4_status::NFS4ERR_ATTRNOTSUPP),
    };
    Ok(read)
}

fn read_acl(values: &mut XdrReader<'_>) -> std::io::Result<Vec<Ace>> {
    let count = values.read_u32()?;
    let ace = |_| {
        Ok(Ace {
            kind: values.read_u32()?,
            flags: values.read_u32()?,
            mask: values.read_u32()?,
            who: values.read_string()?,
        })
    };
    // Reading ends with the first that is not there, however many it says.
    (0..count).map(ace).collect()
}

/// What something is made with: a size and a mode. Whose it is, is who makes it, and its
/// list is what it inherits.
fn read_making(reader: &mut XdrReader<'_>) -> Result<Asked, u32> {
    let asked = read_fattr4(reader)?;
    if asked.acl.is_some() || asked.owner.is_some() || asked.group.is_some() {
        return Err(nfs4_status::NFS4ERR_ATTRNOTSUPP);
    }
    Ok(asked)
}

/// The status of a change of attributes that failed. A mode that cannot be set is as one
/// that only the owner could set: every program knows that answer.
fn attributes_failure(e: &crate::error::GatewayError) -> u32 {
    use crate::error::GatewayError as E;
    match e {
        E::OperationNotSupported(_) | E::AccessDenied => nfs4_status::NFS4ERR_PERM,
        e => write_failure(e),
    }
}

fn acl_failure(e: &AclRefused) -> u32 {
    match e {
        AclRefused::Unfit(Unfit::NotKept) => nfs4_status::NFS4ERR_ATTRNOTSUPP,
        AclRefused::Unfit(Unfit::BadOwner) => nfs4_status::NFS4ERR_BADOWNER,
        AclRefused::Unfit(Unfit::Invalid) => nfs4_status::NFS4ERR_INVAL,
        AclRefused::By(e) => attributes_failure(e),
    }
}

/// The owner or the group as a client sees it.
fn shown_as(whom: Option<&Who>, names: bool) -> String {
    match whom {
        None => NOT_NAMED.to_owned(),
        Some(whom) if names => nfs4_acl::name_of(whom),
        Some(_) => SOMEBODY.to_owned(),
    }
}

/// Its owner and its group.
fn whose(attrs: &crate::nfs_ops::NfsAttrs) -> (String, String) {
    let view = attrs.view.as_ref();
    let names = view.is_some_and(|view| view.names);
    let owner = view.and_then(|view| view.owner.as_ref());
    let group = view.and_then(|view| view.group.as_ref());
    (shown_as(owner, names), shown_as(group, names))
}

/// Of what the rights list names nobody.
const NOT_NAMED: &str = "root@kiseki.local";
/// Somebody, to whoever may not know who.
const SOMEBODY: &str = "nobody@kiseki.local";

/// The status of an operation that failed: retriable or not.
fn io_or_retry(e: &crate::error::GatewayError) -> u32 {
    if matches!(e, crate::error::GatewayError::ServiceUnavailable(_)) {
        nfs4_status::NFS4ERR_DELAY
    } else {
        nfs4_status::NFS4ERR_IO
    }
}

/// I-V3: whether `op_code` reads or mutates file state, so the COMPOUND
/// must meet the POSIX read floor before it runs. Session, client-id and
/// filehandle plumbing does not.
const fn needs_posix_read_floor(op_code: u32) -> bool {
    !matches!(
        op_code,
        op::EXCHANGE_ID
            | op::CREATE_SESSION
            | op::DESTROY_SESSION
            | op::DESTROY_CLIENTID
            | op::BIND_CONN_TO_SESSION
            | op::SEQUENCE
            | op::RECLAIM_COMPLETE
            | op::SECINFO_NO_NAME
            | op::PUTFH
            | op::PUTROOTFH
            | op::SAVEFH
            | op::RESTOREFH
            | op::GETFH
            | op::CLOSE
            | op::OPEN_DOWNGRADE
            // To give a lock back must not wait for the log: somebody waits for it.
            | op::LOCKU
            | op::FREE_STATEID
            | op::TEST_STATEID
            | op::LAYOUTRETURN
    )
}

/// `op_code` is over with `status` before it was looked at.
fn refused_early(op_code: u32, status: u32) -> (u32, Vec<u8>) {
    let (status, mut result) = refused(op_code, status);
    // SETATTR4res is a struct: its `attrsset` bitmap follows the status even on error (RFC
    // 8881 §18.30). Every other result of an op that comes here is void on error.
    if op_code == op::SETATTR {
        result.extend([0; 4]);
    }
    (status, result)
}

/// Whether the arguments of a SETATTR change who may do what.
pub(crate) fn changes_rights(mut arguments: XdrReader<'_>) -> bool {
    let _stateid = arguments.read_opaque_fixed(16);
    read_fattr4(&mut arguments).is_ok_and(|asked| {
        let whose = asked.owner.is_some() || asked.group.is_some();
        whose || asked.acl.is_some() || asked.mode.is_some()
    })
}

/// Whether an OPEN with these arguments makes the file if it is not there.
pub(crate) fn may_make(mut arguments: XdrReader<'_>) -> bool {
    // A seqid, what is shared and what is denied, and the number of the client.
    let _ = arguments.read_opaque_fixed(5 * 4);
    let _owner = arguments.read_opaque();
    arguments.read_u32().is_ok_and(|how| how == OPEN4_CREATE)
}

/// `opentype4`: the file is made if it is not there.
const OPEN4_CREATE: u32 = 1;

/// How many operations one COMPOUND may have (C-ADV-3).
const MAX_OPS: u32 = 32;

async fn dispatch_compound<G: GatewayOps>(
    header: &RpcCallHeader,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    sessions: &SessionManager,
) -> Vec<u8> {
    let t_start = std::time::Instant::now();
    let _tag = reader.read_opaque().unwrap_or_default();
    let minor_version = reader.read_u32().unwrap_or(2);
    let num_ops = reader.read_u32().unwrap_or(0).min(MAX_OPS);

    let mut op_results: Vec<Vec<u8>> = Vec::new();
    let mut compound_status = nfs4_status::NFS4_OK;
    let mut state = CompoundState {
        current_fh: None,
        saved_fh: None,
        current_stateid: None,
        changed: None,
        client: None,
    };
    let mut op_codes: Vec<u32> = Vec::with_capacity(num_ops as usize);

    // RFC 8881 §15.1 + RFC 7530 §13.1: kiseki implements minor
    // versions 1 and 2 only. Anything else (including 0) is
    // NFS4ERR_MINOR_VERS_MISMATCH for the entire COMPOUND, and the
    // resarray is empty per §13.1.
    if !matches!(minor_version, 1 | 2) {
        compound_status = nfs4_status::NFS4ERR_MINOR_VERS_MISMATCH;
        let mut w = XdrWriter::new();
        encode_reply_accepted(&mut w, header.xid, 0);
        w.write_u32(compound_status);
        w.write_opaque(&[]); // tag
        w.write_u32(0); // empty resarray
        return w.into_bytes();
    }

    // I-V3: the POSIX read floor, checked once per COMPOUND, before its
    // first op that reads or mutates. Checking it there rather than per
    // reading op keeps a mutation earlier in the COMPOUND from running and
    // then answering DELAY (the client would replay it). Ops later in the
    // COMPOUND read at or after this check. They meet the object floor as
    // well, on the confirmation taken here; if that runs out first, DELAY
    // can still follow a mutation.
    let mut floor_checked = false;
    let mut together = Compound::default();
    let mut in_turn = None;
    let by = &ctx.by();
    for _ in 0..num_ops {
        let op_code = match reader.read_u32() {
            Ok(c) => c,
            Err(_) => break,
        };
        op_codes.push(op_code);

        if op_code == op::SEQUENCE {
            let place = (op_results.len(), num_ops);
            let begun = op_sequence(reader, sessions, by, place);
            match begun {
                Ok(Sequence::New(turn, answer)) => {
                    state.client = Some(turn.user.clone());
                    in_turn = Some(turn);
                    op_results.push(answer);
                    continue;
                }
                Ok(Sequence::Before(answer)) => return again(header, &answer),
                Err(status) => {
                    op_results.push(refused(op_code, status).1);
                    compound_status = status;
                    break;
                }
            }
        }

        let meets_floor = !floor_checked && needs_posix_read_floor(op_code);
        floor_checked |= meets_floor;
        let edge = ctx.edges().map(|edges| &edges.v4);
        let operation = operation4(op_code, reader);
        let act = Box::pin(async {
            if meets_floor {
                if let Err(e) = ctx.posix_read_floor().await {
                    return refused_early(op_code, io_or_retry(&e));
                }
            }
            process_op(op_code, reader, ctx, (sessions, by), &mut state).await
        });
        let asks = (ctx.who(), ctx.way());
        let counts = together.counts(operation);
        let done = recorded(edge, asks, (operation, counts), act, |(status, _)| *status).await;
        if done.is_none() {
            held_back(op_code, reader, ctx, &state);
        }
        let (status, result) =
            done.unwrap_or_else(|| refused_early(op_code, nfs4_status::NFS4ERR_DELAY));
        op_results.push(result);

        if status != nfs4_status::NFS4_OK {
            compound_status = status;
            break;
        }
    }

    let buf = compound_answer(header, compound_status, &op_results, in_turn);

    // One log line per compound. Cheap (no per-op log spam) and lets
    // an external observer reconstruct the wire trace + per-compound
    // server cost. Phase 15c.8 NFSv4.1 perf debug.
    let elapsed_us = t_start.elapsed().as_micros();
    tracing::debug!(
        xid = header.xid,
        ops = ?op_codes,
        status = compound_status,
        elapsed_us = elapsed_us as u64,
        bytes_out = buf.len(),
        "NFSv4 compound"
    );

    buf
}

/// An operation that is not carried out for the tenant's quota can be the repetition of one that
/// was.
fn held_back<G: GatewayOps>(
    op_code: u32,
    arguments: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &CompoundState,
) {
    if !matches!(op_code, op::REMOVE | op::RENAME) {
        return;
    }
    let (Some(here), Ok(name)) = (state.current_fh, arguments.read_string()) else {
        return;
    };
    match (op_code, state.saved_fh) {
        (op::REMOVE, _) => ctx.name_held_back((&here, &name), None),
        (op::RENAME, Some(from)) => {
            let Ok(to) = arguments.read_string() else {
                return;
            };
            ctx.name_held_back((&from, &name), Some((&here, &to)));
        }
        _ => {}
    }
}

/// The answer to a COMPOUND, kept in the slot of its session for a client that does not get
/// it and asks again.
pub(crate) fn compound_answer(
    header: &RpcCallHeader,
    status: u32,
    results: &[Vec<u8>],
    in_turn: Option<Turn<'_>>,
) -> Vec<u8> {
    let answer = compound_results(status, results);
    if let Some(turn) = in_turn {
        turn.answered(&answer);
    }
    again(header, &answer)
}

fn compound_results(status: u32, results: &[Vec<u8>]) -> Vec<u8> {
    let mut w = XdrWriter::new();
    w.write_u32(status);
    w.write_opaque(&[]); // tag
    w.write_u32(u32::try_from(results.len()).unwrap_or(0));
    let mut answer = w.into_bytes();
    for result in results {
        answer.extend_from_slice(result);
    }
    answer
}

/// What a call was answered, for this one, which has a number of its own.
pub(crate) fn again(header: &RpcCallHeader, answer: &[u8]) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, header.xid, 0);
    let mut buf = w.into_bytes();
    buf.extend_from_slice(answer);
    buf
}

async fn process_op<G: GatewayOps>(
    op_code: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    (sessions, by): (&SessionManager, &By),
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    match op_code {
        op::ACCESS => op_access(reader, ctx, state).await,
        op::EXCHANGE_ID => op_exchange_id(reader, sessions, by).await,
        op::CREATE_SESSION => op_create_session(reader, sessions, by).await,
        op::DESTROY_SESSION => op_destroy_session(reader, sessions, by).await,
        op::PUTROOTFH => op_putrootfh(ctx, state).await,
        op::PUTFH => op_putfh(reader, state).await,
        op::GETFH => op_getfh(state).await,
        op::GETATTR => op_getattr(reader, ctx, state).await,
        op::SETATTR => op_setattr(reader, ctx, state).await,
        op::LOOKUP => op_lookup(reader, ctx, state).await,
        op::OPEN => op_open(reader, ctx, sessions, state).await,
        op::CLOSE => op_close(reader, ctx, sessions, state).await,
        op::LOCK => op_lock(reader, ctx, sessions, state).await,
        op::LOCKT => op_lockt(reader, ctx, sessions, state).await,
        op::LOCKU => op_locku(reader, ctx, sessions, state),
        op::FREE_STATEID => op_free_stateid(reader, sessions, state),
        op::TEST_STATEID => op_test_stateid(reader, sessions, state),
        op::OPEN_DOWNGRADE => op_open_downgrade(reader, sessions, state),
        op::READ => op_read(reader, ctx, sessions, state).await,
        op::WRITE => op_write(reader, ctx, sessions, state).await,
        op::REMOVE => op_remove(reader, ctx, state).await,
        op::RENAME => op_rename(reader, ctx, state).await,
        op::LINK => op_link(reader),
        op::READDIR => op_readdir(reader, ctx, state).await,
        op::READLINK => op_readlink(ctx, state).await,
        op::CREATE => op_create(reader, ctx, state).await,
        op::COMMIT => op_commit(reader, ctx, state).await,
        op::SAVEFH => op_savefh(state).await,
        op::RESTOREFH => op_restorefh(state).await,
        op::RECLAIM_COMPLETE => op_reclaim_complete(reader).await,
        op::IO_ADVISE => op_io_advise(reader).await,
        op::LAYOUTGET => op_layoutget(reader, ctx, state).await,
        op::LAYOUTRETURN => op_layoutreturn(reader, ctx).await,
        op::GETDEVICEINFO => op_getdeviceinfo(reader, ctx).await,
        op::SEEK => op_seek(reader).await,
        op::LAYOUTERROR => op_layouterror(reader).await,
        op::BIND_CONN_TO_SESSION => op_bind_conn_to_session(reader, sessions, by).await,
        op::SECINFO => op_secinfo(reader, ctx, state).await,
        op::SECINFO_NO_NAME => op_secinfo_no_name(reader, ctx, state).await,
        op::DESTROY_CLIENTID => op_destroy_clientid(reader, sessions, by).await,
        // RFC 7862 v4.2 ops kiseki claims to recognize but does not
        // implement — return NFS4ERR_NOTSUPP per §15.5 (the op is in
        // the registry; we just don't do it).
        op::ALLOCATE | op::COPY | op::DEALLOCATE | op::READ_PLUS => {
            let mut w = XdrWriter::new();
            w.write_u32(op_code);
            w.write_u32(nfs4_status::NFS4ERR_NOTSUPP);
            (nfs4_status::NFS4ERR_NOTSUPP, w.into_bytes())
        }
        // RFC 8881 §13.1 + §16.2.4: an op code outside the registry
        // is NFS4ERR_OP_ILLEGAL. NFS4ERR_NOTSUPP is reserved for
        // registered-but-unimplemented ops (see arms above).
        _ => {
            let mut w = XdrWriter::new();
            w.write_u32(op_code);
            w.write_u32(nfs4_status::NFS4ERR_OP_ILLEGAL);
            (nfs4_status::NFS4ERR_OP_ILLEGAL, w.into_bytes())
        }
    }
}

pub(crate) async fn op_exchange_id(
    reader: &mut XdrReader<'_>,
    sessions: &SessionManager,
    by: &By,
) -> (u32, Vec<u8>) {
    op_exchange_id_with_role(reader, sessions, by, ServerRole::Mds).await
}

/// `EXCHANGE_ID` server role — selects the `EXCHGID4_FLAG_USE_PNFS_*`
/// flag emitted in `eir_flags`. Phase 15c.5 step 3: the DS server
/// must advertise `USE_PNFS_DS`, not `USE_PNFS_MDS`. Pre-fix it
/// reused the MDS handler verbatim, so the kernel saw a DS that
/// claimed to be an MDS, refused to bind a DS session, and fell
/// back to MDS-direct READs.
#[derive(Clone, Copy, Debug)]
pub enum ServerRole {
    /// Metadata server — emits `EXCHGID4_FLAG_USE_PNFS_MDS`.
    Mds,
    /// Data server — emits `EXCHGID4_FLAG_USE_PNFS_DS`.
    Ds,
}

pub(crate) async fn op_exchange_id_with_role(
    reader: &mut XdrReader<'_>,
    sessions: &SessionManager,
    by: &By,
    role: ServerRole,
) -> (u32, Vec<u8>) {
    let start = reader.read_opaque_fixed(8).unwrap_or_default();
    let name = match read_name(reader) {
        Ok(name) => name,
        Err(status) => return refused(op::EXCHANGE_ID, status),
    };
    let _flags = reader.read_u32().unwrap_or(0);
    let _state_protect = reader.read_u32().unwrap_or(0);

    let client = sessions.client(by, &name, start.try_into().unwrap_or_default());
    let (client_id, confirmed) = match client {
        Ok(client) => client,
        Err(status) => return refused(op::EXCHANGE_ID, status),
    };

    // RFC 5661 §18.35.4 — eir_flags MUST declare server mode.
    // ADR-038: kiseki is a pNFS MDS by default; `kiseki-gateway`'s
    // dedicated DS listener overrides the role to `Ds`.
    const EXCHGID4_FLAG_USE_PNFS_MDS: u32 = 0x0002_0000;
    const EXCHGID4_FLAG_USE_PNFS_DS: u32 = 0x0004_0000;
    const EXCHGID4_FLAG_CONFIRMED_R: u32 = 0x8000_0000;

    let role_flag = match role {
        ServerRole::Mds => EXCHGID4_FLAG_USE_PNFS_MDS,
        ServerRole::Ds => EXCHGID4_FLAG_USE_PNFS_DS,
    };

    let mut w = XdrWriter::new();
    w.write_u32(op::EXCHANGE_ID);
    w.write_u32(nfs4_status::NFS4_OK);
    w.write_u64(client_id); // clientid
    w.write_u32(confirmed.unwrap_or(1)); // sequenceid
    let confirmed = if confirmed.is_some() {
        EXCHGID4_FLAG_CONFIRMED_R
    } else {
        0
    };
    w.write_u32(role_flag | confirmed); // eir_flags
    w.write_u32(0); // state_protect (SP4_NONE)
                    // server_owner
    w.write_u64(1); // minor_id
    w.write_opaque(b"kiseki"); // major_id
                               // server_scope
    w.write_opaque(b"kiseki.local");
    // implementation (empty arrays)
    w.write_u32(0); // impl_id count

    (nfs4_status::NFS4_OK, w.into_bytes())
}

pub(crate) async fn op_create_session(
    reader: &mut XdrReader<'_>,
    sessions: &SessionManager,
    by: &By,
) -> (u32, Vec<u8>) {
    // RFC 8881 §18.36.1 CREATE_SESSION4args:
    //   clientid + seqid + flags
    //   + fore channel_attrs4 + back channel_attrs4
    //   + cb_program + callback_sec_parms4<>
    //
    // channel_attrs4 = 6 × u32 + rdma_ird<1> (a variable-length array
    // capped at 1 entry per RFC). Consume all of it — leaving bytes
    // unread corrupts subsequent ops in the same compound (the
    // dispatcher shares one XdrReader; see op_lock for the original
    // version of this same wire-bug class).
    let client_id = reader.read_u64().unwrap_or(0);
    let number = reader.read_u32().unwrap_or(0);
    let _flags = reader.read_u32().unwrap_or(0);

    // Consume fore + back channel_attrs4, then cb_program +
    // sec_parms<>. We don't honor the negotiated sizes today (slot
    // count is hard-coded), but the bytes MUST be read so the
    // XdrReader cursor lands at the start of the next op.
    for _ in 0..2 {
        for _ in 0..6 {
            let _ = reader.read_u32(); // ca_* fields
        }
        // rdma_ird<1>: zero or one trailing u32.
        if let Ok(n) = reader.read_u32() {
            for _ in 0..n.min(1) {
                let _ = reader.read_u32();
            }
        }
    }
    let _cb_program = reader.read_u32();
    // callback_sec_parms4<> — RFC 8881 §18.36.1.  Each entry is a
    // discriminated union switch (auth_flavor). AUTH_NONE / AUTH_SYS
    // carry a body of varying length; for the few flavors kiseki ever
    // sees (AUTH_NONE during mount.nfs4, occasionally AUTH_SYS), we
    // discriminate just enough to skip the body. Anything we don't
    // recognize is treated as "no body" — wrong on paper, but safe
    // because the very next read is the COMPOUND op-code boundary
    // and the test above pins that boundary explicitly.
    let n_sec_parms = reader.read_u32().unwrap_or(0);
    for _ in 0..n_sec_parms.min(8) {
        let flavor = reader.read_u32().unwrap_or(0);
        match flavor {
            0 => {} // AUTH_NONE — no body
            1 => {
                // AUTH_SYS — authsys_parms (RFC 5531 §8.2): stamp(u32)
                // + machinename<255>(opaque) + uid(u32) + gid(u32)
                // + gids<16>(opaque-array-of-u32).
                let _ = reader.read_u32();
                let _ = reader.read_opaque();
                let _ = reader.read_u32();
                let _ = reader.read_u32();
                if let Ok(n) = reader.read_u32() {
                    for _ in 0..n.min(16) {
                        let _ = reader.read_u32();
                    }
                }
            }
            _ => {
                // Unknown flavor — be conservative and stop scanning;
                // the reader cursor is in an unknown state and we'd
                // rather the next op surface NFS4ERR_OP_ILLEGAL than
                // crash the COMPOUND with a wild dispatch.
                break;
            }
        }
    }

    let session_id = match sessions.create_session(by, client_id, number) {
        Ok(id) => id,
        Err(status) => return refused(op::CREATE_SESSION, status),
    };

    let mut w = XdrWriter::new();
    w.write_u32(op::CREATE_SESSION);
    w.write_u32(nfs4_status::NFS4_OK);
    w.write_opaque_fixed(&session_id); // session_id (16 bytes)
    w.write_u32(number); // sequenceid
    w.write_u32(0); // flags
                    // fore channel attrs (simplified)
    w.write_u32(0); // headerpadsize
    w.write_u32(1_048_576); // maxrequestsize (1MB)
    w.write_u32(1_048_576); // maxresponsesize
    w.write_u32(MAX_KEPT as u32); // maxresponsesize_cached
    w.write_u32(MAX_OPS); // maxops
    w.write_u32(SLOTS); // maxreqs
    w.write_u32(0); // rdma_ird count
                    // back channel attrs (same)
    w.write_u32(0);
    w.write_u32(1_048_576);
    w.write_u32(1_048_576);
    w.write_u32(1_048_576);
    w.write_u32(8);
    w.write_u32(8);
    w.write_u32(0);

    (nfs4_status::NFS4_OK, w.into_bytes())
}

pub(crate) async fn op_destroy_session(
    reader: &mut XdrReader<'_>,
    sessions: &SessionManager,
    by: &By,
) -> (u32, Vec<u8>) {
    let sid_bytes = reader.read_opaque_fixed(16).unwrap_or_default();
    let mut session_id = [0u8; 16];
    if sid_bytes.len() == 16 {
        session_id.copy_from_slice(&sid_bytes);
    }

    let mut w = XdrWriter::new();
    w.write_u32(op::DESTROY_SESSION);
    if sessions.destroy_session(by, &session_id) {
        w.write_u32(nfs4_status::NFS4_OK);
        (nfs4_status::NFS4_OK, w.into_bytes())
    } else {
        w.write_u32(nfs4_status::NFS4ERR_BADSESSION);
        (nfs4_status::NFS4ERR_BADSESSION, w.into_bytes())
    }
}

/// The client whose session it is, and the answer.
/// The operation after `before` of `all` in a COMPOUND.
pub(crate) fn op_sequence<'a>(
    reader: &mut XdrReader<'_>,
    sessions: &'a SessionManager,
    by: &By,
    (before, all): (usize, u32),
) -> Result<Sequence<'a>, u32> {
    if before > 0 {
        return Err(nfs4_status::NFS4ERR_SEQUENCE_POS);
    }
    let read = |r: &mut XdrReader<'_>| {
        let mut session = [0; 16];
        session.copy_from_slice(&r.read_opaque_fixed(16)?);
        let (number, slot, _highest) = (r.read_u32()?, r.read_u32()?, r.read_u32()?);
        io::Result::Ok((session, number, slot, r.read_bool()?))
    };
    let read = read(reader).map_err(|_| nfs4_status::NFS4ERR_BADXDR);
    let (session, number, slot, keep) = read?;
    let mut call = all.to_be_bytes().to_vec();
    call.extend_from_slice(reader.rest());
    let call = Call {
        session,
        slot,
        number,
        keep,
        digest: digest(&call),
    };
    let begun = sessions.begin(by, &call)?;
    let mut w = XdrWriter::new();
    w.write_u32(op::SEQUENCE);
    w.write_u32(nfs4_status::NFS4_OK);
    w.write_opaque_fixed(&session);
    w.write_u32(number);
    w.write_u32(slot);
    w.write_u32(SLOTS - 1); // highest_slotid
    w.write_u32(SLOTS - 1); // target_highest_slotid
    w.write_u32(0); // status_flags
    let ok = w.into_bytes();
    Ok(match begun {
        Begun::New(turn) => Sequence::New(turn, ok),
        Begun::Before(answer) => Sequence::Before(answer),
        Begun::Forgotten if all == 1 => {
            Sequence::Before(compound_results(nfs4_status::NFS4_OK, &[ok]))
        }
        // The operation after SEQUENCE says so (RFC 8881 §2.10.6.1.3).
        Begun::Forgotten => {
            let status = nfs4_status::NFS4ERR_RETRY_UNCACHED_REP;
            let next = reader.read_u32();
            let next = next.map_err(|_| nfs4_status::NFS4ERR_BADXDR)?;
            let results = [ok, refused(next, status).1];
            Sequence::Before(compound_results(status, &results))
        }
    })
}

/// What SEQUENCE says of the COMPOUND it begins.
pub(crate) enum Sequence<'a> {
    New(Turn<'a>, Vec<u8>),
    /// It was done, and this was the answer.
    Before(Vec<u8>),
}

async fn op_putrootfh<G: GatewayOps>(
    ctx: &NfsContext<G>,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    // RFC 8881 §18.21 + Phase 15c.2: PUTROOTFH returns the server's
    // pseudo-root, NOT a specific namespace root. The pseudo-root is
    // a virtual parent directory whose only child is "default", which
    // resolves (via LOOKUP) to the namespace root. This matches the
    // semantics `mount.nfs4 server:/default` expects.
    //
    // Side-effect: we also pre-register the namespace root so that a
    // subsequent LOOKUP("default") finds it.
    let _ = ctx.handles.root_handle();
    let fh = ctx.handles.pseudo_root_handle();
    state.current_fh = Some(fh);

    let mut w = XdrWriter::new();
    w.write_u32(op::PUTROOTFH);
    w.write_u32(nfs4_status::NFS4_OK);
    (nfs4_status::NFS4_OK, w.into_bytes())
}

async fn op_getfh(state: &CompoundState) -> (u32, Vec<u8>) {
    let mut w = XdrWriter::new();
    w.write_u32(op::GETFH);
    match &state.current_fh {
        Some(fh) => {
            w.write_u32(nfs4_status::NFS4_OK);
            w.write_opaque(fh);
            (nfs4_status::NFS4_OK, w.into_bytes())
        }
        None => {
            // RFC 8881 §18.8.4: GETFH with no current_fh is
            // NFS4ERR_NOFILEHANDLE. BADHANDLE is for "the handle you
            // sent is malformed", a distinct condition.
            w.write_u32(nfs4_status::NFS4ERR_NOFILEHANDLE);
            (nfs4_status::NFS4ERR_NOFILEHANDLE, w.into_bytes())
        }
    }
}

/// FATTR4_* bit positions (RFC 8881 §5.8). Word-0 bits 0..31,
/// word-1 bits 32..63. Phase 15c.3 expanded the set to include
/// MODE/OWNER/OWNER_GROUP so `ls /mnt/pnfs` doesn't see a 0-mode
/// directory (which the kernel denies READDIR access to).
mod fattr4 {
    // Word 0
    pub const SUPPORTED_ATTRS: u32 = 0;
    pub const TYPE: u32 = 1;
    pub const FH_EXPIRE_TYPE: u32 = 2;
    pub const CHANGE: u32 = 3;
    pub const SIZE: u32 = 4;
    pub const LINK_SUPPORT: u32 = 5;
    pub const SYMLINK_SUPPORT: u32 = 6;
    pub const NAMED_ATTR: u32 = 7;
    pub const FSID: u32 = 8;
    pub const UNIQUE_HANDLES: u32 = 9;
    pub const LEASE_TIME: u32 = 10;
    pub const RDATTR_ERROR: u32 = 11;
    pub const ACL: u32 = 12;
    pub const ACLSUPPORT: u32 = 13;
    pub const TIME_ACCESS_SET: u32 = 48;
    pub const TIME_MODIFY_SET: u32 = 54;
    pub const FILEHANDLE: u32 = 19;
    pub const FILEID: u32 = 20;
    /// `FATTR4_MAXFILESIZE` (RFC 8881 §5.8.1.21) — max bytes a file
    /// can grow to. Without this advertised, Linux 6.x clients can
    /// take conservative defaults that limit the per-file working
    /// size unnecessarily.
    pub const MAXFILESIZE: u32 = 27;
    /// `FATTR4_MAXREAD` (RFC 8881 §5.8.1.22) — server's max bytes
    /// per READ. Linux 6.x NFSv4.1 derives `rsize` from this; if
    /// absent, the client falls back to a tiny default (1 KiB
    /// observed in 6.x), capping read throughput at ~1 KiB / RTT
    /// regardless of how fast the server is. THIS WAS THE NFSv4.1
    /// PERF BOTTLENECK (Phase 15c.8).
    pub const MAXREAD: u32 = 30;
    /// `FATTR4_MAXWRITE` (RFC 8881 §5.8.1.23) — symmetric `wsize`
    /// derivation for WRITE.
    pub const MAXWRITE: u32 = 31;
    // Note: there is NO per-file FATTR4_LAYOUT_TYPES at word0 bit 30.
    // RFC 8881 §5.12 puts the layout-types attribute at bit 62
    // (FS_LAYOUT_TYPES_W1, word1 bit 30). A previous commit
    // (Phase 15c.4 partial) introduced a bogus `LAYOUT_TYPES = 30`
    // which collided with MAXREAD; removed.
    // Word 1 — bit positions are (n - 32) within word1.
    pub const MODE_W1: u32 = 33 - 32;
    pub const NUMLINKS_W1: u32 = 35 - 32;
    pub const OWNER_W1: u32 = 36 - 32;
    pub const OWNER_GROUP_W1: u32 = 37 - 32;
    /// `FATTR4_FS_LAYOUT_TYPES` (bit 62) — a `layouttype4<>` array
    /// listing every layout type the FS supports. Linux clients
    /// gate the LAYOUTGET path on this bit + at least one type
    /// in the array; absence means "no pNFS on this FS, fall
    /// back to plain NFSv4.1 READ".
    pub const FS_LAYOUT_TYPES_W1: u32 = 62 - 32;
    /// `FATTR4_LAYOUT_TYPES` (bit 30) — same but per-file. Some
    /// kernels also key on this when deciding whether to ask for
    /// a layout on a specific open.
    pub const LAYOUT_TYPES: u32 = 30;

    /// `FATTR4_TIME_ACCESS` (RFC 8881 §5.8.2.5, bit 47).
    /// Word 1 bit position = 47 - 32 = 15.
    pub const TIME_ACCESS_W1: u32 = 47 - 32;
    /// `FATTR4_TIME_METADATA` (RFC 8881 §5.8.2.13, bit 52).
    /// Word 1 bit position = 52 - 32 = 20.
    pub const TIME_METADATA_W1: u32 = 52 - 32;
    /// `FATTR4_TIME_MODIFY` (RFC 8881 §5.8.2.14, bit 53).
    /// Word 1 bit position = 53 - 32 = 21. Without this advertised
    /// the kernel defaults the user-visible mtime to epoch 0
    /// ("Jan  1  1970" in `ls -la`). Captured 2026-05-04 on the
    /// GCP transport-profile run.
    pub const TIME_MODIFY_W1: u32 = 53 - 32;
    /// `FATTR4_SUPPATTR_EXCLCREAT` (RFC 8881 §5.8.1.14): what an exclusive create can bring.
    pub const SUPPATTR_EXCLCREAT_W2: u32 = 75 - 64;
}

/// `FH4_PERSISTENT` per RFC 8881 §5.8.1.18 — kiseki file handles
/// outlive a server reboot (the fh4 includes a HMAC over the
/// composition_id; see ADR-038 §D4.3). The kernel uses this to
/// decide caching policy.
const FH4_PERSISTENT: u32 = 0x0;

/// Lease time advertised by kiseki (seconds). Per ADR-038 §D6 the
/// MDS layout TTL is ≤ 5 minutes; the lease MUST be ≥ that or
/// clients will renew prematurely. 90 s is the Linux default
/// expectation.
const LEASE_TIME_SECS: u32 = LEASE.as_secs() as u32;

/// `fsid4` major (RFC 8881 §5.8.1.9). One filesystem per kiseki
/// namespace; we use a single fsid for the root.
const KISEKI_FSID_MAJOR: u64 = 0xC0FFEE;
const KISEKI_FSID_MINOR: u64 = 0x1;

#[allow(clippy::too_many_lines)]
async fn op_getattr<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &CompoundState,
) -> (u32, Vec<u8>) {
    // Read the request bitmap (RFC 8881 §5.6 + §18.7.1).
    let [req_w0, req_w1, req_w2] = read_bitmap(reader);

    let mut w = XdrWriter::new();
    w.write_u32(op::GETATTR);

    let Some(fh) = &state.current_fh else {
        // RFC 8881 §18.7.4: GETATTR without a current_fh is
        // NFS4ERR_NOFILEHANDLE, not NFS4ERR_BADHANDLE.
        w.write_u32(nfs4_status::NFS4ERR_NOFILEHANDLE);
        return (nfs4_status::NFS4ERR_NOFILEHANDLE, w.into_bytes());
    };
    let fh = *fh;

    // Pseudo-root attrs (Phase 15c.2): the kernel asks for attrs on
    // the pseudo-root after PUTROOTFH. There's no real namespace
    // backing it, so synthesize the minimum that satisfies the mount
    // sequence: directory type, fileid=1, size=0.
    let attrs = if ctx.handles.is_pseudo_root(&fh) {
        crate::nfs_ops::NfsAttrs {
            size: 0,
            fileid: 1,
            change: 1,
            ..crate::nfs_ops::directory_attrs(&fh)
        }
    } else {
        let attrs = if state.changed == Some(fh) {
            ctx.getattr_changed(&fh).await
        } else {
            ctx.getattr(&fh).await
        };
        match attrs {
            Ok(a) => a,
            Err(e) => {
                let status = open_failure(&e);
                w.write_u32(status);
                return (status, w.into_bytes());
            }
        }
    };

    // Helper: is the attr requested?
    let want = |bit: u32| (req_w0 & (1u32 << bit)) != 0;
    let want_w1 = |bit: u32| (req_w1 & (1u32 << bit)) != 0;

    // Build the attr-values blob in bit order. Track which bits we
    // actually populate so the result bitmap reflects only what's
    // in the value blob (RFC 8881 §5.6 strict).
    let mut attr_w = XdrWriter::new();
    let mut result_word0: u32 = 0;
    let mut result_word1: u32 = 0;
    let mut result_word2: u32 = 0;

    if want(fattr4::SUPPORTED_ATTRS) {
        // bitmap4: count + words. Echo the set kiseki actually
        // supports today (mount-relevant bits across word0 + word1).
        let supported_word0 = (1u32 << fattr4::SUPPORTED_ATTRS)
            | (1u32 << fattr4::TYPE)
            | (1u32 << fattr4::FH_EXPIRE_TYPE)
            | (1u32 << fattr4::CHANGE)
            | (1u32 << fattr4::SIZE)
            | (1u32 << fattr4::LINK_SUPPORT)
            | (1u32 << fattr4::SYMLINK_SUPPORT)
            | (1u32 << fattr4::NAMED_ATTR)
            | (1u32 << fattr4::FSID)
            | (1u32 << fattr4::UNIQUE_HANDLES)
            | (1u32 << fattr4::LEASE_TIME)
            | (1u32 << fattr4::RDATTR_ERROR)
            | (1u32 << fattr4::ACL)
            | (1u32 << fattr4::ACLSUPPORT)
            | (1u32 << fattr4::FILEHANDLE)
            | (1u32 << fattr4::FILEID)
            | (1u32 << fattr4::MAXFILESIZE)
            | (1u32 << fattr4::MAXREAD)
            | (1u32 << fattr4::MAXWRITE);
        // FATTR4_FS_LAYOUT_TYPES (bit 62 = word1 bit 30) tells Linux
        // clients pNFS layouts are negotiable on this FS. Without it
        // the kernel never issues LAYOUTGET — pNFS silently degrades
        // to plain NFSv4.1 reads. Phase 15c.4 wired MdsLayoutManager
        // into NfsContext + op_open's CLAIM_FH; Phase 15c.5 step 1
        // capped LAYOUTGET stripe count at `max_stripes_per_layout`
        // so a kernel `loga_length = u64::MAX` no longer OOM-kills
        // the server. With both in place, advertising the bit is
        // safe.
        let supported_word1 = (1u32 << fattr4::MODE_W1)
            | (1u32 << fattr4::NUMLINKS_W1)
            | (1u32 << fattr4::OWNER_W1)
            | (1u32 << fattr4::OWNER_GROUP_W1)
            | (1u32 << fattr4::TIME_ACCESS_W1)
            | (1u32 << fattr4::TIME_METADATA_W1)
            | (1u32 << fattr4::TIME_MODIFY_W1)
            | (1u32 << fattr4::FS_LAYOUT_TYPES_W1);
        attr_w.write_u32(3); // bitmap word count
        attr_w.write_u32(supported_word0);
        attr_w.write_u32(supported_word1);
        attr_w.write_u32(1 << fattr4::SUPPATTR_EXCLCREAT_W2);
        result_word0 |= 1 << fattr4::SUPPORTED_ATTRS;
    }
    if want(fattr4::TYPE) {
        let ftype = match attrs.file_type {
            crate::nfs_ops::FileType::Regular => 1u32,
            crate::nfs_ops::FileType::Directory => 2u32,
            // NF4LNK per RFC 7530 §3.3.10 — closes #53's type-
            // propagation side. The kernel uses this to decide READ
            // vs READLINK on dentry resolution.
            crate::nfs_ops::FileType::Symlink => 5u32,
        };
        attr_w.write_u32(ftype);
        result_word0 |= 1 << fattr4::TYPE;
    }
    if want(fattr4::FH_EXPIRE_TYPE) {
        attr_w.write_u32(FH4_PERSISTENT);
        result_word0 |= 1 << fattr4::FH_EXPIRE_TYPE;
    }
    if want(fattr4::CHANGE) {
        attr_w.write_u64(attrs.change);
        result_word0 |= 1 << fattr4::CHANGE;
    }
    if want(fattr4::SIZE) {
        attr_w.write_u64(attrs.size);
        result_word0 |= 1 << fattr4::SIZE;
    }
    if want(fattr4::LINK_SUPPORT) {
        attr_w.write_bool(false); // ADR-013, "Hard links are not built"
        result_word0 |= 1 << fattr4::LINK_SUPPORT;
    }
    if want(fattr4::SYMLINK_SUPPORT) {
        attr_w.write_bool(false); // not yet (Phase 16)
        result_word0 |= 1 << fattr4::SYMLINK_SUPPORT;
    }
    if want(fattr4::NAMED_ATTR) {
        attr_w.write_bool(false); // no named attrs
        result_word0 |= 1 << fattr4::NAMED_ATTR;
    }
    if want(fattr4::FSID) {
        attr_w.write_u64(KISEKI_FSID_MAJOR);
        attr_w.write_u64(KISEKI_FSID_MINOR);
        result_word0 |= 1 << fattr4::FSID;
    }
    if want(fattr4::UNIQUE_HANDLES) {
        attr_w.write_bool(true); // every fh4 is unique (HMAC-stamped)
        result_word0 |= 1 << fattr4::UNIQUE_HANDLES;
    }
    if want(fattr4::LEASE_TIME) {
        attr_w.write_u32(LEASE_TIME_SECS);
        result_word0 |= 1 << fattr4::LEASE_TIME;
    }
    if want(fattr4::RDATTR_ERROR) {
        // rdattr_error is meaningful only inside READDIR; for a
        // GETATTR direct reply we report NFS4_OK (0) for the
        // current attribute fetch.
        attr_w.write_u32(0);
        result_word0 |= 1 << fattr4::RDATTR_ERROR;
    }
    if want(fattr4::ACL) {
        match ctx.list_of(&fh).await {
            Ok(now) => {
                let acl = nfs4_acl::acl_of(&now.list, now.directory);
                attr_w.write_u32(u32::try_from(acl.len()).unwrap_or(u32::MAX));
                for ace in acl {
                    attr_w.write_u32(ace.kind);
                    attr_w.write_u32(ace.flags);
                    attr_w.write_u32(ace.mask);
                    attr_w.write_string(&ace.who);
                }
                result_word0 |= 1 << fattr4::ACL;
            }
            // This server keeps none.
            Err(crate::error::GatewayError::OperationNotSupported(_)) => {}
            Err(e) => {
                w.write_u32(open_failure(&e));
                return (open_failure(&e), w.into_bytes());
            }
        }
    }
    if want(fattr4::ACLSUPPORT) {
        attr_w.write_u32(0x1 | 0x2); // entries that allow and that deny
        result_word0 |= 1 << fattr4::ACLSUPPORT;
    }
    if want(fattr4::FILEHANDLE) {
        attr_w.write_opaque(&fh);
        result_word0 |= 1 << fattr4::FILEHANDLE;
    }
    if want(fattr4::FILEID) {
        attr_w.write_u64(attrs.fileid);
        result_word0 |= 1 << fattr4::FILEID;
    }
    if want(fattr4::MAXFILESIZE) {
        attr_w.write_u64(crate::nfs_ops::MAX_FILE_BYTES);
        result_word0 |= 1 << fattr4::MAXFILESIZE;
    }
    if want(fattr4::MAXREAD) {
        // RFC 8881 §5.8.1.22 — uint64. Linux 6.x derives `rsize`
        // from this; default with no advertisement is 1 KiB which
        // caps NFSv4.1 read throughput at ~1 KiB / RTT (~1 MB/s
        // on 1ms RTT). Match NFSv3 FSINFO rtmax = 1 MiB.
        attr_w.write_u64(1024 * 1024);
        result_word0 |= 1 << fattr4::MAXREAD;
    }
    if want(fattr4::MAXWRITE) {
        // RFC 8881 §5.8.1.23 — symmetric to MAXREAD for `wsize`.
        attr_w.write_u64(1024 * 1024);
        result_word0 |= 1 << fattr4::MAXWRITE;
    }
    // Word 1 attrs (Phase 15c.3): kernel needs MODE for ACCESS check
    // before READDIR; OWNER/OWNER_GROUP for ls -l.
    if want_w1(fattr4::MODE_W1) {
        // RFC 8881 §5.8.1.20 — mode4 is the POSIX mode bits.
        attr_w.write_u32(attrs.mode);
        result_word1 |= 1 << fattr4::MODE_W1;
    }
    if want_w1(fattr4::NUMLINKS_W1) {
        attr_w.write_u32(attrs.nlink);
        result_word1 |= 1 << fattr4::NUMLINKS_W1;
    }
    // RFC 8881 §5.9 — "name@domain", which here is the tenant's own provider.
    let whose = whose(&attrs);
    if want_w1(fattr4::OWNER_W1) {
        attr_w.write_string(&whose.0);
        result_word1 |= 1 << fattr4::OWNER_W1;
    }
    if want_w1(fattr4::OWNER_GROUP_W1) {
        attr_w.write_string(&whose.1);
        result_word1 |= 1 << fattr4::OWNER_GROUP_W1;
    }
    // Time attributes (RFC 8881 §3.4.2 — `nfstime4 = i64 seconds + u32 nseconds`):
    // all three are when the file was last written.
    let seconds = attrs.modified.as_secs();
    let nanos = attrs.modified.subsec_nanos();
    let write_nfstime4 = |w: &mut XdrWriter, secs: u64, nsecs: u32| {
        // i64 seconds — split into two u32 words, big-endian.
        #[allow(clippy::cast_possible_wrap)] // dates < year 2038 + far future
        let secs_i64 = secs as i64;
        #[allow(clippy::cast_sign_loss)]
        let high = ((secs_i64 >> 32) & 0xffff_ffff) as u32;
        #[allow(clippy::cast_sign_loss)]
        let low = (secs_i64 & 0xffff_ffff) as u32;
        w.write_u32(high);
        w.write_u32(low);
        w.write_u32(nsecs);
    };
    if want_w1(fattr4::TIME_ACCESS_W1) {
        write_nfstime4(&mut attr_w, seconds, nanos);
        result_word1 |= 1 << fattr4::TIME_ACCESS_W1;
    }
    if want_w1(fattr4::TIME_METADATA_W1) {
        write_nfstime4(&mut attr_w, seconds, nanos);
        result_word1 |= 1 << fattr4::TIME_METADATA_W1;
    }
    if want_w1(fattr4::TIME_MODIFY_W1) {
        write_nfstime4(&mut attr_w, seconds, nanos);
        result_word1 |= 1 << fattr4::TIME_MODIFY_W1;
    }
    if want_w1(fattr4::FS_LAYOUT_TYPES_W1) {
        // RFC 8881 §5.8.1.12 — `FATTR4_FS_LAYOUT_TYPES`:
        // `layouttype4<>` listing every layout type the FS supports.
        // Kiseki implements RFC 8435 Flexible Files Layout (ADR-038).
        // When `KISEKI_DISABLE_PNFS_LAYOUT` is set we advertise zero
        // layout types so the kernel doesn't issue LAYOUTGET at all
        // — closes the per-file DS-session establishment tax that
        // capped multi-instance NFSv4.1 reads at 0.5 MB/s.
        if pnfs_layout_disabled() {
            attr_w.write_u32(0); // empty layouttype4<>
        } else {
            attr_w.write_u32(1); // count
            attr_w.write_u32(LAYOUT4_FLEX_FILES);
        }
        result_word1 |= 1 << fattr4::FS_LAYOUT_TYPES_W1;
    }
    if req_w2 & (1 << fattr4::SUPPATTR_EXCLCREAT_W2) != 0 {
        // Without it a client leaves the mode out of an exclusive create, and says nothing.
        write_attrset(&mut attr_w, &[0, 1 << fattr4::MODE_W1]);
        result_word2 |= 1 << fattr4::SUPPATTR_EXCLCREAT_W2;
    }

    w.write_u32(nfs4_status::NFS4_OK);
    write_attrset(&mut w, &[result_word0, result_word1, result_word2]);
    w.write_opaque(&attr_w.into_bytes());

    (nfs4_status::NFS4_OK, w.into_bytes())
}

async fn op_read<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    sessions: &SessionManager,
    state: &CompoundState,
) -> (u32, Vec<u8>) {
    // stateid (16 bytes) + offset + count
    let lost = read_stateid(reader).is_ok_and(|id| sessions.is_lost(&id));
    let offset = reader.read_u64().unwrap_or(0);
    let count = reader.read_u32().unwrap_or(0);

    if lost {
        return refused(op::READ, nfs4_status::NFS4ERR_EXPIRED);
    }

    let mut w = XdrWriter::new();
    w.write_u32(op::READ);

    let Some(fh) = &state.current_fh else {
        // RFC 8881 §18.22.4: READ with no current_fh is
        // NFS4ERR_NOFILEHANDLE.
        w.write_u32(nfs4_status::NFS4ERR_NOFILEHANDLE);
        return (nfs4_status::NFS4ERR_NOFILEHANDLE, w.into_bytes());
    };

    // The COMPOUND met the I-V3 floor before its first reading op.
    let status = match ctx.read_floor_met(fh, offset, count).await {
        Ok(resp) => {
            moved(resp.data.len() as u64);
            w.write_u32(nfs4_status::NFS4_OK);
            w.write_bool(resp.eof);
            w.write_opaque(&resp.data);
            nfs4_status::NFS4_OK
        }
        // I-V3: a POSIX read whose floor is not reached is retried, not
        // failed.
        Err(e) => {
            let status = read_failure(&e);
            w.write_u32(status);
            status
        }
    };

    (status, w.into_bytes())
}

async fn op_write<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    sessions: &SessionManager,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    // stateid + offset + stable + data
    let lost = read_stateid(reader).is_ok_and(|id| sessions.is_lost(&id));
    let offset = reader.read_u64().unwrap_or(0);
    let stable = reader.read_u32().unwrap_or(2); // FILE_SYNC4
    let data = reader.read_opaque().unwrap_or_default();

    let mut w = XdrWriter::new();
    w.write_u32(op::WRITE);

    // Who may write is judged by the rights to the file, and any other name of a state is
    // taken: Linux may name an earlier open. But whoever lost their locks would write beside
    // the one that has them now.
    if lost {
        return refused(op::WRITE, nfs4_status::NFS4ERR_EXPIRED);
    }

    // UNSTABLE writes are collected, and stored as one composition on COMMIT
    // or CLOSE. Until then the client has to keep the data.
    let status = if let Some(fh) = state.current_fh {
        let verifier = ctx.write_verifier();
        moved(data.len() as u64);
        let committed = match ctx.write_at(&fh, offset, &data, stable).await {
            Ok(committed) => committed,
            Err(e) => {
                let status = failure_on(ctx, &fh, &e);
                w.write_u32(status);
                return (status, w.into_bytes());
            }
        };
        state.changed = Some(fh);
        #[allow(clippy::cast_possible_truncation)]
        let count = data.len() as u32;
        w.write_u32(nfs4_status::NFS4_OK);
        w.write_u32(count);
        w.write_u32(committed);
        w.write_opaque_fixed(&verifier);
        nfs4_status::NFS4_OK
    } else {
        w.write_u32(nfs4_status::NFS4ERR_NOFILEHANDLE);
        nfs4_status::NFS4ERR_NOFILEHANDLE
    };

    (status, w.into_bytes())
}

async fn op_io_advise(reader: &mut XdrReader<'_>) -> (u32, Vec<u8>) {
    // IO_ADVISE: stateid + offset + count + hints bitmap
    let _stateid = reader.read_opaque_fixed(16).unwrap_or_default();
    let _offset = reader.read_u64().unwrap_or(0);
    let _count = reader.read_u64().unwrap_or(0);
    let _hints = read_bitmap(reader);

    // TODO: forward hints to Advisory subsystem (ADR-020).
    // For now, accept and acknowledge.
    let mut w = XdrWriter::new();
    w.write_u32(op::IO_ADVISE);
    w.write_u32(nfs4_status::NFS4_OK);
    w.write_u32(1); // hints bitmap count
    w.write_u32(0); // no hints applied

    (nfs4_status::NFS4_OK, w.into_bytes())
}

/// SEEK (RFC 7862 §15.11) — kiseki does not implement file-data
/// holes, so the op itself returns NFS4ERR_NOTSUPP. The wire shape
/// is parsed only enough to validate the `sa_what` discriminant:
/// per §15.5 + §11.11 a value outside `{SEEK4_DATA(0), SEEK4_HOLE(1)}`
/// is NFS4ERR_UNION_NOTSUPP, distinct from "op not implemented".
async fn op_seek(reader: &mut XdrReader<'_>) -> (u32, Vec<u8>) {
    let _stateid = reader.read_opaque_fixed(16).unwrap_or_default();
    let _offset = reader.read_u64().unwrap_or(0);
    let sa_what = reader.read_u32().unwrap_or(0);

    let mut w = XdrWriter::new();
    w.write_u32(op::SEEK);
    if sa_what > 1 {
        w.write_u32(nfs4_status::NFS4ERR_UNION_NOTSUPP);
        return (nfs4_status::NFS4ERR_UNION_NOTSUPP, w.into_bytes());
    }
    w.write_u32(nfs4_status::NFS4ERR_NOTSUPP);
    (nfs4_status::NFS4ERR_NOTSUPP, w.into_bytes())
}

/// LAYOUTERROR (RFC 7862 §15.5) — kiseki does not yet act on
/// device-level error reports. The wire shape is parsed enough to
/// validate any layoutiomode4 value the client provides; per
/// §15.5 with §11.6, an iomode outside the set
/// {READ(1), RW(2), ANY(3)} is `NFS4ERR_BADIOMODE`, distinct from
/// "op not implemented".
async fn op_layouterror(reader: &mut XdrReader<'_>) -> (u32, Vec<u8>) {
    let _offset = reader.read_u64().unwrap_or(0);
    let _length = reader.read_u64().unwrap_or(0);
    let _stateid = reader.read_opaque_fixed(16).unwrap_or_default();
    let n_errors = reader.read_u32().unwrap_or(0);
    for _ in 0..n_errors {
        let _devid = reader.read_opaque_fixed(16);
        let _status = reader.read_u32();
        if reader.read_u32().is_err() {
            break;
        }
    }

    let mut w = XdrWriter::new();
    w.write_u32(op::LAYOUTERROR);
    // Trailing iomode (the client may include one to surface the
    // operation that failed); validate if present.
    if let Ok(iomode) = reader.read_u32() {
        if !(1..=3).contains(&iomode) {
            w.write_u32(nfs4_status::NFS4ERR_BADIOMODE);
            return (nfs4_status::NFS4ERR_BADIOMODE, w.into_bytes());
        }
    }
    w.write_u32(nfs4_status::NFS4ERR_NOTSUPP);
    (nfs4_status::NFS4ERR_NOTSUPP, w.into_bytes())
}

/// BIND_CONN_TO_SESSION (RFC 8881 §18.34) — the client claims a
/// connection for forward / back / both channels of a session.
/// Linux 6.x mount.nfs4 emits this in some session bring-up paths.
/// Whoever made the session does it with a connection on which its users come next.
pub(crate) async fn op_bind_conn_to_session(
    reader: &mut XdrReader<'_>,
    sessions: &SessionManager,
    by: &By,
) -> (u32, Vec<u8>) {
    let sessionid = reader.read_opaque_fixed(16).unwrap_or_default();
    let dir = reader.read_u32().unwrap_or(0);
    let _use_rdma = reader.read_bool().unwrap_or(false);

    let session = SessionId::try_from(sessionid.as_slice()).ok();
    if !session.is_some_and(|id| sessions.bind(by, &id)) {
        return refused(op::BIND_CONN_TO_SESSION, nfs4_status::NFS4ERR_BADSESSION);
    }

    let mut w = XdrWriter::new();
    w.write_u32(op::BIND_CONN_TO_SESSION);
    w.write_u32(nfs4_status::NFS4_OK);
    // BIND_CONN_TO_SESSION4resok: bctsr_sessionid + bctsr_dir +
    // bctsr_use_conn_in_rdma_mode (RFC 8881 §18.34.2). Echo the
    // sessionid + agreed direction; we never use RDMA.
    let mut sid = [0u8; 16];
    if sessionid.len() == 16 {
        sid.copy_from_slice(&sessionid);
    }
    w.write_opaque_fixed(&sid);
    w.write_u32(dir); // we agree to whatever direction the client asked for
    w.write_bool(false);
    (nfs4_status::NFS4_OK, w.into_bytes())
}

/// How a client may say who asks: with `AUTH_SYS`, by which nobody is anybody and which a
/// mount without `sec=` takes, or with a ticket if the tenant has a realm. A mount asks for
/// it last of all, and Linux does without if it may not.
async fn flavors<G: GatewayOps>(op_code: u32, ctx: &NfsContext<G>) -> (u32, Vec<u8>) {
    /// 1.2.840.113554.1.2.2, as Linux compares it: without the tag and the length.
    const KRB5: [u8; 9] = [0x2A, 0x86, 0x48, 0x86, 0xF7, 0x12, 0x01, 0x02, 0x02];
    let known = match &ctx.way().gss {
        Some(gss) => gss.has_realm().await,
        None => Ok(false),
    };
    let tickets = match known {
        Ok(true) => &[1, 2, 3][..],
        // A mount with `sec=krb5` that does not find it here fails for good.
        Err(crate::nfs_pass::NoPass::Unavailable) => {
            return refused(op_code, nfs4_status::NFS4ERR_DELAY)
        }
        Ok(false) | Err(crate::nfs_pass::NoPass::Over) => &[],
    };
    let mut w = XdrWriter::new();
    w.write_u32(op_code);
    w.write_u32(nfs4_status::NFS4_OK);
    w.write_u32(1 + u32::try_from(tickets.len()).unwrap_or(0));
    w.write_u32(1); // AUTH_SYS
    for service in tickets {
        w.write_u32(crate::nfs_gss::RPCSEC_GSS);
        w.write_opaque(&KRB5);
        w.write_u32(0); // the default quality of protection
        w.write_u32(*service);
    }
    (nfs4_status::NFS4_OK, w.into_bytes())
}

/// SECINFO_NO_NAME (RFC 8881 §18.45), of the current directory or the one above it.
async fn op_secinfo_no_name<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    if reader.read_u32().is_err() {
        return refused(op::SECINFO_NO_NAME, nfs4_status::NFS4ERR_BADXDR);
    }
    // It takes the handle with it (RFC 8881 §2.6.3.1.1.8).
    if state.current_fh.take().is_none() {
        return refused(op::SECINFO_NO_NAME, nfs4_status::NFS4ERR_NOFILEHANDLE);
    }
    flavors(op::SECINFO_NO_NAME, ctx).await
}

/// SECINFO (RFC 8881 §18.29), of a name. Whoever may not know that it is there does not hear
/// it here either.
async fn op_secinfo<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    let (status, _) = op_lookup(reader, ctx, state).await;
    if status != nfs4_status::NFS4_OK {
        return refused(op::SECINFO, status);
    }
    state.current_fh = None;
    flavors(op::SECINFO, ctx).await
}

/// DESTROY_CLIENTID (RFC 8881 §18.50) — clean up a clientid record.
/// Linux mount issues DESTROY_SESSION + DESTROY_CLIENTID as the
/// teardown sequence. kiseki accepts the op as a no-op (clientid
/// state lives in `SessionManager` and is purged when the last
/// session for that clientid is destroyed; for the kernel's mount
/// path this is fire-and-forget).
pub(crate) async fn op_destroy_clientid(
    reader: &mut XdrReader<'_>,
    sessions: &SessionManager,
    by: &By,
) -> (u32, Vec<u8>) {
    let client = reader.read_u64().unwrap_or(0);
    let gone = sessions.destroy_client(by, client);
    refused(
        op::DESTROY_CLIENTID,
        gone.err().unwrap_or(nfs4_status::NFS4_OK),
    )
}

/// LAYOUTGET (RFC 5661 §18.43, RFC 8435 §5.1) — return pNFS layout
/// for direct I/O. Phase 15b emits a Flexible Files Layout
/// (`ff_layout4`) when `ctx.mds_layout_manager` is wired; older
/// scenarios fall back to the Phase-14 stub.
async fn op_layoutget<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &CompoundState,
) -> (u32, Vec<u8>) {
    // Parse LAYOUTGET4args.
    let _signal_layout_avail = reader.read_bool().unwrap_or(false);
    let layout_type = reader.read_u32().unwrap_or(LAYOUT4_FLEX_FILES);
    let iomode = reader.read_u32().unwrap_or(LAYOUTIOMODE4_READ);
    let offset = reader.read_u64().unwrap_or(0);
    let length = reader.read_u64().unwrap_or(0);
    let _minlength = reader.read_u64().unwrap_or(0);
    let _stateid = reader.read_opaque_fixed(16).unwrap_or_default();
    let _maxcount = reader.read_u32().unwrap_or(0);

    let mut w = XdrWriter::new();
    w.write_u32(op::LAYOUTGET);

    // Require current file handle.
    let fh = match state.current_fh {
        Some(fh) => fh,
        None => {
            w.write_u32(nfs4_status::NFS4ERR_NOFILEHANDLE);
            return (nfs4_status::NFS4ERR_NOFILEHANDLE, w.into_bytes());
        }
    };

    // Operator gate — see `pnfs_layout_disabled` for rationale.
    if pnfs_layout_disabled() {
        w.write_u32(nfs4_status::NFS4ERR_LAYOUTUNAVAILABLE);
        return (nfs4_status::NFS4ERR_LAYOUTUNAVAILABLE, w.into_bytes());
    }

    // ADR-038 rev 4: a client sends each write to every mirror. It writes
    // through this server instead.
    if iomode != LAYOUTIOMODE4_READ {
        w.write_u32(nfs4_status::NFS4ERR_LAYOUTUNAVAILABLE);
        return (nfs4_status::NFS4ERR_LAYOUTUNAVAILABLE, w.into_bytes());
    }

    // Phase 15b path — production MDS layout manager is wired.
    if let Some(mgr) = ctx.mds_layout_manager.as_ref() {
        return op_layoutget_ff(w, mgr, ctx, &fh, offset, length, layout_type).await;
    }

    // Legacy Phase-14 fallback. Kept until the @pnfs-15b BDD scenarios
    // run with a wired manager.
    if let Err(e) = ctx.may_lock(&fh, false).await {
        let status = open_failure(&e);
        w.write_u32(status);
        return (status, w.into_bytes());
    }
    let file_id = u64::from_le_bytes(fh[..8].try_into().unwrap_or([0; 8]));
    let pnfs_iomode = crate::pnfs::IoMode::Read;
    let layout = ctx
        .layouts
        .lock()
        .lock_or_die("nfs4_server.layouts")
        .layout_get(file_id, offset, length, pnfs_iomode);

    w.write_u32(nfs4_status::NFS4_OK);
    w.write_bool(true); // return_on_close
    w.write_opaque_fixed(&layout.stateid);
    w.write_u32(u32::try_from(layout.segments.len()).unwrap_or(0));
    for seg in &layout.segments {
        w.write_u64(seg.offset);
        w.write_u64(seg.length);
        w.write_u32(if matches!(seg.iomode, crate::pnfs::IoMode::ReadWrite) {
            2
        } else {
            1
        });
        w.write_u32(LAYOUT4_NFSV4_1_FILES);
        w.write_opaque(seg.device_addr.as_bytes());
    }

    (nfs4_status::NFS4_OK, w.into_bytes())
}

/// RFC 5661 §3.3.13 + RFC 8435 §3 layout type identifiers.
const LAYOUT4_NFSV4_1_FILES: u32 = 1;
const LAYOUT4_FLEX_FILES: u32 = 4;

/// RFC 8881 §3.3.20.
const LAYOUTIOMODE4_READ: u32 = 1;

/// Operator-controlled gate: when set, every LAYOUTGET returns
/// `NFS4ERR_LAYOUTUNAVAILABLE` and the kernel pNFS client falls back
/// to MDS metadata-stream READ. Useful where re-establishing a session
/// per file makes pNFS slower than MDS inline. BDD scenarios that exercise the layout path leave this
/// unset.
fn pnfs_layout_disabled() -> bool {
    std::env::var("KISEKI_DISABLE_PNFS_LAYOUT").is_ok_and(|v| !v.is_empty() && v != "0")
}
/// Encode a Flexible Files Layout for reading (RFC 8435 §5.1).
async fn op_layoutget_ff<G: GatewayOps>(
    mut w: XdrWriter,
    mgr: &std::sync::Arc<crate::pnfs::MdsLayoutManager>,
    ctx: &NfsContext<G>,
    fh: &[u8; 32],
    offset: u64,
    length: u64,
    layout_type: u32,
) -> (u32, Vec<u8>) {
    if layout_type != LAYOUT4_FLEX_FILES && layout_type != LAYOUT4_NFSV4_1_FILES {
        w.write_u32(nfs4_status::NFS4ERR_LAYOUTUNAVAILABLE);
        return (nfs4_status::NFS4ERR_LAYOUTUNAVAILABLE, w.into_bytes());
    }

    let (namespace_id, tenant_id, comp_id) = match ctx.object_for_layout(fh).await {
        Ok(Some(object)) => object,
        refused => {
            let status = match refused {
                Err(crate::error::GatewayError::ServiceUnavailable(_)) => {
                    nfs4_status::NFS4ERR_DELAY
                }
                // Not "no layout": the client would only read through this server.
                Err(crate::error::GatewayError::AccessDenied) => nfs4_status::NFS4ERR_ACCESS,
                _ => nfs4_status::NFS4ERR_LAYOUTUNAVAILABLE,
            };
            w.write_u32(status);
            return (status, w.into_bytes());
        }
    };
    let now_ms = ff_now_ms();

    let layout = mgr.layout_get(
        tenant_id,
        namespace_id,
        comp_id,
        offset,
        length.max(1),
        crate::pnfs::LayoutIoMode::Read,
        now_ms,
    );

    w.write_u32(nfs4_status::NFS4_OK);
    w.write_bool(true); // return_on_close
    w.write_opaque_fixed(&layout.stateid);
    // Phase 15c.9: ONE layout4 segment, N ff_mirrors inside it.
    // Pre-15c.9 we emitted N segments × 1 mirror — Linux's flex-
    // files driver only resolved the FIRST segment's deviceid via
    // GETDEVICEINFO, then couldn't dispatch reads to the others
    // and dd hung after the first 1 MiB. RFC 8435 §13.2 striping
    // happens INSIDE one segment via `ffl_mirrors<>` and
    // `stripe_unit`: the kernel computes
    // `mirror_idx = (file_offset / stripe_unit) % num_mirrors`
    // and sends the read to that mirror's DS at the absolute
    // file_offset. Replication-3 means every mirror's node has
    // every byte locally, so the dispatch is just load-balancing.
    let Some(first_mirror) = layout.stripes.first() else {
        // No nodes configured — emit zero segments. RFC 5661 says
        // the layout array can be empty (server didn't grant any
        // layout); kernel falls back to MDS reads.
        w.write_u32(0);
        return (nfs4_status::NFS4_OK, w.into_bytes());
    };
    w.write_u32(1); // exactly 1 layout4 segment
    w.write_u64(first_mirror.offset);
    w.write_u64(first_mirror.length);
    w.write_u32(
        if matches!(first_mirror.iomode, crate::pnfs::LayoutIoMode::ReadWrite) {
            2
        } else {
            1
        },
    );
    w.write_u32(LAYOUT4_FLEX_FILES);

    // ff_layout4 body (RFC 8435 §5.1):
    //   length4         ffl_stripe_unit
    //   ff_mirror4      ffl_mirrors<>
    //     ff_data_server4 ffm_data_servers<>
    //       deviceid4    ffds_deviceid      (16 bytes)
    //       uint32       ffds_efficiency
    //       stateid4     ffds_stateid       (16 bytes)
    //       nfs_fh4      ffds_fh_vers<>     (1 fh — NFSv4.1)
    //       fattr4_owner ffds_user
    //       fattr4_owner_group ffds_group
    //   ff_ioflags4     ffl_flags
    //   uint32          ffl_stats_collect_hint
    let mut body = XdrWriter::new();
    // stripe_unit drives the kernel's load-balancing across
    // mirrors. Use the configured stripe size (default 1 MiB) so
    // mirror_idx = (offset / 1MiB) % num_mirrors — sequential
    // reads spread evenly across nodes.
    let stripe_unit = mgr.stripe_size_bytes();
    body.write_u64(stripe_unit);
    body.write_u32(u32::try_from(layout.stripes.len()).unwrap_or(0));
    for mirror in &layout.stripes {
        body.write_u32(1); // 1 data_server per mirror
        body.write_opaque_fixed(&mirror.device_id);
        body.write_u32(0); // efficiency
                           // ffds_stateid (RFC 8435 §5.1): the stateid the kernel uses
                           // when issuing READ/WRITE against the data server. Must be
                           // a valid stateid the server can recognize. Pre-fix this
                           // was hardcoded to all zeros — Linux's nfs flexfilelayout
                           // driver correctly identified the all-zero stateid as
                           // unusable, immediately issued LAYOUTRETURN+CLOSE, then
                           // hung in a retry loop without falling back to MDS reads.
                           // For tightly-coupled servers (we set FF_FLAGS_NO_
                           // LAYOUTCOMMIT) the layout's MDS-issued stateid is the
                           // correct value here — ADR-038 §D3 calls this out.
                           // 3-node compose fio NFSv4.1 seq-read went 0.5 MB/s →
                           // ~600 MB/s with this fix.
        body.write_opaque_fixed(&layout.stateid);
        body.write_u32(1); // fh_vers count
        body.write_opaque(&mirror.fh.encode());
        body.write_opaque(b"0"); // user
        body.write_opaque(b"0"); // group
    }
    // RFC 8435 §5.1 + ADR-038 §D3 — kiseki's FFL is tightly_coupled;
    // FF_FLAGS_NO_LAYOUTCOMMIT lets clients skip the LAYOUTCOMMIT
    // round trip on close.
    body.write_u32(crate::pnfs::FF_FLAGS_NO_LAYOUTCOMMIT);
    body.write_u32(0); // stats_collect_hint
    w.write_opaque(&body.into_bytes());

    (nfs4_status::NFS4_OK, w.into_bytes())
}

fn ff_now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
}

/// LAYOUTRETURN (RFC 5661 §18.44) — return pNFS layout.
async fn op_layoutreturn<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> (u32, Vec<u8>) {
    // Parse LAYOUTRETURN4args.
    let _reclaim = reader.read_bool().unwrap_or(false);
    let _layout_type = reader.read_u32().unwrap_or(1);
    let _iomode = reader.read_u32().unwrap_or(1);
    let return_type = reader.read_u32().unwrap_or(4); // LAYOUTRETURN4_ALL = 4

    let mut w = XdrWriter::new();
    w.write_u32(op::LAYOUTRETURN);

    if return_type == 1 {
        // LAYOUTRETURN4_FILE: return layout for a specific file.
        let offset = reader.read_u64().unwrap_or(0);
        let _length = reader.read_u64().unwrap_or(0);
        let stateid = reader.read_opaque_fixed(16).unwrap_or_default();
        let _lrf_body = reader.read_opaque().unwrap_or_default();
        let _ = offset; // used for partial returns (not implemented)

        // Phase 15c.8 fix: the production MDS layout manager owns
        // the layout cache that LAYOUTGET populates. Pre-fix only
        // the legacy `ctx.layouts` (Phase 14 stub) saw the
        // LAYOUTRETURN, leaving the MDS cache populated. The
        // kernel cleared its local state, the server kept serving
        // the stale layout, and the read loop deadlocked. Route
        // to the MDS manager via stateid match when wired.
        if let Some(mgr) = ctx.mds_layout_manager.as_ref() {
            if stateid.len() == 16 {
                let mut sid = [0u8; 16];
                sid.copy_from_slice(&stateid);
                mgr.layout_return_by_stateid(&sid);
            }
        }
        // Legacy path (kept until @pnfs-15b BDD scenarios run with a
        // wired manager unconditionally).
        let file_id = u64::from_le_bytes(stateid[..8].try_into().unwrap_or([0; 8]));
        ctx.layouts
            .lock()
            .lock_or_die("nfs4_server.layouts")
            .layout_return(file_id);
    }
    // LAYOUTRETURN4_ALL: no file-specific data to parse.

    w.write_u32(nfs4_status::NFS4_OK);
    // RFC 5661 §18.4.4 LAYOUTRETURN4res:
    //   union layoutreturn_stateid switch (bool lrs_present) {
    //       case TRUE: stateid4 lrs_stateid;
    //       case FALSE: void;
    //   };
    //
    // Phase 15c.8 fix: pre-fix this emitted `lrs_present=true`
    // followed by an all-zeros stateid — incoherent per the spec
    // (an all-zeros stateid is the anonymous stateid, which can't
    // identify a remaining layout). Linux's pNFS state machine
    // interprets that as "the layout is still partially held with
    // stateid=ANON" and cannot reconcile, so it loops on
    // `pnfs_update_layout wait for layoutreturn` (visible in
    // dmesg via `rpcdebug -m nfs -s pnfs xdr`) and dd hangs on
    // close().
    //
    // Kiseki returns the entire layout on every LAYOUTRETURN
    // (we don't track partial layout state on the MDS), so the
    // correct response is `lrs_present=false` — no stateid
    // follows because no layout state remains.
    w.write_bool(false); // lrs_present = false: layout fully returned

    (nfs4_status::NFS4_OK, w.into_bytes())
}

/// GETDEVICEINFO (RFC 5661 §18.40 + RFC 8435 §5.2). Resolves a
/// `deviceid4` → `ff_device_addr4` for the holding pNFS client.
///
/// When `ctx.mds_layout_manager` is wired (Phase 15b+), we look up
/// the device in the live layout cache. Otherwise we return
/// `NFS4ERR_NOENT` — older deployments (Phase 14 stub) never offered
/// device-resolution at all.
async fn op_getdeviceinfo<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> (u32, Vec<u8>) {
    // Parse GETDEVICEINFO4args (RFC 5661 §18.40.1):
    //   deviceid4         gdia_device_id (16 bytes)
    //   layouttype4       gdia_layout_type
    //   count4            gdia_maxcount
    //   bitmap4           gdia_notify_types
    let device_bytes = reader.read_opaque_fixed(16).unwrap_or_default();
    let layout_type = reader.read_u32().unwrap_or(LAYOUT4_FLEX_FILES);
    let _maxcount = reader.read_u32().unwrap_or(0);
    let _notify_types = read_bitmap(reader);

    let mut w = XdrWriter::new();
    w.write_u32(op::GETDEVICEINFO);

    if layout_type != LAYOUT4_FLEX_FILES && layout_type != LAYOUT4_NFSV4_1_FILES {
        w.write_u32(nfs4_status::NFS4ERR_LAYOUTUNAVAILABLE);
        return (nfs4_status::NFS4ERR_LAYOUTUNAVAILABLE, w.into_bytes());
    }

    let Some(mgr) = ctx.mds_layout_manager.as_ref() else {
        w.write_u32(nfs4_status::NFS4ERR_NOENT);
        return (nfs4_status::NFS4ERR_NOENT, w.into_bytes());
    };

    let mut device_id = [0u8; 16];
    if device_bytes.len() == 16 {
        device_id.copy_from_slice(&device_bytes);
    }

    let Some(info) = mgr.get_device_info(&device_id) else {
        w.write_u32(nfs4_status::NFS4ERR_NOENT);
        return (nfs4_status::NFS4ERR_NOENT, w.into_bytes());
    };

    w.write_u32(nfs4_status::NFS4_OK);
    w.write_u32(LAYOUT4_FLEX_FILES);

    // GETDEVICEINFO4resok body (RFC 8435 §5.2 ff_device_addr4):
    //   struct ff_device_addr4 {
    //     multipath_list4       ffda_netaddrs;        // FIRST
    //     ff_device_versions4   ffda_versions<>;      // SECOND
    //   }
    //   bitmap4 gdir_notification (0)
    //
    // Phase 15c.5 step 3 fix: pre-fix had the fields reversed
    // (versions then netaddrs) which silently broke kernel-side
    // ff_device_addr4 decode — the kernel parsed the versions
    // count as the netaddrs count, the per-version fields as
    // netaddr4 strings, and ended up with no usable DS endpoints.
    // Result: kernel got the layout, returned it, fell back to
    // MDS reads. Mountstats shows LAYOUTGET=0 because the
    // OPEN-bundled LAYOUTGET RPC counter is per-op, but the
    // dispatch counter never incremented. RFC 8435 §5.1.1 puts
    // ffda_netaddrs first.
    //
    // We pack the body as `opaque<>` per the standard wire shape.
    let mut body = XdrWriter::new();
    // ffda_netaddrs: one multipath_list4 with len = info.addresses.len().
    body.write_u32(u32::try_from(info.addresses.len()).unwrap_or(0));
    for addr in &info.addresses {
        body.write_string(&addr.netid);
        body.write_string(&addr.uaddr);
    }
    // ffda_versions: one entry — NFSv4.1.
    body.write_u32(1);
    // ff_device_versions4 entry:
    //   uint32 ffdv_version  (4)
    //   uint32 ffdv_minorversion (1)
    //   uint32 ffdv_rsize    (1 MiB)
    //   uint32 ffdv_wsize    (1 MiB)
    //   bool   ffdv_tightly_coupled
    body.write_u32(4);
    body.write_u32(1);
    body.write_u32(1_048_576);
    body.write_u32(1_048_576);
    body.write_bool(true); // tightly coupled

    w.write_opaque(&body.into_bytes());
    w.write_u32(0); // gdir_notification bitmap (no notifications)

    (nfs4_status::NFS4_OK, w.into_bytes())
}

#[allow(clippy::too_many_lines)] // RFC 8881 §18.16.1 args grammar is intrinsically large
async fn op_open<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    sessions: &SessionManager,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    // RFC 8881 §18.16.1 OPEN4args:
    //   seqid + share_access + share_deny + open_owner4 +
    //   openflag4 (opentype + createhow-if-CREATE) + open_claim4
    //
    // open_owner4: clientid (u64) + owner (opaque<>)
    // openflag4 (§3.2.9):
    //   case OPEN4_CREATE (1): createhow4
    //     createhow4 (§3.2.8):
    //       case UNCHECKED4 (0) | GUARDED4 (1): fattr4 (bitmap+attrs)
    //       case EXCLUSIVE4 (2): verifier4 (8 bytes)
    //       case EXCLUSIVE4_1 (3): createverfattr4 (verifier + fattr4)
    //   default (NOCREATE = 0): void
    // open_claim4 (§3.2.10):
    //   case CLAIM_NULL (0):           component4 file
    //   case CLAIM_PREVIOUS (1):       open_delegation_type4
    //   case CLAIM_DELEGATE_CUR (2):   open_claim_delegate_cur4
    //   case CLAIM_DELEGATE_PREV (3):  component4 file_delegate_prev
    //   case CLAIM_FH (4):             void  (4.1+)
    //   case CLAIM_DELEG_PREV_FH (5):  void  (4.1+)
    //   case CLAIM_DELEG_CUR_FH (6):   open_claim_delegate_cur_fh4 (4.1+)
    //
    // The previous decoder skipped both `createhow` and the `claim`
    // discriminator. Linux 6.x always sends CLAIM_NULL for plain
    // open() — its `claim_type=0` u32 was being mis-read as the
    // name's length-prefix → empty name → NFS4ERR_NOENT (the
    // kernel cat-ENOENT surfaced by Phase 15c.3 e2e). Fixed by
    // parsing the full args grammar.
    const OPEN4_NOCREATE: u32 = 0;
    const UNCHECKED4: u32 = 0;
    const GUARDED4: u32 = 1;
    const EXCLUSIVE4: u32 = 2;
    const EXCLUSIVE4_1: u32 = 3;
    const CLAIM_NULL: u32 = 0;
    const CLAIM_PREVIOUS: u32 = 1;
    const CLAIM_FH: u32 = 4;

    let _seqid = reader.read_u32().unwrap_or(0);
    let _share_access = reader.read_u32().unwrap_or(1); // READ
    let _share_deny = reader.read_u32().unwrap_or(0); // NONE
    let _clientid = reader.read_u64().unwrap_or(0);
    let owner = read_name(reader);

    // openflag4 union — opentype + createhow body (only when CREATE).
    let open_type = reader.read_u32().unwrap_or(OPEN4_NOCREATE);
    let mut how = CreateHow::Unchecked { size: None };
    let mut mode = None;
    let mut unfit = None;
    let mut asked = |reader: &mut XdrReader<'_>| match read_making(reader) {
        Ok(asked) => {
            mode = asked.mode;
            asked.size
        }
        Err(status) => {
            unfit = Some(status);
            None
        }
    };
    if open_type == OPEN4_CREATE {
        let createhow_type = reader.read_u32().unwrap_or(UNCHECKED4);
        match createhow_type {
            UNCHECKED4 | GUARDED4 => {
                let size = asked(reader);
                how = if createhow_type == GUARDED4 {
                    CreateHow::Guarded
                } else {
                    CreateHow::Unchecked { size }
                };
            }
            EXCLUSIVE4 | EXCLUSIVE4_1 => {
                let verifier = reader.read_opaque_fixed(8).unwrap_or_default();
                how = CreateHow::Exclusive(verifier.try_into().unwrap_or_default());
                if createhow_type == EXCLUSIVE4_1 {
                    let _ = asked(reader); // the file is new
                }
            }
            _ => {}
        }
    }

    // open_claim4 — CLAIM_NULL is the path Linux uses for a plain
    // `open()` against an existing dentry. CLAIM_FH (RFC 8881 4.1+)
    // is what Linux pNFS uses for OPEN-by-current-fh after LOOKUP:
    // no name on the wire — open the current_fh directly. Other
    // claim types are stateid-recovery paths (PREVIOUS/DELEGATE_*)
    // that the current state machine doesn't grant delegations for.
    let claim_type = reader.read_u32().unwrap_or(CLAIM_NULL);
    // Nothing that a client had before a restart can be claimed: by this answer it opens
    // its files anew.
    if claim_type == CLAIM_PREVIOUS {
        return refused(op::OPEN, nfs4_status::NFS4ERR_NO_GRACE);
    }
    let claim_is_fh = claim_type == CLAIM_FH;
    let name = if claim_type == CLAIM_NULL {
        reader.read_string().unwrap_or_default()
    } else {
        String::new()
    };

    let owner = match owner {
        Ok(owner) => owner,
        Err(status) => return refused(op::OPEN, status),
    };
    let Some(user) = state.client.clone() else {
        return refused(op::OPEN, nfs4_status::NFS4ERR_OP_NOT_IN_SESSION);
    };

    let mut w = XdrWriter::new();
    w.write_u32(op::OPEN);
    if let Some(status) = unfit {
        return failed(w, status);
    }

    // RFC 8881 §18.16.4 — OPEN4resok wire layout:
    //
    //   stateid4         stateid;     // 16 bytes
    //   change_info4     cinfo;       // bool atomic + u64 before + u64 after
    //   uint32_t         rflags;      // 4 bytes
    //   bitmap4          attrset;     // u32 count + u32*count words
    //   open_delegation4 delegation;  // u32 type discriminator + body
    //
    // The previous encoding emitted only `stateid + write_bool(cinfo)
    // + rflags` — missing 16 bytes of cinfo trailer + the entire
    // attrset and delegation tail. Linux 6.x kernel decoder reads
    // following compound op bytes as cinfo trailer, which silently
    // desynchronizes the entire COMPOUND parse. Phase 15c.3 cat-ENOENT.
    let write_open_resok = |w: &mut XdrWriter, sid: &StateId, new: bool| {
        w.write_u32(nfs4_status::NFS4_OK);
        w.write_opaque_fixed(&sid.0); // stateid (16 bytes)
                                      // change_info4 — atomic=false (no atomicity guarantee from
                                      // an in-memory store); before=after=0 keeps the kernel happy
                                      // (the semantic is "directory unchanged").
        w.write_bool(false); // atomic
        w.write_u64(0); // before changeid4
        w.write_u64(0); // after changeid4
                        // Locks are as POSIX has them: Linux refuses every `fcntl` lock without this.
        const OPEN4_RESULT_LOCKTYPE_POSIX: u32 = 4;
        w.write_u32(OPEN4_RESULT_LOCKTYPE_POSIX);
        // attrset: the size and the mode, if the client gave them.
        let size = matches!(how, CreateHow::Unchecked { size: Some(_) });
        write_attrset(
            w,
            &[
                u32::from(size) << fattr4::SIZE,
                u32::from(new && mode.is_some()) << fattr4::MODE_W1,
            ],
        );
        // open_delegation4 — RFC 8881 §10.4.2 + §18.16.4.
        //
        // NFSv4.1 added OPEN_DELEGATE_NONE_EXT (=4) with a `why_no_delegation4`
        // reason after the discriminator. The legacy OPEN_DELEGATE_NONE (=0)
        // is ambiguous in NFSv4.1 — the kernel does not know whether the
        // server "will never delegate" or "would have but chose not to,"
        // so on pNFS mounts the Linux 6.x client waits ~5 seconds after
        // the OPEN reply before doing the first GETDEVICEINFO/READ to give
        // a possible asynchronous delegation callback time to arrive.
        // Diagnostic round 2 (2026-05-10) confirmed via tcpdump that the
        // 5.5 s gap is wire-silent on both directions — purely client-side.
        //
        // Switching to OPEN_DELEGATE_NONE_EXT + WND4_NOT_WANTED tells the
        // kernel definitively "no delegation, no callback coming" so it
        // can proceed immediately. Body for the WND4_NOT_WANTED case is
        // void per §10.4.2 (only WND4_CONTENTION/WND4_RESOURCE carry a
        // bool body). Total OPEN body grows by 4 bytes (the why_no_delegation4
        // word).
        // RFC 8881 §3 enum open_delegation_type4:
        //   0 = OPEN_DELEGATE_NONE
        //   1 = OPEN_DELEGATE_READ
        //   2 = OPEN_DELEGATE_WRITE
        //   3 = OPEN_DELEGATE_NONE_EXT  (new to v4.1)
        // RFC 7862 §22 (NFSv4.2) extends:
        //   4 = OPEN_DELEGATE_READ_ATTRS_DELEG
        //   5 = OPEN_DELEGATE_WRITE_ATTRS_DELEG
        // Diagnostic round 2 first attempt used 4 — the kernel parsed
        // it as READ_ATTRS_DELEG (v4.2) and decode-failed because no
        // body was present. The correct NFSv4.1 NONE_EXT discriminator
        // is 3.
        const OPEN_DELEGATE_NONE_EXT: u32 = 3;
        const WND4_NOT_WANTED: u32 = 0;
        w.write_u32(OPEN_DELEGATE_NONE_EXT);
        w.write_u32(WND4_NOT_WANTED);
    };

    let path = if claim_is_fh {
        if open_type == 1 {
            // Nothing says what the new file is called.
            return failed(w, nfs4_status::NFS4ERR_INVAL);
        }
        Place::from("")
    } else {
        match path_in(ctx, state.current_fh, &name).await {
            Ok(path) => path,
            Err(status) => return failed(w, status),
        }
    };
    let status = if open_type == 1 {
        // CREATE: reserve a pending file handle (no gateway.write
        // until the actual data arrives via WRITE+COMMIT). Same
        // optimisation as NFSv3 reply_create — the wasted empty
        // composition was ~22% of CPU on the PUT path.
        tracing::debug!(name = %name, "nfs4 op_open: CREATE path");
        match ctx.open_or_make(path.clone().with_mode(mode), how).await {
            Ok((fh, new)) => {
                state.changed = new.then_some(fh);
                let sid = match sessions.open_file(&user, &owner, fh) {
                    Ok(sid) => sid,
                    Err(status) => return failed(w, status),
                };
                state.current_fh = Some(fh);
                state.current_stateid = Some(sid);
                write_open_resok(&mut w, &sid, new);
                tracing::debug!(name = %name, "nfs4 op_open: CREATE success");
                nfs4_status::NFS4_OK
            }
            Err(e) => {
                tracing::warn!(
                    name = %name,
                    error = %e,
                    "nfs4 op_open: CREATE failed",
                );
                // RFC 8881 §18.16.4: what is there is not a file.
                let exists = matches!(e, crate::error::GatewayError::AlreadyExists(_));
                let there = match &how {
                    CreateHow::Unchecked { .. } if exists => ctx.lookup_by_name(&path).await,
                    _ => Ok(None),
                };
                let status = match there.ok().flatten().map(|(fh, _)| fh) {
                    Some(fh) if ctx.handles.is_directory(&fh) => nfs4_status::NFS4ERR_ISDIR,
                    Some(fh) if ctx.handles.is_symlink(&fh) => nfs4_status::NFS4ERR_SYMLINK,
                    _ => write_failure(&e),
                };
                w.write_u32(status);
                status
            }
        }
    } else if claim_is_fh {
        // CLAIM_FH — open the current file handle (no name lookup).
        // Linux pNFS issues this after LOOKUP has already set
        // current_fh; we just bind a new stateid to it.
        tracing::debug!("nfs4 op_open: CLAIM_FH path");
        match state.current_fh {
            // As by name: whoever may not know of it is told what LOOKUP tells them.
            Some(fh) if ctx.handles.kind(&fh).is_some() => match ctx.getattr(&fh).await {
                Ok(_) => {
                    let sid = match sessions.open_file(&user, &owner, fh) {
                        Ok(sid) => sid,
                        Err(status) => return failed(w, status),
                    };
                    state.current_stateid = Some(sid);
                    write_open_resok(&mut w, &sid, false);
                    nfs4_status::NFS4_OK
                }
                Err(e) => {
                    let status = open_failure(&e);
                    w.write_u32(status);
                    status
                }
            },
            _ => {
                tracing::warn!(
                    has_fh = state.current_fh.is_some(),
                    "nfs4 op_open: CLAIM_FH with stale/missing current_fh → NFS4ERR_NOFILEHANDLE",
                );
                w.write_u32(nfs4_status::NFS4ERR_NOFILEHANDLE);
                nfs4_status::NFS4ERR_NOFILEHANDLE
            }
        }
    } else {
        // NOCREATE: open existing file by name.
        tracing::debug!(name = %name, "nfs4 op_open: NOCREATE (lookup) path");
        match ctx.lookup_by_name(&path).await {
            Ok(Some((fh, _attrs))) => {
                let sid = match sessions.open_file(&user, &owner, fh) {
                    Ok(sid) => sid,
                    Err(status) => return failed(w, status),
                };
                state.current_fh = Some(fh);
                state.current_stateid = Some(sid);
                write_open_resok(&mut w, &sid, false);
                nfs4_status::NFS4_OK
            }
            Err(e) => {
                let status = absent_or_retry(&e);
                w.write_u32(status);
                status
            }
            Ok(None) => {
                tracing::debug!(
                    name = %name,
                    "nfs4 op_open: NOCREATE — file not found → NFS4ERR_NOENT",
                );
                w.write_u32(nfs4_status::NFS4ERR_NOENT);
                nfs4_status::NFS4ERR_NOENT
            }
        }
    };

    (status, w.into_bytes())
}

async fn op_close<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    sessions: &SessionManager,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    let _seqid = reader.read_u32().unwrap_or(0);
    let Ok(id) = read_stateid(reader) else {
        return refused(op::CLOSE, nfs4_status::NFS4ERR_BADXDR);
    };

    // Store what was written and not committed before closing the file.
    let mut flush_failed = None;
    if let Some(fh) = state.current_fh {
        match ctx.flush_writes(&fh).await {
            Ok(_) => {}
            Err(e) => {
                let status = io_or_retry(&e);
                tracing::warn!(error = %e, status, "nfs4 CLOSE: buffered writes not stored");
                if status == nfs4_status::NFS4ERR_DELAY {
                    // The open and its buffer stay for the client's retry.
                    let mut w = XdrWriter::new();
                    w.write_u32(op::CLOSE);
                    w.write_u32(status);
                    return (status, w.into_bytes());
                }
                // RFC 8881 §15.2 allows CLOSE no NFS4ERR_IO.
                flush_failed = Some(match e {
                    crate::error::GatewayError::NotFound(_) => nfs4_status::NFS4ERR_STALE,
                    _ => nfs4_status::NFS4ERR_SERVERFAULT,
                });
            }
        }
    }

    let user = state.client.as_ref();
    let closed = user.ok_or(nfs4_status::NFS4ERR_OP_NOT_IN_SESSION);
    if let Err(status) = closed.and_then(|client| sessions.close_file(client, &id)) {
        return refused(op::CLOSE, status);
    }
    state.current_stateid = None;
    if let Some(status) = flush_failed {
        return refused(op::CLOSE, status);
    }
    let mut w = XdrWriter::new();
    w.write_u32(op::CLOSE);
    w.write_u32(nfs4_status::NFS4_OK);
    w.write_opaque_fixed(&[0u8; 16]); // it is closed: no state
    (nfs4_status::NFS4_OK, w.into_bytes())
}

/// The operation is over with `status` and says no more.
pub(crate) fn refused(op_code: u32, status: u32) -> (u32, Vec<u8>) {
    let mut w = XdrWriter::new();
    w.write_u32(op_code);
    w.write_u32(status);
    (status, w.into_bytes())
}

fn read_stateid(reader: &mut XdrReader<'_>) -> io::Result<StateId> {
    let mut id = [0; 16];
    id.copy_from_slice(&reader.read_opaque_fixed(16)?);
    Ok(StateId(id))
}

/// The name of a client or of an owner, which RFC 8881 §3.2 bounds (`NFS4_OPAQUE_LIMIT`):
/// it is kept.
fn read_name(reader: &mut XdrReader<'_>) -> Result<Vec<u8>, u32> {
    let name = reader.read_opaque();
    let name = name.map_err(|_| nfs4_status::NFS4ERR_BADXDR)?;
    if name.len() > 1024 {
        return Err(nfs4_status::NFS4ERR_BADXDR);
    }
    Ok(name)
}

/// What LOCK, LOCKT and LOCKU have alike: `READ_LT` 1, `WRITE_LT` 2, and with 2 more the
/// client would wait for it, which it does by asking again.
fn read_lock_type(reader: &mut XdrReader<'_>) -> io::Result<bool> {
    Ok(matches!(reader.read_u32()?, 2 | 4))
}

/// `LOCK4args` (RFC 8881 §18.10.1).
struct LockArgs {
    write: bool,
    reclaim: bool,
    range: Option<Range>,
    locker: Locker,
}

impl LockArgs {
    fn read(r: &mut XdrReader<'_>) -> Result<Self, u32> {
        let bad = |_| nfs4_status::NFS4ERR_BADXDR;
        let write = read_lock_type(r).map_err(bad)?;
        let reclaim = r.read_bool().map_err(bad)?;
        let range = Range::of(r.read_u64().map_err(bad)?, r.read_u64().map_err(bad)?);
        let locker = if r.read_bool().map_err(bad)? {
            let _open_seqid = r.read_u32().map_err(bad)?;
            let open = read_stateid(r).map_err(bad)?;
            let _lock_seqid = r.read_u32().map_err(bad)?;
            // The client is the one whose session this is (RFC 8881 §18.10.3).
            let _clientid = r.read_u64().map_err(bad)?;
            let owner = read_name(r)?;
            Locker::Open { open, owner }
        } else {
            let lock = read_stateid(r).map_err(bad)?;
            let _lock_seqid = r.read_u32().map_err(bad)?;
            Locker::Lock(lock)
        };
        Ok(Self {
            write,
            reclaim,
            range,
            locker,
        })
    }
}

/// Which file a lock is of, and which client asks: only a file has bytes to lock.
fn to_lock<G: GatewayOps>(
    ctx: &NfsContext<G>,
    state: &CompoundState,
) -> Result<(User, FileHandle, CompositionId), u32> {
    let handle = state.current_fh.ok_or(nfs4_status::NFS4ERR_NOFILEHANDLE)?;
    let file = match ctx.handles.kind(&handle) {
        Some(HandleKind::File(id)) => id,
        Some(HandleKind::Symlink(_)) => return Err(nfs4_status::NFS4ERR_SYMLINK),
        Some(_) => return Err(nfs4_status::NFS4ERR_ISDIR),
        None => return Err(nfs4_status::NFS4ERR_STALE),
    };
    let user = state.client.clone();
    let user = user.ok_or(nfs4_status::NFS4ERR_OP_NOT_IN_SESSION)?;
    Ok((user, handle, file))
}

/// Why a range is not locked. Whose lock is in the way is nobody's business: it is somebody
/// else's, and the client looks only at the range.
fn no_lock(op_code: u32, why: &NoLock) -> (u32, Vec<u8>) {
    let (range, write) = match why {
        NoLock::Status(status) => return refused(op_code, *status),
        NoLock::Held(range, write) => (range, write),
    };
    let (offset, length) = range.on_the_wire();
    let mut w = XdrWriter::new();
    w.write_u32(op_code);
    w.write_u32(nfs4_status::NFS4ERR_DENIED);
    w.write_u64(offset);
    w.write_u64(length);
    w.write_u32(1 + u32::from(*write));
    w.write_u64(0); // clientid
    w.write_opaque(&[]); // owner
    (nfs4_status::NFS4ERR_DENIED, w.into_bytes())
}

async fn op_lock<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    sessions: &SessionManager,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    let no = |status| refused(op::LOCK, status);
    let asked = match LockArgs::read(reader) {
        Ok(asked) => asked,
        Err(status) => return no(status),
    };
    let (user, handle, file) = match to_lock(ctx, state) {
        Ok(of) => of,
        Err(status) => return no(status),
    };
    let Some(range) = asked.range else {
        return no(nfs4_status::NFS4ERR_INVAL);
    };
    if asked.reclaim {
        return no(nfs4_status::NFS4ERR_NO_GRACE);
    }
    // A lock says that somebody reads or writes the file.
    if let Err(e) = ctx.may_lock(&handle, asked.write).await {
        return no(failure_on(ctx, &handle, &e));
    }
    match sessions.lock(&user, (&handle, file), asked.locker, asked.write, range) {
        Ok(id) => with_stateid(op::LOCK, state, id),
        Err(why) => {
            if let NoLock::Held(..) = why {
                look_at_ticket(ctx, sessions, (&user, file), asked.write, range).await;
            }
            no_lock(op::LOCK, &why)
        }
    }
}

/// Whether the ticket of whoever has a lock still counts. If not, the lock gives way a while
/// after this, when the client that wants it asks again.
async fn look_at_ticket<G: GatewayOps>(
    ctx: &NfsContext<G>,
    sessions: &SessionManager,
    (user, file): (&User, CompositionId),
    write: bool,
    range: Range,
) {
    let Some(gss) = &ctx.way().gss else {
        return;
    };
    if let Some(held) = sessions.ticket_in_the_way(user, file, write, range) {
        let at = ctx.way().at;
        if !gss.may_count(&held.ticket, at).await {
            sessions.is_over(&held, at);
        }
    }
}

/// The operation is done, and `id` is what its state is called now.
fn with_stateid(op_code: u32, state: &mut CompoundState, id: StateId) -> (u32, Vec<u8>) {
    state.current_stateid = Some(id);
    let mut w = XdrWriter::new();
    w.write_u32(op_code);
    w.write_u32(nfs4_status::NFS4_OK);
    w.write_opaque_fixed(&id.0);
    (nfs4_status::NFS4_OK, w.into_bytes())
}

/// Whether a range could be locked (RFC 8881 §18.11).
async fn op_lockt<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    sessions: &SessionManager,
    state: &CompoundState,
) -> (u32, Vec<u8>) {
    let read = |r: &mut XdrReader<'_>| {
        let write = read_lock_type(r)?;
        let range = Range::of(r.read_u64()?, r.read_u64()?);
        let _clientid = r.read_u64()?;
        io::Result::Ok((write, range))
    };
    let no = |status| refused(op::LOCKT, status);
    let Ok((write, range)) = read(reader) else {
        return no(nfs4_status::NFS4ERR_BADXDR);
    };
    let owner = match read_name(reader) {
        Ok(owner) => owner,
        Err(status) => return no(status),
    };
    let (user, handle, file) = match to_lock(ctx, state) {
        Ok(of) => of,
        Err(status) => return no(status),
    };
    let Some(range) = range else {
        return no(nfs4_status::NFS4ERR_INVAL);
    };
    if let Err(e) = ctx.may_lock(&handle, write).await {
        return no(failure_on(ctx, &handle, &e));
    }
    match sessions.could_lock(&user, file, &owner, write, range) {
        Ok(()) => refused(op::LOCKT, nfs4_status::NFS4_OK),
        Err(why) => no_lock(op::LOCKT, &why),
    }
}

/// A range is free again (RFC 8881 §18.12). Whoever holds a lock may give it back, whatever
/// else they may still do with the file.
fn op_locku<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    sessions: &SessionManager,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    let read = |r: &mut XdrReader<'_>| {
        let _type = r.read_u32()?;
        let _seqid = r.read_u32()?;
        let lock = read_stateid(r)?;
        io::Result::Ok((lock, Range::of(r.read_u64()?, r.read_u64()?)))
    };
    let no = |status| refused(op::LOCKU, status);
    let Ok((lock, range)) = read(reader) else {
        return no(nfs4_status::NFS4ERR_BADXDR);
    };
    let (user, _, file) = match to_lock(ctx, state) {
        Ok(of) => of,
        Err(status) => return no(status),
    };
    let Some(range) = range else {
        return no(nfs4_status::NFS4ERR_INVAL);
    };
    match sessions.unlock(&user, file, &lock, range) {
        Ok(id) => with_stateid(op::LOCKU, state, id),
        Err(status) => no(status),
    }
}

/// Which of its states the server still has for the client (RFC 8881 §18.48).
fn op_test_stateid(
    reader: &mut XdrReader<'_>,
    sessions: &SessionManager,
    state: &CompoundState,
) -> (u32, Vec<u8>) {
    let no = |status| refused(op::TEST_STATEID, status);
    let read = |r: &mut XdrReader<'_>| {
        let asked = r.read_u32()?;
        let mut ids = Vec::new();
        for _ in 0..asked {
            ids.push(read_stateid(r)?);
        }
        io::Result::Ok(ids)
    };
    let Ok(ids) = read(reader) else {
        return no(nfs4_status::NFS4ERR_BADXDR);
    };
    let Some(user) = &state.client else {
        return no(nfs4_status::NFS4ERR_OP_NOT_IN_SESSION);
    };
    let mut w = XdrWriter::new();
    w.write_u32(op::TEST_STATEID);
    w.write_u32(nfs4_status::NFS4_OK);
    w.write_u32(u32::try_from(ids.len()).unwrap_or(u32::MAX));
    for id in ids {
        let known = sessions.knows(user, &id);
        w.write_u32(known.err().unwrap_or(nfs4_status::NFS4_OK));
    }
    (nfs4_status::NFS4_OK, w.into_bytes())
}

/// The client has the file open for less than before (RFC 8881 §18.18).
fn op_open_downgrade(
    reader: &mut XdrReader<'_>,
    sessions: &SessionManager,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    let read = |r: &mut XdrReader<'_>| {
        let id = read_stateid(r)?;
        let _seqid = r.read_u32()?;
        let _access = r.read_u32()?;
        let _deny = r.read_u32()?;
        io::Result::Ok(id)
    };
    let id = read(reader).map_err(|_| nfs4_status::NFS4ERR_BADXDR);
    let client = state.client.as_ref();
    let client = client.ok_or(nfs4_status::NFS4ERR_OP_NOT_IN_SESSION);
    match id.and_then(|id| sessions.downgrade(client?, &id)) {
        Ok(id) => with_stateid(op::OPEN_DOWNGRADE, state, id),
        Err(status) => refused(op::OPEN_DOWNGRADE, status),
    }
}

fn op_free_stateid(
    reader: &mut XdrReader<'_>,
    sessions: &SessionManager,
    state: &CompoundState,
) -> (u32, Vec<u8>) {
    let freed = match (read_stateid(reader), &state.client) {
        (Err(_), _) => Err(nfs4_status::NFS4ERR_BADXDR),
        (_, None) => Err(nfs4_status::NFS4ERR_OP_NOT_IN_SESSION),
        (Ok(id), Some(client)) => sessions.free(client, &id),
    };
    refused(
        op::FREE_STATEID,
        freed.err().unwrap_or(nfs4_status::NFS4_OK),
    )
}

async fn op_lookup<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    let name = reader.read_string().unwrap_or_default();

    let mut w = XdrWriter::new();
    w.write_u32(op::LOOKUP);

    // Namespace-name alias (Phase 15c.2): from the pseudo-root,
    // LOOKUP("default") descends into the namespace root. This
    // satisfies `mount.nfs4 server:/default` without triggering the
    // kernel's loop-detection (different fileids for /, /default).
    if name == "default"
        && state
            .current_fh
            .is_some_and(|fh| ctx.handles.is_pseudo_root(&fh))
    {
        let ns_root = ctx.handles.root_handle();
        state.current_fh = Some(ns_root);
        w.write_u32(nfs4_status::NFS4_OK);
        return (nfs4_status::NFS4_OK, w.into_bytes());
    }

    let path = match path_in(ctx, state.current_fh, &name).await {
        Ok(path) => path,
        Err(status) => return failed(w, status),
    };

    let status = match ctx.lookup_by_name(&path).await {
        Ok(Some((fh, _attrs))) => {
            state.current_fh = Some(fh);
            w.write_u32(nfs4_status::NFS4_OK);
            nfs4_status::NFS4_OK
        }
        Err(e) => {
            let status = absent_or_retry(&e);
            w.write_u32(status);
            status
        }
        Ok(None) => {
            w.write_u32(nfs4_status::NFS4ERR_NOENT);
            nfs4_status::NFS4ERR_NOENT
        }
    };

    (status, w.into_bytes())
}

async fn op_remove<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &CompoundState,
) -> (u32, Vec<u8>) {
    let name = reader.read_string().unwrap_or_default();

    let mut w = XdrWriter::new();
    w.write_u32(op::REMOVE);

    let path = match path_in(ctx, state.current_fh, &name).await {
        Ok(path) => path,
        Err(status) => return failed(w, status),
    };

    let status = match ctx.remove_file(&path).await {
        Ok(()) => {
            w.write_u32(nfs4_status::NFS4_OK);
            // change_info4 cinfo { bool atomic; uint64 before; uint64 after; }
            // RFC 7530 §16.25.4 + §3.3.3. Same wire bug as #53's CREATE
            // path — emitting just `bool false` here mis-aligns the
            // COMPOUND reply by 16 bytes; the kernel surfaces it as
            // EIO on `unlink(2)`. fio --direct=1's filesetup phase
            // calls unlink() on its layout file, which got us the
            // initial #65 "wedge" symptom.
            w.write_bool(false); // atomic
            w.write_u64(0); // before changeid4
            w.write_u64(0); // after  changeid4
            nfs4_status::NFS4_OK
        }
        Err(e) => {
            let status = absent_or_retry(&e);
            w.write_u32(status);
            status
        }
    };

    (status, w.into_bytes())
}

async fn op_readdir<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &CompoundState,
) -> (u32, Vec<u8>) {
    // Consume READDIR4args: cookie(u64) + cookieverf(8 bytes) + dircount(u32) + maxcount(u32) + attr_request(bitmap).
    let _cookie = reader.read_u64().unwrap_or(0);
    let _cookieverf = reader.read_opaque_fixed(8).unwrap_or_default();
    let _dircount = reader.read_u32().unwrap_or(0);
    let _maxcount = reader.read_u32().unwrap_or(0);
    let _attr_request = read_bitmap(reader);

    let mut w = XdrWriter::new();
    w.write_u32(op::READDIR);
    // RFC 8881 §18.26.4: READDIR with no current filehandle is
    // NFS4ERR_NOFILEHANDLE. Distinct from NFS4ERR_BADHANDLE (handle
    // malformed) and NFS4ERR_NOTDIR (handle is a regular file).
    let Some(dir) = state.current_fh else {
        return failed(w, nfs4_status::NFS4ERR_NOFILEHANDLE);
    };
    let entries = match ctx.readdir(&dir).await {
        Ok(entries) => entries,
        Err(e) => return failed(w, path_failure(&e)),
    };
    w.write_u32(nfs4_status::NFS4_OK);
    w.write_opaque_fixed(&[0u8; 8]); // cookieverf

    // RFC 8881 §18.26.3 — entry4 is `cookie + name + fattr4 +
    // nextentry*`. fattr4 is `bitmap4 attrmask + opaque attr_vals`.
    // The previous encoding emitted only the bitmap count (no
    // attr_vals opaque length prefix), which made the kernel
    // mis-parse the linked-list and silently drop every entry —
    // the Phase 15c.3 ls-empty bug.
    for (i, entry) in entries.iter().enumerate() {
        w.write_bool(true); // nextentry pointer = present
        w.write_u64((i + 1) as u64); // cookie
        w.write_string(&entry.name);
        // fattr4: minimal valid encoding — empty attrmask + empty
        // attr_vals. Both must be on the wire; missing the
        // attr_vals opaque length prefix de-aligns the decoder.
        w.write_u32(0); // attrmask bitmap word count
        w.write_opaque(&[]); // attr_vals (length-prefix = 0)
    }
    w.write_bool(false); // nextentry pointer = absent (end of list)
    w.write_bool(true); // dirlist4.eof

    (nfs4_status::NFS4_OK, w.into_bytes())
}

// --- F2: New NFSv4 operation handlers ---

async fn op_access<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &CompoundState,
) -> (u32, Vec<u8>) {
    let requested = reader.read_u32().unwrap_or(0x3F);

    let mut w = XdrWriter::new();
    w.write_u32(op::ACCESS);

    let Some(fh) = &state.current_fh else {
        w.write_u32(nfs4_status::NFS4ERR_BADHANDLE);
        return (nfs4_status::NFS4ERR_BADHANDLE, w.into_bytes());
    };

    // Pseudo-root: synthetic directory; grant lookup+execute (read
    // for traversal). The kernel needs this to be answerable so it
    // can enter the mount root.
    if ctx.handles.is_pseudo_root(fh) {
        const ACCESS_READ: u32 = 0x01;
        const ACCESS_LOOKUP: u32 = 0x02;
        const ACCESS_EXECUTE: u32 = 0x20;
        let granted = ACCESS_READ | ACCESS_LOOKUP | ACCESS_EXECUTE;
        w.write_u32(nfs4_status::NFS4_OK);
        w.write_u32(requested & granted); // supported
        w.write_u32(requested & granted); // access
        return (nfs4_status::NFS4_OK, w.into_bytes());
    }

    use crate::error::GatewayError as E;
    let granted = match ctx.access(fh).await {
        // They made it or changed it, so that it is there is no secret. They may do nothing with it.
        Err(E::NotFound(_) | E::AccessDenied) if state.changed == Some(*fh) => Ok(0),
        granted => granted,
    };
    let status = match granted {
        Ok(granted) => {
            w.write_u32(nfs4_status::NFS4_OK);
            // What this server can tell of, not what it grants (RFC 8881 §18.1.3).
            w.write_u32(requested & crate::nfs_ops::ACCESS_ALL); // supported
            w.write_u32(requested & granted); // access
            nfs4_status::NFS4_OK
        }
        Err(e) => {
            let status = match ctx.handles.kind(fh) {
                Some(_) => open_failure(&e),
                None => nfs4_status::NFS4ERR_BADHANDLE,
            };
            w.write_u32(status);
            status
        }
    };

    (status, w.into_bytes())
}

async fn op_setattr<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    // stateid + attrmask + attr_vals
    let _stateid = reader.read_opaque_fixed(16).unwrap_or_default();
    let asked = read_fattr4(reader);

    let mut w = XdrWriter::new();
    w.write_u32(op::SETATTR);
    let mut set = [0_u32; 2];
    let status = match (state.current_fh, asked) {
        (None, _) => nfs4_status::NFS4ERR_BADHANDLE,
        (_, Err(status)) => status,
        (Some(fh), Ok(asked)) => {
            let set = set_attributes(ctx, &fh, asked, &mut set).await;
            if set.is_ok() {
                state.changed = Some(fh);
            }
            set.err().unwrap_or(nfs4_status::NFS4_OK)
        }
    };
    w.write_u32(status);
    // attrsset: what was set, also before an error (RFC 8881 §18.30.3).
    write_attrset(&mut w, &set);

    (status, w.into_bytes())
}

/// A `bitmap4` without the words at its end that say nothing.
fn write_attrset(w: &mut XdrWriter, set: &[u32]) {
    let words = set.len() - set.iter().rev().take_while(|word| **word == 0).count();
    w.write_u32(u32::try_from(words).unwrap_or(0));
    set.iter().take(words).for_each(|word| w.write_u32(*word));
}

/// Set what is asked for, one after the other. Whoever gives a file away can do nothing
/// after that, so the owner is last.
async fn set_attributes<G: GatewayOps>(
    ctx: &NfsContext<G>,
    fh: &FileHandle,
    mut asked: Asked,
    set: &mut [u32; 2],
) -> Result<(), u32> {
    // What is shown already need not be set, and needs no right. Whoever is not told who it
    // is cannot say that. A client that has no names sends a number: that is of its own
    // machine and means nobody here, and the client is to use names from then on.
    let mut new = (None, None);
    if asked.owner.is_some() || asked.group.is_some() {
        let now = ctx.getattr(fh).await.map_err(|e| write_failure(&e))?;
        let now = whose(&now);
        let shown = |asked: &str, now: &str| {
            asked != SOMEBODY && (asked == now || (asked == "0" && now == NOT_NAMED))
        };
        let named =
            |asked: Option<String>, now: &str| match asked.filter(|asked| !shown(asked, now)) {
                None => Ok(None),
                Some(name) => nfs4_acl::read_name(&name)
                    .map(Some)
                    .map_err(|_| nfs4_status::NFS4ERR_BADOWNER),
            };
        let owner = asked.owner.as_deref().is_some_and(|to| shown(to, &now.0));
        let group = asked.group.as_deref().is_some_and(|to| shown(to, &now.1));
        new = (named(asked.owner, &now.0)?, named(asked.group, &now.1)?);
        set[1] |= u32::from(owner) << fattr4::OWNER_W1;
        set[1] |= u32::from(group) << fattr4::OWNER_GROUP_W1;
    }
    let only_times = asked.acl.is_none()
        && asked.mode.is_none()
        && asked.size.is_none()
        && new == (None, None)
        && *set == [0; 2];
    // What follows can take from who asks what this needs.
    if asked.size.is_some() || only_times {
        let done = ctx.setattr(fh, None, asked.size).await;
        done.map_err(|e| failure_on(ctx, fh, &e))?;
        set[0] |= u32::from(asked.size.is_some()) << fattr4::SIZE;
    }
    if let Some(acl) = asked.acl {
        ctx.set_acl(fh, &acl).await.map_err(|e| acl_failure(&e))?;
        set[0] |= 1 << fattr4::ACL;
        // The mode comes before it (RFC 8881 §6.4.1.3), and nothing of that is left.
        set[1] |= u32::from(asked.mode.take().is_some()) << fattr4::MODE_W1;
    }
    if let Some((issuer, name)) = new.1 {
        let to = NewRights::Group { issuer, name };
        let done = ctx.change_rights(fh, to, None).await;
        done.map_err(|e| attributes_failure(&e))?;
        set[1] |= 1 << fattr4::OWNER_GROUP_W1;
    }
    if let Some(mode) = asked.mode {
        let done = ctx.setattr(fh, Some(mode), None).await;
        done.map_err(|e| attributes_failure(&e))?;
        set[1] |= 1 << fattr4::MODE_W1;
    }
    if let Some((issuer, subject)) = new.0 {
        let groups = Groups::Unknown;
        let to = NewRights::Owner(Identity {
            issuer,
            subject,
            groups,
        });
        let done = ctx.change_rights(fh, to, None).await;
        done.map_err(|e| attributes_failure(&e))?;
        set[1] |= 1 << fattr4::OWNER_W1;
    }
    Ok(())
}

/// RFC 8881 §18.26: from the saved filehandle's directory to the current one's.
async fn op_rename<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &CompoundState,
) -> (u32, Vec<u8>) {
    let old_name = reader.read_string().unwrap_or_default();
    let new_name = reader.read_string().unwrap_or_default();

    let mut w = XdrWriter::new();
    w.write_u32(op::RENAME);

    let from = match path_in(ctx, state.saved_fh, &old_name).await {
        Ok(path) => path,
        Err(status) => return failed(w, status),
    };
    let to = match path_in(ctx, state.current_fh, &new_name).await {
        Ok(path) => path,
        Err(status) => return failed(w, status),
    };

    let status = match ctx.rename_file(&from, &to).await {
        Ok(()) => {
            w.write_u32(nfs4_status::NFS4_OK);
            // RENAME4resok: source_cinfo (change_info4) + target_cinfo
            // (change_info4). RFC 7530 §16.30.4. Same #53-shape wire
            // bug as REMOVE / LINK — must emit 20 bytes per cinfo,
            // not 4.
            w.write_bool(false); // source cinfo: atomic
            w.write_u64(0); //                before
            w.write_u64(0); //                after
            w.write_bool(false); // target cinfo: atomic
            w.write_u64(0); //                before
            w.write_u64(0); //                after
            nfs4_status::NFS4_OK
        }
        Err(e) => {
            let status = match e {
                crate::error::GatewayError::InvalidArgument(_) => nfs4_status::NFS4ERR_INVAL,
                // RFC 8881 §18.26.3, of a file and a directory.
                crate::error::GatewayError::IsADirectory
                | crate::error::GatewayError::NotADirectory => nfs4_status::NFS4ERR_EXIST,
                e => absent_or_retry(&e),
            };
            w.write_u32(status);
            status
        }
    };

    (status, w.into_bytes())
}

/// The log gives an object one name, so there is nothing a hard link could be
/// (ADR-013, "Hard links are not built"). `LINK_SUPPORT` says so too.
fn op_link(reader: &mut XdrReader<'_>) -> (u32, Vec<u8>) {
    let _new_name = reader.read_string();
    let mut w = XdrWriter::new();
    w.write_u32(op::LINK);
    w.write_u32(nfs4_status::NFS4ERR_NOTSUPP);
    (nfs4_status::NFS4ERR_NOTSUPP, w.into_bytes())
}

async fn op_readlink<G: GatewayOps>(ctx: &NfsContext<G>, state: &CompoundState) -> (u32, Vec<u8>) {
    let mut w = XdrWriter::new();
    w.write_u32(op::READLINK);

    let Some(fh) = &state.current_fh else {
        w.write_u32(nfs4_status::NFS4ERR_BADHANDLE);
        return (nfs4_status::NFS4ERR_BADHANDLE, w.into_bytes());
    };

    let status = match ctx.readlink(fh).await {
        Ok(target) => {
            w.write_u32(nfs4_status::NFS4_OK);
            w.write_string(&target);
            nfs4_status::NFS4_OK
        }
        Err(e) => {
            let status = match e {
                // RFC 8881 §18.24.4: it is no symlink.
                crate::error::GatewayError::InvalidArgument(_) => nfs4_status::NFS4ERR_INVAL,
                e => open_failure(&e),
            };
            w.write_u32(status);
            status
        }
    };

    (status, w.into_bytes())
}

async fn op_create<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &mut CompoundState,
) -> (u32, Vec<u8>) {
    let obj_type = reader.read_u32().unwrap_or(1); // NF4REG=1, NF4DIR=2, NF4LNK=5
                                                   // For symlinks, read the linkdata.
    let linkdata = if obj_type == 5 {
        reader.read_string().unwrap_or_default()
    } else {
        String::new()
    };
    let name = reader.read_string().unwrap_or_default();
    let asked = read_making(reader);

    let mut w = XdrWriter::new();
    w.write_u32(op::CREATE);
    let mode = match asked {
        Ok(asked) => asked.mode,
        Err(status) => return failed(w, status),
    };

    // CREATE4resok wire encoding helper (RFC 7530 §16.4 + §3.3.3):
    //   change_info4 cinfo { bool atomic; uint64 before; uint64 after; }
    //   bitmap4      attrset { uint32 count; uint32 words<count>; }
    //
    // Closes #53: pre-fix the three branches below wrote just a 4-byte
    // `bool false` instead of the full 20-byte change_info4. The kernel
    // decoder then read the next 16 bytes (attrsset + downstream
    // COMPOUND content) as the missing two u64s, mis-parsed the rest
    // of the response, and surfaced the failure as EIO at the syscall
    // (`ln -s ...` returned "Input/output error"). NF4REG also had the
    // bug but Linux uses OPEN+OPEN_FLAG_CREATE for regular-file
    // creation, so it never triggered in practice — fix all three
    // arms for safety.
    let write_create_resok = |w: &mut XdrWriter| {
        w.write_u32(nfs4_status::NFS4_OK);
        // cinfo: atomic=false (in-memory store gives no atomicity
        // guarantee across the create + readdir), before/after=0
        // (changeid4 sentinel; spec allows arbitrary values when the
        // server doesn't track per-directory mtime as a monotonic
        // counter — the kernel uses these for cache-coherence hints,
        // not correctness).
        w.write_bool(false); // atomic
        w.write_u64(0); // before changeid4
        w.write_u64(0); // after  changeid4
        w.write_u32(0); // attrset: the client does not read it
    };

    let path = match path_in(ctx, state.current_fh, &name).await {
        Ok(path) => path.with_mode(mode),
        Err(status) => return failed(w, status),
    };

    let status = match obj_type {
        2 => {
            // Directory
            match ctx.mkdir(&path).await {
                Ok((fh, _)) => {
                    state.current_fh = Some(fh);
                    state.changed = Some(fh);
                    write_create_resok(&mut w);
                    nfs4_status::NFS4_OK
                }
                Err(e) => {
                    let status = write_failure(&e);
                    w.write_u32(status);
                    status
                }
            }
        }
        5 => {
            // Symlink (NF4LNK) — closes #53.
            match ctx.symlink(&path, &linkdata).await {
                Ok((fh, _)) => {
                    state.current_fh = Some(fh);
                    state.changed = Some(fh);
                    write_create_resok(&mut w);
                    nfs4_status::NFS4_OK
                }
                Err(e) => {
                    let status = write_failure(&e);
                    w.write_u32(status);
                    status
                }
            }
        }
        _ => {
            // Regular file or unsupported — pending fh (no
            // composition until first WRITE+COMMIT).
            match ctx.open_or_create(&path, CreateHow::Guarded).await {
                Ok(fh) => {
                    state.current_fh = Some(fh);
                    state.changed = Some(fh);
                    write_create_resok(&mut w);
                    nfs4_status::NFS4_OK
                }
                Err(e) => {
                    let status = write_failure(&e);
                    w.write_u32(status);
                    status
                }
            }
        }
    };

    (status, w.into_bytes())
}

async fn op_commit<G: GatewayOps>(
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
    state: &CompoundState,
) -> (u32, Vec<u8>) {
    // RFC 8881 §18.3 COMMIT4args: offset(8) + count(4). All of the file is
    // stored, whatever the range.
    let _offset = reader.read_u64().unwrap_or(0);
    let _count = reader.read_u32().unwrap_or(0);

    let mut w = XdrWriter::new();
    w.write_u32(op::COMMIT);
    let Some(fh) = state.current_fh else {
        w.write_u32(nfs4_status::NFS4ERR_NOFILEHANDLE);
        return (nfs4_status::NFS4ERR_NOFILEHANDLE, w.into_bytes());
    };
    let status = match ctx.commit_writes(&fh).await {
        Ok(()) => nfs4_status::NFS4_OK,
        Err(e) => write_failure(&e),
    };
    w.write_u32(status);
    if status == nfs4_status::NFS4_OK {
        w.write_opaque_fixed(&ctx.write_verifier());
    }
    (status, w.into_bytes())
}

async fn op_putfh(reader: &mut XdrReader<'_>, state: &mut CompoundState) -> (u32, Vec<u8>) {
    let mut w = XdrWriter::new();
    w.write_u32(op::PUTFH);

    // RFC 8881 §13.1: a truncated op body — here, the nfs_fh4 opaque
    // is missing entirely — is NFS4ERR_BADXDR, NOT NFS4ERR_BADHANDLE.
    // The previous `unwrap_or_default()` masked the wire fault as
    // an empty file-handle, conflating two distinct error semantics.
    let fh_bytes = match reader.read_opaque() {
        Ok(b) => b,
        Err(_) => {
            w.write_u32(nfs4_status::NFS4ERR_BADXDR);
            return (nfs4_status::NFS4ERR_BADXDR, w.into_bytes());
        }
    };

    let status = if fh_bytes.len() == 32 {
        let mut fh = [0u8; 32];
        fh.copy_from_slice(&fh_bytes);
        state.current_fh = Some(fh);
        w.write_u32(nfs4_status::NFS4_OK);
        nfs4_status::NFS4_OK
    } else {
        w.write_u32(nfs4_status::NFS4ERR_BADHANDLE);
        nfs4_status::NFS4ERR_BADHANDLE
    };

    (status, w.into_bytes())
}

async fn op_savefh(state: &mut CompoundState) -> (u32, Vec<u8>) {
    let mut w = XdrWriter::new();
    w.write_u32(op::SAVEFH);

    let status = if let Some(fh) = state.current_fh {
        state.saved_fh = Some(fh);
        w.write_u32(nfs4_status::NFS4_OK);
        nfs4_status::NFS4_OK
    } else {
        w.write_u32(nfs4_status::NFS4ERR_BADHANDLE);
        nfs4_status::NFS4ERR_BADHANDLE
    };

    (status, w.into_bytes())
}

async fn op_restorefh(state: &mut CompoundState) -> (u32, Vec<u8>) {
    let mut w = XdrWriter::new();
    w.write_u32(op::RESTOREFH);

    let status = if let Some(fh) = state.saved_fh {
        state.current_fh = Some(fh);
        w.write_u32(nfs4_status::NFS4_OK);
        nfs4_status::NFS4_OK
    } else {
        w.write_u32(nfs4_status::NFS4ERR_BADHANDLE);
        nfs4_status::NFS4ERR_BADHANDLE
    };

    (status, w.into_bytes())
}

pub(crate) async fn op_reclaim_complete(reader: &mut XdrReader<'_>) -> (u32, Vec<u8>) {
    let _one_fs = reader.read_bool().unwrap_or(false);

    let mut w = XdrWriter::new();
    w.write_u32(op::RECLAIM_COMPLETE);
    w.write_u32(nfs4_status::NFS4_OK);
    (nfs4_status::NFS4_OK, w.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::GatewayError;
    use crate::mem_gateway::InMemoryGateway;
    use crate::nfs::NfsGateway;
    use crate::nfs4_state::{ShownAs, Way};
    use crate::nfs_gss::{Gss, Shown, Ticket, Tickets};
    use crate::nfs_ops::NfsContext;
    use crate::nfs_pass::NoPass;
    use kiseki_chunk::store::ChunkStore;
    use kiseki_common::ids::{NamespaceId, OrgId};
    use kiseki_common::rights::Requester;
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_crypto::keys::SystemMasterKey;
    use std::sync::{Arc, Mutex};

    fn test_ctx() -> NfsContext<InMemoryGateway> {
        let master_key = SystemMasterKey::new([0u8; 32], KeyEpoch(1));
        let tenant = OrgId(uuid::Uuid::nil());
        let ns = NamespaceId(uuid::Uuid::from_u128(1));
        let store = CompositionStore::new();
        store.add_namespace(kiseki_composition::namespace::Namespace {
            id: ns,
            tenant_id: tenant,
            shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),

            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        let gw = InMemoryGateway::new(
            store,
            kiseki_chunk::arc_async(ChunkStore::new()),
            master_key,
        );
        let nfs_gw = NfsGateway::new(gw);
        NfsContext::new(
            nfs_gw,
            kiseki_common::rights::Requester::unidentified(tenant),
            ns,
        )
    }

    /// Whoever has no identity.
    fn nobody() -> By {
        test_ctx().by()
    }

    /// A client with a session.
    fn a_client(sessions: &SessionManager) -> User {
        let (client, _) = sessions.client(&nobody(), b"client", [1; 8]).unwrap();
        sessions.create_session(&nobody(), client, 1).unwrap();
        User::new(client, nobody())
    }

    fn test_sessions() -> SessionManager {
        SessionManager::new()
    }

    // ---------- EXCHANGE_ID (§18.35) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn exchange_id_returns_ok_with_client_id() {
        let sessions = test_sessions();
        let mut body = XdrWriter::new();
        body.write_opaque_fixed(&[0u8; 8]); // verifier
        body.write_opaque(b"test-client"); // owner_id
        body.write_u32(0); // flags
        body.write_u32(0); // state_protect (SP4_NONE)
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (status, result) = op_exchange_id(&mut reader, &sessions, &nobody()).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        let mut r = XdrReader::new(&result);
        let op_code = r.read_u32().unwrap();
        assert_eq!(op_code, op::EXCHANGE_ID);
        let st = r.read_u32().unwrap();
        assert_eq!(st, nfs4_status::NFS4_OK);
        let client_id = r.read_u64().unwrap();
        assert_ne!(client_id, 0, "client_id should be non-zero");
        let _seqid = r.read_u32().unwrap();
        let flags = r.read_u32().unwrap();
        // RFC 8881 §18.35.4: a client without a session is not confirmed.
        assert_eq!(flags & 0x8000_0000, 0, "CONFIRMED_R");
        let _state_protect = r.read_u32().unwrap();
        let _minor_id = r.read_u64().unwrap();
        let major_id = r.read_opaque().unwrap();
        assert!(!major_id.is_empty(), "server major_id should be present");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn exchange_id_tells_clients_and_their_starts_apart() {
        let sessions = test_sessions();

        let make_exchange = async |name: &[u8], start: u8| {
            let mut body = XdrWriter::new();
            body.write_opaque_fixed(&[start; 8]);
            body.write_opaque(name);
            body.write_u32(0);
            body.write_u32(0);
            let bytes = body.into_bytes();
            let mut reader = XdrReader::new(&bytes);
            let (_, result) = op_exchange_id(&mut reader, &sessions, &nobody()).await;
            let mut r = XdrReader::new(&result);
            r.read_u32().unwrap(); // op
            r.read_u32().unwrap(); // status
            r.read_u64().unwrap() // client_id
        };

        let id = make_exchange(b"client", 0).await;
        assert_ne!(id, make_exchange(b"other", 0).await);
        // RFC 8881 §18.35.4, case 2: it asks again, having had no answer.
        assert_eq!(id, make_exchange(b"client", 0).await);
        assert_ne!(id, make_exchange(b"client", 1).await);
    }

    // ---------- CREATE_SESSION (§18.36) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn create_session_returns_ok_with_session_id() {
        let sessions = test_sessions();
        let (client_id, _) = sessions.client(&nobody(), b"client", [1; 8]).unwrap();

        let mut body = XdrWriter::new();
        body.write_u64(client_id);
        body.write_u32(1); // sequence
        body.write_u32(0); // flags
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (status, result) = op_create_session(&mut reader, &sessions, &nobody()).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        let mut r = XdrReader::new(&result);
        let op_code = r.read_u32().unwrap();
        assert_eq!(op_code, op::CREATE_SESSION);
        let st = r.read_u32().unwrap();
        assert_eq!(st, nfs4_status::NFS4_OK);
        let session_id = r.read_opaque_fixed(16).unwrap();
        assert_eq!(session_id.len(), 16, "session_id should be 16 bytes");
        let _seqid = r.read_u32().unwrap();
        let _flags = r.read_u32().unwrap();
        // fore channel attrs
        let _headerpad = r.read_u32().unwrap();
        let _maxreq = r.read_u32().unwrap();
        let _maxresp = r.read_u32().unwrap();
        let _maxresp_cached = r.read_u32().unwrap();
        let maxops = r.read_u32().unwrap();
        assert!(maxops > 0, "maxops should be positive");
        let maxreqs = r.read_u32().unwrap();
        assert!(maxreqs > 0, "maxreqs should be positive");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_session_produces_distinct_ids() {
        let sessions = test_sessions();
        let (cid, _) = sessions.client(&nobody(), b"client", [1; 8]).unwrap();

        let create = async |s: &SessionManager, number| {
            let mut body = XdrWriter::new();
            body.write_u64(cid);
            body.write_u32(number);
            body.write_u32(0);
            let bytes = body.into_bytes();
            let mut reader = XdrReader::new(&bytes);
            let (_, result) = op_create_session(&mut reader, s, &nobody()).await;
            let mut r = XdrReader::new(&result);
            r.read_u32().unwrap(); // op
            r.read_u32().unwrap(); // status
            r.read_opaque_fixed(16).unwrap()
        };

        let sid1 = create(&sessions, 1).await;
        let sid2 = create(&sessions, 2).await;
        assert_ne!(
            sid1, sid2,
            "session_ids should be cryptographically distinct"
        );
    }

    // ---------- SEQUENCE (§18.46) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn sequence_valid_session_returns_ok() {
        let sessions = test_sessions();
        let (cid, _) = sessions.client(&nobody(), b"client", [1; 8]).unwrap();
        let session_id = sessions.create_session(&nobody(), cid, 1).unwrap();

        let mut body = XdrWriter::new();
        body.write_opaque_fixed(&session_id);
        body.write_u32(1); // sequenceid
        body.write_u32(0); // slotid
        body.write_u32(7); // highest_slotid
        body.write_bool(false); // cachethis
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let begun = op_sequence(&mut reader, &sessions, &nobody(), (0, 1));
        let Ok(Sequence::New(_turn, result)) = begun else {
            panic!("a new call is to be done");
        };

        let mut r = XdrReader::new(&result);
        let _op = r.read_u32().unwrap();
        let st = r.read_u32().unwrap();
        assert_eq!(st, nfs4_status::NFS4_OK);
        let ret_sid = r.read_opaque_fixed(16).unwrap();
        assert_eq!(ret_sid, session_id);
        let seqid = r.read_u32().unwrap();
        assert_eq!(seqid, 1);
        let slotid = r.read_u32().unwrap();
        assert_eq!(slotid, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sequence_invalid_session_returns_badsession() {
        let sessions = test_sessions();
        let fake_sid = [0xABu8; 16];

        let mut body = XdrWriter::new();
        body.write_opaque_fixed(&fake_sid);
        body.write_u32(1);
        body.write_u32(0);
        body.write_u32(0);
        body.write_bool(false);
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let begun = op_sequence(&mut reader, &sessions, &nobody(), (0, 1));
        assert_eq!(begun.err(), Some(nfs4_status::NFS4ERR_BADSESSION));
    }

    // ---------- PUTROOTFH (§18.24) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn putrootfh_sets_current_filehandle() {
        let ctx = test_ctx();
        let mut state = CompoundState {
            current_fh: None,
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: None,
        };

        let (status, _) = op_putrootfh(&ctx, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);
        assert!(
            state.current_fh.is_some(),
            "current_fh should be set after PUTROOTFH"
        );

        // Phase 15c.2: PUTROOTFH now returns the pseudo-root, not
        // the namespace root. The pseudo-root is registered (so
        // GETATTR/ACCESS resolve), and `LOOKUP("default")` from
        // pseudo-root descends into the namespace root.
        let pseudo_root = ctx.handles.pseudo_root_handle();
        assert_eq!(state.current_fh.unwrap(), pseudo_root);
        assert!(ctx.handles.is_pseudo_root(&pseudo_root));
    }

    // ---------- GETATTR (§18.9) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn getattr_root_returns_dir_type() {
        let ctx = test_ctx();
        let state = CompoundState {
            current_fh: Some(ctx.handles.root_handle()),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: None,
        };

        // Request bitmap: TYPE (bit 1) + SIZE (bit 4) = 0x12.
        let mut body = XdrWriter::new();
        body.write_u32(1); // bitmap count
        body.write_u32((1u32 << 1) | (1u32 << 4));
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (status, result) = op_getattr(&mut reader, &ctx, &state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        let mut r = XdrReader::new(&result);
        let _op = r.read_u32().unwrap();
        let st = r.read_u32().unwrap();
        assert_eq!(st, nfs4_status::NFS4_OK);
        let bm_count = r.read_u32().unwrap();
        assert_eq!(
            bm_count, 1,
            "single-word bitmap when only word0 attrs are set"
        );
        let bm0 = r.read_u32().unwrap();
        assert_eq!(
            bm0,
            (1u32 << 1) | (1u32 << 4),
            "result bitmap echoes request"
        );
        let attr_bytes = r.read_opaque().unwrap();
        // TYPE (u32) + SIZE (u64) = 12 bytes.
        assert_eq!(attr_bytes.len(), 12);
        let mut ar = XdrReader::new(&attr_bytes);
        let ftype = ar.read_u32().unwrap();
        assert_eq!(ftype, 2, "root type should be NF4DIR (2)");
        let size = ar.read_u64().unwrap();
        assert!(size > 0, "root size should be reported");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn getattr_no_filehandle_returns_nofilehandle() {
        let ctx = test_ctx();
        let state = CompoundState {
            current_fh: None,
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: None,
        };

        let mut body = XdrWriter::new();
        body.write_u32(0); // no bitmap
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (status, _) = op_getattr(&mut reader, &ctx, &state).await;
        // RFC 8881 §18.7.4: GETATTR with no current_fh is NOFILEHANDLE,
        // not BADHANDLE.
        assert_eq!(status, nfs4_status::NFS4ERR_NOFILEHANDLE);
    }

    // ---------- WRITE (§18.38) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn write_returns_ok_with_count_and_file_sync() {
        let ctx = test_ctx();
        let sessions = test_sessions();
        let file = ctx.open_or_create("f", CreateHow::Guarded).await.unwrap();
        let mut state = CompoundState {
            current_fh: Some(file),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: None,
        };

        let data = b"nfs4 write";
        let mut body = XdrWriter::new();
        body.write_opaque_fixed(&[0u8; 16]); // special stateid (anonymous)
        body.write_u64(0); // offset
        body.write_u32(2); // FILE_SYNC
        body.write_opaque(data);
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (status, result) = op_write(&mut reader, &ctx, &sessions, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        let mut r = XdrReader::new(&result);
        let _op = r.read_u32().unwrap();
        let st = r.read_u32().unwrap();
        assert_eq!(st, nfs4_status::NFS4_OK);
        let count = r.read_u32().unwrap();
        assert_eq!(count, 10);
        let committed = r.read_u32().unwrap();
        assert_eq!(committed, 2, "committed should be FILE_SYNC");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn write_buffers_against_current_filehandle() {
        // Post-40cac2b semantics: WRITE buffers data against the
        // current file handle and the handle is unchanged. Composition
        // creation is deferred to COMMIT/CLOSE via flush_writes — the
        // earlier per-WRITE composition path produced one chunk per
        // 4 KiB NFS block, blowing up the dedup table on sequential
        // writes (Phase 16a perf regression).
        let ctx = test_ctx();
        let sessions = test_sessions();
        let file = ctx.open_or_create("f", CreateHow::Guarded).await.unwrap();
        let mut state = CompoundState {
            current_fh: Some(file),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: None,
        };
        let original_fh = state.current_fh;

        let mut body = XdrWriter::new();
        body.write_opaque_fixed(&[0u8; 16]);
        body.write_u64(0);
        body.write_u32(0); // UNSTABLE4
        body.write_opaque(b"test data");
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (status, _) = op_write(&mut reader, &ctx, &sessions, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);
        assert_eq!(
            state.current_fh, original_fh,
            "WRITE must not rotate current_fh — composition is created on COMMIT/CLOSE",
        );
        let resp = ctx
            .flush_writes(&original_fh.unwrap())
            .await
            .expect("flush_writes infallible on buffered data")
            .expect("flush should produce a new composition");
        assert_ne!(
            crate::nfs_ops::file_handle(resp.composition_id),
            file,
            "flush_writes is what makes another composition of the file",
        );
        assert_eq!(
            resp.count, 9,
            "buffered length must equal the WRITE payload"
        );
    }

    // ---------- OPEN (§18.16) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn open_create_returns_ok_with_stateid() {
        let ctx = test_ctx();
        let sessions = test_sessions();
        let mut state = CompoundState {
            current_fh: Some(ctx.handles.root_handle()),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: Some(a_client(&sessions)),
        };

        let mut body = XdrWriter::new();
        body.write_u32(0); // seqid
        body.write_u32(2); // share_access (WRITE)
        body.write_u32(0); // share_deny
        body.write_u64(1); // clientid
        body.write_opaque(b"owner"); // owner
        body.write_u32(1); // OPEN4_CREATE
        body.write_u32(0); // createhow4 = UNCHECKED4
        body.write_u32(0); // fattr4.bitmap word count
        body.write_opaque(&[]); // fattr4.attr_vals
        body.write_u32(0); // open_claim4 = CLAIM_NULL
        body.write_string("created-file.txt"); // file
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (status, result) = op_open(&mut reader, &ctx, &sessions, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        let mut r = XdrReader::new(&result);
        let _op = r.read_u32().unwrap();
        let st = r.read_u32().unwrap();
        assert_eq!(st, nfs4_status::NFS4_OK);
        let stateid = r.read_opaque_fixed(16).unwrap();
        assert_ne!(stateid, [0u8; 16], "stateid should be non-zero");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn open_read_existing_returns_ok_with_stateid() {
        let ctx = test_ctx();
        let sessions = test_sessions();

        // First create a file.
        ctx.write_named("readable.txt", b"content".to_vec())
            .await
            .unwrap();

        let mut state = CompoundState {
            current_fh: Some(ctx.handles.root_handle()),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: Some(a_client(&sessions)),
        };

        let mut body = XdrWriter::new();
        body.write_u32(0); // seqid
        body.write_u32(1); // share_access (READ)
        body.write_u32(0); // share_deny
        body.write_u64(1); // clientid
        body.write_opaque(b"owner");
        body.write_u32(0); // OPEN4_NOCREATE (no createhow body)
        body.write_u32(0); // open_claim4 = CLAIM_NULL
        body.write_string("readable.txt"); // file
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (status, result) = op_open(&mut reader, &ctx, &sessions, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        let mut r = XdrReader::new(&result);
        r.read_u32().unwrap(); // op
        r.read_u32().unwrap(); // status
        let stateid = r.read_opaque_fixed(16).unwrap();
        assert_ne!(stateid, [0u8; 16]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn open_nonexistent_nocreate_returns_noent() {
        let ctx = test_ctx();
        let sessions = test_sessions();
        let mut state = CompoundState {
            current_fh: Some(ctx.handles.root_handle()),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: Some(a_client(&sessions)),
        };

        let mut body = XdrWriter::new();
        body.write_u32(0);
        body.write_u32(1);
        body.write_u32(0);
        body.write_u64(1);
        body.write_opaque(b"owner");
        body.write_u32(0); // NOCREATE (no createhow body)
        body.write_u32(0); // open_claim4 = CLAIM_NULL
        body.write_string("nosuchfile");
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (status, _) = op_open(&mut reader, &ctx, &sessions, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4ERR_NOENT);
    }

    // ---------- CLOSE (§18.2) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn close_valid_stateid_returns_ok() {
        let ctx = test_ctx();
        let sessions = test_sessions();

        // Create and open a file to get a stateid.
        ctx.write_named("closeable.txt", b"data".to_vec())
            .await
            .unwrap();
        let (fh, _) = ctx
            .lookup_by_name("closeable.txt")
            .await
            .expect("answered")
            .unwrap();
        let client = a_client(&sessions);
        let sid = sessions.open_file(&client, b"owner", fh).unwrap();

        let mut state = CompoundState {
            current_fh: Some(fh),
            saved_fh: None,
            current_stateid: Some(sid),
            changed: None,
            client: Some(client.clone()),
        };

        let mut body = XdrWriter::new();
        body.write_u32(0); // seqid
        body.write_opaque_fixed(&sid.0); // stateid
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (status, _) = op_close(&mut reader, &ctx, &sessions, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        // The stateid should no longer be valid.
        assert!(
            sessions.close_file(&client, &sid).is_err(),
            "stateid should be invalidated after CLOSE"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_then_read_returns_bad_stateid() {
        let sessions = test_sessions();
        let client = a_client(&sessions);

        // Open a file.
        let fh = [0x11u8; 32];
        let sid = sessions.open_file(&client, b"owner", fh).unwrap();

        // Close it.
        sessions.close_file(&client, &sid).unwrap();

        // Verify the stateid is invalid.
        let again = sessions.close_file(&client, &sid);
        assert_eq!(again, Err(nfs4_status::NFS4ERR_BAD_STATEID));
    }

    // ---------- NULL procedure (RFC 7530 §15.1) ----------

    /// Build the bytes that `mount.nfs4 -t nfs4 -o vers=4.x` sends as
    /// its FIRST RPC: an NFSv4 NULL ping (procedure 0). The Linux
    /// kernel uses NULL as a liveness probe before any COMPOUND.
    fn nfsv4_null_call_bytes(xid: u32) -> Vec<u8> {
        let mut w = XdrWriter::new();
        // RPC call header — caller, RPC version 2, NFSv4 program.
        w.write_u32(xid);
        w.write_u32(0); // CALL
        w.write_u32(2); // RPC v2
        w.write_u32(NFS4_PROGRAM);
        w.write_u32(NFS4_VERSION);
        w.write_u32(0); // procedure 0 = NULL
                        // AUTH_NONE creds + verifier.
        w.write_u32(0);
        w.write_opaque(&[]);
        w.write_u32(0);
        w.write_opaque(&[]);
        w.into_bytes()
    }

    /// Decode an ONC RPC reply header from `bytes`. Returns
    /// `(xid, msg_type, reply_stat, accept_stat)`.
    fn parse_rpc_reply(bytes: &[u8]) -> (u32, u32, u32, u32) {
        let mut r = XdrReader::new(bytes);
        let xid = r.read_u32().expect("xid");
        let msg_type = r.read_u32().expect("msg_type");
        let reply_stat = r.read_u32().expect("reply_stat");
        // Auth verifier: flavor + opaque body.
        let _ = r.read_u32();
        let _ = r.read_opaque();
        let accept_stat = r.read_u32().expect("accept_stat");
        (xid, msg_type, reply_stat, accept_stat)
    }

    /// RFC 7530 §15.1 — NFSv4 NULL must succeed with an empty
    /// ACCEPT_OK reply (no body). Linux `mount.nfs4` pings with NULL
    /// before any COMPOUND; if we don't reply with `accept_stat = 0`
    /// the kernel client gives up with `Input/output error` at the
    /// mount syscall.
    #[tokio::test(flavor = "multi_thread")]
    async fn null_procedure_returns_accept_ok_with_empty_body() {
        let ctx = test_ctx();
        let sessions = test_sessions();
        let xid = 0xCAFE_BABE;
        let raw = nfsv4_null_call_bytes(xid);

        // Decode the RPC header so we can pass it through the same
        // path `handle_connection` uses.
        let mut r = XdrReader::new(&raw);
        let header = RpcCallHeader::decode(&mut r).expect("decode header");
        assert_eq!(header.procedure, 0, "we built a NULL call");

        let reply = handle_nfs4_first_compound(&header, &raw, &ctx, &sessions).await;
        let (got_xid, msg_type, reply_stat, accept_stat) = parse_rpc_reply(&reply);

        assert_eq!(got_xid, xid);
        assert_eq!(msg_type, 1, "REPLY");
        assert_eq!(reply_stat, 0, "MSG_ACCEPTED");
        assert_eq!(accept_stat, 0, "SUCCESS — NULL must not be rejected");

        // Body after the RPC reply header MUST be empty for NULL.
        // (Reply header is exactly 24 bytes: xid + msg_type +
        // reply_stat + verf-flavor + verf-len(0) + accept_stat.)
        assert_eq!(
            reply.len(),
            24,
            "NULL reply has no body — got {} bytes after header",
            reply.len() - 24
        );
    }

    // ---------- EXCHANGE_ID wire encoding (RFC 5661 §18.35) ----------

    /// Decode `op_exchange_id`'s reply body and verify each field
    /// against RFC 5661 §18.35 EXCHANGE_ID4resok. Linux's NFSv4.1
    /// client tail-calls this immediately after a successful NULL,
    /// so any field-length mismatch leaves the kernel client unable
    /// to parse the reply and the mount(2) syscall returns EIO with
    /// no further trace.
    ///
    /// EXCHANGE_ID4resok structure:
    ///   clientid4              eir_clientid;       // u64
    ///   sequenceid4            eir_sequenceid;     // u32
    ///   uint32                 eir_flags;
    ///   state_protect4_r       eir_state_protect;  // u32 spr_how + body
    ///   server_owner4          eir_server_owner;   // u64 + opaque
    ///   opaque                 eir_server_scope;
    ///   nfs_impl_id4           eir_server_impl_id<1>;
    #[tokio::test(flavor = "multi_thread")]
    async fn exchange_id_reply_is_rfc5661_18_35_compliant() {
        let sessions = test_sessions();

        // Build a minimal EXCHANGE_ID4args body.
        let mut body = XdrWriter::new();
        body.write_opaque_fixed(&[0xABu8; 8]); // co_verifier
        body.write_opaque(b"kernel-client"); // co_ownerid
        body.write_u32(0); // eia_flags
        body.write_u32(0); // eia_state_protect (SP4_NONE)
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (status, result) = op_exchange_id(&mut reader, &sessions, &nobody()).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        let mut r = XdrReader::new(&result);
        // Each op result starts with op_code + status.
        assert_eq!(r.read_u32().expect("op_code"), op::EXCHANGE_ID);
        assert_eq!(r.read_u32().expect("status"), nfs4_status::NFS4_OK);

        // EXCHANGE_ID4resok body:
        let clientid = r.read_u64().expect("clientid");
        assert!(clientid != 0, "clientid must be non-zero");

        let seqid = r.read_u32().expect("sequenceid");
        assert_eq!(seqid, 1, "first sequenceid must be 1");

        let _flags = r.read_u32().expect("eir_flags");

        let spr_how = r.read_u32().expect("eir_state_protect.spr_how");
        assert_eq!(spr_how, 0, "expected SP4_NONE (0)");

        // server_owner4: so_minor_id + so_major_id<>
        let _minor_id = r.read_u64().expect("so_minor_id");
        let major_id = r.read_opaque().expect("so_major_id");
        assert!(!major_id.is_empty(), "so_major_id must not be empty");

        // server_scope: opaque<>
        let scope = r.read_opaque().expect("eir_server_scope");
        assert!(!scope.is_empty(), "eir_server_scope must not be empty");

        // server_impl_id: opaque-array with at most 1 entry. We
        // emit count=0 (no impl_id) which is RFC-compliant.
        let impl_count = r.read_u32().expect("eir_server_impl_id count");
        assert!(
            impl_count <= 1,
            "RFC limits server_impl_id to a 0/1-entry array, got {impl_count}"
        );

        // After all the structured fields above, the reader should
        // be exhausted — anything left would be unaccounted-for
        // bytes that desync the Linux client.
        let trailing = r.remaining();
        assert_eq!(
            trailing, 0,
            "EXCHANGE_ID reply has {trailing} unaccounted trailing bytes",
        );
    }

    /// RFC 5661 §18.35.4: `eir_flags` must contain at least one of
    /// `EXCHGID4_FLAG_USE_NON_PNFS` (0x00010000),
    /// `EXCHGID4_FLAG_USE_PNFS_MDS` (0x00020000), or
    /// `EXCHGID4_FLAG_USE_PNFS_DS` (0x00040000) — the server's
    /// declaration of its operating mode. Without one of these,
    /// Linux's NFSv4.1 client rejects the EXCHANGE_ID reply with EIO
    /// before sending CREATE_SESSION (which is exactly what
    /// tests/e2e/test_pnfs.py was hitting).
    ///
    /// Kiseki is a pNFS MDS, so the bit we expect is `USE_PNFS_MDS`.
    #[tokio::test(flavor = "multi_thread")]
    async fn exchange_id_advertises_pnfs_mds_mode() {
        let sessions = test_sessions();
        let mut body = XdrWriter::new();
        body.write_opaque_fixed(&[0u8; 8]);
        body.write_opaque(b"client");
        body.write_u32(0);
        body.write_u32(0);
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (_status, result) = op_exchange_id(&mut reader, &sessions, &nobody()).await;

        let mut r = XdrReader::new(&result);
        // Skip op_code, status, clientid, sequenceid.
        let _ = r.read_u32();
        let _ = r.read_u32();
        let _ = r.read_u64();
        let _ = r.read_u32();
        let flags = r.read_u32().expect("eir_flags");

        const EXCHGID4_FLAG_USE_NON_PNFS: u32 = 0x0001_0000;
        const EXCHGID4_FLAG_USE_PNFS_MDS: u32 = 0x0002_0000;
        const EXCHGID4_FLAG_USE_PNFS_DS: u32 = 0x0004_0000;
        const MODE_MASK: u32 =
            EXCHGID4_FLAG_USE_NON_PNFS | EXCHGID4_FLAG_USE_PNFS_MDS | EXCHGID4_FLAG_USE_PNFS_DS;

        assert!(
            flags & MODE_MASK != 0,
            "eir_flags must declare server mode (NON_PNFS | PNFS_MDS | PNFS_DS), \
             got 0x{flags:08x}",
        );
        // Kiseki is the MDS — the pNFS bit should be set.
        assert!(
            flags & EXCHGID4_FLAG_USE_PNFS_MDS != 0,
            "kiseki is a pNFS MDS — expected USE_PNFS_MDS in eir_flags, \
             got 0x{flags:08x}",
        );
    }

    /// Phase 15c.5 step 3: the dedicated DS listener
    /// (`pnfs_ds_server::run_ds_server`) MUST advertise
    /// `EXCHGID4_FLAG_USE_PNFS_DS`, not `_MDS`. Pre-fix the DS
    /// dispatcher reused `op_exchange_id` (the MDS variant), which
    /// emitted `USE_PNFS_MDS` — Linux's pNFS client interpreted
    /// that as "this DS thinks it's an MDS", refused to bind a DS
    /// session, and silently fell back to MDS-direct READs.
    /// Mountstats showed `LAYOUTGET=0` because the kernel walked
    /// the layout, attempted DS connect, the EXCHANGE_ID handshake
    /// returned the wrong role, and the kernel invalidated the
    /// layout segment.
    #[tokio::test(flavor = "multi_thread")]
    async fn exchange_id_with_role_ds_advertises_pnfs_ds_mode() {
        let sessions = test_sessions();
        let mut body = XdrWriter::new();
        body.write_opaque_fixed(&[0u8; 8]);
        body.write_opaque(b"client");
        body.write_u32(0);
        body.write_u32(0);
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);

        let (_status, result) =
            op_exchange_id_with_role(&mut reader, &sessions, &nobody(), ServerRole::Ds).await;

        let mut r = XdrReader::new(&result);
        let _ = r.read_u32();
        let _ = r.read_u32();
        let _ = r.read_u64();
        let _ = r.read_u32();
        let flags = r.read_u32().expect("eir_flags");

        const EXCHGID4_FLAG_USE_PNFS_MDS: u32 = 0x0002_0000;
        const EXCHGID4_FLAG_USE_PNFS_DS: u32 = 0x0004_0000;

        assert!(
            flags & EXCHGID4_FLAG_USE_PNFS_DS != 0,
            "DS role must emit USE_PNFS_DS in eir_flags, got 0x{flags:08x}",
        );
        assert!(
            flags & EXCHGID4_FLAG_USE_PNFS_MDS == 0,
            "DS role MUST NOT emit USE_PNFS_MDS — Linux client uses these \
             bits to disambiguate the server, got 0x{flags:08x}",
        );
    }

    // ---------- READDIR (§18.26) ----------

    /// Decode a single entry from an `op_readdir` response body
    /// stream. Returns `(name, fileid)` or `None` on EOF.
    /// Mirrors the wire layout we emit: `nextentry(bool) cookie(u64)
    /// name(string) attrmask(bitmap) attr_vals(opaque)`.
    fn read_readdir_entry(r: &mut XdrReader<'_>) -> Option<(String, u64)> {
        let nextentry = r.read_bool().expect("nextentry bool");
        if !nextentry {
            return None;
        }
        let cookie = r.read_u64().expect("cookie");
        let name = r.read_string().expect("name");
        let attrmask_count = r.read_u32().expect("attrmask count");
        for _ in 0..attrmask_count {
            let _ = r.read_u32().expect("attrmask word");
        }
        let _attr_vals = r.read_opaque().expect("attr_vals");
        Some((name, cookie))
    }

    /// Drain the entire `op_readdir` response into a Vec of names.
    /// Captures: status word, cookieverf, all entries until
    /// `nextentry=false`, then the final `eof` bool.
    fn drain_readdir_entries(result: &[u8]) -> (u32, Vec<String>, bool) {
        let mut r = XdrReader::new(result);
        let _op = r.read_u32().expect("op code");
        let status = r.read_u32().expect("status");
        if status != nfs4_status::NFS4_OK {
            return (status, Vec::new(), false);
        }
        let _cookieverf = r.read_opaque_fixed(8).expect("cookieverf");
        let mut names = Vec::new();
        while let Some((name, _cookie)) = read_readdir_entry(&mut r) {
            names.push(name);
        }
        let eof = r.read_bool().expect("eof");
        (status, names, eof)
    }

    fn make_readdir_args() -> Vec<u8> {
        // READDIR4args: cookie(u64) + cookieverf(8) + dircount(u32)
        // + maxcount(u32) + attr_request(bitmap empty).
        let mut w = XdrWriter::new();
        w.write_u64(0); // cookie
        w.write_opaque_fixed(&[0u8; 8]); // cookieverf
        w.write_u32(8192); // dircount
        w.write_u32(8192); // maxcount
        w.write_u32(0); // attr_request bitmap word count = 0
        w.into_bytes()
    }

    /// 2026-05-04 GCP transport-profile finding: an NFSv4.2 mount
    /// of a kiseki export emits `.` and `..` TWICE each in directory
    /// listings. Captured in
    /// `.gcp-build/findings/2026-05-04-fabric-256mib-cap/client-1-nfs-state.txt`.
    /// The kernel client synthesizes `.` and `..` locally for every
    /// directory (POSIX abstraction), AND the server emits them in
    /// the READDIR response per a long-standing `readdir()` impl
    /// in `nfs_ops.rs`. The two surface side-by-side in the user-
    /// visible listing because their fileids differ (server returns
    /// fileid=1 with no real attrs; kernel synthesizes from the
    /// mountpoint's local inode).
    ///
    /// RFC 8881 §18.26.4 says the server SHOULD include `.` and
    /// `..`, but the practical Linux NFSv4 client behavior makes
    /// that produce duplicates. Best practice (matches NFS-Ganesha,
    /// knfsd, and Amazon EFS) is to NOT emit `.` and `..` from the
    /// READDIR response — the kernel handles them locally.
    ///
    /// Failing test: assert the server's READDIR response contains
    /// no `.` and no `..` entries.
    #[tokio::test(flavor = "multi_thread")]
    async fn readdir_response_omits_dot_and_dotdot() {
        let ctx = test_ctx();
        let state = CompoundState {
            current_fh: Some(ctx.handles.root_handle()),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: None,
        };
        let args = make_readdir_args();
        let mut reader = XdrReader::new(&args);

        let (status, result) = op_readdir(&mut reader, &ctx, &state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        let (_, names, eof) = drain_readdir_entries(&result);
        assert!(eof, "READDIR over an empty namespace must report eof");
        assert!(
            !names.iter().any(|n| n == "."),
            "READDIR must NOT emit `.` — the kernel client \
             synthesizes it locally; emitting it produces \
             duplicate entries in the user-visible listing \
             (2026-05-04 GCP finding). Got: {names:?}",
        );
        assert!(
            !names.iter().any(|n| n == ".."),
            "READDIR must NOT emit `..` — same reason as `.` \
             above. Got: {names:?}",
        );
    }

    // ---------- GETATTR time attributes (§5.8.2) ----------

    /// 2026-05-04 GCP transport-profile finding: every NFS-served
    /// file shows `Jan  1  1970` mtime in `ls -la`. The
    /// `NfsAttrs` struct has no time fields, the
    /// `SUPPORTED_ATTRS` bitmap doesn't advertise TIME_MODIFY /
    /// TIME_ACCESS / TIME_CREATE / TIME_METADATA, and the
    /// `op_getattr` encoder doesn't emit them. Linux defaults the
    /// missing values to epoch 0.
    ///
    /// Bit positions per RFC 8881 §5.8.2:
    ///   - TIME_ACCESS   = 47 (word 1 bit 15)
    ///   - TIME_METADATA = 52 (word 1 bit 20)
    ///   - TIME_MODIFY   = 53 (word 1 bit 21)
    ///
    /// Failing test: the SUPPORTED_ATTRS bitmap returned by
    /// GETATTR must include at least TIME_MODIFY. Once that's
    /// advertised, kernel behavior will improve immediately
    /// (clients use it for caching, version detection, and the
    /// user-visible `ls -la` mtime).
    #[tokio::test(flavor = "multi_thread")]
    async fn getattr_advertises_time_modify_in_supported_attrs() {
        let ctx = test_ctx();
        let state = CompoundState {
            current_fh: Some(ctx.handles.root_handle()),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: None,
        };
        // Request just SUPPORTED_ATTRS so the response is small
        // and the bitmap is at a known offset.
        let mut args = XdrWriter::new();
        args.write_u32(1); // bitmap word count
        args.write_u32(1u32 << 0); // SUPPORTED_ATTRS at bit 0 of word 0
        let args_bytes = args.into_bytes();
        let mut reader = XdrReader::new(&args_bytes);

        let (status, result) = op_getattr(&mut reader, &ctx, &state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        // Response shape (RFC 8881 §18.7.2):
        //   op_code(u32) status(u32) attrmask(bitmap) attr_vals(opaque)
        // attr_vals for SUPPORTED_ATTRS = bitmap of all supported
        // attrs (length-prefixed bitmap inside the opaque).
        let mut r = XdrReader::new(&result);
        let _op = r.read_u32().expect("op");
        let _status = r.read_u32().expect("status");
        let resp_mask_count = r.read_u32().expect("resp mask count");
        let mut resp_mask = Vec::with_capacity(resp_mask_count as usize);
        for _ in 0..resp_mask_count {
            resp_mask.push(r.read_u32().expect("resp mask word"));
        }
        // Echo of what attrs the server returned a value for. Must
        // contain SUPPORTED_ATTRS.
        let echoed_supported = resp_mask
            .first()
            .copied()
            .is_some_and(|w0| w0 & (1u32 << 0) != 0);
        assert!(echoed_supported, "response must echo SUPPORTED_ATTRS");

        // The opaque attr_vals starts with a u32 length prefix,
        // then the bitmap-of-supported-attrs. Decode that bitmap
        // and check TIME_MODIFY (bit 53 = word 1 bit 21).
        let attr_vals = r.read_opaque().expect("attr_vals");
        let mut a = XdrReader::new(&attr_vals);
        let supported_count = a.read_u32().expect("supported count");
        let mut supported = Vec::with_capacity(supported_count as usize);
        for _ in 0..supported_count {
            supported.push(a.read_u32().expect("supported word"));
        }
        let supports_time_modify = supported
            .get(1)
            .copied()
            .is_some_and(|w1| w1 & (1u32 << (53 - 32)) != 0);
        assert!(
            supports_time_modify,
            "GETATTR must advertise TIME_MODIFY in SUPPORTED_ATTRS \
             so the kernel doesn't default the user-visible mtime to \
             epoch 0 (2026-05-04 GCP finding). Got supported word1 = \
             0b{:032b}",
            supported.get(1).copied().unwrap_or(0),
        );
    }

    /// When the kernel asks for TIME_MODIFY directly, the response
    /// must echo it in the attrmask AND emit a non-zero
    /// `nfstime4 = (seconds: i64, nseconds: u32)` value.
    #[tokio::test(flavor = "multi_thread")]
    async fn getattr_returns_nonzero_time_modify_when_requested() {
        let ctx = test_ctx();
        let state = CompoundState {
            current_fh: Some(ctx.handles.root_handle()),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: None,
        };
        // Request word1 with bit 21 (TIME_MODIFY). Word 0 = 0.
        let mut args = XdrWriter::new();
        args.write_u32(2); // bitmap word count
        args.write_u32(0); // word 0 — nothing
        args.write_u32(1u32 << (53 - 32)); // word 1 — TIME_MODIFY
        let args_bytes = args.into_bytes();
        let mut reader = XdrReader::new(&args_bytes);

        let (status, result) = op_getattr(&mut reader, &ctx, &state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        let mut r = XdrReader::new(&result);
        let _op = r.read_u32().expect("op");
        let _status = r.read_u32().expect("status");
        let resp_mask_count = r.read_u32().expect("resp mask count");
        let mut resp_mask = Vec::with_capacity(resp_mask_count as usize);
        for _ in 0..resp_mask_count {
            resp_mask.push(r.read_u32().expect("resp mask word"));
        }
        let echoed = resp_mask
            .get(1)
            .copied()
            .is_some_and(|w1| w1 & (1u32 << (53 - 32)) != 0);
        assert!(
            echoed,
            "response must echo TIME_MODIFY in the attrmask when \
             the client requested it; got word1 = {:?}",
            resp_mask.get(1),
        );

        let attr_vals = r.read_opaque().expect("attr_vals");
        let mut a = XdrReader::new(&attr_vals);
        // nfstime4 (RFC 8881 §3.4.2) = i64 seconds + u32 nseconds.
        // We allow an i64 reader; if the server emitted the i64
        // as zero we surface that with a clear failure message.
        let seconds_high = a.read_u32().expect("nfstime4 seconds high");
        let seconds_low = a.read_u32().expect("nfstime4 seconds low");
        let nseconds = a.read_u32().expect("nfstime4 nseconds");
        let seconds = (u64::from(seconds_high) << 32) | u64::from(seconds_low);
        assert!(
            seconds > 0,
            "TIME_MODIFY must be a real non-zero timestamp \
             (kiseki processes started after 1970-01-01); got \
             seconds={seconds} nseconds={nseconds}. The 2026-05-04 \
             GCP run captured `Jan  1  1970` mtimes in `ls -la` \
             for every regular file because the encoder fills 0.",
        );
    }

    /// Companion: every emitted entry is unique (no duplicates of
    /// real names either, in case a future change reintroduces
    /// the same class of bug for non-dot entries).
    #[tokio::test(flavor = "multi_thread")]
    async fn readdir_emits_each_entry_at_most_once() {
        let ctx = test_ctx();
        let state = CompoundState {
            current_fh: Some(ctx.handles.root_handle()),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: None,
        };
        let args = make_readdir_args();
        let mut reader = XdrReader::new(&args);
        let (status, result) = op_readdir(&mut reader, &ctx, &state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        let (_, names, _eof) = drain_readdir_entries(&result);
        let mut seen = std::collections::HashSet::new();
        for name in &names {
            assert!(
                seen.insert(name.clone()),
                "READDIR returned duplicate entry `{name}` (got: {names:?})",
            );
        }
    }

    // ---------- IO_ADVISE (RFC 7862 §15.4) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn io_advise_accepts_with_empty_hints_applied() {
        // Build an IO_ADVISE4args: stateid(16) + offset(8) + count(8) +
        // hints<>(4 + n*4). Client sends 1 hint word with bit 0 set
        // (IO_ADVISE4_NORMAL); we return NFS4_OK and an empty applied
        // bitmap (RFC 7862 §15.4 — server MAY ignore hints).
        let mut w = XdrWriter::new();
        w.write_opaque_fixed(&[0u8; 16]); // stateid
        w.write_u64(0); // offset
        w.write_u64(4096); // count
        w.write_u32(1); // hints bitmap word count
        w.write_u32(0x1); // hints bitmap[0]
        let bytes = w.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let (status, body) = op_io_advise(&mut reader).await;
        assert_eq!(
            status,
            nfs4_status::NFS4_OK,
            "IO_ADVISE on a well-formed request must succeed"
        );
        // Body: op-code(4) + status(4) + applied-bitmap-count(4) + words.
        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32().unwrap(), op::IO_ADVISE);
        assert_eq!(r.read_u32().unwrap(), nfs4_status::NFS4_OK);
        let applied_count = r.read_u32().unwrap();
        // The current impl writes a single zero word; assert that's
        // 0 hints applied (the wire shape, not the impl detail).
        let mut applied = 0u32;
        for _ in 0..applied_count {
            applied |= r.read_u32().unwrap();
        }
        assert_eq!(
            applied, 0,
            "IO_ADVISE applied-hints bitmap must be empty until ADR-020 wiring"
        );
    }

    // ---------- SEEK (RFC 7862 §15.11) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn seek_data_or_hole_returns_notsupp() {
        // sa_what = 0 (SEEK4_DATA) — well-formed but unimplemented.
        // RFC 7862 §15.11 says NFS4ERR_NOTSUPP is the right answer.
        let mut w = XdrWriter::new();
        w.write_opaque_fixed(&[0u8; 16]);
        w.write_u64(0);
        w.write_u32(0); // SEEK4_DATA
        let bytes = w.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let (status, body) = op_seek(&mut reader).await;
        assert_eq!(
            status,
            nfs4_status::NFS4ERR_NOTSUPP,
            "SEEK(DATA) on a non-sparse server must return NFS4ERR_NOTSUPP"
        );
        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32().unwrap(), op::SEEK);
        assert_eq!(r.read_u32().unwrap(), nfs4_status::NFS4ERR_NOTSUPP);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn seek_with_invalid_what_returns_union_notsupp() {
        // sa_what = 7 — outside {0=SEEK4_DATA, 1=SEEK4_HOLE}.
        // RFC 7862 §11.11: union discriminator out of range is
        // NFS4ERR_UNION_NOTSUPP, NOT NFS4ERR_NOTSUPP.
        let mut w = XdrWriter::new();
        w.write_opaque_fixed(&[0u8; 16]);
        w.write_u64(0);
        w.write_u32(7);
        let bytes = w.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let (status, _body) = op_seek(&mut reader).await;
        assert_eq!(
            status,
            nfs4_status::NFS4ERR_UNION_NOTSUPP,
            "SEEK with out-of-range sa_what must return NFS4ERR_UNION_NOTSUPP per RFC 7862 §11.11",
        );
    }

    // ---------- LAYOUTERROR (RFC 7862 §15.5) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn layouterror_with_zero_errors_returns_notsupp() {
        // offset(8) + length(8) + stateid(16) + error_count(4) = 0.
        // No trailing iomode → impl returns NFS4ERR_NOTSUPP.
        let mut w = XdrWriter::new();
        w.write_u64(0);
        w.write_u64(0xFFFF_FFFF_FFFF_FFFF);
        w.write_opaque_fixed(&[0u8; 16]);
        w.write_u32(0); // zero device_error4 entries
        let bytes = w.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let (status, body) = op_layouterror(&mut reader).await;
        assert_eq!(
            status,
            nfs4_status::NFS4ERR_NOTSUPP,
            "LAYOUTERROR without a usable error path must return NFS4ERR_NOTSUPP"
        );
        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32().unwrap(), op::LAYOUTERROR);
        assert_eq!(r.read_u32().unwrap(), nfs4_status::NFS4ERR_NOTSUPP);
    }

    // ---------- BIND_CONN_TO_SESSION (RFC 8881 §18.34) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn bind_conn_to_session_echoes_session_and_direction() {
        // sessionid(16) + dir(u32) + use_rdma(bool). Server echoes
        // sessionid + agreed direction + use_rdma=false (we don't do RDMA).
        let sessions = test_sessions();
        let (client, _) = sessions.client(&nobody(), b"client", [1; 8]).unwrap();
        let sessionid = sessions.create_session(&nobody(), client, 1).unwrap();
        let dir = 3u32; // CDFC4_BOTH per RFC 8881 §18.34
        let mut w = XdrWriter::new();
        w.write_opaque_fixed(&sessionid);
        w.write_u32(dir);
        w.write_bool(false);
        let bytes = w.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let (status, body) = op_bind_conn_to_session(&mut reader, &sessions, &nobody()).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32().unwrap(), op::BIND_CONN_TO_SESSION);
        assert_eq!(r.read_u32().unwrap(), nfs4_status::NFS4_OK);
        let echoed = r.read_opaque_fixed(16).unwrap();
        assert_eq!(
            echoed, sessionid,
            "BIND_CONN_TO_SESSION must echo the requested sessionid per RFC 8881 §18.34.4"
        );
        assert_eq!(
            r.read_u32().unwrap(),
            dir,
            "BIND_CONN_TO_SESSION must agree to the requested direction"
        );
        assert!(
            !r.read_bool().unwrap(),
            "kiseki does not negotiate RDMA — bctsr_use_conn_in_rdma_mode must be false"
        );
    }

    /// Alice's ticket counts as this says, and everybody else's always does.
    struct Alices(Mutex<Result<(), NoPass>>);

    #[async_trait::async_trait]
    impl Tickets for Alices {
        async fn accept(&self, _: OrgId, _: &[u8], _: u64) -> Result<Shown, NoPass> {
            Err(NoPass::Over)
        }

        async fn judge(&self, tenant: OrgId, ticket: &Ticket, _: u64) -> Result<Requester, NoPass> {
            if ticket.who.subject == "alice" {
                (*self.0.lock().unwrap())?;
            }
            Ok(Requester::identified(tenant, ticket.who.clone()))
        }

        async fn has_realm(&self, _: OrgId) -> Result<bool, NoPass> {
            Ok(true)
        }
    }

    /// `I-Acc9`: whose ticket stopped counting before its time loses a lock that somebody
    /// else waits for, and hears that, instead of writing beside them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lock_without_a_ticket_gives_way_to_who_waits_for_it() {
        const NOW: u64 = 1_800_000_000;
        let nfs = test_ctx();
        let sessions = SessionManager::new();
        let tickets = Arc::new(Alices(Mutex::new(Ok(()))));
        let tenant = nfs.who().tenant();
        let gss = Arc::new(Gss::new(tenant, Arc::clone(&tickets) as _));
        let on = Arc::default();
        // Somebody on the machine, at a time.
        let by = |name: &str, at| {
            let who = Identity {
                issuer: "https://login.example".into(),
                subject: name.into(),
                groups: Groups::Unknown,
            };
            let ticket = Ticket {
                who: who.clone(),
                key: 1,
                epoch: 0,
                until: NOW + 36_000,
                digest: [0; 32],
            };
            let way = Way {
                shown: ShownAs::Certificate,
                bound: Some(Arc::clone(&on)),
                key: None,
                gss: Some(Arc::clone(&gss)),
                ticket: Some(Arc::new(ticket)),
                at,
            };
            let who = Requester::identified(tenant, who);
            nfs.asked_by(who).with_way(way)
        };
        let host = by("host", NOW).by();
        let (client, _) = sessions.client(&host, b"machine", [1; 8]).unwrap();
        sessions.create_session(&host, client, 1).unwrap();
        let (fh, _) = nfs.write_named("f", b"content".to_vec()).await.unwrap();
        // What an operation of somebody answers, after its number.
        let does = async |name: &str, at: u64, op: u32, arguments: Vec<u8>| {
            let ctx = by(name, at);
            let by = ctx.by();
            let mut state = CompoundState {
                current_fh: Some(fh),
                saved_fh: None,
                current_stateid: None,
                changed: None,
                client: Some(User::new(client, by.clone())),
            };
            let mut r = XdrReader::new(&arguments);
            let (status, body) = process_op(op, &mut r, &ctx, (&sessions, &by), &mut state).await;
            assert_eq!(body[4..8], status.to_be_bytes());
            (status, body[8..].to_vec())
        };
        let locks = |open: &StateId| {
            let mut w = XdrWriter::new();
            w.write_u32(2); // for writing
            w.write_bool(false);
            w.write_u64(0);
            w.write_u64(u64::MAX);
            w.write_bool(true);
            w.write_u32(0);
            w.write_opaque_fixed(&open.0);
            w.write_u32(0);
            w.write_u64(client);
            w.write_opaque(b"owner");
            w.into_bytes()
        };
        let of = |name| User::new(client, by(name, NOW).by());
        let opens = |name| sessions.open_file(&of(name), b"o", fh).unwrap();
        let (hers, his) = (opens("alice"), opens("bob"));
        let (status, lock) = does("alice", NOW, op::LOCK, locks(&hers)).await;
        assert_eq!(status, nfs4_status::NFS4_OK);
        let wants = async |at| does("bob", at, op::LOCK, locks(&his)).await.0;
        let denied = nfs4_status::NFS4ERR_DENIED;
        // As long as it counts, or as nobody can tell, nothing begins.
        for counts in [Ok(()), Err(NoPass::Unavailable)] {
            *tickets.0.lock().unwrap() = counts;
            assert_eq!(wants(NOW + 1).await, denied);
        }
        *tickets.0.lock().unwrap() = Err(NoPass::Over);
        assert_eq!(wants(NOW + 1000).await, denied);
        assert_eq!(wants(NOW + 1089).await, denied);
        let reads = [&lock[..], &[0; 8], &[0, 0, 0, 7]].concat();
        let writes = [&lock[..], &[0; 8], &[0, 0, 0, 2], &[0, 0, 0, 1], b"x\0\0\0"].concat();
        for (op, arguments) in [(op::READ, &reads), (op::WRITE, &writes)] {
            assert_eq!(does("alice", NOW, op, arguments.clone()).await.0, 0);
        }
        assert_eq!(wants(NOW + 1090).await, nfs4_status::NFS4_OK);
        let expired = nfs4_status::NFS4ERR_EXPIRED;
        for (op, arguments) in [(op::READ, &reads), (op::WRITE, &writes)] {
            assert_eq!(does("alice", NOW, op, arguments.clone()).await.0, expired);
        }
        // Linux asks about each of its states whether it is still there.
        let ids = |ids: &[&[u8]]| [&2u32.to_be_bytes()[..], &ids.concat()].concat();
        let asked = ids(&[&lock, &hers.0]);
        let (status, got) = does("alice", NOW, op::TEST_STATEID, asked).await;
        assert_eq!(status, nfs4_status::NFS4_OK);
        let mut r = XdrReader::new(&got);
        let got = [(); 3].map(|()| r.read_u32().unwrap());
        assert_eq!(got, [2, expired, nfs4_status::NFS4_OK]);
        assert_eq!(does("alice", NOW, op::FREE_STATEID, lock).await.0, 0);
    }

    // ---------- SECINFO_NO_NAME (RFC 8881 §18.31) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn secinfo_no_name_returns_a_single_auth_sys_flavor() {
        // SECINFO_NO_NAME4args: style(u32). Reply: secinfo4<>; we
        // advertise exactly one entry — AUTH_SYS (flavor=1, no body).
        let mut w = XdrWriter::new();
        w.write_u32(0); // SECINFO_STYLE4_CURRENT_FH
        let bytes = w.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let ctx = test_ctx();
        let mut state = CompoundState {
            current_fh: Some(ctx.handles.root_handle()),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: None,
        };
        let (status, body) = op_secinfo_no_name(&mut reader, &ctx, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);
        assert!(state.current_fh.is_none(), "RFC 8881 §2.6.3.1.1.8");

        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32().unwrap(), op::SECINFO_NO_NAME);
        assert_eq!(r.read_u32().unwrap(), nfs4_status::NFS4_OK);
        let count = r.read_u32().unwrap();
        assert_eq!(count, 1, "kiseki advertises a single auth flavor");
        let flavor = r.read_u32().unwrap();
        assert_eq!(
            flavor, 1,
            "AUTH_SYS (RFC 5531 §8.2) — flavor==1, no body. Required for kernel mount.nfs4 pre-mount probe."
        );
    }

    // ---------- CREATE_SESSION args consumption (RFC 8881 §18.36) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn create_session_consumes_channel_attrs_and_cb_so_next_op_parses() {
        // CREATE_SESSION4args (RFC 8881 §18.36.1):
        //   clientid (u64) + seqid (u32) + flags (u32)
        //   + fore channel_attrs4 (24 bytes + rdma_ird<1>)
        //   + back channel_attrs4 (24 bytes + rdma_ird<1>)
        //   + cb_program (u32)
        //   + sec_parms<>: array of callback_sec_parms4
        //
        // Pre-fix the impl read 16 bytes and stopped. Like LOCK, the
        // COMPOUND dispatcher feeds a single XdrReader through every
        // op, so leftover bytes get reinterpreted as the next op-code.
        // CREATE_SESSION is typically the last op in its compound at
        // mount-up, so the wild reads went unnoticed — but any client
        // that pipelines CREATE_SESSION + RECLAIM_COMPLETE in one
        // compound (legal per the RFC) would mis-parse RECLAIM_COMPLETE.
        let sessions = test_sessions();

        let mut w = XdrWriter::new();
        // CREATE_SESSION4args head.
        w.write_u64(0xDEAD_BEEF_CAFE_F00D); // clientid
        w.write_u32(1); // seqid
        w.write_u32(0); // flags
                        // fore channel_attrs4.
        w.write_u32(0); // headerpadsize
        w.write_u32(1_048_576); // maxrequestsize
        w.write_u32(1_048_576); // maxresponsesize
        w.write_u32(1_048_576); // maxresponsesize_cached
        w.write_u32(8); // maxoperations
        w.write_u32(8); // maxrequests
        w.write_u32(0); // rdma_ird count
                        // back channel_attrs4.
        w.write_u32(0);
        w.write_u32(1_048_576);
        w.write_u32(1_048_576);
        w.write_u32(1_048_576);
        w.write_u32(8);
        w.write_u32(8);
        w.write_u32(0);
        // cb_program (callback program number).
        w.write_u32(0x4000_0000);
        // sec_parms<>: empty.
        w.write_u32(0);

        // Sentinel — the next op_code in the COMPOUND.
        let sentinel: u32 = 0xCAFE_BABE;
        w.write_u32(sentinel);

        let bytes = w.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let _ = op_create_session(&mut reader, &sessions, &nobody()).await;

        let after = reader
            .read_u32()
            .expect("reader must still be readable after op_create_session");
        assert_eq!(
            after, sentinel,
            "op_create_session left channel_attrs / cb_program / sec_parms unread — \
             next op in the compound would parse those bytes as its op-code. \
             RFC 8881 §18.36.1 requires the full CREATE_SESSION4args.",
        );
    }

    // ---------- LOCK locker-consumption (RFC 5661 §18.10.1) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn lock_consumes_the_locker_so_the_next_op_parses_correctly() {
        // op_lock historically read 24 bytes (locktype + reclaim +
        // offset + length) but skipped the `locker4` union entirely.
        // The COMPOUND dispatcher feeds a single XdrReader through
        // every op, so trailing locker bytes are silently interpreted
        // as the next op's wire prefix. RFC 5661 §18.10.1 defines
        // LOCK4args.locker (a `union locker4 switch (bool)`); we
        // exercise the FALSE arm (existing lock_owner) which carries
        // a 16-byte stateid + 4-byte seqid.
        //
        // The test puts a sentinel u32 immediately after a valid
        // LOCK4args. If op_lock leaves the locker unread, the
        // sentinel won't be readable at the reader's post-op cursor.
        let sessions = test_sessions();
        let ctx = test_ctx();
        let mut state = CompoundState {
            current_fh: None,
            saved_fh: None,
            current_stateid: Some(StateId([0xCDu8; 16])),
            changed: None,
            client: None,
        };

        let mut w = XdrWriter::new();
        w.write_u32(1); // READ_LT
        w.write_bool(false); // reclaim
        w.write_u64(0); // offset
        w.write_u64(u64::MAX); // length
                               // locker4: new_lock_owner = FALSE → exist_lock_owner4.
        w.write_bool(false);
        w.write_opaque_fixed(&[0xEEu8; 16]); // lock_stateid (stateid4)
        w.write_u32(1); // lock_seqid
                        // Sentinel — the next op_code that the dispatcher would read.
        let sentinel: u32 = 0xDEAD_BEEF;
        w.write_u32(sentinel);

        let bytes = w.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let _ = op_lock(&mut reader, &ctx, &sessions, &mut state).await;

        // After op_lock returns, the next u32 in the reader MUST be
        // the sentinel — i.e. op_lock consumed exactly LOCK4args's
        // 48 bytes (24 fixed + 24 locker), no more, no less.
        let after = reader
            .read_u32()
            .expect("reader must still be readable after op_lock");
        assert_eq!(
            after, sentinel,
            "op_lock left the locker union unread — next op would parse the locker bytes \
             as its op-code. RFC 5661 §18.10.1 requires the full LOCK4args.",
        );
    }

    // ---------- RECLAIM_COMPLETE (RFC 8881 §18.51) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn reclaim_complete_returns_ok_for_both_one_fs_values() {
        // RECLAIM_COMPLETE4args is a single boolean (rca_one_fs).
        // Linux mount path always sends rca_one_fs=false at mount-up;
        // a recover-from-restart path may send true. Both succeed.
        for one_fs in [false, true] {
            let mut w = XdrWriter::new();
            w.write_bool(one_fs);
            let bytes = w.into_bytes();
            let mut reader = XdrReader::new(&bytes);
            let (status, body) = op_reclaim_complete(&mut reader).await;
            assert_eq!(
                status,
                nfs4_status::NFS4_OK,
                "RECLAIM_COMPLETE(rca_one_fs={one_fs}) must succeed"
            );
            let mut r = XdrReader::new(&body);
            assert_eq!(r.read_u32().unwrap(), op::RECLAIM_COMPLETE);
            assert_eq!(r.read_u32().unwrap(), nfs4_status::NFS4_OK);
        }
    }

    // ---------- CREATE NF4LNK response shape (RFC 7530 §16.4) ----------

    /// Closes #53: `ln -s target lnk` over an NFSv4.2 mount returned
    /// `Input/output error`. Root cause is in the CREATE4resok wire
    /// encoding for NF4LNK (and NF4DIR — same encoder path): cinfo
    /// is `bool atomic + uint64 before + uint64 after` = 20 bytes,
    /// but op_create wrote just a 4-byte `bool false`. The kernel
    /// decoder reads the next 16 bytes (the actual `attrsset`
    /// bitmap + GETATTR opcode) as cinfo's u64s, then fails the
    /// rest of the COMPOUND parse → EIO surfaces at the syscall.
    ///
    /// This test wire-builds a SYMLINK CREATE4args, calls op_create,
    /// and decodes the response per RFC 7530 §16.4. Pre-fix the
    /// decode reaches a `change_info4` that's only 4 bytes (just
    /// the atomic bool, missing the two u64s) followed by what
    /// should be the attrsset count. We assert the encoder writes
    /// 20 bytes for cinfo and an attrsset that decodes as a valid
    /// bitmap4.
    #[tokio::test(flavor = "multi_thread")]
    async fn op_create_nflnk_response_includes_full_change_info4() {
        let ctx = test_ctx();
        // Anchor at the namespace root so the symlink lands in
        // a known directory; the dispatcher does this naturally via
        // PUTROOTFH but the test calls op_create directly.
        let root = ctx.handles.root_handle();
        let mut state = CompoundState {
            current_fh: Some(root),
            saved_fh: None,
            current_stateid: None,
            changed: None,
            client: None,
        };

        // CREATE4args (RFC 7530 §16.4 + §3.3.13):
        //   createtype4 objtype   = union switch(u32 type) {
        //                              NF4LNK (5): linktext4 linkdata;
        //                              ...
        //                            }
        //   component4   objname  = string
        //   fattr4       createattrs = bitmap4 + attr_vals<>
        let mut w = XdrWriter::new();
        w.write_u32(5); // NF4LNK
        w.write_string("/tmp/target"); // linkdata
        w.write_string("the-link"); // objname
        w.write_u32(0); // attrsset bitmap count
        w.write_opaque(&[]); // attrsset values (empty)
        let bytes = w.into_bytes();

        let mut reader = XdrReader::new(&bytes);
        let (status, body) = op_create(&mut reader, &ctx, &mut state).await;
        assert_eq!(
            status,
            nfs4_status::NFS4_OK,
            "ctx.symlink should succeed (target stored as inline composition data)"
        );

        // Decode the response per RFC 7530 §16.4 CREATE4resok:
        //   uint32_t opcode (op::CREATE = 6)
        //   uint32_t status
        //   change_info4 cinfo {
        //     bool   atomic;
        //     uint64 before;
        //     uint64 after;
        //   }
        //   bitmap4 attrset {
        //     uint32 count;
        //     uint32 words<count>;
        //   }
        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32().expect("opcode"), op::CREATE);
        assert_eq!(r.read_u32().expect("status"), nfs4_status::NFS4_OK);

        // cinfo.atomic — the boolean. Encoder is allowed to set this
        // false (we don't claim atomicity).
        let _atomic = r.read_bool().expect("cinfo.atomic must be readable");
        // cinfo.before — pre-fix THIS read fails (decoder hits the
        // attrsset count where it expects a u64).
        let before = r.read_u64().expect(
            "cinfo.before must be a u64 per RFC 7530 §3.3.3 — missing from CREATE4resok (#53)",
        );
        let after = r
            .read_u64()
            .expect("cinfo.after must be a u64 per RFC 7530 §3.3.3");
        // Spec allows arbitrary values; we just need them present so
        // the kernel decoder doesn't slide.
        let _ = (before, after);

        // Now the attrsset bitmap MUST be readable. Pre-fix the
        // decoder ate the attrsset's u32 count as part of cinfo and
        // there are no bytes left here.
        let attrset_count = r
            .read_u32()
            .expect("attrsset bitmap count must be readable");
        for _ in 0..attrset_count {
            let _ = r
                .read_u32()
                .expect("attrsset bitmap words must be readable");
        }
    }

    /// #65 RCA — REMOVE4resok must emit a 20-byte change_info4, not
    /// 4 bytes. Pre-fix the kernel decoder slid into the next op
    /// (or into the COMPOUND trailer) and surfaced as EIO at the
    /// `unlink(2)` syscall — exactly the symptom that masqueraded
    /// as a `fio --direct=1` wedge during the 2026-05-17 GCP run.
    #[tokio::test(flavor = "multi_thread")]
    async fn op_remove_response_includes_full_change_info4() {
        let ctx = test_ctx();
        let name = "rm-probe.bin";
        ctx.write_named(name, b"hello".to_vec())
            .await
            .expect("seed file via write_named");

        let mut w = XdrWriter::new();
        w.write_string(name); // REMOVE4args: component4 target
        let bytes = w.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let state = CompoundState {
            current_fh: Some(ctx.handles.pseudo_root_handle()),
            saved_fh: Some(ctx.handles.pseudo_root_handle()),
            current_stateid: None,
            changed: None,
            client: None,
        };
        let (status, body) = op_remove(&mut reader, &ctx, &state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        // Decode REMOVE4res: opcode + status + change_info4 (20 bytes).
        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32().expect("opcode"), op::REMOVE);
        assert_eq!(r.read_u32().expect("status"), nfs4_status::NFS4_OK);
        let _atomic = r
            .read_bool()
            .expect("REMOVE4resok.cinfo.atomic must be a bool");
        let _before = r.read_u64().expect(
            "REMOVE4resok.cinfo.before must be a u64 per RFC 7530 §3.3.3 — missing pre-fix (#65)",
        );
        let _after = r
            .read_u64()
            .expect("REMOVE4resok.cinfo.after must be a u64");
        assert_eq!(
            r.remaining(),
            0,
            "REMOVE4resok must be exactly opcode + status + change_info4 (28 bytes); \
             any trailing bytes indicate either an over-emit on the success path or a \
             missed read on the test side"
        );
    }

    /// #65 RCA — RENAME4resok carries TWO change_info4 records
    /// (source dir + target dir). Pre-fix emitted 2 × 4 bytes
    /// instead of 2 × 20.
    #[tokio::test(flavor = "multi_thread")]
    async fn op_rename_response_includes_two_full_change_info4() {
        let ctx = test_ctx();
        let old = "rn-probe-old.bin";
        let new_name = "rn-probe-new.bin";
        ctx.write_named(old, b"x".to_vec())
            .await
            .expect("seed file via write_named");

        let mut w = XdrWriter::new();
        w.write_string(old); // oldname
        w.write_string(new_name); // newname
        let bytes = w.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let state = CompoundState {
            current_fh: Some(ctx.handles.pseudo_root_handle()),
            saved_fh: Some(ctx.handles.pseudo_root_handle()),
            current_stateid: None,
            changed: None,
            client: None,
        };
        let (status, body) = op_rename(&mut reader, &ctx, &state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);

        // RENAME4res: opcode + status + source_cinfo (20) + target_cinfo (20).
        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32().expect("opcode"), op::RENAME);
        assert_eq!(r.read_u32().expect("status"), nfs4_status::NFS4_OK);
        let _sa = r.read_bool().expect("source.atomic");
        let _sb = r
            .read_u64()
            .expect("RENAME4resok source_cinfo.before must be a u64 — missing pre-fix (#65)");
        let _se = r.read_u64().expect("source_cinfo.after");
        let _ta = r.read_bool().expect("target.atomic");
        let _tb = r
            .read_u64()
            .expect("RENAME4resok target_cinfo.before must be a u64 — missing pre-fix (#65)");
        let _te = r.read_u64().expect("target_cinfo.after");
        assert_eq!(
            r.remaining(),
            0,
            "RENAME4resok is exactly opcode + status + 2× change_info4 (48 bytes)"
        );
    }

    /// A gateway whose I-V3 read floor is never met.
    struct FloorRefusingGateway;

    #[async_trait::async_trait]
    impl GatewayOps for FloorRefusingGateway {
        async fn read(
            &self,
            _req: crate::ops::ReadRequest,
        ) -> Result<crate::ops::ReadResponse, GatewayError> {
            Err(GatewayError::Upstream("not reached".into()))
        }
        async fn write(
            &self,
            _req: crate::ops::WriteRequest,
        ) -> Result<crate::ops::WriteResponse, GatewayError> {
            Err(GatewayError::Upstream("not reached".into()))
        }
        async fn posix_read_floor(&self, _namespace_id: NamespaceId) -> Result<(), GatewayError> {
            Err(GatewayError::ServiceUnavailable(
                "I-V3 floor not met".into(),
            ))
        }
    }

    async fn compound_reply(ops: &[u32]) -> Vec<u8> {
        let ctx = NfsContext::new(
            NfsGateway::new(FloorRefusingGateway),
            kiseki_common::rights::Requester::unidentified(OrgId(uuid::Uuid::nil())),
            NamespaceId(uuid::Uuid::from_u128(1)),
        );
        let mut w = XdrWriter::new();
        w.write_opaque(&[]); // tag
        w.write_u32(1); // minor version
        w.write_u32(u32::try_from(ops.len()).unwrap());
        for op in ops {
            w.write_u32(*op); // args are never read: the gate refuses first
        }
        let body = w.into_bytes();
        let header = RpcCallHeader {
            xid: 7,
            program: 100_003,
            version: 4,
            procedure: 1,
        };
        dispatch_compound(
            &header,
            &mut XdrReader::new(&body),
            &ctx,
            &SessionManager::new(),
        )
        .await
    }

    fn tail_u32s(reply: &[u8], n: usize) -> Vec<u32> {
        reply[reply.len() - 4 * n..]
            .chunks(4)
            .map(|c| u32::from_be_bytes(c.try_into().unwrap()))
            .collect()
    }

    /// I-V3: an unmet read floor refuses the COMPOUND at its first reading
    /// or mutating op with NFS4ERR_DELAY, before that op runs. SETATTR's
    /// result carries its (empty) `attrsset` bitmap after the status; a
    /// void-on-error op's does not.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unmet_read_floor_delays_the_compound_before_its_first_op() {
        let reply = compound_reply(&[op::SETATTR]).await;
        assert_eq!(
            tail_u32s(&reply, 4),
            vec![1, op::SETATTR, nfs4_status::NFS4ERR_DELAY, 0],
            "one result: SETATTR, DELAY, empty attrsset"
        );
        let reply = compound_reply(&[op::LOOKUP]).await;
        assert_eq!(
            tail_u32s(&reply, 3),
            vec![1, op::LOOKUP, nfs4_status::NFS4ERR_DELAY],
        );
        // Filehandle plumbing alone does not take the barrier.
        let reply = compound_reply(&[op::PUTROOTFH]).await;
        assert_eq!(
            tail_u32s(&reply, 2),
            vec![op::PUTROOTFH, nfs4_status::NFS4_OK]
        );
    }

    const NO_KEY: Option<kiseki_composition::sealing::DeltaCodecError> =
        Some(kiseki_composition::sealing::DeltaCodecError::KeyUnavailable);
    const SHREDDED: Option<kiseki_composition::sealing::DeltaCodecError> =
        Some(kiseki_composition::sealing::DeltaCodecError::TenantShredded);

    /// One COMPOUND of `PUTROOTFH` and `op` with `args`; its last status.
    async fn root_op(
        ctx: &NfsContext<InMemoryGateway>,
        sessions: &SessionManager,
        op_code: u32,
        args: impl FnOnce(&mut XdrWriter),
    ) -> u32 {
        let mut w = XdrWriter::new();
        w.write_opaque(&[]); // tag
        w.write_u32(1); // minor version
        w.write_u32(2);
        w.write_u32(op::PUTROOTFH);
        w.write_u32(op_code);
        args(&mut w);
        let body = w.into_bytes();
        let header = RpcCallHeader {
            xid: 7,
            program: 100_003,
            version: 4,
            procedure: 1,
        };
        let reply = dispatch_compound(&header, &mut XdrReader::new(&body), ctx, sessions).await;
        // xid, REPLY, accepted, verifier (2), SUCCESS, then COMPOUND status.
        u32::from_be_bytes(reply[24..28].try_into().unwrap())
    }

    /// I-L7: without the tenant's key a name is neither found nor missing.
    /// A retriable failure asks for a retry, a shred is final, and neither
    /// is `NOENT`, for a file this node has in its directory index as for
    /// one it has not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_without_its_key_is_not_a_missing_file() {
        let (ctx, keys) = crate::test_keys::nfs_ctx();
        let sessions = SessionManager::new();
        ctx.write_named("known", b"x".to_vec()).await.unwrap();
        for (verdict, want) in [
            (NO_KEY, nfs4_status::NFS4ERR_DELAY),
            (SHREDDED, nfs4_status::NFS4ERR_IO),
        ] {
            keys.set(verdict);
            for name in ["known", "unknown"] {
                for op_code in [op::LOOKUP, op::REMOVE] {
                    let got = root_op(&ctx, &sessions, op_code, |w| w.write_string(name)).await;
                    assert_eq!(got, want, "{verdict:?}: op {op_code} on {name}");
                }
            }
            let got = root_op(&ctx, &sessions, op::RENAME, |w| {
                w.write_string("known");
                w.write_string("moved");
            })
            .await;
            assert_eq!(got, want, "{verdict:?}: RENAME");
        }
    }

    /// CLOSE is where buffered writes are stored. One that cannot be stored
    /// is reported, and a retriable failure keeps the data for the retry.
    #[tokio::test(flavor = "multi_thread")]
    async fn close_reports_a_write_it_could_not_store() {
        let (ctx, keys) = crate::test_keys::nfs_ctx();
        let sessions = SessionManager::new();
        let fh = ctx.open_or_create("f", CreateHow::Guarded).await.unwrap();
        ctx.buffer_write(&fh, 0, b"payload").await.unwrap();
        let client = a_client(&sessions);
        let sid = sessions.open_file(&client, b"owner", fh).unwrap();
        let mut args = XdrWriter::new();
        args.write_u32(0); // seqid
        args.write_opaque_fixed(&sid.0);
        let args = args.into_bytes();
        let mut state = CompoundState {
            current_fh: Some(fh),
            saved_fh: None,
            current_stateid: Some(sid),
            changed: None,
            client: Some(client.clone()),
        };

        keys.set(NO_KEY);
        let (status, _) = op_close(&mut XdrReader::new(&args), &ctx, &sessions, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4ERR_DELAY);

        keys.set(None);
        let (status, _) = op_close(&mut XdrReader::new(&args), &ctx, &sessions, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);
        let (fh, _) = ctx.lookup_by_name("f").await.unwrap().unwrap();
        assert_eq!(ctx.read(&fh, 0, 64).await.unwrap().data, b"payload");

        // A final failure is reported too, and ends the open.
        let fh = ctx.open_or_create("g", CreateHow::Guarded).await.unwrap();
        ctx.buffer_write(&fh, 0, b"lost").await.unwrap();
        let client = a_client(&sessions);
        let sid = sessions.open_file(&client, b"owner", fh).unwrap();
        let mut args = XdrWriter::new();
        args.write_u32(0);
        args.write_opaque_fixed(&sid.0);
        state.current_fh = Some(fh);
        keys.set(SHREDDED);
        let args = args.into_bytes();
        let (status, _) = op_close(&mut XdrReader::new(&args), &ctx, &sessions, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4ERR_SERVERFAULT);
        assert!(
            sessions.close_file(&client, &sid).is_err(),
            "the open is gone"
        );
    }

    /// A file has one name (ADR-013, "Hard links are not built").
    #[test]
    fn link_is_refused() {
        let mut args = XdrWriter::new();
        args.write_string("link");
        let args = args.into_bytes();
        let mut reader = XdrReader::new(&args);
        let (status, _) = op_link(&mut reader);
        assert_eq!(status, nfs4_status::NFS4ERR_NOTSUPP);
        assert_eq!(reader.remaining(), 0, "the next op starts here");
    }
}
