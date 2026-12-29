//! Leases on files (ADR-042 §9, `I-NG10`), as ADR-059 D6 has them: to get one, or to
//! keep it, whoever asks needs `write` on the file. It is the requester's, and to
//! anybody else a lease has no holder.

use kiseki_audit::audit_text;
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::Requester;
use kiseki_composition::node::NodeKind;
use kiseki_proto::native_contract::RequestPrincipal;
use kiseki_proto::v1::native as np;
use tonic::Status;

use super::lease_store::{AcquireOutcome, LeaseGrant, RenewOutcome};
use super::posix::{file, refused, Files};
use super::server::{now_ms, ns_from_proto, org_from_proto, validate_idempotency_key, ServerImpl};
use crate::nfs_ops::{handle_of, FileHandle, HandleKind};

/// ADR-042 §7.
const MAX_TTL_MS: u64 = 300_000;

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

fn grant(granted: &LeaseGrant) -> np::LeaseGrant {
    np::LeaseGrant {
        lease_id: granted.lease_id.to_vec(),
        fencing_token: granted.fencing_token,
        ttl_ms: granted.ttl_ms,
        expires_at_millis_since_epoch: granted.expires_at_millis_since_epoch,
    }
}

/// Whether whoever asks may have a write lease on the file now.
async fn may_have(files: &Files, fh: &FileHandle) -> Result<(), Status> {
    files.may_lock(fh, true).await.map_err(refused)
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

    /// Native `AcquireLease`: the file for whoever asks alone to write to, for a time. No
    /// write looks at leases yet, so it only keeps apart clients that ask for one.
    ///
    /// # Errors
    /// `PermissionDenied` or `NotFound` by the file's rights, as `Write` answers.
    /// `Unavailable` if the audit log or this node's floor cannot be reached.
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
        let ns = ns_from_proto(req.namespace_id.as_ref())?;
        let files = self.files_of(who.clone(), ns).await?;
        let fh = file(&files, req.node.as_ref())?;
        let Some(HandleKind::File(id)) = files.handles.kind(&fh) else {
            return Err(Status::invalid_argument("node has to be a file"));
        };
        may_have(&files, &fh).await?;

        let ttl_ms = req.requested_ttl_ms.min(MAX_TTL_MS);
        let (tenant, actor) = (who.tenant(), actor(principal, who.tenant()));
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
        let lease_id = uuid::Uuid::new_v4().into_bytes();
        let outcome = self
            .lease_store()
            .acquire(&who, (ns, id), ttl_ms, lease_id, now_ms());
        let (said, outcome) = match outcome {
            AcquireOutcome::Granted(granted) => (
                audit_text![
                    "AcquireLease granted: namespace ",
                    ns,
                    " object ",
                    id,
                    " lease ",
                    uuid::Uuid::from_bytes(granted.lease_id),
                    " fencing ",
                    granted.fencing_token,
                    " ttl ",
                    granted.ttl_ms,
                    " ms"
                ],
                Outcome::Grant(grant(&granted)),
            ),
            AcquireOutcome::Held { ttl_remaining_ms } => (
                audit_text![
                    "AcquireLease refused: object ",
                    id,
                    " held, ",
                    ttl_remaining_ms,
                    " ms remaining"
                ],
                Outcome::Held(np::LeaseHeld { ttl_remaining_ms }),
            ),
            AcquireOutcome::Draining {
                quiesce_window_remaining_ms,
            } => (
                audit_text!["AcquireLease refused: object ", id, " node draining"],
                Outcome::Draining(np::NodeDraining {
                    quiesce_window_remaining_ms,
                }),
            ),
        };
        self.audit_lease_outcome(tenant, &actor, said).await;
        Ok(np::AcquireLeaseResponse {
            outcome: Some(outcome),
        })
    }

    /// Native `RenewLease`: some more time for a lease that the requester holds, if they
    /// could still get it.
    ///
    /// # Errors
    /// `NotFound`: they hold no such lease. Else as [`Self::acquire_lease`].
    pub async fn renew_lease(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::RenewLeaseRequest,
    ) -> Result<np::RenewLeaseResponse, Status> {
        use np::renew_lease_response::Outcome;
        let who = self.holder(principal, req.control.as_ref()).await?;
        let lease = lease_id(&req.lease_id)?;
        let on: (NamespaceId, CompositionId) =
            self.lease_store().held(lease, &who).ok_or_else(no_lease)?;
        let files = self.files_of(who.clone(), on.0).await?;
        may_have(&files, &handle_of(&NodeKind::<()>::File, on.1)).await?;
        let ttl_ms = req.ttl_ms.min(MAX_TTL_MS);
        let outcome = match self.lease_store().renew(lease, &who, ttl_ms, now_ms()) {
            RenewOutcome::Renewed(granted) => Outcome::Grant(grant(&granted)),
            RenewOutcome::Expired {
                current_fencing_token,
            } => Outcome::Expired(np::LeaseExpired {
                current_fencing_token,
            }),
            RenewOutcome::NotFound => return Err(no_lease()),
        };
        Ok(np::RenewLeaseResponse {
            outcome: Some(outcome),
        })
    }

    /// Native `ReleaseLease`: the requester gives back a lease that they hold. It needs
    /// no right: it takes nothing from anybody.
    ///
    /// # Errors
    /// `NotFound`: they hold no such lease. `Unavailable` if the audit log cannot be
    /// reached.
    pub async fn release_lease(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::ReleaseLeaseRequest,
    ) -> Result<np::ReleaseLeaseResponse, Status> {
        let who = self.holder(principal, req.control.as_ref()).await?;
        let id = lease_id(&req.lease_id)?;
        let lease = uuid::Uuid::from_bytes(id);
        let (tenant, actor) = (who.tenant(), actor(principal, who.tenant()));
        let asked = audit_text!["ReleaseLease requested: lease ", lease];
        self.audit_lease(tenant, &actor, asked).await?;
        let released = self.lease_store().release(id, &who);
        let said = if released {
            audit_text!["ReleaseLease released: lease ", lease]
        } else {
            audit_text!["ReleaseLease refused: lease ", lease, " not found"]
        };
        self.audit_lease_outcome(tenant, &actor, said).await;
        released
            .then_some(np::ReleaseLeaseResponse {})
            .ok_or_else(no_lease)
    }
}

#[allow(clippy::result_large_err)]
fn lease_id(sent: &[u8]) -> Result<[u8; 16], Status> {
    let id = <[u8; 16]>::try_from(sent);
    id.map_err(|_| Status::invalid_argument("lease_id must be 16 bytes"))
}
