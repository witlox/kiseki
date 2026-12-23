//! Shared NFS operations — used by both NFSv3 and NFSv4.2 dispatchers.
//!
//! Maps NFS file handles to compositions, provides stat/readdir, and
//! delegates read/write to `NfsGateway<GatewayOps>`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};

use crate::error::GatewayError;
use crate::nfs::{NfsGateway, NfsReadRequest, NfsReadResponse, NfsWriteRequest, NfsWriteResponse};
use crate::nfs4_server::SessionManager;
use crate::nfs_dir::{parent_of, DirectoryIndex};
use crate::nfs_lock::LockManager;
use crate::ops::GatewayOps;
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
/// The Symlink variant (#53) lets `getattr` report the correct
/// type for fhs registered as `HandleEntry::Symlink`. Without it,
/// `ln -s` over a kernel NFSv4 mount creates the link entry but
/// the kernel sees the file as a regular file and calls READ on
/// it instead of READLINK, returning the raw target-path bytes
/// (Group V #1 saved us from outright EIO but the link still
/// doesn't behave like a symlink to userspace tools).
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
    pub fileid: u64,
    /// Another number whenever the file holds something else.
    pub change: u64,
}

/// File handle registry — maps handles to namespace/composition IDs.
pub struct HandleRegistry {
    handles: Mutex<HashMap<FileHandle, HandleEntry>>,
    root_handles: Mutex<HashMap<NamespaceId, FileHandle>>,
}

#[derive(Clone, Debug)]
enum HandleEntry {
    /// Pseudo-root: the empty parent directory the kernel sees from
    /// `PUTROOTFH`. Has a single virtual child entry pointing at the
    /// namespace root via `LOOKUP("default")`. Distinct fileid from
    /// the namespace root so the kernel doesn't see a path-resolution
    /// loop (Phase 15c.2 mount fix).
    PseudoRoot,
    Root {
        namespace_id: NamespaceId,
        tenant_id: OrgId,
    },
    /// Subdirectory created via `mkdir` (NFSv3 MKDIR / NFSv4 CREATE
    /// type=NF4DIR). Behaves like `Root` for handle-lookup purposes
    /// (no composition_id, namespace+tenant ownership) but is
    /// distinct so `getattr` reports `FileType::Directory` and
    /// readdir routes correctly. Pre-2026-05-07 the mkdir path
    /// minted the 32-byte handle (`0xFE` marker byte) but never
    /// registered it in `HandleRegistry::handles`, so every
    /// follow-up op (kernel does GETATTR on the freshly-created
    /// handle to verify) returned `NFS3ERR_BADHANDLE` → errno 521.
    Directory {
        namespace_id: NamespaceId,
        tenant_id: OrgId,
    },
    File {
        namespace_id: NamespaceId,
        tenant_id: OrgId,
        composition_id: CompositionId,
    },
    /// Symbolic link — composition_id points at storage holding the
    /// target path bytes. Distinct from `File` so READLINK can reject
    /// non-symlink handles (RFC 1813 §3.3.5 + RFC 7530 §16.11.6 both
    /// mandate NFS3ERR_INVAL / NFS4ERR_INVAL for READLINK on a
    /// non-symlink target). Pre-2026-05-15 symlinks were stored as
    /// `File`, so READLINK on any composition handle succeeded with
    /// the file's raw contents — silent type-confusion.
    Symlink {
        namespace_id: NamespaceId,
        tenant_id: OrgId,
        composition_id: CompositionId,
    },
}

impl HandleRegistry {
    pub fn new() -> Self {
        Self {
            handles: Mutex::new(HashMap::new()),
            root_handles: Mutex::new(HashMap::new()),
        }
    }

    /// The pseudo-root file handle — what `PUTROOTFH` returns. This
    /// is a stable 32-byte sentinel distinct from any namespace root,
    /// so the kernel sees a different fileid for "/" vs "/default"
    /// (Phase 15c.2: avoids `mount(2): Too many levels of symbolic
    /// links` from kernel loop detection).
    pub fn pseudo_root_handle(&self) -> FileHandle {
        // 0xFD-stuffed handle ⇒ fileid bytes differ from any
        // namespace_id-derived root_handle. Trailing 0xFD also
        // marks "pseudo-root" for the dispatcher.
        let mut fh = [0xFDu8; 32];
        fh[31] = 0xFD;
        // Idempotent insert.
        self.handles
            .lock()
            .lock_or_die("nfs_ops.unknown")
            .entry(fh)
            .or_insert(HandleEntry::PseudoRoot);
        fh
    }

    /// Whether this handle is the pseudo-root (the parent of the
    /// namespace alias). Distinguished from `is_root()` (namespace
    /// root) so dispatch logic can route LOOKUP("default") correctly.
    pub fn is_pseudo_root(&self, fh: &FileHandle) -> bool {
        let handles = self.handles.lock().lock_or_die("nfs_ops.unknown");
        matches!(handles.get(fh), Some(HandleEntry::PseudoRoot))
    }

    /// Get or create a root directory handle for a namespace.
    pub fn root_handle(&self, namespace_id: NamespaceId, tenant_id: OrgId) -> FileHandle {
        let mut roots = self.root_handles.lock().lock_or_die("nfs_ops.unknown");
        if let Some(&fh) = roots.get(&namespace_id) {
            return fh;
        }
        let mut fh = [0u8; 32];
        fh[..16].copy_from_slice(namespace_id.0.as_bytes());
        fh[16] = 0xFF; // marker for root handle

        roots.insert(namespace_id, fh);
        self.handles.lock().lock_or_die("nfs_ops.unknown").insert(
            fh,
            HandleEntry::Root {
                namespace_id,
                tenant_id,
            },
        );
        fh
    }

    /// Create a file handle for a composition.
    pub fn file_handle(
        &self,
        namespace_id: NamespaceId,
        tenant_id: OrgId,
        composition_id: CompositionId,
    ) -> FileHandle {
        let mut fh = [0u8; 32];
        fh[..16].copy_from_slice(composition_id.0.as_bytes());
        self.handles.lock().lock_or_die("nfs_ops.unknown").insert(
            fh,
            HandleEntry::File {
                namespace_id,
                tenant_id,
                composition_id,
            },
        );
        fh
    }

    /// Look up a handle. Returns `None` if not found.
    pub fn lookup(&self, fh: &FileHandle) -> Option<(NamespaceId, OrgId, Option<CompositionId>)> {
        let handles = self.handles.lock().lock_or_die("nfs_ops.unknown");
        handles.get(fh).and_then(|entry| match entry {
            HandleEntry::PseudoRoot => None, // pseudo-root has no namespace
            HandleEntry::Root {
                namespace_id,
                tenant_id,
            }
            | HandleEntry::Directory {
                namespace_id,
                tenant_id,
            } => Some((*namespace_id, *tenant_id, None)),
            HandleEntry::File {
                namespace_id,
                tenant_id,
                composition_id,
            }
            | HandleEntry::Symlink {
                namespace_id,
                tenant_id,
                composition_id,
            } => Some((*namespace_id, *tenant_id, Some(*composition_id))),
        })
    }

    /// Register a fh as a symbolic link. Mirrors `file_handle` but
    /// the entry is `Symlink`, so `readlink` accepts it and other
    /// callers can distinguish via `is_symlink`.
    pub fn symlink_handle(
        &self,
        namespace_id: NamespaceId,
        tenant_id: OrgId,
        composition_id: CompositionId,
    ) -> FileHandle {
        let mut fh = [0u8; 32];
        fh[..16].copy_from_slice(composition_id.0.as_bytes());
        self.handles.lock().lock_or_die("nfs_ops.unknown").insert(
            fh,
            HandleEntry::Symlink {
                namespace_id,
                tenant_id,
                composition_id,
            },
        );
        fh
    }

    /// Is this handle a symbolic link?
    pub fn is_symlink(&self, fh: &FileHandle) -> bool {
        let handles = self.handles.lock().lock_or_die("nfs_ops.unknown");
        matches!(handles.get(fh), Some(HandleEntry::Symlink { .. }))
    }

    /// Check if a handle is a root directory.
    pub fn is_root(&self, fh: &FileHandle) -> bool {
        let handles = self.handles.lock().lock_or_die("nfs_ops.unknown");
        matches!(handles.get(fh), Some(HandleEntry::Root { .. }))
    }

    /// Check if a handle is a directory (root *or* subdirectory).
    /// Used by `lookup_by_name` to set the right `FileType` on
    /// the returned attrs and by NFSv4 `getattr` to decide
    /// `FATTR4_TYPE`.
    pub fn is_directory(&self, fh: &FileHandle) -> bool {
        let handles = self.handles.lock().lock_or_die("nfs_ops.unknown");
        matches!(
            handles.get(fh),
            Some(
                HandleEntry::Root { .. } | HandleEntry::Directory { .. } | HandleEntry::PseudoRoot
            ),
        )
    }

    /// Register a subdirectory handle minted by `mkdir`. The handle
    /// bytes are produced by the caller (deterministic UUIDv5 with a
    /// `0xFE` marker so the byte pattern is distinguishable from
    /// `Root` handles' `0xFF` marker), but only landing it in the
    /// registry makes follow-up ops resolve.
    pub fn register_dir_handle(&self, fh: FileHandle, namespace_id: NamespaceId, tenant_id: OrgId) {
        self.handles.lock().lock_or_die("nfs_ops.unknown").insert(
            fh,
            HandleEntry::Directory {
                namespace_id,
                tenant_id,
            },
        );
    }

    /// Repoint a `File` handle entry at a new `composition_id`.
    /// Used when the pending-fh CREATE path's flush writes data —
    /// the placeholder `comp_id` minted by `create_pending_named`
    /// is replaced with the real one returned by `gateway.write()`,
    /// so any client still holding the original fh keeps reading
    /// the correct composition. No-op if the entry isn't a `File`.
    pub fn repoint_file(&self, fh: &FileHandle, new_comp_id: CompositionId) {
        let mut handles = self.handles.lock().lock_or_die("nfs_ops.unknown");
        if let Some(HandleEntry::File { composition_id, .. }) = handles.get_mut(fh) {
            *composition_id = new_comp_id;
        }
    }
}

/// NFS operations context — wraps gateway + handle registry + lock manager.
///
/// Methods are async-native: they `.await` gateway ops directly
/// instead of `block_on`-ing into a sub-runtime. Lifts NFS PUT from
/// the per-request `block_on` coordination tax (~6 k op/s ceiling)
/// to native-equivalent throughput.
pub struct NfsContext<G: GatewayOps> {
    pub gateway: NfsGateway<G>,
    pub handles: HandleRegistry,
    pub dir_index: DirectoryIndex,
    /// Held by whoever changes what a name of `dir_index` leads to.
    names: Arc<crate::nfs_dir::NameLocks>,
    pub locks: LockManager,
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
    /// Per-file write buffer. NFS clients write sequentially at
    /// increasing offsets; the buffer accumulates all writes and
    /// flushes to a single composition on CLOSE or COMMIT.
    pub write_buffers: Mutex<HashMap<FileHandle, WriteBuffer>>,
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

impl<G: GatewayOps> NfsContext<G> {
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
        self.forget_shredded_names(&met);
        met
    }

    /// I-L7: whether the names in `dir_index` may still be used. They are
    /// in clear, so they end with the tenant's keys: while a key is only
    /// missing they stay but are not answered from (directories, symlinks
    /// and pending creates exist nowhere else); a shred removes them.
    ///
    /// # Errors
    /// `ServiceUnavailable` or `TenantShredded`.
    pub async fn names_readable(&self) -> Result<(), GatewayError> {
        let readable = self.gateway.names_readable(self.namespace_id).await;
        self.forget_shredded_names(&readable);
        readable
    }

    fn forget_shredded_names(&self, verdict: &Result<(), GatewayError>) {
        if matches!(verdict, Err(GatewayError::TenantShredded(_))) {
            let names = self.dir_index.clear(self.namespace_id);
            if names > 0 {
                tracing::info!(names, "NFS: tenant shredded; its cached names are gone");
            }
        }
    }

    /// Create a new NFS context.
    /// Create a new NFS context with default (empty) pNFS layout manager.
    pub fn new(gateway: NfsGateway<G>, tenant_id: OrgId, namespace_id: NamespaceId) -> Self {
        Self::with_storage_nodes(gateway, tenant_id, namespace_id, Vec::new())
    }

    /// Create a new NFS context with pNFS storage node addresses.
    pub fn with_storage_nodes(
        gateway: NfsGateway<G>,
        tenant_id: OrgId,
        namespace_id: NamespaceId,
        storage_nodes: Vec<String>,
    ) -> Self {
        Self::with_storage_nodes_and_mgr(gateway, tenant_id, namespace_id, storage_nodes, None)
    }

    /// Phase 15c.4 — same as `with_storage_nodes` plus an optional
    /// production `MdsLayoutManager`. When `Some`, `op_layoutget`
    /// routes through the proper Flex Files encoder
    /// (`op_layoutget_ff`) instead of the legacy FILES-layout stub
    /// fallback. Required for kernel pNFS dispatch to work.
    pub fn with_storage_nodes_and_mgr(
        gateway: NfsGateway<G>,
        tenant_id: OrgId,
        namespace_id: NamespaceId,
        storage_nodes: Vec<String>,
        mds_layout_manager: Option<Arc<crate::pnfs::MdsLayoutManager>>,
    ) -> Self {
        let handles = HandleRegistry::new();
        // Register root handle.
        handles.root_handle(namespace_id, tenant_id);

        Self {
            gateway,
            handles,
            dir_index: DirectoryIndex::new(),
            names: Arc::default(),
            locks: LockManager::default(),
            sessions: Arc::new(SessionManager::new()),
            layouts: Mutex::new(crate::pnfs::LayoutManager::new(storage_nodes)),
            mds_layout_manager,
            tenant_id,
            namespace_id,
            write_buffers: Mutex::new(HashMap::new()),
            write_verifier: Mutex::new(new_write_verifier()),
        }
    }

    /// Get attributes for a file handle.
    pub async fn getattr(&self, fh: &FileHandle) -> Result<NfsAttrs, GatewayError> {
        // Both `Root` (namespace root, `0xFF` marker) and `Directory`
        // (mkdir-created subdir, `0xFE` marker) share the same attrs
        // shape. `is_directory` matches both, so a single early return
        // covers both cases. Pre-2026-05-07 only `Root` had this
        // branch; `Directory` fell through into the `Some(comp_id)`
        // let-else, returned an error, and the dispatcher mapped it
        // to NFS3ERR_IO — kernel ext4 dentry cache marked the new
        // entry as `??????????` and `mkdir(1)` returned non-zero.
        if self.handles.is_directory(fh) {
            self.directory(fh)?;
            return Ok(NfsAttrs {
                file_type: FileType::Directory,
                size: 4096,
                mode: 0o755,
                nlink: 2,
                uid: 0,
                gid: 0,
                fileid: number(fh),
                change: number(fh),
            });
        }

        // #53: symlinks share the regular-file size/composition shape
        // (target path is stored as inline composition data) but the
        // file_type MUST be Symlink so the kernel calls READLINK
        // instead of READ when resolving `ln -s` output. Pre-fix
        // `getattr` returned Regular for every non-directory fh and
        // the kernel saw symlinks as regular files (mode -rw- + size
        // matching the target-path length, with READ returning the
        // target-path bytes — Group V #1 saved us from EIO but the
        // link was unusable).
        let is_symlink = self.handles.is_symlink(fh);
        // Phase 15c.3 (B1): a client does not read a file whose size is 0, so
        // that is the answer only for one that is empty.
        let floor = crate::ops::ReadSurface::PosixFloorMet;
        let (comp_id, size) = match self.open_file(fh, floor).await? {
            OpenFile::Named((ns, tenant, id)) | OpenFile::Unnamed((ns, tenant, id)) => {
                let size = answered(self.gateway.object_size(tenant, ns, id).await)?;
                (id, size.flatten().unwrap_or(0))
            }
            OpenFile::Empty => (object_of(fh), 0),
        };

        Ok(NfsAttrs {
            file_type: if is_symlink {
                FileType::Symlink
            } else {
                FileType::Regular
            },
            size,
            mode: if is_symlink { 0o777 } else { 0o644 },
            nlink: 1,
            uid: 0,
            gid: 0,
            // The handle stays when a flush gives the file a new object.
            fileid: number(fh),
            change: number(comp_id.0.as_bytes()),
        })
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

    /// I-V2: a read is answered from the store. What was written through a
    /// handle of this file is stored first. Whether there was anything.
    async fn store_written(&self, fh: &FileHandle) -> Result<bool, GatewayError> {
        if self.unstored(fh).is_none_or(|writes| writes == 0) {
            return Ok(false);
        }
        match self.flush_writes(fh).await {
            Err(e @ (GatewayError::ServiceUnavailable(_) | GatewayError::NotFound(_))) => Err(e),
            Err(e) => {
                // Dropped. Whoever wrote it sees that on COMMIT, and this
                // reader gets what is stored.
                tracing::warn!(error = %e, "nfs: buffered writes not stored");
                Ok(true)
            }
            Ok(_) => Ok(true),
        }
    }

    /// What an open handle leads to now, after the read floor of `surface`.
    /// Another node or protocol may have replaced the file's object, renamed
    /// the file or removed it.
    ///
    /// # Errors
    /// `NotFound`: the file is gone. `ProtocolError`: `fh` is not a file's.
    async fn open_file(
        &self,
        fh: &FileHandle,
        surface: crate::ops::ReadSurface,
    ) -> Result<OpenFile, GatewayError> {
        let known = self.dir_index.name_for(self.namespace_id, fh);
        if self.created_here(fh) {
            let there = match known {
                Some(name) => self.lookup_by_name(&name).await?,
                None => None,
            };
            let stored = there.filter(|(_, attrs)| attrs.size > 0);
            let object = stored.and_then(|(at, _)| self.object_now(&at));
            return Ok(object.map_or(OpenFile::Empty, OpenFile::Named));
        }
        let Some(object) = self.object_now(fh) else {
            let why = match self.handles.lookup(fh) {
                Some(_) => "expected file handle",
                None => "stale file handle",
            };
            return Err(GatewayError::ProtocolError(why.into()));
        };
        let Some(known) = known else {
            return Ok(OpenFile::Unnamed(object));
        };
        let (ns, tenant, id) = object;
        let name = self.gateway.current_name(tenant, ns, id, surface).await?;
        if name.as_ref() == Some(&known) {
            return Ok(OpenFile::Named(object));
        }
        // Renamed, and this moves the handle along; or replaced, and it leads
        // to what has the name now.
        let there = self.lookup_by_name(&name.unwrap_or(known)).await?;
        there
            .and_then(|(at, _)| self.object_now(&at))
            .map(OpenFile::Named)
            .ok_or_else(|| GatewayError::NotFound("the file was removed".into()))
    }

    /// The object that a layout of the file names: a data server reads what
    /// is stored, and only while a name leads to it. `None` if there is no
    /// such object.
    pub(crate) async fn object_for_layout(
        &self,
        fh: &FileHandle,
    ) -> Result<Option<ObjectOf>, GatewayError> {
        use crate::ops::ReadSurface::{Posix, PosixFloorMet};
        // The COMPOUND met the floor before this operation.
        let stored = self.store_written(fh).await?;
        let floor = if stored { Posix } else { PosixFloorMet };
        match self.open_file(fh, floor).await? {
            OpenFile::Named(object) => Ok(Some(object)),
            OpenFile::Empty => Ok(None),
            OpenFile::Unnamed(object) => {
                let (ns, tenant, id) = object;
                let name = self.gateway.current_name(tenant, ns, id, floor).await?;
                Ok(name.map(|_| object))
            }
        }
    }

    async fn read_with_surface(
        &self,
        fh: &FileHandle,
        offset: u64,
        count: u32,
        surface: crate::ops::ReadSurface,
    ) -> Result<NfsReadResponse, GatewayError> {
        let stored = self.store_written(fh).await?;
        let mut surface = if stored {
            crate::ops::ReadSurface::Posix
        } else {
            surface
        };
        let (ns_id, tenant_id, comp_id) = match self.open_file(fh, surface).await? {
            OpenFile::Named(object) => {
                surface = crate::ops::ReadSurface::PosixFloorMet;
                object
            }
            OpenFile::Unnamed(object) => object,
            OpenFile::Empty => {
                return Ok(NfsReadResponse {
                    data: Vec::new(),
                    eof: true,
                })
            }
        };

        self.gateway
            .read(NfsReadRequest {
                tenant_id,
                namespace_id: ns_id,
                composition_id: comp_id,
                offset,
                count,
                surface,
            })
            .await
    }

    /// The object that `fh` leads to; `None` if it is not one of a file. A
    /// handle that is not known here can be an object's id and zeros: a client
    /// makes that of an object that S3 stored (`remote_nfs::v4`).
    pub(crate) fn object_now(&self, fh: &FileHandle) -> Option<ObjectOf> {
        match self.handles.lookup(fh) {
            Some((ns, tenant, id)) => Some((ns, tenant, id?)),
            None if fh[16..] == [0; 16] => Some((self.namespace_id, self.tenant_id, object_of(fh))),
            None => None,
        }
    }

    /// Write `data` at `offset`. It is stored by the next
    /// [`Self::flush_writes`]; a file has one buffer, whichever of its handles
    /// is written through.
    ///
    /// # Errors
    /// [`GatewayError::FileTooLarge`] past [`MAX_FILE_BYTES`], and
    /// [`GatewayError::NotFound`] when the file is gone.
    pub async fn buffer_write(
        &self,
        fh: &FileHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<(), GatewayError> {
        let end = end_of(offset, data)?;
        if data.is_empty() {
            return Ok(());
        }
        self.edit(fh, |file| put_at(file, end, data)).await
    }

    /// WRITE: [`Self::buffer_write`], or stored before the answer if the
    /// client asks for that (`stable` is not 0, RFC 8881 §18.32.3). Returns
    /// how it was committed, `UNSTABLE` or `FILE_SYNC`.
    pub(crate) async fn write_at(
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
            self.commit_writes(fh).await?;
        } else {
            self.edit_stored(fh, true, |file| put_at(file, end, data))
                .await?;
        }
        Ok(2)
    }

    /// COMMIT: store what was written to the file, on disk.
    ///
    /// # Errors
    /// The data is not safe. [`GatewayError::ServiceUnavailable`]: ask again.
    /// After any other error it is dropped, see [`Self::flush_writes`].
    pub async fn commit_writes(&self, fh: &FileHandle) -> Result<(), GatewayError> {
        self.flush_writes(fh).await?;
        self.gateway.fsync_pending().await
    }

    /// Cut the file off at `size`, or fill it with zeros up to there, and
    /// store it: the client sends no COMMIT after this.
    pub async fn set_size(&self, fh: &FileHandle, size: u64) -> Result<(), GatewayError> {
        if size > MAX_FILE_BYTES {
            return Err(GatewayError::FileTooLarge);
        }
        let len = usize::try_from(size).map_err(|_| GatewayError::FileTooLarge)?;
        self.edit_stored(fh, size > 0, |file| file.resize(len, 0))
            .await
    }

    /// Change the file's buffer, which starts as what the file holds now.
    async fn edit(
        &self,
        fh: &FileHandle,
        change: impl FnOnce(&mut Vec<u8>),
    ) -> Result<(), GatewayError> {
        let write = |buffer: &mut WriteBuffer| {
            change(&mut buffer.data);
            buffer.writes += 1;
        };
        let has_writes = |b: &&mut WriteBuffer| b.writes > 0;
        {
            let mut buffers = self.write_buffers.lock().lock_or_die("nfs_ops.edit");
            let key = self.buffer_key(&buffers, fh);
            if let Some(buffer) = buffers.get_mut(&key).filter(has_writes) {
                write(buffer);
                return Ok(());
            }
        }
        // A flush takes the same lock, so none comes between what is loaded
        // here and the buffer it goes into.
        let (name, _file) = self.lock_file(fh).await;
        let loaded = match self.buffered(fh) {
            Some(buffer) => {
                buffer.check_name(name.as_deref())?;
                Vec::new() // not used
            }
            None => self.contents(fh, name.as_deref(), true).await?,
        };
        let mut buffers = self.write_buffers.lock().lock_or_die("nfs_ops.edit");
        let key = self.buffer_key(&buffers, fh);
        let buffer = buffers.entry(key).or_default();
        if buffer.writes == 0 {
            buffer.data = loaded;
            buffer.named = name.is_some();
            if let Some(name) = &name {
                // Another node may have stored it since it was created here.
                buffer.created = self.kept_here(name);
            }
        }
        write(buffer);
        Ok(())
    }

    /// Change the file, starting from nothing unless `keep`, and store it on
    /// disk before this returns. If it cannot be stored nothing of the change is
    /// left, and what was in the buffer before still is. If only the disk
    /// fails, the change is made and the error says that it may not last.
    async fn edit_stored(
        &self,
        fh: &FileHandle,
        keep: bool,
        change: impl Fn(&mut Vec<u8>),
    ) -> Result<(), GatewayError> {
        {
            let (name, _file) = self.lock_file(fh).await;
            let buffer = self.buffered(fh);
            let writes = buffer.as_ref().map(|b| b.writes);
            let mut file = match buffer {
                Some(buffer) => {
                    self.check_there(name.as_deref(), &buffer).await?;
                    buffer.data
                }
                None => self.contents(fh, name.as_deref(), keep).await?,
            };
            change(&mut file);
            self.store_locked(fh, name.as_deref(), file).await?;
            // Written while the file was stored, so not in it.
            self.stored(fh, writes, |buffer| change(&mut buffer.data));
        }
        self.gateway.fsync_pending().await
    }

    /// What the file `fh` leads to holds, for a caller that has locked it;
    /// nothing unless `keep`, but it has to be there.
    async fn contents(
        &self,
        fh: &FileHandle,
        name: Option<&str>,
        keep: bool,
    ) -> Result<Vec<u8>, GatewayError> {
        // The last one to store the file may have been another node.
        self.posix_read_floor().await?;
        let at = match name {
            Some(name) => self.lookup_locked(name).await?.ok_or_else(gone)?.0,
            None => *fh,
        };
        if self.handles.is_directory(&at) || self.handles.is_symlink(&at) {
            return Err(GatewayError::InvalidArgument("not a file".into()));
        }
        let Some((ns_id, tenant_id, Some(id))) = self.handles.lookup(&at) else {
            return Err(gone());
        };
        let stored = answered(self.gateway.object_size(tenant_id, ns_id, id).await)?;
        let size = match stored.flatten() {
            Some(size) => size,
            // Nothing was stored for it yet.
            None if name.is_some_and(|n| self.kept_here(n)) => 0,
            None => return Err(gone()),
        };
        if size > MAX_FILE_BYTES {
            return Err(GatewayError::FileTooLarge);
        }
        if !keep || size == 0 {
            return Ok(Vec::new());
        }
        let mut file = Vec::new();
        while (file.len() as u64) < size {
            let offset = file.len() as u64;
            let part = self.gateway.read(NfsReadRequest {
                tenant_id,
                namespace_id: ns_id,
                composition_id: id,
                offset,
                count: u32::try_from(size - offset).unwrap_or(u32::MAX),
                surface: crate::ops::ReadSurface::PosixFloorMet,
            });
            let part = part.await?.data;
            if part.is_empty() {
                // Storing what came so far would cut the file off.
                return Err(GatewayError::Upstream("the file ended early".into()));
            }
            file.extend_from_slice(&part);
        }
        Ok(file)
    }

    /// `name` was created here and nothing is stored for it yet.
    fn kept_here(&self, name: &str) -> bool {
        let entry = self.dir_index.lookup(self.namespace_id, name);
        entry.is_some_and(|e| e.local)
    }

    /// The handle under which the buffer of the file of `fh` is kept.
    fn buffer_key(
        &self,
        buffers: &HashMap<FileHandle, WriteBuffer>,
        fh: &FileHandle,
    ) -> FileHandle {
        let written = |h: &&FileHandle| buffers.get(*h).is_some_and(|b| b.writes > 0);
        if written(&fh) {
            return *fh;
        }
        let name = self.dir_index.name_for(self.namespace_id, fh);
        let all = name.map(|n| self.dir_index.handles(self.namespace_id, &n));
        let all = all.unwrap_or_default();
        *all.iter().find(written).unwrap_or(fh)
    }

    /// How many writes to the file of `fh` are not stored yet. `Some(0)`: it
    /// was created here, and nothing was written.
    fn unstored(&self, fh: &FileHandle) -> Option<u64> {
        let buffers = self.write_buffers.lock().lock_or_die("nfs_ops.buffered");
        buffers
            .get(&self.buffer_key(&buffers, fh))
            .map(|b| b.writes)
    }

    /// The file of `fh` was created here, and nothing was stored from here.
    fn created_here(&self, fh: &FileHandle) -> bool {
        let buffers = self.write_buffers.lock().lock_or_die("nfs_ops.buffered");
        let buffer = buffers.get(&self.buffer_key(&buffers, fh));
        buffer.is_some_and(|b| b.created)
    }

    /// What was written to the file of `fh` and is not stored yet.
    fn buffered(&self, fh: &FileHandle) -> Option<WriteBuffer> {
        let buffers = self.write_buffers.lock().lock_or_die("nfs_ops.buffered");
        // The clone releases the lock before a (potentially long) store.
        let buffer = buffers.get(&self.buffer_key(&buffers, fh))?;
        (buffer.writes > 0).then(|| buffer.clone())
    }

    /// The file was stored, with the first `writes` writes of its buffer in
    /// it. If there are more, the buffer stays and `rest` runs on it.
    fn stored(&self, fh: &FileHandle, writes: Option<u64>, rest: impl FnOnce(&mut WriteBuffer)) {
        let mut buffers = self.write_buffers.lock().lock_or_die("nfs_ops.stored");
        let key = self.buffer_key(&buffers, fh);
        match buffers.get_mut(&key) {
            Some(buffer) if buffer.writes > writes.unwrap_or(0) => {
                buffer.created = false;
                rest(buffer);
            }
            _ => {
                buffers.remove(&key);
            }
        }
    }

    /// Drop what was written and cannot be stored. Every client that wrote
    /// some of it sees another verifier on its COMMIT, and sends it again.
    fn drop_writes(&self, fh: &FileHandle) {
        let mut buffers = self.write_buffers.lock().lock_or_die("nfs_ops.drop");
        // Before the data goes: a COMMIT that finds none reads this next.
        *self
            .write_verifier
            .lock()
            .lock_or_die("nfs_ops.write_verifier") = new_write_verifier();
        let key = self.buffer_key(&buffers, fh);
        match buffers.get_mut(&key).filter(|b| b.created) {
            Some(buffer) => {
                buffer.data = Vec::new();
                buffer.writes = 0;
            }
            None => {
                buffers.remove(&key);
            }
        }
    }

    /// The verifier for WRITE and COMMIT. A WRITE reads it before it writes
    /// and a COMMIT after it stored, so that data that is dropped in between
    /// is noticed.
    pub(crate) fn write_verifier(&self) -> WriteVerifier {
        *self
            .write_verifier
            .lock()
            .lock_or_die("nfs_ops.write_verifier")
    }

    /// The file of `buffer` is still there under its name, on every node. It
    /// must not come back by being stored.
    async fn check_there(
        &self,
        name: Option<&str>,
        buffer: &WriteBuffer,
    ) -> Result<(), GatewayError> {
        buffer.check_name(name)?;
        let Some(name) = name else {
            return Ok(());
        };
        // Once another node's file was found under the name, it is the one
        // that has to be there.
        if buffer.created && self.kept_here(name) {
            return Ok(());
        }
        self.posix_read_floor().await?;
        let there = self.lookup_locked(name).await?;
        there.map(|_| ()).ok_or_else(gone)
    }

    /// Store what was written to the file since it was last stored, as a new
    /// object with all of the file in it. Returns its handle, or `None` if
    /// there was nothing to store.
    ///
    /// # Errors
    /// [`GatewayError::ServiceUnavailable`]: the data is kept, ask again. After
    /// any other error it is dropped: the clients are told by this error or by
    /// a new verifier, and a file is not kept from being read by data that
    /// cannot be stored. [`GatewayError::NotFound`]: the file is gone.
    pub async fn flush_writes(
        &self,
        fh: &FileHandle,
    ) -> Result<Option<(FileHandle, NfsWriteResponse)>, GatewayError> {
        if self.unstored(fh).unwrap_or(0) == 0 {
            return Ok(None);
        }
        let (name, _file) = self.lock_file(fh).await;
        self.flush_locked(fh, name).await
    }

    /// The file that `fh` leads to, locked, and its name if it has one.
    async fn lock_file(
        &self,
        fh: &FileHandle,
    ) -> (Option<String>, Option<crate::nfs_dir::NamesLocked<'_>>) {
        if let Some((name, guard)) = self.lock_name_of(fh).await {
            return (Some(name), Some(guard));
        }
        // No name has a NUL in it.
        let nameless = format!("\0{}", object_of(fh).0);
        (None, Some(self.names.lock(&nameless).await))
    }

    /// The name `fh` leads to, locked.
    pub(crate) async fn lock_name_of(
        &self,
        fh: &FileHandle,
    ) -> Option<(String, crate::nfs_dir::NamesLocked<'_>)> {
        let name_now = || self.dir_index.name_for(self.namespace_id, fh);
        self.names.lock_current(name_now).await
    }

    /// [`Self::flush_writes`] for a caller that has locked `name`, the name
    /// `fh` leads to.
    async fn flush_locked(
        &self,
        fh: &FileHandle,
        name: Option<String>,
    ) -> Result<Option<(FileHandle, NfsWriteResponse)>, GatewayError> {
        let Some(buffer) = self.buffered(fh) else {
            return Ok(None);
        };
        let writes = Some(buffer.writes);
        let stored = match self.check_there(name.as_deref(), &buffer).await {
            Ok(()) => self.store_locked(fh, name.as_deref(), buffer.data).await,
            Err(e) => Err(e),
        };
        match &stored {
            Ok(_) => self.stored(fh, writes, |_| {}),
            Err(GatewayError::ServiceUnavailable(_)) => {}
            Err(_) => self.drop_writes(fh),
        }
        stored.map(Some)
    }

    /// Store `data` as the file `fh` leads to, for a caller that has locked
    /// it. Its handles lead to the new object afterwards.
    async fn store_locked(
        &self,
        fh: &FileHandle,
        name: Option<&str>,
        data: Vec<u8>,
    ) -> Result<(FileHandle, NfsWriteResponse), GatewayError> {
        let size = data.len() as u64;
        // #127: a named file takes the NAME path (`create_with_name`):
        // it binds the name in the LOCAL store AND rides the Create
        // delta's name field so the hydrator replicates it to every
        // node. The placeholder-id override is dropped for named files
        // (the kernel's CREATE-time fh is repointed below), so
        // cross-protocol addressing is now GET-by-name (like S3), not
        // GET-by-placeholder-UUID. The rare unnamed/by-handle flush
        // keeps the placeholder-override path (Group V #1) + the
        // fresh-id-on-growth idempotency.
        let (new_fh, resp) = if name.is_some() {
            self.write_with_optional_id(data, name, None).await?
        } else {
            // A write to an id that exists already does nothing.
            let made_for = object_of(fh);
            let stored = answered(
                self.gateway
                    .object_size(self.tenant_id, self.namespace_id, made_for)
                    .await,
            )?;
            let target_id = if stored.flatten().is_none() {
                made_for
            } else {
                CompositionId(uuid::Uuid::new_v4())
            };
            self.write_with_optional_id(data, None, Some(target_id))
                .await?
        };

        // Update dir_index to point at the latest composition. Keeps
        // cross-protocol GET-by-name (S3) reading the freshest data;
        // older compositions become orphans and get GC'd by the chunk-
        // store cleaner. This is the explicit "compositions are
        // mutable until close" semantic for NFS-buffered writes.
        self.handles.repoint_file(fh, resp.composition_id);
        if let Some(name) = name {
            self.dir_index
                .update(self.namespace_id, fh, new_fh, resp.composition_id, size);
            // Every handle of the file reads what is stored now.
            for same in self.dir_index.handles(self.namespace_id, name) {
                self.handles.repoint_file(&same, resp.composition_id);
            }
        }
        Ok((new_fh, resp))
    }

    fn created_by(&self, fh: &FileHandle) -> Option<[u8; 8]> {
        let buffers = self.write_buffers.lock().lock_or_die("nfs_ops.create");
        buffers.get(fh)?.created_by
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
        let at = name.into();
        let name = &*at;
        let exists = || GatewayError::AlreadyExists(name.to_owned());
        let size = match how {
            CreateHow::Unchecked { size } => size,
            CreateHow::Guarded | CreateHow::Exclusive(_) => None,
        };
        let (fh, new) = {
            let _name = self.names.lock(name).await;
            self.check_parent(&at)?;
            match (self.lookup_locked(name).await?, how) {
                (None, _) => {
                    let (fh, _) = self.create_locked(name, how);
                    (fh, true)
                }
                (Some((fh, attrs)), CreateHow::Unchecked { .. })
                    if attrs.file_type == FileType::Regular =>
                {
                    (fh, false)
                }
                // The client asks again, because it had no answer.
                (Some((fh, _)), CreateHow::Exclusive(by)) if self.created_by(&fh) == Some(by) => {
                    (fh, false)
                }
                (Some(_), _) => return Err(exists()),
            }
        };
        if let Some(size) = size.filter(|s| !new || *s > 0) {
            self.set_size(&fh, size).await?;
        }
        Ok(fh)
    }

    /// Write to create a new named file (NFS CREATE).
    pub async fn write_named(
        &self,
        name: &str,
        data: Vec<u8>,
    ) -> Result<(FileHandle, NfsWriteResponse), GatewayError> {
        // #127: pass the name so it rides the replicated Create delta
        // (cross-node name resolution), in addition to the node-local
        // dir_index cache below.
        let _name = self.names.lock(name).await;
        let (fh, resp) = self.write_with_optional_id(data, Some(name), None).await?;
        self.dir_index.insert_stored(
            self.namespace_id,
            name,
            fh,
            resp.composition_id,
            u64::from(resp.count),
        );
        Ok((fh, resp))
    }

    /// Reserve a "pending" file handle for a freshly created NFS file
    /// without actually creating a composition in the gateway. For a name
    /// that is not there: [`Self::open_or_create`] looks first.
    ///
    /// Why: NFSv3 CREATE issues an empty file. The previous design
    /// called `gateway.write([])` to materialise an empty
    /// composition, which paid the full PUT cost (Raft delta + fjall
    /// write + chunk_id derive) for ~zero data. Flame at 64 KiB PUT
    /// showed this was ~22% of CPU on the PUT critical path; the
    /// actual user data WRITE then created a *second* composition
    /// and the first one was dead weight.
    ///
    /// New design — pending fh: synthesize the handle from a fresh
    /// UUID, register it in the handle registry, insert in
    /// `dir_index` with size 0, and put a buffer without writes in
    /// `write_buffers`, so that [`Self::read`] does not ask the gateway
    /// for a composition that doesn't exist yet. [`Self::flush_writes`]
    /// does the single `gateway.write(data)` and replaces the dir_index
    /// entry with the real composition.
    ///
    /// Crash semantics: identical to eventual-durability mode for
    /// the composition store — an empty file CREATE that survives
    /// for less than the flush interval may not persist across a
    /// crash. NFSv3 has no fsync hook on CREATE itself (only on
    /// WRITE FILE_SYNC / COMMIT), so this matches POSIX expectations
    /// for `creat(2)` durability before the first write.
    pub async fn create_pending_named(
        &self,
        name: &str,
    ) -> Result<(FileHandle, NfsWriteResponse), GatewayError> {
        let _name = self.names.lock(name).await;
        Ok(self.create_locked(name, CreateHow::Guarded))
    }

    fn create_locked(&self, name: &str, how: CreateHow) -> (FileHandle, NfsWriteResponse) {
        // Mint a fresh composition_id locally — never bound to a
        // real composition row. The `[comp_id 16][zeros 16]` layout
        // matches what `HandleRegistry::file_handle` produces for
        // post-write handles; clients can't tell the difference.
        let placeholder_id = CompositionId(uuid::Uuid::new_v4());
        let fh = self
            .handles
            .file_handle(self.namespace_id, self.tenant_id, placeholder_id);
        // A buffer without writes: nothing is stored for this handle yet.
        let created_by = match how {
            CreateHow::Exclusive(by) => Some(by),
            _ => None,
        };
        let buffer = WriteBuffer {
            created_by,
            created: true,
            named: true,
            ..WriteBuffer::default()
        };
        self.write_buffers
            .lock()
            .lock_or_die("nfs_ops.write_buffers")
            .insert(fh, buffer);
        self.dir_index
            .insert(self.namespace_id, name, fh, placeholder_id, 0);
        (
            fh,
            NfsWriteResponse {
                count: 0,
                composition_id: placeholder_id,
            },
        )
    }

    /// Write to create a new file (NFS CREATE + WRITE).
    pub async fn write(
        &self,
        data: Vec<u8>,
    ) -> Result<(FileHandle, NfsWriteResponse), GatewayError> {
        self.write_with_optional_id(data, None, None).await
    }

    /// Same as [`Self::write`] but pins the resulting composition to
    /// `comp_id_override` when `Some`. Used by [`Self::flush_writes`]
    /// to materialise the placeholder UUID minted at CREATE time as
    /// the actual stored composition_id — see Group V #1: without this,
    /// the NFS client's first response gives the caller a UUID that
    /// `comps.get(uuid)` doesn't resolve, so an S3 GET on the same
    /// UUID fails with 404.
    ///
    /// `name` (#127): when `Some`, the POSIX name rides the Create
    /// delta so it replicates to every node's name index (hydrator
    /// name_ops) — the same path S3 PUT binds a key through. Pass
    /// `None` for an unnamed/by-handle write.
    pub async fn write_with_optional_id(
        &self,
        data: Vec<u8>,
        name: Option<&str>,
        comp_id_override: Option<CompositionId>,
    ) -> Result<(FileHandle, NfsWriteResponse), GatewayError> {
        let resp = self
            .gateway
            .write(NfsWriteRequest {
                tenant_id: self.tenant_id,
                namespace_id: self.namespace_id,
                data,
                comp_id_override,
                name: name.map(str::to_owned),
            })
            .await?;

        let fh = self
            .handles
            .file_handle(self.namespace_id, self.tenant_id, resp.composition_id);

        Ok((fh, resp))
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
        if let Resolved::Answer(answer) = self.resolve(name).await? {
            return Ok(answer);
        }
        let _name = self.names.lock(name).await;
        self.lookup_locked(name).await
    }

    /// [`Self::lookup_by_name`] for a caller that has locked `name`. What it
    /// finds in the log and not in `dir_index` it puts there, so that later
    /// ops fast-path and a write through the handle has a name.
    async fn lookup_locked(
        &self,
        name: &str,
    ) -> Result<Option<(FileHandle, NfsAttrs)>, GatewayError> {
        let mut found = self.resolve(name).await?;
        if matches!(found, Resolved::Differs(_)) {
            // This node's store may be the one that is behind: a flush or a
            // rename through this node ended after the request's own barrier.
            self.posix_read_floor().await?;
            found = self.resolve(name).await?;
        }
        let comp_id = match found {
            Resolved::Answer(answer) => return Ok(answer),
            Resolved::Differs(None) => return Ok(None),
            Resolved::Differs(Some(comp_id)) => comp_id,
        };
        let size = answered(
            self.gateway
                .object_size(self.tenant_id, self.namespace_id, comp_id)
                .await,
        )?
        .flatten()
        .unwrap_or(0);
        let fh = self
            .handles
            .file_handle(self.namespace_id, self.tenant_id, comp_id);
        self.dir_index
            .adopt(self.namespace_id, name, fh, comp_id, size);
        // A handle that is open on the name reads what is stored now.
        for open in self.dir_index.handles(self.namespace_id, name) {
            self.handles.repoint_file(&open, comp_id);
        }
        let entry = self.dir_index.lookup(self.namespace_id, name);
        Ok(entry.map(|e| (e.file_handle, regular_attrs(&e))))
    }

    async fn resolve(&self, name: &str) -> Result<Resolved, GatewayError> {
        // 1) NFS-CREATE'd files and `mkdir`'d subdirs are tracked in
        // `dir_index`. The index alone doesn't carry type info — we
        // ask the handle registry whether the resolved handle is a
        // directory and pick the right mode + nlink + size shape.
        // A `dir_index` hit is authoritative for directories and symlinks.
        // Any other file is asked of the replicated index (1b), which knows
        // what other nodes and surfaces did to the name: an S3 PUT, a rename
        // or a delete there never touches this node's `dir_index` (I-V2,
        // I-V3). Only a name kept here alone (`DirEntry::local`), such as an
        // empty `create`d file, is served when that finds nothing.
        let mut found: Option<crate::nfs_dir::DirEntry> = None;
        if let Some(entry) = self.dir_index.lookup(self.namespace_id, name) {
            let fileid = u64::from_le_bytes(entry.file_handle[..8].try_into().unwrap_or([0; 8]));
            let is_dir = self.handles.is_directory(&entry.file_handle);
            // #53: report Symlink so the kernel's GETATTR sees ftype=NF4LNK
            // and calls READLINK after `ln -s target lnk`.
            let is_lnk = self.handles.is_symlink(&entry.file_handle);
            if is_dir || is_lnk {
                let (file_type, size, mode, nlink) = if is_dir {
                    (FileType::Directory, 4096, 0o755, 2)
                } else {
                    (FileType::Symlink, entry.size, 0o777, 1)
                };
                let attrs = NfsAttrs {
                    file_type,
                    size,
                    mode,
                    nlink,
                    uid: 0,
                    gid: 0,
                    fileid,
                    change: fileid,
                };
                return Ok(Resolved::Answer(Some((entry.file_handle, attrs))));
            }
            found = Some(entry);
        }

        // 1b) #127: replicated name index. Resolves a name written on
        // ANOTHER node (or by this node before a restart) — its binding
        // isn't in this node's in-memory `dir_index`, but the hydrator
        // has applied the Create-delta name_insert into the local store,
        // so `lookup_name` finds it (same store + path S3 GET uses). On
        // a hit, prime the local dir_index so subsequent ops fast-path
        // and READDIR surfaces it.
        let replicated = answered(
            self.gateway
                .lookup_name(self.tenant_id, self.namespace_id, name)
                .await,
        )?
        .flatten();
        if let Some(comp_id) = replicated {
            let known = found.filter(|e| e.composition_id == comp_id && !e.local);
            return Ok(match known {
                Some(e) => Resolved::Answer(Some((e.file_handle, regular_attrs(&e)))),
                None => Resolved::Differs(Some(comp_id)),
            });
        }
        if found.as_ref().is_some_and(|e| !e.local) {
            return Ok(Resolved::Differs(None));
        }

        // 2) Phase 15c.3: composition-by-UUID lookup. S3 PUT'd
        // objects are named by their composition UUID; the kernel
        // sends `LOOKUP("<uuid>")` for `dd /mnt/pnfs/<uuid>`. Parse
        // the name as a UUID and ask the gateway for it.
        if let Ok(uuid) = uuid::Uuid::parse_str(name) {
            let comp_id = CompositionId(uuid);
            let size = self
                .gateway
                .object_size(self.tenant_id, self.namespace_id, comp_id)
                .await;
            if let Some(size) = answered(size)?.flatten() {
                // Materialize a file handle for the composition; future
                // PUTFH/READ requests will resolve through the registry.
                let fh = self
                    .handles
                    .file_handle(self.namespace_id, self.tenant_id, comp_id);
                let attrs = NfsAttrs {
                    file_type: FileType::Regular,
                    size,
                    mode: 0o644,
                    nlink: 1,
                    uid: 0,
                    gid: 0,
                    fileid: number(&fh),
                    change: number(comp_id.0.as_bytes()),
                };
                return Ok(Resolved::Answer(Some((fh, attrs))));
            }
        }

        // Nothing is stored under this name.
        let kept_here = found.map(|e| (e.file_handle, regular_attrs(&e)));
        Ok(Resolved::Answer(kept_here))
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
        let dir = self.directory(&dir)?;
        let mut entries: Vec<ReadDirEntry> = Vec::new();

        // NFS-CREATE'd files (named via dir_index). Their backing
        // compositions are tracked here so the Phase 15c.3 enumeration
        // below can skip them — otherwise `a.txt` (named) and the
        // composition's UUID would both surface in `ls`.
        let mut named_comp_ids: std::collections::HashSet<CompositionId> =
            std::collections::HashSet::new();
        let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut stored_here = std::collections::HashMap::new();
        for dir_entry in self.dir_index.list(self.namespace_id) {
            named_comp_ids.insert(dir_entry.composition_id);
            let fileid =
                u64::from_le_bytes(dir_entry.file_handle[..8].try_into().unwrap_or([0; 8]));
            if !dir_entry.local {
                // Listed below, if the name still exists.
                stored_here.insert(dir_entry.composition_id, fileid);
                continue;
            }
            if let Some(name) = name_in(&dir, &dir_entry.name) {
                entries.push(ReadDirEntry {
                    fileid,
                    name: name.to_owned(),
                });
            }
            seen_names.insert(dir_entry.name);
        }

        // #127: replicated named entries — files created on OTHER nodes
        // (or before a restart) live in the replicated name index, which
        // the hydrator keeps current locally. Surface them by name so
        // `ls` is consistent cluster-wide. Dedup against the local
        // dir_index by name (a locally-written file appears in both).
        if let Some(named) = answered(
            self.gateway
                .list_names(self.tenant_id, self.namespace_id)
                .await,
        )? {
            for (name, comp_id, _size) in named {
                if seen_names.contains(&name) {
                    continue;
                }
                named_comp_ids.insert(comp_id);
                let Some(name) = name_in(&dir, &name) else {
                    continue;
                };
                let own =
                    u64::from_le_bytes(comp_id.0.as_bytes()[..8].try_into().unwrap_or([0; 8]));
                entries.push(ReadDirEntry {
                    fileid: stored_here.get(&comp_id).copied().unwrap_or(own),
                    name: name.to_owned(),
                });
            }
        }

        // Phase 15c.3: also enumerate compositions stored in the
        // namespace (S3-PUT'd objects have no dir_index entry but
        // are visible to NFS as files named by their UUID). Skip
        // any composition that's already surfaced via a named entry.
        if !dir.is_empty() {
            return Ok(entries);
        }
        if let Some(comps) = answered(self.gateway.list(self.tenant_id, self.namespace_id).await)? {
            for (comp_id, _size) in comps {
                if named_comp_ids.contains(&comp_id) {
                    continue;
                }
                entries.push(ReadDirEntry {
                    fileid: u64::from_le_bytes(
                        comp_id.0.as_bytes()[..8].try_into().unwrap_or([0; 8]),
                    ),
                    name: comp_id.0.to_string(),
                });
            }
        }

        Ok(entries)
    }

    /// Remove a file by name.
    ///
    /// GH #36: this must (a) drop the dir-index binding and (b) call
    /// the gateway's `delete` path so the composition is removed and
    /// every referenced chunk's refcount is decremented. Without (b)
    /// the chunk-store's bitmap allocator never sees the space come
    /// back — on the GCP 2026-05-15 perf cluster this manifested as
    /// `device full: largest free extent is 256 KiB` after ~200 GB
    /// of cumulative writes, despite 2.8 TB of raw NVMe untouched.
    /// Decrementing chunk refcounts is necessary but not sufficient —
    /// the runtime's periodic GC task (see `runtime.rs`) is what
    /// actually frees the device extents once `refcount == 0`.
    pub async fn remove_file(&self, name: impl Into<Place> + Send) -> Result<(), GatewayError> {
        let at = name.into();
        let name = &*at;
        // What the name leads to now, whoever stored, renamed or deleted it:
        // the id this node knew the name by may have another name since.
        // I-V3, I-L7: a store that cannot answer is not "absent".
        let missing = || GatewayError::NotFound("file not found".into());
        let _name = self.names.lock(name).await;
        self.check_parent(&at)?;
        let (fh, _) = self.lookup_locked(name).await?.ok_or_else(missing)?;
        let entry = self.dir_index.lookup(self.namespace_id, name);
        let entry = entry.ok_or_else(missing)?;
        let composition_id = entry.composition_id;

        // Nothing is stored for a directory or a file without data.
        let is_dir = self.handles.is_directory(&fh);
        if is_dir {
            self.check_empty(name).await?;
        }
        if entry.local && entry.size == 0 || is_dir {
            self.dir_index.remove(self.namespace_id, name);
            return Ok(());
        }

        // A delete refused because this node's store is behind did nothing:
        // the client retries, and the dir entry stays until one succeeds.
        // Otherwise best-effort: gateway.delete decrements chunk refcounts and
        // emits the cluster-wide Delete delta. If the call fails (e.g.
        // the composition was already deleted out-of-band, or the
        // cluster transport is degraded) we still return Ok — the dir
        // entry is gone, the kernel is satisfied, and the next GC pass
        // is harmless because the composition's chunks remain
        // ref-held by any surviving references.
        let deleted = self
            .gateway
            .delete(self.tenant_id, self.namespace_id, composition_id)
            .await;
        if let Err(e @ (GatewayError::ServiceUnavailable(_) | GatewayError::TenantShredded(_))) =
            deleted
        {
            return Err(e);
        }
        // Drop the local dir entry before REMOVE returns, so the kernel
        // sees the file gone.
        self.dir_index.remove(self.namespace_id, name);
        if let Err(e) = deleted {
            tracing::warn!(
                error = %e,
                name = %name,
                composition_id = %composition_id.0,
                "NFS REMOVE: gateway.delete failed; dir entry dropped but \
                 chunk refcounts not decremented",
            );
        }

        Ok(())
    }

    /// Rename a file within the namespace: through the log if its name is
    /// there, so that every node has it (I-V2), in `dir_index` alone if not.
    ///
    /// A failure leaves this node's entry as it was, and the client can
    /// retry (I-L7). The log may have the rename all the same, where only the
    /// answer was lost: the retry then finds the file under its new name and
    /// is done, unless a LOOKUP of the new name came first.
    pub async fn rename_file(
        &self,
        old_name: impl Into<Place> + Send,
        new_name: impl Into<Place> + Send,
    ) -> Result<(), GatewayError> {
        let (from, to) = (old_name.into(), new_name.into());
        let (old_name, new_name) = (&*from, &*to);
        let ns = self.namespace_id;
        let missing = || GatewayError::NotFound("source file not found".into());
        let _names = self.names.lock_both(old_name, new_name).await;
        self.check_parent(&from)?;
        self.check_parent(&to)?;
        // Buffered data becomes an object under the old name first.
        for fh in self.dir_index.handles(ns, old_name) {
            self.flush_locked(&fh, Some(old_name.to_owned())).await?;
        }
        // Brings a file another node or another surface wrote into `dir_index`.
        let source = self.lookup_locked(old_name).await?;
        let known = self.dir_index.lookup(ns, old_name);
        let Some((source_fh, _)) = source else {
            // This node knew the file by the old name, and it has the new one.
            let Some(known) = known.filter(|e| !e.local) else {
                return Err(missing());
            };
            let there = answered(self.gateway.lookup_name(self.tenant_id, ns, new_name).await)?;
            if there.flatten() != Some(known.composition_id) {
                return Err(missing());
            }
            self.dir_index.rename(self.namespace_id, old_name, new_name);
            return Ok(());
        };
        let entry = known.ok_or_else(missing)?;
        let target = self.lookup_locked(new_name).await?;
        if old_name == new_name {
            return Ok(());
        }
        // RFC 8881 §18.26.3: a directory and a file do not replace each other.
        let from_dir = self.handles.is_directory(&source_fh);
        let replaces = target.map(|(fh, _)| self.handles.is_directory(&fh));
        if replaces.is_some_and(|dir| dir != from_dir) {
            return Err(GatewayError::AlreadyExists(
                "a directory and a file cannot replace each other".into(),
            ));
        }
        if from_dir {
            if is_below(old_name, new_name) {
                return Err(GatewayError::InvalidArgument("into itself".into()));
            }
            if replaces.is_some() {
                self.check_empty(new_name).await?;
            }
            // Each name in it has its own entry in the log, so they cannot
            // move at once yet. `mv` copies on this answer.
            self.check_empty(old_name).await.map_err(|e| match e {
                GatewayError::DirectoryNotEmpty => GatewayError::CrossShardRename,
                e => e,
            })?;
        }
        if !entry.local {
            let id = entry.composition_id;
            self.gateway
                .rename(self.tenant_id, ns, id, old_name, new_name)
                .await?;
        } else if !from_dir {
            // What a file without data or a symlink replaces must not come
            // back.
            self.gateway
                .delete_name(self.tenant_id, ns, new_name)
                .await?;
        }
        self.dir_index.rename(self.namespace_id, old_name, new_name);
        Ok(())
    }

    /// Set file attributes (mode, size). Returns updated attrs.
    pub async fn setattr(
        &self,
        fh: &FileHandle,
        _mode: Option<u32>,
        size: Option<u64>,
    ) -> Result<NfsAttrs, GatewayError> {
        if let Some(size) = size {
            self.set_size(fh, size).await?;
        }
        // In-memory store: attrs are computed, not stored.
        // Return current attrs (mode update is advisory for now).
        self.getattr(fh).await
    }

    /// The path of a directory from the namespace root, empty for the root.
    ///
    /// # Errors
    /// `NotFound` for a handle whose directory is gone, or that this server
    /// did not make; `NotADirectory` for one of something else.
    fn directory(&self, fh: &FileHandle) -> Result<String, GatewayError> {
        let root = self.handles.root_handle(self.namespace_id, self.tenant_id);
        // The pseudo-root has the names of the root, and `default` besides.
        if *fh == root || *fh == self.handles.pseudo_root_handle() {
            return Ok(String::new());
        }
        if !self.handles.is_directory(fh) {
            return Err(match self.handles.lookup(fh) {
                Some(_) => GatewayError::NotADirectory,
                None => gone(),
            });
        }
        let path = self.dir_index.name_for(self.namespace_id, fh);
        path.ok_or_else(gone)
    }

    /// The path of `name` in a directory: what the file is called in the log.
    ///
    /// # Errors
    /// As [`Self::directory`]; `InvalidArgument` or `NameTooLong` for what
    /// cannot be a name.
    pub(crate) fn path_in(&self, dir: &[u8], name: &str) -> Result<Place, GatewayError> {
        let fh = FileHandle::try_from(dir).map_err(|_| gone())?;
        let dir = self.directory(&fh)?;
        if !is_name(name) {
            return Err(GatewayError::InvalidArgument("not a name".into()));
        }
        if name.len() > MAX_NAME_BYTES {
            return Err(GatewayError::NameTooLong);
        }
        Ok(Place {
            path: within(&dir, name),
            dir: Some(fh),
        })
    }

    /// The directory of a name is still there and is the one the client named:
    /// between finding its path and locking the name, another one can have come
    /// in its place. The caller has locked the name, so it stays.
    fn check_parent(&self, at: &Place) -> Result<(), GatewayError> {
        let Some(dir) = &at.dir else {
            return Ok(());
        };
        if self.directory(dir)? != parent_of(at).unwrap_or_default() {
            // The client sends it again, and then this finds the new path.
            let moved = "the directory was renamed meanwhile";
            return Err(GatewayError::ServiceUnavailable(moved.into()));
        }
        Ok(())
    }

    /// Refuse a directory with names in it, on any node.
    async fn check_empty(&self, path: &str) -> Result<(), GatewayError> {
        // A rename or a flush into it may have ended after this request's own
        // barrier, and this node's store may not have it yet.
        self.posix_read_floor().await?;
        let inside = |name: &str| is_below(path, name);
        let here = self.dir_index.list(self.namespace_id);
        if here.iter().any(|e| e.local && inside(&e.name)) {
            return Err(GatewayError::DirectoryNotEmpty);
        }
        let names = self.gateway.list_names(self.tenant_id, self.namespace_id);
        let stored = answered(names.await)?.unwrap_or_default();
        let Some((name, ..)) = stored.iter().find(|(name, ..)| inside(name)) else {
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
        let at = name.into();
        let name = &*at;
        let _name = self.names.lock(name).await;
        self.check_parent(&at)?;
        if self.lookup_locked(name).await?.is_some() {
            return Err(GatewayError::AlreadyExists(name.to_owned()));
        }
        // Not made from the name: a directory that is renamed keeps its
        // handle, and its old name is free for another one.
        let mut fh = [0u8; 32];
        fh[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        fh[16] = 0xFE; // marker for subdirectory

        self.dir_index.insert(
            self.namespace_id,
            name,
            fh,
            CompositionId(uuid::Uuid::nil()), // dirs have no composition
            0,
        );

        // Register the new fh in the handle registry. Pre-2026-05-07
        // the dir_index insert above was the only effect — any
        // follow-up op (kernel does GETATTR on the freshly-returned
        // handle to verify) would `handles.lookup(&fh)` and miss,
        // returning `NFS3ERR_BADHANDLE` → kernel errno 521.
        self.handles
            .register_dir_handle(fh, self.namespace_id, self.tenant_id);

        Ok((
            fh,
            NfsAttrs {
                file_type: FileType::Directory,
                size: 4096,
                mode: 0o755,
                nlink: 2,
                uid: 0,
                gid: 0,
                fileid: number(&fh),
                change: number(&fh),
            },
        ))
    }

    /// Remove a directory by name.
    pub async fn rmdir(&self, name: impl Into<Place> + Send) -> Result<(), GatewayError> {
        let at = name.into();
        let name = &*at;
        let _name = self.names.lock(name).await;
        self.check_parent(&at)?;
        let missing = || GatewayError::NotFound("directory not found".into());
        let (fh, _) = self.lookup_locked(name).await?.ok_or_else(missing)?;
        if !self.handles.is_directory(&fh) {
            return Err(GatewayError::NotADirectory);
        }
        self.check_empty(name).await?;
        self.dir_index.remove(self.namespace_id, name);
        Ok(())
    }

    /// Check access permissions. Returns allowed access bits.
    /// Single-tenant in-memory: all access granted.
    pub fn access(&self, fh: &FileHandle) -> Result<u32, GatewayError> {
        let _ = self
            .handles
            .lookup(fh)
            .ok_or_else(|| GatewayError::ProtocolError("stale handle".into()))?;
        // ACCESS4_READ | ACCESS4_LOOKUP | ACCESS4_MODIFY | ACCESS4_EXTEND | ACCESS4_DELETE | ACCESS4_EXECUTE
        Ok(0x3F)
    }

    /// Create a symbolic link. Stores target as inline data and
    /// registers the resulting fh as `HandleEntry::Symlink` so
    /// `readlink` can later distinguish it from a regular file
    /// (RFC 1813 §3.3.5 / RFC 7530 §16.11.6 require READLINK on a
    /// non-symlink to return INVAL).
    pub async fn symlink(
        &self,
        name: impl Into<Place> + Send,
        target: &str,
    ) -> Result<(FileHandle, NfsAttrs), GatewayError> {
        let at = name.into();
        let name = &*at;
        let _name = self.names.lock(name).await;
        self.check_parent(&at)?;
        if self.lookup_locked(name).await?.is_some() {
            return Err(GatewayError::AlreadyExists(name.to_owned()));
        }
        // `self.write` calls `handles.file_handle(...)` which registers
        // the new fh as `File`. Re-register the same fh as `Symlink`
        // so the entry reflects the actual file type.
        let (fh, resp) = self.write(target.as_bytes().to_vec()).await?;
        let _ = self
            .handles
            .symlink_handle(self.namespace_id, self.tenant_id, resp.composition_id);
        self.dir_index.insert(
            self.namespace_id,
            name,
            fh,
            resp.composition_id,
            target.len() as u64,
        );
        Ok((
            fh,
            NfsAttrs {
                file_type: FileType::Symlink,
                size: target.len() as u64,
                mode: 0o777,
                nlink: 1,
                uid: 0,
                gid: 0,
                fileid: number(&fh),
                change: number(&fh),
            },
        ))
    }

    /// Read a symbolic link target. Capped at 4096 bytes (NFS3 MAXPATHLEN).
    ///
    /// RFC 1813 §3.3.5 + RFC 7530 §16.11.6: READLINK on a non-symlink
    /// target MUST return NFS3ERR_INVAL / NFS4ERR_INVAL. Pre-2026-05-15
    /// any `File` handle returned `Ok(file_contents)`, silently
    /// type-confusing a regular file as a symlink. The handle-registry
    /// `is_symlink` gate enforces the RFC contract; callers surface the
    /// `InvalidArgument` error in the wire response.
    pub async fn readlink(&self, fh: &FileHandle) -> Result<String, GatewayError> {
        if !self.handles.is_symlink(fh) {
            return Err(GatewayError::InvalidArgument(
                "READLINK on a non-symlink".into(),
            ));
        }
        let resp = self.read(fh, 0, 4096).await?;
        String::from_utf8(resp.data)
            .map_err(|_| GatewayError::ProtocolError("invalid symlink target".into()))
    }
}

/// Directory entry for READDIR response.
pub struct ReadDirEntry {
    pub fileid: u64,
    pub name: String,
}

/// What a client wrote to a file and the server holds until it is stored.
#[derive(Clone, Default)]
pub struct WriteBuffer {
    /// The whole file, once something was written.
    data: Vec<u8>,
    /// How many writes are in it. None: the file was created and nothing is
    /// stored for it.
    writes: u64,
    /// The file was created here, and nothing is stored for it yet.
    created: bool,
    /// The file has a name.
    named: bool,
    /// The verifier of the exclusive create that made the file.
    created_by: Option<[u8; 8]>,
}

impl WriteBuffer {
    /// `name` is the name the file has now. One that had a name and has none
    /// was removed or replaced.
    fn check_name(&self, name: Option<&str>) -> Result<(), GatewayError> {
        if self.named && name.is_none() {
            return Err(gone());
        }
        Ok(())
    }
}

/// A name in a directory.
#[derive(Clone, Debug)]
pub struct Place {
    /// The path from the namespace root.
    path: String,
    /// The directory a client named; by now it may have another path.
    dir: Option<FileHandle>,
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

/// Where `data` ends when it is written at `offset`.
fn end_of(offset: u64, data: &[u8]) -> Result<usize, GatewayError> {
    let end = offset.checked_add(data.len() as u64);
    let end = end.filter(|e| *e <= MAX_FILE_BYTES);
    end.and_then(|e| usize::try_from(e).ok())
        .ok_or(GatewayError::FileTooLarge)
}

fn put_at(file: &mut Vec<u8>, end: usize, data: &[u8]) {
    if file.len() < end {
        file.resize(end, 0);
    }
    file[end - data.len()..end].copy_from_slice(data);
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

/// The object a handle was made for.
fn object_of(fh: &FileHandle) -> CompositionId {
    let mut id = [0u8; 16];
    id.copy_from_slice(&fh[..16]);
    CompositionId(uuid::Uuid::from_bytes(id))
}

/// An object, the namespace it is in and the tenant it belongs to.
type ObjectOf = (NamespaceId, OrgId, CompositionId);

/// What an open handle leads to.
enum OpenFile {
    /// What the file's name leads to: the read floor is met.
    Named(ObjectOf),
    /// No name of it is known here, and nothing was asked.
    Unnamed(ObjectOf),
    /// Created here, and nobody has stored anything.
    Empty,
}

/// What a name leads to.
enum Resolved {
    /// The answer to a LOOKUP; `None` is "no such file".
    Answer(Option<(FileHandle, NfsAttrs)>),
    /// `dir_index` has another object for the name, or none, or has one that
    /// this node's store does not. This is what the store has.
    Differs(Option<CompositionId>),
}

/// The attributes of a regular file served from its `dir_index` entry.
fn regular_attrs(entry: &crate::nfs_dir::DirEntry) -> NfsAttrs {
    NfsAttrs {
        file_type: FileType::Regular,
        size: entry.size,
        mode: 0o644,
        nlink: 1,
        uid: 0,
        gid: 0,
        fileid: number(&entry.file_handle),
        change: number(entry.composition_id.0.as_bytes()),
    }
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
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_crypto::keys::SystemMasterKey;

    fn ctx() -> NfsContext<InMemoryGateway> {
        context_over(gateway())
    }

    fn context_over<G: GatewayOps>(gw: G) -> NfsContext<G> {
        NfsContext::new(NfsGateway::new(gw), tenant(), namespace())
    }

    fn tenant() -> OrgId {
        OrgId(uuid::Uuid::nil())
    }

    fn namespace() -> NamespaceId {
        NamespaceId(uuid::Uuid::from_u128(1))
    }

    fn gateway() -> InMemoryGateway {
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
        InMemoryGateway::new(
            store,
            kiseki_chunk::arc_async(ChunkStore::new()),
            master_key,
        )
    }

    /// A client that keeps a file open sends COMMIT more than once. Readers by
    /// name (S3, another node, a restart) get what the last one stored.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_committed_twice_is_whole_under_its_name() {
        let gw = std::sync::Arc::new(gateway());
        let writer = context_over(std::sync::Arc::clone(&gw));
        let (fh, _) = writer.create_pending_named("f").await.unwrap();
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
    /// the same store is this node after a restart: its `dir_index` is empty.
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
        let (fh, _) = before.create_pending_named("log").await.unwrap();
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

    /// A file without data has no object yet, so its rename is local. The
    /// file it replaces is gone all the same.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_file_renamed_over_another_replaces_it() {
        let gw = std::sync::Arc::new(gateway());
        let before = context_over(std::sync::Arc::clone(&gw));
        before.write_named("target", vec![1; 64]).await.unwrap();
        before.create_pending_named("empty").await.unwrap();
        before.rename_file("empty", "target").await.unwrap();
        let (_, attrs) = before.lookup_by_name("target").await.unwrap().unwrap();
        assert_eq!(attrs.size, 0);
        let after = context_over(gw).lookup_by_name("target").await.unwrap();
        assert!(after.is_none());
    }

    /// I-V3 (review M3): a name another surface rebinds (an S3 PUT of the
    /// same key, which binds the name in the replicated index but never
    /// touches this node's `dir_index`) must resolve to the new
    /// composition. A non-empty `dir_index` hit used to be returned without
    /// asking the replicated index, so a POSIX read after the overwrite
    /// served the old bytes although the read floor had applied the new
    /// binding.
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
                tenant_id: ctx.tenant_id,
                namespace_id: ctx.namespace_id,
                data: vec![b'B'; 2048],
                comp_id_override: None,
                name: Some("shared-key".to_owned()),
            })
            .await
            .expect("other-surface write");

        let (fh, attrs) = ctx
            .lookup_by_name("shared-key")
            .await
            .expect("answered")
            .expect("lookup after the overwrite");
        let want = ctx
            .handles
            .file_handle(ctx.namespace_id, ctx.tenant_id, resp.composition_id);
        assert_ne!(fh, old_fh, "the stale node-local binding was served");
        assert_eq!(
            fh, want,
            "resolves the composition the name is bound to now"
        );
        assert_eq!(attrs.size, 2048);
    }

    /// #127: a file that is created and not written has size 0 in
    /// `dir_index`. Once another node has stored it, a LOOKUP has to answer
    /// from the replicated index.
    #[tokio::test(flavor = "multi_thread")]
    async fn size0_placeholder_lookup_defers_to_committed_comp() {
        let ctx = ctx();

        // OPEN(CREATE,"pf.txt"): size-0 placeholder in dir_index, nothing
        // committed yet. lookup sees a genuinely-empty file.
        let _ = ctx
            .create_pending_named("pf.txt")
            .await
            .expect("create_pending");
        let before = ctx
            .lookup_by_name("pf.txt")
            .await
            .expect("answered")
            .expect("placeholder lookup");
        assert_eq!(before.1.size, 0, "uncommitted file reads as empty");
        assert_eq!(before.1.file_type, FileType::Regular);

        // Another node stores it: `dir_index` here does not learn of that.
        let data = vec![b'Z'; 4096];
        let resp = ctx
            .gateway
            .write(crate::nfs::NfsWriteRequest {
                tenant_id: ctx.tenant_id,
                namespace_id: ctx.namespace_id,
                data: data.clone(),
                comp_id_override: None,
                name: Some("pf.txt".to_owned()),
            })
            .await
            .expect("named write");

        // lookup_by_name MUST now resolve the committed comp (real size +
        // its file handle), not the stale size-0 placeholder.
        let after = ctx
            .lookup_by_name("pf.txt")
            .await
            .expect("answered")
            .expect("committed lookup");
        assert_eq!(
            after.1.size,
            data.len() as u64,
            "resolves committed bytes, not the size-0 placeholder"
        );
        let want_fh = ctx
            .handles
            .file_handle(ctx.namespace_id, ctx.tenant_id, resp.composition_id);
        assert_eq!(after.0, want_fh, "fh points at the committed composition");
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
        let (fh, _) = ctx
            .create_pending_named("sustained-fio")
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

    /// Build N `NfsContext`s that share ONE composition store (via
    /// `Arc<InMemoryGateway>`) but each have their own node-local
    /// `dir_index` — a local model of N cluster nodes. (Shared store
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
            .map(|_| NfsContext::new(NfsGateway::new(Arc::clone(&gw)), tenant, ns))
            .collect()
    }

    /// #127: NFS names must resolve cluster-wide, not only on the writer
    /// node. Pre-fix the name lived only in the writer's in-memory
    /// `dir_index`; a LOOKUP on another node returned nothing even
    /// though the composition was replicated. The fix rides the name
    /// into the Create delta (replicated name index) + a read-side
    /// fallback. Here: write on node A, resolve + read on node B (whose
    /// dir_index is empty).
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

        // READDIR on node B surfaces the name too (not just node A's
        // dir_index).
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
        ctx.create_pending_named("file").await.unwrap();
        let path = ctx.path_in(&dir, "x").unwrap();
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
        let path = ctx.path_in(&dir, "x").unwrap();
        ctx.rename_file("d", "e").await.unwrap();
        ctx.mkdir("d").await.unwrap();
        ctx.create_pending_named("d/x").await.unwrap();
        ctx.create_pending_named("file").await.unwrap();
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
        assert_eq!(&*ctx.path_in(&dir, "x").unwrap(), "e/x");
    }
}
