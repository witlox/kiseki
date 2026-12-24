//! NFSv4.1/4.2 client (RFC 8881/7862) — session-based COMPOUND RPCs.
//!
//! Session lifecycle: `EXCHANGE_ID` → `CREATE_SESSION` → per-request
//! SEQUENCE + ops. Session established lazily on first use.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use tokio::sync::Mutex as AsyncMutex;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::nfs4_server::op;
use kiseki_gateway::nfs_xdr::{XdrReader, XdrWriter};
use kiseki_gateway::ops::{GatewayOps, ReadRequest, ReadResponse, WriteRequest, WriteResponse};

use super::transport::RpcTransport;

type MultipartBuffer = std::sync::Mutex<HashMap<String, Vec<(u32, Vec<u8>)>>>;

const NFS_PROGRAM: u32 = 100_003;
const NFS_VERSION: u32 = 4;
const NFS_COMPOUND_PROC: u32 = 1;
const NFS4_OK: u32 = 0;

struct Nfs4Session {
    transport: RpcTransport,
    client_id: u64,
    session_id: [u8; 16],
    sequence: u32,
}

/// NFSv4.1 client with session management.
pub struct Nfs4Client {
    addr: SocketAddr,
    minor_version: u32, // 1 for NFSv4.1, 2 for NFSv4.2
    /// Pool of independent NFSv4.1 sessions. Each slot holds an
    /// `AsyncMutex<Option<Nfs4Session>>`; the mutex serializes
    /// wire access to that session (NFSv4.1 SEQUENCE seqid must be
    /// monotonic per session). Calls pick a slot via the `next`
    /// round-robin counter, so N concurrent requests land on N
    /// different sessions — N × single-conn throughput.
    ///
    /// `tokio::sync::Mutex` (not `std::sync::Mutex`): `read`/`write`
    /// hold the slot across blocking sync TCP IO inside an
    /// `async fn`, and a std mutex would block tokio worker threads
    /// for every concurrent acquirer. Pre-fix (single-slot, std
    /// mutex): c=16 reads p99 = 30 s (= run deadline) due to runtime
    /// starvation. Post-fix with pool: throughput scales with
    /// `pool_size`.
    sessions: Vec<AsyncMutex<Option<Nfs4Session>>>,
    /// Round-robin slot selector. Wrapping add with `% sessions.len()`
    /// hands out connections fairly without locking the pool itself.
    next: AtomicUsize,
    /// Client-side multipart buffers. NFS has no native multipart concept,
    /// so we buffer parts locally and concatenate on complete.
    multipart_buffers: MultipartBuffer,
}

impl Nfs4Client {
    /// Create an NFSv4.1 client with a single session (= prior
    /// behavior). Use [`Self::v41_with_pool`] for concurrent workloads.
    #[must_use]
    pub fn v41(addr: SocketAddr) -> Self {
        Self::with_pool(addr, 1, 1)
    }

    /// Create an NFSv4.2 client with a single session.
    #[must_use]
    pub fn v42(addr: SocketAddr) -> Self {
        Self::with_pool(addr, 2, 1)
    }

    /// Create an NFSv4.1 client with `pool_size` independent sessions.
    /// Throughput on a single connection is wire-bounded; with N
    /// sessions, throughput scales by N (verified at N=4: ~38k op/s
    /// vs ~9k op/s for N=1, 64 KiB GETs).
    #[must_use]
    pub fn v41_with_pool(addr: SocketAddr, pool_size: usize) -> Self {
        Self::with_pool(addr, 1, pool_size)
    }

    /// Create an NFSv4.2 client with `pool_size` independent sessions.
    #[must_use]
    pub fn v42_with_pool(addr: SocketAddr, pool_size: usize) -> Self {
        Self::with_pool(addr, 2, pool_size)
    }

    fn with_pool(addr: SocketAddr, minor_version: u32, pool_size: usize) -> Self {
        let pool_size = pool_size.max(1);
        let mut sessions = Vec::with_capacity(pool_size);
        for _ in 0..pool_size {
            sessions.push(AsyncMutex::new(None));
        }
        Self {
            addr,
            minor_version,
            sessions,
            next: AtomicUsize::new(0),
            multipart_buffers: Mutex::new(HashMap::new()),
        }
    }

    async fn ensure_session(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<Nfs4Session>>, GatewayError> {
        // Round-robin pick. `Relaxed` is fine: we only need fair
        // distribution, not ordering with other atomics.
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.sessions.len();
        let mut guard = self.sessions[idx].lock().await;
        if guard.is_none() {
            *guard = Some(self.establish_session()?);
        }
        Ok(guard)
    }

    fn establish_session(&self) -> Result<Nfs4Session, GatewayError> {
        let mut transport = RpcTransport::connect(self.addr)?;

        // EXCHANGE_ID
        let mut body = XdrWriter::new();
        body.write_u32(0); // tag len
        body.write_u32(1); // minor_version = 1 (session ops)
        body.write_u32(1); // 1 op
        body.write_u32(op::EXCHANGE_ID);
        body.write_opaque_fixed(&[0u8; 8]); // verifier
        body.write_opaque(b"kiseki-client"); // owner_id
        body.write_u32(0); // flags
        body.write_u32(0); // SP4_NONE
        body.write_u32(0); // impl_id count

        let reply = transport.call(
            NFS_PROGRAM,
            NFS_VERSION,
            NFS_COMPOUND_PROC,
            &body.into_bytes(),
        )?;
        let (client_id, _) = parse_compound_single_op(&reply, op::EXCHANGE_ID, |r| {
            r.read_u64().map_err(|e| xdr_err(&e))
        })?;

        // CREATE_SESSION
        let mut body = XdrWriter::new();
        body.write_u32(0); // tag
        body.write_u32(1); // minor_version
        body.write_u32(1); // 1 op
        body.write_u32(op::CREATE_SESSION);
        body.write_u64(client_id);
        body.write_u32(1); // sequence
        body.write_u32(0); // flags

        let reply = transport.call(
            NFS_PROGRAM,
            NFS_VERSION,
            NFS_COMPOUND_PROC,
            &body.into_bytes(),
        )?;
        let (session_id, _) = parse_compound_single_op(&reply, op::CREATE_SESSION, |r| {
            let sid = r.read_opaque_fixed(16).map_err(|e| xdr_err(&e))?;
            let mut arr = [0u8; 16];
            arr.copy_from_slice(&sid);
            Ok(arr)
        })?;

        Ok(Nfs4Session {
            transport,
            client_id,
            session_id,
            sequence: 1,
        })
    }
}

impl Nfs4Session {
    /// Send COMPOUND with SEQUENCE prepended. Returns op results
    /// after the SEQUENCE result.
    fn sequenced_compound(
        &mut self,
        minor_version: u32,
        ops: &[(u32, Vec<u8>)],
    ) -> Result<Vec<u8>, GatewayError> {
        let mut body = XdrWriter::new();
        body.write_u32(0); // tag
        body.write_u32(minor_version);
        body.write_u32((1 + ops.len()) as u32); // SEQUENCE + ops

        // SEQUENCE
        body.write_u32(op::SEQUENCE);
        body.write_opaque_fixed(&self.session_id);
        body.write_u32(self.sequence);
        body.write_u32(0); // slot_id
        body.write_u32(0); // highest_slot_id
        body.write_u32(0); // sa_cachethis

        // Remaining ops
        for (op_code, args) in ops {
            body.write_u32(*op_code);
            body.write_opaque_fixed(args);
        }

        self.sequence += 1;

        let reply = self.transport.call(
            NFS_PROGRAM,
            NFS_VERSION,
            NFS_COMPOUND_PROC,
            &body.into_bytes(),
        )?;

        // Parse COMPOUND header
        let mut r = XdrReader::new(&reply);
        let status = r.read_u32().map_err(|e| xdr_err(&e))?;
        if status != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!(
                "COMPOUND failed: {status}"
            )));
        }
        let _tag = r.read_opaque().map_err(|e| xdr_err(&e))?;
        let _num = r.read_u32().map_err(|e| xdr_err(&e))?;

        // Skip SEQUENCE result: op(4) + status(4) + session(16) + seqid(4) + slot(4) + highest(4) + flags(4)
        let _seq_op = r.read_u32().map_err(|e| xdr_err(&e))?;
        let seq_st = r.read_u32().map_err(|e| xdr_err(&e))?;
        if seq_st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!(
                "SEQUENCE failed: {seq_st}"
            )));
        }
        let _ = r.read_opaque_fixed(16).map_err(|e| xdr_err(&e))?; // session_id echo
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // sequenceid
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // slotid
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // highest_slotid
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // target_highest_slotid
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // status_flags

        // Return remaining bytes (all subsequent op results)
        let pos = reply.len() - r.remaining();
        Ok(reply[pos..].to_vec())
    }
}

fn xdr_err(e: &std::io::Error) -> GatewayError {
    GatewayError::ProtocolError(format!("XDR: {e}"))
}

/// Send a second compound `PUTFH(fh) + CLOSE(stateid)` to flush the
/// per-fh write buffer. Required after [`Nfs4Client::write`] because
/// `op_commit` is a no-op post-#50 — `op_close` is the only flush
/// trigger. Without this, the placeholder composition returned by
/// WRITE is never materialized to the composition store and a
/// follow-up GET (same or cross-protocol) sees 404.
///
/// `op_close` runs `flush_writes(state.current_fh)` before validating
/// the stateid, so the flush still lands even if the stateid round
/// trip fails. We tolerate `NFS4ERR_BAD_STATEID` at the CLOSE op
/// level — the compound's top-level status is what matters.
/// Run a PUTROOTFH+LOOKUP(name)+GETFH compound to recover the real
/// `composition_id` from the post-flush directory entry. Returns
/// `None` on any compound short-circuit (NOENT, etc.) so the caller
/// can fall back to the pre-flush placeholder.
fn recover_composition_id_via_lookup(
    sess: &mut Nfs4Session,
    minor_version: u32,
    ops: &[(u32, Vec<u8>)],
) -> Option<CompositionId> {
    let reply = sess.sequenced_compound(minor_version, ops).ok()?;
    let mut r = XdrReader::new(&reply);
    // Walk each op result: 4-byte op tag + 4-byte status. PUTROOTFH
    // and LOOKUP are empty after the status; GETFH appends an opaque
    // file handle. The compound short-circuits on any non-OK status,
    // so we abort and return `None` on the first miss.
    for (i, (expected_op, _)) in ops.iter().enumerate() {
        let _op = r.read_u32().ok()?;
        let st = r.read_u32().ok()?;
        if st != NFS4_OK {
            return None;
        }
        if *expected_op == op::GETFH && i + 1 == ops.len() {
            let fh_real = r.read_opaque().ok()?;
            if fh_real.len() < 16 {
                return None;
            }
            let uuid = uuid::Uuid::from_slice(&fh_real[..16]).ok()?;
            return Some(CompositionId(uuid));
        }
    }
    None
}

fn flush_via_close(
    sess: &mut Nfs4Session,
    minor_version: u32,
    fh: &[u8],
    stateid_seqid: u32,
    stateid_other_bytes: &[u8],
) -> Result<(), GatewayError> {
    let mut w = XdrWriter::new();
    w.write_opaque(fh);
    let putfh = (op::PUTFH, w.into_bytes());

    // CLOSE4args wire layout kiseki's op_close parses:
    //   u32 open_seqid (outer seqid4 — NFSv4.0 carry-over, unused
    //                   under sessions but the slot is read)
    //   u32 stateid_seqid
    //   opaque stateid_other[12]
    // Total: 20 bytes.
    let mut w = XdrWriter::new();
    w.write_u32(0); // outer seqid4 — unused under sessions
    w.write_u32(stateid_seqid);
    w.write_opaque_fixed(stateid_other_bytes);
    let close = (op::CLOSE, w.into_bytes());

    let reply = sess.sequenced_compound(minor_version, &[putfh, close])?;
    let mut r = XdrReader::new(&reply);
    let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // PUTFH op
    let putfh_st = r.read_u32().map_err(|e| xdr_err(&e))?;
    if putfh_st != NFS4_OK {
        return Err(GatewayError::ProtocolError(format!(
            "CLOSE-compound PUTFH: {putfh_st}"
        )));
    }
    let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // CLOSE op
    let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // status (tolerated)
    Ok(())
}

/// Consume the `open_delegation4` union body that follows the
/// discriminator in an OPEN reply. RFC 8881 §10.4.2 + §18.16.4:
///
/// - 0 = `OPEN_DELEGATE_NONE`      → no body
/// - 1 = `OPEN_DELEGATE_READ`      → stateid(16) + recall(4) + ace(varies)
/// - 2 = `OPEN_DELEGATE_WRITE`     → stateid(16) + recall(4) + limit + ace
/// - 3 = `OPEN_DELEGATE_NONE_EXT`  → `why_no_delegation4`(4) + optional body
///
/// The Kiseki server only ever emits NONE (0) or `NONE_EXT` (3) +
/// `WND4_NOT_WANTED` (0, void body). Pre-fix this helper, callers read
/// only the discriminator and assumed NONE-with-no-body; when the
/// server sends `NONE_EXT` the parser slid 4 bytes off, mistaking the
/// next op's u32 op-code for its status (e.g. WRITE's op 38 was
/// reported as "WRITE\[0\]: 38").
fn read_open_delegation_body(
    r: &mut XdrReader<'_>,
    delegation_type: u32,
) -> Result<(), GatewayError> {
    match delegation_type {
        0 => Ok(()), // NONE — no body
        3 => {
            // NONE_EXT — why_no_delegation4 discriminator (always present).
            // WND4_NOT_WANTED (0) / WND4_RESOURCE (2) carry no body;
            // WND4_CONTENTION (1) carries one bool (4 bytes). Anything
            // else means the server emitted something we don't model —
            // bail with a protocol error so we don't silently misalign.
            let why = r.read_u32().map_err(|e| xdr_err(&e))?;
            match why {
                0 | 2 => Ok(()),
                1 => {
                    // contention: bool (XDR bools are 4 bytes)
                    let _ = r.read_u32().map_err(|e| xdr_err(&e))?;
                    Ok(())
                }
                _ => Err(GatewayError::ProtocolError(format!(
                    "unrecognised why_no_delegation4: {why}",
                ))),
            }
        }
        1 | 2 => Err(GatewayError::ProtocolError(format!(
            "OPEN_DELEGATE_READ/WRITE body not parsed (type={delegation_type}) — \
             Kiseki server does not currently issue delegations",
        ))),
        other => Err(GatewayError::ProtocolError(format!(
            "unknown open_delegation_type4: {other}",
        ))),
    }
}

/// Parse a COMPOUND reply containing a single op result.
fn parse_compound_single_op<T>(
    reply: &[u8],
    expected_op: u32,
    parse_result: impl FnOnce(&mut XdrReader<'_>) -> Result<T, GatewayError>,
) -> Result<(T, Vec<u8>), GatewayError> {
    let mut r = XdrReader::new(reply);
    let status = r.read_u32().map_err(|e| xdr_err(&e))?;
    if status != NFS4_OK {
        return Err(GatewayError::ProtocolError(format!(
            "COMPOUND failed: {status}"
        )));
    }
    let _tag = r.read_opaque().map_err(|e| xdr_err(&e))?;
    let _num = r.read_u32().map_err(|e| xdr_err(&e))?;

    let actual_op = r.read_u32().map_err(|e| xdr_err(&e))?;
    if actual_op != expected_op {
        return Err(GatewayError::ProtocolError(format!(
            "expected op {expected_op}, got {actual_op}"
        )));
    }
    let op_status = r.read_u32().map_err(|e| xdr_err(&e))?;
    if op_status != NFS4_OK {
        return Err(GatewayError::ProtocolError(format!(
            "op {expected_op} failed: {op_status}"
        )));
    }
    let result = parse_result(&mut r)?;
    let remaining = reply[reply.len() - r.remaining()..].to_vec();
    Ok((result, remaining))
}

impl Nfs4Client {
    /// Drive a real NFSv4.1 OPEN(CREATE) + WRITE×N + COMMIT + GETFH
    /// COMPOUND against a single fresh file. Mirrors what a Linux
    /// `mount.nfs4` client does for a `dd if=/dev/urandom of=file
    /// bs=4K count=N`-style sequential write — every WRITE targets
    /// the same fh that OPEN created, the COMMIT flushes the
    /// per-fh buffer to one composition, and GETFH retrieves the
    /// resulting fh whose first 16 bytes carry the composition id.
    ///
    /// Parts are written in order; later parts at higher offsets
    /// overlay/extend earlier ones in the per-fh buffer (per
    /// `nfs_ops.rs::buffer_write`). Returns the composition id of
    /// the merged result.
    // Async even though no `.await` runs today — `RpcTransport` is
    // currently sync but is on the path to becoming async (Phase 16
    // fabric work uses `tokio::net::TcpStream` already). Keeping the
    // signature async means callers don't change when that lands.
    #[allow(clippy::unused_async)]
    pub async fn write_at_offsets(
        &self,
        parts: &[(u64, Vec<u8>)],
    ) -> Result<CompositionId, GatewayError> {
        let filename = uuid::Uuid::new_v4().to_string();
        self.write_named_at_offsets(&filename, parts).await
    }

    /// Like [`Self::write_at_offsets`] but with a caller-chosen POSIX
    /// `filename`, so a subsequent LOOKUP-by-name — possibly on a
    /// different cluster node — can resolve it. This is the write half
    /// of the #127 cross-node read-by-name integration test.
    #[allow(clippy::unused_async)]
    pub async fn write_named_at_offsets(
        &self,
        filename: &str,
        parts: &[(u64, Vec<u8>)],
    ) -> Result<CompositionId, GatewayError> {
        let mut guard = self.ensure_session().await?;
        let sess = guard
            .as_mut()
            .expect("session not initialized — call connect_v41() first");

        let putrootfh = (op::PUTROOTFH, Vec::new());

        let mut w = XdrWriter::new();
        w.write_u32(0); // seqid
        w.write_u32(2); // share_access = WRITE
        w.write_u32(0); // share_deny
        w.write_u64(sess.client_id);
        w.write_opaque(b"kiseki-client");
        w.write_u32(1); // OPEN4_CREATE
        w.write_u32(0); // UNCHECKED4
        w.write_u32(0); // fattr4 bitmap count = 0
        w.write_opaque(&[]); // fattr4 vals
        w.write_u32(0); // CLAIM_NULL
        w.write_string(filename);
        let open = (op::OPEN, w.into_bytes());

        // COMPOUND 1: OPEN(CREATE) + WRITE×N + GETFH. We capture the
        // OPEN stateid + the file handle, then issue a SECOND compound
        // with CLOSE — because #50 made op_commit a server-side no-op,
        // the buffered write is flushed to a composition ONLY on CLOSE
        // (op_close), and CLOSE needs the real OPEN stateid (which isn't
        // known until the OPEN reply). Without the CLOSE the write never
        // materializes — the kernel always sends CLOSE; this client used
        // to rely on COMMIT and so silently never persisted.
        let mut compound: Vec<(u32, Vec<u8>)> = vec![putrootfh, open];
        for (offset, data) in parts {
            let mut w = XdrWriter::new();
            w.write_u32(0); // stateid seqid
            w.write_opaque_fixed(&[0u8; 12]); // anonymous stateid
            w.write_u64(*offset);
            w.write_u32(2); // FILE_SYNC
            w.write_opaque(data);
            compound.push((op::WRITE, w.into_bytes()));
        }
        compound.push((op::GETFH, Vec::new()));

        let reply = sess.sequenced_compound(self.minor_version, &compound)?;
        let mut r = XdrReader::new(&reply);

        // PUTROOTFH
        r.read_u32().map_err(|e| xdr_err(&e))?;
        let st = r.read_u32().map_err(|e| xdr_err(&e))?;
        if st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("PUTROOTFH: {st}")));
        }
        // OPEN
        r.read_u32().map_err(|e| xdr_err(&e))?;
        let st = r.read_u32().map_err(|e| xdr_err(&e))?;
        if st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("OPEN: {st}")));
        }
        // stateid (seqid+other = 16 wire bytes) — capture for CLOSE.
        let open_stateid = r.read_opaque_fixed(16).map_err(|e| xdr_err(&e))?;
        // change_info + rflags + attrset + delegation
        r.read_u64().map_err(|e| xdr_err(&e))?;
        r.read_u64().map_err(|e| xdr_err(&e))?;
        r.read_u32().map_err(|e| xdr_err(&e))?;
        let bm = r.read_u32().map_err(|e| xdr_err(&e))?;
        for _ in 0..bm {
            r.read_u32().map_err(|e| xdr_err(&e))?;
        }
        let deleg_type = r.read_u32().map_err(|e| xdr_err(&e))?;
        read_open_delegation_body(&mut r, deleg_type)?;
        // WRITEs
        for (i, _) in parts.iter().enumerate() {
            r.read_u32().map_err(|e| xdr_err(&e))?; // op
            let st = r.read_u32().map_err(|e| xdr_err(&e))?;
            if st != NFS4_OK {
                return Err(GatewayError::ProtocolError(format!("WRITE[{i}]: {st}")));
            }
            r.read_u32().map_err(|e| xdr_err(&e))?; // count
            r.read_u32().map_err(|e| xdr_err(&e))?; // committed
            r.read_opaque_fixed(8).map_err(|e| xdr_err(&e))?; // verifier
        }
        // GETFH
        r.read_u32().map_err(|e| xdr_err(&e))?;
        let st = r.read_u32().map_err(|e| xdr_err(&e))?;
        if st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("GETFH: {st}")));
        }
        let fh = r.read_opaque().map_err(|e| xdr_err(&e))?;
        let composition_id = if fh.len() >= 16 {
            CompositionId(
                uuid::Uuid::from_slice(&fh[..16]).unwrap_or_else(|_| uuid::Uuid::new_v4()),
            )
        } else {
            CompositionId(uuid::Uuid::new_v4())
        };

        // COMPOUND 2: PUTFH(fh) + CLOSE(open_stateid). op_close flushes
        // the buffered write for the current fh → materializes the
        // composition + binds the name in the replicated Create delta.
        let mut w = XdrWriter::new();
        w.write_opaque(&fh);
        let putfh = (op::PUTFH, w.into_bytes());
        let mut w = XdrWriter::new();
        w.write_u32(0); // CLOSE seqid
        w.write_opaque_fixed(&open_stateid); // the OPEN stateid
        let close = (op::CLOSE, w.into_bytes());
        let reply2 = sess.sequenced_compound(self.minor_version, &[putfh, close])?;
        let mut r2 = XdrReader::new(&reply2);
        // PUTFH
        r2.read_u32().map_err(|e| xdr_err(&e))?;
        let st = r2.read_u32().map_err(|e| xdr_err(&e))?;
        if st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("PUTFH(close): {st}")));
        }
        // CLOSE
        r2.read_u32().map_err(|e| xdr_err(&e))?;
        let st = r2.read_u32().map_err(|e| xdr_err(&e))?;
        if st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("CLOSE: {st}")));
        }

        Ok(composition_id)
    }

    /// Resolve `name` via an `NFSv4` `LOOKUP` + `READ`:
    /// `PUTROOTFH + LOOKUP(name) + READ`. The server's `op_lookup`
    /// resolves the name through `ctx.lookup_by_name` (the #127 path —
    /// local `dir_index`, else the replicated name index) and sets the
    /// current fh; READ then serves from it. Run against a node that did
    /// NOT do the write, this exercises cross-node POSIX name
    /// resolution end-to-end.
    #[allow(clippy::unused_async)]
    pub async fn read_by_name(&self, name: &str, length: u32) -> Result<Vec<u8>, GatewayError> {
        let mut guard = self.ensure_session().await?;
        let sess = guard
            .as_mut()
            .expect("session not initialized — call connect_v41() first");

        let putrootfh = (op::PUTROOTFH, Vec::new());
        let mut w = XdrWriter::new();
        w.write_string(name);
        let lookup = (op::LOOKUP, w.into_bytes());
        let mut w = XdrWriter::new();
        w.write_u32(0); // stateid seqid
        w.write_opaque_fixed(&[0u8; 12]); // anonymous stateid
        w.write_u64(0); // offset
        w.write_u32(length); // count
        let read = (op::READ, w.into_bytes());

        let reply = sess.sequenced_compound(self.minor_version, &[putrootfh, lookup, read])?;

        // Scan for the READ op result (mirrors `read()`). If LOOKUP
        // returned NFS4ERR_NOENT the COMPOUND halts before READ, so the
        // op is absent — surfaced as a clear "name not found" error.
        let read_bytes = op::READ.to_be_bytes();
        let Some(pos) = reply.windows(4).rposition(|x| x == read_bytes) else {
            // Name the LOOKUP status (NOENT 2, DELAY 10008, ...) so a
            // caller can tell "not there" from "retry later".
            let lookup_bytes = op::LOOKUP.to_be_bytes();
            let status = reply
                .windows(4)
                .rposition(|x| x == lookup_bytes)
                .and_then(|p| reply.get(p + 4..p + 8))
                .map(|b| u32::from_be_bytes(b.try_into().expect("fixed len")));
            return Err(GatewayError::ProtocolError(match status {
                Some(st) => format!("LOOKUP+READ: no READ result — LOOKUP: {st}"),
                None => "LOOKUP+READ: no READ result — LOOKUP failed (name not resolved?)".into(),
            }));
        };
        let r = &reply[pos..];
        if r.len() < 16 {
            return Err(GatewayError::ProtocolError("READ reply short".into()));
        }
        let st = u32::from_be_bytes(r[4..8].try_into().expect("fixed len"));
        if st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("READ: {st}")));
        }
        let data_len = u32::from_be_bytes(r[12..16].try_into().expect("fixed len")) as usize;
        if r.len() < 16 + data_len {
            return Err(GatewayError::ProtocolError("READ data truncated".into()));
        }
        Ok(r[16..16 + data_len].to_vec())
    }

    /// Rename a file in the export root (PUTROOTFH + SAVEFH + RENAME).
    ///
    /// # Errors
    /// [`GatewayError::ProtocolError`] naming the status the server gave.
    pub async fn rename_by_name(&self, old: &str, new: &str) -> Result<(), GatewayError> {
        let mut guard = self.ensure_session().await?;
        let sess = guard
            .as_mut()
            .expect("session not initialized — call connect_v41() first");
        let mut w = XdrWriter::new();
        w.write_string(old);
        w.write_string(new);
        let ops = [
            (op::PUTROOTFH, Vec::new()),
            (op::SAVEFH, Vec::new()),
            (op::RENAME, w.into_bytes()),
        ];
        let reply = sess.sequenced_compound(self.minor_version, &ops)?;
        result_of(&reply, op::RENAME, "RENAME").map(|_| ())
    }

    /// Make a directory in the export root, or a symlink if there is a target.
    ///
    /// # Errors
    /// [`GatewayError::ProtocolError`] naming the status the server gave.
    pub async fn make_by_name(
        &self,
        name: &str,
        link_to: Option<&str>,
    ) -> Result<(), GatewayError> {
        let mut w = XdrWriter::new();
        if let Some(target) = link_to {
            w.write_u32(5); // NF4LNK
            w.write_string(target);
        } else {
            w.write_u32(2); // NF4DIR
        }
        w.write_string(name);
        w.write_u32(0); // attributes: none
        w.write_opaque(&[]);
        let ops = [(op::PUTROOTFH, Vec::new()), (op::CREATE, w.into_bytes())];
        let mut guard = self.ensure_session().await?;
        let sess = guard.as_mut().ok_or_else(no_session)?;
        let reply = sess.sequenced_compound(self.minor_version, &ops)?;
        result_of(&reply, op::CREATE, "CREATE").map(|_| ())
    }

    /// The target of a symlink in the export root.
    ///
    /// # Errors
    /// [`GatewayError::ProtocolError`] naming the status the server gave.
    pub async fn read_link_by_name(&self, name: &str) -> Result<String, GatewayError> {
        let mut w = XdrWriter::new();
        w.write_string(name);
        let ops = [
            (op::PUTROOTFH, Vec::new()),
            (op::LOOKUP, w.into_bytes()),
            (op::READLINK, Vec::new()),
        ];
        let mut guard = self.ensure_session().await?;
        let sess = guard.as_mut().ok_or_else(no_session)?;
        let reply = sess.sequenced_compound(self.minor_version, &ops)?;
        let looked_up = result_of(&reply, op::LOOKUP, "LOOKUP")?;
        let target = result_of(looked_up, op::READLINK, "READLINK")?;
        XdrReader::new(target)
            .read_string()
            .map_err(|e| xdr_err(&e))
    }
}

fn no_session() -> GatewayError {
    GatewayError::ProtocolError("no session".into())
}

/// What follows the status of the last `op` in a COMPOUND's reply.
fn result_of<'a>(reply: &'a [u8], op: u32, what: &str) -> Result<&'a [u8], GatewayError> {
    let op = op.to_be_bytes();
    let at = reply.windows(4).rposition(|x| x == op);
    let result = at.and_then(|p| reply.get(p + 4..)?.split_first_chunk::<4>());
    match result.map(|(status, rest)| (u32::from_be_bytes(*status), rest)) {
        Some((NFS4_OK, rest)) => Ok(rest),
        Some((st, _)) => Err(GatewayError::ProtocolError(format!("{what}: {st}"))),
        None => Err(GatewayError::ProtocolError(format!("{what}: no result"))),
    }
}

#[async_trait::async_trait]
impl GatewayOps for Nfs4Client {
    #[allow(clippy::too_many_lines)] // OPEN+WRITE+COMMIT+GETFH compound + post-flush LOOKUP, single-purpose
    async fn write(&self, req: WriteRequest) -> Result<WriteResponse, GatewayError> {
        let mut guard = self.ensure_session().await?;
        let sess = guard
            .as_mut()
            .expect("session not initialized — call connect_v41() first");

        let filename = uuid::Uuid::new_v4().to_string();

        // PUTROOTFH (no args)
        let putrootfh = (op::PUTROOTFH, Vec::new());

        // OPEN (CREATE)
        let mut w = XdrWriter::new();
        w.write_u32(0); // seqid
        w.write_u32(2); // share_access = WRITE
        w.write_u32(0); // share_deny
        w.write_u64(sess.client_id);
        w.write_opaque(b"kiseki-client");
        w.write_u32(1); // OPEN4_CREATE
        w.write_u32(0); // UNCHECKED4
        w.write_u32(0); // fattr4 bitmap count = 0
        w.write_opaque(&[]); // fattr4 vals
        w.write_u32(0); // CLAIM_NULL
        w.write_string(&filename);
        let open = (op::OPEN, w.into_bytes());

        // GETFH — retrieves the file handle after OPEN sets current_fh.
        // The handle's first 16 bytes are the composition UUID.
        let getfh = (op::GETFH, Vec::new());

        // WRITE
        let mut w = XdrWriter::new();
        w.write_u32(0); // stateid seqid
        w.write_opaque_fixed(&[0u8; 12]); // stateid other (anonymous)
        w.write_u64(0); // offset
        w.write_u32(2); // FILE_SYNC
        w.write_opaque(&req.data);
        let write = (op::WRITE, w.into_bytes());

        // COMMIT — flushes buffered writes to a composition.
        // No arguments needed (RFC 8881 §18.3: offset=0, count=0 = flush all).
        let mut w = XdrWriter::new();
        w.write_u64(0); // offset
        w.write_u32(0); // count
        let commit = (op::COMMIT, w.into_bytes());

        let reply =
            sess.sequenced_compound(self.minor_version, &[putrootfh, open, write, commit, getfh])?;

        // Walk the op results sequentially using XdrReader.
        let mut r = XdrReader::new(&reply);

        // PUTROOTFH result: op(4) + status(4)
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // op
        let st = r.read_u32().map_err(|e| xdr_err(&e))?;
        if st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("PUTROOTFH: {st}")));
        }

        // OPEN result: op(4) + status(4) + stateid(16) + cinfo(1+8+8=17) +
        //   rflags(4) + attrset_count(4) + delegation_type(4)
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // op
        let open_st = r.read_u32().map_err(|e| xdr_err(&e))?;
        if open_st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("OPEN: {open_st}")));
        }
        // stateid4: seqid(4) + other(12). Capture both — needed for the
        // CLOSE in the second compound below (op_close is the only
        // flush trigger post-#50; op_commit is a documented no-op).
        let stateid_seqid = r.read_u32().map_err(|e| xdr_err(&e))?;
        let stateid_other_bytes = r.read_opaque_fixed(12).map_err(|e| xdr_err(&e))?;
        // change_info4: atomic(4) + before(8) + after(8)
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?;
        let _ = r.read_u64().map_err(|e| xdr_err(&e))?;
        let _ = r.read_u64().map_err(|e| xdr_err(&e))?;
        // rflags
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?;
        // attrset bitmap4: count + words
        let bm_count = r.read_u32().map_err(|e| xdr_err(&e))?;
        for _ in 0..bm_count {
            let _ = r.read_u32().map_err(|e| xdr_err(&e))?;
        }
        // open_delegation4: discriminator + body (varies per type)
        let deleg_type = r.read_u32().map_err(|e| xdr_err(&e))?;
        read_open_delegation_body(&mut r, deleg_type)?;

        // WRITE result: op(4) + status(4) + count(4) + committed(4) + verifier(8)
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // op
        let write_st = r.read_u32().map_err(|e| xdr_err(&e))?;
        if write_st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("WRITE: {write_st}")));
        }
        let count = r.read_u32().map_err(|e| xdr_err(&e))?;
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // committed
        let _ = r.read_opaque_fixed(8).map_err(|e| xdr_err(&e))?; // verifier

        // COMMIT result: op(4) + status(4) + verifier(8)
        // COMMIT flushes the write buffer to a composition.
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // op
        let commit_st = r.read_u32().map_err(|e| xdr_err(&e))?;
        if commit_st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("COMMIT: {commit_st}")));
        }
        let _ = r.read_opaque_fixed(8).map_err(|e| xdr_err(&e))?; // verifier

        // GETFH result: op(4) + status(4) + fh4(opaque)
        // GETFH after COMMIT picks up the file handle that flush_writes
        // set (the composition with the actual data).
        let _ = r.read_u32().map_err(|e| xdr_err(&e))?; // op
        let getfh_st = r.read_u32().map_err(|e| xdr_err(&e))?;
        if getfh_st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("GETFH: {getfh_st}")));
        }
        let fh = r.read_opaque().map_err(|e| xdr_err(&e))?;

        // Extract composition UUID from file handle (first 16 bytes).
        // The fh layout is `[composition_id 16][zeros 16]`, so a
        // subsequent GET reconstructs the same fh deterministically
        // — no client-side cache needed.
        let composition_id = if fh.len() >= 16 {
            CompositionId(
                uuid::Uuid::from_slice(&fh[..16]).unwrap_or_else(|_| uuid::Uuid::new_v4()),
            )
        } else {
            CompositionId(uuid::Uuid::new_v4())
        };

        flush_via_close(
            sess,
            self.minor_version,
            &fh,
            stateid_seqid,
            &stateid_other_bytes,
        )?;

        // Post-flush LOOKUP+GETFH to recover the **real**
        // composition_id. The earlier GETFH inside the OPEN compound
        // returned the placeholder fh that `create_pending_named`
        // minted — its first 16 bytes are a fresh UUID never bound
        // to a composition row. `op_close` above triggered
        // `flush_writes`, which updates `dir_index` (in
        // `nfs_ops::flush_writes` §"Update dir_index to point at the
        // latest composition") to point at the real composition.
        // PUTROOTFH+LOOKUP(filename)+GETFH returns a fresh fh whose
        // first 16 bytes ARE the real composition_id. Cross-protocol
        // GET-by-UUID (S3 / native) then succeeds against the
        // composition store. Same-handle NFS reads on the original
        // fh still resolve via the `HandleRegistry::repoint_file`
        // indirection that ran during flush; this LOOKUP only affects
        // what the caller sees as `WriteResponse.composition_id`.
        let composition_id = {
            let putrootfh = (op::PUTROOTFH, Vec::new());
            let mut w = XdrWriter::new();
            w.write_string(&filename);
            let lookup = (op::LOOKUP, w.into_bytes());
            let getfh_op = (op::GETFH, Vec::new());
            recover_composition_id_via_lookup(
                sess,
                self.minor_version,
                &[putrootfh, lookup, getfh_op],
            )
            .unwrap_or(composition_id)
        };

        Ok(WriteResponse {
            composition_id,
            bytes_written: u64::from(count),
        })
    }

    async fn read(&self, req: ReadRequest) -> Result<ReadResponse, GatewayError> {
        let mut guard = self.ensure_session().await?;
        let sess = guard
            .as_mut()
            .expect("session not initialized — call connect_v41() first");

        // The kiseki NFSv4 server uses the same fh layout as NFSv3:
        // `[composition_id 16][zeros 16]`. Construct the fh
        // deterministically and skip OPEN-by-name entirely. Compound
        // is PUTFH+READ (2 ops, no name resolution, no client-side
        // cache).
        let mut fh = vec![0u8; 32];
        fh[..16].copy_from_slice(req.composition_id.0.as_bytes());

        let mut w = XdrWriter::new();
        w.write_opaque(&fh);
        let putfh = (op::PUTFH, w.into_bytes());

        let mut w = XdrWriter::new();
        w.write_u32(0);
        w.write_opaque_fixed(&[0u8; 12]);
        w.write_u64(req.offset);
        w.write_u32(u32::try_from(req.length).unwrap_or(u32::MAX));
        let read = (op::READ, w.into_bytes());

        let reply = sess.sequenced_compound(self.minor_version, &[putfh, read])?;

        // Find READ result — scan for the op code
        let read_bytes = op::READ.to_be_bytes();
        let pos = reply
            .windows(4)
            .rposition(|w| w == read_bytes)
            .ok_or_else(|| GatewayError::ProtocolError("READ op not in reply".into()))?;

        let r = &reply[pos..];
        if r.len() < 16 {
            return Err(GatewayError::ProtocolError("READ reply short".into()));
        }
        let st = u32::from_be_bytes(
            r[4..8]
                .try_into()
                .expect("byte slice has the exact fixed length required"),
        );
        if st != NFS4_OK {
            return Err(GatewayError::ProtocolError(format!("READ: {st}")));
        }
        let eof = u32::from_be_bytes(
            r[8..12]
                .try_into()
                .expect("byte slice has the exact fixed length required"),
        ) != 0;
        let data_len = u32::from_be_bytes(
            r[12..16]
                .try_into()
                .expect("byte slice has the exact fixed length required"),
        ) as usize;
        let data = r[16..16 + data_len].to_vec();

        Ok(ReadResponse {
            data,
            eof,
            content_type: None,
        })
    }

    async fn list(
        &self,
        _tenant_id: OrgId,
        _namespace_id: NamespaceId,
    ) -> Result<Vec<(CompositionId, u64)>, GatewayError> {
        Ok(Vec::new())
    }

    async fn delete(
        &self,
        _tenant_id: OrgId,
        _namespace_id: NamespaceId,
        composition_id: CompositionId,
    ) -> Result<(), GatewayError> {
        let mut guard = self.ensure_session().await?;
        let sess = guard
            .as_mut()
            .expect("session not initialized — call connect_v41() first");

        let putrootfh = (op::PUTROOTFH, Vec::new());

        let mut w = XdrWriter::new();
        w.write_string(&composition_id.0.to_string());
        let remove = (op::REMOVE, w.into_bytes());

        let _ = sess.sequenced_compound(self.minor_version, &[putrootfh, remove])?;
        Ok(())
    }

    /// Start a multipart upload. NFS has no native multipart concept, so
    /// we return a client-side UUID and buffer parts locally until
    /// `complete_multipart` concatenates and writes them in one OPEN+WRITE.
    async fn start_multipart(&self, _namespace_id: NamespaceId) -> Result<String, GatewayError> {
        let upload_id = uuid::Uuid::new_v4().to_string();
        let mut buffers = self
            .multipart_buffers
            .lock()
            .map_err(|e| GatewayError::ProtocolError(format!("lock: {e}")))?;
        buffers.insert(upload_id.clone(), Vec::new());
        Ok(upload_id)
    }

    /// Buffer a part client-side. Returns the part number as the `ETag`
    /// (no server-side tracking for NFS).
    async fn upload_part(
        &self,
        upload_id: &str,
        part_number: u32,
        data: &[u8],
    ) -> Result<String, GatewayError> {
        let mut buffers = self
            .multipart_buffers
            .lock()
            .map_err(|e| GatewayError::ProtocolError(format!("lock: {e}")))?;
        let parts = buffers.get_mut(upload_id).ok_or_else(|| {
            GatewayError::ProtocolError(format!("unknown upload_id: {upload_id}"))
        })?;
        parts.push((part_number, data.to_vec()));
        Ok(part_number.to_string())
    }

    /// Concatenate all buffered parts (sorted by part number) and write
    /// them as a single NFS OPEN+WRITE.
    async fn complete_multipart(
        &self,
        upload_id: &str,
        _name: Option<&str>,
    ) -> Result<CompositionId, GatewayError> {
        let mut parts = {
            let mut buffers = self
                .multipart_buffers
                .lock()
                .map_err(|e| GatewayError::ProtocolError(format!("lock: {e}")))?;
            buffers.remove(upload_id).ok_or_else(|| {
                GatewayError::ProtocolError(format!("unknown upload_id: {upload_id}"))
            })?
        };
        parts.sort_by_key(|(n, _)| *n);
        let data: Vec<u8> = parts.into_iter().flat_map(|(_, d)| d).collect();

        let resp = self
            .write(WriteRequest {
                tenant_id: OrgId(uuid::Uuid::nil()),
                namespace_id: NamespaceId(uuid::Uuid::nil()),
                data,
                name: None,
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,

                forwarded_from_node: None,
                comp_id_override: None,
                tier: None,
                surface: kiseki_gateway::ops::WriteSurface::Nfs,
                // #146 — multipart-assembled NFSv4 write commits the
                // full body at once; no pNFS DS chain.
                base_composition_id: None,
                base_bytes: 0,
            })
            .await?;
        Ok(resp.composition_id)
    }

    /// Drop the buffered parts for a multipart upload.
    async fn abort_multipart(&self, upload_id: &str) -> Result<(), GatewayError> {
        let mut buffers = self
            .multipart_buffers
            .lock()
            .map_err(|e| GatewayError::ProtocolError(format!("lock: {e}")))?;
        buffers.remove(upload_id);
        Ok(())
    }

    /// No-op: NFS has no content-type concept.
    async fn set_object_content_type(
        &self,
        _composition_id: CompositionId,
        _content_type: Option<String>,
    ) -> Result<(), GatewayError> {
        Ok(())
    }

    /// No-op: NFS namespaces are server-managed.
    async fn ensure_namespace(
        &self,
        _tenant_id: OrgId,
        _namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! Server-free contract tests for the `NFSv4.1`/`NFSv4.2` client adapter.
    //!
    //! Mirrors `remote_nfs::v3::tests` — covers the in-memory
    //! multipart buffer state machine plus the no-op `GatewayOps`
    //! stubs (`list`, `set_object_content_type`, `ensure_namespace`).
    //! Wire-level paths (`read`, `write`, `delete`, the
    //! `complete_multipart` write tail) require a live server and
    //! are exercised by the e2e suite + acceptance crate.
    use super::*;
    use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
    use std::net::SocketAddr;
    use std::str::FromStr;

    fn client_v41() -> Nfs4Client {
        Nfs4Client::v41(SocketAddr::from_str("127.0.0.1:0").expect("addr"))
    }

    fn client_v42() -> Nfs4Client {
        Nfs4Client::v42(SocketAddr::from_str("127.0.0.1:0").expect("addr"))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_returns_empty_until_readdir_is_wired() {
        // Same contract as the v3 path: list is deliberately empty;
        // the S3 path is canonical for object enumeration.
        let c = client_v41();
        let got = c
            .list(OrgId(uuid::Uuid::nil()), NamespaceId(uuid::Uuid::nil()))
            .await
            .expect("list must succeed as a no-op");
        assert!(got.is_empty(), "NFSv4 list is intentionally empty");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_object_content_type_is_a_noop_returning_ok() {
        let c = client_v42();
        c.set_object_content_type(
            CompositionId(uuid::Uuid::from_u128(7)),
            Some("text/plain".into()),
        )
        .await
        .expect("set_object_content_type must succeed");
        c.set_object_content_type(CompositionId(uuid::Uuid::from_u128(8)), None)
            .await
            .expect("set_object_content_type(None) must succeed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ensure_namespace_is_a_noop_returning_ok() {
        let c = client_v41();
        c.ensure_namespace(OrgId(uuid::Uuid::nil()), NamespaceId(uuid::Uuid::nil()))
            .await
            .expect("ensure_namespace must succeed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn multipart_buffer_lifecycle_start_upload_abort() {
        // After abort_multipart the upload_id must be forgotten so
        // subsequent upload_part hard-errors. Otherwise abort would
        // leak buffers indefinitely.
        let c = client_v41();
        let uid = c
            .start_multipart(NamespaceId(uuid::Uuid::nil()))
            .await
            .expect("start_multipart");
        assert_ne!(uid, "");

        let etag = c.upload_part(&uid, 3, b"abc").await.expect("upload_part");
        // v4 impl uses the bare part_number as the ETag — distinct
        // from v3's "nfs3-part-N" prefix.
        assert_eq!(etag, "3");

        c.abort_multipart(&uid).await.expect("abort_multipart");

        let err = c
            .upload_part(&uid, 4, b"def")
            .await
            .expect_err("upload_part after abort must fail");
        match err {
            GatewayError::ProtocolError(m) => {
                assert!(
                    m.contains("unknown upload_id"),
                    "abort+upload error must say 'unknown upload_id': {m}"
                );
            }
            other => panic!("expected ProtocolError; got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn upload_part_on_unknown_upload_id_fails() {
        let c = client_v42();
        let err = c
            .upload_part("does-not-exist", 1, b"x")
            .await
            .expect_err("unknown upload_id must error");
        assert!(matches!(err, GatewayError::ProtocolError(_)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn complete_multipart_on_unknown_upload_id_fails() {
        let c = client_v41();
        let err = c
            .complete_multipart("does-not-exist", None)
            .await
            .expect_err("unknown upload_id must error before reaching the wire");
        assert!(matches!(err, GatewayError::ProtocolError(_)));
    }
}
