//! Gateway operations trait — protocol-agnostic read/write surface.

use std::collections::HashMap;
use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId, ShardId};
use kiseki_common::locks::LockOrDie;
use kiseki_common::rights::view::View;
use kiseki_common::rights::{Entry, Identity, Policy, Requester, Rights};
use kiseki_composition::hydration_signal::KeptOutcome;
use kiseki_composition::room::Room;
use kiseki_log::intent::PerspectiveSeq;
use kiseki_log::leases::{LeaseProof, LeasedFile};
use kiseki_log::maintenance::Taken;
use kiseki_log::raft_shard_store::LeaseSaid;

use kiseki_composition::node::{NamedChange, NodeCreate, NodeKind};

use crate::error::GatewayError;
pub use crate::mem_gateway::judge::Wants;
use crate::mem_gateway::pieces::{HasRoom, SealedPart};
use crate::mem_gateway::rights::AskedPolicy;

/// What has a name now, for NFS: a file, a directory or a symlink. The other
/// calls of [`GatewayOps`] see files only, as S3 does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileNow {
    /// Its first object's id, which it keeps when it is overwritten or renamed.
    pub file: CompositionId,
    /// The path from the namespace root.
    pub name: String,
    /// The object that is its version now.
    pub object: CompositionId,
    /// What it is; a symlink with its target.
    pub kind: NodeKind<String>,
    /// Bytes of a file.
    pub size: u64,
    /// The verifier it was created with.
    pub verifier: Option<[u8; 8]>,
    /// When this version was written, in milliseconds since 1970.
    pub at_ms: u64,
    /// Which change set its rights list, if it has one of its own.
    pub rights: Option<uuid::Uuid>,
    /// Its owner, group and mode. `None`: this gateway keeps no rights.
    pub view: Option<View>,
}

/// The rights list of a file or a directory, for whoever may see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileList {
    /// The entries that count for it.
    pub list: Vec<Entry>,
    /// Which change set it. `None`: it is from before there were lists, and has what
    /// it inherits.
    pub change: Option<uuid::Uuid>,
    /// Whether it is a directory's.
    pub directory: bool,
}

/// What somebody wants the rights of a file or a directory to become.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewRights {
    /// This list, if the thing still has the one that `seen` set ([`FileList::change`]).
    List {
        /// The new entries.
        list: Vec<Entry>,
        /// What it takes the place of.
        seen: Option<uuid::Uuid>,
    },
    /// What this mode shows.
    Mode(u32),
    /// What it would have if it had been made with this mode. Nothing, if who asks did not
    /// make it.
    Created(u32),
    /// Another owner.
    Owner(Identity),
    /// Another group.
    Group {
        /// Whose word it is that somebody is in it.
        issuer: String,
        /// Its name.
        name: String,
    },
}

/// What became of a change of a thing's rights ([`GatewayOps::change_file_rights`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RightsChange {
    /// It is as they asked.
    Made,
    /// The same request made it before, and since then who asks may not change it any more,
    /// or not even know of it. So they are told this, and nothing of how it is now.
    MadeBefore,
}

/// The answer of a gateway that keeps no rights lists.
pub(crate) fn no_lists() -> GatewayError {
    let why = "this server keeps no rights of files: one without a cluster lets everybody of \
               the tenant do everything";
    GatewayError::OperationNotSupported(why.into())
}

/// What the answer of [`GatewayOps::file_now`] tells a client. The one who asks
/// needs the right to it (ADR-059 D6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tells {
    /// That it is there, its size, its times.
    Attributes,
    /// The content: where a symlink leads, that a file is empty, which object to
    /// read.
    Content,
    /// Nothing: the server looks for itself, on the way to something that is
    /// asked for by itself.
    Nothing,
    /// Its attributes, after a change of it by the one who asks. The change was judged.
    Changed,
    /// That the requester may do this. Asked before anything else is said of the
    /// name, and again by the change itself, which is what counts.
    May(Wants),
}

/// How a caller of [`GatewayOps::file_now`] knows the file.
#[derive(Clone, Copy, Debug)]
pub enum FileRef<'a> {
    /// By its id.
    Id(CompositionId),
    /// By its name.
    Name(&'a str),
}

/// The answer of [`GatewayOps::list_directory`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Directory {
    /// Its path from the namespace root, which is empty for the root itself.
    pub path: String,
    /// What is in it, by the names in their order. Nothing of what is further down.
    pub files: Vec<ListedFile>,
}

/// An entry of [`GatewayOps::list_files`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedFile {
    /// The path from the namespace root.
    pub name: String,
    /// See [`FileNow::file`].
    pub file: CompositionId,
    /// See [`FileNow::object`].
    pub object: CompositionId,
    /// What it is. A symlink comes without its target.
    pub kind: NodeKind<()>,
}

/// One object in a listing of a namespace's names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedObject {
    /// Its name.
    pub key: String,
    /// See [`FileNow::file`].
    pub file: CompositionId,
    /// What the name leads to: another one after each PUT.
    pub object: CompositionId,
    /// In bytes.
    pub size: u64,
    /// When it was written, in milliseconds since 1970.
    pub written_ms: u64,
}

fn no_pins() -> GatewayError {
    GatewayError::OperationNotSupported("this gateway has no read pins".into())
}

/// What a requester wants with a lease on a file (ADR-042 §9.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseWish {
    /// To get it, for so many milliseconds.
    Take(u64),
    /// To keep it, for so many from now on.
    Renew(u64),
    /// To give it back.
    Release,
}

fn no_leases() -> GatewayError {
    GatewayError::OperationNotSupported("this gateway has no leases".into())
}

/// A read pin that was made (`I-V4`, ADR-060).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MadePin {
    /// What names it in requests.
    pub id: uuid::Uuid,
    /// How long it holds at least, counted from the answer.
    pub left_ms: u64,
}

/// The state of a namespace that a read pin keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByPin {
    /// The pin's.
    pub namespace: NamespaceId,
    /// Its id.
    pub pin: uuid::Uuid,
}

/// Which object a request is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectRef<'a> {
    /// The one that the name leads to.
    Name(&'a str),
    /// This one, if a name leads to it.
    Id(CompositionId),
}

/// A read request from a protocol client.
#[derive(Clone, Debug)]
pub struct ReadRequest {
    /// Who asks.
    pub who: Requester,
    /// Target namespace.
    pub namespace_id: NamespaceId,
    /// Target composition (file or object).
    pub composition_id: CompositionId,
    /// Byte offset.
    pub offset: u64,
    /// Number of bytes to read.
    pub length: u64,
    /// The reading protocol's consistency class (I-V3, I-CS2). `Posix`
    /// reads wait for the shard leader's read barrier; `Object` reads for
    /// a confirmation within the namespace's staleness bound.
    pub surface: ReadSurface,
}

/// The consistency class of a read (I-V3, theorem clause (R)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadSurface {
    /// S3 and native object reads: bounded staleness (ADR-014, I-CS2).
    #[default]
    Object,
    /// NFS and pNFS reads: read-your-writes on any node (ADR-013, I-V3).
    Posix,
    /// A POSIX read whose caller already met the I-V3 floor for this
    /// request (an `NFSv4` COMPOUND or `NFSv3` procedure checks it once,
    /// before its first reading op): no second floor.
    PosixFloorMet,
    /// The server reads for itself what it shows to nobody, such as the rest of a
    /// file that a client changes a part of. Its caller met the floor, and asked for
    /// the right to what it does (ADR-059 D6).
    ServersOwn,
}

/// What `HEAD` tells of an object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectAttributes {
    /// Its size in bytes.
    pub size: u64,
    /// Its Content-Type, if it was stored with one.
    pub content_type: Option<String>,
    /// See [`ReadResponse::written_ms`].
    pub written_ms: Option<u64>,
}

/// A read response.
#[derive(Clone, Debug, Default)]
pub struct ReadResponse {
    /// Plaintext data (decrypted by the gateway for protocol clients).
    pub data: Vec<u8>,
    /// Whether end-of-file was reached.
    pub eof: bool,
    /// Object Content-Type carried through from PUT (RFC 6838).
    /// Populated from the composition's `content_type` field; `None`
    /// for compositions written without one (e.g. NFS data path).
    pub content_type: Option<String>,
    /// When the object was written, in milliseconds since 1970. `None` if
    /// this backend does not say.
    pub written_ms: Option<u64>,
}

/// Which protocol surface a [`WriteRequest`] entered through (ADR-047).
///
/// Selects the ack discipline: object surfaces (`S3`, `Native`) carry
/// bounded-stale, read-your-writes object semantics (ADR-014) and are
/// eligible for the decoupled fast-ack path; POSIX surfaces (`Nfs`,
/// `Fuse`) require close-to-open consistency (ADR-013) and are NEVER
/// decoupled — they always await the synchronous Raft commit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WriteSurface {
    /// S3 HTTP gateway (`PutObject` / multipart). Async-eligible.
    #[default]
    S3,
    /// Native gRPC data-path write. Async-eligible.
    Native,
    /// NFS (v3 / v4 / pNFS DS) data path. Always synchronous (POSIX).
    Nfs,
    /// FUSE client write-back. Always synchronous (POSIX).
    Fuse,
    /// The tenant's admin gives an object that no name leads to a name (ADR-059 D1).
    /// It is in the log before the old one goes, so it is always synchronous.
    NameUnnamed,
}

impl WriteSurface {
    /// Whether this surface may take the ADR-047 decoupled fast-ack path.
    ///
    /// Only object surfaces (`S3`, `Native`) qualify: their bounded-stale
    /// object semantics (ADR-014) tolerate the brief window between the
    /// quorum-durable intent and the eventual Raft incorporation. POSIX
    /// surfaces (`Nfs`, `Fuse`) demand close-to-open consistency
    /// (ADR-013) and must never fast-ack ahead of the commit.
    #[must_use]
    pub const fn is_async_ack_eligible(self) -> bool {
        matches!(self, WriteSurface::S3 | WriteSurface::Native)
    }
}

/// A write request from a protocol client.
#[derive(Clone, Debug)]
pub struct WriteRequest {
    /// Who asks.
    pub who: Requester,
    /// Target namespace.
    pub namespace_id: NamespaceId,
    /// Plaintext data (will be encrypted by the gateway, I-K1).
    pub data: Vec<u8>,
    /// Optional user-supplied key (S3 PUT URL key). When `Some`, the
    /// resulting composition is bound to this name in the namespace's
    /// secondary index so subsequent GET/DELETE/LIST by key works
    /// uniformly across nodes (followers replay the binding via the
    /// hydrator). `None` for paths that don't have a meaningful name
    /// (NFS data path — the file handle is the addressing token).
    pub name: Option<String>,
    /// Optional HTTP-level conditional that gates the write. Evaluated
    /// before any chunk/Raft work — failures return `PreconditionFailed`
    /// without leaving partial state behind.
    pub conditional: Option<WriteConditional>,
    /// Optional workflow correlation token (`x-kiseki-workflow-ref`
    /// header). Validated against the gateway's shared workflow table
    /// (a clone of the advisory subsystem's table). Per I-WA1 the
    /// header is advisory: an unknown ref or a mismatched tenant
    /// **never** blocks the write — it is simply recorded as
    /// `invalid` in the `workflow_ref` counter and the write proceeds.
    pub workflow_ref: Option<[u8; 16]>,
    /// Optional idempotency key (I-NG5 / ADR-042 §6). 1..=64 bytes,
    /// opaque, client-generated. Validated at the proto boundary in
    /// `kiseki-gateway::native::server::validate_idempotency_key`;
    /// the field carried here is the post-validation bytes.
    ///
    /// `None` for callers that don't have an idempotency context
    /// (in-process tests, NFS data path — the file handle is the
    /// addressing token and the gateway's per-handle bookkeeping
    /// covers retries).
    pub idempotency_key: Option<Vec<u8>>,
    /// Optional composition-id override (Group V #1 cross-protocol
    /// bridge). When `Some(id)`, the gateway uses `create_at(id, …)`
    /// instead of minting a fresh UUID — i.e. the resulting
    /// composition's id is exactly the supplied value.
    ///
    /// Used by the NFS data path's flush-on-COMMIT to keep the
    /// `composition_id` the NFS client returned at CREATE time
    /// (extracted from the synthetic `[comp_id 16][zeros 16]` file
    /// handle) consistent across the protocol boundary, so a later
    /// S3 GET on `bucket/{that_uuid}` finds the actual composition
    /// via the `comps.get(uuid)` fallback in `s3_server::get_object`.
    /// `None` for callers (S3 PUT, native, in-memory) that don't
    /// need a stable cross-protocol id.
    pub comp_id_override: Option<CompositionId>,
    /// Optional placement-tier hint (ADR-045 §D4/D5). The reserved
    /// names `fast` / `bulk` / `cold` steer the write onto a device
    /// class; `None` (or any other value) means fastest-fit. Carried on
    /// the existing chunk-store `pool` seam, so it propagates to every
    /// node's local placement through the EC/replication fan-out without
    /// changing durability placement. Per-protocol adapters populate it
    /// (S3 `x-amz-storage-class`, a native field, or a namespace default
    /// once namespace metadata is replicated — Phase 18 / ADR-045 §D3).
    pub tier: Option<String>,
    /// ADR-047 — the protocol surface this write entered through. Selects
    /// the ack discipline: object surfaces (`S3`, `Native`) are eligible
    /// for the decoupled fast-ack path; POSIX surfaces (`Nfs`, `Fuse`)
    /// always take the synchronous commit path. Every production
    /// construction site sets this explicitly; `Default` is `S3` for the
    /// few literal-with-default test sites.
    pub surface: WriteSurface,
    /// NFS: the file this is the next version of. The object gets the name that
    /// the file has when the log reaches the write, which is answered once this
    /// node has applied it. With `comp_id_override` it can be sent again if it
    /// had no answer. `NotFound`: the file has ended, and nothing is stored.
    pub continues: Option<NextVersion>,
    /// The Content-Type of an S3 object (RFC 6838). It goes into the log with
    /// the object, so every node answers with it.
    pub content_type: Option<String>,
}

impl WriteRequest {
    /// Of `who`, with nothing that a request may leave out.
    #[must_use]
    pub fn new(who: Requester, namespace_id: NamespaceId, data: Vec<u8>) -> Self {
        Self {
            who,
            namespace_id,
            data,
            name: None,
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,
            comp_id_override: None,
            tier: None,
            surface: WriteSurface::default(),
            continues: None,
            content_type: None,
        }
    }
}

/// See [`WriteRequest::continues`].
#[derive(Clone, Debug)]
pub struct NextVersion {
    /// The file.
    pub file: CompositionId,
    /// The object that the file was when the new version was made from it. If
    /// it is another one by now, the write is refused with `FileChanged`.
    pub from: CompositionId,
    /// For a write that can be sent again.
    pub sends: Sends,
}

/// What all sends of one change have in common. Whoever may send a change again
/// keeps this with it, and drops it when it no longer will.
///
/// The log takes only one send of a sequence (`I-L16`), so they all have the
/// same. They get another one only when the first can no longer enter the log.
#[derive(Clone, Debug, Default)]
pub struct Sends {
    sent: Arc<std::sync::Mutex<Sent>>,
    under: Arc<[LeaseProof]>,
    room: Option<Arc<Room>>,
}

#[derive(Debug, Default)]
struct Sent {
    seq: Option<PerspectiveSeq>,
    outcome: Option<KeptOutcome>,
    /// The shard that it was sent to first, and how many bases of each this node had taken then.
    first: Option<(ShardId, HashMap<ShardId, u64>)>,
    /// It was sent to another shard after that, because of a split or a merge.
    moved: bool,
}

impl Sends {
    /// Of a change that is made under these leases (ADR-042 §9.1 L5). The log refuses it if
    /// one of them is not that of its file.
    #[must_use]
    pub fn under(proofs: &[LeaseProof]) -> Self {
        Self {
            under: proofs.into(),
            ..Self::default()
        }
    }

    /// `room` is what the change takes until it is stored (`I-T2`).
    #[cfg(feature = "nfs")]
    #[must_use]
    pub(crate) fn in_room(self, room: Option<Arc<Room>>) -> Self {
        Self { room, ..self }
    }

    pub(crate) fn room(&self) -> Option<&Arc<Room>> {
        self.room.as_ref()
    }

    pub(crate) fn proofs(&self) -> &[LeaseProof] {
        &self.under
    }

    fn sent(&self) -> std::sync::MutexGuard<'_, Sent> {
        self.sent.lock().lock_or_die("ops.sends")
    }

    /// The sequence to send as. The first send takes it from `mint`, right
    /// before it goes: the floor would pass one that is older. It goes to `to`, and `bases` are
    /// those that this node has taken (`CompositionStore::all_bases`).
    pub(crate) fn seq(
        &self,
        to: ShardId,
        bases: impl FnOnce() -> HashMap<ShardId, u64>,
        mint: impl FnOnce() -> PerspectiveSeq,
        keep: impl FnOnce() -> KeptOutcome,
    ) -> PerspectiveSeq {
        let mut sent = self.sent();
        if sent.outcome.is_none() {
            sent.outcome = Some(keep());
        }
        let first = sent.first.get_or_insert_with(|| (to, bases())).0;
        sent.moved |= first != to;
        *sent.seq.get_or_insert_with(mint)
    }

    /// Whether this node has judged all that the logs say since it was sent first: there came no
    /// base of its shard. If it moved, of no shard: a base can bring what a third one had.
    pub(crate) fn all_judged_here(&self, now: &HashMap<ShardId, u64>) -> bool {
        let sent = self.sent();
        let Some((shard, then)) = &sent.first else {
            return true;
        };
        if sent.moved {
            now == then
        } else {
            now.get(shard) == then.get(shard)
        }
    }

    /// Whether it may have been sent.
    pub(crate) fn begun(&self) -> bool {
        self.sent().outcome.is_some()
    }

    /// `seq` did nothing, and never will: the next send is as another.
    pub(crate) fn renew(&self, seq: PerspectiveSeq) {
        let mut sent = self.sent();
        if sent.seq == Some(seq) {
            sent.seq = None;
        }
    }
}

/// HTTP-derived conditional check applied to a `WriteRequest` against
/// the existing name binding (if any). Modeled on RFC 9110 §13.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WriteConditional {
    /// `If-None-Match: *` — succeed only if no composition is bound to
    /// the given name. S3 conditional-create / `x-amz-copy-source-if-
    /// none-match: *` semantics.
    IfNoneMatch,
    /// `If-Match: <etag>` — succeed only if the named composition
    /// exists and currently maps to the given `composition_id`.
    IfMatch(CompositionId),
}

/// A write response.
#[derive(Clone, Debug)]
pub struct WriteResponse {
    /// Composition ID of the written object.
    pub composition_id: CompositionId,
    /// Number of bytes written.
    pub bytes_written: u64,
}

// #111: write forwarding is handled below the gateway by
// `kiseki_log::traits::AppendForwarder` (forward the built append to the
// shard leader's LogService), covering write/delete/multipart uniformly.
// The earlier gateway-level `WriteForwarder` (re-issue the whole write)
// was superseded — re-issuing the op can't work for multipart-complete
// (the upload's part-state is local to the origin node).

/// The strictest staleness bound a read can have (I-K9): HIPAA's.
#[cfg(any(feature = "s3", feature = "native"))]
pub(crate) const STRICTEST_READ_BOUND: std::time::Duration =
    std::time::Duration::from_millis(crate::mem_gateway::MIN_READ_STALENESS_MS);

/// How often a lookup by name looks again when the object it found is gone.
pub(crate) const FIND_TRIES: usize = 8;

/// Read the object that a name leads to; `None` if it leads to none.
///
/// The name and the object are looked up one after the other. When a new
/// version of the file was applied in between, the object found first is gone
/// although the file was there all the time, so the name is asked again
/// (clause (R)).
///
/// Each of the two looks is within its bound, but the first is older by what
/// the second takes. When that is long, the name is looked up again: it may
/// have been renamed (I-K9).
#[cfg(any(feature = "s3", feature = "native"))]
pub(crate) async fn read_named<T, L, R>(
    lookup: impl Fn() -> L,
    read: impl Fn(CompositionId) -> R,
) -> Result<Option<(CompositionId, T)>, GatewayError>
where
    L: std::future::Future<Output = Result<Option<CompositionId>, GatewayError>>,
    R: std::future::Future<Output = Result<T, GatewayError>>,
{
    let mut gone = None;
    for _ in 0..FIND_TRIES {
        let began = std::time::Instant::now();
        let Some(id) = lookup().await? else {
            return Ok(None);
        };
        match read(id).await {
            Err(GatewayError::NotFound(_)) if gone != Some(id) => gone = Some(id),
            answer => {
                let answer = answer?;
                if began.elapsed() < STRICTEST_READ_BOUND || lookup().await? == Some(id) {
                    return Ok(Some((id, answer)));
                }
            }
        }
    }
    Err(GatewayError::ServiceUnavailable(
        "the name keeps changing".into(),
    ))
}

/// What a gateway knows of a tenant's key (I-CC12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TenantKeyState {
    /// The keys existed when they were asked for, `age` ago.
    Healthy {
        /// Time since the key source was asked.
        age: std::time::Duration,
    },
    /// Crypto-shredded. Final.
    Destroyed,
}

/// A part as the client that completes an upload lists it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListedPart {
    /// Its number.
    pub number: u32,
    /// What [`GatewayOps::upload_part`] answered for it.
    pub etag: String,
}

/// A multipart upload, as the caller names it. The gateway takes it only if
/// it has that upload in that namespace and the namespace is that tenant's
/// (I-T1); otherwise there is no such upload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Upload {
    /// Who asks. Nobody else than its tenant has the upload.
    pub who: Requester,
    /// Where its object goes.
    pub namespace_id: NamespaceId,
    /// What [`GatewayOps::start_multipart`] made for it.
    pub id: String,
    /// The name it was started with, if the caller says one: then it has to be
    /// that one.
    pub name: Option<String>,
}

/// The longest name that anything gets, with all directories in it. S3 stops at
/// 1024 bytes and `PATH_MAX` is this. Each `/` is a directory above, and a change
/// is judged by the rights of every one of them (ADR-059 D7).
pub const MAX_PATH_BYTES: usize = kiseki_composition::look::LONGEST_NAME;

/// Refuse a name that is longer than [`MAX_PATH_BYTES`].
///
/// # Errors
/// [`GatewayError::NameTooLong`].
pub fn path_fits(name: &str) -> Result<(), GatewayError> {
    if name.len() > MAX_PATH_BYTES {
        return Err(GatewayError::NameTooLong);
    }
    Ok(())
}

/// Protocol-agnostic gateway operations.
///
/// All methods take `&self` (not `&mut self`) because implementations
/// use interior mutability — matching the `LogOps` pattern. This allows
/// concurrent readers and writers on a shared gateway instance.
#[async_trait::async_trait]
pub trait GatewayOps: Send + Sync {
    /// Who shows `token` to `tenant` (ADR-059 D3). A gateway that keeps no identity
    /// providers takes no token.
    ///
    /// # Errors
    /// `AuthenticationFailed`: the token does not hold. `ServiceUnavailable`: this node
    /// cannot tell now.
    async fn identity(&self, tenant: OrgId, token: &str) -> Result<Identity, GatewayError> {
        let _ = (tenant, token);
        let why = "no identity provider can be entered on this server";
        Err(GatewayError::AuthenticationFailed(why.into()))
    }

    /// Read data from a composition (decrypt + return plaintext to client).
    ///
    /// A server's gateway asks for the right to read the object, by the name that
    /// leads to it now (ADR-059 D7).
    ///
    /// # Errors
    /// `AccessDenied`. `NotFound` also for an object that the requester may not know
    /// of (`I-Acc5`), and for one that no name leads to.
    async fn read(&self, req: ReadRequest) -> Result<ReadResponse, GatewayError>;

    /// Whole pieces of an object from `req.offset` on, sealed as they are stored, each with its
    /// key (`I-NG6c`). It needs the same right as [`Self::read`]. Nothing is read if there is no
    /// room for it.
    ///
    /// # Errors
    /// As [`Self::read`]. `PreconditionFailed`: clients get no keys in this namespace.
    /// `FileTooLarge`: a piece is too long for an answer. `ServiceUnavailable`: there is no room.
    async fn read_sealed(
        &self,
        req: ReadRequest,
        has_room: HasRoom<'_>,
    ) -> Result<SealedPart, GatewayError> {
        let _ = (req, has_room);
        Err(GatewayError::PreconditionFailed(
            kiseki_common::tenancy::SERVER_ONLY.into(),
        ))
    }

    /// `I-O6`: take what a client changes in a file, if this node takes new data now. It is on its
    /// way until the answer is dropped, and that is when the file's buffer has it.
    ///
    /// # Errors
    /// `ServiceUnavailable`: the cluster is in maintenance, or the file's shard.
    fn take_edit(
        &self,
        who: &Requester,
        file: CompositionId,
    ) -> Result<Option<Taken>, GatewayError> {
        let _ = (who, file);
        Ok(None)
    }

    /// `I-T2`: have room for a file that is `stored` bytes long and is to be `len` bytes long: in
    /// `room`, or in one that is made. Its flush brings it (`Sends`), and is not asked.
    ///
    /// # Errors
    /// `QuotaExceeded`. `ServiceUnavailable`: this node does not know yet what holds.
    async fn room_for_file(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        room: Option<Arc<Room>>,
        stored: u64,
        len: u64,
    ) -> Result<Option<Arc<Room>>, GatewayError> {
        let _ = (who, namespace_id, stored, len);
        Ok(room)
    }

    /// Write data to a composition (encrypt plaintext from client → store).
    async fn write(&self, req: WriteRequest) -> Result<WriteResponse, GatewayError>;

    /// ADR-042 §4 — `write` that surfaces
    /// [`GatewayError::ForwardToLeader`] when the local node is a
    /// follower for the target shard's Raft group.
    ///
    /// Default impl delegates to [`Self::write`], so backends that
    /// always behave as their own leader (in-process single-node,
    /// in-memory test gateways) need no change. Production
    /// gateways with multi-node Raft override this to call
    /// [`kiseki_log::traits::LogOps::append_chunk_and_delta_with_forwarding`]
    /// (and the matching `..._with_forwarding` sibling on
    /// `append_delta` paths) so the follower's hint reaches the
    /// caller as `GatewayError::ForwardToLeader { leader_node_id }`.
    ///
    /// Only a gateway without an append forwarder answers so: S3 then
    /// redirects, and the native server names the leader to the client.
    async fn write_with_forwarding(
        &self,
        req: WriteRequest,
    ) -> Result<WriteResponse, GatewayError> {
        self.write(req).await
    }

    /// Force durability of all writes the gateway has accepted.
    ///
    /// Honors POSIX `fsync(2)` semantics under the group-commit
    /// optimization: when the persistent composition store runs at
    /// eventual durability (set via `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS`)
    /// and the chunk store runs with `sync_per_write=false`, individual
    /// `write` calls return before the bytes hit stable storage. A
    /// FUSE / NFS client invoking `fsync(2)` needs an explicit
    /// "now please flush everything" signal — this RPC.
    ///
    /// Default: no-op (`Ok(())`). Persistent gateway impls override
    /// to drive `composition.flusher().flush()` plus
    /// `chunk_device.sync()`. The cost is one fsync per call;
    /// callers should batch (e.g. only invoke on actual `fsync(2)`,
    /// not on `close(2)`).
    async fn fsync_pending(&self) -> Result<(), GatewayError> {
        Ok(())
    }

    /// List compositions in a namespace. Returns `(composition_id, size)` pairs.
    async fn list(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<Vec<(CompositionId, u64)>, GatewayError> {
        // Default: empty list (override in implementations that support it).
        let _ = (who, namespace_id);
        Ok(Vec::new())
    }

    /// The size, type and time of an object, for somebody who may read it or see
    /// what is in its directory.
    ///
    /// # Errors
    /// As [`Self::read`].
    ///
    /// Default: by reading it.
    async fn attributes(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
    ) -> Result<ObjectAttributes, GatewayError> {
        let all = ReadRequest {
            who: who.clone(),
            namespace_id,
            composition_id,
            offset: 0,
            length: u64::MAX,
            surface: ReadSurface::Object,
        };
        let read = self.read(all).await?;
        Ok(ObjectAttributes {
            size: read.data.len() as u64,
            content_type: read.content_type,
            written_ms: read.written_ms,
        })
    }

    /// Delete a composition by ID.
    async fn delete(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
    ) -> Result<(), GatewayError> {
        let _ = (who, namespace_id, composition_id);
        Err(GatewayError::ProtocolError("delete not supported".into()))
    }

    /// The name that leads to the object, after the read floor of `surface`.
    /// `None` if it was replaced or removed, or never had a name: of that one
    /// nobody can tell.
    ///
    /// # Errors
    /// `ServiceUnavailable`: the floor is not met yet.
    async fn current_name(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
        surface: ReadSurface,
    ) -> Result<Option<String>, GatewayError> {
        let _ = (who, namespace_id, composition_id, surface);
        Ok(None)
    }

    /// Resolve `(namespace_id, name)` → `composition_id` via the per-
    /// bucket secondary index. Returns `None` if no composition is
    /// bound to that name. Used by the S3 GET/HEAD path to map URL
    /// `key` to a real composition.
    ///
    /// Default: returns `None` (backends without name index).
    async fn lookup_object_by_name(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<Option<CompositionId>, GatewayError> {
        let _ = (who, namespace_id, name);
        Ok(None)
    }

    /// Delete a composition by name. Returns `true` if a binding
    /// existed (and was removed); `false` if the name wasn't bound.
    /// The underlying composition is also removed (chunk refcounts
    /// decremented per the standard `delete` path).
    ///
    /// Default: `Err(NotSupported)`.
    async fn delete_by_name(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<bool, GatewayError> {
        let _ = (who, namespace_id, name);
        Err(GatewayError::OperationNotSupported(
            "delete_by_name not supported".into(),
        ))
    }

    /// Rename a file, directory or symlink, or remove it, while it has the name
    /// that the change says. Returns once this node has applied that (I-V2). A
    /// change that had no answer can be sent again under its id, with the same
    /// `sends`.
    ///
    /// # Errors
    /// `NotFound`: it has another name or none. `AlreadyExists`: a directory
    /// and a file do not replace each other. `ServiceUnavailable`: whether it
    /// was made is not known.
    ///
    /// Default: refused, as nothing would move the name.
    async fn change_name(
        &self,
        who: &Requester,
        change: NamedChange,
        sends: &Sends,
    ) -> Result<(), GatewayError> {
        let _ = (who, change, sends);
        Err(GatewayError::OperationNotSupported(
            "this gateway cannot change a name".into(),
        ))
    }

    /// Whether the log has made or refused this change: a write or a create by
    /// its object's id, or a [`NamedChange`]. `None`: this node has not judged
    /// it (yet), or no longer knows.
    fn outcome(&self, change: uuid::Uuid) -> Option<bool> {
        let _ = change;
        None
    }

    /// The memory for files that clients have written to and that are not
    /// stored yet. A server has one for all of them; a client has none.
    fn write_memory(&self) -> std::sync::Arc<crate::write_memory::WriteMemory> {
        crate::write_memory::WriteMemory::new(u64::MAX)
    }

    /// Enumerate the named objects in a namespace, optionally filtered by `prefix`. S3 LIST returns
    /// these alphabetically by name.
    ///
    /// Default: empty list.
    async fn list_named(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        prefix: Option<&str>,
    ) -> Result<Vec<ListedObject>, GatewayError> {
        let _ = (who, namespace_id, prefix);
        Ok(Vec::new())
    }

    /// What a file id or a name leads to now, after the read floor of `surface`.
    /// Finds directories and symlinks too. `None`: it does not exist, or no
    /// longer, or `who` may not know of it.
    ///
    /// # Errors
    /// `ServiceUnavailable`: this node does not know yet. `AccessDenied`: `who` has
    /// no right to what the answer `tells`.
    async fn file_now(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: FileRef<'_>,
        surface: ReadSurface,
        tells: Tells,
    ) -> Result<Option<FileNow>, GatewayError> {
        let _ = (who, namespace_id, which, surface, tells);
        Ok(None)
    }

    /// The rights list of a file or a directory. `None`: it is not there, or `who` may
    /// not know of it.
    ///
    /// # Errors
    /// `AccessDenied`. `OperationNotSupported`: this gateway keeps none.
    /// `ServiceUnavailable`: this node does not know.
    async fn file_list(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: FileRef<'_>,
    ) -> Result<Option<FileList>, GatewayError> {
        let _ = (who, namespace_id, which);
        Err(no_lists())
    }

    /// Change the rights list, mode, owner or group of a file or a directory, and
    /// return once this node has applied that. A change that had no answer can be asked
    /// for again with the same `request`, which nobody else can name: if it was made, and
    /// nobody has changed the rights since, that is the answer. Else it is a new one, and
    /// a mode, an owner or a group takes the place of what the other one set.
    ///
    /// # Errors
    /// `AccessDenied`. `NotFound`. `RightsChanged`: the list is another one than the
    /// caller saw. `InvalidArgument`: what is wrong with the list. `RightsListFull`.
    /// `OperationNotSupported`: this gateway keeps none. `ServiceUnavailable`: whether
    /// it was made is not known.
    async fn change_file_rights(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: FileRef<'_>,
        new: NewRights,
        request: Option<[u8; 8]>,
    ) -> Result<RightsChange, GatewayError> {
        let _ = (who, namespace_id, which, new, request);
        Err(no_lists())
    }

    /// What `who` may do with a file or a directory, and what its list shows of itself
    /// ([`FileNow::view`]), for a caller that has met the
    /// read floor. The name of the namespace's root is empty. For a directory,
    /// `Delete` says whether they may remove what gets its rights from it. `None`: it
    /// is not there, or they may not know of it.
    ///
    /// # Errors
    /// `ServiceUnavailable`: this node does not know. `AccessDenied`: they may not see
    /// its attributes, and may know that it is there.
    async fn file_rights(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: FileRef<'_>,
    ) -> Result<Option<(Rights, Option<View>)>, GatewayError> {
        let _ = (who, namespace_id, which);
        Ok(None)
    }

    /// What is in a directory, `None` for the namespace's root, as far as `who` may
    /// see it. The caller has met the read floor. The answer is `None` if it is not
    /// there, or if they may not know of it.
    ///
    /// # Errors
    /// `ServiceUnavailable`: this node does not know. `AccessDenied`: they may not
    /// list it, and may know that it is there.
    async fn list_directory(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        directory: Option<CompositionId>,
    ) -> Result<Option<Directory>, GatewayError> {
        let _ = (who, namespace_id, directory);
        Ok(None)
    }

    /// All that has a name, whoever may see it: for the server itself, which shows
    /// it to nobody but the tenant's admin.
    async fn list_files(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<Vec<ListedFile>, GatewayError> {
        let _ = (who, namespace_id);
        Ok(Vec::new())
    }

    /// Make a directory or a symlink. Returns once the log has it, so every
    /// node has it and a restart keeps it (I-V2).
    ///
    /// # Errors
    /// `AlreadyExists`: something had the name when the log reached this.
    ///
    /// Default: refused.
    async fn create_node(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
        node: NodeCreate,
    ) -> Result<CompositionId, GatewayError> {
        let _ = (who, namespace_id, name, node);
        Err(GatewayError::OperationNotSupported(
            "this gateway makes no directories".into(),
        ))
    }

    /// Start the multipart upload of the object `name` into a namespace of
    /// `who`.
    ///
    /// # Errors
    /// `NamespaceNotFound` also if the namespace is another tenant's.
    async fn start_multipart(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<Upload, GatewayError> {
        let _ = (who, namespace_id, name);
        Err(GatewayError::OperationNotSupported(
            "multipart not supported".into(),
        ))
    }

    /// Upload a part of a multipart upload. Returns part `ETag`.
    async fn upload_part(
        &self,
        upload: &Upload,
        part_number: u32,
        data: &[u8],
    ) -> Result<String, GatewayError> {
        let _ = (upload, part_number, data);
        Err(GatewayError::OperationNotSupported(
            "multipart not supported".into(),
        ))
    }

    /// Complete a multipart upload. Returns composition ID.
    ///
    /// The object gets the name that the upload was started for. `name` is
    /// the one that the caller says, if its protocol says it again (S3): with
    /// another one there is no such upload.
    ///
    /// The object has the parts in `parts` and no others; without a list, all
    /// that were uploaded.
    ///
    /// # Errors
    /// `InvalidArgument` if the upload does not have a listed part with that
    /// `ETag`, or the numbers do not ascend.
    async fn complete_parts(
        &self,
        upload: &Upload,
        name: Option<&str>,
        parts: Option<&[ListedPart]>,
    ) -> Result<CompositionId, GatewayError> {
        let _ = (upload, name, parts);
        Err(GatewayError::OperationNotSupported(
            "multipart not supported".into(),
        ))
    }

    /// [`Self::complete_parts`] with all parts that were uploaded.
    async fn complete_multipart(
        &self,
        upload: &Upload,
        name: Option<&str>,
    ) -> Result<CompositionId, GatewayError> {
        self.complete_parts(upload, name, None).await
    }

    /// Abort a multipart upload.
    async fn abort_multipart(&self, upload: &Upload) -> Result<(), GatewayError> {
        let _ = upload;
        Err(GatewayError::OperationNotSupported(
            "multipart not supported".into(),
        ))
    }

    /// I-V3: wait until this node's composition store has applied the
    /// shard leader's read barrier for every shard of `namespace_id`, so a
    /// POSIX read here sees every write acknowledged before it began, on
    /// any node. NFS calls it before LOOKUP, GETATTR and READDIR; a
    /// `ReadSurface::Posix` read calls it itself.
    ///
    /// Default: no floor (gateways that serve no POSIX surface).
    ///
    /// # Errors
    /// [`GatewayError::ServiceUnavailable`] when the floor is not reached
    /// within the read retry budget (NFS answers `NFS4ERR_DELAY`).
    async fn posix_read_floor(&self, namespace_id: NamespaceId) -> Result<(), GatewayError> {
        let _ = namespace_id;
        Ok(())
    }

    /// [`Self::posix_read_floor`] for a request that names its tenant and its
    /// namespace (I-T1): another tenant's namespace is answered as one that
    /// does not exist, before anything is waited for or remembered.
    ///
    /// # Errors
    /// [`GatewayError::NamespaceNotFound`], and as the floor.
    async fn posix_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        let _ = who;
        self.posix_read_floor(namespace_id).await
    }

    /// The same with the floor of an object read (`I-CS2`) alone, for an answer that may be as old
    /// as that. By default the stricter one.
    ///
    /// # Errors
    /// As [`Self::posix_namespace`].
    async fn object_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        self.posix_namespace(who, namespace_id).await
    }

    /// I-V5: wait until this node's store covers every write acknowledged
    /// before now in `namespace_id`, on any node. A read that presents a
    /// perspective sequence meets this first; whatever the sequence is, the
    /// writes it stands for were acknowledged before the read.
    ///
    /// # Errors
    /// [`GatewayError::ServiceUnavailable`] when the floor is not reached
    /// within the read retry budget. By default
    /// [`GatewayError::OperationNotSupported`]: a gateway without the floor
    /// must not answer as if it had met it.
    async fn presented_read_floor(&self, namespace_id: NamespaceId) -> Result<(), GatewayError> {
        let _ = namespace_id;
        Err(GatewayError::OperationNotSupported(
            "reads that present a perspective sequence".into(),
        ))
    }

    /// I-V5: a perspective sequence at or above that of every write this
    /// node has acknowledged. `None` by default: nothing to hand out.
    fn perspective_now(&self) -> Option<kiseki_log::intent::PerspectiveSeq> {
        None
    }

    /// I-V5, ADR-047 §1: order every write this node takes from here on
    /// after `seq`, which its client presented. Without it a node whose
    /// clock is behind would give a client's overwrite a lower sequence than
    /// the write it replaces, and the older one would win.
    ///
    /// # Errors
    /// [`GatewayError::ServiceUnavailable`] when `seq` is further ahead of
    /// this node's clock than healthy nodes differ. By default
    /// [`GatewayError::OperationNotSupported`].
    fn observe_perspective(
        &self,
        seq: kiseki_log::intent::PerspectiveSeq,
    ) -> Result<(), GatewayError> {
        let _ = seq;
        Err(GatewayError::OperationNotSupported(
            "writes that present a perspective sequence".into(),
        ))
    }

    /// I-L7: whether this node can read the object names of `namespace_id`
    /// now. A surface that keeps names in memory asks before it answers
    /// from them, so they end with the tenant's keys.
    ///
    /// Default: yes (gateways that seal nothing).
    ///
    /// # Errors
    /// [`GatewayError::ServiceUnavailable`] without the tenant's key,
    /// [`GatewayError::TenantShredded`] once there is none.
    async fn names_readable(&self, namespace_id: NamespaceId) -> Result<(), GatewayError> {
        let _ = namespace_id;
        Ok(())
    }

    /// I-CC12: whether `who` still has its keys, for a client that
    /// caches its plaintext (ADR-031 §7).
    ///
    /// Default: unknown. A client that never gets an answer drops its cache
    /// at its disconnect limit.
    ///
    /// # Errors
    /// [`GatewayError::ServiceUnavailable`] when nobody can tell.
    async fn tenant_key_state(&self, who: &Requester) -> Result<TenantKeyState, GatewayError> {
        let _ = who;
        Err(GatewayError::ServiceUnavailable(
            "this gateway cannot tell the state of a tenant's key".into(),
        ))
    }

    /// `I-Acc6`: what stands for `who` in a client's cache, or for the certificate that calls itself
    /// `certificate` if `who` is nobody in particular (ADR-031 §12 K8).
    ///
    /// # Errors
    /// [`GatewayError::ServiceUnavailable`] without the tenant's keys.
    async fn cache_owner(
        &self,
        who: &Requester,
        certificate: &str,
    ) -> Result<[u8; 16], GatewayError> {
        let _ = (who, certificate);
        Err(GatewayError::ServiceUnavailable(
            "this gateway has no keys of a tenant".into(),
        ))
    }

    /// Make a namespace that `who` calls `name`, and gets the list of (ADR-059 D8).
    ///
    /// # Errors
    /// [`GatewayError::AccessDenied`]; [`GatewayError::PreconditionFailed`] if there
    /// is one already, whoever has it.
    async fn make_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<(), GatewayError> {
        let _ = (who, namespace_id, name);
        Err(GatewayError::OperationNotSupported(
            "this gateway makes no namespaces".into(),
        ))
    }

    /// Keep the namespace as it is now, for reads that name the pin (`I-V4`, ADR-060).
    /// Without `ttl_ms` it holds for a minute.
    ///
    /// # Errors
    /// [`GatewayError::OperationNotSupported`]: this server has none.
    /// [`GatewayError::PreconditionFailed`]: this namespace takes none.
    /// [`GatewayError::InsufficientStorage`]: there are too many. And as
    /// [`Self::see_namespace`].
    async fn make_pin(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        ttl_ms: Option<u64>,
    ) -> Result<MadePin, GatewayError> {
        let _ = (who, namespace_id, ttl_ms);
        Err(no_pins())
    }

    /// End a pin before its time. One that is over already is no error.
    ///
    /// # Errors
    /// As [`Self::make_pin`]. [`GatewayError::ServiceUnavailable`]: not every shard has
    /// answered; the pin ends by its time.
    async fn release_pin(&self, who: &Requester, by: ByPin) -> Result<(), GatewayError> {
        let _ = (who, by);
        Err(no_pins())
    }

    /// Get, keep or give back the lease `id` on a file (`I-NG10`). Whether `who` may have one
    /// is for the caller to see. Sent again with the same id, it is the same request.
    ///
    /// # Errors
    /// [`GatewayError::NotFound`]: there is no such file.
    /// [`GatewayError::ServiceUnavailable`]: what was asked for may be done all the same.
    /// [`GatewayError::OperationNotSupported`]: this server has no leases.
    async fn change_lease(
        &self,
        who: &Requester,
        file: LeasedFile,
        id: uuid::Uuid,
        wish: LeaseWish,
    ) -> Result<LeaseSaid, GatewayError> {
        let _ = (who, file, id, wish);
        Err(no_leases())
    }

    /// Whether these are the leases of their files now, as their shards' leaders say
    /// (`I-NG12`).
    ///
    /// # Errors
    /// [`GatewayError::LeaseFenced`]: one is not. Else as [`Self::change_lease`].
    async fn judge_leases(
        &self,
        who: &Requester,
        proofs: &[LeaseProof],
    ) -> Result<(), GatewayError> {
        let _ = (who, proofs);
        Err(no_leases())
    }

    /// The object as the pin has it, and which one it is.
    ///
    /// # Errors
    /// As [`Self::read`]. [`GatewayError::PreconditionFailed`]: the pin is over.
    async fn read_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
        (offset, length): (u64, u64),
    ) -> Result<(CompositionId, ReadResponse), GatewayError> {
        let _ = (who, by, which, offset, length);
        Err(no_pins())
    }

    /// As [`Self::attributes`], as the pin has it, and which object it is.
    ///
    /// # Errors
    /// As [`Self::read_pinned`].
    async fn attributes_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
    ) -> Result<(CompositionId, ObjectAttributes), GatewayError> {
        let _ = (who, by, which);
        Err(no_pins())
    }

    /// As [`Self::list_named`], as the pin has it.
    ///
    /// # Errors
    /// As [`Self::read_pinned`].
    async fn list_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        prefix: &str,
    ) -> Result<Vec<ListedObject>, GatewayError> {
        let _ = (who, by, prefix);
        Err(no_pins())
    }

    /// Whether the namespace is there, for `who` (ADR-059 D6). One that they may not
    /// know of is answered as one that is not there.
    ///
    /// # Errors
    /// [`GatewayError::NamespaceNotFound`], and as the floor of a read.
    async fn see_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        self.posix_namespace(who, namespace_id).await
    }

    /// What the namespaces of the tenant are called that `who` may know of. One that
    /// no requester made, but an operator, has no name here.
    ///
    /// # Errors
    /// [`GatewayError::ServiceUnavailable`] when nobody can tell.
    async fn namespace_names(&self, who: &Requester) -> Result<Vec<String>, GatewayError> {
        let _ = who;
        Err(GatewayError::OperationNotSupported(
            "this gateway does not know the names of namespaces".into(),
        ))
    }

    /// Remove a namespace. Nothing can, yet: whoever may is told so.
    ///
    /// # Errors
    /// [`GatewayError::NamespaceNotFound`], [`GatewayError::AccessDenied`],
    /// [`GatewayError::OperationNotSupported`].
    async fn remove_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        let _ = (who, namespace_id);
        Err(GatewayError::OperationNotSupported(
            "a namespace cannot be removed yet".into(),
        ))
    }

    /// The policy of a namespace, for `who` has the right to change its rights (ADR-059
    /// D9). `None`: it has none.
    ///
    /// # Errors
    /// [`GatewayError::NamespaceNotFound`], [`GatewayError::AccessDenied`],
    /// [`GatewayError::OperationNotSupported`] where none can be.
    async fn namespace_policy(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<Option<Policy>, GatewayError> {
        let _ = (who, namespace_id);
        Err(GatewayError::OperationNotSupported(
            "this gateway keeps no policies".into(),
        ))
    }

    /// Give a namespace this policy, or none. The answer is what whoever wrote it should
    /// know, or empty.
    ///
    /// # Errors
    /// As [`Self::namespace_policy`]. [`GatewayError::InvalidArgument`]: something in it is
    /// not understood, and what. [`GatewayError::ServiceUnavailable`]: it is not confirmed.
    async fn change_namespace_policy(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        policy: AskedPolicy<'_>,
    ) -> Result<String, GatewayError> {
        let _ = (who, namespace_id, policy);
        Err(GatewayError::OperationNotSupported(
            "this gateway keeps no policies".into(),
        ))
    }
}

/// Blanket impl: `Arc<G>` delegates to `G` via deref.
#[async_trait::async_trait]
impl<G: GatewayOps + ?Sized> GatewayOps for std::sync::Arc<G> {
    async fn identity(&self, tenant: OrgId, token: &str) -> Result<Identity, GatewayError> {
        (**self).identity(tenant, token).await
    }
    async fn fsync_pending(&self) -> Result<(), GatewayError> {
        (**self).fsync_pending().await
    }
    async fn read(&self, req: ReadRequest) -> Result<ReadResponse, GatewayError> {
        (**self).read(req).await
    }
    async fn read_sealed(
        &self,
        req: ReadRequest,
        has_room: HasRoom<'_>,
    ) -> Result<SealedPart, GatewayError> {
        (**self).read_sealed(req, has_room).await
    }
    async fn write(&self, req: WriteRequest) -> Result<WriteResponse, GatewayError> {
        (**self).write(req).await
    }
    fn take_edit(
        &self,
        who: &Requester,
        file: CompositionId,
    ) -> Result<Option<Taken>, GatewayError> {
        (**self).take_edit(who, file)
    }
    async fn room_for_file(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        room: Option<Arc<Room>>,
        stored: u64,
        len: u64,
    ) -> Result<Option<Arc<Room>>, GatewayError> {
        let room = (**self).room_for_file(who, namespace_id, room, stored, len);
        room.await
    }
    async fn write_with_forwarding(
        &self,
        req: WriteRequest,
    ) -> Result<WriteResponse, GatewayError> {
        (**self).write_with_forwarding(req).await
    }
    async fn list(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<Vec<(CompositionId, u64)>, GatewayError> {
        (**self).list(who, namespace_id).await
    }
    async fn attributes(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
    ) -> Result<ObjectAttributes, GatewayError> {
        (**self).attributes(who, namespace_id, composition_id).await
    }
    async fn delete(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
    ) -> Result<(), GatewayError> {
        (**self).delete(who, namespace_id, composition_id).await
    }
    async fn start_multipart(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<Upload, GatewayError> {
        (**self).start_multipart(who, namespace_id, name).await
    }
    async fn upload_part(
        &self,
        upload: &Upload,
        part_number: u32,
        data: &[u8],
    ) -> Result<String, GatewayError> {
        (**self).upload_part(upload, part_number, data).await
    }
    async fn complete_parts(
        &self,
        upload: &Upload,
        name: Option<&str>,
        parts: Option<&[ListedPart]>,
    ) -> Result<CompositionId, GatewayError> {
        (**self).complete_parts(upload, name, parts).await
    }
    async fn abort_multipart(&self, upload: &Upload) -> Result<(), GatewayError> {
        (**self).abort_multipart(upload).await
    }
    async fn make_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<(), GatewayError> {
        (**self).make_namespace(who, namespace_id, name).await
    }
    async fn see_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        (**self).see_namespace(who, namespace_id).await
    }
    async fn make_pin(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        ttl_ms: Option<u64>,
    ) -> Result<MadePin, GatewayError> {
        (**self).make_pin(who, namespace_id, ttl_ms).await
    }
    async fn release_pin(&self, who: &Requester, by: ByPin) -> Result<(), GatewayError> {
        (**self).release_pin(who, by).await
    }
    async fn change_lease(
        &self,
        who: &Requester,
        file: LeasedFile,
        id: uuid::Uuid,
        wish: LeaseWish,
    ) -> Result<LeaseSaid, GatewayError> {
        (**self).change_lease(who, file, id, wish).await
    }
    async fn judge_leases(
        &self,
        who: &Requester,
        proofs: &[LeaseProof],
    ) -> Result<(), GatewayError> {
        (**self).judge_leases(who, proofs).await
    }
    async fn read_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
        part: (u64, u64),
    ) -> Result<(CompositionId, ReadResponse), GatewayError> {
        (**self).read_pinned(who, by, which, part).await
    }
    async fn attributes_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
    ) -> Result<(CompositionId, ObjectAttributes), GatewayError> {
        (**self).attributes_pinned(who, by, which).await
    }
    async fn list_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        prefix: &str,
    ) -> Result<Vec<ListedObject>, GatewayError> {
        (**self).list_pinned(who, by, prefix).await
    }
    async fn namespace_names(&self, who: &Requester) -> Result<Vec<String>, GatewayError> {
        (**self).namespace_names(who).await
    }
    async fn remove_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        (**self).remove_namespace(who, namespace_id).await
    }
    async fn namespace_policy(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<Option<Policy>, GatewayError> {
        (**self).namespace_policy(who, namespace_id).await
    }
    async fn change_namespace_policy(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        policy: AskedPolicy<'_>,
    ) -> Result<String, GatewayError> {
        (**self)
            .change_namespace_policy(who, namespace_id, policy)
            .await
    }
    async fn tenant_key_state(&self, who: &Requester) -> Result<TenantKeyState, GatewayError> {
        (**self).tenant_key_state(who).await
    }
    async fn cache_owner(
        &self,
        who: &Requester,
        certificate: &str,
    ) -> Result<[u8; 16], GatewayError> {
        (**self).cache_owner(who, certificate).await
    }
    async fn object_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        (**self).object_namespace(who, namespace_id).await
    }
    async fn posix_read_floor(&self, namespace_id: NamespaceId) -> Result<(), GatewayError> {
        (**self).posix_read_floor(namespace_id).await
    }
    async fn posix_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        (**self).posix_namespace(who, namespace_id).await
    }
    async fn presented_read_floor(&self, namespace_id: NamespaceId) -> Result<(), GatewayError> {
        (**self).presented_read_floor(namespace_id).await
    }
    fn perspective_now(&self) -> Option<kiseki_log::intent::PerspectiveSeq> {
        (**self).perspective_now()
    }
    fn observe_perspective(
        &self,
        seq: kiseki_log::intent::PerspectiveSeq,
    ) -> Result<(), GatewayError> {
        (**self).observe_perspective(seq)
    }
    async fn names_readable(&self, namespace_id: NamespaceId) -> Result<(), GatewayError> {
        (**self).names_readable(namespace_id).await
    }
    async fn current_name(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
        surface: ReadSurface,
    ) -> Result<Option<String>, GatewayError> {
        (**self)
            .current_name(who, namespace_id, composition_id, surface)
            .await
    }
    async fn lookup_object_by_name(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<Option<CompositionId>, GatewayError> {
        (**self)
            .lookup_object_by_name(who, namespace_id, name)
            .await
    }
    async fn delete_by_name(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<bool, GatewayError> {
        (**self).delete_by_name(who, namespace_id, name).await
    }
    async fn change_name(
        &self,
        who: &Requester,
        change: NamedChange,
        sends: &Sends,
    ) -> Result<(), GatewayError> {
        (**self).change_name(who, change, sends).await
    }
    fn outcome(&self, change: uuid::Uuid) -> Option<bool> {
        (**self).outcome(change)
    }
    fn write_memory(&self) -> std::sync::Arc<crate::write_memory::WriteMemory> {
        (**self).write_memory()
    }
    async fn list_named(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        prefix: Option<&str>,
    ) -> Result<Vec<ListedObject>, GatewayError> {
        (**self).list_named(who, namespace_id, prefix).await
    }
    async fn file_now(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: FileRef<'_>,
        surface: ReadSurface,
        tells: Tells,
    ) -> Result<Option<FileNow>, GatewayError> {
        (**self)
            .file_now(who, namespace_id, which, surface, tells)
            .await
    }
    async fn file_rights(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: FileRef<'_>,
    ) -> Result<Option<(Rights, Option<View>)>, GatewayError> {
        (**self).file_rights(who, namespace_id, which).await
    }
    async fn file_list(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: FileRef<'_>,
    ) -> Result<Option<FileList>, GatewayError> {
        (**self).file_list(who, namespace_id, which).await
    }
    async fn change_file_rights(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: FileRef<'_>,
        new: NewRights,
        request: Option<[u8; 8]>,
    ) -> Result<RightsChange, GatewayError> {
        (**self)
            .change_file_rights(who, namespace_id, which, new, request)
            .await
    }
    async fn list_directory(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        directory: Option<CompositionId>,
    ) -> Result<Option<Directory>, GatewayError> {
        (**self).list_directory(who, namespace_id, directory).await
    }
    async fn list_files(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<Vec<ListedFile>, GatewayError> {
        (**self).list_files(who, namespace_id).await
    }
    async fn create_node(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
        node: NodeCreate,
    ) -> Result<CompositionId, GatewayError> {
        (**self).create_node(who, namespace_id, name, node).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_common::ids::OrgId;

    /// @lemma I-L16 (ADR-040 D12). A base leads past what a log says. One of another shard does not
    /// matter, unless the change went to a second shard: a merge can bring rows from a third.
    #[test]
    fn a_base_that_came_since_the_first_send_is_noticed() {
        let shard = |n| ShardId(uuid::Uuid::from_u128(n));
        let bases = |of: &[(u128, u64)]| -> HashMap<_, _> {
            of.iter().map(|(n, count)| (shard(*n), *count)).collect()
        };
        let hydration = kiseki_composition::hydration_signal::HydrationSignal::default();
        let send = |sends: &Sends, to, now: &[(u128, u64)]| {
            let seq = || {
                PerspectiveSeq(kiseki_common::time::HybridLogicalClock {
                    physical_ms: 1,
                    logical: 0,
                    node_id: kiseki_common::ids::NodeId(1),
                })
            };
            let keep = || hydration.keep(uuid::Uuid::from_u128(9));
            sends.seq(shard(to), || bases(now), seq, keep);
        };
        let sends = Sends::default();
        assert!(sends.all_judged_here(&bases(&[])), "never sent");
        send(&sends, 1, &[(1, 4)]);
        assert!(sends.all_judged_here(&bases(&[(1, 4), (2, 1)])));
        assert!(!sends.all_judged_here(&bases(&[(1, 5)])));
        // The second shard's base came before the second send, and with it what the first had.
        send(&sends, 2, &[(1, 4), (2, 1)]);
        assert!(!sends.all_judged_here(&bases(&[(1, 4), (2, 1)])));
        assert!(!sends.all_judged_here(&bases(&[(1, 4), (3, 1)])));
        assert!(sends.all_judged_here(&bases(&[(1, 4)])));
    }

    /// I-K9: an object read that took longer than the strictest bound was
    /// found under a name looked up before that. The name may have moved.
    #[cfg(any(feature = "s3", feature = "native"))]
    #[tokio::test]
    async fn a_slow_read_by_name_looks_the_name_up_again() {
        let id = CompositionId(uuid::Uuid::from_u128(1));
        for (slow, looks, found) in [(false, 1, Some(id)), (true, 2, None)] {
            let looked = std::cell::Cell::new(0);
            let lookup = || {
                looked.set(looked.get() + 1);
                let leads_to = (looked.get() == 1).then_some(id);
                async move { Ok(leads_to) }
            };
            let read = |_| async move {
                if slow {
                    tokio::time::sleep(STRICTEST_READ_BOUND).await;
                }
                Ok(())
            };
            let answer = read_named(lookup, read).await.unwrap();
            assert_eq!(answer.map(|(id, ())| id), found);
            assert!(looked.get() >= looks);
        }
    }

    /// ADR-047: only object surfaces (S3, native) may decouple the ack;
    /// POSIX surfaces (NFS, FUSE) must always await the synchronous commit.
    #[test]
    fn write_surface_async_ack_eligibility() {
        assert!(WriteSurface::S3.is_async_ack_eligible());
        assert!(WriteSurface::Native.is_async_ack_eligible());
        assert!(!WriteSurface::Nfs.is_async_ack_eligible());
        assert!(!WriteSurface::Fuse.is_async_ack_eligible());
        // The Default surface is the conservative object surface, S3.
        assert_eq!(WriteSurface::default(), WriteSurface::S3);
    }

    /// RED-first: I-NG5 (idempotency dedup byte-preserve through proxy)
    /// requires `WriteRequest` to carry the request's
    /// `ControlFields.idempotency_key`. Audit finding `I-NG5` in
    /// `specs/findings/2026-05-15-gate2-audit.md` calls this out as
    /// DEFERRED — the internal `WriteRequest` doesn't have the field, so
    /// the wire-level proxy can't preserve it byte-for-byte. Without
    /// the key on `WriteRequest`, retries through a different node will
    /// commit twice instead of dedup-short-circuiting on the leader.
    #[test]
    fn write_request_carries_idempotency_key() {
        let req = WriteRequest {
            who: Requester::unidentified(OrgId(uuid::Uuid::nil())),
            namespace_id: NamespaceId(uuid::Uuid::nil()),
            data: b"payload".to_vec(),
            name: Some("k".into()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: Some(vec![0xAB; 16]),
            comp_id_override: None,
            tier: None,
            surface: WriteSurface::S3,
            continues: None,
            content_type: None,
        };
        let cloned = req.clone();
        assert_eq!(
            cloned.idempotency_key,
            Some(vec![0xAB; 16]),
            "idempotency_key MUST survive a clone"
        );
    }
}
