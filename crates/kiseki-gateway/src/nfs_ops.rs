//! Shared NFS operations — used by both NFSv3 and NFSv4.2 dispatchers.
//!
//! Maps NFS file handles to compositions, provides stat/readdir, and
//! delegates read/write to `NfsGateway<GatewayOps>`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use aws_lc_rs::digest;
use futures::StreamExt;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::view::{group, owner, View};
use kiseki_common::rights::{Requester, Right, Rights, Whose};
use kiseki_composition::node::{NameCondition, NamedChange, NodeCreate, NodeKind};
use kiseki_composition::room::Room as QuotaRoom;
use kiseki_log::leases::{LeaseId, LeaseProof, TakenBefore};

use crate::error::GatewayError;
use crate::mem_gateway::quota_on_record;
use crate::nfs::{NfsGateway, NfsReadRequest, NfsReadResponse, NfsWriteRequest, NfsWriteResponse};
use crate::nfs4_acl::{self, Ace};
use crate::nfs4_server::SessionManager;
use crate::nfs4_state::{By, Way};
use crate::nfs_dir::{parent_of, NameLocks, NamesLocked};
use crate::nfs_recording::NfsEdges;
use crate::ops::{
    Directory, FileList, FileNow, FileRef, GatewayOps, NewRights, NextVersion, ReadSurface,
    RightsChange, Sends, Tells, Wants, FIND_TRIES,
};
use crate::write_memory::{no_room, Full, Patience, Room, Wanted, WriteMemory};
use kiseki_common::locks::LockOrDie;

/// NFS file handle — 32-byte opaque identifier.
pub type FileHandle = [u8; 32];

/// File type for NFS attributes.
///
/// Maps to NFSv3 ftype3 / NFSv4 nfs_ftype4 wire encodings:
///   Regular   → NF3REG (1) / NF4REG (1)
///   Directory → NF3DIR (2) / NF4DIR (2)
///   Symlink   → NF3LNK (5) / NF4LNK (5)
///
/// Without `Symlink` a client calls READ on a symlink instead of READLINK
/// (#53).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Regular,
    Directory,
    Symlink,
}

/// NFS file attributes (subset shared by v3 and v4).
#[derive(Debug, Clone)]
pub struct NfsAttrs {
    pub file_type: FileType,
    pub size: u64,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    /// Whose it is, by the rights list that the mode is from. `None`: this server has
    /// none.
    pub view: Option<View>,
    pub fileid: u64,
    /// Another number whenever the file holds something else.
    pub version: u64,
    /// The same, and whenever its rights are others.
    pub change: u64,
    /// When it was last written, since 1970: mtime and ctime. A client keeps
    /// what it has cached of a file while this is the same.
    pub modified: Duration,
}

/// What a handle leads to. A handle says all there is to know, so it means the
/// same on every node and after a restart: the id of a file, of a directory or
/// of a symlink, which it keeps when it is overwritten or renamed. A client can
/// make one up. It reaches nothing that a LOOKUP would not: tenant and
/// namespace are the server's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandleKind {
    /// The parent of the namespace root, from `PUTROOTFH`. It has the names of
    /// the root, and `default`, which is the root.
    PseudoRoot,
    /// The namespace root.
    Root,
    /// See [`FileNow::file`].
    File(CompositionId),
    /// As [`Self::File`].
    Directory(CompositionId),
    /// As [`Self::File`].
    Symlink(CompositionId),
}

/// The byte after the id.
const FILE_MARK: u8 = 0;
const ROOT_MARK: u8 = 0xFF;
const DIRECTORY_MARK: u8 = 0xFE;
const SYMLINK_MARK: u8 = 0xFC;

/// Its number differs from the root's, or the kernel sees a loop in the path
/// (Phase 15c.2).
const PSEUDO_ROOT: FileHandle = [0xFD; 32];

fn marked_handle(id: uuid::Uuid, mark: u8) -> FileHandle {
    let mut fh = [0u8; 32];
    fh[..16].copy_from_slice(id.as_bytes());
    fh[16] = mark;
    fh
}

/// The handle of a file.
#[must_use]
pub fn file_handle(file: CompositionId) -> FileHandle {
    marked_handle(file.0, FILE_MARK)
}

/// Makes and reads the handles of a namespace.
pub struct Handles {
    namespace_id: NamespaceId,
}

impl Handles {
    /// What `PUTROOTFH` returns.
    pub fn pseudo_root_handle(&self) -> FileHandle {
        PSEUDO_ROOT
    }

    /// The handle of the namespace root.
    pub fn root_handle(&self) -> FileHandle {
        marked_handle(self.namespace_id.0, ROOT_MARK)
    }

    /// What `fh` leads to, if a server can have made it.
    pub fn kind(&self, fh: &FileHandle) -> Option<HandleKind> {
        if *fh == PSEUDO_ROOT {
            return Some(HandleKind::PseudoRoot);
        }
        let mut id = [0u8; 16];
        id.copy_from_slice(&fh[..16]);
        let id = CompositionId(uuid::Uuid::from_bytes(id));
        if id.0.is_nil() || fh[17..] != [0; 15] {
            return None;
        }
        match fh[16] {
            FILE_MARK => Some(HandleKind::File(id)),
            DIRECTORY_MARK => Some(HandleKind::Directory(id)),
            SYMLINK_MARK => Some(HandleKind::Symlink(id)),
            ROOT_MARK if id.0 == self.namespace_id.0 => Some(HandleKind::Root),
            _ => None,
        }
    }

    /// Is this the parent of the namespace root?
    pub fn is_pseudo_root(&self, fh: &FileHandle) -> bool {
        *fh == PSEUDO_ROOT
    }

    /// Is this handle a symbolic link?
    pub fn is_symlink(&self, fh: &FileHandle) -> bool {
        matches!(self.kind(fh), Some(HandleKind::Symlink(_)))
    }

    /// Is this handle a directory, a root included?
    pub fn is_directory(&self, fh: &FileHandle) -> bool {
        use HandleKind::{Directory, PseudoRoot, Root};
        matches!(self.kind(fh), Some(PseudoRoot | Root | Directory(_)))
    }
}

/// The file layer of a namespace, as one requester has it (ADR-059 D1).
///
/// What the server remembers is the same for all of them: [`NfsShared`].
///
/// Methods are async-native: they `.await` gateway ops directly
/// instead of `block_on`-ing into a sub-runtime. Lifts NFS PUT from
/// the per-request `block_on` coordination tax (~6 k op/s ceiling)
/// to native-equivalent throughput.
pub struct NfsContext<G: GatewayOps> {
    shared: Arc<NfsShared<G>>,
    who: Requester,
    own_uid: Option<u32>,
    /// How the call came.
    way: Way,
    /// Where each call is recorded.
    edges: Option<NfsEdges>,
    under: Under,
}

/// The leases that a request is made under (ADR-042 §9.1), and which request it is.
#[derive(Clone, Default)]
struct Under {
    proofs: Arc<[LeaseProof]>,
    by: Option<[u8; 8]>,
}

/// Who knows that a file is another one than what was written under a lease was made for.
enum Heard {
    /// Nobody yet.
    NotYet,
    /// Whoever sent this request. If they send it again, they hear the same.
    By(Option<[u8; 8]>),
}

impl<G: GatewayOps> std::ops::Deref for NfsContext<G> {
    type Target = NfsShared<G>;

    fn deref(&self) -> &NfsShared<G> {
        &self.shared
    }
}

/// When a requester's stable edit of a file, by its hash, was stored.
type StoredSince = HashMap<(Whose, CompositionId, Option<LeaseId>, [u8; 32]), Instant>;

/// A file whose mode is still to come, or has just come.
struct MadeBare {
    by: Whose,
    at: Since,
    /// The request that gave it its mode: the client sends that again if it had no answer.
    got: Option<u32>,
}

#[derive(Default)]
struct AllMadeBare {
    files: HashMap<CompositionId, MadeBare>,
    /// When those that wait no longer were taken out.
    swept: Option<Instant>,
}

/// The gateway, and what one server remembers of a namespace, whoever asks.
pub struct NfsShared<G: GatewayOps> {
    pub gateway: NfsGateway<G>,
    pub handles: Handles,
    /// Held by whoever changes what a name leads to, or stores a file.
    names: NameLocks,
    /// Changes of names that were sent and had no answer, by the old and the
    /// new name: the client asks again.
    unanswered: Mutex<HashMap<(Whose, ChangedName), Unanswered>>,
    /// Changes of a file's data that had no answer, and were stored after that by a
    /// flush for something else. By their hash, since when.
    stored_since: Mutex<StoredSince>,
    /// Files that others stored while something written under this lease was held, so that
    /// it was dropped.
    changed_under: Mutex<HashMap<(CompositionId, LeaseId), Heard>>,
    /// Files of which something may be stored or not ([`GatewayError::MayBeStored`]), since when.
    may_be_stored: Mutex<HashMap<CompositionId, Instant>>,
    /// Files made by an exclusive create of NFSv3, which has no room for a mode. The client
    /// sends it next, and it is no `chmod`.
    made_bare: Mutex<AllMadeBare>,
    /// NFSv4 session/state tracker (OPEN, CLOSE, lock stateids).
    pub sessions: Arc<SessionManager>,
    /// Legacy in-memory layout manager (Phase 14). Kept until fully
    /// retired once Phase 15c completes. Phase 15b prefers
    /// `mds_layout_manager` when set.
    pub layouts: Mutex<crate::pnfs::LayoutManager>,
    /// Production MDS layout manager (ADR-038 Phase 15b). When `Some`,
    /// `op_layoutget` and `op_getdeviceinfo` route through this.
    pub mds_layout_manager: Option<Arc<crate::pnfs::MdsLayoutManager>>,
    pub tenant_id: OrgId,
    pub namespace_id: NamespaceId,
    /// What was written to each file and is not stored yet. CLOSE and COMMIT
    /// store it as one object.
    write_buffers: Mutex<HashMap<CompositionId, WriteBuffer>>,
    /// What all of them together may take, those of other namespaces included.
    memory: Arc<WriteMemory>,
    write_verifier: Mutex<WriteVerifier>,
}

/// The answer in `result`, or `None` where the gateway says there is
/// nothing. Every other error is no answer: a node that is behind (I-V3,
/// I-CS2), has no key (I-L7) or cannot read its store does not know.
fn answered<T>(result: Result<T, GatewayError>) -> Result<Option<T>, GatewayError> {
    match result {
        Ok(v) => Ok(Some(v)),
        Err(GatewayError::NotFound(_) | GatewayError::NamespaceNotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

impl<G: GatewayOps> NfsShared<G> {
    /// I-V3: wait for this namespace's POSIX read floor before a name or
    /// attribute is resolved, so a file acked through any surface on any
    /// node is not answered `NOENT` here.
    ///
    /// # Errors
    /// `ServiceUnavailable` when the floor is not reached in time or the
    /// tenant's key is missing (I-L7); the NFS server answers
    /// `NFS4ERR_DELAY` and the client retries. `TenantShredded` is final.
    pub async fn posix_read_floor(&self) -> Result<(), GatewayError> {
        let met = self.gateway.posix_read_floor(self.namespace_id).await;
        self.forget_shredded(&met);
        met
    }

    /// I-L7: whether names may still be read. What this server holds in memory
    /// is in clear, so it ends with the tenant's keys: while a key is only
    /// missing it stays; a shred removes it.
    ///
    /// # Errors
    /// `ServiceUnavailable` or `TenantShredded`.
    pub async fn names_readable(&self) -> Result<(), GatewayError> {
        let readable = self.gateway.names_readable(self.namespace_id).await;
        self.forget_shredded(&readable);
        readable
    }

    /// Whether this server holds names or data in memory.
    pub fn holds_clear_text(&self) -> bool {
        !self.unanswered().is_empty() || !self.buffers().is_empty()
    }

    pub(crate) fn forget_shredded(&self, verdict: &Result<(), GatewayError>) {
        if !matches!(verdict, Err(GatewayError::TenantShredded(_))) {
            return;
        }
        self.unanswered().clear();
        // It can never be stored.
        let mut buffers = self.buffers();
        if !buffers.is_empty() {
            tracing::info!("NFS: tenant shredded; what its clients wrote is gone");
            self.renew_verifier();
            buffers.clear();
        }
    }

    /// The files, as `who` has them.
    ///
    /// # Panics
    /// `who` is of another tenant.
    #[must_use]
    pub fn asked_by(self: &Arc<Self>, who: Requester) -> NfsContext<G> {
        assert_eq!(who.tenant(), self.tenant_id, "another tenant's files");
        NfsContext {
            shared: Arc::clone(self),
            who,
            own_uid: None,
            way: Way::default(),
            edges: None,
            under: Under::default(),
        }
    }

    /// Store what is held of `file`, as a change of whoever wrote it. Whatever
    /// comes of it, the next request says so.
    async fn store_held(self: &Arc<Self>, file: CompositionId) {
        let by = self.buffers().get(&file).map(|b| (b.by.clone(), b.under));
        if let Some((by, under)) = by {
            let writer = self.asked_by(by).with_leases(under.as_slice(), None);
            let _ = writer.store_all(&file_handle(file)).await;
        }
    }

    fn buffers(&self) -> std::sync::MutexGuard<'_, HashMap<CompositionId, WriteBuffer>> {
        self.write_buffers.lock().lock_or_die("nfs_ops.buffers")
    }

    fn may_be_stored(&self) -> std::sync::MutexGuard<'_, HashMap<CompositionId, Instant>> {
        self.may_be_stored
            .lock()
            .lock_or_die("nfs_ops.may_be_stored")
    }

    /// A client can have been held back until now, and must not hear that all is well. One new
    /// verifier does for all files of which that was said for long enough. For the server to call
    /// once in a while only, as each new one has all clients send again what they hold.
    pub(crate) fn end_what_is_not_known(&self) {
        let mut there = self.may_be_stored();
        let before = there.len();
        there.retain(|_, since| since.elapsed() < NOT_KNOWN_FOR);
        if there.len() < before {
            self.renew_verifier();
        }
    }

    /// Before the data goes that a client has to send again.
    fn renew_verifier(&self) {
        *self
            .write_verifier
            .lock()
            .lock_or_die("nfs_ops.write_verifier") = new_write_verifier();
    }

    /// The verifier for WRITE and COMMIT. A WRITE reads it before it writes
    /// and a COMMIT after it stored, so that data that is dropped in between
    /// is noticed.
    pub fn write_verifier(&self) -> WriteVerifier {
        *self
            .write_verifier
            .lock()
            .lock_or_die("nfs_ops.write_verifier")
    }

    /// Store what clients wrote longer ago than `age` and did not commit, so
    /// that it is not held for ever when they are gone.
    pub(crate) async fn store_old(self: &Arc<Self>, age: Duration) {
        let old =
            |(file, b): (&CompositionId, &WriteBuffer)| (b.since.elapsed() >= age).then_some(*file);
        let old: Vec<_> = self.buffers().iter().filter_map(old).collect();
        for file in old {
            self.store_held(file).await;
        }
    }

    /// While a write waits for room: store what is held, oldest first.
    pub(crate) async fn make_room(self: &Arc<Self>) {
        const AT_ONCE: usize = 8;
        let mut held: Vec<_> = {
            let buffers = self.buffers();
            buffers.iter().map(|(file, b)| (b.since, *file)).collect()
        };
        held.sort_unstable_by_key(|(since, _)| *since);
        let store = |(_, file)| async move {
            // One that is locked is being stored, or read.
            if self.names.is_held(&lock_of(file)) {
                return;
            }
            let Some(by) = self.memory.is_wanted_from(self.tenant_id) else {
                return;
            };
            match self.buffers().get_mut(&file) {
                Some(buffer) if buffer.may_go(by) => buffer.room.set_leaving(true),
                _ => return,
            }
            self.store_held(file).await;
            if let Some(buffer) = self.buffers().get_mut(&file) {
                buffer.room.set_leaving(false);
            }
            self.memory.look_again();
        };
        futures::stream::iter(held)
            .for_each_concurrent(AT_ONCE, store)
            .await;
    }

    /// The node's memory for unstored writes.
    pub(crate) fn memory(&self) -> &Arc<WriteMemory> {
        &self.memory
    }

    fn unanswered(&self) -> std::sync::MutexGuard<'_, HashMap<(Whose, ChangedName), Unanswered>> {
        self.unanswered.lock().lock_or_die("nfs_ops.unanswered")
    }

    fn stored_since(&self) -> std::sync::MutexGuard<'_, StoredSince> {
        self.stored_since.lock().lock_or_die("nfs_ops.stored_since")
    }
}

impl<G: GatewayOps> NfsContext<G> {
    /// Create a new NFS context with default (empty) pNFS layout manager.
    pub fn new(gateway: NfsGateway<G>, who: Requester, namespace_id: NamespaceId) -> Self {
        Self::with_storage_nodes(gateway, who, namespace_id, Vec::new())
    }

    /// Create a new NFS context with pNFS storage node addresses.
    pub fn with_storage_nodes(
        gateway: NfsGateway<G>,
        who: Requester,
        namespace_id: NamespaceId,
        storage_nodes: Vec<String>,
    ) -> Self {
        Self::with_storage_nodes_and_mgr(gateway, who, namespace_id, storage_nodes, None)
    }

    /// Phase 15c.4 — same as `with_storage_nodes` plus an optional
    /// production `MdsLayoutManager`. When `Some`, `op_layoutget`
    /// routes through the proper Flex Files encoder
    /// (`op_layoutget_ff`) instead of the legacy FILES-layout stub
    /// fallback. Required for kernel pNFS dispatch to work.
    pub fn with_storage_nodes_and_mgr(
        gateway: NfsGateway<G>,
        who: Requester,
        namespace_id: NamespaceId,
        storage_nodes: Vec<String>,
        mds_layout_manager: Option<Arc<crate::pnfs::MdsLayoutManager>>,
    ) -> Self {
        let shared = NfsShared {
            memory: gateway.write_memory(),
            gateway,
            handles: Handles { namespace_id },
            names: NameLocks::default(),
            unanswered: Mutex::default(),
            stored_since: Mutex::default(),
            made_bare: Mutex::default(),
            sessions: Arc::new(SessionManager::new()),
            layouts: Mutex::new(crate::pnfs::LayoutManager::new(storage_nodes)),
            mds_layout_manager,
            tenant_id: who.tenant(),
            namespace_id,
            write_buffers: Mutex::new(HashMap::new()),
            changed_under: Mutex::new(HashMap::new()),
            may_be_stored: Mutex::default(),
            write_verifier: Mutex::new(new_write_verifier()),
        };
        Self {
            shared: Arc::new(shared),
            who,
            own_uid: None,
            way: Way::default(),
            edges: None,
            under: Under::default(),
        }
    }

    /// The same files, for somebody else of the tenant.
    ///
    /// # Panics
    /// `who` is of another tenant.
    #[must_use]
    pub fn asked_by(&self, who: Requester) -> Self {
        NfsShared::asked_by(&self.shared, who)
    }

    /// The same, for a request that is made under these leases. `by` says which one it is.
    #[must_use]
    pub(crate) fn with_leases(mut self, proofs: &[LeaseProof], by: Option<[u8; 8]>) -> Self {
        self.under = Under {
            proofs: proofs.into(),
            by,
        };
        self
    }

    /// The lease of `file` that the request is made under.
    fn proof_of(&self, file: CompositionId) -> Option<LeaseProof> {
        let mut proofs = self.under.proofs.iter();
        proofs.find(|p| p.file.file == file.0).copied()
    }

    /// Whether the leases of the request are all of these files.
    ///
    /// # Errors
    /// [`GatewayError::FileChanged`]: a name leads to another file by now.
    fn leases_are_of(&self, files: &[Option<CompositionId>]) -> Result<(), GatewayError> {
        let is_there = |p: &LeaseProof| files.contains(&Some(CompositionId(p.file.file)));
        if self.under.proofs.iter().all(is_there) {
            Ok(())
        } else {
            Err(GatewayError::FileChanged)
        }
    }

    /// `I-NG18`: before a repeated request is answered from memory, its leases are looked at.
    /// A file that is gone has none. `made`: whether the refusal is of something that was done.
    async fn still_leased(&self, made: TakenBefore) -> Result<(), GatewayError> {
        for proof in self.under.proofs.iter() {
            let judged = self
                .gateway
                .judge_leases(&self.who, std::slice::from_ref(proof));
            answered(judged.await).map_err(|e| match e {
                GatewayError::LeaseFenced { current, .. } => GatewayError::LeaseFenced {
                    current,
                    taken_before: made,
                },
                e => e,
            })?;
        }
        Ok(())
    }

    /// Whether these are the requester's own writes, under the same lease as now.
    fn is_own(&self, file: CompositionId, buffer: &WriteBuffer) -> bool {
        buffer.by.is_who(&self.who) && buffer.under == self.proof_of(file)
    }

    fn changed_under(&self) -> std::sync::MutexGuard<'_, HashMap<(CompositionId, LeaseId), Heard>> {
        self.changed_under
            .lock()
            .lock_or_die("nfs_ops.changed_under")
    }

    /// Others stored the file, so what was written to it under `lease` is dropped. The lease
    /// is still good, and only this says so.
    fn remember_changed(&self, file: CompositionId, lease: LeaseId) {
        let mut changed = self.changed_under();
        if changed.len() >= MAX_UNANSWERED {
            // Everybody sends again what was not confirmed. Who heard may ask once more: the
            // answer can be lost.
            self.renew_verifier();
            changed.retain(|_, heard| matches!(heard, Heard::NotYet));
            if changed.len() >= MAX_UNANSWERED {
                changed.clear();
            }
        }
        changed.insert((file, lease), Heard::NotYet);
    }

    /// Whether the file is still the one that the holder of the lease read. `tells`: the
    /// answer to this request tells them, and then they may go on.
    ///
    /// # Errors
    /// [`GatewayError::FileChanged`]
    fn changed_meanwhile(&self, file: CompositionId, tells: bool) -> Result<(), GatewayError> {
        let Some(proof) = self.proof_of(file) else {
            return Ok(());
        };
        let mut changed = self.changed_under();
        let Some(heard) = changed.get_mut(&(file, proof.id)) else {
            return Ok(());
        };
        match heard {
            Heard::NotYet if tells => *heard = Heard::By(self.under.by),
            Heard::NotYet => {}
            Heard::By(by) if tells && by.is_some() && *by == self.under.by => {}
            Heard::By(_) => return Ok(()),
        }
        Err(GatewayError::FileChanged)
    }

    /// Every COMMIT of the file says so for a while. Another verifier would have the clients send
    /// it again, over what others made of the file since. And several clients can have written
    /// some of it, which this server cannot tell apart: each has to hear it.
    fn remember_may_be_stored(&self, file: CompositionId) {
        let mut there = self.may_be_stored();
        if there.len() >= MAX_UNANSWERED {
            // Better sent again than taken for stored.
            self.renew_verifier();
            there.clear();
        }
        there.insert(file, Instant::now());
    }

    /// # Errors
    /// [`GatewayError::MayBeStored`]
    fn is_stored(&self, file: CompositionId) -> Result<(), GatewayError> {
        if self.may_be_stored().contains_key(&file) {
            return Err(GatewayError::MayBeStored);
        }
        Ok(())
    }

    /// The same, for a client that calls whoever asks by this number.
    #[must_use]
    pub(crate) fn with_own_uid(mut self, uid: Option<u32>) -> Self {
        self.own_uid = uid;
        self
    }

    /// The same, for a call that came by `way`.
    #[must_use]
    pub(crate) fn with_way(mut self, way: Way) -> Self {
        self.way = way;
        self
    }

    pub(crate) const fn way(&self) -> &Way {
        &self.way
    }

    /// The same, where each call leaves its record at `edges` (`I-NG7`).
    #[must_use]
    pub fn with_recording(mut self, edges: Option<NfsEdges>) -> Self {
        self.edges = edges;
        self
    }

    pub(crate) const fn edges(&self) -> Option<&NfsEdges> {
        self.edges.as_ref()
    }

    /// A change of a name was not carried out, as the tenant asks for more than its quota
    /// (`I-T2`). If it was sent before and may have been made, the client comes with it again.
    /// Goes by what the client named, as to look anything up here would make it wait.
    pub(crate) fn name_held_back(&self, from: (&[u8], &str), to: Option<(&[u8], &str)>) {
        let named =
            |(dir, name)| Some((self.below_the_root(FileHandle::try_from(dir).ok()?), name));
        let (Some(from), to) = (named(from), to.map(named)) else {
            return;
        };
        let is_at =
            |path: &str, dir: Option<FileHandle>, (in_dir, name): (Option<FileHandle>, &str)| {
                // Without a directory it is in the root, or was named by its path.
                let last = path.rsplit_once('/').filter(|_| dir.is_some());
                in_dir == dir && last.map_or(path, |(_, last)| last) == name
            };
        let whose = self.whose();
        for ((own, (old, new)), sent) in self.unanswered().iter_mut() {
            let same_new = match (new, to) {
                (Some(new), Some(Some(to))) => is_at(new, sent.dirs[1], to),
                (None, None) => true,
                _ => false,
            };
            if same_new && *own == whose && is_at(old, sent.dirs[0], from) {
                sent.since.comes_again();
            }
        }
    }

    /// `None` for the root, which has more than one handle.
    fn below_the_root(&self, dir: FileHandle) -> Option<FileHandle> {
        let kind = self.handles.kind(&dir);
        (!matches!(kind, Some(HandleKind::PseudoRoot | HandleKind::Root))).then_some(dir)
    }

    /// The same for the mode of a file that was made without one.
    pub(crate) fn mode_held_back(&self, fh: &[u8]) {
        let file = <[u8; 32]>::try_from(fh).ok();
        let Some(HandleKind::File(file)) = file.and_then(|fh| self.handles.kind(&fh)) else {
            return;
        };
        let files = &mut self.made_bare().files;
        // Once it has a mode, the client's next request has another number and is one like others.
        let few = files.len() <= MAX_UNANSWERED;
        if let Some(made) = files
            .get_mut(&file)
            .filter(|made| few && made.got.is_none())
        {
            if made.by == self.whose() {
                made.at.comes_again();
            }
        }
    }

    /// Who asks, for what the server remembers of them.
    pub(crate) fn by(&self) -> By {
        By::new(self.whose(), self.way.clone())
    }

    /// Whose a file is, to a client that knows people by its own numbers only.
    pub(crate) fn uid_of(&self, attrs: &NfsAttrs) -> u32 {
        let own = self.own_uid.filter(|_| self.belongs(attrs).0 == Some(true));
        own.unwrap_or(attrs.uid)
    }

    /// What all who use these files have together.
    pub const fn shared(&self) -> &Arc<NfsShared<G>> {
        &self.shared
    }

    /// Who asks.
    pub const fn who(&self) -> &Requester {
        &self.who
    }

    /// Get attributes for a file handle.
    pub async fn getattr(&self, fh: &FileHandle) -> Result<NfsAttrs, GatewayError> {
        self.attributes(fh, Tells::Attributes).await
    }

    /// The same for the answer to a change of `fh`, which its maker is told
    /// whatever else they may see.
    pub(crate) async fn getattr_changed(&self, fh: &FileHandle) -> Result<NfsAttrs, GatewayError> {
        self.attributes(fh, Tells::Changed).await
    }

    async fn attributes(&self, fh: &FileHandle, tells: Tells) -> Result<NfsAttrs, GatewayError> {
        let node = |id| self.find(FileRef::Id(id), ReadSurface::PosixFloorMet, tells);
        let now = match self.handles.kind(fh) {
            Some(HandleKind::PseudoRoot | HandleKind::Root) => {
                // Whether there is a namespace is no secret, so that is not looked at.
                let view = match self.rights_and_view(FileRef::Name("")).await {
                    Err(_) if tells == Tells::Changed => None,
                    rights => rights?.and_then(|(_, view)| view),
                };
                return Ok(directory_attrs(fh).seen_as(view, None));
            }
            Some(HandleKind::Directory(id)) => {
                let now = node(id).await?.filter(is_directory);
                return now.map(|now| attrs_of(fh, &now)).ok_or_else(gone);
            }
            Some(HandleKind::Symlink(id)) => {
                let now = node(id).await?;
                now.filter(|n| matches!(n.kind, NodeKind::Symlink(_)))
                    .ok_or_else(gone)?
            }
            // A client does not read a file whose size is 0, so that is the
            // answer only for one that is empty.
            _ => self.opened(fh, ReadSurface::PosixFloorMet, tells).await?,
        };
        Ok(attrs_of(fh, &now))
    }

    /// Read from a file handle, waiting for the I-V3 POSIX read floor.
    pub async fn read(
        &self,
        fh: &FileHandle,
        offset: u64,
        count: u32,
    ) -> Result<NfsReadResponse, GatewayError> {
        self.read_with_surface(fh, offset, count, crate::ops::ReadSurface::Posix)
            .await
    }

    /// Read from a file handle whose caller has already met the I-V3 read
    /// floor (an `NFSv4` COMPOUND checks it once, before its first reading
    /// or mutating op), so the read takes no second barrier.
    pub async fn read_floor_met(
        &self,
        fh: &FileHandle,
        offset: u64,
        count: u32,
    ) -> Result<NfsReadResponse, GatewayError> {
        self.read_with_surface(fh, offset, count, crate::ops::ReadSurface::PosixFloorMet)
            .await
    }

    /// I-V2: a read is answered from the store. What was written to this file is
    /// stored first. Whether there was anything.
    ///
    /// Whoever asks is judged before that (`I-Acc5`): how long it takes, and that it
    /// does not work now, tells of the file.
    async fn store_written(
        &self,
        fh: &FileHandle,
        surface: ReadSurface,
        tells: Tells,
    ) -> Result<bool, GatewayError> {
        if !self.is_held(fh) {
            return Ok(false);
        }
        self.opened(fh, surface, tells).await?;
        self.store_all(fh).await
    }

    /// Whether anything is held of the file.
    fn is_held(&self, fh: &FileHandle) -> bool {
        self.file_of(fh)
            .is_ok_and(|file| self.buffers().contains_key(&file))
    }

    /// Store what is held of the file, for this server: nobody is asked.
    async fn store_all(&self, fh: &FileHandle) -> Result<bool, GatewayError> {
        match self.flush_for(fh, &For::Others).await {
            Ok(stored) => Ok(stored.is_some()),
            Err(e @ GatewayError::ServiceUnavailable(_)) => Err(e),
            Err(e) => {
                // Dropped. Whoever wrote it sees that on COMMIT, and this
                // reader gets what is stored. That there is no such file may be
                // true for that one only.
                tracing::warn!(error = %e, "nfs: buffered writes not stored");
                Ok(true)
            }
        }
    }

    /// What `id` is now, a file, a directory or a symlink, as far as this node
    /// has applied the log; `None` if there is no such thing. For this server: it
    /// tells nobody.
    async fn node(&self, id: CompositionId) -> Result<Option<FileNow>, GatewayError> {
        self.find(FileRef::Id(id), ReadSurface::PosixFloorMet, Tells::Nothing)
            .await
    }

    /// The same, to answer whoever has just made or changed it.
    async fn changed(&self, id: CompositionId) -> Result<Option<FileNow>, GatewayError> {
        self.find(FileRef::Id(id), ReadSurface::PosixFloorMet, Tells::Changed)
            .await
    }

    /// The same by name.
    async fn named(&self, name: &str) -> Result<Option<FileNow>, GatewayError> {
        let which = FileRef::Name(name);
        self.find(which, ReadSurface::PosixFloorMet, Tells::Nothing)
            .await
    }

    /// What has the name, if whoever asks may do this with it. The gateway asks
    /// again when the change is made; this comes before anything else is said.
    async fn named_for(&self, name: &str, wants: Wants) -> Result<Option<FileNow>, GatewayError> {
        let which = FileRef::Name(name);
        self.find(which, ReadSurface::PosixFloorMet, Tells::May(wants))
            .await
    }

    /// Whether whoever asks may do this with what has the id. The request has met
    /// the floor.
    async fn may(&self, id: CompositionId, wants: Wants) -> Result<(), GatewayError> {
        let tells = Tells::May(wants);
        let now = self.find(FileRef::Id(id), ReadSurface::PosixFloorMet, tells);
        now.await?.map(|_| ()).ok_or_else(gone)
    }

    /// The same for what a client has a handle of.
    async fn may_with(&self, fh: &FileHandle, right: Right) -> Result<(), GatewayError> {
        let wants = match right {
            Right::Write => Wants::Write,
            _ => Wants::Read,
        };
        match self.handles.kind(fh) {
            Some(HandleKind::File(id) | HandleKind::Directory(id) | HandleKind::Symlink(id)) => {
                self.may(id, wants).await
            }
            Some(HandleKind::PseudoRoot | HandleKind::Root) => {
                // `None`: there is no namespace yet, and nothing says no.
                let rights = self.rights(FileRef::Name("")).await?;
                let may = rights.is_none_or(|rights| rights.has(right));
                may.then_some(()).ok_or(GatewayError::AccessDenied)
            }
            None => Err(GatewayError::ProtocolError("stale file handle".into())),
        }
    }

    /// Whose the state is that this requester makes.
    pub(crate) fn whose(&self) -> Whose {
        self.who.whose()
    }

    /// Whether whoever asks may lock the file, to write to it or to read it.
    pub(crate) async fn may_lock(&self, fh: &FileHandle, write: bool) -> Result<(), GatewayError> {
        let right = if write { Right::Write } else { Right::Read };
        self.may_with(fh, right).await
    }

    /// The answer to whoever wants to make something where something is. That there
    /// is, they may know if they see it, or if they may make things there.
    async fn taken(&self, name: &str, wants: Wants) -> Result<GatewayError, GatewayError> {
        if !matches!(self.seen_at(name).await, Ok(Some(_))) {
            self.named_for(name, wants).await?;
        }
        Ok(GatewayError::AlreadyExists(name.to_owned()))
    }

    /// What has the name, for whoever asks.
    async fn seen_at(&self, name: &str) -> Result<Option<(FileHandle, NfsAttrs)>, GatewayError> {
        let which = FileRef::Name(name);
        let now = self.find(which, ReadSurface::PosixFloorMet, Tells::Attributes);
        Ok(now.await?.as_ref().map(seen))
    }

    /// What whoever asks may do with it, `None` if it is not there for them.
    async fn rights(&self, which: FileRef<'_>) -> Result<Option<Rights>, GatewayError> {
        let rights = self.rights_and_view(which).await?;
        Ok(rights.map(|(rights, _)| rights))
    }

    /// The same, and whose it is.
    async fn rights_and_view(
        &self,
        which: FileRef<'_>,
    ) -> Result<Option<(Rights, Option<View>)>, GatewayError> {
        let rights = self
            .gateway
            .file_rights(&self.who, self.namespace_id, which);
        Ok(answered(rights.await)?.flatten())
    }

    async fn find(
        &self,
        which: FileRef<'_>,
        surface: ReadSurface,
        tells: Tells,
    ) -> Result<Option<FileNow>, GatewayError> {
        let found = self
            .gateway
            .file_now(&self.who, self.namespace_id, which, surface, tells)
            .await;
        Ok(answered(found)?.flatten())
    }

    /// What an open handle leads to now, after the read floor of `surface`.
    /// Another node or protocol may have overwritten the file, renamed it or
    /// removed it.
    ///
    /// # Errors
    /// `NotFound`: the file is gone. `ProtocolError`: `fh` is not a file's.
    async fn opened(
        &self,
        fh: &FileHandle,
        surface: ReadSurface,
        tells: Tells,
    ) -> Result<FileNow, GatewayError> {
        match self.handles.kind(fh) {
            Some(HandleKind::File(file)) => {
                let now = self.find(FileRef::Id(file), surface, tells).await?;
                // One can be made up from a directory's.
                let now = now.filter(|now| now.kind == NodeKind::File);
                now.ok_or_else(gone)
            }
            Some(_) => Err(GatewayError::ProtocolError("expected file handle".into())),
            None => Err(GatewayError::ProtocolError("stale file handle".into())),
        }
    }

    /// The object that a layout of the file names: a data server reads what
    /// is stored, and only while a name leads to it. `None` if there is no
    /// such object.
    pub(crate) async fn object_for_layout(
        &self,
        fh: &FileHandle,
    ) -> Result<Option<ObjectOf>, GatewayError> {
        // The COMPOUND met the floor before this operation.
        let floor = ReadSurface::PosixFloorMet;
        let stored = self.store_written(fh, floor, Tells::Content).await?;
        let floor = if stored {
            ReadSurface::Posix
        } else {
            ReadSurface::PosixFloorMet
        };
        let now = self.opened(fh, floor, Tells::Content).await?;
        // An empty file has nothing to read, and its first write replaces the
        // object.
        if now.size == 0 {
            return Ok(None);
        }
        Ok(Some((self.namespace_id, self.tenant_id, now.object)))
    }

    async fn read_with_surface(
        &self,
        fh: &FileHandle,
        offset: u64,
        count: u32,
        surface: ReadSurface,
    ) -> Result<NfsReadResponse, GatewayError> {
        let stored = self.store_written(fh, surface, Tells::Content).await?;
        let mut surface = if stored { ReadSurface::Posix } else { surface };
        let mut gone = None;
        for _ in 0..FIND_TRIES {
            // The read of the object asks whether it may.
            let mut now = self.opened(fh, surface, Tells::Nothing).await?;
            surface = ReadSurface::PosixFloorMet;
            if now.size == 0 {
                // The object of an empty file goes when the file is written to, so
                // it is not read. That there is nothing in it is content too.
                now = self.opened(fh, surface, Tells::Content).await?;
            }
            if now.size == 0 {
                return Ok(NfsReadResponse {
                    data: Vec::new(),
                    eof: true,
                });
            }
            let read = self.gateway.read(NfsReadRequest {
                who: self.who.clone(),
                namespace_id: self.namespace_id,
                composition_id: now.object,
                offset,
                count,
                surface,
            });
            match read.await {
                // Replaced since. The file was there all the time (clause (R)).
                Err(GatewayError::NotFound(_)) if gone != Some(now.object) => {
                    gone = Some(now.object);
                }
                answer => return answer,
            }
        }
        Err(GatewayError::ServiceUnavailable(
            "the file keeps changing".into(),
        ))
    }

    /// What a client that keeps what it reads asks for (ADR-031 §12 K2), after the POSIX read
    /// floor. What was written to the file here is stored first. If the file has another version
    /// than `wanted`, the answer has none of its content.
    #[cfg(feature = "native")]
    pub(crate) async fn read_version(
        &self,
        fh: &FileHandle,
        (offset, count): (u64, u32),
        wanted: Option<u64>,
    ) -> Result<OfVersion, GatewayError> {
        let floor = ReadSurface::PosixFloorMet;
        let stored = self.store_written(fh, floor, Tells::Content).await?;
        let mut surface = if stored { ReadSurface::Posix } else { floor };
        let mut gone = None;
        for _ in 0..FIND_TRIES {
            // Asked each time: an answer without content says of which version it is.
            let now = self.opened(fh, surface, Tells::Content).await?;
            surface = floor;
            let version = number(now.object.0.as_bytes());
            // Somebody has written to it since, and that may go with this version or not.
            let version = (!self.is_held(fh)).then_some(version);
            let told = |data| OfVersion {
                version,
                size: now.size,
                data,
            };
            // Also without one: a client would put this beside parts of the version it wants.
            let is_another = wanted.is_some_and(|wanted| version != Some(wanted));
            if is_another || count == 0 || offset >= now.size {
                return Ok(told(Vec::new()));
            }
            let read = self.gateway.read(NfsReadRequest {
                who: self.who.clone(),
                namespace_id: self.namespace_id,
                composition_id: now.object,
                offset,
                count,
                surface,
            });
            match read.await {
                // Replaced since. The file was there all the time (clause (R)).
                Err(GatewayError::NotFound(_)) if gone != Some(now.object) => {
                    gone = Some(now.object);
                }
                read => return Ok(told(read?.data)),
            }
        }
        Err(GatewayError::ServiceUnavailable(
            "the file keeps changing".into(),
        ))
    }

    /// Which version the file has, as an object read may see it (`I-CS2`), and its size. Nothing is
    /// stored for that: `None` if something is held of the file.
    #[cfg(feature = "native")]
    pub(crate) async fn version_now(
        &self,
        fh: &FileHandle,
    ) -> Result<(Option<u64>, u64), GatewayError> {
        let now = self.opened(fh, ReadSurface::Object, Tells::Content).await?;
        let version = number(now.object.0.as_bytes());
        Ok(((!self.is_held(fh)).then_some(version), now.size))
    }

    /// The file that `fh` can change.
    fn file_of(&self, fh: &FileHandle) -> Result<CompositionId, GatewayError> {
        match self.handles.kind(fh) {
            Some(HandleKind::File(file)) => Ok(file),
            Some(_) => Err(GatewayError::InvalidArgument("not a file".into())),
            None => Err(gone()),
        }
    }

    /// Write `data` at `offset`. It is stored by the next
    /// [`Self::flush_writes`].
    ///
    /// # Errors
    /// [`GatewayError::FileTooLarge`] past [`MAX_FILE_BYTES`] or what a tenant
    /// may take of this node's memory, [`GatewayError::ServiceUnavailable`]
    /// when there is no room now, and [`GatewayError::NotFound`] when the file
    /// is gone.
    pub async fn buffer_write(
        &self,
        fh: &FileHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<(), GatewayError> {
        let end = end_of(offset, data)?;
        let file = self.file_of(fh)?;
        // It is asked again when it is stored. The client learns it here, also of a
        // write of nothing: that one is answered as if there were a file.
        self.may(file, Wants::Write).await?;
        if data.is_empty() {
            return Ok(());
        }
        let edit = Edit::Write(end, Cow::Borrowed(data));
        let mut patience = Patience::new(&self.memory, self.tenant_id, file, data.len());
        loop {
            let freed = patience.freed();
            let full = match self.edit_buffered(file, &edit).await {
                Ok(()) => return Ok(()),
                Err(Stop::Full(full)) => full,
                Err(Stop::Failed(e)) => return Err(e),
            };
            patience.wait(full, freed).await?;
        }
    }

    async fn edit_buffered(&self, file: CompositionId, edit: &Edit<'_>) -> Result<(), Stop> {
        let _taken = self.gateway.take_edit(&self.who, file)?;
        if matches!(self.edit_let_in(file, edit).await?, Held::Changed) {
            return Ok(());
        }
        // A flush takes the same lock, so none comes between what is loaded and
        // the buffer it goes into.
        let _file = self.lock_file(file).await;
        self.edit_locked(file, edit).await
    }

    /// WRITE: [`Self::buffer_write`], or stored before the answer if the
    /// client asks for that (`stable` is not 0, RFC 8881 §18.32.3). Returns
    /// how it was committed, `UNSTABLE` or `FILE_SYNC`.
    pub async fn write_at(
        &self,
        fh: &FileHandle,
        offset: u64,
        data: &[u8],
        stable: u32,
    ) -> Result<u32, GatewayError> {
        if stable == 0 {
            self.buffer_write(fh, offset, data).await?;
            return Ok(0);
        }
        let end = end_of(offset, data)?;
        if data.is_empty() {
            self.may(self.file_of(fh)?, Wants::Write).await?;
            self.commit_writes(fh).await?;
        } else {
            let edit = Edit::Write(end, Cow::Borrowed(data));
            self.edit_stored(fh, edit).await?;
        }
        Ok(2)
    }

    /// COMMIT: store what was written to the file, by whomever, on disk.
    ///
    /// # Errors
    /// The data is not safe. [`GatewayError::ServiceUnavailable`]: ask again.
    /// After any other error it is dropped, see [`Self::flush_writes`]. Whoever wrote
    /// nothing of it and may not know of the file is refused, held data or not: the
    /// client may have sent some of it for somebody else, so it is not told that all is
    /// well.
    pub async fn commit_writes(&self, fh: &FileHandle) -> Result<(), GatewayError> {
        if let Some(proof) = self.file_of(fh).ok().and_then(|file| self.proof_of(file)) {
            self.commit_leased(fh, proof).await?;
        } else if self.asks_for_own(fh) {
            self.flush_for(fh, &For::Writer).await?;
        } else if self.file_of(fh).is_ok() {
            let known = self.opened(fh, ReadSurface::Posix, Tells::Attributes);
            if let Err(e) = known.await {
                // Who may only write to it may ask too.
                let writes = matches!(e, GatewayError::AccessDenied | GatewayError::NotFound(_))
                    && self.may_with(fh, Right::Write).await.is_ok();
                if !writes {
                    return Err(e);
                }
            }
            self.flush_of_others(fh).await?;
        }
        if let Ok(file) = self.file_of(fh) {
            self.is_stored(file)?;
        }
        self.gateway.fsync_pending().await
    }

    /// ADR-042 §9.1 L7: confirms what was written under this lease, and nothing else. It is
    /// judged also if nothing is held: a holder that lost the lease must not hear that all is
    /// well.
    async fn commit_leased(&self, fh: &FileHandle, proof: LeaseProof) -> Result<(), GatewayError> {
        let file = self.file_of(fh)?;
        let _file = self.lock_file(file).await;
        self.changed_meanwhile(file, true)?;
        if self.asks_for_own(fh) {
            let stored = self.flush_locked(file, &For::Writer).await;
            self.keep_or_drop(file, &stored);
            self.changed_meanwhile(file, true)?;
            return stored.map(|_| ()).map_err(Self::part_may_be_stored);
        }
        self.may(file, Wants::Write).await?;
        self.gateway.judge_leases(&self.who, &[proof]).await
    }

    /// A flush is refused, and what was written before may have been stored without the holder
    /// being told: for a reader, or to make room. So "it is not done" would be too much.
    fn part_may_be_stored(e: GatewayError) -> GatewayError {
        match e {
            GatewayError::LeaseFenced {
                current,
                taken_before: TakenBefore::No,
            } => GatewayError::LeaseFenced {
                current,
                taken_before: TakenBefore::NotKnown,
            },
            e => e,
        }
    }

    /// Cut the file off at `size`, or fill it with zeros up to there, and
    /// store it: the client sends no COMMIT after this.
    pub async fn set_size(&self, fh: &FileHandle, size: u64) -> Result<(), GatewayError> {
        if size > MAX_FILE_BYTES {
            return Err(GatewayError::FileTooLarge);
        }
        let len = usize::try_from(size).map_err(|_| GatewayError::FileTooLarge)?;
        self.edit_stored(fh, Edit::Size(len)).await
    }

    /// Held while the file's buffer is made or stored.
    async fn lock_file(&self, file: CompositionId) -> NamesLocked<'_> {
        self.names.lock(&lock_of(file)).await
    }

    /// `I-T2`: have what a file that `needs` that length needs more of the tenant's quota, if it has a buffer of
    /// this requester's.
    async fn quota_for(
        &self,
        file: CompositionId,
        needs: impl Fn(u64) -> u64,
    ) -> Result<(), GatewayError> {
        let (room, stored, len) = {
            let buffers = self.buffers();
            let own = buffers.get(&file).filter(|b| self.is_own(file, b));
            let Some(buffer) = own else {
                return Ok(());
            };
            // What is under way comes before this.
            let sent = buffer.sent.as_ref().map(|sent| sent.data.len() as u64);
            (
                buffer.quota.clone(),
                sent.unwrap_or(buffer.stored),
                needs(buffer.data.len() as u64),
            )
        };
        let (who, ns) = (&self.who, self.namespace_id);
        let room = self.gateway.room_for_file(who, ns, room, stored, len);
        room.await.map(|_| ())
    }

    /// What a change that is asked for now is asked for, if the file has a buffer of this requester's.
    fn let_in(&self, file: CompositionId) -> LetIn {
        let buffers = self.buffers();
        let own = buffers.get(&file).filter(|b| self.is_own(file, b));
        own.map_or(LetIn::default(), WriteBuffer::let_in)
    }

    /// [`Self::edit_held`] once the quota lets it.
    async fn edit_let_in(&self, file: CompositionId, edit: &Edit<'_>) -> Result<Held, Stop> {
        // While the quota is asked a flush can take the room along and be done with it, or find
        // that it has to follow another version. Then the answer was about something else.
        loop {
            let asked = self.let_in(file);
            match self.quota_for(file, |size| edit.needs(size)).await {
                Err(GatewayError::QuotaExceeded) if asked != self.let_in(file) => continue,
                let_in => let_in.inspect_err(quota_on_record)?,
            }
            match self.edit_held(file, edit, &asked)? {
                Held::Otherwise => {}
                held => return Ok(held),
            }
        }
    }

    /// Change the file's buffer if there is one of this requester's.
    fn edit_held(&self, file: CompositionId, edit: &Edit<'_>, asked: &LetIn) -> Result<Held, Full> {
        let mut buffers = self.buffers();
        let Some(buffer) = buffers.get_mut(&file) else {
            return Ok(Held::Nothing);
        };
        if buffer.handed_over || !self.is_own(file, buffer) {
            buffer.handed_over = true;
            return Ok(Held::OfOthers);
        }
        if buffer.let_in() != *asked {
            return Ok(Held::Otherwise);
        }
        // With the groups that it was judged by just now.
        buffer.by = self.who.clone();
        buffer.grow(edit)?;
        buffer.apply(edit);
        Ok(Held::Changed)
    }

    /// Change the file's buffer, which starts as what the file holds now, for a
    /// caller that has locked the file. It does not wait for room: the file may
    /// have to be stored for that.
    async fn edit_locked(&self, file: CompositionId, edit: &Edit<'_>) -> Result<(), Stop> {
        let _taken = self.gateway.take_edit(&self.who, file)?;
        match self.edit_let_in(file, edit).await? {
            Held::Changed => return Ok(()),
            Held::Nothing | Held::Otherwise => {}
            Held::OfOthers => {
                // Nobody adds to it now, so this stores all of it, or drops it. The
                // other one may be gone, and somebody may have stored the file since.
                let stored = self.flush_locked(file, &For::Others).await;
                self.keep_or_drop(file, &stored);
                if let Err(e @ GatewayError::ServiceUnavailable(_)) = stored {
                    return Err(e.into());
                }
            }
        }
        self.changed_meanwhile(file, false)?;
        let mut room = self.memory.room(self.tenant_id, file);
        let mut now = self.now(file).await?;
        let (stored, len) = (now.size, edit.needs(now.size));
        room.grow(len)?;
        let (who, ns) = (&self.who, self.namespace_id);
        let quota = self.gateway.room_for_file(who, ns, None, stored, len);
        let quota = quota.await.inspect_err(quota_on_record)?;
        now.size = edit.keeps(now.size);
        let data = self.contents(&now).await?;
        let mut buffer = WriteBuffer::new(self.who.clone(), &now, data, room, edit);
        (buffer.stored, buffer.quota) = (stored, quota);
        buffer.under = self.proof_of(file);
        self.buffers().insert(file, buffer);
        Ok(())
    }

    /// Change the file and store it on disk before this returns. A client that
    /// has no answer, or is told to ask again, sends the same change again; if
    /// that was sent already it is not made anew, or it would undo what others
    /// stored since.
    async fn edit_stored(&self, fh: &FileHandle, edit: Edit<'_>) -> Result<(), GatewayError> {
        let file = self.file_of(fh)?;
        let mut patience = Patience::new(&self.memory, self.tenant_id, file, edit.bytes());
        loop {
            let freed = patience.freed();
            let full = match self.edit_and_flush(file, &edit).await {
                Ok(()) => break,
                Err(Stop::Full(full)) => full,
                Err(Stop::Failed(e)) => return Err(e),
            };
            patience.wait(full, freed).await?;
        }
        drop(patience);
        self.gateway.fsync_pending().await
    }

    async fn edit_and_flush(&self, file: CompositionId, edit: &Edit<'_>) -> Result<(), Stop> {
        let _file = self.lock_file(file).await;
        self.changed_meanwhile(file, true)?;
        if self.stored_since().contains_key(&self.edit_of(file, edit)) {
            self.still_leased(TakenBefore::Yes).await?;
        }
        if self.is_stored_since(file, edit) {
            return Ok(());
        }
        let again = self.buffers().get(&file).is_some_and(|b| {
            let sent = b.sent.as_ref();
            self.is_own(file, b) && sent.is_some_and(|s| s.edit.as_ref() == Some(edit))
        });
        if !again {
            // Before anything of somebody else's is stored for it.
            self.may(file, Wants::Write).await?;
            self.edit_locked(file, edit).await?;
        }
        let who = For::Edit(edit.clone().into_owned());
        let stored = self.flush_locked(file, &who).await;
        self.keep_or_drop(file, &stored);
        self.changed_meanwhile(file, true)?;
        stored?;
        Ok(())
    }

    fn edit_of(
        &self,
        file: CompositionId,
        edit: &Edit<'_>,
    ) -> (Whose, CompositionId, Option<LeaseId>, [u8; 32]) {
        let lease = self.proof_of(file).map(|p| p.id);
        (self.who.whose(), file, lease, edit.hash())
    }

    /// The client was told to ask for the change again, or had no answer, and it is
    /// stored now without that.
    fn remember_stored(&self, file: CompositionId, edit: &Edit<'_>) {
        let mut stored = self.stored_since();
        if stored.len() >= MAX_UNANSWERED {
            stored.retain(|_, since| since.elapsed() < REPEATED_WITHIN);
            let oldest = stored.iter().min_by_key(|(_, since)| **since);
            if let Some(oldest) = oldest.map(|(own, _)| own.clone()) {
                stored.remove(&oldest);
            }
        }
        stored.insert(self.edit_of(file, edit), Instant::now());
    }

    /// Whether this is such a change that is asked for again. Once: the next one
    /// like it is a change of its own.
    fn is_stored_since(&self, file: CompositionId, edit: &Edit<'_>) -> bool {
        let mut stored = self.stored_since();
        if stored.is_empty() {
            return false;
        }
        let since = stored.remove(&self.edit_of(file, edit));
        since.is_some_and(|since| since.elapsed() < REPEATED_WITHIN)
    }

    /// The version of the file to change: it is there, and not too large.
    async fn now(&self, file: CompositionId) -> Result<FileNow, GatewayError> {
        let now = self
            .opened(&file_handle(file), ReadSurface::Posix, Tells::Nothing)
            .await?;
        if now.size > MAX_FILE_BYTES {
            return Err(GatewayError::FileTooLarge);
        }
        Ok(now)
    }

    /// All that this version of a file holds.
    async fn contents(&self, now: &FileNow) -> Result<Vec<u8>, GatewayError> {
        // In parts: each is there twice for a moment.
        const PART: u64 = 64 * 1024 * 1024;
        let size = now.size;
        let mut data = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
        while (data.len() as u64) < size {
            let offset = data.len() as u64;
            let part = self.gateway.read(NfsReadRequest {
                who: self.who.clone(),
                namespace_id: self.namespace_id,
                composition_id: now.object,
                offset,
                count: u32::try_from((size - offset).min(PART)).unwrap_or(u32::MAX),
                surface: ReadSurface::ServersOwn,
            });
            let part = part.await?.data;
            if part.is_empty() {
                // Storing what came so far would cut the file off.
                return Err(GatewayError::Upstream("the file ended early".into()));
            }
            data.extend_from_slice(&part);
        }
        Ok(data)
    }

    /// Whether something is held that this requester wrote. It is asked for now, so it
    /// is stored for its writer.
    fn asks_for_own(&self, fh: &FileHandle) -> bool {
        self.file_of(fh).is_ok_and(|file| {
            let mut buffers = self.buffers();
            let buffer = buffers.get_mut(&file).filter(|b| self.is_own(file, b));
            buffer.map(|b| b.asked = b.writes).is_some()
        })
    }

    /// Store what this requester wrote to the file since it was last stored, as a new
    /// object with all of the file in it. `None` if there was nothing to store.
    ///
    /// # Errors
    /// [`GatewayError::ServiceUnavailable`]: the data is kept, ask again. After
    /// any other error it is dropped: the clients are told by this error or by
    /// a new verifier, and a file is not kept from being read by data that
    /// cannot be stored. [`GatewayError::NotFound`]: the file is gone.
    pub async fn flush_writes(
        &self,
        fh: &FileHandle,
    ) -> Result<Option<NfsWriteResponse>, GatewayError> {
        if !self.asks_for_own(fh) {
            return Ok(None);
        }
        self.flush_for(fh, &For::Writer).await
    }

    /// Of this requester's own nothing waits: it was stored before the other one's
    /// write began. A client that wrote for both and asks as one of them learns of
    /// what is dropped by the verifier.
    async fn flush_of_others(
        &self,
        fh: &FileHandle,
    ) -> Result<Option<NfsWriteResponse>, GatewayError> {
        match self.flush_for(fh, &For::Others).await {
            Err(e) if !matches!(e, GatewayError::ServiceUnavailable(_)) => {
                tracing::debug!(error = %e, "a held write of somebody else was dropped");
                Ok(None)
            }
            stored => stored,
        }
    }

    async fn flush_for(
        &self,
        fh: &FileHandle,
        who: &For,
    ) -> Result<Option<NfsWriteResponse>, GatewayError> {
        let Ok(file) = self.file_of(fh) else {
            return Ok(None);
        };
        if !self.buffers().contains_key(&file) {
            return Ok(None);
        }
        let _file = self.lock_file(file).await;
        let stored = self.flush_locked(file, who).await;
        self.keep_or_drop(file, &stored);
        stored
    }

    /// After a flush: a client that is told to ask again finds its data here.
    /// After any other error it is dropped, and every client that wrote some
    /// of it sees another verifier on its COMMIT, and sends it again; or an error, if it
    /// may be stored.
    fn keep_or_drop<T>(&self, file: CompositionId, stored: &Result<T, GatewayError>) {
        if matches!(stored, Ok(_) | Err(GatewayError::ServiceUnavailable(_))) {
            return;
        }
        let mut buffers = self.buffers();
        if let Some(buffer) = buffers.get(&file) {
            // Of what goes with a lease only its holder has to know, and does: the shard says
            // that it is lost, or this server that the file changed. A new verifier would have
            // all others send again.
            let known = matches!(
                stored,
                Err(GatewayError::LeaseFenced { .. } | GatewayError::FileChanged)
            );
            if matches!(stored, Err(GatewayError::MayBeStored)) {
                self.remember_may_be_stored(file);
            } else if !(buffer.under.is_some() && known) {
                // Before the data goes: a COMMIT that finds none reads this next.
                self.renew_verifier();
            }
            buffers.remove(&file);
        }
    }

    /// [`Self::flush_writes`] for a caller that has locked the file. Whoever that
    /// is, the file is changed by the one who wrote to it.
    async fn flush_locked(
        &self,
        file: CompositionId,
        who: &For,
    ) -> Result<Option<NfsWriteResponse>, GatewayError> {
        let by = (self.buffers().get(&file)).map(|b| (b.by.clone(), b.under, self.is_own(file, b)));
        let Some((by, under, own)) = by else {
            return Ok(None);
        };
        // Somebody else may have begun to write since the writer asked.
        let who = match who {
            For::Writer if !own => &For::Others,
            who => who,
        };
        let writer = self.asked_by(by).with_leases(under.as_slice(), None);
        writer.flush_own(file, who).await
    }

    async fn flush_own(
        &self,
        file: CompositionId,
        who: &For,
    ) -> Result<Option<NfsWriteResponse>, GatewayError> {
        let mut edit = match who {
            For::Edit(edit) => Some(edit.clone()),
            For::Writer | For::Others => None,
        };
        let wanted = self.buffers().get(&file).map_or(0, |b| b.writes);
        let mut last = None;
        let mut refused = 0;
        let began = std::time::Instant::now();
        loop {
            self.ask_anew(file).await?;
            let Some((sent, again)) = self.to_send(file, edit.as_ref()) else {
                break;
            };
            match self.send(file, &sent, again).await {
                Ok(stored) => {
                    if let Some(late) = &sent.edit {
                        if !matches!(who, For::Edit(edit) if edit == late) {
                            self.remember_stored(file, late);
                        }
                    }
                    last = Some(stored);
                }
                // L6: the holder read the file, and wrote what follows from that. So their
                // bytes do not go into another version.
                Err(GatewayError::FileChanged) if self.proof_of(file).is_some() => {
                    if let Some(proof) = self.proof_of(file) {
                        self.remember_changed(file, proof.id);
                    }
                    return Err(GatewayError::FileChanged);
                }
                Err(GatewayError::FileChanged)
                    if refused < MAX_REFUSED && began.elapsed() < MAX_CONTESTED =>
                {
                    refused += 1;
                    match who {
                        // Its writer may be gone, and has written before the
                        // other one stored the file. One that is not gone
                        // sends it again, or asks for it already.
                        For::Others if !self.is_asked_for(file) => {
                            return Err(GatewayError::FileChanged);
                        }
                        For::Edit(edit) => {
                            self.only(file, edit).await?;
                            continue;
                        }
                        _ => self.change_again(file).await?,
                    }
                    edit = edit.or(sent.edit);
                    continue;
                }
                Err(GatewayError::FileChanged) => {
                    let busy = "others keep changing the file";
                    return Err(GatewayError::ServiceUnavailable(busy.into()));
                }
                Err(e) if last.is_some() => return Err(Self::part_may_be_stored(e)),
                Err(e) => return Err(e),
            }
            let mut buffers = self.buffers();
            if let Some(buffer) = buffers.get_mut(&file).filter(|b| b.writes > sent.writes) {
                // Written while the file was stored, so not in it.
                buffer.sent = None;
                (buffer.from, buffer.let_in_for) = (sent.id, sent.id);
                buffer.stored = sent.data.len() as u64;
                if buffer.asked <= sent.writes {
                    buffer.asked = 0;
                }
            } else {
                buffers.remove(&file);
            }
            if sent.writes >= wanted {
                break;
            }
        }
        Ok(last)
    }

    /// As [`Self::change_again`] for one change. What else is in the buffer is
    /// dropped, as in a flush that no writer asked for, but not before the file
    /// is there to be changed.
    async fn only(&self, file: CompositionId, edit: &Edit<'_>) -> Result<(), GatewayError> {
        let mut now = self.now_in_room(file, |size| edit.needs(size)).await?;
        let stored = now.size;
        now.size = edit.keeps(now.size);
        let data = self.contents(&now).await.map_err(ask_again)?;
        let only = {
            let mut buffers = self.buffers();
            let Some(mut old) = buffers.remove(&file) else {
                return Err(no_room());
            };
            let only = old.asked == 0;
            if only {
                if old.writes > 1 {
                    self.renew_verifier();
                }
                old.take_room_back();
                let mut buffer = WriteBuffer::new(old.by, &now, data, old.room, edit);
                (buffer.stored, buffer.quota) = (stored, old.quota);
                buffer.let_in_for = old.let_in_for;
                buffers.insert(file, buffer);
            } else {
                buffers.insert(file, old);
            }
            only
        };
        if only {
            return Ok(());
        }
        // A COMMIT came while the file was read. What it waits for stays.
        self.change_again(file).await
    }

    /// The version of a file that is held already, with room for what it
    /// `needs`. It does not wait: storing the file is what makes room.
    async fn now_in_room(
        &self,
        file: CompositionId,
        needs: impl Fn(u64) -> u64,
    ) -> Result<FileNow, GatewayError> {
        let now = self.now(file).await.map_err(ask_again)?;
        let size = needs(now.size);
        if size > self.memory.largest_file() {
            return Err(GatewayError::FileTooLarge);
        }
        if let Some(buffer) = self.buffers().get_mut(&file) {
            if !buffer.room.grow_over(size) {
                return Err(no_room());
            }
        }
        Ok(now)
    }

    /// Another node, or another surface, stored the file since this buffer was
    /// loaded, so the log refused what was made from it. The clients changed
    /// parts of the file: change them in the file as it is now.
    async fn change_again(&self, file: CompositionId) -> Result<(), GatewayError> {
        let now = self.now_in_room(file, |size| size).await?;
        let data = self.contents(&now).await.map_err(ask_again)?;
        let from = now.object;
        if let Some(buffer) = self.buffers().get_mut(&file) {
            let later = std::mem::take(&mut buffer.changes);
            buffer.take_room_back();
            let sent = buffer.sent.take();
            buffer.changes = sent.map(|s| s.changes).unwrap_or_default();
            buffer.changes.append(later);
            buffer.data = Arc::new(buffer.changes.make_in(data, &buffer.data));
            buffer.from = from;
            buffer.stored = now.size;
        }
        Ok(())
    }

    /// `I-T2`: what is in the buffer may have been let in for another version of the file than the
    /// one that it is to follow now. That one may be shorter, and somebody else have the room.
    async fn ask_anew(&self, file: CompositionId) -> Result<(), GatewayError> {
        let follows = {
            let buffers = self.buffers();
            let buffer = buffers.get(&file).filter(|b| b.sent.is_none());
            match buffer {
                Some(buffer) if buffer.let_in_for != buffer.from => buffer.from,
                _ => return Ok(()),
            }
        };
        let asked = self.quota_for(file, |size| size).await;
        asked.inspect_err(quota_on_record)?;
        if let Some(buffer) = self.buffers().get_mut(&file) {
            buffer.let_in_for = follows;
        }
        Ok(())
    }

    /// Whether a client asked for what is in the buffer to be stored, and it is
    /// not yet.
    fn is_asked_for(&self, file: CompositionId) -> bool {
        self.buffers().get(&file).is_some_and(|b| b.asked > 0)
    }

    /// What to store of the file next. What was sent and had no answer comes
    /// first, as it was: what was written since may not hide that another node
    /// has stored the file in between.
    fn to_send(&self, file: CompositionId, edit: Option<&Edit<'static>>) -> Option<(Sent, bool)> {
        let mut buffers = self.buffers();
        let buffer = buffers.get_mut(&file)?;
        if let Some(sent) = &buffer.sent {
            return Some((sent.clone(), true));
        }
        // The next version begins with nothing.
        let quota = buffer.quota.as_ref().map(|quota| quota.another());
        let quota = std::mem::replace(&mut buffer.quota, quota);
        let sent = Sent {
            id: CompositionId(uuid::Uuid::new_v4()),
            from: buffer.from,
            data: Arc::clone(&buffer.data),
            changes: std::mem::take(&mut buffer.changes),
            writes: buffer.writes,
            edit: edit.cloned(),
            sends: Sends::under(&self.under.proofs).in_room(quota),
        };
        buffer.sent = Some(sent.clone());
        Some((sent, false))
    }

    /// Store `sent` as the next version of the file. The log says whether the
    /// file is still there: one that was removed does not come back, and one
    /// that was renamed keeps its new name.
    async fn send(
        &self,
        file: CompositionId,
        sent: &Sent,
        again: bool,
    ) -> Result<NfsWriteResponse, GatewayError> {
        // An S3 PUT that was acknowledged and is not in the log yet would
        // replace what this stores.
        self.posix_read_floor().await?;
        if again && self.gateway.outcome(sent.id.0) == Some(true) {
            self.still_leased(TakenBefore::Yes).await?;
            return Ok(NfsWriteResponse {
                count: u32::try_from(sent.data.len()).unwrap_or(u32::MAX),
                composition_id: sent.id,
            });
        }
        self.gateway
            .write(NfsWriteRequest {
                who: self.who.clone(),
                namespace_id: self.namespace_id,
                data: sent.data.to_vec(),
                // The same data is sent again under the same id: if both get
                // into the log, the second does nothing.
                comp_id_override: Some(sent.id),
                name: None,
                continues: Some(NextVersion {
                    file,
                    from: sent.from,
                    sends: sent.sends.clone(),
                }),
            })
            .await
    }

    /// Open the file `name`, and create it if it is not there.
    ///
    /// # Errors
    /// [`GatewayError::AlreadyExists`] if it is there and `how` wants a new
    /// one, or if it is no file.
    pub async fn open_or_create(
        &self,
        name: impl Into<Place> + Send,
        how: CreateHow,
    ) -> Result<FileHandle, GatewayError> {
        let (fh, _) = self.open_or_make(name.into(), how).await?;
        Ok(fh)
    }

    /// The same, and whether this request made it, now or when it was sent before.
    pub(crate) async fn open_or_make(
        &self,
        at: Place,
        how: CreateHow,
    ) -> Result<(FileHandle, bool), GatewayError> {
        let name = &*at;
        let size = match how {
            CreateHow::Unchecked { size } => size,
            CreateHow::Guarded | CreateHow::Exclusive(_) => None,
        };
        let (fh, new) = {
            let _name = self.names.lock(name).await;
            self.check_parent(&at).await?;
            let there = self.named(name).await?;
            self.leases_are_of(&[there.as_ref().map(|t| t.file)])
                .map_err(|e| if there.is_none() { missing() } else { e })?;
            let (now, new) = match (there, how) {
                (None, _) => self.create_locked(name, how, at.mode).await?,
                (Some(now), CreateHow::Unchecked { .. }) if now.kind == NodeKind::File => {
                    (now, false)
                }
                // The client asks again, because it had no answer.
                (Some(now), CreateHow::Exclusive(by))
                    if now.kind == NodeKind::File && now.verifier == Some(by) =>
                {
                    // Anybody can send eight bytes. Who made it sees it.
                    if self.seen_at(name).await?.is_none() {
                        return Err(self.taken(name, Wants::Create).await?);
                    }
                    (now, true)
                }
                (Some(_), _) => return Err(self.taken(name, Wants::Create).await?),
            };
            (file_handle(now.file), new)
        };
        let opened = match size.filter(|s| !new || *s > 0) {
            Some(size) => self.set_size(&fh, size).await,
            None if new => Ok(()),
            // As LOOKUP: whether it may be read or written is asked by each of these.
            None => self.getattr(&fh).await.map(|_| ()),
        };
        // They asked to make it, so "no such file" would be no answer.
        opened.map_err(|e| match e {
            GatewayError::NotFound(_) => GatewayError::AccessDenied,
            e => e,
        })?;
        Ok((fh, new))
    }

    /// Store a file under a name, whatever has it now.
    pub async fn write_named(
        &self,
        name: &str,
        data: Vec<u8>,
    ) -> Result<(FileHandle, NfsWriteResponse), GatewayError> {
        let _name = self.names.lock(name).await;
        let resp = self.write_as(data, name).await?;
        self.posix_read_floor().await?;
        let now = self.named(name).await?.ok_or_else(gone)?;
        Ok((file_handle(now.file), resp))
    }

    /// Put an empty file on `name`, for a caller that has locked it and found
    /// nothing there. The file, and whether it is new: another node may have
    /// been faster (I-V2).
    async fn create_locked(
        &self,
        name: &str,
        how: CreateHow,
        mode: Option<u32>,
    ) -> Result<(FileNow, bool), GatewayError> {
        // Of this request alone if the client has none.
        let verifier = match how {
            CreateHow::Exclusive(by) => by,
            _ => new_write_verifier(),
        };
        let node = NodeCreate {
            condition: NameCondition::Absent,
            verifier: Some(verifier),
            mode,
            ..NodeCreate::default()
        };
        let created = self
            .gateway
            .create_node(&self.who, self.namespace_id, name, node)
            .await;
        // Another node may have renamed or removed it by now.
        let moved = || GatewayError::ServiceUnavailable("the name changed meanwhile".into());
        let refused = match created {
            Ok(file) => {
                let now = self.node(file).await?.ok_or_else(moved)?;
                return Ok((now, true));
            }
            Err(e @ GatewayError::AlreadyExists(_)) => e,
            Err(e) => return Err(e),
        };
        let now = self.named(name).await?.ok_or_else(moved)?;
        let is_file = now.kind == NodeKind::File;
        // An earlier try of the same request made it.
        let ours = is_file
            && now.verifier == Some(verifier)
            && (!matches!(how, CreateHow::Exclusive(_)) || self.seen_at(name).await?.is_some());
        if ours || (is_file && matches!(how, CreateHow::Unchecked { .. })) {
            return Ok((now, ours));
        }
        Err(refused)
    }

    async fn write_as(&self, data: Vec<u8>, name: &str) -> Result<NfsWriteResponse, GatewayError> {
        self.gateway
            .write(NfsWriteRequest {
                who: self.who.clone(),
                namespace_id: self.namespace_id,
                data,
                comp_id_override: None,
                name: Some(name.to_owned()),
                continues: None,
            })
            .await
    }

    /// Look up a file by name in the namespace. Returns handle + attrs.
    ///
    /// # Errors
    /// [`GatewayError::ServiceUnavailable`] when this node cannot answer
    /// yet, which is not "no such file".
    pub async fn lookup_by_name(
        &self,
        name: &str,
    ) -> Result<Option<(FileHandle, NfsAttrs)>, GatewayError> {
        self.seen_at(name).await
    }

    /// List directory entries for READDIR.
    ///
    /// Does NOT emit `.` and `..` — the Linux NFSv4 kernel client
    /// synthesizes them locally for every directory (POSIX
    /// abstraction) using the mountpoint's local inode. Emitting
    /// them server-side as well surfaces them twice in the user-
    /// visible listing because their fileids differ (server returns
    /// fileid=1 with no real attrs; kernel synthesizes from the
    /// real local inode). 2026-05-04 GCP transport-profile run
    /// captured the duplicate-entry symptom in
    /// `.gcp-build/findings/2026-05-04-fabric-256mib-cap/client-1-nfs-state.txt`.
    /// RFC 8881 §18.26.4 says the server SHOULD include them, but
    /// every production NFSv4 server (NFS-Ganesha, knfsd, EFS)
    /// omits them for the same reason. Wire-test guard:
    /// `nfs4_server::tests::readdir_response_omits_dot_and_dotdot`.
    ///
    /// # Errors
    /// [`GatewayError::ServiceUnavailable`] when this node cannot answer
    /// yet; a listing without the replicated names would be a wrong one.
    pub async fn readdir(&self, dir: &[u8]) -> Result<Vec<ReadDirEntry>, GatewayError> {
        let dir = FileHandle::try_from(dir).map_err(|_| gone())?;
        let dir = self.listed(&dir).await?;
        let mut entries: Vec<ReadDirEntry> = Vec::new();

        for entry in dir.files {
            let Some(name) = name_in(&dir.path, &entry.name) else {
                continue;
            };
            entries.push(ReadDirEntry {
                fileid: number(entry.file.0.as_bytes()),
                name: name.to_owned(),
            });
        }

        Ok(entries)
    }

    /// What is in a directory under its own name, in the order of the names.
    #[cfg(feature = "native")]
    pub(crate) async fn entries(
        &self,
        dir: &FileHandle,
    ) -> Result<Vec<(String, FileHandle)>, GatewayError> {
        let dir = self.listed(dir).await?;
        let mut entries = Vec::new();
        for entry in dir.files {
            if let Some(name) = name_in(&dir.path, &entry.name) {
                entries.push((name.to_owned(), handle_of(&entry.kind, entry.file)));
            }
        }
        entries.sort_unstable();
        Ok(entries)
    }

    /// What has the name `at`, if anything does.
    #[cfg(feature = "native")]
    pub(crate) async fn at(
        &self,
        at: &Place,
    ) -> Result<Option<(FileHandle, NfsAttrs)>, GatewayError> {
        self.seen_at(at).await
    }

    /// [`Self::getattr`] with what clients of this server wrote to the file,
    /// which is stored for that.
    #[cfg(feature = "native")]
    pub(crate) async fn getattr_written(&self, fh: &FileHandle) -> Result<NfsAttrs, GatewayError> {
        let floor = ReadSurface::PosixFloorMet;
        if self.store_written(fh, floor, Tells::Attributes).await? {
            self.posix_read_floor().await?;
        }
        self.getattr(fh).await
    }

    /// The same for the answer to a change, see [`Self::getattr_changed`].
    #[cfg(feature = "native")]
    pub(crate) async fn getattr_changed_written(
        &self,
        fh: &FileHandle,
    ) -> Result<NfsAttrs, GatewayError> {
        // The change was judged.
        if self.store_all(fh).await? {
            self.posix_read_floor().await?;
        }
        self.getattr_changed(fh).await
    }

    /// What is in a directory, as far as whoever asks may see it.
    async fn listed(&self, fh: &FileHandle) -> Result<Directory, GatewayError> {
        let directory = match self.handles.kind(fh) {
            Some(HandleKind::PseudoRoot | HandleKind::Root) => None,
            Some(HandleKind::Directory(id)) => Some(id),
            Some(_) => return Err(GatewayError::NotADirectory),
            None => return Err(gone()),
        };
        let listed = self
            .gateway
            .list_directory(&self.who, self.namespace_id, directory);
        match answered(listed.await)?.flatten() {
            // A namespace that is not there has nothing in it.
            None if directory.is_none() => Ok(Directory::default()),
            listed => listed.ok_or_else(gone),
        }
    }

    /// All names, for this server: they are shown to nobody.
    async fn list_files(&self) -> Result<Vec<crate::ops::ListedFile>, GatewayError> {
        let files = self.gateway.list_files(&self.who, self.namespace_id);
        Ok(answered(files.await)?.unwrap_or_default())
    }

    /// Remove a file by name, through the log: every node removes it, and the
    /// references of its chunks are given up (GH #36).
    pub async fn remove_file(&self, name: impl Into<Place> + Send) -> Result<(), GatewayError> {
        self.remove(name.into(), None, None).await
    }

    /// The same. `directory`: whether it has to be one, or has to be something
    /// else. `by`: see [`Unanswered::by`].
    ///
    /// # Errors
    /// [`GatewayError::IsADirectory`], [`GatewayError::NotADirectory`].
    pub(crate) async fn remove(
        &self,
        at: Place,
        directory: Option<bool>,
        by: Option<[u8; 8]>,
    ) -> Result<(), GatewayError> {
        let name = &*at;
        let _name = self.names.lock(name).await;
        let names = (name.to_owned(), None);
        let again = match self.asked_before(&names, by).await? {
            Asked::Done => return Ok(()),
            Asked::Again(change, sends) => Some((change, sends)),
            Asked::New => None,
        };
        self.check_parent(&at).await?;
        let Some(there) = self.named_for(name, Wants::Remove).await? else {
            return self.gone(&names, by, again.is_some()).await;
        };
        self.leases_are_of(&[Some(there.file)])?;
        if is_directory(&there) {
            if directory == Some(false) {
                return Err(GatewayError::IsADirectory);
            }
            self.check_empty(name).await?;
        } else if directory == Some(true) {
            return Err(GatewayError::NotADirectory);
        }
        let dirs = [at.dir, None];
        self.change_name(names, by, there, again, dirs).await
    }

    /// Whether a client repeats a change of names that had no answer, for a
    /// caller that has locked the names.
    ///
    /// A change that was made is not made again, whatever has the old name by
    /// now: it would remove, or move, what somebody else stored under it. The
    /// answer is "done" once, for two clients that claim a file by renaming it
    /// cannot both have it. That holds on one server. If this one never heard
    /// what became of the first send, and the file is as the client wants it,
    /// the answer is "done" too, although another server may have made it so: to
    /// say "no such file" would be wrong more often.
    ///
    /// A request that says which one it is (`by`) is a repetition only of the
    /// one that said the same. A client that has given up on its answer means
    /// what has the name now.
    ///
    /// # Errors
    /// `ServiceUnavailable`: it is not known, so "gone" could be wrong.
    async fn asked_before(
        &self,
        names: &ChangedName,
        by: Option<[u8; 8]>,
    ) -> Result<Asked, GatewayError> {
        let own = (self.who.whose(), names.clone());
        let before = self.unanswered().get(&own).cloned();
        let same = |u: &Unanswered| u.by == by && u.sends.proofs() == &*self.under.proofs;
        let before = before.filter(|u| u.since.is_recent() && same(u));
        let Some(Unanswered { change, sends, .. }) = before else {
            self.unanswered().remove(&own);
            return Ok(Asked::New);
        };
        let made = match self.gateway.outcome(change.id) {
            Some(made) => made,
            // This node did not judge it, or forgot. The file tells.
            None => match (self.node(change.file).await?, &change.to) {
                (Some(now), _) if now.name == change.name => {
                    return Ok(Asked::Again(change, sends))
                }
                (Some(now), Some(to)) if now.name == *to => true,
                (None, None) => true,
                _ => {
                    return Err(GatewayError::ServiceUnavailable(
                        "whether the change was made is not known".into(),
                    ))
                }
            },
        };
        if made {
            self.still_leased(TakenBefore::Yes).await?;
        }
        self.unanswered().remove(&own);
        Ok(if made { Asked::Done } else { Asked::New })
    }

    /// Nothing has the old name. If the change was sent before, that can be
    /// because it was made since it was looked for.
    async fn gone(
        &self,
        names: &ChangedName,
        by: Option<[u8; 8]>,
        sent: bool,
    ) -> Result<(), GatewayError> {
        if sent && matches!(self.asked_before(names, by).await?, Asked::Done) {
            return Ok(());
        }
        Err(missing())
    }

    fn remember_sent(&self, own: (Whose, ChangedName), sent: Unanswered) {
        let mut unanswered = self.unanswered();
        if unanswered.len() >= MAX_UNANSWERED {
            unanswered.retain(|_, u| u.since.is_recent());
            let oldest = unanswered.iter().min_by_key(|(_, u)| u.since.first);
            if let Some(oldest) = oldest.map(|(own, _)| own.clone()) {
                unanswered.remove(&oldest);
            }
        }
        unanswered.insert(own, sent);
    }

    /// Rename or remove what has the old name, which is `there`, for a caller
    /// that has locked the names. `again` was sent before.
    async fn change_name(
        &self,
        names: ChangedName,
        by: Option<[u8; 8]>,
        there: FileNow,
        again: Option<(NamedChange, Sends)>,
        dirs: [Option<FileHandle>; 2],
    ) -> Result<(), GatewayError> {
        let own = (self.who.whose(), names);
        let (change, sends) = again.unwrap_or_else(|| {
            let names = &own.1;
            let change = NamedChange {
                id: uuid::Uuid::new_v4(),
                namespace_id: self.namespace_id,
                file: there.file,
                name: names.0.clone(),
                to: names.1.clone(),
            };
            (change, Sends::under(&self.under.proofs))
        });
        let sent = Unanswered {
            change: change.clone(),
            sends: sends.clone(),
            since: Since::now(),
            by,
            dirs: dirs.map(|dir| self.below_the_root(dir?)),
        };
        // Before it is sent: the request may be dropped while it waits.
        self.remember_sent(own.clone(), sent);
        let answer = self.gateway.change_name(&self.who, change, &sends).await;
        if answer.is_ok() {
            crate::recording::took_effect();
        }
        if !matches!(answer, Err(GatewayError::ServiceUnavailable(_))) {
            self.unanswered().remove(&own);
        }
        answer
    }

    /// Rename a file within the namespace, through the log, so that every node
    /// has it (I-V2). It stays the same file, with its handles and with what
    /// was written to it and is not stored yet.
    pub async fn rename_file(
        &self,
        old_name: impl Into<Place> + Send,
        new_name: impl Into<Place> + Send,
    ) -> Result<(), GatewayError> {
        self.rename(old_name.into(), new_name.into(), None).await
    }

    /// The same. `by`: see [`Unanswered::by`].
    pub(crate) async fn rename(
        &self,
        from: Place,
        to: Place,
        by: Option<[u8; 8]>,
    ) -> Result<(), GatewayError> {
        let (old_name, new_name) = (&*from, &*to);
        let _names = self.names.lock_both(old_name, new_name).await;
        let names = (old_name.to_owned(), Some(new_name.to_owned()));
        let again = match self.asked_before(&names, by).await? {
            Asked::Done => return Ok(()),
            Asked::Again(change, sends) => Some((change, sends)),
            Asked::New => None,
        };
        self.check_parent(&from).await?;
        self.check_parent(&to).await?;
        let Some(source) = self.named_for(old_name, Wants::GiveName).await? else {
            return self.gone(&names, by, again.is_some()).await;
        };
        if old_name == new_name {
            self.leases_are_of(&[Some(source.file)])?;
            return self.still_leased(TakenBefore::No).await;
        }
        // RFC 8881 §18.26.3: a directory and a file do not replace each other.
        let from_dir = is_directory(&source);
        let wants = Wants::TakeName {
            directory: from_dir,
            over_names: false,
        };
        let target = self.named_for(new_name, wants).await?;
        self.leases_are_of(&[Some(source.file), target.as_ref().map(|t| t.file)])?;
        if matches!(*self.under.proofs, [first, _] if first.file.file != source.file.0) {
            // The record of the change says the first one's token (I-NG12).
            let why = "the lease of the file that is renamed comes first";
            return Err(GatewayError::InvalidArgument(why.into()));
        }
        if target.as_ref().is_some_and(|t| is_directory(t) != from_dir) {
            return Err(if from_dir {
                GatewayError::NotADirectory
            } else {
                GatewayError::IsADirectory
            });
        }
        if from_dir {
            if is_below(old_name, new_name) {
                return Err(GatewayError::InvalidArgument("into itself".into()));
            }
            if target.is_some() {
                self.check_empty(new_name).await?;
            }
            // Each name in it has its own entry in the log, so they cannot
            // move at once yet. `mv` copies on this answer.
            self.check_empty(old_name).await.map_err(|e| match e {
                GatewayError::DirectoryNotEmpty => GatewayError::CrossShardRename,
                e => e,
            })?;
        }
        let dirs = [from.dir, to.dir];
        self.change_name(names, by, source, again, dirs).await
    }

    fn made_bare(&self) -> std::sync::MutexGuard<'_, AllMadeBare> {
        self.made_bare.lock().lock_or_die("nfs_ops.made_bare")
    }

    /// `fh` was made without a mode, and its maker sends one next.
    pub(crate) fn awaits_mode(&self, fh: &FileHandle) {
        let Some(HandleKind::File(file)) = self.handles.kind(fh) else {
            return;
        };
        let mut made = self.made_bare();
        // Not for each of them: there can be thousands a second.
        if made
            .swept
            .is_none_or(|at| at.elapsed() > Duration::from_secs(1))
        {
            (made.files).retain(|_, made| made.at.is_recent());
            made.swept = Some(Instant::now());
        }
        // The same create again changes nothing.
        let waits = (made.files.get(&file)).is_some_and(|made| made.at.is_recent());
        if !waits {
            let made_now = MadeBare {
                by: self.who.whose(),
                at: Since::now(),
                got: None,
            };
            made.files.insert(file, made_now);
        }
    }

    /// Whether `request` brings the mode of a file that was made without one, which is
    /// done then. A later one is a `chmod`, also of the same mode.
    ///
    /// # Errors
    /// As [`Self::change_rights`].
    pub(crate) async fn mode_of_new(
        &self,
        fh: &FileHandle,
        mode: u32,
        request: u32,
    ) -> Result<bool, GatewayError> {
        let Some(HandleKind::File(file)) = self.handles.kind(fh) else {
            return Ok(false);
        };
        let got = {
            let all = self.made_bare();
            let new = all.files.get(&file);
            let new = new.filter(|new| new.at.is_recent());
            new.filter(|new| new.by == self.who.whose())
                .map(|new| new.got)
        };
        match got {
            None => return Ok(false),
            Some(Some(got)) => return Ok(got == request),
            Some(None) => {}
        }
        // Without an identity it is nobody's, and there is nobody to have it alone. The
        // client takes a file away that it could not give its mode.
        if self.who.maker().is_some() {
            let new = NewRights::Created(mode);
            self.change_rights(fh, new, None).await?;
        }
        if let Some(made) = self.made_bare().files.get_mut(&file) {
            made.got.get_or_insert(request);
        }
        Ok(true)
    }

    async fn set_mode(&self, fh: &FileHandle, mode: u32) -> Result<(), GatewayError> {
        let done = self.change_rights(fh, NewRights::Mode(mode), None).await;
        let Err(e @ (GatewayError::AccessDenied | GatewayError::OperationNotSupported(_))) = done
        else {
            return done.map(|_| ());
        };
        // Programs set the mode that is there already, and that anybody may.
        match self.getattr(fh).await {
            Ok(now) if now.mode & 0o777 == mode & 0o777 => Ok(()),
            _ => Err(e),
        }
    }

    /// Replace its rights list by an ACL. Whoever does that last, does it.
    pub(crate) async fn set_acl(&self, fh: &FileHandle, acl: &[Ace]) -> Result<(), AclRefused> {
        for _ in 0..FIND_TRIES {
            let now = self.list_of(fh).await.map_err(AclRefused::By)?;
            let whose = (owner(&now.list), group(&now.list));
            let list = nfs4_acl::list_of(acl, now.directory, whose).map_err(AclRefused::Unfit)?;
            let seen = now.change;
            let new = NewRights::List { list, seen };
            match self.change_rights(fh, new, None).await {
                Err(GatewayError::RightsChanged) => {}
                Err(e) => return Err(AclRefused::By(e)),
                Ok(_) => return Ok(()),
            }
        }
        let why = "its rights change all the time";
        Err(AclRefused::By(GatewayError::ServiceUnavailable(why.into())))
    }

    /// Set file attributes (mode, size). Returns updated attrs.
    ///
    /// # Errors
    /// Also if the mode cannot be set here: somebody who closes a file must not believe that
    /// it is closed.
    pub async fn setattr(
        &self,
        fh: &FileHandle,
        mode: Option<u32>,
        size: Option<u64>,
    ) -> Result<NfsAttrs, GatewayError> {
        // The mode can take from who asks what the size needs.
        if let Some(size) = size {
            self.set_size(fh, size).await?;
        }
        if let Some(mode) = mode {
            self.set_mode(fh, mode).await?;
        }
        if size.is_none() && mode.is_none() {
            // Times are not kept. Whoever may not set them learns that.
            self.may_with(fh, Right::Write).await?;
        }
        self.getattr_changed(fh).await
    }

    /// Change whom it lets do what (`I-Acc7`).
    ///
    /// # Errors
    /// `AccessDenied`; `NotFound`: it is gone, or they may not know of it.
    /// `OperationNotSupported`: it has no list of its own here. Else as
    /// [`GatewayOps::change_file_rights`].
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    pub(crate) async fn change_rights(
        &self,
        fh: &FileHandle,
        new: NewRights,
        request: Option<[u8; 8]>,
    ) -> Result<RightsChange, GatewayError> {
        let which = self.which(fh)?;
        let changed =
            self.gateway
                .change_file_rights(&self.who, self.namespace_id, which, new, request);
        changed.await
    }

    /// Its rights list.
    ///
    /// # Errors
    /// As [`Self::change_rights`].
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    pub(crate) async fn list_of(&self, fh: &FileHandle) -> Result<FileList, GatewayError> {
        let which = self.which(fh)?;
        let list = self
            .gateway
            .file_list(&self.who, self.namespace_id, which)
            .await?;
        list.ok_or_else(|| GatewayError::NotFound("no such file or directory".into()))
    }

    /// Whether it is whoever asks who owns it, and whether they are in its group.
    /// `None`: this server keeps no rights, or the list names nobody as that.
    pub(crate) fn belongs(&self, attrs: &NfsAttrs) -> (Option<bool>, Option<bool>) {
        let Some(view) = &attrs.view else {
            return (None, None);
        };
        let owner = view.owner.as_ref().map(|_| view.is_owner(&self.who));
        let group = view.group.as_ref().map(|_| view.has_in_group(&self.who));
        (owner, group)
    }

    /// What a handle leads to.
    fn which(&self, fh: &FileHandle) -> Result<FileRef<'static>, GatewayError> {
        match self.handles.kind(fh) {
            Some(HandleKind::PseudoRoot | HandleKind::Root) => Ok(FileRef::Name("")),
            Some(HandleKind::Directory(id) | HandleKind::File(id) | HandleKind::Symlink(id)) => {
                Ok(FileRef::Id(id))
            }
            None => Err(GatewayError::ProtocolError("stale handle".into())),
        }
    }

    /// The path of a directory from the namespace root, empty for the root.
    ///
    /// # Errors
    /// `NotFound` for a handle whose directory is gone, or that this server
    /// did not make; `NotADirectory` for one of something else.
    async fn directory(&self, fh: &FileHandle, tells: Tells) -> Result<String, GatewayError> {
        match self.handles.kind(fh) {
            // The pseudo-root has the names of the root, and `default` besides.
            Some(HandleKind::PseudoRoot | HandleKind::Root) => Ok(String::new()),
            Some(HandleKind::Directory(id)) => {
                let which = FileRef::Id(id);
                let now = self.find(which, ReadSurface::PosixFloorMet, tells);
                let now = now.await?.filter(is_directory);
                Ok(now.ok_or_else(gone)?.name)
            }
            Some(_) => Err(GatewayError::NotADirectory),
            None => Err(gone()),
        }
    }

    /// The path of `name` in a directory: what the file is called in the log.
    ///
    /// # Errors
    /// As [`Self::directory`]; `InvalidArgument` or `NameTooLong` for what
    /// cannot be a name.
    pub(crate) async fn path_in(&self, dir: &[u8], name: &str) -> Result<Place, GatewayError> {
        let fh = FileHandle::try_from(dir).map_err(|_| gone())?;
        // Before anything is said of the name: who may not know of the directory is
        // told that it is gone, whatever they ask for in it.
        let dir = self.directory(&fh, Tells::Attributes).await?;
        if !is_name(name) {
            return Err(GatewayError::InvalidArgument("not a name".into()));
        }
        if name.len() > MAX_NAME_BYTES {
            return Err(GatewayError::NameTooLong);
        }
        Ok(Place {
            path: within(&dir, name),
            dir: Some(fh),
            mode: None,
        })
    }

    /// The directory of a name is still there and is the one the client named:
    /// between finding its path and locking the name, another one can have come
    /// in its place. The caller has locked the name, so it stays.
    async fn check_parent(&self, at: &Place) -> Result<(), GatewayError> {
        let Some(dir) = &at.dir else {
            return Ok(());
        };
        let Some(path) = parent_of(at) else {
            return Ok(());
        };
        // A rename of it may have ended after this request's own barrier.
        self.posix_read_floor().await?;
        if self.directory(dir, Tells::Nothing).await? != path {
            // The client sends it again, and then this finds the new path.
            let moved = "the directory was renamed meanwhile";
            return Err(GatewayError::ServiceUnavailable(moved.into()));
        }
        Ok(())
    }

    /// Refuse a directory with names in it, on any node.
    async fn check_empty(&self, path: &str) -> Result<(), GatewayError> {
        // Another node may have made or moved something into it since this
        // request met the barrier.
        self.posix_read_floor().await?;
        let inside = |name: &str| is_below(path, name);
        let files = self.list_files().await?;
        let Some(name) = files.iter().map(|f| &f.name).find(|name| inside(name)) else {
            return Ok(());
        };
        if name[path.len() + 1..].contains('/') {
            tracing::info!("a directory that lists as empty has objects of deeper paths in it");
        }
        Err(GatewayError::DirectoryNotEmpty)
    }

    /// Create a directory. Returns handle + attrs.
    pub async fn mkdir(
        &self,
        name: impl Into<Place> + Send,
    ) -> Result<(FileHandle, NfsAttrs), GatewayError> {
        self.make(name.into(), NodeKind::Directory, None).await
    }

    /// Put a directory or a symlink on a name that nothing has. `by` says which
    /// request it is: one that had no answer finds what it made.
    pub(crate) async fn make(
        &self,
        at: Place,
        kind: NodeKind<String>,
        by: Option<[u8; 8]>,
    ) -> Result<(FileHandle, NfsAttrs), GatewayError> {
        if let NodeKind::Symlink(target) = &kind {
            if target.len() > MAX_SYMLINK_BYTES {
                return Err(GatewayError::NameTooLong);
            }
            if target.is_empty() || target.contains('\0') {
                return Err(GatewayError::InvalidArgument("no symlink target".into()));
            }
        }
        let name = &*at;
        let _name = self.names.lock(name).await;
        self.check_parent(&at).await?;
        if let Some(now) = self.named(name).await? {
            let wants = match kind {
                NodeKind::Directory => Wants::CreateDirectory { over_names: false },
                _ => Wants::Create,
            };
            // As in `open_or_make`.
            if by.is_some() && now.verifier == by && now.kind == kind {
                if let Some(ours) = self.seen_at(name).await? {
                    return Ok(ours);
                }
            }
            return Err(self.taken(name, wants).await?);
        }
        let made_kind = kind.clone();
        let node = NodeCreate {
            kind,
            condition: NameCondition::Absent,
            verifier: by,
            mode: at.mode,
            ..NodeCreate::default()
        };
        let made = self
            .gateway
            .create_node(&self.who, self.namespace_id, name, node)
            .await;
        let now = match made {
            Err(e @ GatewayError::AlreadyExists(_)) => {
                let now = self.named(name).await?;
                // The send before this one got there first.
                let ours = |now: &FileNow| now.verifier == by && now.kind == made_kind;
                if by.is_some() && now.is_some_and(|now| ours(&now)) {
                    return self.seen_at(name).await?.ok_or(e);
                }
                return Err(e);
            }
            made => self.changed(made?).await?,
        };
        // Another node may have removed it by now.
        Ok(seen(&now.ok_or_else(gone)?))
    }

    /// Remove a directory by name.
    pub async fn rmdir(&self, name: impl Into<Place> + Send) -> Result<(), GatewayError> {
        self.remove(name.into(), Some(true), None).await
    }

    /// The ACCESS bits that whoever asks has (RFC 1813 §3.3.4, RFC 8881 §18.1). A
    /// client decides by them what it does not even ask for. Every operation is
    /// judged by itself all the same.
    ///
    /// # Errors
    /// `NotFound`: it is gone, or they may not know of it. `AccessDenied`.
    pub async fn access(&self, fh: &FileHandle) -> Result<u32, GatewayError> {
        let which = self.which(fh)?;
        let rights = self.rights(which).await?;
        if rights.is_none() && matches!(which, FileRef::Name(_)) {
            // There is no namespace yet: nothing says no, and nothing is there.
            return Ok(ACCESS_ALL);
        }
        let bits = access_bits(self.handles.is_directory(fh), rights.ok_or_else(gone)?);
        Ok(bits)
    }

    /// Create a symbolic link. Its row holds the target.
    pub async fn symlink(
        &self,
        name: impl Into<Place> + Send,
        target: &str,
    ) -> Result<(FileHandle, NfsAttrs), GatewayError> {
        let kind = NodeKind::Symlink(target.to_owned());
        self.make(name.into(), kind, None).await
    }

    /// Read a symbolic link target.
    ///
    /// RFC 1813 §3.3.5 + RFC 7530 §16.11.6: READLINK on what is no symlink
    /// is NFS3ERR_INVAL / NFS4ERR_INVAL.
    ///
    /// # Errors
    /// `InvalidArgument` for that; `NotFound`: the symlink is gone.
    pub async fn readlink(&self, fh: &FileHandle) -> Result<String, GatewayError> {
        let Some(HandleKind::Symlink(id)) = self.handles.kind(fh) else {
            return Err(GatewayError::InvalidArgument(
                "READLINK on a non-symlink".into(),
            ));
        };
        let which = FileRef::Id(id);
        let now = self.find(which, ReadSurface::PosixFloorMet, Tells::Content);
        match now.await?.map(|n| n.kind) {
            Some(NodeKind::Symlink(target)) => Ok(target),
            _ => Err(gone()),
        }
    }
}

/// Directory entry for READDIR response.
pub struct ReadDirEntry {
    pub fileid: u64,
    pub name: String,
}

/// The old name and the new one, or none for a removal.
type ChangedName = (String, Option<String>);

/// How many changes of names without an answer are remembered.
const MAX_UNANSWERED: usize = 4096;

/// For so long each COMMIT of a file is told that some of it may not be stored. A client that
/// wrote before it was lost has mostly asked by then. After that all send again what they hold.
const NOT_KNOWN_FOR: Duration = Duration::from_secs(120);

/// How long the same request is taken for its repetition. After that somebody
/// else may mean another file by the name.
const REPEATED_WITHIN: Duration = Duration::from_secs(60);

/// The most that it is, if the client is held back for the tenant's quota.
const REPEATED_AT_ALL: Duration = Duration::from_secs(660);

/// When something was asked for that the client may ask for again.
#[derive(Clone, Copy)]
struct Since {
    first: Instant,
    /// When its repetition was held back last.
    last: Instant,
}

impl Since {
    fn now() -> Self {
        let first = Instant::now();
        Self { first, last: first }
    }

    fn is_recent(self) -> bool {
        self.last.elapsed() < REPEATED_WITHIN && self.first.elapsed() < REPEATED_AT_ALL
    }

    /// Not carried out. What was forgotten stays that.
    fn comes_again(&mut self) {
        if self.is_recent() {
            self.last = Instant::now();
        }
    }
}

/// A change of a name that was sent and had no answer.
#[derive(Clone)]
struct Unanswered {
    change: NamedChange,
    sends: Sends,
    since: Since,
    /// Which request it was, if the client says so. NFS does not.
    by: Option<[u8; 8]>,
    /// The directories of the old and the new name that the client named, if not the root.
    dirs: [Option<FileHandle>; 2],
}

/// What a request to change a name is.
enum Asked {
    New,
    /// It was sent before, and is not made as far as this node knows.
    Again(NamedChange, Sends),
    /// It was made before.
    Done,
}

/// How often a flush makes its changes again before the client is told to ask
/// again. Each time another one was stored.
const MAX_REFUSED: usize = 16;

/// How long it goes on doing that. Each time it reads and stores the whole
/// file, and who reads the file, or shares the connection, waits for it.
const MAX_CONTESTED: std::time::Duration = std::time::Duration::from_secs(5);

/// A change of a file's data. A file is written to in memory first.
#[derive(Clone, Debug, PartialEq)]
enum Edit<'a> {
    /// These bytes, which end there.
    Write(usize, Cow<'a, [u8]>),
    /// Cut off, or filled with zeros up to there.
    Size(usize),
}

/// The name of a file's lock. No other name has a NUL in it.
fn lock_of(file: CompositionId) -> String {
    format!("\0{}", file.0)
}

impl Edit<'_> {
    /// What tells it from every other one.
    fn hash(&self) -> [u8; 32] {
        let mut hash = digest::Context::new(&digest::SHA256);
        let (kind, at, bytes) = match self {
            Self::Write(at, bytes) => (0, at, &**bytes),
            Self::Size(size) => (1, size, &[][..]),
        };
        hash.update(&[kind]);
        hash.update(&(*at as u64).to_be_bytes());
        hash.update(bytes);
        let mut out = [0; 32];
        out.copy_from_slice(hash.finish().as_ref());
        out
    }

    /// How large the file is while a file of `size` bytes is changed.
    fn needs(&self, size: u64) -> u64 {
        match self {
            Edit::Write(..) => self.end().max(size),
            // Without what is cut off.
            Edit::Size(_) => self.end(),
        }
    }

    /// How much of a file of `size` bytes is still in it.
    fn keeps(&self, size: u64) -> u64 {
        match self {
            Edit::Write(..) => size,
            Edit::Size(to) => size.min(*to as u64),
        }
    }

    /// The data in it.
    fn bytes(&self) -> usize {
        match self {
            Edit::Write(_, data) => data.len(),
            Edit::Size(_) => 0,
        }
    }

    /// How large the file is afterwards, at least.
    fn end(&self) -> u64 {
        match self {
            Edit::Write(end, _) | Edit::Size(end) => *end as u64,
        }
    }

    fn into_owned(self) -> Edit<'static> {
        match self {
            Edit::Write(end, data) => Edit::Write(end, Cow::Owned(data.into_owned())),
            Edit::Size(size) => Edit::Size(size),
        }
    }
}

/// Which parts of a file were changed.
#[derive(Clone, Debug, Default)]
struct Changes {
    /// The smallest size that was set: nothing of the file is left beyond it.
    cut: Option<usize>,
    /// What was written, from where to where. They do not touch.
    written: std::collections::BTreeMap<usize, usize>,
}

impl Changes {
    fn note(&mut self, edit: &Edit<'_>) {
        match edit {
            Edit::Write(end, data) => self.write(end - data.len(), *end),
            Edit::Size(size) => self.cut(*size),
        }
    }

    fn write(&mut self, mut start: usize, mut end: usize) {
        while let Some((&s, &e)) = self.written.range(..=end).next_back() {
            if e < start {
                break;
            }
            self.written.remove(&s);
            (start, end) = (start.min(s), end.max(e));
        }
        self.written.insert(start, end);
    }

    fn cut(&mut self, size: usize) {
        self.cut = Some(self.cut.map_or(size, |cut| cut.min(size)));
        drop(self.written.split_off(&size));
        if let Some(mut last) = self.written.last_entry() {
            let end = last.get_mut();
            *end = size.min(*end);
        }
    }

    /// These, and then those.
    fn append(&mut self, later: Changes) {
        if let Some(size) = later.cut {
            self.cut(size);
        }
        for (start, end) in later.written {
            self.write(start, end);
        }
    }

    /// Make them in `file`. `changed` is a file that has them.
    fn make_in(&self, mut file: Vec<u8>, changed: &[u8]) -> Vec<u8> {
        if let Some(size) = self.cut {
            file.truncate(size);
            file.resize(changed.len(), 0);
        }
        for (&start, &end) in &self.written {
            if file.len() < end {
                file.resize(end, 0);
            }
            file[start..end].copy_from_slice(&changed[start..end]);
        }
        file
    }
}

/// What clients wrote to a file and the server holds until it is stored.
///
/// It is all of one requester's: a write of another one has it stored first
/// (ADR-059 D6). So each is stored as a change of whoever made it, and what is
/// refused lies over nobody else's bytes.
struct WriteBuffer {
    /// Whose writes are in it.
    by: Requester,
    /// The lease that they were made under. A write under another one has them stored first.
    under: Option<LeaseProof>,
    /// Another requester waits to write to the file. Until this is stored nobody
    /// adds to it.
    handed_over: bool,
    /// The object that the file was when it was loaded.
    from: CompositionId,
    /// The whole file.
    data: Arc<Vec<u8>>,
    /// The room for the largest size that it had.
    room: Room,
    /// How long `from` is.
    stored: u64,
    /// What it takes of the tenant's quota (`I-T2`). A flush takes it along.
    quota: Option<Arc<QuotaRoom>>,
    /// The version that `quota` was asked for: to follow another one takes more, or less.
    let_in_for: CompositionId,
    /// What clients changed in it since it was sent last.
    changes: Changes,
    /// How many changes are in it.
    writes: u64,
    /// The flush that is under way, or that had no answer.
    sent: Option<Sent>,
    /// When it was made.
    since: Instant,
    /// When it was changed last.
    last: Instant,
    /// Bytes that clients wrote into it.
    written: u64,
    /// How many of its changes a client asked for with a COMMIT that has not
    /// stored them yet: that client waits, or was told to ask again.
    asked: u64,
}

/// The clients' data waits here for a read that succeeds.
fn ask_again(e: GatewayError) -> GatewayError {
    match e {
        GatewayError::Upstream(why) => GatewayError::ServiceUnavailable(why),
        e => e,
    }
}

/// What the quota is asked for: more for a buffer that has this room, and follows this version.
#[derive(Default)]
struct LetIn {
    room: Option<Arc<QuotaRoom>>,
    follows: Option<CompositionId>,
}

impl PartialEq for LetIn {
    fn eq(&self, other: &Self) -> bool {
        let same = self.room.as_ref().map(Arc::as_ptr) == other.room.as_ref().map(Arc::as_ptr);
        same && self.follows == other.follows
    }
}

/// What [`NfsContext::edit_held`] found.
enum Held {
    /// The requester's own writes, and it is changed.
    Changed,
    Nothing,
    /// Another requester's writes, which are to be stored first.
    OfOthers,
    /// The quota was asked for something else than this is by now.
    Otherwise,
}

/// Why a file was not changed.
enum Stop {
    /// There is no room now, or never. Nothing has happened.
    Full(Full),
    Failed(GatewayError),
}

impl From<Full> for Stop {
    fn from(full: Full) -> Self {
        Self::Full(full)
    }
}

impl From<GatewayError> for Stop {
    fn from(e: GatewayError) -> Self {
        Self::Failed(e)
    }
}

/// Whom a buffer is stored for. It matters when the log refuses it, because the
/// file was stored elsewhere since the buffer was loaded.
enum For {
    /// A client that wrote some of it, and asks for that: all of it goes into
    /// the file as it is now.
    Writer,
    /// A client that waits for this change: that one goes into the file.
    Edit(Edit<'static>),
    /// Anybody else: nothing does, unless such a client waits.
    Others,
}

/// A version of a file that a flush sends to the log.
#[derive(Clone)]
struct Sent {
    /// The object it becomes.
    id: CompositionId,
    /// See [`WriteBuffer::from`].
    from: CompositionId,
    data: Arc<Vec<u8>>,
    /// What is in it that `from` does not have.
    changes: Changes,
    /// How many changes of the buffer are in it.
    writes: u64,
    /// The change that its client waits for, if it is one of those that are
    /// answered once they are stored.
    edit: Option<Edit<'static>>,
    sends: Sends,
}

impl WriteBuffer {
    /// See [`LetIn`]. What is written beside a flush follows what that stores.
    fn let_in(&self) -> LetIn {
        LetIn {
            room: self.quota.clone(),
            follows: Some(self.sent.as_ref().map_or(self.from, |sent| sent.id)),
        }
    }

    /// What was sent is not stored, and what is made of it needs the room that it had (`I-T2`).
    fn take_room_back(&mut self) {
        let sent = self.sent.as_ref();
        if let Some(room) = sent.and_then(|sent| sent.sends.room()) {
            self.quota = Some(Arc::clone(room));
        }
    }

    /// The file as it is `now`, with the `data` in it, and one change.
    fn new(by: Requester, now: &FileNow, data: Vec<u8>, mut room: Room, edit: &Edit<'_>) -> Self {
        // It is no longer the buffer that was about to go.
        room.set_leaving(false);
        let mut buffer = Self {
            by,
            under: None,
            handed_over: false,
            from: now.object,
            data: Arc::new(data),
            room,
            stored: now.size,
            quota: None,
            let_in_for: now.object,
            changes: Changes::default(),
            writes: 0,
            sent: None,
            since: Instant::now(),
            last: Instant::now(),
            written: 0,
            asked: 0,
        };
        buffer.apply(edit);
        buffer
    }

    /// Have room for the edit.
    fn grow(&mut self, edit: &Edit<'_>) -> Result<(), Full> {
        if self.room.is_leaving() {
            return Err(Full::Leaving);
        }
        if self.may_go(Wanted::Here) {
            self.room.grow(edit.end())
        } else {
            self.room.grow_in_turn(edit.end())
        }
    }

    /// Whether its turn is over, so that it may be stored to make room. If a
    /// file went at once, clients that write to more than there is room for
    /// would have their files stored and read again for every write.
    /// Another tenant does not wait that long.
    fn may_go(&self, wanted: Wanted) -> bool {
        const IDLE: Duration = Duration::from_secs(1);
        let long = match wanted {
            Wanted::Here => Duration::from_secs(10),
            Wanted::Elsewhere => Duration::from_secs(1),
        };
        self.written >= self.data.len() as u64 / 4
            || self.last.elapsed() >= IDLE
            || self.since.elapsed() >= long
    }

    fn apply(&mut self, edit: &Edit<'_>) {
        self.changes.note(edit);
        // Copies the file only while a flush of it is under way.
        let file = Arc::make_mut(&mut self.data);
        match edit {
            Edit::Write(end, data) => {
                if file.len() < *end {
                    file.resize(*end, 0);
                }
                file[end - data.len()..*end].copy_from_slice(data);
            }
            Edit::Size(size) => file.resize(*size, 0),
        }
        self.writes += 1;
        self.written += edit.bytes() as u64;
        self.last = Instant::now();
    }
}

/// A name in a directory.
#[derive(Clone, Debug)]
pub struct Place {
    /// The path from the namespace root.
    path: String,
    /// The directory a client named; by now it may have another path.
    dir: Option<FileHandle>,
    /// What a client wants the mode of a thing to be that is made here.
    mode: Option<u32>,
}

impl Place {
    /// The place where something is to be made with this mode.
    #[must_use]
    pub fn with_mode(self, mode: Option<u32>) -> Self {
        Self { mode, ..self }
    }
}

impl std::ops::Deref for Place {
    type Target = str;
    fn deref(&self) -> &str {
        &self.path
    }
}

impl From<&Place> for Place {
    fn from(place: &Place) -> Self {
        place.clone()
    }
}

impl From<&str> for Place {
    fn from(path: &str) -> Self {
        Self {
            path: path.to_owned(),
            dir: None,
            mode: None,
        }
    }
}

impl From<&String> for Place {
    fn from(path: &String) -> Self {
        path.as_str().into()
    }
}

/// The longest component of a path, as PATHCONF and `FATTR4_MAXNAME` say.
pub const MAX_NAME_BYTES: usize = 255;

/// The longest target of a symlink: the row holds it, and a client follows no
/// longer path (`PATH_MAX`).
const MAX_SYMLINK_BYTES: usize = 4096;

/// Whether this can be the name of an entry in a directory.
fn is_name(name: &str) -> bool {
    !(matches!(name, "" | "." | "..") || name.contains(['/', '\0']))
}

/// The path of `name` in the directory `dir`.
fn within(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_owned();
    }
    format!("{dir}/{name}")
}

/// What `path` is called in the directory `dir`, if it is right in there and
/// is something NFS can name: an S3 key may be anything.
fn name_in<'a>(dir: &str, path: &'a str) -> Option<&'a str> {
    let name = match dir {
        "" => path,
        dir => path.strip_prefix(dir)?.strip_prefix('/')?,
    };
    (is_name(name) && name.len() <= MAX_NAME_BYTES).then_some(name)
}

/// Whether `path` is somewhere below the directory `dir`.
fn is_below(dir: &str, path: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn gone() -> GatewayError {
    GatewayError::NotFound("the file is gone".into())
}

fn missing() -> GatewayError {
    GatewayError::NotFound("nothing has the name".into())
}

fn is_directory(now: &FileNow) -> bool {
    now.kind == NodeKind::Directory
}

/// Where `data` ends when it is written at `offset`.
fn end_of(offset: u64, data: &[u8]) -> Result<usize, GatewayError> {
    let end = offset.checked_add(data.len() as u64);
    let end = end.filter(|e| *e <= MAX_FILE_BYTES);
    end.and_then(|e| usize::try_from(e).ok())
        .ok_or(GatewayError::FileTooLarge)
}

/// The largest file this server takes. A file is written as one object from
/// memory, and the gateway counts its bytes in 32 bits.
pub const MAX_FILE_BYTES: u64 = u32::MAX as u64;

/// What to do if the file to create is there (RFC 1813 §3.3.8, RFC 8881
/// §18.16.3).
#[derive(Clone, Copy, Debug)]
pub enum CreateHow {
    /// Open it, and set its size if there is one.
    Unchecked { size: Option<u64> },
    /// Refuse.
    Guarded,
    /// Refuse, unless it was created with the same verifier.
    Exclusive([u8; 8]),
}

/// What WRITE and COMMIT answer, so that a client sees that this server was
/// started again and has lost what was not committed.
pub(crate) type WriteVerifier = [u8; 8];

pub(crate) fn new_write_verifier() -> WriteVerifier {
    let mut verifier = [0; 8];
    verifier.copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[..8]);
    verifier
}

/// An object, the namespace it is in and the tenant it belongs to.
type ObjectOf = (NamespaceId, OrgId, CompositionId);

/// The handle and the attributes of what a name leads to.
fn seen(now: &FileNow) -> (FileHandle, NfsAttrs) {
    let fh = handle_of(&now.kind, now.file);
    (fh, attrs_of(&fh, now))
}

/// The handle of a file, a directory or a symlink.
pub(crate) fn handle_of<T>(kind: &NodeKind<T>, file: CompositionId) -> FileHandle {
    let mark = match kind {
        NodeKind::File => FILE_MARK,
        NodeKind::Directory => DIRECTORY_MARK,
        NodeKind::Symlink(_) => SYMLINK_MARK,
    };
    marked_handle(file.0, mark)
}

fn attrs_of(fh: &FileHandle, now: &FileNow) -> NfsAttrs {
    let view = now.view.clone();
    let (file_type, size, mode) = match &now.kind {
        NodeKind::File => (FileType::Regular, now.size, 0o644),
        NodeKind::Symlink(target) => (FileType::Symlink, target.len() as u64, 0o777),
        NodeKind::Directory => return directory_attrs(fh).seen_as(view, now.rights),
    };
    let version = number(now.object.0.as_bytes());
    NfsAttrs {
        file_type,
        size,
        mode,
        nlink: 1,
        uid: 0,
        gid: 0,
        view: None,
        fileid: number(fh),
        version,
        change: version,
        modified: modified(now),
    }
    .seen_as(view, now.rights)
}

impl NfsAttrs {
    /// With what the rights list shows, which `change` set.
    fn seen_as(mut self, view: Option<View>, change: Option<uuid::Uuid>) -> Self {
        // The bits of a symlink say nothing anywhere.
        if let Some(view) = view
            .as_ref()
            .filter(|_| self.file_type != FileType::Symlink)
        {
            self.mode = view.mode;
        }
        // Both halves: a request that is sent again repeats the first.
        let both = |change: uuid::Uuid| number(change.as_bytes()) ^ number(&change.as_bytes()[8..]);
        self.change ^= change.map_or(0, both);
        self.gid = view.as_ref().map_or(0, |view| view.group_number);
        // Somebody's, and no user of the client's.
        self.uid = view
            .as_ref()
            .and_then(|view| view.owner.as_ref())
            .map_or(0, |_| NOBODY);
        self.view = view;
        self
    }
}

/// See [`NfsContext::read_version`].
#[cfg(feature = "native")]
pub(crate) struct OfVersion {
    /// See [`NfsAttrs::version`]. `None`: something that was written is not stored.
    pub version: Option<u64>,
    /// Of the whole file.
    pub size: u64,
    pub data: Vec<u8>,
}

/// Somebody else, to a client that knows its own users only.
pub(crate) const NOBODY: u32 = 65534;

/// Why an ACL was not set.
pub(crate) enum AclRefused {
    /// It cannot be a rights list.
    Unfit(nfs4_acl::Unfit),
    By(GatewayError),
}

const ACCESS_READ: u32 = 0x01;
const ACCESS_LOOKUP: u32 = 0x02;
const ACCESS_MODIFY: u32 = 0x04;
const ACCESS_EXTEND: u32 = 0x08;
const ACCESS_DELETE: u32 = 0x10;
const ACCESS_EXECUTE: u32 = 0x20;
/// All of them.
pub(crate) const ACCESS_ALL: u32 = 0x3F;

/// The ACCESS bits for `rights`. Linux makes or removes a name only in a directory
/// that has MODIFY, EXTEND and, to remove, DELETE. So whoever may do one of the two
/// gets all three, and the server refuses the other.
fn access_bits(directory: bool, rights: Rights) -> u32 {
    const CHANGE: u32 = ACCESS_MODIFY | ACCESS_EXTEND;
    let bits = if directory {
        [
            (Right::List, ACCESS_READ),
            (Right::Pass, ACCESS_LOOKUP | ACCESS_EXECUTE),
            (Right::Add, CHANGE | ACCESS_DELETE),
            (Right::Delete, CHANGE | ACCESS_DELETE),
        ]
    } else {
        [
            // A program that may be read may be run.
            (Right::Read, ACCESS_READ | ACCESS_EXECUTE),
            (Right::Write, CHANGE),
            (Right::Delete, ACCESS_DELETE),
            (Right::Pass, 0),
        ]
    };
    let has = bits.iter().filter(|(right, _)| rights.has(*right));
    has.fold(0, |all, (_, bits)| all | bits)
}

/// Which names are in a directory is not part of its row, so a client that
/// has it cached is told each time that it may have changed. An `NFSv4` client
/// goes by `change` alone: with one that stays, it shows an old listing.
pub(crate) fn directory_attrs(fh: &FileHandle) -> NfsAttrs {
    let now = time_now();
    NfsAttrs {
        file_type: FileType::Directory,
        size: 4096,
        mode: 0o755,
        nlink: 2,
        uid: 0,
        gid: 0,
        view: None,
        fileid: number(fh),
        version: number(fh),
        change: u64::try_from(now.as_nanos()).unwrap_or(u64::MAX),
        modified: now,
    }
}

/// When this version of the file was written. Two versions of one millisecond
/// have different times too: the rest comes from the object's id.
fn modified(now: &FileNow) -> Duration {
    if now.at_ms == 0 {
        // Not known, for an object without a name.
        return time_now();
    }
    let below = number(now.object.0.as_bytes()) % 1_000_000;
    Duration::from_millis(now.at_ms) + Duration::from_nanos(below)
}

fn time_now() -> Duration {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.unwrap_or_default()
}

fn number(id: &[u8]) -> u64 {
    u64::from_le_bytes(id[..8].try_into().unwrap_or([0; 8]))
}

#[cfg(test)]
mod tests {
    //! Unit tests for the NFS write-buffer + flush_writes path.
    //!
    //! These pin the sustained-write contract per #50 (F-1): multiple
    //! NFS WRITE ops to the same fh, with intervening per-write
    //! flushes (the NFSv3 stable>=1 path, and the NFSv4 COMMIT-after-
    //! each-WRITE path that Linux sends under fio --direct=1), MUST
    //! yield a final composition containing the CONCATENATION of all
    //! writes. Pre-fix the second + subsequent flushes hit the
    //! `create_at` idempotent no-op in mem_gateway.rs:2146 and the
    //! data was silently dropped.
    use super::*;
    use crate::mem_gateway::InMemoryGateway;
    use crate::nfs::NfsGateway;
    use kiseki_chunk::store::ChunkStore;
    use kiseki_chunk::{AsyncChunkOps, ChunkError};
    use kiseki_common::ids::ChunkId;
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_crypto::envelope::Envelope;
    use kiseki_crypto::keys::SystemMasterKey;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn ctx() -> NfsContext<InMemoryGateway> {
        context_over(gateway())
    }

    /// A holder whose answer was lost asks again, and may not hear that all is well because
    /// others filled the table meanwhile.
    #[test]
    fn a_full_table_of_refusals_has_everybody_send_again() {
        let ctx = ctx();
        let (file, lease) = (
            CompositionId(uuid::Uuid::from_u128(7)),
            uuid::Uuid::from_u128(1),
        );
        let proof = LeaseProof {
            file: kiseki_log::leases::LeasedFile::new(namespace(), file.0),
            id: lease,
            token: 1,
        };
        let ctx = ctx.with_leases(&[proof], Some([1; 8]));
        ctx.remember_changed(file, lease);
        assert!(ctx.changed_meanwhile(file, true).is_err());
        let before = ctx.write_verifier();
        for n in 2..=MAX_UNANSWERED as u128 {
            ctx.remember_changed(file, uuid::Uuid::from_u128(n));
        }
        assert!(ctx.changed_meanwhile(file, true).is_err(), "asked again");
        assert_eq!(ctx.write_verifier(), before);
        ctx.remember_changed(file, uuid::Uuid::from_u128(0));
        assert_ne!(ctx.write_verifier(), before);
    }

    /// ADR-040 D12. Whoever asks is told that nobody knows whether it was stored, but not for ever.
    #[test]
    fn what_may_be_stored_is_said_to_everybody_for_a_while() {
        let ctx = ctx();
        let file = |n| CompositionId(uuid::Uuid::from_u128(n));
        let before = ctx.write_verifier();
        ctx.remember_may_be_stored(file(7));
        for n in [8, 9, 10] {
            ctx.may_be_stored().insert(file(n), ago(120));
        }
        // Those who commit do not each bring a new verifier.
        for n in [7, 7, 8, 9, 10] {
            assert!(ctx.is_stored(file(n)).is_err());
        }
        assert!(ctx.is_stored(file(11)).is_ok());
        assert_eq!(ctx.write_verifier(), before);
        // Who comes only after this, as it was held back, sends it again.
        ctx.end_what_is_not_known();
        assert_ne!(ctx.write_verifier(), before);
        assert!([8, 9, 10].iter().all(|n| ctx.is_stored(file(*n)).is_ok()));
        assert!(ctx.is_stored(file(7)).is_err());
        let before = ctx.write_verifier();
        ctx.end_what_is_not_known();
        assert_eq!(ctx.write_verifier(), before, "once is enough");
        for n in 100..99 + MAX_UNANSWERED as u128 {
            ctx.remember_may_be_stored(file(n));
        }
        assert_eq!(ctx.write_verifier(), before, "there was room");
        ctx.remember_may_be_stored(file(8));
        assert_ne!(ctx.write_verifier(), before, "no room: all send again");
    }

    /// So a file is written again soon, and not when somebody commits it an hour later.
    #[tokio::test(start_paused = true)]
    async fn what_may_be_stored_ends_without_a_commit() {
        let ctx = ctx();
        let file = CompositionId(uuid::Uuid::from_u128(7));
        ctx.may_be_stored().insert(file, ago(120));
        let before = ctx.write_verifier();
        let sweep = crate::nfs_server::end_names_with_their_keys(Arc::downgrade(&ctx.shared));
        let minute = Duration::from_secs(61);
        assert!(tokio::time::timeout(minute, sweep).await.is_err());
        assert!(ctx.may_be_stored().is_empty());
        assert_ne!(ctx.write_verifier(), before);
    }

    fn context_over<G: GatewayOps>(gw: G) -> NfsContext<G> {
        NfsContext::new(
            NfsGateway::new(gw),
            Requester::unidentified(tenant()),
            namespace(),
        )
    }

    fn tenant() -> OrgId {
        OrgId(uuid::Uuid::nil())
    }

    fn namespace() -> NamespaceId {
        NamespaceId(uuid::Uuid::from_u128(1))
    }

    fn gateway() -> InMemoryGateway {
        gateway_over(kiseki_chunk::arc_async(ChunkStore::new()))
    }

    fn gateway_over(chunks: Arc<dyn AsyncChunkOps>) -> InMemoryGateway {
        let master_key = SystemMasterKey::new([0u8; 32], KeyEpoch(1));
        let store = CompositionStore::new();
        store.add_namespace(kiseki_composition::namespace::Namespace {
            id: namespace(),
            tenant_id: tenant(),
            shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),

            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        InMemoryGateway::new(store, chunks, master_key)
    }

    /// What a client wrote and never committed is stored once it is old.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_was_written_long_ago_is_stored() {
        let gw = std::sync::Arc::new(gateway());
        let writer = context_over(std::sync::Arc::clone(&gw));
        let fh = writer.open_or_create("f", CreateHow::Guarded);
        let fh = fh.await.unwrap();
        writer.buffer_write(&fh, 0, b"data").await.unwrap();
        writer.shared.store_old(Duration::from_secs(60)).await;
        assert!(writer.holds_clear_text());
        writer.shared.store_old(Duration::ZERO).await;
        assert!(!writer.holds_clear_text());
        let other = context_over(gw);
        assert_eq!(other.getattr(&fh).await.unwrap().size, 4);
    }

    type Node = std::sync::Arc<NfsContext<std::sync::Arc<InMemoryGateway>>>;

    /// One server's file layers, one for each of two clients that write.
    fn two_with_room(bytes: u64) -> (std::sync::Arc<WriteMemory>, [Node; 2]) {
        let gw = std::sync::Arc::new(gateway().with_write_memory(bytes));
        let two = [(); 2].map(|()| std::sync::Arc::new(context_over(std::sync::Arc::clone(&gw))));
        (gw.write_memory(), two)
    }

    /// A store that takes 20 ms for a chunk of 1,000 bytes or more, and counts
    /// the bytes.
    struct Slow {
        inner: Arc<dyn AsyncChunkOps>,
        stored: AtomicUsize,
        /// Reads wait as long as somebody has this.
        reading: tokio::sync::RwLock<()>,
        reads: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl AsyncChunkOps for Slow {
        async fn write_chunk(&self, chunk: Envelope, pool: &str) -> Result<bool, ChunkError> {
            self.stored
                .fetch_add(chunk.ciphertext.len(), Ordering::Relaxed);
            if chunk.ciphertext.len() >= 1_000 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            self.inner.write_chunk(chunk, pool).await
        }
        async fn read_chunk(&self, id: &ChunkId, len: Option<u64>) -> Result<Envelope, ChunkError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let _reading = self.reading.read().await;
            self.inner.read_chunk(id, len).await
        }
        async fn increment_refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
            self.inner.increment_refcount(id).await
        }
        async fn try_increment_if_exists(&self, id: &ChunkId) -> Result<Option<u64>, ChunkError> {
            self.inner.try_increment_if_exists(id).await
        }
        async fn decrement_refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
            self.inner.decrement_refcount(id).await
        }
        async fn set_retention_hold(&self, id: &ChunkId, name: &str) -> Result<(), ChunkError> {
            self.inner.set_retention_hold(id, name).await
        }
        async fn release_retention_hold(&self, id: &ChunkId, name: &str) -> Result<(), ChunkError> {
            self.inner.release_retention_hold(id, name).await
        }
        async fn gc(&self) -> u64 {
            self.inner.gc().await
        }
        async fn refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
            self.inner.refcount(id).await
        }
    }

    type Files = Arc<NfsContext<Arc<InMemoryGateway>>>;

    /// A server with a slow store that makes room.
    fn slow_server(bytes: u64) -> (Arc<Slow>, Arc<WriteMemory>, Files) {
        let slow = Arc::new(Slow {
            inner: kiseki_chunk::arc_async(ChunkStore::new()),
            stored: AtomicUsize::new(0),
            reading: tokio::sync::RwLock::new(()),
            reads: AtomicUsize::new(0),
        });
        let gw = gateway_over(Arc::clone(&slow) as _).with_write_memory(bytes);
        let gw = Arc::new(gw);
        let files = Arc::new(context_over(Arc::clone(&gw)));
        crate::nfs_server::watch(files.shared());
        (slow, gw.write_memory(), files)
    }

    /// As a client does that is told to ask again: but not for ever.
    async fn ask<T, F: std::future::Future<Output = Result<T, GatewayError>>>(
        f: impl Fn() -> F,
    ) -> T {
        let began = Instant::now();
        loop {
            match f().await {
                Err(GatewayError::ServiceUnavailable(_)) => {}
                done => return done.unwrap(),
            }
            assert!(began.elapsed() < Duration::from_secs(20), "never any room");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Clients that write into a file all the time do not keep its room from
    /// others.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_written_in_place_gives_its_room_back() {
        let (_, memory, at) = slow_server(20_000);
        let busy = new_file(&at, "busy").await;
        at.buffer_write(&busy, 0, &[1; 9_000]).await.unwrap();
        let writers: Vec<_> = (0..4_u64)
            .map(|i| {
                let at = Arc::clone(&at);
                tokio::spawn(async move {
                    loop {
                        ask(|| at.buffer_write(&busy, i * 100, &[2; 100])).await;
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        for i in 0..5 {
            let other = new_file(&at, &format!("{i}")).await;
            ask(|| at.buffer_write(&other, 0, &[3; 2_000])).await;
            at.commit_writes(&other).await.unwrap();
        }
        for writer in &writers {
            assert!(!writer.is_finished());
            writer.abort();
        }
        assert!(memory.held() <= 10_000);
    }

    /// Many small files do not keep a large one waiting for ever.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_large_file_gets_its_turn() {
        let (_, _, at) = slow_server(20_000);
        let large = new_file(&at, "large").await;
        ask(|| at.write_at(&large, 0, &[1; 9_000], 2)).await;
        let small: Vec<_> = (0..16)
            .map(|i| {
                let at = Arc::clone(&at);
                tokio::spawn(async move {
                    for n in 0..u32::MAX {
                        let fh = new_file(&at, &format!("{i}-{n}")).await;
                        ask(|| at.buffer_write(&fh, 0, &[2; 1_000])).await;
                        ask(|| at.commit_writes(&fh)).await;
                    }
                })
            })
            .collect();
        for i in 0..5 {
            ask(|| at.buffer_write(&large, i, b"x")).await;
            ask(|| at.commit_writes(&large)).await;
        }
        for client in &small {
            assert!(!client.is_finished());
            client.abort();
        }
    }

    /// Two streams that do not fit take turns. If each evicted the other at
    /// every write, much more would be stored than was written.
    #[tokio::test(flavor = "multi_thread")]
    async fn streams_take_turns() {
        const PARTS: u64 = 90;
        let (slow, _, at) = slow_server(2_000_000);
        let streams = [1_u8, 2].map(|i| {
            let at = Arc::clone(&at);
            tokio::spawn(async move {
                let fh = new_file(&at, &format!("{i}")).await;
                let part = [i; 10_000];
                for n in 0..PARTS {
                    ask(|| at.buffer_write(&fh, n * 10_000, &part)).await;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                ask(|| at.commit_writes(&fh)).await;
                let got = at.read(&fh, 0, 1_000_000).await.unwrap().data;
                assert!(got == vec![i; 900_000], "stream {i}");
            })
        });
        for stream in streams {
            stream.await.unwrap();
        }
        let stored = slow.stored.load(Ordering::Relaxed);
        assert!(stored < 10 * 1_800_000, "{stored} bytes stored");
    }

    /// Files that all changed on another node: their COMMITs load them again,
    /// and only one at a time goes over the limit for that.
    #[tokio::test(flavor = "multi_thread")]
    async fn commits_of_changed_files_do_not_take_the_node() {
        let (_, memory, at) = slow_server(20_000);
        let mut files = Vec::new();
        for i in 0..16 {
            let name = format!("{i}");
            let fh = new_file(&at, &name).await;
            at.buffer_write(&fh, 0, b"x").await.unwrap();
            let put = elsewhere(&name, vec![7; 9_000]);
            at.gateway.write(put).await.unwrap();
            files.push(fh);
        }
        let before = at.write_verifier();
        let commits =
            futures::future::join_all(files.iter().map(|fh| ask(|| at.commit_writes(fh))));
        tokio::pin!(commits);
        let mut most = 0;
        loop {
            tokio::select! {
                _ = &mut commits => break,
                () = tokio::time::sleep(Duration::from_millis(1)) => most = most.max(memory.held()),
            }
        }
        assert!(most > 10_000, "{most}: they were not at work together");
        assert!(most <= 20_000 + 10_000, "{most} bytes held");
        // Before its COMMIT came, a file may have been stored to make room, and
        // then its client has to write again.
        let told = at.write_verifier() != before;
        for fh in &files {
            let got = at.read(fh, 0, 10_000).await.unwrap().data;
            assert_eq!((got[1], got.len()), (7, 9_000));
            assert!(got[0] == b'x' || told);
        }
        assert_eq!(memory.held(), 0);
    }

    /// Whoever was told to ask again keeps what was written, also when the file
    /// is stored because somebody else waits for room.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_commit_keeps_the_data() {
        let (_, memory, at) = slow_server(20_000);
        let first = new_file(&at, "first").await;
        at.buffer_write(&first, 0, &[1; 9_000]).await.unwrap();
        // It takes the one place over the limit.
        let put = elsewhere("first", vec![7; 10_000]);
        at.gateway.write(put).await.unwrap();
        let fh = new_file(&at, "f").await;
        at.buffer_write(&fh, 0, b"x").await.unwrap();
        let put = elsewhere("f", vec![7; 9_000]);
        at.gateway.write(put).await.unwrap();
        let before = at.write_verifier();
        let (_, refused) = tokio::join!(at.commit_writes(&first), at.commit_writes(&fh));
        assert!(
            matches!(refused, Err(GatewayError::ServiceUnavailable(_))),
            "{refused:?}"
        );
        // A large file makes the server store `f`.
        let other = new_file(&at, "other").await;
        ask(|| at.buffer_write(&other, 0, &[3; 10_000])).await;
        assert_eq!(memory.held(), 10_000);
        assert_eq!(at.write_verifier(), before);
        let got = at.read(&fh, 0, 10_000).await.unwrap().data;
        assert_eq!((got[0], got[1], got.len()), (b'x', 7, 9_000));
    }

    fn buffer_with(data: Vec<u8>) -> WriteBuffer {
        let file = CompositionId(uuid::Uuid::nil());
        WriteBuffer {
            by: Requester::unidentified(tenant()),
            under: None,
            handed_over: false,
            from: file,
            data: Arc::new(data),
            room: WriteMemory::new(0).room(tenant(), file),
            stored: 0,
            quota: None,
            let_in_for: file,
            changes: Changes::default(),
            writes: 0,
            sent: None,
            since: Instant::now(),
            last: Instant::now(),
            written: 0,
            asked: 0,
        }
    }

    fn ago(seconds: u64) -> Instant {
        Instant::now()
            .checked_sub(Duration::from_secs(seconds))
            .unwrap()
    }

    /// A turn is long for the tenant's own files, and short if another tenant
    /// waits.
    #[test]
    fn a_turn_ends() {
        let turn = |change: fn(&mut WriteBuffer)| {
            let mut buffer = buffer_with(vec![0; 400]);
            change(&mut buffer);
            [Wanted::Here, Wanted::Elsewhere].map(|w| buffer.may_go(w))
        };
        assert_eq!(turn(|_| ()), [false, false]);
        assert_eq!(turn(|b| b.written = 99), [false, false]);
        assert_eq!(turn(|b| b.written = 100), [true, true]);
        assert_eq!(turn(|b| b.last = ago(1)), [true, true]);
        assert_eq!(turn(|b| b.since = ago(1)), [false, true]);
        assert_eq!(turn(|b| b.since = ago(10)), [true, true]);
    }

    /// A small change to a large file does not have it stored at once because
    /// another one waits.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_has_its_turn() {
        let (memory, [at, _]) = two_with_room(2_000);
        let fh = new_file(&at, "f").await;
        let file = at.file_of(&fh).unwrap();
        at.write_at(&fh, 0, &[1; 800], 2).await.unwrap();
        at.buffer_write(&fh, 0, b"x").await.unwrap();
        let mut next = memory.room(tenant(), CompositionId(uuid::Uuid::new_v4()));
        assert!(next.grow(500).is_err());
        at.shared.make_room().await;
        assert!(at.buffers().contains_key(&file));
        at.buffers().get_mut(&file).unwrap().last = ago(1);
        at.shared.make_room().await;
        assert!(!at.buffers().contains_key(&file));
        next.grow(500).unwrap();
    }

    /// Clients that store each write at once, several at a time, are always at
    /// work on their file. It gives its room back all the same.
    #[tokio::test(flavor = "multi_thread")]
    async fn overlapping_stable_writes_give_the_room_back() {
        let (_, _, at) = slow_server(20_000);
        let busy = new_file(&at, "busy").await;
        at.write_at(&busy, 0, &[1; 10_000], 2).await.unwrap();
        let writers: Vec<_> = (0..4_u64)
            .map(|i| {
                let at = Arc::clone(&at);
                tokio::spawn(async move {
                    loop {
                        ask(|| at.write_at(&busy, i * 100, &[2; 100], 2)).await;
                    }
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(50)).await;
        for i in 0..5 {
            let other = new_file(&at, &format!("{i}")).await;
            ask(|| at.buffer_write(&other, 0, &[3; 200])).await;
            at.commit_writes(&other).await.unwrap();
        }
        for writer in &writers {
            assert!(!writer.is_finished());
            writer.abort();
        }
    }

    /// A COMMIT that comes while the file is being stored to make room counts.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_commit_during_an_eviction_keeps_the_data() {
        let (_, _, at) = slow_server(20_000);
        let fh = new_file(&at, "f").await;
        at.buffer_write(&fh, 0, b"x").await.unwrap();
        let put = elsewhere("f", vec![7; 900]);
        at.gateway.write(put).await.unwrap();
        let before = at.write_verifier();
        // First the eviction waits for the file, and then the COMMIT.
        let locked = at.lock_file(at.file_of(&fh).unwrap()).await;
        let soon = || tokio::time::sleep(Duration::from_millis(5));
        let committed = async {
            soon().await;
            at.commit_writes(&fh).await
        };
        let unlock = async {
            soon().await;
            soon().await;
            drop(locked);
        };
        let (evicted, committed, ()) = tokio::join!(at.store_all(&fh), committed, unlock);
        assert!(evicted.unwrap());
        committed.unwrap();
        assert_eq!(at.write_verifier(), before);
        let got = at.read(&fh, 0, 10_000).await.unwrap().data;
        assert_eq!((got[0], got[1], got.len()), (b'x', 7, 900));
    }

    /// Several writes to one stored file at once load it once.
    #[tokio::test(flavor = "multi_thread")]
    async fn writers_of_one_file_share_its_room() {
        let (_, memory, at) = slow_server(20_000);
        let fh = new_file(&at, "f").await;
        at.write_at(&fh, 0, &[1; 6_000], 2).await.unwrap();
        for stable in [0, 2] {
            let writes = (0..16).map(|i| at.write_at(&fh, i * 100, &[2; 100], stable));
            let writes = futures::future::try_join_all(writes);
            tokio::pin!(writes);
            let mut most = 0;
            loop {
                tokio::select! {
                    done = &mut writes => break drop(done.unwrap()),
                    () = tokio::time::sleep(Duration::from_millis(1)) => most = most.max(memory.held()),
                }
            }
            assert!(most <= 6_000, "{most} bytes held");
            at.commit_writes(&fh).await.unwrap();
            // Nothing of it is in the way of the next one.
            let other = new_file(&at, &format!("{stable}")).await;
            at.buffer_write(&other, 0, &[3; 10_000]).await.unwrap();
            at.commit_writes(&other).await.unwrap();
        }
    }

    /// A stable write or a SETATTR that is refused says nothing about what
    /// others wrote to the file.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_size_drops_nothing() {
        let (memory, [at, _]) = two_with_room(2_000);
        let fh = new_file(&at, "f").await;
        at.buffer_write(&fh, 0, &[1; 700]).await.unwrap();
        let before = at.write_verifier();
        let far = at.write_at(&fh, 1_000, b"x", 2).await.map(drop);
        for refused in [far, at.set_size(&fh, 1_001).await] {
            assert!(matches!(refused, Err(GatewayError::FileTooLarge)));
        }
        assert_eq!((memory.held(), at.write_verifier()), (700, before));
        at.commit_writes(&fh).await.unwrap();
        assert_eq!(at.getattr(&fh).await.unwrap().size, 700);
    }

    /// The file was stored elsewhere, and the log refuses a stable write to it.
    /// What others wrote goes only if that write can be made again, and stays
    /// if a COMMIT waits for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_contested_write_drops_nothing_for_nothing() {
        for (asked, full) in [(false, false), (false, true), (true, false)] {
            let (memory, [at, _]) = two_with_room(2_000);
            let fh = new_file(&at, "f").await;
            let file = at.file_of(&fh).unwrap();
            at.buffer_write(&fh, 0, &[1; 104]).await.unwrap();
            let put = elsewhere("f", vec![7; 600]);
            at.gateway.write(put).await.unwrap();
            if asked {
                at.buffers().get_mut(&file).unwrap().asked = 1;
            }
            // Another file has the tenant's room, and maybe goes over it.
            let mut large = memory.room(tenant(), CompositionId(uuid::Uuid::new_v4()));
            large.grow(890).unwrap();
            assert!(large.grow_over(if full { 1_000 } else { 890 }));
            let before = at.write_verifier();
            let answer = at.write_at(&fh, 100, b"mine", 2).await;
            let kept = at.write_verifier() == before;
            if full {
                assert!(matches!(answer, Err(GatewayError::ServiceUnavailable(_))));
                assert!(kept);
                assert_eq!(at.buffers()[&file].data[..100], [1; 100]);
                continue;
            }
            answer.unwrap();
            assert_eq!(kept, asked);
            let got = at.read(&fh, 0, 1_000).await.unwrap().data;
            assert_eq!((&got[100..104], got.len()), (&b"mine"[..], 600));
            assert_eq!(got[..100], [if asked { 1 } else { 7 }; 100]);
        }
    }

    /// So is what a COMMIT waits for that comes while the file is read.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_commit_during_a_contested_write_keeps_the_data() {
        let (slow, _, at) = slow_server(200_000);
        let fh = new_file(&at, "f").await;
        at.buffer_write(&fh, 0, &[1; 100]).await.unwrap();
        let put = elsewhere("f", vec![7; 9_000]);
        at.gateway.write(put).await.unwrap();
        let verifier = at.write_verifier();
        let stop = slow.reading.write().await;
        let write = at.write_at(&fh, 200, b"mine", 2);
        let commit = async {
            while slow.reads.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let commit = at.commit_writes(&fh);
            tokio::pin!(commit);
            assert!(futures::poll!(&mut commit).is_pending());
            drop(stop);
            commit.await
        };
        let (write, commit) = tokio::join!(write, commit);
        write.unwrap();
        commit.unwrap();
        let got = at.read(&fh, 0, 10_000).await.unwrap().data;
        assert_eq!((got[0], &got[200..204], got[300]), (1, &b"mine"[..], 7));
        assert_eq!(at.write_verifier(), verifier);
    }

    /// While a write waits for room, others can store the file.
    #[tokio::test(flavor = "multi_thread")]
    async fn who_waits_has_nothing_locked() {
        let (memory, [at, _]) = two_with_room(2_000);
        let fh = new_file(&at, "f").await;
        at.buffer_write(&fh, 0, &[1; 100]).await.unwrap();
        let mut large = memory.room(tenant(), CompositionId(uuid::Uuid::new_v4()));
        large.grow(800).unwrap();
        let write = at.write_at(&fh, 100, &[2; 200], 2);
        let commit = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let began = Instant::now();
            at.commit_writes(&fh).await.unwrap();
            began.elapsed()
        };
        let (write, took) = tokio::join!(write, commit);
        assert!(matches!(write, Err(GatewayError::ServiceUnavailable(_))));
        assert!(took < Duration::from_millis(300), "{took:?}");
    }

    /// A file that could not be stored to make room takes writes again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_does_not_go_takes_writes() {
        let (memory, [at, _]) = two_with_room(2_000);
        let fh = new_file(&at, "f").await;
        let file = at.file_of(&fh).unwrap();
        at.buffer_write(&fh, 0, &[1; 100]).await.unwrap();
        let put = elsewhere("f", vec![7; 600]);
        at.gateway.write(put).await.unwrap();
        at.buffers().get_mut(&file).unwrap().asked = 1;
        // The one file that may go over the limit is another one.
        let room = || memory.room(tenant(), CompositionId(uuid::Uuid::new_v4()));
        let (mut large, mut next) = (room(), room());
        large.grow(800).unwrap();
        assert!(large.grow_over(1_000));
        assert!(next.grow(1).is_err());
        at.shared.make_room().await;
        assert!(at.buffers().contains_key(&file));
        at.buffer_write(&fh, 0, b"x").await.unwrap();
    }

    /// Two files that fill the memory, and a client that extends each and
    /// waits for that: neither keeps the other from being stored.
    #[tokio::test(flavor = "multi_thread")]
    async fn stable_writes_do_not_wait_for_each_other() {
        let (_, memory, at) = slow_server(20_000);
        let files = [new_file(&at, "1").await, new_file(&at, "2").await];
        for fh in &files {
            at.buffer_write(fh, 0, &[1; 5_000]).await.unwrap();
        }
        let [one, two] = files
            .each_ref()
            .map(|fh| at.write_at(fh, 5_000, &[2; 100], 2));
        let (one, two) = tokio::join!(one, two);
        assert_eq!((one.unwrap(), two.unwrap()), (2, 2));
        assert_eq!(memory.held(), 0);
        for fh in &files {
            assert_eq!(at.getattr(fh).await.unwrap().size, 5_100);
        }
    }

    /// What is cut off is not loaded.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_is_too_large_can_be_cut_off() {
        let (memory, [at, _]) = two_with_room(1_000);
        let fh = new_file(&at, "f").await;
        let put = elsewhere("f", (0..900_u32).map(|i| i.to_le_bytes()[0]).collect());
        at.gateway.write(put).await.unwrap();
        let longer = at.buffer_write(&fh, 900, b"x").await;
        assert!(matches!(longer, Err(GatewayError::FileTooLarge)));
        at.set_size(&fh, 100).await.unwrap();
        let got = at.read(&fh, 0, 1_000).await.unwrap().data;
        assert_eq!(got, (0..100).collect::<Vec<u8>>());
        assert_eq!(memory.held(), 0);
    }

    async fn new_file<G: GatewayOps>(at: &NfsContext<G>, name: &str) -> FileHandle {
        let made = at.open_or_create(name, CreateHow::Guarded).await;
        made.unwrap()
    }

    /// A-E4: one byte far out in a file takes the file's whole size here.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_larger_than_a_tenants_share_is_refused() {
        let (memory, [at, _]) = two_with_room(2_000);
        let fh = new_file(&at, "f").await;
        let far = at.buffer_write(&fh, 1_000, b"x").await;
        assert!(matches!(far, Err(GatewayError::FileTooLarge)), "{far:?}");
        let long = at.set_size(&fh, 1_001).await;
        assert!(matches!(long, Err(GatewayError::FileTooLarge)), "{long:?}");
        assert_eq!(memory.held(), 0);
        at.buffer_write(&fh, 999, b"x").await.unwrap();
        assert_eq!(memory.held(), 1_000);
        // It grows no further, and keeps what it has.
        let more = at.buffer_write(&fh, 1_000, b"y").await;
        assert!(matches!(more, Err(GatewayError::FileTooLarge)), "{more:?}");
        at.commit_writes(&fh).await.unwrap();
        assert_eq!(memory.held(), 0);
        assert_eq!(at.getattr(&fh).await.unwrap().size, 1_000);
    }

    /// With nobody to make room, a writer is told to ask again. What others
    /// wrote stays, and the same write succeeds once that is stored.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_without_room_is_to_be_asked_again() {
        let (memory, [a, b]) = two_with_room(2_000);
        let (one, two) = (new_file(&a, "1").await, new_file(&b, "2").await);
        a.buffer_write(&one, 0, &[1; 700]).await.unwrap();
        b.buffer_write(&two, 0, &[2; 300]).await.unwrap();
        for (file, offset) in [(&two, 300), (&one, 700)] {
            let at = if *file == two { &b } else { &a };
            let full = at.buffer_write(file, offset, &[3]).await;
            let again = matches!(full, Err(GatewayError::ServiceUnavailable(_)));
            assert!(again, "{full:?}");
        }
        assert_eq!(memory.held(), 1_000);
        a.commit_writes(&one).await.unwrap();
        b.buffer_write(&two, 300, &[3]).await.unwrap();
        b.commit_writes(&two).await.unwrap();
        assert_eq!(memory.held(), 0);
        for (file, size) in [(one, 700), (two, 301)] {
            assert_eq!(a.getattr(&file).await.unwrap().size, size);
        }
    }

    /// The server stores what clients have not committed when others need the
    /// room, in whichever namespace it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_server_makes_room() {
        let (memory, both) = two_with_room(2_000);
        for at in &both {
            crate::nfs_server::watch(at.shared());
        }
        let mut files = Vec::new();
        for i in 0..12_u8 {
            let at = &both[usize::from(i % 2)];
            let fh = new_file(at, &format!("{i}")).await;
            // In two parts: the second finds a buffer, or that it is stored.
            for part in [0, 200] {
                at.buffer_write(&fh, part, &[i; 200]).await.unwrap();
                assert!(memory.held() <= 1_000);
            }
            files.push(fh);
        }
        for (i, fh) in files.iter().enumerate() {
            let at = &both[i % 2];
            at.commit_writes(fh).await.unwrap();
            let got = at.read(fh, 0, 1_000).await.unwrap().data;
            assert_eq!(got, vec![u8::try_from(i).unwrap(); 400], "file {i}");
        }
        assert_eq!(memory.held(), 0);
    }

    /// Another node made the file larger than what one tenant may take here:
    /// the changes that wait here are given up, and the client is told.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_grew_elsewhere_does_not_take_the_node() {
        let (memory, [at, _]) = two_with_room(2_000);
        let fh = new_file(&at, "f").await;
        at.buffer_write(&fh, 0, b"here").await.unwrap();
        at.gateway
            .write(elsewhere("f", vec![7; 1_001]))
            .await
            .unwrap();
        let before = at.write_verifier();
        let stored = at.commit_writes(&fh).await;
        assert!(
            matches!(stored, Err(GatewayError::FileTooLarge)),
            "{stored:?}"
        );
        assert_ne!(at.write_verifier(), before);
        assert_eq!(memory.held(), 0);
        // One that fits is taken in, also when others hold the rest.
        let fh = new_file(&at, "g").await;
        at.buffer_write(&fh, 0, b"here").await.unwrap();
        let other = new_file(&at, "h").await;
        at.buffer_write(&other, 0, &[1; 900]).await.unwrap();
        at.gateway
            .write(elsewhere("g", vec![b'7'; 800]))
            .await
            .unwrap();
        at.commit_writes(&fh).await.unwrap();
        assert_eq!(memory.held(), 900);
        let got = at.read(&fh, 0, 10).await.unwrap().data;
        assert_eq!(got, b"here777777");
    }

    /// A PUT of the name through S3, or on another node.
    fn elsewhere(name: &str, data: Vec<u8>) -> NfsWriteRequest {
        NfsWriteRequest {
            who: Requester::unidentified(tenant()),
            namespace_id: namespace(),
            data,
            comp_id_override: None,
            name: Some(name.into()),
            continues: None,
        }
    }

    /// A client that keeps a file open sends COMMIT more than once. Readers by
    /// name (S3, another node, a restart) get what the last one stored.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_committed_twice_is_whole_under_its_name() {
        let gw = std::sync::Arc::new(gateway());
        let writer = context_over(std::sync::Arc::clone(&gw));
        let fh = writer
            .open_or_create("f", CreateHow::Guarded)
            .await
            .unwrap();
        for (offset, data) in [(0, b"one "), (4, b"two "), (8, b"more")] {
            writer.buffer_write(&fh, offset, data).await.unwrap();
            writer.flush_writes(&fh).await.unwrap();
        }
        let here = writer.lookup_by_name("f").await.unwrap().unwrap().1.size;
        let elsewhere = context_over(gw).lookup_by_name("f").await;
        assert_eq!((here, elsewhere.unwrap().unwrap().1.size), (12, 12));
    }

    /// Adversary F1 (regression from M3): `mv A B` over an existing `B` must
    /// resolve `B` to `A`'s composition. Rename unbinds only the old name in
    /// the replicated index, so `B`'s replicated binding still named the
    /// overwritten file, and M3 preferred it: the atomic-replace pattern
    /// read back the old content.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rename_over_an_existing_name_resolves_to_the_renamed_file() {
        let ctx = ctx();
        let _ = ctx.write_named("B", vec![b'o'; 100]).await.expect("old B");
        let (a_fh, a_resp) = ctx.write_named("A", vec![b'n'; 200]).await.expect("new A");
        ctx.rename_file("A", "B").await.expect("mv A B");
        let (fh, attrs) = ctx
            .lookup_by_name("B")
            .await
            .expect("answered")
            .expect("lookup B");
        assert_eq!(fh, a_fh, "B resolved to the overwritten file");
        assert_eq!(attrs.size, u64::from(a_resp.count));
    }

    /// I-V2: a rename holds beyond this node's memory. A second context over
    /// the same store is this node after a restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_renamed_file_keeps_its_name_after_a_restart() {
        let gw = std::sync::Arc::new(gateway());
        let before = context_over(std::sync::Arc::clone(&gw));
        let (_, wrote) = before.write_named("old", vec![b'n'; 200]).await.unwrap();
        before.rename_file("old", "new").await.unwrap();
        let after = context_over(gw);
        assert!(after.lookup_by_name("old").await.unwrap().is_none());
        let (_, attrs) = after
            .lookup_by_name("new")
            .await
            .unwrap()
            .expect("the renamed file still has its new name");
        assert_eq!(attrs.size, u64::from(wrote.count));
    }

    /// A writer keeps its handle across a rename. What it has buffered moves
    /// along, and what it writes later goes to the new name, not the old.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_renamed_while_open_is_written_under_its_new_name() {
        let gw = std::sync::Arc::new(gateway());
        let before = context_over(std::sync::Arc::clone(&gw));
        let fh = before
            .open_or_create("log", CreateHow::Guarded)
            .await
            .unwrap();
        before.buffer_write(&fh, 0, b"one ").await.unwrap();
        before.flush_writes(&fh).await.unwrap();
        before.buffer_write(&fh, 4, b"two ").await.unwrap();
        before.rename_file("log", "log.1").await.unwrap();
        before.buffer_write(&fh, 8, b"three").await.unwrap();
        before.flush_writes(&fh).await.unwrap();

        let after = context_over(gw);
        assert!(after.lookup_by_name("log").await.unwrap().is_none());
        let (_, attrs) = after.lookup_by_name("log.1").await.unwrap().unwrap();
        assert_eq!(attrs.size, 13);
    }

    /// A file another node wrote, or this one before a restart, can be renamed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_from_another_node_can_be_renamed() {
        let gw = std::sync::Arc::new(gateway());
        let there = context_over(std::sync::Arc::clone(&gw));
        there.write_named("old", vec![1; 64]).await.unwrap();
        let here = context_over(std::sync::Arc::clone(&gw));
        here.rename_file("old", "new").await.unwrap();
        let after = context_over(gw);
        assert!(after.lookup_by_name("new").await.unwrap().is_some());
        assert!(after.lookup_by_name("old").await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_directory_does_not_replace_a_file() {
        let ctx = ctx();
        ctx.write_named("file", vec![1; 64]).await.unwrap();
        ctx.mkdir("dir").await.unwrap();
        ctx.rename_file("dir", "file").await.unwrap_err();
        let (_, attrs) = ctx.lookup_by_name("file").await.unwrap().unwrap();
        assert_eq!(attrs.size, 64);
        ctx.rename_file("dir", "elsewhere").await.unwrap();
        assert!(ctx.lookup_by_name("elsewhere").await.unwrap().is_some());
    }

    /// A file without data replaces another one, on every node.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_file_renamed_over_another_replaces_it() {
        let gw = std::sync::Arc::new(gateway());
        let before = context_over(std::sync::Arc::clone(&gw));
        before.write_named("target", vec![1; 64]).await.unwrap();
        before
            .open_or_create("empty", CreateHow::Guarded)
            .await
            .unwrap();
        before.rename_file("empty", "target").await.unwrap();
        let (_, attrs) = before.lookup_by_name("target").await.unwrap().unwrap();
        assert_eq!(attrs.size, 0);
        let after = context_over(gw).lookup_by_name("target").await.unwrap();
        assert_eq!(after.unwrap().1.size, 0);
    }

    /// A minute after a removal that had no answer, the same request is
    /// somebody else's: it is not told "done" for a file that is not there.
    #[tokio::test]
    async fn an_unanswered_change_is_forgotten_after_a_while() {
        let ctx = ctx();
        let names = ("f".to_owned(), None);
        for (age, done) in [(Duration::from_secs(1), true), (REPEATED_WITHIN, false)] {
            let first = Instant::now().checked_sub(age).unwrap();
            let sent = unanswered(&names, Since { first, last: first });
            ctx.unanswered()
                .insert((ctx.who.whose(), names.clone()), sent);
            assert_eq!(ctx.remove_file("f").await.is_ok(), done);
            assert!(ctx.unanswered().is_empty());
        }
    }

    fn since(first: u64, last: u64) -> Since {
        let [first, last] = [first, last].map(ago);
        Since { first, last }
    }

    #[test]
    fn what_is_asked_for_again_and_again_is_remembered_but_not_for_ever() {
        for (first, last, recent) in [
            (59, 59, true),
            (60, 60, false),
            (650, 59, true),
            (650, 60, false),
            (660, 1, false),
        ] {
            let mut since = since(first, last);
            assert_eq!(since.is_recent(), recent, "{first} {last}");
            since.comes_again();
            assert_eq!(since.is_recent(), recent, "{first} {last}");
            assert_eq!(since.last.elapsed() < Duration::from_secs(1), recent);
        }
    }

    /// `I-T2`, `I-L16`: a client that was told to ask again for a change, and then to ask later for the
    /// tenant's quota, comes when the server would have forgotten the change. No other change,
    /// and nobody else's, is remembered for longer by that.
    #[tokio::test]
    async fn a_change_is_remembered_while_its_repetition_is_held_back() {
        const LATER: u32 = 10_008;
        let edge = crate::recording::tests::edge_of_too_many(ctx().who.tenant()).await;
        let edges = NfsEdges {
            v3: Arc::clone(&edge),
            v4: edge,
        };
        let [removal, rename, another, of_other] =
            [("f", None), ("f", Some("g")), ("h", None), ("f", None)]
                .map(|(from, to): (&str, Option<&str>)| (from.to_owned(), to.map(str::to_owned)));
        for version in [3, 4] {
            for (asks, held) in [(Asks::Remove, &removal), (Asks::Rename, &rename)] {
                let ctx = ctx().with_recording(Some(edges.clone()));
                let own = ctx.who.whose();
                let other = Requester::unidentified(OrgId(uuid::Uuid::from_u128(77))).whose();
                let keys = [&removal, &rename, &another].map(|names| (own.clone(), names.clone()));
                let all = [&keys[..], &[(other, of_other.clone())]].concat();
                for own in &all {
                    let sent = unanswered(&own.1, since(50, 50));
                    ctx.unanswered().insert(own.clone(), sent);
                }
                assert_eq!(ask_over(version, asks, &ctx).await, LATER);
                for key in &all {
                    let sent = ctx.unanswered().get(key).cloned().unwrap();
                    let longer = sent.since.last.elapsed() < Duration::from_secs(40);
                    assert_eq!(longer, key.0 == own && key.1 == *held, "{:?}", key.1);
                }
            }
        }
        // In another directory it is another name.
        let ctx = ctx().with_recording(Some(edges.clone()));
        let names = |path: &str| (ctx.who.whose(), (path.to_owned(), None));
        for (path, dir) in [
            ("d/f", Some([9; 32])),
            ("e/f", None),
            ("d/g", Some([9; 32])),
        ] {
            let mut sent = unanswered(&names(path).1, since(50, 50));
            sent.dirs[0] = dir;
            ctx.unanswered().insert(names(path), sent);
        }
        let longer = |path| {
            ctx.unanswered()[&names(path)]
                .since
                .last
                .elapsed()
                .as_secs()
                < 40
        };
        ctx.name_held_back((&ctx.handles.root_handle(), "f"), None);
        ctx.name_held_back((&[8; 32], "f"), None);
        ctx.name_held_back((&[9; 32], "f"), Some((&[9; 32], "f")));
        assert_eq!(["d/f", "e/f", "d/g"].map(longer), [false; 3]);
        ctx.name_held_back((&[9; 32], "f"), None);
        assert_eq!(["d/f", "e/f", "d/g"].map(longer), [true, false, false]);
        // Only NFSv3 makes files without a mode.
        let ctx = self::ctx().with_recording(Some(edges));
        for (by, got, longer) in [
            (ctx.who.whose(), None, true),
            (ctx.who.whose(), Some(7), false),
            (Requester::cluster().whose(), None, false),
        ] {
            let at = since(50, 50);
            let file = CompositionId(uuid::Uuid::from_u128(2));
            let bare = MadeBare { by, at, got };
            ctx.made_bare().files.insert(file, bare);
            assert_eq!(ask_over(3, Asks::Mode, &ctx).await, LATER);
            let at = ctx.made_bare().files[&file].at;
            assert_eq!(at.last.elapsed() < Duration::from_secs(40), longer);
        }
    }

    /// All that is remembered goes by when it was asked for last.
    #[tokio::test]
    async fn a_change_that_was_held_back_is_not_made_twice() {
        let ctx = ctx();
        let (fh, _) = ctx.write_named("f", b"abc".to_vec()).await.unwrap();
        let file = ctx.file_of(&fh).unwrap();
        for (last, again) in [(100, false), (1, true)] {
            let bare = || MadeBare {
                by: ctx.who.whose(),
                at: since(100, last),
                got: Some(7),
            };
            ctx.made_bare().files.insert(file, bare());
            assert_eq!(ctx.mode_of_new(&fh, 0o600, 7).await.unwrap(), again);
            // The sweep, and the same create again.
            for swept in [None, Some(Instant::now())] {
                ctx.made_bare().files.insert(file, bare());
                ctx.made_bare().swept = swept;
                ctx.awaits_mode(&fh);
                let got = ctx.made_bare().files[&file].got;
                assert_eq!(got, again.then_some(7));
            }
            // The removal was not made as far as anybody knows: only if it is remembered it is
            // sent again as the same one.
            let names = ("f".to_owned(), None);
            let mut sent = unanswered(&names, since(100, last));
            sent.change.file = file;
            let own = (ctx.who.whose(), names.clone());
            ctx.unanswered().insert(own, sent);
            let asked = ctx.asked_before(&names, None).await.unwrap();
            assert_eq!(matches!(asked, Asked::Again(..)), again);
        }
    }

    fn unanswered(names: &ChangedName, since: Since) -> Unanswered {
        let (name, to) = names.clone();
        let change = NamedChange {
            id: uuid::Uuid::from_u128(1),
            namespace_id: namespace(),
            file: CompositionId(uuid::Uuid::from_u128(2)),
            name,
            to,
        };
        let sends = Sends::default();
        Unanswered {
            change,
            sends,
            since,
            by: None,
            dirs: [None; 2],
        }
    }

    #[derive(Clone, Copy)]
    enum Asks {
        /// `f`
        Remove,
        /// `f` to `g`
        Rename,
        /// Of file 2.
        Mode,
    }

    /// The status of it, over `NFSv3` or `NFSv4`.
    async fn ask_over(version: u32, asks: Asks, ctx: &NfsContext<impl GatewayOps>) -> u32 {
        use crate::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
        let mut call = XdrWriter::new();
        let procedure = match asks {
            _ if version == 4 => 1,
            Asks::Remove => 12,
            Asks::Rename => 14,
            Asks::Mode => 2,
        };
        for word in [7, 0, 2, 100_003, version, procedure, 0, 0, 0, 0] {
            call.write_u32(word);
        }
        let root = ctx.handles.root_handle();
        match asks {
            Asks::Mode => {
                call.write_opaque(&file_handle(CompositionId(uuid::Uuid::from_u128(2))));
                // Its mode, nothing else, and no guard.
                for word in [1, 0o600, 0, 0, 0, 0, 0, 0] {
                    call.write_u32(word);
                }
            }
            Asks::Remove if version == 3 => {
                call.write_opaque(&root);
                call.write_string("f");
            }
            Asks::Rename if version == 3 => {
                for name in ["f", "g"] {
                    call.write_opaque(&root);
                    call.write_string(name);
                }
            }
            // No tag, and PUTROOTFH, SAVEFH, and the operation.
            Asks::Remove => {
                for word in [0, 1, 3, 24, 32, 28] {
                    call.write_u32(word);
                }
                call.write_string("f");
            }
            Asks::Rename => {
                for word in [0, 1, 3, 24, 32, 29] {
                    call.write_u32(word);
                }
                call.write_string("f");
                call.write_string("g");
            }
        }
        let call = call.into_bytes();
        let header = RpcCallHeader::decode(&mut XdrReader::new(&call)).unwrap();
        let answer = if version == 3 {
            crate::nfs3_server::handle_nfs3_first_message(&header, &call, ctx).await
        } else {
            let sessions = crate::nfs4_server::SessionManager::new();
            crate::nfs4_server::handle_nfs4_first_compound(&header, &call, ctx, &sessions).await
        };
        u32::from_be_bytes(answer[24..28].try_into().unwrap())
    }

    /// The same for a change of a file's data, which others do not repeat, and
    /// which is no other change of the same length.
    #[tokio::test]
    async fn a_change_that_was_stored_late_is_forgotten_after_a_while() {
        let ctx = ctx();
        let file = CompositionId(uuid::Uuid::from_u128(2));
        let edit = |at, byte| Edit::Write(at, vec![byte; 3].into());
        for (age, done) in [(Duration::from_secs(1), true), (REPEATED_WITHIN, false)] {
            ctx.remember_stored(file, &edit(0, 1));
            for since in ctx.stored_since().values_mut() {
                *since = Instant::now().checked_sub(age).unwrap();
            }
            for other in [edit(0, 2), edit(1, 1), Edit::Size(0), Edit::Size(3)] {
                assert!(!ctx.is_stored_since(file, &other));
            }
            assert!(!ctx.is_stored_since(CompositionId(uuid::Uuid::from_u128(3)), &edit(0, 1)));
            assert_eq!(ctx.is_stored_since(file, &edit(0, 1)), done);
            assert!(!ctx.is_stored_since(file, &edit(0, 1)));
        }
        for n in 0..=MAX_UNANSWERED {
            ctx.remember_stored(file, &Edit::Size(n));
        }
        assert_eq!(ctx.stored_since().len(), MAX_UNANSWERED);
        assert!(!ctx.is_stored_since(file, &Edit::Size(0)));
        assert!(ctx.is_stored_since(file, &Edit::Size(MAX_UNANSWERED)));
    }

    /// A client that gave up on its answer and has made a new file since means
    /// that one. Told "done", it would believe the new content to be in place.
    #[tokio::test]
    async fn another_request_for_the_same_names_is_not_a_repetition() {
        let (first, second) = (Some([1; 8]), Some([2; 8]));
        for (by, repeated) in [(first, true), (second, false), (None, false)] {
            for to in [None, Some("g".to_owned())] {
                let ctx = ctx();
                ctx.write_named("f", b"new".to_vec()).await.unwrap();
                let names = ("f".to_owned(), to.clone());
                let change = NamedChange {
                    id: uuid::Uuid::from_u128(1),
                    namespace_id: ctx.namespace_id,
                    file: CompositionId(uuid::Uuid::from_u128(2)),
                    name: "f".to_owned(),
                    to: None,
                };
                let sent = Unanswered {
                    change,
                    sends: Sends::default(),
                    since: Since::now(),
                    by: first,
                    dirs: [None; 2],
                };
                ctx.unanswered().insert((ctx.who.whose(), names), sent);
                match to {
                    None => ctx.remove("f".into(), Some(false), by).await.unwrap(),
                    Some(to) => ctx
                        .rename("f".into(), to.as_str().into(), by)
                        .await
                        .unwrap(),
                }
                let left = ctx.lookup_by_name("f").await.unwrap().is_some();
                assert_eq!(left, repeated, "{by:?}");
            }
        }
    }

    /// I-V3 (review M3): a name another surface rebinds (an S3 PUT of the
    /// same key) leads to the new composition. NFS used to answer from an
    /// index of its own, which the PUT did not touch.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_rebound_by_another_surface_resolves_to_the_new_composition() {
        let ctx = ctx();
        let (old_fh, _) = ctx
            .write_named("shared-key", vec![b'A'; 1024])
            .await
            .expect("nfs write");
        let resp = ctx
            .gateway
            .write(crate::nfs::NfsWriteRequest {
                who: Requester::unidentified(ctx.tenant_id),
                namespace_id: ctx.namespace_id,
                data: vec![b'B'; 2048],
                comp_id_override: None,
                name: Some("shared-key".to_owned()),
                continues: None,
            })
            .await
            .expect("other-surface write");

        let (fh, attrs) = ctx
            .lookup_by_name("shared-key")
            .await
            .expect("answered")
            .expect("lookup after the overwrite");
        assert_eq!(fh, old_fh, "it is the same file, overwritten");
        assert_eq!(attrs.change, number(resp.composition_id.0.as_bytes()));
        assert_eq!(attrs.size, 2048);
    }

    /// #127: a file that is created and not written has size 0. Once another
    /// node has stored it, a LOOKUP finds what that stored.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lookup_of_a_created_file_finds_what_was_stored_since() {
        let ctx = ctx();

        // OPEN(CREATE,"pf.txt"): an empty file.
        let _ = ctx
            .open_or_create("pf.txt", CreateHow::Guarded)
            .await
            .expect("created");
        let before = ctx
            .lookup_by_name("pf.txt")
            .await
            .expect("answered")
            .expect("lookup of the empty file");
        assert_eq!(before.1.size, 0, "nothing was written yet");
        assert_eq!(before.1.file_type, FileType::Regular);

        // Another node stores it.
        let data = vec![b'Z'; 4096];
        let resp = ctx
            .gateway
            .write(crate::nfs::NfsWriteRequest {
                who: Requester::unidentified(ctx.tenant_id),
                namespace_id: ctx.namespace_id,
                data: data.clone(),
                comp_id_override: None,
                name: Some("pf.txt".to_owned()),
                continues: None,
            })
            .await
            .expect("named write");

        // lookup_by_name MUST now resolve the committed comp (real size +
        // its file handle), not the empty one.
        let after = ctx
            .lookup_by_name("pf.txt")
            .await
            .expect("answered")
            .expect("committed lookup");
        assert_eq!(
            after.1.size,
            data.len() as u64,
            "resolves committed bytes, not the empty object"
        );
        assert_eq!(after.0, before.0, "it is the file that was created");
        assert_eq!(after.1.change, number(resp.composition_id.0.as_bytes()));
    }

    /// Three sequential writes to the same fh, each followed by a
    /// flush (mirrors NFSv4.2 + fio `--direct=1`: COMMIT after every
    /// WRITE). The final file content MUST be the concatenation of
    /// all three writes.
    ///
    /// Pre-#50 the second flush hits `create_at`'s idempotent path
    /// and the data is silently dropped — read returned only the
    /// first 1 KB of 'A' with zeros in [1024, 3072) instead of
    /// AAAA…BBBB…CCCC… Fix (in the same commit / branch as this
    /// test) tracks `last_flushed_len` per fh and mints a fresh
    /// composition id on the 2nd+ flush so growth lands instead
    /// of bouncing off `create_at`'s idempotency check.
    const CHUNK: usize = 1024;

    #[tokio::test(flavor = "multi_thread")]
    async fn sustained_writes_with_per_write_flush_concatenate() {
        let ctx = ctx();
        let fh = ctx
            .open_or_create("sustained-fio", CreateHow::Guarded)
            .await
            .expect("create");
        let a = vec![b'A'; CHUNK];
        let b = vec![b'B'; CHUNK];
        let c = vec![b'C'; CHUNK];

        ctx.buffer_write(&fh, 0, &a).await.unwrap();
        ctx.flush_writes(&fh).await.expect("flush 1");

        ctx.buffer_write(&fh, CHUNK as u64, &b).await.unwrap();
        ctx.flush_writes(&fh).await.expect("flush 2");

        ctx.buffer_write(&fh, (CHUNK as u64) * 2, &c).await.unwrap();
        ctx.flush_writes(&fh).await.expect("flush 3");

        // Read the entire file back.
        let total = u32::try_from(CHUNK * 3).expect("CHUNK * 3 fits in u32");
        let resp = ctx
            .read(&fh, 0, total)
            .await
            .expect("read after sustained writes");

        let expected: Vec<u8> = a.iter().chain(b.iter()).chain(c.iter()).copied().collect();
        assert_eq!(
            resp.data.len(),
            expected.len(),
            "read returned {} bytes, expected {} — sustained-write flushes silently dropped data (#50)",
            resp.data.len(),
            expected.len(),
        );
        assert_eq!(
            resp.data, expected,
            "read content does not match concatenated writes — flush_writes dropped data (#50)"
        );
    }

    /// Changes that are made again in another file do there what they did.
    #[test]
    fn changes_made_again_are_the_same_changes() {
        let mut seed = 7_u32;
        let mut below = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % n
        };
        let mut next = |n| usize::try_from(below(n)).unwrap();
        for case in 0..2_000 {
            let files = [vec![1; next(12)], vec![2; next(12)]];
            // Some of them were sent, and some came later.
            let edits: Vec<_> = (0..=next(6))
                .map(|_| {
                    if next(4) == 0 {
                        return Edit::Size(next(12));
                    }
                    let data = vec![u8::try_from(3 + next(200)).unwrap(); 1 + next(4)];
                    Edit::Write(next(8) + data.len(), Cow::Owned(data))
                })
                .collect();
            let sent = next(6).min(edits.len());
            let of = |data: &Vec<u8>, edits: &[Edit<'_>]| {
                let mut buffer = buffer_with(data.clone());
                for edit in edits {
                    buffer.apply(edit);
                }
                buffer
            };
            let here = of(&files[0], &edits);
            let mut changes = of(&files[0], &edits[..sent]).changes;
            changes.append(of(&files[0], &edits[sent..]).changes);
            let again = changes.make_in(files[1].clone(), &here.data);
            let there = of(&files[1], &edits);
            assert_eq!(again, *there.data, "case {case}: {edits:?}");
        }
    }

    /// Build N `NfsContext`s that share ONE composition store (via
    /// `Arc<InMemoryGateway>`) — a local model of N cluster nodes. (Shared store
    /// models the replicated store post-hydration; true delta/hydrator
    /// replication is verified on the cluster.)
    fn shared_nodes(n: usize) -> Vec<NfsContext<std::sync::Arc<InMemoryGateway>>> {
        use std::sync::Arc;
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
        let gw = Arc::new(InMemoryGateway::new(
            store,
            kiseki_chunk::arc_async(ChunkStore::new()),
            master_key,
        ));
        (0..n)
            .map(|_| {
                NfsContext::new(
                    NfsGateway::new(Arc::clone(&gw)),
                    Requester::unidentified(tenant),
                    ns,
                )
            })
            .collect()
    }

    /// #127: NFS names must resolve cluster-wide, not only on the writer
    /// node: write on node A, resolve and read on node B.
    #[tokio::test(flavor = "multi_thread")]
    async fn cross_node_lookup_and_read_resolve_via_replicated_name_index() {
        let nodes = shared_nodes(2);
        let data = b"replicated-bytes-1234".to_vec();
        nodes[0]
            .write_named("shared.txt", data.clone())
            .await
            .expect("write on node A");

        let (fh, attrs) = nodes[1]
            .lookup_by_name("shared.txt")
            .await
            .expect("answered")
            .expect("#127: cross-node LOOKUP must resolve via the replicated name index");
        assert_eq!(
            attrs.size,
            data.len() as u64,
            "#127: cross-node GETATTR size wrong (got {})",
            attrs.size,
        );
        let r = nodes[1]
            .read(&fh, 0, u32::try_from(data.len()).expect("len fits u32"))
            .await
            .expect("cross-node read");
        assert_eq!(r.data, data, "#127: cross-node read returned wrong bytes");

        // READDIR on node B surfaces the name too.
        let names: Vec<String> = nodes[1]
            .readdir(&nodes[1].handles.pseudo_root_handle())
            .await
            .expect("answered")
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(
            names.iter().any(|n| n == "shared.txt"),
            "#127: cross-node READDIR must list the replicated name; got {names:?}",
        );
    }

    /// A server finds the directory first and makes the name after that. The
    /// directory can go in between.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_name_is_made_in_a_directory_that_went_meanwhile() {
        let ctx = context_over(std::sync::Arc::new(gateway()));
        let (dir, _) = ctx.mkdir("d").await.unwrap();
        ctx.open_or_create("file", CreateHow::Guarded)
            .await
            .unwrap();
        let path = ctx.path_in(&dir, "x").await.unwrap();
        ctx.rmdir("d").await.unwrap();
        let gone = |failed: Option<GatewayError>| matches!(failed, Some(GatewayError::NotFound(_)));
        let made = ctx
            .open_or_create(&path, CreateHow::Unchecked { size: None })
            .await;
        assert!(gone(made.err()));
        assert!(gone(ctx.mkdir(&path).await.err()));
        assert!(gone(ctx.symlink(&path, "file").await.err()));
        assert!(gone(ctx.rename_file("file", &path).await.err()));
    }

    /// The same, and another directory has the old name by then. The client
    /// is told to ask again, and then reaches the one it meant.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_is_not_looked_for_in_the_directory_that_came_instead() {
        let ctx = context_over(std::sync::Arc::new(gateway()));
        let (dir, _) = ctx.mkdir("d").await.unwrap();
        let path = ctx.path_in(&dir, "x").await.unwrap();
        ctx.rename_file("d", "e").await.unwrap();
        ctx.mkdir("d").await.unwrap();
        ctx.open_or_create("d/x", CreateHow::Guarded).await.unwrap();
        ctx.open_or_create("file", CreateHow::Guarded)
            .await
            .unwrap();
        let again = |failed: Option<GatewayError>| {
            matches!(failed, Some(GatewayError::ServiceUnavailable(_)))
        };
        let unchecked = CreateHow::Unchecked { size: None };
        assert!(again(ctx.open_or_create(&path, unchecked).await.err()));
        assert!(again(ctx.remove_file(&path).await.err()));
        assert!(again(ctx.rmdir(&path).await.err()));
        assert!(again(ctx.mkdir(&path).await.err()));
        assert!(again(ctx.symlink(&path, "file").await.err()));
        assert!(again(ctx.rename_file(&path, "other").await.err()));
        assert!(again(ctx.rename_file("file", &path).await.err()));
        assert_eq!(&*ctx.path_in(&dir, "x").await.unwrap(), "e/x");
    }
}
