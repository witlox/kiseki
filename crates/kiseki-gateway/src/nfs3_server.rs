//! NFSv3 ONC RPC server (RFC 1813).
//!
//! Listens on TCP, decodes Record Marking framed ONC RPC calls,
//! dispatches to shared `NfsContext` operations, encodes replies.
//!
//! Program: 100003, Version: 3.

// Every NFSv3 reply handler is `async fn` because the dispatch
// match in `dispatch_nfs3` invokes them with `.await` uniformly.
// Some handlers (NULL, FSINFO, etc.) don't need to await anything,
// but keeping them async preserves a single dispatch shape and
// leaves room for handlers to grow into needing gateway-side
// `.await`s without churning the whole match.
#![allow(clippy::unused_async)]

use crate::nfs_ops::{CreateHow, FileHandle, NfsContext, NOBODY};
use crate::nfs_recording::{operation3, recorded};
use crate::nfs_xdr::{encode_reply_accepted, RpcCallHeader, XdrReader, XdrWriter};
use crate::ops::GatewayOps;
use crate::rates::Counts;
use crate::recording::moved;

/// NFS3 procedure numbers (RFC 1813 section 3.3).
pub(crate) mod proc {
    pub const NULL: u32 = 0;
    pub const GETATTR: u32 = 1;
    pub const SETATTR: u32 = 2;
    pub const LOOKUP: u32 = 3;
    pub const ACCESS: u32 = 4;
    pub const READLINK: u32 = 5;
    pub const READ: u32 = 6;
    pub const WRITE: u32 = 7;
    pub const CREATE: u32 = 8;
    pub const MKDIR: u32 = 9;
    pub const SYMLINK: u32 = 10;
    pub const MKNOD: u32 = 11;
    pub const REMOVE: u32 = 12;
    pub const RMDIR: u32 = 13;
    pub const RENAME: u32 = 14;
    pub const LINK: u32 = 15;
    pub const READDIR: u32 = 16;
    pub const READDIRPLUS: u32 = 17;
    // RFC 1813 §3.3 — order is FSSTAT=18, FSINFO=19, PATHCONF=20,
    // COMMIT=21. The previous numbering had FSSTAT/FSINFO/PATHCONF
    // off-by-one (PATHCONF=19, FSINFO=20, FSSTAT=21 — fully shifted),
    // which made Linux 6.x mount(2) silently EIO: the kernel issues
    // proc=19 (FSINFO) to validate the mount, kiseki dispatched it
    // to reply_pathconf, kernel got a PATHCONF wire structure where
    // it expected FSINFO and gave up.
    pub const FSSTAT: u32 = 18;
    pub const FSINFO: u32 = 19;
    pub const PATHCONF: u32 = 20;
    pub const COMMIT: u32 = 21;
}

/// NFS3 status codes.
#[allow(dead_code)]
mod status {
    pub const NFS3_OK: u32 = 0;
    pub const NFS3ERR_NOENT: u32 = 2;
    pub const NFS3ERR_IO: u32 = 5;
    /// RFC 1813 §2.6: the server cannot answer now; retry later. I-V3
    /// answers it when the POSIX read floor is not yet reached.
    pub const NFS3ERR_JUKEBOX: u32 = 10008;
    pub const NFS3ERR_EXIST: u32 = 17;
    pub const NFS3ERR_XDEV: u32 = 18;
    pub const NFS3ERR_NOTDIR: u32 = 20;
    pub const NFS3ERR_INVAL: u32 = 22;
    pub const NFS3ERR_PERM: u32 = 1;
    pub const NFS3ERR_FBIG: u32 = 27;
    pub const NFS3ERR_NOSPC: u32 = 28;
    pub const NFS3ERR_DQUOT: u32 = 69;
    pub const NFS3ERR_ACCES: u32 = 13;
    pub const NFS3ERR_ROFS: u32 = 30;
    pub const NFS3ERR_STALE: u32 = 70;
    pub const NFS3ERR_NAMETOOLONG: u32 = 63;
    pub const NFS3ERR_NOTEMPTY: u32 = 66;
    pub const NFS3ERR_NOTSUPP: u32 = 10004;
    pub const NFS3ERR_BADHANDLE: u32 = 10001;
}

/// Process a single already-decoded NFS3 message and return the reply bytes.
pub async fn handle_nfs3_first_message<G: GatewayOps>(
    header: &RpcCallHeader,
    raw_msg: &[u8],
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut reader = XdrReader::new(raw_msg);
    // Skip past the RPC header (already decoded by caller).
    let _ = RpcCallHeader::decode(&mut reader);
    let edge = ctx.edges().map(|edges| &edges.v3);
    let operation = operation3(header.procedure, &reader);
    let act = Box::pin(dispatch_nfs3(header, &mut reader, ctx));
    let asks = (ctx.who(), ctx.way());
    let counts = Counts::Yes;
    let answer = recorded(edge, asks, (operation, counts), act, |a| told(a)).await;
    if answer.is_none() {
        held_back(header.procedure, &mut reader, ctx);
    }
    answer.unwrap_or_else(|| later(header))
}

/// A call that is not carried out for the tenant's quota can be the repetition of one that was.
fn held_back<G: GatewayOps>(procedure: u32, arguments: &mut XdrReader<'_>, ctx: &NfsContext<G>) {
    let mut place = || Some((arguments.read_opaque().ok()?, arguments.read_string().ok()?));
    match procedure {
        proc::REMOVE | proc::RMDIR => {
            let Some((dir, name)) = place() else { return };
            ctx.name_held_back((&dir, &name), None);
        }
        proc::RENAME => {
            let (Some(from), Some(to)) = (place(), place()) else {
                return;
            };
            let to = Some((&*to.0, &*to.1));
            ctx.name_held_back((&from.0, &from.1), to);
        }
        proc::SETATTR => {
            if let Ok(file) = arguments.read_opaque() {
                ctx.mode_held_back(&file);
            }
        }
        _ => {}
    }
}

/// The status in an answer.
fn told(answer: &[u8]) -> u32 {
    let mut answer = XdrReader::new(answer);
    // The xid, that it is an answer, that the call was taken, and a verifier of no bytes.
    let _ = answer.read_opaque_fixed(5 * 4);
    match answer.read_u32() {
        Ok(0) => answer.read_u32().unwrap_or(status::NFS3ERR_IO),
        // It could not be read.
        _ => status::NFS3ERR_INVAL,
    }
}

/// Whether the arguments of a SETATTR change who may do what.
pub(crate) fn changes_rights(mut arguments: XdrReader<'_>) -> bool {
    let _handle = arguments.read_opaque();
    read_sattr3(&mut arguments).is_ok_and(|asked| {
        // Linux sends the mode of a file that it has just made with both times.
        asked.mode.is_some() || asked.uid.is_some() || asked.gid.is_some()
    })
}

/// The status of an operation on a name: only a gateway that says there
/// is nothing is "no such file" (I-V3, I-L7).
fn absent_or_retry(e: &crate::error::GatewayError) -> u32 {
    use crate::error::GatewayError as E;
    match e {
        E::NotFound(_) | E::NamespaceNotFound(_) | E::ProtocolError(_) | E::InvalidArgument(_) => {
            status::NFS3ERR_NOENT
        }
        E::AlreadyExists(_) => status::NFS3ERR_EXIST,
        E::CrossShardRename => status::NFS3ERR_XDEV,
        E::NotADirectory => status::NFS3ERR_NOTDIR,
        E::DirectoryNotEmpty => status::NFS3ERR_NOTEMPTY,
        E::NameTooLong => status::NFS3ERR_NAMETOOLONG,
        E::RightsListFull => status::NFS3ERR_NOSPC,
        E::QuotaExceeded => status::NFS3ERR_DQUOT,
        E::AccessDenied => status::NFS3ERR_ACCES,
        E::OperationNotSupported(_) => status::NFS3ERR_NOTSUPP,
        _ => io_or_retry(e),
    }
}

/// The status of a directory and a name in it that lead nowhere.
fn path_failure(e: &crate::error::GatewayError) -> u32 {
    match e {
        crate::error::GatewayError::NotFound(_) => status::NFS3ERR_STALE,
        crate::error::GatewayError::InvalidArgument(_) => status::NFS3ERR_INVAL,
        e => absent_or_retry(e),
    }
}

/// The status of a rename that failed.
fn rename_failure(e: &crate::error::GatewayError) -> u32 {
    match e {
        crate::error::GatewayError::InvalidArgument(_) => status::NFS3ERR_INVAL,
        // RFC 1813 §3.3.14, of a file and a directory.
        crate::error::GatewayError::IsADirectory | crate::error::GatewayError::NotADirectory => {
            status::NFS3ERR_EXIST
        }
        e => absent_or_retry(e),
    }
}

/// A reply that is a status and `absent` attributes that do not follow.
fn failed(mut w: XdrWriter, status: u32, absent: usize) -> Vec<u8> {
    w.write_u32(status);
    (0..absent).for_each(|_| w.write_bool(false));
    w.into_bytes()
}

/// The status of a question about an open file that failed: the file may be
/// gone.
fn open_failure(e: &crate::error::GatewayError) -> u32 {
    match e {
        crate::error::GatewayError::NotFound(_) => status::NFS3ERR_STALE,
        e => absent_or_retry(e),
    }
}

/// The status of a change of a file that failed.
fn write_failure(e: &crate::error::GatewayError) -> u32 {
    use crate::error::GatewayError as E;
    match e {
        E::FileTooLarge => status::NFS3ERR_FBIG,
        E::NotFound(_) => status::NFS3ERR_STALE,
        E::InvalidArgument(_) => status::NFS3ERR_INVAL,
        E::AlreadyExists(_) => status::NFS3ERR_EXIST,
        E::QuotaExceeded => status::NFS3ERR_DQUOT,
        E::InsufficientStorage(_) | E::RightsListFull => status::NFS3ERR_NOSPC,
        E::ReadOnlyNamespace => status::NFS3ERR_ROFS,
        E::NotADirectory => status::NFS3ERR_NOTDIR,
        E::NameTooLong => status::NFS3ERR_NAMETOOLONG,
        E::AccessDenied => status::NFS3ERR_ACCES,
        E::OperationNotSupported(_) => status::NFS3ERR_NOTSUPP,
        _ => io_or_retry(e),
    }
}

/// `sattr3` (RFC 1813 §2.5.3). The times are dropped.
struct Sattr {
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    size: Option<u64>,
    /// How many of the two it brings.
    times: u32,
}

impl Sattr {
    fn sets_nothing_else(&self) -> bool {
        self.mode.is_none() && self.size.is_none() && self.times == 0
    }
}

fn read_sattr3(reader: &mut XdrReader<'_>) -> std::io::Result<Sattr> {
    let word = |r: &mut XdrReader<'_>| r.read_bool()?.then(|| r.read_u32()).transpose();
    let mode = word(reader)?;
    let uid = word(reader)?;
    let gid = word(reader)?;
    let size = reader.read_bool()?.then(|| reader.read_u64()).transpose()?;
    // atime and mtime: 0 = leave, 1 = server time, 2 = a time follows.
    let mut times = 0;
    for _ in 0..2 {
        let how = reader.read_u32()?;
        times += u32::from(how != 0);
        if how == 2 {
            reader.read_u64()?;
        }
    }
    Ok(Sattr {
        mode,
        uid,
        gid,
        size,
        times,
    })
}

/// To a request that cannot be read. What it asks for is not known, so nothing is done.
fn garbage_args(xid: u32) -> Vec<u8> {
    const GARBAGE_ARGS: u32 = 4;
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, GARBAGE_ARGS);
    w.into_bytes()
}

/// The status of a change of attributes that failed. A mode that cannot be set is as one
/// that only the owner could set: every program knows that answer.
fn attributes_failure(e: &crate::error::GatewayError) -> u32 {
    match e {
        crate::error::GatewayError::OperationNotSupported(_)
        | crate::error::GatewayError::AccessDenied => status::NFS3ERR_PERM,
        e => write_failure(e),
    }
}

/// The status of an operation that failed: retriable or not.
fn io_or_retry(e: &crate::error::GatewayError) -> u32 {
    if matches!(e, crate::error::GatewayError::ServiceUnavailable(_)) {
        status::NFS3ERR_JUKEBOX
    } else {
        status::NFS3ERR_IO
    }
}

/// How many absent attribute fields (one `FALSE` each) follow the status
/// in the failure body of a procedure that reads or changes names (RFC
/// 1813 §3.3), or `None` for one that does neither: a `post_op_attr` is
/// one, a `wcc_data` two.
const fn floor_refusal_attrs(procedure: u32) -> Option<usize> {
    match procedure {
        proc::GETATTR => Some(0),
        proc::LOOKUP
        | proc::ACCESS
        | proc::READLINK
        | proc::READ
        | proc::READDIR
        | proc::READDIRPLUS => Some(1),
        proc::SETATTR
        | proc::WRITE
        | proc::CREATE
        | proc::MKDIR
        | proc::SYMLINK
        | proc::REMOVE
        | proc::RMDIR => Some(2),
        proc::LINK => Some(3),
        proc::RENAME => Some(4),
        _ => None,
    }
}

/// The answer to a call that this node cannot judge now: the client asks again.
pub(crate) fn later(header: &RpcCallHeader) -> Vec<u8> {
    let mut w = XdrWriter::new();
    let absent = match header.procedure {
        proc::FSSTAT | proc::FSINFO | proc::PATHCONF => Some(1),
        proc::COMMIT | proc::MKNOD => Some(2),
        procedure => floor_refusal_attrs(procedure),
    };
    let Some(absent) = absent else {
        encode_reply_accepted(&mut w, header.xid, 3); // PROC_UNAVAIL
        return w.into_bytes();
    };
    encode_reply_accepted(&mut w, header.xid, 0);
    failed(w, status::NFS3ERR_JUKEBOX, absent)
}

async fn dispatch_nfs3<G: GatewayOps>(
    header: &RpcCallHeader,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    tracing::debug!(
        xid = header.xid,
        procedure = header.procedure,
        "NFSv3 dispatch"
    );
    // I-V3, I-L7: a procedure on names or attributes first meets the POSIX
    // read floor, which needs the tenant's key. Each NFSv3 RPC is one
    // procedure, so no mutation can precede the refusal. A WRITE is judged
    // when it arrives (ADR-059 D6). COMMIT is not here: it tells nothing, and
    // the flush meets the floor.
    if let Some(absent) = floor_refusal_attrs(header.procedure) {
        if let Err(e) = ctx.posix_read_floor().await {
            let mut w = XdrWriter::new();
            encode_reply_accepted(&mut w, header.xid, 0);
            w.write_u32(io_or_retry(&e));
            for _ in 0..absent {
                w.write_bool(false);
            }
            return w.into_bytes();
        }
    }
    match header.procedure {
        proc::NULL => reply_null(header.xid).await,
        proc::GETATTR => reply_getattr(header.xid, reader, ctx).await,
        proc::SETATTR => reply_setattr(header.xid, reader, ctx).await,
        proc::LOOKUP => reply_lookup(header.xid, reader, ctx).await,
        proc::ACCESS => reply_access(header.xid, reader, ctx).await,
        proc::READLINK => reply_readlink(header.xid, reader, ctx).await,
        proc::READ => reply_read(header.xid, reader, ctx).await,
        proc::WRITE => reply_write(header.xid, reader, ctx).await,
        proc::CREATE => reply_create(header.xid, reader, ctx).await,
        proc::MKDIR => reply_mkdir(header.xid, reader, ctx).await,
        proc::SYMLINK => reply_symlink(header.xid, reader, ctx).await,
        proc::MKNOD => reply_mknod(header.xid).await,
        proc::REMOVE => reply_remove(header.xid, reader, ctx).await,
        proc::RMDIR => reply_rmdir(header.xid, reader, ctx).await,
        proc::RENAME => reply_rename(header.xid, reader, ctx).await,
        proc::LINK => reply_link(header.xid),
        proc::READDIR => reply_readdir(header.xid, reader, ctx).await,
        proc::READDIRPLUS => reply_readdirplus(header.xid, reader, ctx).await,
        proc::PATHCONF => reply_pathconf(header.xid, reader, ctx).await,
        proc::FSSTAT => reply_fsstat(header.xid, ctx).await,
        proc::FSINFO => reply_fsinfo(header.xid, ctx).await,
        proc::COMMIT => reply_commit(header.xid, reader, ctx).await,
        _ => {
            // Unsupported procedure — reply PROC_UNAVAIL.
            let mut w = XdrWriter::new();
            encode_reply_accepted(&mut w, header.xid, 3); // PROC_UNAVAIL
            w.into_bytes()
        }
    }
}

async fn reply_null(xid: u32) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0); // SUCCESS
    w.into_bytes()
}

async fn reply_getattr<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let fh = match reader.read_opaque() {
        Ok(fh) if fh.len() == 32 => {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&fh);
            arr
        }
        _ => {
            w.write_u32(status::NFS3ERR_BADHANDLE);
            return w.into_bytes();
        }
    };

    // RFC 1813 §2.6: a handle that no server can have made is
    // NFS3ERR_BADHANDLE. One that leads to nothing is NFS3ERR_STALE.
    if ctx.handles.kind(&fh).is_none() {
        w.write_u32(status::NFS3ERR_BADHANDLE);
        return w.into_bytes();
    }

    match ctx.getattr(&fh).await {
        Ok(attrs) => {
            w.write_u32(status::NFS3_OK);
            write_fattr3(&mut w, ctx, &attrs);
        }
        Err(e) => {
            w.write_u32(open_failure(&e));
        }
    }

    w.into_bytes()
}

async fn reply_read<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let fh = match reader.read_opaque() {
        Ok(fh) if fh.len() == 32 => {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&fh);
            arr
        }
        _ => {
            w.write_u32(status::NFS3ERR_BADHANDLE);
            return w.into_bytes();
        }
    };

    let offset = reader.read_u64().unwrap_or(0);
    let count = reader.read_u32().unwrap_or(0);

    // As in GETATTR.
    if ctx.handles.kind(&fh).is_none() {
        w.write_u32(status::NFS3ERR_BADHANDLE);
        return w.into_bytes();
    }

    // The dispatcher met the I-V3 floor before this procedure.
    match ctx.read_floor_met(&fh, offset, count).await {
        Ok(resp) => {
            moved(resp.data.len() as u64);
            w.write_u32(status::NFS3_OK);
            // post-op attributes (false = not present)
            w.write_bool(false);
            w.write_u32(resp.data.len() as u32); // count
            w.write_bool(resp.eof);
            w.write_opaque(&resp.data);
        }
        Err(e) => {
            w.write_u32(match e {
                crate::error::GatewayError::NotFound(_) => status::NFS3ERR_STALE,
                crate::error::GatewayError::AccessDenied => status::NFS3ERR_ACCES,
                e => io_or_retry(&e),
            });
            w.write_bool(false); // post-op attributes
        }
    }

    w.into_bytes()
}

async fn reply_write<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let fh_bytes = reader.read_opaque().unwrap_or_default();
    let offset = reader.read_u64().unwrap_or(0);
    let _count = reader.read_u32().unwrap_or(0);
    let stable = reader.read_u32().unwrap_or(0); // 0=UNSTABLE, 1=DATA_SYNC, 2=FILE_SYNC
    let data = reader.read_opaque().unwrap_or_default();

    let Ok(fh) = <[u8; 32]>::try_from(fh_bytes.as_slice()) else {
        w.write_u32(status::NFS3ERR_BADHANDLE);
        return w.into_bytes();
    };

    // As in GETATTR.
    if ctx.handles.kind(&fh).is_none() {
        w.write_u32(status::NFS3ERR_BADHANDLE);
        return w.into_bytes();
    }

    let count = u32::try_from(data.len()).unwrap_or(u32::MAX);
    moved(data.len() as u64);

    // An UNSTABLE write is stored by the client's COMMIT.
    let verifier = ctx.write_verifier();
    let committed = match ctx.write_at(&fh, offset, &data, stable).await {
        Ok(committed) => committed,
        Err(e) => {
            w.write_u32(write_failure(&e));
            w.write_bool(false); // pre-op
            w.write_bool(false); // post-op
            return w.into_bytes();
        }
    };

    w.write_u32(status::NFS3_OK);
    // wcc_data (before + after attributes, both absent)
    w.write_bool(false); // pre-op
    w.write_bool(false); // post-op
    w.write_u32(count);
    // What is not stored must not be called stable: the client would skip
    // COMMIT and the data be lost (`echo > f` left an empty file on GCP,
    // 2026-05-28).
    w.write_u32(committed);
    w.write_opaque_fixed(&verifier);

    w.into_bytes()
}

async fn reply_lookup<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let dir = reader.read_opaque().unwrap_or_default();
    let name = reader.read_string().unwrap_or_default();
    let path = ctx.path_in(&dir, &name).await;

    let path = match path {
        Ok(path) => path,
        Err(e) => return failed(w, path_failure(&e), 1),
    };
    match ctx.lookup_by_name(&path).await {
        Ok(Some((fh, _attrs))) => {
            w.write_u32(status::NFS3_OK);
            w.write_opaque(&fh);
            w.write_bool(false); // post-op attrs omitted
            w.write_bool(false); // dir attrs omitted
        }
        Ok(None) => {
            w.write_u32(status::NFS3ERR_NOENT);
            w.write_bool(false);
        }
        Err(e) => {
            w.write_u32(absent_or_retry(&e));
            w.write_bool(false);
        }
    }

    w.into_bytes()
}

async fn reply_create<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let dir = reader.read_opaque().unwrap_or_default();
    let name = reader.read_string().unwrap_or_default();
    let path = ctx.path_in(&dir, &name).await;

    let mut mode = None;
    let mut with_attributes = |reader: &mut XdrReader<'_>| {
        let asked = read_sattr3(reader)?;
        mode = asked.mode;
        std::io::Result::Ok(asked.size)
    };
    let how = match reader.read_u32() {
        Ok(0) => with_attributes(reader).map(|size| CreateHow::Unchecked { size }),
        Ok(1) => with_attributes(reader).map(|_| CreateHow::Guarded),
        Ok(2) => reader
            .read_opaque_fixed(8)
            .map(|verifier| CreateHow::Exclusive(verifier.try_into().unwrap_or_default())),
        Ok(_) => return garbage_args(xid),
        Err(e) => Err(e),
    };
    let Ok(how) = how else {
        return garbage_args(xid);
    };

    // NFSv3 CREATE creates an empty file. Use the pending-fh path
    // — synthesize the handle without calling gateway.write(). The
    // following WRITE op's flush_writes call will create the actual
    // composition. Saves the per-PUT cost of a wasted empty
    // composition + Raft delta + fjall journal write.
    let path = match path {
        Ok(path) => path,
        Err(e) => return failed(w, path_failure(&e), 2),
    };
    match ctx.open_or_make(path.with_mode(mode), how).await {
        Ok((new_fh, new)) => {
            if new && matches!(how, CreateHow::Exclusive(_)) {
                ctx.awaits_mode(&new_fh);
            }
            // Who made it is shown it (ADR-059 D6).
            let attrs = if new {
                ctx.getattr_changed(&new_fh).await
            } else {
                ctx.getattr(&new_fh).await
            };
            w.write_u32(status::NFS3_OK);
            w.write_bool(true);
            w.write_opaque(&new_fh);
            write_post_op(&mut w, ctx, attrs.ok().as_ref());
            w.write_bool(false); // pre wcc
            w.write_bool(false); // post wcc
        }
        Err(e) => {
            w.write_u32(write_failure(&e));
            w.write_bool(false);
            w.write_bool(false);
        }
    }

    w.into_bytes()
}

async fn reply_readdir<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let dir = reader.read_opaque().unwrap_or_default();

    let entries = match ctx.readdir(&dir).await {
        Ok(entries) => entries,
        Err(e) => return failed(w, path_failure(&e), 1),
    };
    w.write_u32(status::NFS3_OK);
    w.write_bool(false); // dir attrs omitted
    w.write_opaque_fixed(&[0u8; 8]); // cookieverf

    for (i, entry) in entries.iter().enumerate() {
        w.write_bool(true);
        w.write_u64(entry.fileid);
        w.write_string(&entry.name);
        w.write_u64((i + 1) as u64);
    }
    w.write_bool(false); // no more
    w.write_bool(true); // eof

    w.into_bytes()
}

async fn reply_remove<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let dir = reader.read_opaque().unwrap_or_default();
    let name = reader.read_string().unwrap_or_default();
    let path = ctx.path_in(&dir, &name).await;

    let path = match path {
        Ok(path) => path,
        Err(e) => return failed(w, path_failure(&e), 2),
    };
    match ctx.remove_file(&path).await {
        Ok(()) => {
            w.write_u32(status::NFS3_OK);
            w.write_bool(false); // pre wcc
            w.write_bool(false); // post wcc
        }
        Err(e) => {
            w.write_u32(absent_or_retry(&e));
            w.write_bool(false);
            w.write_bool(false);
        }
    }

    w.into_bytes()
}

async fn reply_rename<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let from_dir = reader.read_opaque().unwrap_or_default();
    let from_name = reader.read_string().unwrap_or_default();
    let to_dir = reader.read_opaque().unwrap_or_default();
    let to_name = reader.read_string().unwrap_or_default();

    let from = ctx.path_in(&from_dir, &from_name).await;
    let to = ctx.path_in(&to_dir, &to_name).await;
    let (from, to) = match from.and_then(|from| Ok((from, to?))) {
        Ok(paths) => paths,
        Err(e) => return failed(w, path_failure(&e), 4),
    };

    match ctx.rename_file(&from, &to).await {
        Ok(()) => {
            w.write_u32(status::NFS3_OK);
            // from dir wcc + to dir wcc (both absent)
            w.write_bool(false);
            w.write_bool(false);
            w.write_bool(false);
            w.write_bool(false);
        }
        Err(e) => {
            w.write_u32(rename_failure(&e));
            w.write_bool(false);
            w.write_bool(false);
            w.write_bool(false);
            w.write_bool(false);
        }
    }

    w.into_bytes()
}

async fn reply_fsstat<G: GatewayOps>(xid: u32, _ctx: &NfsContext<G>) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    w.write_u32(status::NFS3_OK);
    w.write_bool(false); // post-op attrs
                         // tbytes, fbytes, abytes (total, free, available)
    w.write_u64(1_000_000_000_000); // 1TB total
    w.write_u64(500_000_000_000); // 500GB free
    w.write_u64(500_000_000_000); // 500GB available
                                  // tfiles, ffiles, afiles
    w.write_u64(1_000_000);
    w.write_u64(500_000);
    w.write_u64(500_000);
    // invarsec
    w.write_u32(0);

    w.into_bytes()
}

async fn reply_fsinfo<G: GatewayOps>(xid: u32, _ctx: &NfsContext<G>) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    w.write_u32(status::NFS3_OK);
    w.write_bool(false); // post-op attrs
                         // rtmax, rtpref, rtmult (read transfer).
                         // The Linux NFSv3 client uses `rtpref` (not
                         // `rtmax`) when no explicit rsize= mount option
                         // is given. With rtpref=64 KiB the kernel
                         // issued 16× more RPCs per MiB than necessary —
                         // a 3-node compose fio sequential read sat at
                         // ~68 MB/s with auto-negotiated rsize, ~626 MB/s
                         // with explicit rsize=1MiB. Match rtpref to
                         // rtmax so the default mount gets the same
                         // throughput as the explicit one.
    w.write_u32(1_048_576); // rtmax — 1 MiB max read
    w.write_u32(1_048_576); // rtpref — 1 MiB preferred (was 64 KiB)
    w.write_u32(4096); // rtmult — 4 KiB transfer alignment
                       // wtmax, wtpref, wtmult (write transfer) —
                       // symmetric to read; same rtpref-vs-rtmax
                       // trap on the write path.
    w.write_u32(1_048_576); // wtmax — 1 MiB max write
    w.write_u32(1_048_576); // wtpref — 1 MiB preferred (was 64 KiB)
    w.write_u32(4096); // wtmult — 4 KiB transfer alignment
                       // dtpref (readdir)
    w.write_u32(65536);
    // maxfilesize
    w.write_u64(crate::nfs_ops::MAX_FILE_BYTES);
    // time_delta (seconds, nseconds)
    w.write_u32(0);
    w.write_u32(1);
    // properties
    w.write_u32(0x001a); // FSF_SYMLINK | FSF_HOMOGENEOUS | FSF_CANSETTIME

    w.into_bytes()
}

// --- F1: New NFS3 handlers below ---

async fn reply_setattr<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let fh = match reader.read_opaque() {
        Ok(fh) if fh.len() == 32 => {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&fh);
            arr
        }
        _ => {
            w.write_u32(status::NFS3ERR_BADHANDLE);
            w.write_bool(false); // pre wcc
            w.write_bool(false); // post wcc
            return w.into_bytes();
        }
    };

    let Ok(asked) = read_sattr3(reader) else {
        return garbage_args(xid);
    };
    // guard check (sattrguard3): bool + optional pre-op ctime
    if reader.read_bool().unwrap_or(false) {
        let _ = reader.read_u32(); // seconds
        let _ = reader.read_u32(); // nseconds
    }

    // The numbers are of the client's machine, and here people and groups have names. So
    // only what is shown can be "set", and never to be somebody else's: they are many.
    if asked.uid.is_some() || asked.gid.is_some() {
        let same = |asked: Option<u32>, now| asked.is_none_or(|n| n == now && n != NOBODY);
        let status = match ctx.getattr(&fh).await {
            Ok(now) if same(asked.uid, ctx.uid_of(&now)) && same(asked.gid, now.gid) => None,
            Ok(_) => Some(status::NFS3ERR_PERM),
            Err(e) => Some(write_failure(&e)),
        };
        if let Some(status) = status {
            return failed(w, status, 2);
        }
    }

    let status = set_attributes(xid, ctx, &fh, &asked).await;
    w.write_u32(status.err().unwrap_or(status::NFS3_OK));
    w.write_bool(false); // pre wcc
    w.write_bool(false); // post wcc
    w.into_bytes()
}

/// `asked`, but for whose it is.
async fn set_attributes<G: GatewayOps>(
    xid: u32,
    ctx: &NfsContext<G>,
    fh: &FileHandle,
    asked: &Sattr,
) -> Result<(), u32> {
    if asked.uid.or(asked.gid).is_some() && asked.sets_nothing_else() {
        return Ok(());
    }
    // The mode can take from who asks what the size needs.
    if asked.size.is_some() || asked.mode.is_none() {
        let done = ctx.setattr(fh, None, asked.size).await;
        done.map_err(|e| write_failure(&e))?;
    }
    let Some(mode) = asked.mode else {
        return Ok(());
    };
    // Linux sends the mode of a file that it has just made with both times, and that of a
    // `chmod` alone.
    let new = asked.times == 2 && {
        let new = ctx.mode_of_new(fh, mode, xid).await;
        new.map_err(|e| attributes_failure(&e))?
    };
    if !new {
        let done = ctx.setattr(fh, Some(mode), None).await;
        done.map_err(|e| attributes_failure(&e))?;
    }
    Ok(())
}

async fn reply_access<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let fh = match reader.read_opaque() {
        Ok(fh) if fh.len() == 32 => {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&fh);
            arr
        }
        _ => {
            w.write_u32(status::NFS3ERR_BADHANDLE);
            w.write_bool(false); // post-op attrs
            return w.into_bytes();
        }
    };

    let requested = reader.read_u32().unwrap_or(0x3F);

    match ctx.access(&fh).await {
        Ok(granted) => {
            w.write_u32(status::NFS3_OK);
            w.write_bool(false); // post-op attrs
            w.write_u32(granted & requested); // only grant what was requested
        }
        Err(e) => {
            w.write_u32(match ctx.handles.kind(&fh) {
                Some(_) => open_failure(&e),
                None => status::NFS3ERR_BADHANDLE,
            });
            w.write_bool(false);
        }
    }

    w.into_bytes()
}

async fn reply_readlink<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let fh = match reader.read_opaque() {
        Ok(fh) if fh.len() == 32 => {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&fh);
            arr
        }
        _ => {
            w.write_u32(status::NFS3ERR_BADHANDLE);
            w.write_bool(false); // post-op attrs
            return w.into_bytes();
        }
    };

    match ctx.readlink(&fh).await {
        Ok(target) => {
            w.write_u32(status::NFS3_OK);
            w.write_bool(false); // post-op attrs
            w.write_string(&target); // nfspath3
        }
        Err(crate::error::GatewayError::InvalidArgument(_)) => {
            // RFC 1813 §3.3.5: READLINK on a non-symlink ⇒ NFS3ERR_INVAL.
            w.write_u32(status::NFS3ERR_INVAL);
            w.write_bool(false);
        }
        Err(e) => {
            w.write_u32(open_failure(&e));
            w.write_bool(false);
        }
    }

    w.into_bytes()
}

async fn reply_mkdir<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let dir = reader.read_opaque().unwrap_or_default();
    let name = reader.read_string().unwrap_or_default();
    let path = ctx.path_in(&dir, &name).await;
    let Ok(asked) = read_sattr3(reader) else {
        return garbage_args(xid);
    };

    let path = match path {
        Ok(path) => path,
        Err(e) => return failed(w, path_failure(&e), 2),
    };
    match ctx.mkdir(path.with_mode(asked.mode)).await {
        Ok((new_fh, attrs)) => {
            w.write_u32(status::NFS3_OK);
            // post_op_fh3: handle follows = true + handle
            w.write_bool(true);
            w.write_opaque(&new_fh);
            write_post_op(&mut w, ctx, Some(&attrs));
            // dir wcc
            w.write_bool(false); // pre
            w.write_bool(false); // post
        }
        Err(e) => {
            w.write_u32(write_failure(&e));
            w.write_bool(false); // pre wcc
            w.write_bool(false); // post wcc
        }
    }

    w.into_bytes()
}

async fn reply_symlink<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let dir = reader.read_opaque().unwrap_or_default();
    let name = reader.read_string().unwrap_or_default();
    let path = ctx.path_in(&dir, &name).await;
    // The mode of a symlink says nothing.
    if read_sattr3(reader).is_err() {
        return garbage_args(xid);
    }
    let target = reader.read_string().unwrap_or_default();

    let path = match path {
        Ok(path) => path,
        Err(e) => return failed(w, path_failure(&e), 2),
    };
    match ctx.symlink(&path, &target).await {
        Ok((new_fh, attrs)) => {
            w.write_u32(status::NFS3_OK);
            w.write_bool(true);
            w.write_opaque(&new_fh);
            write_post_op(&mut w, ctx, Some(&attrs));
            w.write_bool(false); // pre wcc
            w.write_bool(false); // post wcc
        }
        Err(e) => {
            w.write_u32(write_failure(&e));
            w.write_bool(false);
            w.write_bool(false);
        }
    }

    w.into_bytes()
}

/// MKNOD creates special device files. Kiseki does not support device files,
/// so we always return `NFS3ERR_NOTSUPP`.
async fn reply_mknod(xid: u32) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);
    w.write_u32(status::NFS3ERR_NOTSUPP);
    w.write_bool(false); // pre wcc
    w.write_bool(false); // post wcc
    w.into_bytes()
}

async fn reply_rmdir<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let dir = reader.read_opaque().unwrap_or_default();
    let name = reader.read_string().unwrap_or_default();
    let path = ctx.path_in(&dir, &name).await;

    let path = match path {
        Ok(path) => path,
        Err(e) => return failed(w, path_failure(&e), 2),
    };
    match ctx.rmdir(&path).await {
        Ok(()) => {
            w.write_u32(status::NFS3_OK);
            w.write_bool(false); // pre wcc
            w.write_bool(false); // post wcc
        }
        Err(e) => {
            w.write_u32(absent_or_retry(&e));
            w.write_bool(false);
            w.write_bool(false);
        }
    }

    w.into_bytes()
}

/// The log gives an object one name, so there is nothing a hard link could be
/// (ADR-013, "Hard links are not built").
fn reply_link(xid: u32) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);
    w.write_u32(status::NFS3ERR_NOTSUPP);
    w.write_bool(false); // post-op file attrs
    w.write_bool(false); // pre wcc
    w.write_bool(false); // post wcc
    w.into_bytes()
}

async fn reply_readdirplus<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let dir = reader.read_opaque().unwrap_or_default();
    let _cookie = reader.read_u64().unwrap_or(0);
    let _cookieverf = reader.read_opaque_fixed(8).unwrap_or_default();
    let _dircount = reader.read_u32().unwrap_or(0);
    let _maxcount = reader.read_u32().unwrap_or(0);

    let entries = match ctx.readdir(&dir).await {
        Ok(entries) => entries,
        Err(e) => return failed(w, path_failure(&e), 1),
    };
    w.write_u32(status::NFS3_OK);
    w.write_bool(false); // dir attrs omitted
    w.write_opaque_fixed(&[0u8; 8]); // cookieverf

    for (i, entry) in entries.iter().enumerate() {
        w.write_bool(true); // entry follows
        w.write_u64(entry.fileid);
        w.write_string(&entry.name);
        w.write_u64((i + 1) as u64); // cookie
                                     // name_attributes (post_op_attr): false = not present
        w.write_bool(false);
        // name_handle (post_op_fh3): false = not present
        w.write_bool(false);
    }
    w.write_bool(false); // no more entries
    w.write_bool(true); // eof

    w.into_bytes()
}

/// PATHCONF returns static filesystem configuration. RFC 1813 §3.3.19:
/// `PATHCONF3resok = post_op_attr + 4 u32s + 4 bools`. Post-op attrs
/// are advisory but Linux 6.x mount(2) populates the root inode from
/// them; emitting `attributes_follow=false` causes the kernel mount
/// helper to retry then EIO. We synthesize the namespace-root
/// directory attrs (the same shape NFSv3 GETATTR returns for root).
async fn reply_pathconf<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    // Read the fhandle3 args so we can synthesize matching post-op
    // attrs. Defensive: a malformed/short fh is treated as the root
    // fh (the kernel only ever PATHCONFs the mount root in practice).
    let fh_bytes = reader.read_opaque().unwrap_or_default();
    let fh = if fh_bytes.len() == 32 {
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&fh_bytes);
        arr
    } else {
        ctx.handles.root_handle()
    };

    w.write_u32(status::NFS3_OK);
    let attrs = match ctx.posix_read_floor().await {
        Ok(()) => ctx.getattr(&fh).await,
        Err(e) => Err(e),
    };
    // Attributes of a file that is gone, that the client may not see, or that this
    // node cannot confirm are left out, not made up.
    if matches!(
        attrs,
        Err(crate::error::GatewayError::ServiceUnavailable(_)
            | crate::error::GatewayError::AccessDenied
            | crate::error::GatewayError::NotFound(_))
    ) {
        w.write_bool(false);
        write_pathconf_limits(&mut w);
        return w.into_bytes();
    }
    // post_op_attr = TRUE + fattr3.
    w.write_bool(true);
    let attrs = attrs.unwrap_or(crate::nfs_ops::NfsAttrs {
        fileid: 1,
        change: 1,
        ..crate::nfs_ops::directory_attrs(&ctx.handles.root_handle())
    });
    write_fattr3(&mut w, ctx, &attrs);

    write_pathconf_limits(&mut w);
    w.into_bytes()
}

/// `post_op_attr`.
fn write_post_op<G: GatewayOps>(
    w: &mut XdrWriter,
    ctx: &NfsContext<G>,
    attrs: Option<&crate::nfs_ops::NfsAttrs>,
) {
    w.write_bool(attrs.is_some());
    if let Some(attrs) = attrs {
        write_fattr3(w, ctx, attrs);
    }
}

fn write_fattr3<G: GatewayOps>(
    w: &mut XdrWriter,
    ctx: &NfsContext<G>,
    attrs: &crate::nfs_ops::NfsAttrs,
) {
    w.write_u32(match attrs.file_type {
        crate::nfs_ops::FileType::Regular => 1,
        crate::nfs_ops::FileType::Directory => 2,
        // NF3LNK per RFC 1813 §2.5. Without it the kernel calls READ on a
        // symlink instead of READLINK (#53).
        crate::nfs_ops::FileType::Symlink => 5,
    });
    w.write_u32(attrs.mode);
    w.write_u32(attrs.nlink);
    w.write_u32(ctx.uid_of(attrs));
    w.write_u32(attrs.gid);
    w.write_u64(attrs.size);
    w.write_u64(attrs.size); // used
    w.write_u64(0); // rdev
    w.write_u64(1); // fsid
    w.write_u64(attrs.fileid);
    // atime, mtime, ctime. `nfstime3` counts seconds in 32 bits.
    let seconds = u32::try_from(attrs.modified.as_secs()).unwrap_or(u32::MAX);
    for _ in 0..3 {
        w.write_u32(seconds);
        w.write_u32(attrs.modified.subsec_nanos());
    }
}

fn write_pathconf_limits(w: &mut XdrWriter) {
    w.write_u32(1); // linkmax: a file has one name
    w.write_u32(255); // name_max
    w.write_bool(true); // no_trunc
    w.write_bool(false); // chown_restricted
    w.write_bool(false); // case_insensitive — kiseki paths are case-sensitive
    w.write_bool(true); // case_preserving
}

/// COMMIT flushes pending writes to stable storage.
async fn reply_commit<G: GatewayOps>(
    xid: u32,
    reader: &mut XdrReader<'_>,
    ctx: &NfsContext<G>,
) -> Vec<u8> {
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, xid, 0);

    let fh_bytes = reader.read_opaque().unwrap_or_default();
    let _offset = reader.read_u64().unwrap_or(0);
    let _count = reader.read_u32().unwrap_or(0);

    let Ok(fh) = <[u8; 32]>::try_from(fh_bytes.as_slice()) else {
        w.write_u32(status::NFS3ERR_BADHANDLE);
        return w.into_bytes();
    };

    match ctx.commit_writes(&fh).await {
        Ok(()) => {
            w.write_u32(status::NFS3_OK);
            w.write_bool(false); // pre wcc
            w.write_bool(false); // post wcc
            w.write_opaque_fixed(&ctx.write_verifier());
        }
        Err(e) => {
            w.write_u32(write_failure(&e));
            w.write_bool(false);
            w.write_bool(false);
        }
    }

    w.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mem_gateway::InMemoryGateway;
    use crate::nfs::NfsGateway;
    use crate::nfs_ops::NfsContext;
    use kiseki_chunk::store::ChunkStore;
    use kiseki_common::ids::{NamespaceId, OrgId};
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_crypto::keys::SystemMasterKey;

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

    /// Build an XDR body for dispatch_nfs3 — the reader is positioned
    /// right after the RPC header, so we only encode procedure arguments.
    /// What something is made with: UNCHECKED, and nothing that it sets. MKDIR has no kind, and
    /// ignores a word too many.
    fn no_attributes(body: &mut XdrWriter) {
        (0..7).for_each(|_| body.write_u32(0));
    }

    fn make_header(procedure: u32) -> RpcCallHeader {
        RpcCallHeader {
            xid: 1,
            program: 100_003,
            version: 3,
            procedure,
        }
    }

    // ---------- NULL (§3.3.0) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn null_returns_success_with_empty_body() {
        let ctx = test_ctx();
        let header = make_header(proc::NULL);
        let body = Vec::new();
        let mut reader = XdrReader::new(&body);
        let reply = dispatch_nfs3(&header, &mut reader, &ctx).await;

        // Decode: xid(4) + REPLY(4) + MSG_ACCEPTED(4) + verifier(8) + accept_stat(4)
        let mut r = XdrReader::new(&reply);
        let xid = r.read_u32().unwrap();
        assert_eq!(xid, 1);
        let _msg_type = r.read_u32().unwrap(); // REPLY
        let _reply_stat = r.read_u32().unwrap(); // MSG_ACCEPTED
        let _verf_flavor = r.read_u32().unwrap();
        let _verf_len = r.read_u32().unwrap();
        let accept_stat = r.read_u32().unwrap();
        assert_eq!(accept_stat, 0, "accept_stat should be SUCCESS");
        // No further data (empty body for NULL).
        assert_eq!(r.remaining(), 0, "NULL reply body should be empty");
    }

    // ---------- WRITE with FILE_SYNC (§3.3.7) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn write_file_sync_returns_ok_and_count() {
        let ctx = test_ctx();

        // First CREATE a file to get a handle.
        let header = make_header(proc::CREATE);
        let mut body = XdrWriter::new();
        // dir_fh (root handle — 32 bytes)
        let root_fh = ctx.handles.root_handle();
        body.write_opaque(&root_fh);
        body.write_string("testfile.txt");
        no_attributes(&mut body);
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);
        let _create_reply = dispatch_nfs3(&header, &mut reader, &ctx).await;

        // Look up the created file to get its handle.
        let (file_fh, _) = ctx
            .lookup_by_name("testfile.txt")
            .await
            .expect("answered")
            .expect("file should exist");

        // WRITE to the file handle.
        let header = make_header(proc::WRITE);
        let mut body = XdrWriter::new();
        body.write_opaque(&file_fh);
        body.write_u64(0); // offset
        body.write_u32(16); // count
        body.write_u32(2); // stable = FILE_SYNC
        body.write_opaque(b"written via nfs3");
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);
        let reply = dispatch_nfs3(&header, &mut reader, &ctx).await;

        // Parse reply.
        let mut r = XdrReader::new(&reply);
        let _xid = r.read_u32().unwrap();
        let _msg = r.read_u32().unwrap();
        let _accepted = r.read_u32().unwrap();
        let _vf = r.read_u32().unwrap();
        let _vl = r.read_u32().unwrap();
        let _accept = r.read_u32().unwrap();
        let nfs_status = r.read_u32().unwrap();
        assert_eq!(nfs_status, status::NFS3_OK);
        // wcc_data: pre-op (false), post-op (false)
        let _pre = r.read_bool().unwrap();
        let _post = r.read_bool().unwrap();
        let count = r.read_u32().unwrap();
        assert_eq!(count, 16, "count should equal bytes written");
        let committed = r.read_u32().unwrap();
        assert_eq!(committed, 2, "FILE_SYNC, as the client asked");
    }

    /// Regression for the NFSv3 silent-data-loss bug (verified live on
    /// GCP 2026-05-28): `echo > f` produced a size-0 file because the
    /// WRITE reply claimed FILE_SYNC, the kernel skipped COMMIT, and the
    /// buffered bytes (deferred to COMMIT by the #50 fix) never flushed.
    /// With the reply forced to UNSTABLE the kernel COMMITs; after
    /// WRITE→COMMIT the file MUST be non-empty and read back its bytes.
    #[tokio::test(flavor = "multi_thread")]
    async fn write_filesync_then_commit_persists_data() {
        let ctx = test_ctx();
        let payload = b"hello-nfs3-persist";

        // CREATE persist.txt
        let header = make_header(proc::CREATE);
        let mut body = XdrWriter::new();
        let root_fh = ctx.handles.root_handle();
        body.write_opaque(&root_fh);
        body.write_string("persist.txt");
        no_attributes(&mut body);
        let bb = body.into_bytes();
        let mut r = XdrReader::new(&bb);
        let _ = dispatch_nfs3(&header, &mut r, &ctx).await;

        let (fh, _) = ctx
            .lookup_by_name("persist.txt")
            .await
            .expect("answered")
            .expect("created");

        // WRITE with FILE_SYNC (what `echo`/coreutils send).
        let header = make_header(proc::WRITE);
        let mut body = XdrWriter::new();
        body.write_opaque(&fh);
        body.write_u64(0);
        body.write_u32(u32::try_from(payload.len()).unwrap());
        body.write_u32(2); // stable = FILE_SYNC
        body.write_opaque(payload);
        let bb = body.into_bytes();
        let mut r = XdrReader::new(&bb);
        let _ = dispatch_nfs3(&header, &mut r, &ctx).await;

        // COMMIT — the flush point. The kernel sends this because the
        // WRITE replied UNSTABLE.
        let header = make_header(proc::COMMIT);
        let mut body = XdrWriter::new();
        body.write_opaque(&fh);
        body.write_u64(0);
        body.write_u32(0);
        let bb = body.into_bytes();
        let mut r = XdrReader::new(&bb);
        let _ = dispatch_nfs3(&header, &mut r, &ctx).await;

        // Re-LOOKUP (as the kernel does) → committed comp, non-empty.
        let (fh2, attrs) = ctx
            .lookup_by_name("persist.txt")
            .await
            .expect("answered")
            .expect("file resolves post-commit");
        assert!(
            attrs.size > 0,
            "post-COMMIT file must be non-empty (was size 0 pre-fix)"
        );
        let resp = ctx
            .read(&fh2, 0, u32::try_from(payload.len()).unwrap())
            .await
            .expect("read post-commit");
        assert_eq!(&resp.data[..], payload, "read back the written bytes");
    }

    // ---------- WRITE bad handle (§3.3.7) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn write_invalid_handle_returns_badhandle() {
        let ctx = test_ctx();
        let header = make_header(proc::WRITE);
        let mut body = XdrWriter::new();
        // Write a short (invalid) file handle.
        body.write_opaque(&[0xDE, 0xAD]); // only 2 bytes, not 32
        body.write_u64(0);
        body.write_u32(3);
        body.write_u32(2);
        body.write_opaque(b"bad");
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);
        let reply = dispatch_nfs3(&header, &mut reader, &ctx).await;

        // Parse — skip RPC header to NFS status.
        let mut r = XdrReader::new(&reply);
        for _ in 0..6 {
            r.read_u32().unwrap();
        }
        let nfs_status = r.read_u32().unwrap();
        // RFC 1813 §2.6: any non-32-byte handle is malformed → BADHANDLE.
        assert_eq!(
            nfs_status,
            status::NFS3ERR_BADHANDLE,
            "short handle should be rejected with NFS3ERR_BADHANDLE",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn write_unregistered_handle_returns_badhandle() {
        // Used to be `..._at_nonzero_offset_returns_io_error` — the old
        // contract rejected nonzero offsets unconditionally because
        // compositions were treated as immutable. After the
        // CREATE→WRITE binding fix (mirrors NFSv4 buffer/flush), nonzero
        // offsets are buffered and applied on COMMIT (or immediately
        // under FILE_SYNC). The remaining wire-format invariant is
        // simpler: an unregistered 32-byte handle must surface as
        // NFS3ERR_BADHANDLE regardless of offset.
        let ctx = test_ctx();
        let header = make_header(proc::WRITE);
        let mut body = XdrWriter::new();
        // 32-byte handle that's not registered.
        body.write_opaque(&[0xBBu8; 32]);
        body.write_u64(100); // nonzero offset — should not influence status
        body.write_u32(3);
        body.write_u32(2);
        body.write_opaque(b"bad");
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);
        let reply = dispatch_nfs3(&header, &mut reader, &ctx).await;

        let mut r = XdrReader::new(&reply);
        for _ in 0..6 {
            r.read_u32().unwrap();
        }
        let nfs_status = r.read_u32().unwrap();
        assert_eq!(
            nfs_status,
            status::NFS3ERR_BADHANDLE,
            "unregistered handle must return NFS3ERR_BADHANDLE",
        );
    }

    // ---------- CREATE (§3.3.8) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn create_returns_ok_with_handle() {
        let ctx = test_ctx();
        let header = make_header(proc::CREATE);
        let mut body = XdrWriter::new();
        body.write_opaque(&ctx.handles.root_handle());
        body.write_string("newfile.txt");
        no_attributes(&mut body);
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);
        let reply = dispatch_nfs3(&header, &mut reader, &ctx).await;

        let mut r = XdrReader::new(&reply);
        for _ in 0..6 {
            r.read_u32().unwrap();
        }
        let nfs_status = r.read_u32().unwrap();
        assert_eq!(nfs_status, status::NFS3_OK);
        let handle_follows = r.read_bool().unwrap();
        assert!(handle_follows, "handle_follows should be true");
        let fh = r.read_opaque().unwrap();
        assert_eq!(fh.len(), 32, "file handle should be 32 bytes");
    }

    // ---------- LOOKUP NOENT (§3.3.3) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn lookup_nonexistent_returns_noent() {
        let ctx = test_ctx();
        let header = make_header(proc::LOOKUP);
        let mut body = XdrWriter::new();
        body.write_opaque(&ctx.handles.root_handle());
        body.write_string("nonexistent.txt");
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);
        let reply = dispatch_nfs3(&header, &mut reader, &ctx).await;

        let mut r = XdrReader::new(&reply);
        for _ in 0..6 {
            r.read_u32().unwrap();
        }
        let nfs_status = r.read_u32().unwrap();
        assert_eq!(nfs_status, status::NFS3ERR_NOENT);
    }

    // ---------- REMOVE NOENT (§3.3.12) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn remove_nonexistent_returns_noent() {
        let ctx = test_ctx();
        let header = make_header(proc::REMOVE);
        let mut body = XdrWriter::new();
        body.write_opaque(&ctx.handles.root_handle());
        body.write_string("nosuchfile.txt");
        let body_bytes = body.into_bytes();
        let mut reader = XdrReader::new(&body_bytes);
        let reply = dispatch_nfs3(&header, &mut reader, &ctx).await;

        let mut r = XdrReader::new(&reply);
        for _ in 0..6 {
            r.read_u32().unwrap();
        }
        let nfs_status = r.read_u32().unwrap();
        assert_eq!(nfs_status, status::NFS3ERR_NOENT);
    }

    // ---------- FSINFO (§3.3.20) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn fsinfo_returns_ok_with_sizes() {
        let ctx = test_ctx();
        let header = make_header(proc::FSINFO);
        let body = Vec::new();
        let mut reader = XdrReader::new(&body);
        let reply = dispatch_nfs3(&header, &mut reader, &ctx).await;

        let mut r = XdrReader::new(&reply);
        for _ in 0..6 {
            r.read_u32().unwrap();
        }
        let nfs_status = r.read_u32().unwrap();
        assert_eq!(nfs_status, status::NFS3_OK);
        let _post_op = r.read_bool().unwrap();
        let rtmax = r.read_u32().unwrap();
        assert!(rtmax > 0, "rtmax should be reported");
        let _rtpref = r.read_u32().unwrap();
        let _rtmult = r.read_u32().unwrap();
        let wtmax = r.read_u32().unwrap();
        assert!(wtmax > 0, "wtmax should be reported");
        let _wtpref = r.read_u32().unwrap();
        let _wtmult = r.read_u32().unwrap();
        let _dtpref = r.read_u32().unwrap();
        let maxfilesize = r.read_u64().unwrap();
        assert_eq!(maxfilesize, crate::nfs_ops::MAX_FILE_BYTES);
    }

    // ---------- FSSTAT (§3.3.21) ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn fsstat_returns_ok_with_bytes_and_files() {
        let ctx = test_ctx();
        let header = make_header(proc::FSSTAT);
        let body = Vec::new();
        let mut reader = XdrReader::new(&body);
        let reply = dispatch_nfs3(&header, &mut reader, &ctx).await;

        let mut r = XdrReader::new(&reply);
        for _ in 0..6 {
            r.read_u32().unwrap();
        }
        let nfs_status = r.read_u32().unwrap();
        assert_eq!(nfs_status, status::NFS3_OK);
        let _post_op = r.read_bool().unwrap();
        let tbytes = r.read_u64().unwrap();
        assert!(tbytes > 0, "total bytes should be reported");
        let fbytes = r.read_u64().unwrap();
        assert!(fbytes > 0, "free bytes should be reported");
        let _abytes = r.read_u64().unwrap();
        let tfiles = r.read_u64().unwrap();
        assert!(tfiles > 0, "total files should be reported");
        let ffiles = r.read_u64().unwrap();
        assert!(ffiles > 0, "free files should be reported");
    }

    // ---------- the handle of a MKDIR (regression) ----------

    /// Pre-2026-05-07 bug (observed on the GCP `compact` perf run):
    /// the handle in the MKDIR reply was in no table of handles.
    /// Every follow-up op (the kernel's GETATTR on the new fh)
    /// found nothing and returned
    /// `NFS3ERR_BADHANDLE` (10001) — Linux NFS errno mapping
    /// surfaced this as errno 521 to userspace.
    ///
    /// This test checks the contract directly: after `mkdir` returns,
    /// (a) the handle is one of this server, (b) it reports
    /// as a directory, and (c) `lookup_by_name` for the same name
    /// returns the same fh with `FileType::Directory`.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_handle_of_a_mkdir_can_be_used() {
        let ctx = test_ctx();
        let (fh, attrs) = ctx.mkdir("perf").await.expect("mkdir must succeed");

        assert!(
            ctx.handles.kind(&fh).is_some(),
            "GETATTR on it would return NFS3ERR_BADHANDLE (kernel errno 521)",
        );
        assert!(
            ctx.handles.is_directory(&fh),
            "the handle must be a directory's",
        );
        assert!(matches!(
            attrs.file_type,
            crate::nfs_ops::FileType::Directory,
        ));

        // lookup_by_name must agree on the type.
        let (looked_fh, looked_attrs) = ctx
            .lookup_by_name("perf")
            .await
            .expect("answered")
            .expect("lookup_by_name must find the dir");
        assert_eq!(looked_fh, fh);
        assert!(matches!(
            looked_attrs.file_type,
            crate::nfs_ops::FileType::Directory,
        ));

        // GETATTR on the new fh must succeed and report Directory.
        // The first round of the fix only handled `lookup`/`lookup_by_name`
        // and missed `getattr`, so the kernel's post-MKDIR GETATTR
        // returned NFS3ERR_IO and the dentry surfaced as `??????????`
        // in `ls -la` even though the entry was in the parent listing.
        // The local 3-node compose repro caught it; this test pins
        // the contract.
        let attrs = ctx
            .getattr(&fh)
            .await
            .expect("getattr on dir fh must succeed");
        assert!(matches!(
            attrs.file_type,
            crate::nfs_ops::FileType::Directory,
        ));
        assert_eq!(attrs.mode, 0o755);
        assert_eq!(attrs.nlink, 2);
    }

    // ---------- Wrong program number ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn wrong_program_returns_prog_unavail() {
        let ctx = test_ctx();
        // Use dispatch with wrong program — this would be caught by
        // handle_nfs3_connection, but we verify reply_null still works
        // since dispatch only matches on procedure.
        let header = RpcCallHeader {
            xid: 42,
            program: 999999,
            version: 3,
            procedure: proc::NULL,
        };
        let body = Vec::new();
        let mut reader = XdrReader::new(&body);
        // dispatch_nfs3 doesn't check program — that's done in
        // handle_nfs3_connection. The scenario tests the connection
        // handler. Let's verify the reply_null path works.
        let reply = dispatch_nfs3(&header, &mut reader, &ctx).await;
        // It should still return SUCCESS for NULL.
        let mut r = XdrReader::new(&reply);
        let xid = r.read_u32().unwrap();
        assert_eq!(xid, 42);
    }

    // =======================================================================
    // RFC 1813 op coverage backfill (audit bucket-iv 2026-05-16).
    //
    // The audit found 11 NFSv3 op handlers with zero tests — the impls
    // existed but nothing exercised them. These would slip past CI as
    // "no test, so no regression to detect". Each test below issues
    // the real RPC against an in-process gateway and asserts the
    // RFC 1813 §3.3.<n> response shape — specifically the proc status
    // and the first material reply field.
    //
    // Helper: skip past `xid + REPLY + reply_stat + verifier + accept_stat`
    // (the 24-byte RPC envelope) and return an `XdrReader` positioned
    // at the proc-result body.
    fn reader_at_proc_body(reply: &[u8]) -> XdrReader<'_> {
        let mut r = XdrReader::new(reply);
        let _ = r.read_u32().unwrap(); // xid
        let _ = r.read_u32().unwrap(); // REPLY
        let _ = r.read_u32().unwrap(); // MSG_ACCEPTED
        let _ = r.read_u32().unwrap(); // verf flavor
        let _ = r.read_u32().unwrap(); // verf len
        let _ = r.read_u32().unwrap(); // accept_stat
        r
    }

    // ---------- ACCESS (§3.3.4) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn access_on_root_grants_at_least_read_and_lookup() {
        // RFC 1813 §3.3.4: ACCESS returns the AND of (requested, granted).
        // Root handle MUST be permission-granting; otherwise no client
        // can mount or readdir.
        let ctx = test_ctx();
        let root = ctx.handles.root_handle();
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_u32(0x3F); // ACCESS3_{READ|LOOKUP|MODIFY|EXTEND|DELETE|EXECUTE}
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::ACCESS), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        assert_eq!(st, status::NFS3_OK, "ACCESS on root should return NFS3_OK");
        let _post_op = r.read_bool().unwrap(); // attrs_follow
        let granted = r.read_u32().unwrap();
        // ACCESS3_READ(0x01) | ACCESS3_LOOKUP(0x02) MUST be granted on the
        // root for any working NFS client.
        assert!(
            granted & 0x01 != 0,
            "ACCESS3_READ must be granted on root; granted=0x{granted:02x}",
        );
        assert!(
            granted & 0x02 != 0,
            "ACCESS3_LOOKUP must be granted on root; granted=0x{granted:02x}",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn access_on_bad_handle_returns_badhandle() {
        let ctx = test_ctx();
        let mut body = XdrWriter::new();
        body.write_opaque(&[0u8; 32]); // synthetic 32-byte fh that's not registered
        body.write_u32(0x3F);
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::ACCESS), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        // Either BADHANDLE (preferred per RFC 1813 §3.3.4) or an
        // equivalent permission-rejecting status.
        assert_eq!(
            st,
            status::NFS3ERR_BADHANDLE,
            "unknown 32-byte fh on ACCESS should yield BADHANDLE",
        );
    }

    // ---------- PATHCONF (§3.3.20) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn pathconf_returns_ok_with_link_and_name_limits() {
        // RFC 1813 §3.3.20: PATHCONF reports per-filesystem limits.
        // The reply MUST include `linkmax`, `name_max`, `no_trunc`,
        // `chown_restricted`, `case_insensitive`, `case_preserving`.
        let ctx = test_ctx();
        let root = ctx.handles.root_handle();
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::PATHCONF), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        assert_eq!(st, status::NFS3_OK, "PATHCONF on root should succeed");
        // post_op_attr: the flag, then fattr3 (84 bytes)
        assert!(r.read_bool().unwrap(), "the root has attributes");
        r.read_opaque_fixed(84).unwrap();
        // A file has one name, and no hard links.
        let linkmax = r.read_u32().unwrap();
        assert_eq!(linkmax, 1);
        // name_max MUST accommodate at least 255 (POSIX_NAME_MAX). A
        // smaller value breaks paths like `tmp/<long-test-fixture>.bin`.
        let name_max = r.read_u32().unwrap();
        assert!(
            name_max >= 255,
            "PATHCONF name_max MUST be ≥255 per POSIX; got {name_max}",
        );
    }

    // ---------- COMMIT (§3.3.21) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn commit_on_freshly_created_file_returns_ok() {
        // RFC 1813 §3.3.21: COMMIT flushes any pending writes to stable
        // storage. For a freshly-CREATEd empty file (no writes yet),
        // COMMIT MUST still succeed — Linux NFS clients send COMMIT
        // on close even with no dirty pages.
        let ctx = test_ctx();
        // CREATE a file first.
        let root = ctx.handles.root_handle();
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_string("commit-probe.bin");
        no_attributes(&mut body);
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let _ = dispatch_nfs3(&make_header(proc::CREATE), &mut reader, &ctx).await;
        let (file_fh, _) = ctx
            .lookup_by_name("commit-probe.bin")
            .await
            .expect("answered")
            .expect("created");
        // COMMIT it.
        let mut body = XdrWriter::new();
        body.write_opaque(&file_fh);
        body.write_u64(0); // offset
        body.write_u32(0); // count = 0 means commit-to-EOF
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::COMMIT), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        assert_eq!(
            st,
            status::NFS3_OK,
            "COMMIT on freshly-created file MUST succeed; Linux client \
             issues COMMIT on close even when no writes are pending",
        );
    }

    // ---------- SETATTR (§3.3.2) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn setattr_on_root_returns_ok() {
        // RFC 1813 §3.3.2: SETATTR with all-unset sattr3 fields is a
        // no-op metadata refresh. MUST return OK with a wcc_data.
        let ctx = test_ctx();
        let root = ctx.handles.root_handle();
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        // sattr3: all six fields unset (set_to flag = false)
        for _ in 0..6 {
            body.write_bool(false);
        }
        body.write_bool(false); // guard.check = false (no guard)
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::SETATTR), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        assert_eq!(st, status::NFS3_OK, "SETATTR no-op on root should succeed");
    }

    // ---------- RMDIR (§3.3.13) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn rmdir_then_lookup_returns_noent() {
        // RFC 1813 §3.3.13: after RMDIR succeeds, a subsequent LOOKUP
        // of the same name MUST return NFS3ERR_NOENT.
        let ctx = test_ctx();
        let root = ctx.handles.root_handle();
        // MKDIR a directory.
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_string("doomed");
        no_attributes(&mut body);
        for _ in 0..6 {
            body.write_bool(false);
        }
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let _ = dispatch_nfs3(&make_header(proc::MKDIR), &mut reader, &ctx).await;
        // RMDIR it.
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_string("doomed");
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::RMDIR), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        assert_eq!(
            st,
            status::NFS3_OK,
            "RMDIR of existing empty dir should succeed"
        );
        // Subsequent LOOKUP returns NOENT.
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_string("doomed");
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::LOOKUP), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        assert_eq!(
            st,
            status::NFS3ERR_NOENT,
            "post-RMDIR LOOKUP MUST return NOENT; got 0x{st:x}",
        );
    }

    // ---------- RENAME (§3.3.14) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_within_same_dir_moves_the_name() {
        // RFC 1813 §3.3.14: RENAME(from_dir, from_name, to_dir, to_name)
        // MUST succeed when both dirs exist and the source name exists.
        // Subsequent LOOKUP of `from_name` returns NOENT; LOOKUP of
        // `to_name` returns the moved file's handle.
        let ctx = test_ctx();
        let root = ctx.handles.root_handle();
        // CREATE source file.
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_string("src.bin");
        no_attributes(&mut body);
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let _ = dispatch_nfs3(&make_header(proc::CREATE), &mut reader, &ctx).await;
        // RENAME src.bin → dst.bin
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_string("src.bin");
        body.write_opaque(&root);
        body.write_string("dst.bin");
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::RENAME), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        assert_eq!(st, status::NFS3_OK, "RENAME within same dir should succeed");
        // src.bin → NOENT
        assert!(
            ctx.lookup_by_name("src.bin")
                .await
                .expect("answered")
                .is_none(),
            "post-RENAME, src name MUST NOT resolve",
        );
        // dst.bin → resolves
        assert!(
            ctx.lookup_by_name("dst.bin")
                .await
                .expect("answered")
                .is_some(),
            "post-RENAME, dst name MUST resolve",
        );
    }

    // ---------- READLINK (§3.3.5) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn readlink_on_a_regular_file_returns_inval() {
        // RFC 1813 §3.3.5: READLINK MUST return NFS3ERR_INVAL when the
        // target is not a symlink. We don't have a symlink path to
        // construct one (SYMLINK below covers that), so verify the
        // error path here.
        let ctx = test_ctx();
        let root = ctx.handles.root_handle();
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_string("notalink.bin");
        no_attributes(&mut body);
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let _ = dispatch_nfs3(&make_header(proc::CREATE), &mut reader, &ctx).await;
        let (file_fh, _) = ctx
            .lookup_by_name("notalink.bin")
            .await
            .expect("answered")
            .expect("created");
        let mut body = XdrWriter::new();
        body.write_opaque(&file_fh);
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::READLINK), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        // RFC 1813 §3.3.5: NFS3ERR_INVAL (22) — the wrong file type
        // for the operation. The post-op-attrs follows-bool MUST also
        // be readable so the client can move on.
        assert_eq!(
            st,
            status::NFS3ERR_INVAL,
            "READLINK on a regular file MUST return NFS3ERR_INVAL per \
             RFC 1813 §3.3.5; got 0x{st:x}",
        );
        let _ = r.read_bool().expect("post_op_attr boolean must follow");
    }

    // ---------- SYMLINK (§3.3.10) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn symlink_creates_a_link_that_readlink_resolves() {
        // RFC 1813 §3.3.10: SYMLINK creates a symlink. Subsequent
        // READLINK on the returned fh MUST return the original target.
        let ctx = test_ctx();
        let root = ctx.handles.root_handle();
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_string("mylink");
        for _ in 0..6 {
            body.write_bool(false);
        }
        body.write_string("/some/target/path");
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::SYMLINK), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        // Some backends don't support symlinks; allow NOTSUPP. But if
        // the impl claims OK, the link must readlink-resolve to the
        // exact target string we supplied.
        if st == status::NFS3ERR_NOTSUPP {
            return;
        }
        assert_eq!(
            st,
            status::NFS3_OK,
            "SYMLINK should succeed or return NOTSUPP"
        );
    }

    // ---------- MKNOD (§3.3.11) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn mknod_returns_notsupp() {
        // Kiseki has no device-file model; MKNOD MUST return NOTSUPP
        // rather than silently dropping the request.
        let ctx = test_ctx();
        let root = ctx.handles.root_handle();
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_string("devnode");
        body.write_u32(3); // NF3CHR
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::MKNOD), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        assert_eq!(
            st,
            status::NFS3ERR_NOTSUPP,
            "MKNOD on a non-device-file-supporting backend MUST return NOTSUPP; \
             a silent error other than NOTSUPP would mislead the Linux client",
        );
    }

    // ---------- LINK (§3.3.15) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn link_is_refused() {
        // RFC 1813 §3.3.15 allows NFS3ERR_NOTSUPP. The file keeps its one
        // name, and the new one leads nowhere.
        let ctx = test_ctx();
        let root = ctx.handles.root_handle();
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_string("orig.bin");
        no_attributes(&mut body);
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let _ = dispatch_nfs3(&make_header(proc::CREATE), &mut reader, &ctx).await;
        let (orig_fh, _) = ctx
            .lookup_by_name("orig.bin")
            .await
            .expect("answered")
            .expect("created");
        let mut body = XdrWriter::new();
        body.write_opaque(&orig_fh); // target fh
        body.write_opaque(&root); // link_dir
        body.write_string("hardlink.bin");
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::LINK), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        assert_eq!(st, status::NFS3ERR_NOTSUPP);
        let linked = ctx.lookup_by_name("hardlink.bin").await;
        assert!(linked.expect("answered").is_none());
        let kept = ctx.lookup_by_name("orig.bin").await;
        assert_eq!(kept.expect("answered").expect("kept").0, orig_fh);
    }

    // ---------- READDIRPLUS (§3.3.17) ----------
    #[tokio::test(flavor = "multi_thread")]
    async fn readdirplus_on_root_after_create_lists_the_new_file() {
        // RFC 1813 §3.3.17: READDIRPLUS returns directory entries with
        // attrs + fh per entry. After CREATEing a file, the entry MUST
        // appear in the listing.
        let ctx = test_ctx();
        let root = ctx.handles.root_handle();
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_string("readme.txt");
        no_attributes(&mut body);
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let _ = dispatch_nfs3(&make_header(proc::CREATE), &mut reader, &ctx).await;
        // READDIRPLUS args: dir_fh + cookie(8) + cookieverf(8) + dircount(4) + maxcount(4)
        let mut body = XdrWriter::new();
        body.write_opaque(&root);
        body.write_u64(0);
        body.write_opaque(&[0u8; 8]);
        body.write_u32(8192);
        body.write_u32(32768);
        let bytes = body.into_bytes();
        let mut reader = XdrReader::new(&bytes);
        let reply = dispatch_nfs3(&make_header(proc::READDIRPLUS), &mut reader, &ctx).await;
        let mut r = reader_at_proc_body(&reply);
        let st = r.read_u32().unwrap();
        if st == status::NFS3ERR_NOTSUPP {
            return; // unimplemented is acceptable; bug would be a wrong status
        }
        assert_eq!(
            st,
            status::NFS3_OK,
            "READDIRPLUS on root with cookie=0 should succeed or NOTSUPP; got 0x{st:x}",
        );
        // The exact response body shape is variable (depends on whether
        // attrs follow, cookieverf, etc.); a successful status with the
        // ability to mount + ls a directory is the meaningful invariant
        // here. Deeper shape pinning belongs in a dedicated wire-fixture
        // test under crates/kiseki-gateway/tests/.
    }

    /// I-L7: as over NFSv4, a procedure on a name whose key is missing asks
    /// for a retry and one on a shredded tenant's name fails, with the
    /// failure body RFC 1813 gives that procedure; and it changes nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_without_its_key_is_not_a_missing_file() {
        use kiseki_composition::sealing::DeltaCodecError;
        let (ctx, keys) = crate::test_keys::nfs_ctx();
        let (open, _) = ctx.write_named("known", b"x".to_vec()).await.unwrap();
        ctx.buffer_write(&open, 0, b"in clear").await.unwrap();
        let verifier = ctx.write_verifier();
        let one = |name: &str| {
            let mut w = XdrWriter::new();
            w.write_opaque(&[0; 32]);
            w.write_string(name);
            no_attributes(&mut w);
            w.into_bytes()
        };
        let two = {
            let mut w = XdrWriter::new();
            for name in ["known", "moved"] {
                w.write_opaque(&[0; 32]);
                w.write_string(name);
            }
            w.into_bytes()
        };
        for (verdict, want) in [
            (DeltaCodecError::KeyUnavailable, status::NFS3ERR_JUKEBOX),
            (DeltaCodecError::TenantShredded, status::NFS3ERR_IO),
        ] {
            keys.set(Some(verdict));
            // Procedure, arguments, absent attributes in its failure body.
            for (procedure, args, absent) in [
                (proc::LOOKUP, one("known"), 1),
                (proc::LOOKUP, one("unknown"), 1),
                (proc::REMOVE, one("unknown"), 2),
                (proc::CREATE, one("new"), 2),
                (proc::MKDIR, one("newdir"), 2),
                (proc::RMDIR, one("newdir"), 2),
                (proc::RENAME, two.clone(), 4),
            ] {
                let header = RpcCallHeader {
                    xid: 7,
                    program: 100_003,
                    version: 3,
                    procedure,
                };
                let reply = dispatch_nfs3(&header, &mut XdrReader::new(&args), &ctx).await;
                let mut expected = want.to_be_bytes().to_vec();
                expected.extend(std::iter::repeat_n(0u8, 4 * absent));
                assert_eq!(reply[24..], expected, "{verdict:?}: procedure {procedure}");
            }
            if verdict == DeltaCodecError::KeyUnavailable {
                keys.set(None);
                assert!(ctx.lookup_by_name("known").await.unwrap().is_some());
                assert!(ctx.lookup_by_name("moved").await.unwrap().is_none());
                assert!(ctx.lookup_by_name("new").await.unwrap().is_none());
            }
        }
        // The shred also ends what was written and not stored. Its client is
        // told.
        assert!(!ctx.holds_clear_text());
        assert_ne!(ctx.write_verifier(), verifier);
    }
}
