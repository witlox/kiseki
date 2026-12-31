//! The POSIX verbs of the native service (ADR-042 §1.1, amended 2026-12-25).
//!
//! Each is one operation of the file layer that the NFS server has,
//! [`NfsContext`]: names, directories, what was written and is not stored yet,
//! and sending again are the same code for both. A request first shows that its
//! tenant owns the namespace (I-T1) and meets the POSIX read floor (I-V3).

use std::collections::HashMap;
use std::sync::Arc;

use kiseki_audit::operations::Operation;
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::{entry_fault, Identity, Requester};
use kiseki_composition::node::NodeKind;
use kiseki_control::grpc::rights::{asked_list, asked_replaces, told_list};
use kiseki_log::leases::TakenBefore;
use kiseki_proto::native_contract::posix_errno::{Fenced, PosixErrno};
use kiseki_proto::native_contract::RequestPrincipal;
use kiseki_proto::v1::native as np;
use kiseki_proto::v1::NamedByIssuer;
use tonic::Status;

use super::recording::Asking;
use super::server::{ns_from_proto, workflow_ref_bytes, ServerImpl};
use crate::error::GatewayError;
use crate::nfs::NfsGateway;
use crate::nfs_ops::{
    handle_of, CreateHow, FileHandle, HandleKind, NfsAttrs, NfsContext, NfsShared, OfVersion, Place,
};
use crate::ops::{GatewayOps, NewRights, RightsChange};
use crate::recording::moved;

/// The file layer of one namespace, as a requester has it.
pub type Files = NfsContext<Arc<dyn GatewayOps>>;

/// What all of its requesters have together.
type Shared = NfsShared<Arc<dyn GatewayOps>>;

/// How many names one answer to `ReadDir` has.
const NAMES_AT_ONCE: usize = 8192;

/// The most that one `Read` returns (ADR-042 §1.5).
const MAX_READ: u64 = 64 * 1024 * 1024;

/// The same for `ReadVersion`, which hashes what it returns.
const MAX_OF_VERSION: u64 = 8 * 1024 * 1024;

/// One file layer per namespace, for all who use it on this node: two of them
/// would each hold unsent writes to the same file.
#[derive(Default)]
pub struct FilesOf {
    known: parking_lot::Mutex<HashMap<(OrgId, NamespaceId), Arc<Shared>>>,
}

impl FilesOf {
    /// Use `files` for its namespace. The NFS server brings its own.
    pub fn insert(&self, files: &Files) {
        let of = (files.tenant_id, files.namespace_id);
        self.known.lock().insert(of, Arc::clone(files.shared()));
    }

    /// The one of a namespace that the tenant owns, which the caller has
    /// checked: what is here stays.
    fn of(&self, ops: &Arc<dyn GatewayOps>, who: Requester, ns: NamespaceId) -> Files {
        let mut known = self.known.lock();
        if let Some(files) = known.get(&(who.tenant(), ns)) {
            return files.asked_by(who);
        }
        let files = NfsContext::new(NfsGateway::new(Arc::clone(ops)), who, ns);
        crate::nfs_server::watch(files.shared());
        known.insert((files.tenant_id, ns), Arc::clone(files.shared()));
        files
    }

    fn known(&self, tenant: OrgId, ns: NamespaceId) -> Option<Arc<Shared>> {
        self.known.lock().get(&(tenant, ns)).cloned()
    }
}

/// A request that was let in.
struct Admitted<'a> {
    files: Files,
    control: &'a np::ControlFields,
    tenant: OrgId,
    /// A write without `workflow_ref`, to be counted when it is done.
    unattributed: bool,
}

impl Admitted<'_> {
    /// The same for a change of rights to `what`. A key that a client uses again for another
    /// change does not make it the same one: that would be told as made, and was not.
    fn request_for(&self, what: &impl serde::Serialize) -> Option<[u8; 8]> {
        let what = postcard::to_allocvec(what).ok()?;
        let key = uuid::Uuid::new_v5(
            &uuid::Uuid::from_u64_pair(0, u64::from_be_bytes(self.request()?)),
            &what,
        );
        let mut by = [0; 8];
        by.copy_from_slice(&key.as_bytes()[..8]);
        Some(by)
    }

    /// The same for a request that is sent again, by whoever sent it first: a client chooses
    /// its key as it likes.
    #[allow(clippy::unnecessary_wraps)] // As it is used.
    fn request(&self) -> Option<[u8; 8]> {
        let mut key = uuid::Uuid::new_v5(&self.tenant.0, &self.control.idempotency_key);
        if let Some(who) = self.files.who().identity() {
            for of in [&who.issuer, &who.subject] {
                key = uuid::Uuid::new_v5(&key, of.as_bytes());
            }
        }
        let mut by = [0; 8];
        by.copy_from_slice(&key.as_bytes()[..8]);
        Some(by)
    }
}

type Refused = (tonic::Code, PosixErrno);

fn status((code, errno): Refused) -> Status {
    Status::new(code, errno.as_str())
}

fn invalid() -> Status {
    status((tonic::Code::InvalidArgument, PosixErrno::Invalid))
}

/// The answer to an operation on something that has a handle.
#[allow(clippy::needless_pass_by_value)] // For `map_err`.
pub(super) fn refused(e: GatewayError) -> Status {
    use tonic::Code;
    use GatewayError as E;
    use PosixErrno as P;
    if let E::LeaseFenced {
        current,
        taken_before,
    } = e
    {
        let taken = match taken_before {
            TakenBefore::Yes => Some(true),
            TakenBefore::No => Some(false),
            TakenBefore::NotKnown => None,
        };
        return Status::aborted(Fenced { current, taken }.reason());
    }
    let refused = match &e {
        // `NfsContext` says so of a handle that leads to nothing.
        E::NotFound(_) | E::ProtocolError(_) => (Code::NotFound, P::Stale),
        E::NamespaceNotFound(_) => (Code::NotFound, P::NoEntry),
        E::AlreadyExists(_) => (Code::AlreadyExists, P::Exists),
        E::NotADirectory => (Code::FailedPrecondition, P::NotDirectory),
        E::IsADirectory => (Code::FailedPrecondition, P::IsDirectory),
        E::DirectoryNotEmpty => (Code::FailedPrecondition, P::NotEmpty),
        E::CrossShardRename => (Code::FailedPrecondition, P::CrossDevice),
        // The caller looks at the new list first.
        // Not "again": what the caller has is of the list before.
        E::RightsChanged => (Code::Aborted, P::Stale),
        E::NameTooLong => (Code::InvalidArgument, P::NameTooLong),
        E::FileTooLarge => (Code::OutOfRange, P::FileTooLarge),
        // As `setfacl` answers.
        E::QuotaExceeded => (Code::ResourceExhausted, P::Quota),
        E::InsufficientStorage(_) | E::RightsListFull => (Code::ResourceExhausted, P::NoSpace),
        E::ReadOnlyNamespace => (Code::FailedPrecondition, P::ReadOnly),
        E::InvalidArgument(_) => (Code::InvalidArgument, P::Invalid),
        E::OperationNotSupported(_) => (Code::Unimplemented, P::NotSupported),
        E::TenantShredded(_) => (Code::FailedPrecondition, P::KeyDestroyed),
        E::ServiceUnavailable(_) | E::FileChanged | E::StaleView { .. } => {
            (Code::Unavailable, P::Again)
        }
        E::LeaderUnavailable { .. } | E::ForwardToLeader { .. } => (Code::Unavailable, P::Again),
        E::AuthenticationFailed(_) => (Code::Unauthenticated, P::Io),
        E::AccessDenied => (Code::PermissionDenied, P::AccessDenied),
        E::LeaseFenced { .. } | E::PreconditionFailed(_) | E::Upstream(_) | E::MayBeStored => {
            (Code::Internal, P::Io)
        }
    };
    if refused.1 == P::Io {
        tracing::warn!(error = %e, "native: a POSIX verb failed");
    }
    status(refused)
}

fn sha256(data: &[u8]) -> Vec<u8> {
    let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data);
    hash.as_ref().to_vec()
}

fn no_entry() -> Status {
    status((tonic::Code::NotFound, PosixErrno::NoEntry))
}

/// The same for an operation on a name: "nothing" is said of the name.
fn refused_name(e: GatewayError) -> Status {
    match e {
        GatewayError::NotFound(_) => no_entry(),
        e => refused(e),
    }
}

/// The answer to a request under a lease, whose holder has to read the file again if somebody
/// changed it. The others were told to ask again.
fn told_the_holder(e: GatewayError, why: fn(GatewayError) -> Status) -> Status {
    match e {
        GatewayError::FileChanged => status((tonic::Code::Aborted, PosixErrno::Changed)),
        e => why(e),
    }
}

/// The handle of a node. Its tenant and namespace are the request's.
#[allow(clippy::result_large_err)]
fn handle(files: &Files, node: Option<&np::Node>) -> Result<FileHandle, Status> {
    let node = node.ok_or_else(invalid)?;
    if node.kind() == np::NodeKind::Root {
        return Ok(files.handles.root_handle());
    }
    let id = uuid::Uuid::from_slice(&node.id).map_err(|_| invalid())?;
    let id = CompositionId(id);
    let fh = match node.kind() {
        np::NodeKind::File => handle_of(&NodeKind::<()>::File, id),
        np::NodeKind::Directory => handle_of(&NodeKind::<()>::Directory, id),
        np::NodeKind::Symlink => handle_of(&NodeKind::Symlink(()), id),
        np::NodeKind::Root | np::NodeKind::Unspecified => return Err(invalid()),
    };
    files.handles.kind(&fh).map(|_| fh).ok_or_else(invalid)
}

/// The handle of a node that has content.
#[allow(clippy::result_large_err)]
pub(super) fn file(files: &Files, node: Option<&np::Node>) -> Result<FileHandle, Status> {
    let fh = handle(files, node)?;
    if files.handles.is_directory(&fh) {
        return Err(refused(GatewayError::IsADirectory));
    }
    if files.handles.is_symlink(&fh) {
        return Err(invalid());
    }
    Ok(fh)
}

fn node(files: &Files, fh: &FileHandle) -> Option<np::Node> {
    let (kind, id) = match files.handles.kind(fh)? {
        HandleKind::Root | HandleKind::PseudoRoot => (np::NodeKind::Root, None),
        HandleKind::File(id) => (np::NodeKind::File, Some(id)),
        HandleKind::Directory(id) => (np::NodeKind::Directory, Some(id)),
        HandleKind::Symlink(id) => (np::NodeKind::Symlink, Some(id)),
    };
    Some(np::Node {
        kind: kind.into(),
        id: id.map_or_else(Vec::new, |id| id.0.as_bytes().to_vec()),
    })
}

fn attr(files: &Files, fh: &FileHandle, attrs: &NfsAttrs) -> np::Attr {
    let to = |of_them: Option<bool>| match of_them {
        None => np::Belongs::Unspecified,
        Some(true) => np::Belongs::ToRequester,
        Some(false) => np::Belongs::ToAnother,
    };
    let (owner, group) = files.belongs(attrs);
    np::Attr {
        owner: to(owner).into(),
        group: to(group).into(),
        node: node(files, fh),
        size: attrs.size,
        mode: attrs.mode,
        uid: 0,
        gid: attrs.gid,
        mtime_nanos_since_epoch: u64::try_from(attrs.modified.as_nanos()).unwrap_or(u64::MAX),
        version: attrs.version,
    }
}

/// A name in the directory `parent`. If that is gone, it is the client's own
/// node that is stale.
async fn place(files: &Files, parent: Option<&np::Node>, name: &str) -> Result<Place, Status> {
    let dir = handle(files, parent)?;
    files.path_in(&dir, name).await.map_err(refused)
}

impl ServerImpl {
    /// Whose request it is, and what for.
    async fn asks_posix<'a>(
        &self,
        principal: &'a dyn RequestPrincipal,
        control: Option<&'a np::ControlFields>,
        operation: Operation,
    ) -> Result<Asking<'a>, Status> {
        let control = control.ok_or_else(invalid)?;
        self.asks(principal, control, operation).await
    }

    /// Let a request in: its tenant's namespace, the floor.
    async fn admit<'a>(
        &self,
        asking: &Asking<'a>,
        namespace: Option<&kiseki_proto::v1::NamespaceId>,
        change: bool,
    ) -> Result<Admitted<'a>, Status> {
        let Asking {
            principal, control, ..
        } = *asking;
        let (who, tenant) = (asking.who.clone(), asking.who.tenant());
        let ns = ns_from_proto(namespace)?;
        let mut unattributed = false;
        if change {
            let present = workflow_ref_bytes(&control.workflow_ref)?.is_some();
            unattributed = self
                .apply_workflow_ref_policy(principal, tenant, present)
                .await?;
        }
        let mut by = Admitted {
            files: self.files_of(who, ns).await?,
            control,
            tenant,
            unattributed,
        };
        if !asking.under.is_empty() {
            let proofs = super::leases::proofs(&by.files, ns, asking.under)?;
            let request = by.request();
            by.files = by.files.with_leases(&proofs, request);
        }
        Ok(by)
    }

    /// The file layer of a namespace that the requester's tenant owns, once this node
    /// has all that was acknowledged before (I-T1, I-V3).
    pub(super) async fn files_of(&self, who: Requester, ns: NamespaceId) -> Result<Files, Status> {
        self.files_after(who, ns, true).await
    }

    /// The same; without `strict` once it has what an object read must see (I-CS2).
    async fn files_after(
        &self,
        who: Requester,
        ns: NamespaceId,
        strict: bool,
    ) -> Result<Files, Status> {
        let floor = if strict {
            self.ops().posix_namespace(&who, ns).await
        } else {
            self.ops().object_namespace(&who, ns).await
        };
        // I-L7: what is held in clear ends with the keys.
        let known = self.files().known(who.tenant(), ns);
        if let Some(files) = known.filter(|_| floor.is_err()) {
            files.forget_shredded(&floor);
        }
        floor.map_err(refused)?;
        Ok(self.files().of(self.ops(), who, ns))
    }

    /// A change was made.
    fn done(&self, by: &Admitted<'_>) {
        self.count_unattributed(by.unattributed, by.tenant);
    }

    /// What a name in a directory leads to.
    pub async fn path_lookup(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::PathLookupRequest,
    ) -> Result<np::PathLookupResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Look)
            .await?;
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, false).await?;
            let found = if req.parent.is_some() {
                let at = place(&by.files, req.parent.as_ref(), &req.name).await?;
                by.files.at(&at).await
            } else {
                by.files.lookup_by_name(&req.name).await
            };
            let (fh, _) = found.map_err(refused_name)?.ok_or_else(no_entry)?;
            let now = by.files.getattr_written(&fh).await;
            let now = now.map_err(refused_name)?;
            let attr = Some(attr(&by.files, &fh, &now));
            Ok(np::PathLookupResponse { attr })
        });
        self.recorded(&asking, act).await
    }

    /// The attributes of a node, with all that was written to it here.
    pub async fn getattr(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::GetattrRequest,
    ) -> Result<np::GetattrResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Look)
            .await?;
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, false).await?;
            let fh = handle(&by.files, req.node.as_ref())?;
            let attr = Some(attr_now(&by.files, &fh).await?);
            Ok(np::GetattrResponse { attr })
        });
        self.recorded(&asking, act).await
    }

    /// Set the mode of something, or the size of a file, stored before the answer.
    pub async fn setattr(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::SetattrRequest,
    ) -> Result<np::SetattrResponse, Status> {
        self.setattr_as(principal, req, &[]).await
    }

    async fn setattr_as(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::SetattrRequest,
        under: &[np::LeaseProof],
    ) -> Result<np::SetattrResponse, Status> {
        // The rights are the greater change, if both are asked for.
        let operation = match &req.update {
            Some(update) if update.mode.is_some() => Operation::ChangeRights,
            _ => Operation::SetAttributes,
        };
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), operation)
            .await?
            .under(under);
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, true).await?;
            let update = req.update.unwrap_or_default();
            // The mode can take from who asks what the size needs.
            if let Some(size) = update.size {
                let fh = file(&by.files, req.node.as_ref())?;
                by.files
                    .set_size(&fh, size)
                    .await
                    .map_err(|e| told_the_holder(e, refused))?;
                self.done(&by);
            }
            let fh = handle(&by.files, req.node.as_ref())?;
            if let Some(mode) = update.mode {
                let new = NewRights::Mode(mode);
                let changed = by.files.change_rights(&fh, new, by.request_for(&mode));
                let changed = changed.await.map_err(|e| told_the_holder(e, refused))?;
                self.done(&by);
                if changed == RightsChange::MadeBefore {
                    return Ok(np::SetattrResponse { attr: None });
                }
            }
            let attr = match (update.size, update.mode) {
                (Some(size), None) => attr_resized(&by.files, &fh, size).await?,
                (None, None) => {
                    let set = by.files.setattr(&fh, None, None).await;
                    set.map_err(|e| told_the_holder(e, refused))?;
                    attr_after(&by.files, &fh).await?
                }
                _ => attr_after(&by.files, &fh).await?,
            };
            Ok(np::SetattrResponse { attr: Some(attr) })
        });
        self.recorded(&asking, act).await
    }

    /// The rights list of a node, for whoever may read it or change the list.
    pub async fn get_file_rights(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::GetFileRightsRequest,
    ) -> Result<np::GetFileRightsResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Look)
            .await?;
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, false).await?;
            let fh = handle(&by.files, req.node.as_ref())?;
            let told = by.files.list_of(&fh).await.map_err(refused)?;
            Ok(np::GetFileRightsResponse {
                list: Some(told_list(told.list)),
                change: told.change.map_or_else(String::new, |c| c.to_string()),
            })
        });
        self.recorded(&asking, act).await
    }

    /// Give a node another list, owner or group.
    pub async fn set_file_rights(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::SetFileRightsRequest,
    ) -> Result<np::SetFileRightsResponse, Status> {
        use np::set_file_rights_request::To;
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::ChangeRights)
            .await?;
        let act = Box::pin(async {
            let to = req.to.clone();
            let new = match req.to {
                Some(To::List(np::FileRightsList { list, replaces })) => NewRights::List {
                    list: asked_list(list, entry_fault)?,
                    seen: asked_replaces(&replaces)?,
                },
                Some(To::Owner(NamedByIssuer { issuer, name })) => NewRights::Owner(Identity {
                    issuer,
                    subject: name,
                    groups: Vec::new().into(),
                }),
                Some(To::Group(NamedByIssuer { issuer, name })) => {
                    NewRights::Group { issuer, name }
                }
                None => return Err(Status::invalid_argument("it does not say what to change")),
            };
            let by = self.admit(&asking, ns, true).await?;
            let fh = handle(&by.files, req.node.as_ref())?;
            let asked = by.request_for(&to);
            let changed = by.files.change_rights(&fh, new, asked);
            let changed = changed.await.map_err(refused)?;
            self.done(&by);
            let attr = match changed {
                RightsChange::Made => Some(attr_after(&by.files, &fh).await?),
                RightsChange::MadeBefore => None,
            };
            Ok(np::SetFileRightsResponse { attr })
        });
        self.recorded(&asking, act).await
    }

    /// The names in a directory after `after`, as many as fit.
    pub async fn read_dir(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::ReadDirRequest,
    ) -> Result<np::ReadDirResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::List)
            .await?;
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, false).await?;
            let dir = handle(&by.files, req.node.as_ref())?;
            let names = by.files.entries(&dir).await.map_err(refused)?;
            let from = names.partition_point(|(name, _)| *name <= req.after);
            // An empty `after` is before every name: none is empty.
            let rest = names.len() - from;
            let entries = names.into_iter().skip(from).take(NAMES_AT_ONCE);
            let entries = entries.map(|(name, fh)| np::ReadDirEntry {
                name,
                node: node(&by.files, &fh),
            });
            Ok(np::ReadDirResponse {
                entries: entries.collect(),
                more: rest > NAMES_AT_ONCE,
            })
        });
        self.recorded(&asking, act).await
    }

    /// Open a file by its name, or make it.
    pub async fn create(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::CreateRequest,
    ) -> Result<np::CreateResponse, Status> {
        self.create_as(principal, req, &[]).await
    }

    async fn create_as(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::CreateRequest,
        under: &[np::LeaseProof],
    ) -> Result<np::CreateResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Create)
            .await?
            .under(under);
        let act = Box::pin(async {
            let how = match req.mode() {
                np::CreateMode::Open => CreateHow::Unchecked { size: None },
                np::CreateMode::Truncate => CreateHow::Unchecked { size: Some(0) },
                np::CreateMode::Exclusive => {
                    let verifier = <[u8; 8]>::try_from(req.verifier.as_slice());
                    CreateHow::Exclusive(verifier.map_err(|_| invalid())?)
                }
                np::CreateMode::Unspecified => return Err(invalid()),
            };
            let by = self.admit(&asking, ns, true).await?;
            let at = place(&by.files, req.parent.as_ref(), &req.name).await?;
            let made = by.files.open_or_make(at.with_mode(req.permissions), how);
            let made = made.await;
            let (fh, new) = made.map_err(|e| told_the_holder(e, refused_name))?;
            self.done(&by);
            let attr = if let CreateHow::Unchecked { size: Some(size) } = how {
                attr_resized(&by.files, &fh, size).await?
            } else if new {
                attr_after(&by.files, &fh).await?
            } else {
                // They have not changed it.
                attr_now(&by.files, &fh).await?
            };
            Ok(np::CreateResponse { attr: Some(attr) })
        });
        self.recorded(&asking, act).await
    }

    /// Make a directory.
    pub async fn mkdir(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::MkdirRequest,
    ) -> Result<np::MkdirResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Create)
            .await?;
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, true).await?;
            let at = place(&by.files, req.parent.as_ref(), &req.name).await?;
            let at = at.with_mode(req.permissions);
            let made = by.files.make(at, NodeKind::Directory, by.request());
            let (fh, attrs) = made.await.map_err(refused_name)?;
            self.done(&by);
            let attr = Some(attr(&by.files, &fh, &attrs));
            Ok(np::MkdirResponse { attr })
        });
        self.recorded(&asking, act).await
    }

    /// Make a symlink.
    pub async fn symlink(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::SymlinkRequest,
    ) -> Result<np::SymlinkResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Create)
            .await?;
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, true).await?;
            let at = place(&by.files, req.parent.as_ref(), &req.name).await?;
            if req.target.is_empty() {
                return Err(no_entry());
            }
            let made = by
                .files
                .make(at, NodeKind::Symlink(req.target), by.request());
            let (fh, attrs) = made.await.map_err(refused_name)?;
            self.done(&by);
            let attr = Some(attr(&by.files, &fh, &attrs));
            Ok(np::SymlinkResponse { attr })
        });
        self.recorded(&asking, act).await
    }

    /// What whoever asks may do with it.
    pub async fn access(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::AccessRequest,
    ) -> Result<np::AccessResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Look)
            .await?;
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, false).await?;
            let fh = handle(&by.files, req.node.as_ref())?;
            let granted = by.files.access(&fh).await.map_err(refused)?;
            Ok(np::AccessResponse { granted })
        });
        self.recorded(&asking, act).await
    }

    /// Where a symlink leads.
    pub async fn readlink(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::ReadlinkRequest,
    ) -> Result<np::ReadlinkResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Look)
            .await?;
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, false).await?;
            let fh = handle(&by.files, req.node.as_ref())?;
            let target = by.files.readlink(&fh).await.map_err(refused)?;
            Ok(np::ReadlinkResponse { target })
        });
        self.recorded(&asking, act).await
    }

    /// Remove the name of a file or a symlink.
    pub async fn unlink(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::UnlinkRequest,
    ) -> Result<np::UnlinkResponse, Status> {
        self.unlink_as(principal, req, &[]).await
    }

    async fn unlink_as(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::UnlinkRequest,
        under: &[np::LeaseProof],
    ) -> Result<np::UnlinkResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Delete)
            .await?
            .under(under);
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, true).await?;
            let at = place(&by.files, req.parent.as_ref(), &req.name).await?;
            let removed = by.files.remove(at, Some(false), by.request()).await;
            removed.map_err(|e| told_the_holder(e, refused_name))?;
            self.done(&by);
            Ok(np::UnlinkResponse {})
        });
        self.recorded(&asking, act).await
    }

    /// Remove a directory with nothing in it.
    pub async fn rmdir(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::RmdirRequest,
    ) -> Result<np::RmdirResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Delete)
            .await?;
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, true).await?;
            let at = place(&by.files, req.parent.as_ref(), &req.name).await?;
            let removed = by.files.remove(at, Some(true), by.request()).await;
            removed.map_err(refused_name)?;
            self.done(&by);
            Ok(np::RmdirResponse {})
        });
        self.recorded(&asking, act).await
    }

    /// Give a file, a symlink or an empty directory another name.
    pub async fn rename_within_shard(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::RenameRequest,
    ) -> Result<np::RenameResponse, Status> {
        self.rename_within_shard_as(principal, req, &[]).await
    }

    async fn rename_within_shard_as(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::RenameRequest,
        under: &[np::LeaseProof],
    ) -> Result<np::RenameResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Rename)
            .await?
            .under(under);
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, true).await?;
            let from = place(&by.files, req.src_parent.as_ref(), &req.src_name).await?;
            let to = place(&by.files, req.dst_parent.as_ref(), &req.dst_name).await?;
            let renamed = by.files.rename(from, to, by.request()).await;
            renamed.map_err(|e| told_the_holder(e, refused_name))?;
            self.done(&by);
            Ok(np::RenameResponse {})
        });
        self.recorded(&asking, act).await
    }

    /// Read from a file. What was written to it here is stored first (I-V2).
    pub async fn read(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::ReadRequest,
    ) -> Result<np::ReadResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Read)
            .await?;
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, false).await?;
            let fh = file(&by.files, req.node.as_ref())?;
            let count = u32::try_from(req.length.min(MAX_READ)).unwrap_or(u32::MAX);
            let read = by.files.read_floor_met(&fh, req.offset, count).await;
            let read = read.map_err(refused)?;
            moved(read.data.len() as u64);
            Ok(np::ReadResponse {
                data: read.data,
                eof: read.eof,
            })
        });
        self.recorded(&asking, act).await
    }

    /// The same for a client that keeps what it reads (ADR-031 §12 K2). Without `strict` it only
    /// asks whether the file still has the version that it knows.
    pub async fn read_version(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::ReadVersionRequest,
    ) -> Result<np::ReadVersionResponse, Status> {
        let ns = req.namespace_id.as_ref();
        // Without content it is as `getattr`.
        let operation = if req.length == 0 {
            Operation::Look
        } else {
            Operation::Read
        };
        let asking = self
            .asks_posix(principal, req.control.as_ref(), operation)
            .await?;
        let act = Box::pin(async {
            let of = if req.strict {
                let by = self.admit(&asking, ns, false).await?;
                let fh = file(&by.files, req.node.as_ref())?;
                let count = u32::try_from(req.length.min(MAX_OF_VERSION)).unwrap_or(u32::MAX);
                let read = by.files.read_version(&fh, (req.offset, count), req.version);
                read.await.map_err(refused)?
            } else if req.length == 0 {
                let files = self.files_after(asking.who.clone(), ns_from_proto(ns)?, false);
                let files = files.await?;
                let fh = file(&files, req.node.as_ref())?;
                let (version, size) = files.version_now(&fh).await.map_err(refused)?;
                OfVersion {
                    version,
                    size,
                    data: Vec::new(),
                }
            } else {
                // Content that may be old would be kept as what the file has.
                return Err(invalid());
            };
            moved(of.data.len() as u64);
            let (tenant, ns) = (asking.who.tenant(), ns_from_proto(ns)?);
            // After the read: it is as new as what was read.
            let may_keep = self.may_keep(tenant, ns).await;
            Ok(np::ReadVersionResponse {
                version: of.version,
                size: of.size,
                sha256: sha256(&of.data),
                data: of.data,
                may_keep: may_keep.into(),
            })
        });
        self.recorded(&asking, act).await
    }

    /// Write bytes into a file.
    pub async fn write(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::WriteRequest,
    ) -> Result<np::WriteResponse, Status> {
        self.write_as(principal, req, &[]).await
    }

    async fn write_as(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::WriteRequest,
        under: &[np::LeaseProof],
    ) -> Result<np::WriteResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Write)
            .await?
            .under(under);
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, true).await?;
            moved(req.data.len() as u64);
            super::stream_cap::fits_one_stream(req.data.len())?;
            let fh = file(&by.files, req.node.as_ref())?;
            // Before the write: if it is lost after this, the client sees another.
            let verifier = by.files.write_verifier().to_vec();
            let stable = if req.stable { 2 } else { 0 };
            let written = by.files.write_at(&fh, req.offset, &req.data, stable).await;
            written.map_err(|e| told_the_holder(e, refused))?;
            self.done(&by);
            Ok(np::WriteResponse { verifier })
        });
        self.recorded(&asking, act).await
    }

    /// Store what was written to a file, on disk.
    pub async fn fsync(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::FsyncRequest,
    ) -> Result<np::FsyncResponse, Status> {
        self.fsync_as(principal, req, &[]).await
    }

    async fn fsync_as(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::FsyncRequest,
        under: &[np::LeaseProof],
    ) -> Result<np::FsyncResponse, Status> {
        let ns = req.namespace_id.as_ref();
        let asking = self
            .asks_posix(principal, req.control.as_ref(), Operation::Write)
            .await?
            .under(under);
        let act = Box::pin(async {
            let by = self.admit(&asking, ns, false).await?;
            let fh = file(&by.files, req.node.as_ref())?;
            by.files
                .commit_writes(&fh)
                .await
                .map_err(|e| told_the_holder(e, refused))?;
            let verifier = by.files.write_verifier().to_vec();
            Ok(np::FsyncResponse { verifier })
        });
        self.recorded(&asking, act).await
    }
}

impl ServerImpl {
    /// Native `UnderLease`: one of the verbs above, done only while each lease is that of its
    /// file (`I-NG12`).
    ///
    /// # Errors
    /// As the verb. `Aborted`: a lease is not that of its file, or somebody else changed the
    /// file. `InvalidArgument`: nobody could judge a lease for this request.
    pub async fn under_lease(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::UnderLeaseRequest,
    ) -> Result<np::UnderLeaseResponse, Status> {
        use np::under_lease_request::Request as Q;
        use np::under_lease_response::Response as A;
        let under = &req.proofs[..];
        let request = req.request.ok_or_else(invalid)?;
        let (control, operation, judged) = what_of(&request, under);
        if !judged {
            let asking = self.asks_posix(principal, control, operation).await?;
            let act = Box::pin(async { Err(invalid()) });
            return self.recorded(&asking.under(under), act).await;
        }
        let response = match request {
            Q::Write(req) => A::Write(self.write_as(principal, req, under).await?),
            Q::Fsync(req) => A::Fsync(self.fsync_as(principal, req, under).await?),
            Q::Setattr(req) => A::Setattr(self.setattr_as(principal, req, under).await?),
            Q::Create(req) => A::Create(self.create_as(principal, req, under).await?),
            Q::Unlink(req) => A::Unlink(self.unlink_as(principal, req, under).await?),
            Q::Rename(req) => A::Rename(self.rename_within_shard_as(principal, req, under).await?),
        };
        let response = Some(response);
        Ok(np::UnderLeaseResponse { response })
    }
}

/// Who asks for what with a request under these leases, and whether they can be judged for it.
fn what_of<'a>(
    request: &'a np::under_lease_request::Request,
    under: &[np::LeaseProof],
) -> (Option<&'a np::ControlFields>, Operation, bool) {
    use np::under_lease_request::Request as Q;
    let of = |node: &Option<np::Node>| under.len() == 1 && under[0].node == *node;
    let (control, operation, judged) = match request {
        Q::Write(req) => (&req.control, Operation::Write, of(&req.node)),
        Q::Fsync(req) => (&req.control, Operation::Write, of(&req.node)),
        Q::Setattr(req) => {
            let update = req.update.unwrap_or_default();
            let of_size = update.size.is_some() && update.mode.is_none();
            let judged = of_size && of(&req.node);
            (&req.control, Operation::SetAttributes, judged)
        }
        Q::Create(req) => {
            // Any other makes a file, or changes none.
            let judged = req.mode() == np::CreateMode::Truncate && under.len() == 1;
            (&req.control, Operation::Create, judged)
        }
        Q::Unlink(req) => (&req.control, Operation::Delete, under.len() == 1),
        Q::Rename(req) => {
            let judged = matches!(under.len(), 1 | 2);
            (&req.control, Operation::Rename, judged)
        }
    };
    (control.as_ref(), operation, judged)
}

/// The attributes of `fh` for a request that has met the floor.
async fn attr_now(files: &Files, fh: &FileHandle) -> Result<np::Attr, Status> {
    let attrs = files.getattr_written(fh).await.map_err(refused)?;
    Ok(attr(files, fh, &attrs))
}

/// The same after a change.
async fn attr_after(files: &Files, fh: &FileHandle) -> Result<np::Attr, Status> {
    files.posix_read_floor().await.map_err(refused)?;
    let attrs = files.getattr_changed_written(fh).await.map_err(refused)?;
    Ok(attr(files, fh, &attrs))
}

/// The same after the size was set. "Ask again" is no answer to that: another
/// client may have written to the file by then, and the repetition would cut
/// that off.
async fn attr_resized(files: &Files, fh: &FileHandle, size: u64) -> Result<np::Attr, Status> {
    let refused = match attr_after(files, fh).await {
        Err(e) if e.code() == tonic::Code::Unavailable => e,
        now => return now,
    };
    tracing::info!(why = %refused.message(), "native: a file was resized; its attributes are not confirmed");
    let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    Ok(np::Attr {
        node: node(files, fh),
        size,
        mode: 0o644,
        uid: 0,
        gid: 0,
        mtime_nanos_since_epoch: u64::try_from(now.as_nanos()).unwrap_or(u64::MAX),
        // Of no version: the next answer has another one.
        version: uuid::Uuid::new_v4().as_u64_pair().0,
        ..np::Attr::default()
    })
}
