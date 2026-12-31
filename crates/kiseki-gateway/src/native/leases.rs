//! Leases on files (ADR-042 §9.1, `I-NG10`), as ADR-059 D6 has them: to get one, or to
//! keep it, whoever asks needs `write` on the file. It is the requester's, and to
//! anybody else a lease has no holder. The shard that has the file keeps it.

use kiseki_audit::audit_text;
use kiseki_audit::operations::Operation;
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::Requester;
use kiseki_log::leases::{LeaseAnswer, LeaseProof, LeasedFile, MAX_TTL_MS};
use kiseki_log::raft_shard_store::LeaseSaid;
use kiseki_proto::native_contract::posix_errno::PosixErrno;
use kiseki_proto::native_contract::RequestPrincipal;
use kiseki_proto::v1::native as np;
use tonic::Status;

use super::posix::{file, refused, Files};
use super::server::{now_ms, ns_from_proto, org_from_proto, validate_idempotency_key, ServerImpl};
use crate::error::GatewayError;
use crate::nfs_ops::{FileHandle, HandleKind};
use crate::ops::LeaseWish;

/// Whom a record names: the certificate, or the tenant where there is none.
fn actor(principal: &dyn RequestPrincipal, tenant: OrgId) -> String {
    match principal.cert_san_canonical() {
        "" => tenant.0.to_string(),
        san => san.to_owned(),
    }
}

/// The answer for a lease that is not there, which somebody else's is, too.
fn no_lease() -> Status {
    Status::not_found("lease_id not found")
}

/// How long a lease may be that was asked for with `ms`. 0: the request does not say.
fn ttl(ms: u64) -> u64 {
    match ms {
        0 => 30_000,
        ms => ms.min(MAX_TTL_MS),
    }
}

fn no_room() -> Status {
    Status::resource_exhausted("there are too many leases")
}

/// `asked_at`: before the shard counted from.
fn grant(lease: uuid::Uuid, token: u64, ttl_ms: u64, asked_at: u64) -> np::LeaseGrant {
    np::LeaseGrant {
        lease_id: lease.as_bytes().to_vec(),
        fencing_token: token,
        ttl_ms,
        expires_at_millis_since_epoch: asked_at.saturating_add(ttl_ms),
    }
}

/// An answer that does not fit what was asked.
#[allow(clippy::needless_pass_by_value)] // As it is used.
fn unexpected(answer: LeaseSaid) -> Status {
    tracing::error!(?answer, "native: a shard's answer about a lease");
    Status::internal("the shard's answer does not fit")
}

/// The file that a request about a lease names.
struct Asked {
    who: Requester,
    files: Files,
    fh: FileHandle,
    ns: NamespaceId,
    id: CompositionId,
}

impl Asked {
    fn file(&self) -> LeasedFile {
        LeasedFile::new(self.ns, self.id.0)
    }

    /// Whether whoever asks may have a write lease on it now.
    async fn may_have(&self) -> Result<(), Status> {
        let may = self.files.may_lock(&self.fh, true).await;
        may.map_err(refused)
    }
}

impl ServerImpl {
    /// Who asks for what, once the control fields are checked.
    async fn holder(
        &self,
        principal: &dyn RequestPrincipal,
        control: Option<&np::ControlFields>,
    ) -> Result<Requester, Status> {
        let control = control.ok_or_else(|| Status::invalid_argument("control required"))?;
        validate_idempotency_key(&control.idempotency_key)?;
        let tenant = org_from_proto(control.tenant_id.as_ref())?;
        self.requester(principal, tenant).await
    }

    async fn leased(
        &self,
        who: Requester,
        ns: Option<&kiseki_proto::v1::NamespaceId>,
        node: Option<&np::Node>,
    ) -> Result<Asked, Status> {
        let ns = ns_from_proto(ns)?;
        let files = self.files_of(who.clone(), ns).await?;
        let fh = file(&files, node)?;
        let Some(HandleKind::File(id)) = files.handles.kind(&fh) else {
            return Err(Status::invalid_argument("node has to be a file"));
        };
        Ok(Asked {
            who,
            files,
            fh,
            ns,
            id,
        })
    }

    async fn change_lease(
        &self,
        on: &Asked,
        lease: uuid::Uuid,
        wish: LeaseWish,
    ) -> Result<LeaseSaid, GatewayError> {
        let ops = self.ops();
        ops.change_lease(&on.who, on.file(), lease, wish).await
    }

    /// Native `AcquireLease`: the file for whoever asks alone to write to, for a time, among
    /// all who ask for a lease.
    ///
    /// # Errors
    /// `PermissionDenied` or `NotFound` by the file's rights, as `Write` answers.
    /// `Unavailable` if the audit log, this node's floor or the file's shard cannot be reached.
    /// `ResourceExhausted`: there are too many.
    pub async fn acquire_lease(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::AcquireLeaseRequest,
    ) -> Result<np::AcquireLeaseResponse, Status> {
        use np::acquire_lease_response::Outcome;
        let who = self.holder(principal, req.control.as_ref()).await?;
        if req.mode() != np::LeaseMode::Write {
            return Err(Status::invalid_argument("mode has to be WRITE"));
        }
        // I-T2: a lease is a change of the shard and two records. To renew one, or to give it back,
        // does not count, or it would run out while its holder waits.
        if let Some(edge) = &self.recording {
            if !edge.lets_in(who.tenant(), Operation::Create).await {
                return Err(Status::unavailable(PosixErrno::TooMany.as_str()));
            }
        }
        let on = self.leased(who, req.namespace_id.as_ref(), req.node.as_ref());
        let on = on.await?;
        on.may_have().await?;

        let (ns, id) = (on.ns, on.id);
        let ttl_ms = ttl(req.requested_ttl_ms);
        let (tenant, actor) = (on.who.tenant(), actor(principal, on.who.tenant()));
        let asked = audit_text![
            "AcquireLease requested: namespace ",
            ns,
            " object ",
            id,
            " ttl ",
            ttl_ms,
            " ms"
        ];
        self.audit_lease(tenant, &actor, asked).await?;
        let (lease, asked_at) = (uuid::Uuid::new_v4(), now_ms());
        let answer = self.change_lease(&on, lease, LeaseWish::Take(ttl_ms)).await;
        let (said, outcome) = match answer {
            Ok(LeaseSaid::Is(LeaseAnswer::Holds { token, ttl_ms })) => (
                audit_text![
                    "AcquireLease granted: namespace ",
                    ns,
                    " object ",
                    id,
                    " lease ",
                    lease,
                    " fencing ",
                    token,
                    " ttl ",
                    ttl_ms,
                    " ms"
                ],
                Ok(Outcome::Grant(grant(lease, token, ttl_ms, asked_at))),
            ),
            Ok(LeaseSaid::Is(LeaseAnswer::Held { remaining_ms })) => (
                audit_text![
                    "AcquireLease refused: object ",
                    id,
                    " held, ",
                    remaining_ms,
                    " ms remaining"
                ],
                Ok(Outcome::Held(np::LeaseHeld {
                    ttl_remaining_ms: remaining_ms,
                })),
            ),
            Ok(LeaseSaid::Is(LeaseAnswer::NoRoom)) => (
                audit_text!["AcquireLease refused: object ", id, " no room"],
                Err(no_room()),
            ),
            Ok(LeaseSaid::Draining { remaining_ms }) => (
                audit_text!["AcquireLease refused: object ", id, " node draining"],
                Ok(Outcome::Draining(np::NodeDraining {
                    quiesce_window_remaining_ms: remaining_ms,
                })),
            ),
            Ok(other) => return Err(unexpected(other)),
            Err(e) => (
                // The shard may have given it, and then it is over after its time.
                audit_text![
                    "AcquireLease without an answer: object ",
                    id,
                    " lease ",
                    lease
                ],
                Err(refused(e)),
            ),
        };
        self.audit_lease_outcome(tenant, &actor, said).await;
        let outcome = Some(outcome?);
        Ok(np::AcquireLeaseResponse { outcome })
    }

    /// Native `RenewFileLease`: some more time for a lease that the requester holds, if they
    /// could still get it. The token stays.
    ///
    /// # Errors
    /// `NotFound`: they hold no such lease. Else as [`Self::acquire_lease`].
    pub async fn renew_file_lease(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::RenewFileLeaseRequest,
    ) -> Result<np::RenewLeaseResponse, Status> {
        use np::renew_lease_response::Outcome;
        let who = self.holder(principal, req.control.as_ref()).await?;
        let lease = lease_id(&req.lease_id)?;
        let on = self.leased(who, req.namespace_id.as_ref(), req.node.as_ref());
        let on = on.await?;
        on.may_have().await?;
        let (wish, asked_at) = (LeaseWish::Renew(ttl(req.ttl_ms)), now_ms());
        let answer = self.change_lease(&on, lease, wish).await;
        let outcome = match answer.map_err(refused)? {
            LeaseSaid::Is(LeaseAnswer::Holds { token, ttl_ms }) => {
                self.count_renewed_lease(on.who.tenant(), on.ns);
                Outcome::Grant(grant(lease, token, ttl_ms, asked_at))
            }
            LeaseSaid::Is(LeaseAnswer::Over { token }) => Outcome::Expired(np::LeaseExpired {
                current_fencing_token: token,
            }),
            LeaseSaid::Is(LeaseAnswer::NoSuch) => return Err(no_lease()),
            other => return Err(unexpected(other)),
        };
        let outcome = Some(outcome);
        Ok(np::RenewLeaseResponse { outcome })
    }

    /// Native `ReleaseFileLease`: the requester gives back a lease that they hold. It needs
    /// no right: it takes nothing from anybody.
    ///
    /// # Errors
    /// `NotFound`: they hold no such lease. `Unavailable` if the audit log or the file's shard
    /// cannot be reached.
    pub async fn release_file_lease(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::ReleaseFileLeaseRequest,
    ) -> Result<np::ReleaseLeaseResponse, Status> {
        let who = self.holder(principal, req.control.as_ref()).await?;
        let lease = lease_id(&req.lease_id)?;
        let on = self.leased(who, req.namespace_id.as_ref(), req.node.as_ref());
        let on = on.await?;
        let (tenant, actor) = (on.who.tenant(), actor(principal, on.who.tenant()));
        let asked = audit_text!["ReleaseLease requested: lease ", lease];
        self.audit_lease(tenant, &actor, asked).await?;
        let answer = self.change_lease(&on, lease, LeaseWish::Release).await;
        let (said, answer) = match answer {
            Ok(LeaseSaid::Is(LeaseAnswer::Released)) => (
                audit_text!["ReleaseLease released: lease ", lease],
                Ok(np::ReleaseLeaseResponse {}),
            ),
            // To whoever cannot see the file it is no more there than somebody else's lease.
            Ok(LeaseSaid::Is(LeaseAnswer::NoSuch)) | Err(GatewayError::NotFound(_)) => (
                audit_text!["ReleaseLease refused: lease ", lease, " not found"],
                Err(no_lease()),
            ),
            Ok(other) => return Err(unexpected(other)),
            Err(e) => (
                audit_text!["ReleaseLease without an answer: lease ", lease],
                Err(refused(e)),
            ),
        };
        self.audit_lease_outcome(tenant, &actor, said).await;
        answer
    }

    /// Native `RenewLease` and `ReleaseLease` of before: the request does not say which file,
    /// so nobody knows which shard to ask.
    #[must_use]
    pub fn lease_without_a_file(&self) -> Status {
        Status::unimplemented("name the file: RenewFileLease, ReleaseFileLease")
    }
}

#[allow(clippy::result_large_err)]
fn lease_id(sent: &[u8]) -> Result<uuid::Uuid, Status> {
    let id = uuid::Uuid::from_slice(sent);
    id.map_err(|_| Status::invalid_argument("lease_id must be 16 bytes"))
}

/// What a request says of its leases. The namespace is the request's.
#[allow(clippy::result_large_err)]
pub(super) fn proofs(
    files: &Files,
    ns: NamespaceId,
    sent: &[np::LeaseProof],
) -> Result<Vec<LeaseProof>, Status> {
    let mut proofs: Vec<LeaseProof> = Vec::with_capacity(sent.len());
    for one in sent {
        let Some(HandleKind::File(id)) = files.handles.kind(&file(files, one.node.as_ref())?)
        else {
            return Err(Status::invalid_argument("node has to be a file"));
        };
        let file = LeasedFile::new(ns, id.0);
        if one.fencing_token == 0 || proofs.iter().any(|p| p.file == file) {
            return Err(Status::invalid_argument(
                "a token is from 1 on, one for a file",
            ));
        }
        proofs.push(LeaseProof {
            file,
            id: lease_id(&one.lease_id)?,
            token: one.fencing_token,
        });
    }
    Ok(proofs)
}
