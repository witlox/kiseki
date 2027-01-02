//! gRPC service implementation for the Key Manager.
//!
//! Wraps a `dyn KeyManagerOps` behind the tonic-generated
//! `KeyManagerService` trait. Maps domain errors to `tonic::Status`.

use std::sync::Arc;

use kiseki_audit::{audit_text, AuditText, Principal, Typed};
use kiseki_common::tenancy::KeyEpoch as DomainKeyEpoch;
use kiseki_proto::v1::key_manager_service_server::KeyManagerService;
use kiseki_proto::v1::{
    CancelRetirementRequest, CancelRetirementResponse, CurrentEpochRequest, CurrentEpochResponse,
    DestroySystemKeysRequest, DestroySystemKeysResponse, FetchMasterKeyRequest,
    FetchMasterKeyResponse, KeyManagerHealthRequest, KeyManagerHealthResponse,
    ReportRetirementRequest, ReportRetirementResponse, RetireSystemKeysRequest,
    RetireSystemKeysResponse, RotateSystemKeyRequest, RotateSystemKeyResponse,
};
use kiseki_transport::roles::{ROLE_FABRIC, ROLE_KEYSERVER};
use tonic::{Request, Response, Status};

use crate::destruction::{self, Askers, Storage};
use crate::epoch::KeyManagerOps;
use crate::error::KeyManagerError;
use crate::key_audit::{audited, InFlight, KeyAction, KeyAudit, KeyEventKind};
use crate::retirement::{Quiet, Retirement, DEFAULT_RETIRED_KEEP};

/// What a member that does not lead the key group says to an operator's
/// call. It has attempted nothing, so the caller may ask the next one.
pub const NOT_LEADER: &str = "not the key group's leader";

pub(crate) fn not_leader() -> Status {
    Status::unavailable(NOT_LEADER)
}

/// gRPC handler wrapping a `KeyManagerOps` implementation.
///
/// `T: ?Sized` so callers can pass `Arc<dyn KeyManagerOps>` (the
/// runtime swaps between an `InstrumentedKeyManager` wrapper and
/// the bare `PersistentKeyStore` based on `KISEKI_OBSERVABILITY`).
pub struct KeyManagerGrpc<T: KeyManagerOps + ?Sized> {
    ops: Arc<T>,
    /// Where rotations are recorded (I-A7). `None` on a storage node,
    /// which never rotates.
    audit: Option<Arc<dyn KeyAudit>>,
    /// `true` only in `kiseki-keyserver` (ADR-007 amendment, GH #109):
    /// `FetchMasterKey` returns the key to storage-node (`fabric`)
    /// certificates, `RotateSystemKey` is a cluster admin's, and the other
    /// RPCs require a cluster role. `false` everywhere else (the storage
    /// server's own UI-facing instance): no key material leaves.
    delivering: bool,
    /// D26c-ii: the key group's profile, reported in `CurrentEpoch`.
    /// Empty when not set.
    profile: String,
    /// How long nobody may have anything under a retired epoch.
    retired_keep: std::time::Duration,
    /// One rotation at a time, whoever asks.
    rotating: InFlight,
    /// Who may still need a key that is to be destroyed.
    storage: Arc<dyn Storage>,
    askers: Arc<Askers>,
}

impl<T: KeyManagerOps + ?Sized> KeyManagerGrpc<T> {
    /// A handler that never returns key material.
    #[must_use]
    pub fn new(ops: Arc<T>) -> Self {
        Self {
            ops,
            audit: None,
            delivering: false,
            profile: String::new(),
            retired_keep: DEFAULT_RETIRED_KEEP,
            rotating: InFlight::default(),
            storage: destruction::nodes_of(None),
            askers: Arc::new(Askers::new(destruction::KNOWS_AFTER)),
        }
    }

    /// The keyserver's handler: delivers master keys to storage nodes
    /// over the mTLS connection it is served on. Must only be served
    /// with TLS that requires a client certificate; a request with no
    /// peer certificate is refused. Every rotation is recorded in `audit`
    /// first (I-A7).
    #[must_use]
    pub fn delivering(ops: Arc<T>, audit: Arc<dyn KeyAudit>) -> Self {
        Self {
            ops,
            audit: Some(audit),
            delivering: true,
            profile: String::new(),
            retired_keep: DEFAULT_RETIRED_KEEP,
            rotating: InFlight::default(),
            storage: destruction::nodes_of(None),
            askers: Arc::new(Askers::new(destruction::KNOWS_AFTER)),
        }
    }

    /// Report `profile` as the key group's deployment profile (D26c-ii).
    /// The keyserver passes its own, which it has agreed with the group.
    #[must_use]
    pub fn with_profile(mut self, profile: &str) -> Self {
        profile.clone_into(&mut self.profile);
        self
    }

    /// A retired epoch is through once nobody had anything under it for `keep`.
    #[must_use]
    pub const fn with_retired_keep(mut self, keep: std::time::Duration) -> Self {
        self.retired_keep = keep;
        self
    }

    /// The storage nodes that are asked before keys are destroyed, and who has asked for keys.
    #[must_use]
    pub fn with_storage(mut self, storage: Arc<dyn Storage>, askers: Askers) -> Self {
        (self.storage, self.askers) = (storage, Arc::new(askers));
        self
    }

    /// Whoever asks this member may need a key. Also if it does not lead: each node asks all.
    fn note_asker<R>(&self, request: &Request<R>) {
        let certs = request.peer_certs();
        if let Some(leaf) = certs.as_ref().and_then(|certs| certs.first()) {
            self.askers.note(leaf.as_ref());
        }
    }

    /// In delivering mode, require the caller's certificate to carry one
    /// of `roles`; otherwise allow.
    fn require_role<R>(&self, request: &Request<R>, roles: &[&str]) -> Result<(), Status> {
        if !self.delivering {
            return Ok(());
        }
        let certs = request
            .peer_certs()
            .ok_or_else(|| Status::unauthenticated("a client certificate is required"))?;
        let leaf = certs
            .first()
            .ok_or_else(|| Status::unauthenticated("a client certificate is required"))?;
        if roles
            .iter()
            .any(|r| kiseki_transport::roles::cluster_role_id(leaf.as_ref(), r).is_some())
        {
            Ok(())
        } else {
            Err(Status::permission_denied(format!(
                "this call requires a {} certificate",
                roles.join(" or ")
            )))
        }
    }
}

impl<T: KeyManagerOps + ?Sized + 'static> KeyManagerGrpc<T> {
    fn only_the_keyserver(&self, call: &str) -> Result<Arc<dyn KeyAudit>, Status> {
        self.audit.clone().ok_or_else(|| {
            Status::failed_precondition(format!(
                "{call}: only the keyserver changes the system key"
            ))
        })
    }

    /// One change of the system key at a time.
    fn of_the_system_key(&self, admin: &str, what: AuditText) -> Result<KeyAction, Status> {
        let slot = self
            .rotating
            .enter("rotation".into())
            .map_err(|_| to_status(&KeyManagerError::RotationInProgress))?;
        Ok(KeyAction {
            kind: KeyEventKind::Rotation,
            tenant: None,
            actor: audit_text![Principal(admin)],
            what,
            slot: Some(slot),
        })
    }

    /// Ask that nothing needs the epochs any more, recorded first (I-A7).
    async fn retire_recorded(
        &self,
        audit: Arc<dyn KeyAudit>,
        wanted: Retirement,
    ) -> Result<(), Status> {
        if !self.ops.leads().await {
            return Err(not_leader());
        }
        let what = audit_text![
            "retire the system key's epochs up to ",
            wanted.up_to,
            " (",
            Typed(&wanted.reason),
            "): retirement ",
            wanted.id
        ];
        let action = self.of_the_system_key(&wanted.by, what)?;
        let ops = self.ops.clone();
        let retire = move || async move { ops.retire(wanted).await.map_err(|e| to_status(&e)) };
        audited(audit, action, retire, |()| audit_text!["applied"]).await
    }

    /// Whether the keys of the retirement `id` may be destroyed now. Gives since when nobody has
    /// anything under them, which is what was judged.
    async fn may_destroy(
        ops: &T,
        storage: &dyn Storage,
        askers: &Askers,
        keep: std::time::Duration,
        id: uuid::Uuid,
    ) -> Result<u64, Status> {
        // Done already: it is only to be said again.
        if ops.destroyed().await == Some(id) {
            return Ok(0);
        }
        let refused = |why| Err(to_status(&KeyManagerError::RetirementRefused(why)));
        let goes_on = ops.retirement().await.is_some_and(|r| r.id == id);
        let keep_ms = u64::try_from(keep.as_millis()).unwrap_or(u64::MAX);
        let now = crate::tenant_grpc::now_ms();
        let quiet = ops.quiet().await;
        if goes_on && !quiet.is_some_and(|quiet| quiet.is_through(keep_ms, now)) {
            return refused(format!(
                "retirement {id} is not through: see `kiseki-admin keys status`"
            ));
        }
        let nobody = destruction::check(storage, askers, id, !goes_on).await;
        let since_ms = quiet.map_or(0, |quiet| quiet.since_ms);
        nobody.map(|()| since_ms).or_else(refused)
    }

    /// Destroy the keys of a retirement, recorded first (I-A7). Who needs them is asked before
    /// that, so that what is hopeless is refused at once, and again after it.
    async fn destroy_recorded(
        &self,
        audit: Arc<dyn KeyAudit>,
        id: uuid::Uuid,
        by: &str,
        reason: &str,
    ) -> Result<u64, Status> {
        if !self.ops.leads().await {
            return Err(not_leader());
        }
        let (ops, storage) = (self.ops.clone(), self.storage.clone());
        let (askers, keep) = (self.askers.clone(), self.retired_keep);
        Self::may_destroy(&ops, &*storage, &askers, keep, id).await?;
        let what = audit_text![
            "destroy the system key's epochs of the retirement ",
            id,
            " (",
            Typed(reason),
            ")"
        ];
        let mut action = self.of_the_system_key(by, what)?;
        action.kind = KeyEventKind::Destruction;
        let destroy = move || async move {
            let since_ms = Self::may_destroy(&ops, &*storage, &askers, keep, id).await?;
            let destroyed = ops.destroy_epochs(id, since_ms).await;
            destroyed.map_err(|e| to_status(&e))
        };
        audited(audit, action, destroy, |up_to| {
            audit_text!["applied, up to epoch ", *up_to]
        })
        .await
    }

    async fn cancel_recorded(
        &self,
        audit: Arc<dyn KeyAudit>,
        id: uuid::Uuid,
        by: &str,
        reason: &str,
    ) -> Result<(), Status> {
        if !self.ops.leads().await {
            return Err(not_leader());
        }
        let what = audit_text![
            "cancel the retirement ",
            id,
            " of the system key's epochs (",
            Typed(reason),
            ")"
        ];
        let action = self.of_the_system_key(by, what)?;
        let ops = self.ops.clone();
        let cancel =
            move || async move { ops.cancel_retirement(id).await.map_err(|e| to_status(&e)) };
        audited(audit, action, cancel, |()| audit_text!["applied"]).await
    }

    /// Rotate, recorded first (I-A7). A follower's write would be refused:
    /// nothing is attempted, so nothing is recorded.
    async fn rotate_recorded(
        &self,
        audit: Arc<dyn KeyAudit>,
        admin: &str,
        reason: &str,
    ) -> Result<DomainKeyEpoch, Status> {
        if !self.ops.leads().await {
            return Err(not_leader());
        }
        let what = audit_text!["rotate the system key (", Typed(reason), ")"];
        let action = self.of_the_system_key(admin, what)?;
        let ops = self.ops.clone();
        let rotate = move || async move { ops.rotate().await.map_err(|e| to_status(&e)) };
        audited(audit, action, rotate, |e| {
            audit_text!["applied, epoch ", e.0]
        })
        .await
    }
}

/// A person changes the system key, not a machine (D26a, ADR-007 amendment
/// 2026-12-26): no cluster role is enough. And says why.
fn person_with_a_reason<R>(
    request: &Request<R>,
    what: &str,
    reason: &str,
) -> Result<String, Status> {
    let admin = request
        .peer_certs()
        .and_then(|c| kiseki_transport::roles::admin_person(c.first()?.as_ref()))
        .ok_or_else(|| {
            Status::permission_denied(format!(
                "{what} needs a cluster admin's own certificate (OU=admin, a name, and no SPIFFE \
                 URI)"
            ))
        })?;
    if reason.trim().is_empty() {
        return Err(Status::invalid_argument(format!("{what} needs a reason")));
    }
    Ok(admin)
}

fn to_status(e: &KeyManagerError) -> Status {
    match e {
        KeyManagerError::EpochNotFound(_)
        | KeyManagerError::EpochDestroyed(_)
        | KeyManagerError::TenantNotFound => Status::not_found(e.to_string()),
        KeyManagerError::KeyGenerationFailed => Status::internal(e.to_string()),
        KeyManagerError::Unavailable | KeyManagerError::OwnKeyAwaited => {
            Status::unavailable(e.to_string())
        }
        KeyManagerError::RotationInProgress => Status::already_exists(e.to_string()),
        // A shredded tenant is gone for good: FAILED_PRECONDITION, not
        // NOT_FOUND, so a caller cannot mistake it for one not yet created.
        KeyManagerError::Misconfigured(_)
        | KeyManagerError::TenantShredded
        | KeyManagerError::ShredRefused(_)
        | KeyManagerError::RetirementRefused(_)
        | KeyManagerError::RotationRefused(_)
        | KeyManagerError::OwnKeyRefused(_) => Status::failed_precondition(e.to_string()),
    }
}

fn to_proto_retirement(
    r: &Retirement,
    quiet: Option<Quiet>,
    keep: std::time::Duration,
) -> kiseki_proto::v1::SystemKeyRetirement {
    let keep_ms = u64::try_from(keep.as_millis()).unwrap_or(u64::MAX);
    let now_ms = crate::tenant_grpc::now_ms();
    kiseki_proto::v1::SystemKeyRetirement {
        id: r.id.as_bytes().to_vec(),
        up_to: r.up_to,
        by: r.by.clone(),
        reason: r.reason.clone(),
        at_ms: r.at_ms,
        quiet_since_ms: quiet.map_or(0, |q| q.since_ms),
        quiet_last_ms: quiet.map_or(0, |q| q.last_ms),
        quiet_ms: quiet.map_or(0, |q| q.lasted_ms),
        keep_ms,
        through: quiet.is_some_and(|q| q.is_through(keep_ms, now_ms)),
    }
}

/// Convert a domain `KeyEpoch` to the proto `KeyEpoch` message.
fn to_proto_epoch(epoch: DomainKeyEpoch) -> kiseki_proto::v1::KeyEpoch {
    kiseki_proto::v1::KeyEpoch { value: epoch.0 }
}

#[tonic::async_trait]
impl<T: KeyManagerOps + Send + Sync + ?Sized + 'static> KeyManagerService for KeyManagerGrpc<T> {
    async fn fetch_master_key(
        &self,
        request: Request<FetchMasterKeyRequest>,
    ) -> Result<Response<FetchMasterKeyResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.FetchMasterKey");
        // Delivery (ADR-003 "Serves: master_key to authenticated
        // kiseki-server processes"; ADR-007 amendment 2026-12-16): only a
        // storage node's certificate receives key material, and only
        // from the keyserver's delivering handler.
        self.require_role(&request, &[ROLE_FABRIC])?;
        self.note_asker(&request);
        // Another member may not know yet that the key is destroyed.
        if !self.ops.leads().await {
            return Err(not_leader());
        }
        let req = request.into_inner();
        let epoch_val = req
            .epoch
            .ok_or_else(|| Status::invalid_argument("epoch required"))?;
        let epoch = DomainKeyEpoch(epoch_val.value);

        let key = self
            .ops
            .fetch_master_key(epoch)
            .await
            .map_err(|e| to_status(&e))?;
        let key_material = if self.delivering {
            key.material().to_vec()
        } else {
            Vec::new()
        };

        Ok(Response::new(FetchMasterKeyResponse {
            key_material,
            epoch: Some(to_proto_epoch(epoch)),
            algorithm: "AES-256-GCM".into(),
            created_at: None,
        }))
    }

    async fn current_epoch(
        &self,
        request: Request<CurrentEpochRequest>,
    ) -> Result<Response<CurrentEpochResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.CurrentEpoch");
        self.require_role(&request, &[ROLE_FABRIC, ROLE_KEYSERVER])?;
        self.note_asker(&request);
        // A member that lags would name an earlier one (I-K6). The leader has
        // applied all that its majority has.
        if !self.ops.leads().await {
            return Err(not_leader());
        }
        let epoch = self.ops.current_epoch().await.map_err(|e| to_status(&e))?;
        let epochs = self.ops.list_epochs().await;
        let mut checks = Vec::with_capacity(epochs.len());
        for e in &epochs {
            let key = self.ops.fetch_master_key(e.epoch).await;
            let key = key.map_err(|e| to_status(&e))?;
            let check = kiseki_crypto::hkdf::master_key_check(&key)
                .map_err(|e| Status::internal(e.to_string()))?;
            checks.push(kiseki_proto::v1::KeyCheck {
                epoch: e.epoch.0,
                check: check.to_vec(),
            });
        }
        let retained: Vec<kiseki_proto::v1::KeyEpoch> = epochs
            .into_iter()
            .filter(|e| !e.is_current)
            .map(|e| to_proto_epoch(e.epoch))
            .collect();

        let retirement = self.ops.retirement().await;
        let quiet = self.ops.quiet().await;
        let shown = |r| to_proto_retirement(r, quiet, self.retired_keep);

        Ok(Response::new(CurrentEpochResponse {
            current: Some(to_proto_epoch(epoch)),
            retained,
            profile: self.profile.clone(),
            checks,
            retirement: retirement.as_ref().map(shown),
        }))
    }

    async fn rotate_system_key(
        &self,
        request: Request<RotateSystemKeyRequest>,
    ) -> Result<Response<RotateSystemKeyResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.RotateSystemKey");
        // A storage node's own handler would only mint an epoch the group
        // does not have, with no audit record (I-A7).
        let audit = self.only_the_keyserver("RotateSystemKey")?;
        let reason = &request.get_ref().triggered_by;
        let admin = person_with_a_reason(&request, "a system key rotation", reason)?;
        let new_epoch = self.rotate_recorded(audit, &admin, reason).await?;
        Ok(Response::new(RotateSystemKeyResponse {
            new_epoch: Some(to_proto_epoch(new_epoch)),
        }))
    }

    async fn retire_system_keys(
        &self,
        request: Request<RetireSystemKeysRequest>,
    ) -> Result<Response<RetireSystemKeysResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.RetireSystemKeys");
        let audit = self.only_the_keyserver("RetireSystemKeys")?;
        let RetireSystemKeysRequest { up_to, reason } = request.get_ref();
        let by = person_with_a_reason(&request, "the retirement of a system key", reason)?;
        let wanted = Retirement {
            id: uuid::Uuid::new_v4(),
            up_to: *up_to,
            by,
            reason: reason.clone(),
            at_ms: crate::tenant_grpc::now_ms(),
        };
        let retirement = Some(to_proto_retirement(&wanted, None, self.retired_keep));
        self.retire_recorded(audit, wanted).await?;
        Ok(Response::new(RetireSystemKeysResponse { retirement }))
    }

    async fn cancel_retirement(
        &self,
        request: Request<CancelRetirementRequest>,
    ) -> Result<Response<CancelRetirementResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.CancelRetirement");
        let audit = self.only_the_keyserver("CancelRetirement")?;
        let CancelRetirementRequest { id, reason } = request.get_ref();
        let by = person_with_a_reason(&request, "to cancel a retirement", reason)?;
        let id = uuid::Uuid::from_slice(id)
            .map_err(|_| Status::invalid_argument("the id of a retirement has 16 bytes"))?;
        self.cancel_recorded(audit, id, &by, reason).await?;
        Ok(Response::new(CancelRetirementResponse {}))
    }

    async fn destroy_system_keys(
        &self,
        request: Request<DestroySystemKeysRequest>,
    ) -> Result<Response<DestroySystemKeysResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.DestroySystemKeys");
        let audit = self.only_the_keyserver("DestroySystemKeys")?;
        let DestroySystemKeysRequest { retirement, reason } = request.get_ref();
        let by = person_with_a_reason(&request, "the destruction of a system key", reason)?;
        let id = uuid::Uuid::from_slice(retirement)
            .map_err(|_| Status::invalid_argument("the id of a retirement has 16 bytes"))?;
        let up_to = self.destroy_recorded(audit, id, &by, reason).await?;
        tracing::warn!(retirement = %id, up_to, "the system key's epochs up to this one are destroyed");
        Ok(Response::new(DestroySystemKeysResponse { up_to }))
    }

    async fn report_retirement(
        &self,
        request: Request<ReportRetirementRequest>,
    ) -> Result<Response<ReportRetirementResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.ReportRetirement");
        self.only_the_keyserver("ReportRetirement")?;
        self.require_role(&request, &[ROLE_FABRIC])?;
        if !self.ops.leads().await {
            return Err(not_leader());
        }
        let leaf = request.peer_certs().and_then(|c| c.first().cloned());
        let node = leaf.and_then(|c| kiseki_transport::roles::cluster_role_id(&c, ROLE_FABRIC));
        let ReportRetirementRequest { id, has_nothing } = request.into_inner();
        let id = uuid::Uuid::from_slice(&id)
            .map_err(|_| Status::invalid_argument("the id of a retirement has 16 bytes"))?;
        let now = crate::tenant_grpc::now_ms();
        let said = self.ops.storage_said(id, has_nothing, now).await;
        said.map_err(|e| to_status(&e))?;
        let node = node.unwrap_or_default();
        tracing::info!(retirement = %id, node, has_nothing, "a storage node says what all have under the retired keys");
        Ok(Response::new(ReportRetirementResponse {}))
    }

    async fn health(
        &self,
        request: Request<KeyManagerHealthRequest>,
    ) -> Result<Response<KeyManagerHealthResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.Health");
        self.require_role(&request, &[ROLE_FABRIC, ROLE_KEYSERVER])?;
        let epoch = self.ops.current_epoch().await.map_err(|e| to_status(&e))?;
        Ok(Response::new(KeyManagerHealthResponse {
            current_epoch: Some(to_proto_epoch(epoch)),
            raft_members: Vec::new(), // filled by Raft layer
            leader: 0,                // filled by Raft layer
            healthy: true,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epoch::EpochInfo;
    use crate::key_audit::KeyRecord;

    /// A follower, which must be asked for nothing else.
    struct Follower;

    #[tonic::async_trait]
    impl KeyManagerOps for Follower {
        async fn fetch_master_key(
            &self,
            _: DomainKeyEpoch,
        ) -> Result<Arc<kiseki_crypto::keys::SystemMasterKey>, KeyManagerError> {
            unreachable!()
        }
        async fn current_epoch(&self) -> Result<DomainKeyEpoch, KeyManagerError> {
            unreachable!()
        }
        async fn rotate(&self) -> Result<DomainKeyEpoch, KeyManagerError> {
            panic!("a follower attempted a rotation")
        }
        async fn leads(&self) -> bool {
            false
        }
        async fn mark_migration_complete(&self, _: DomainKeyEpoch) -> Result<(), KeyManagerError> {
            unreachable!()
        }
        async fn list_epochs(&self) -> Vec<EpochInfo> {
            unreachable!()
        }
    }

    struct NoRecord;

    #[tonic::async_trait]
    impl KeyAudit for NoRecord {
        async fn commit(&self, r: &KeyRecord) -> Result<(), String> {
            panic!("a follower recorded {r:?}")
        }
    }

    #[tokio::test]
    async fn a_follower_refuses_a_rotation_and_records_nothing() {
        let audit: Arc<dyn KeyAudit> = Arc::new(NoRecord);
        let err = KeyManagerGrpc::delivering(Arc::new(Follower), audit.clone())
            .rotate_recorded(audit, "CN=ops", "test")
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable);
        assert_eq!(err.message(), NOT_LEADER);
    }

    /// Two admins at once would both be told of the same new epoch.
    #[tokio::test]
    async fn a_second_rotation_is_refused_while_one_runs() {
        let group = crate::OpenRaftKeyStore::new(1, &std::collections::BTreeMap::new(), None, None)
            .await
            .unwrap();
        let audit: Arc<dyn KeyAudit> = Arc::new(NoRecord);
        let grpc = KeyManagerGrpc::delivering(Arc::new(group), audit.clone());
        let _running = grpc.rotating.enter("rotation".into()).unwrap();
        let err = grpc
            .rotate_recorded(audit, "CN=ops", "test")
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::AlreadyExists, "{err:?}");
    }

    /// What was recorded, and what to do once the first record of an act is there.
    #[derive(Default)]
    struct Records {
        said: std::sync::Mutex<Vec<String>>,
        then: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    #[tonic::async_trait]
    impl KeyAudit for Records {
        async fn commit(&self, r: &KeyRecord) -> Result<(), String> {
            self.said.lock().unwrap().push(format!("{r:?}"));
            if let Some(then) = self.then.lock().unwrap().take() {
                then();
            }
            Ok(())
        }
    }

    /// One storage node, which has nothing or something.
    struct OneNode {
        known: Vec<String>,
        has_something: std::sync::atomic::AtomicBool,
        asked: std::sync::atomic::AtomicU32,
    }

    #[tonic::async_trait]
    impl Storage for OneNode {
        fn known(&self) -> &[String] {
            &self.known
        }

        async fn ask(&self, _: &str, _: uuid::Uuid) -> Result<destruction::Said, String> {
            self.asked.fetch_add(1, SeqCst);
            Ok(destruction::Said {
                node: 1,
                fabric: "node-1".into(),
                nodes: Vec::new(),
                has: Some((self.has_something.load(SeqCst), std::time::Duration::ZERO)),
            })
        }
    }

    use std::sync::atomic::Ordering::SeqCst;

    /// A group of one with epoch 2, whose epoch 1 is being retired.
    struct Retiring {
        group: Arc<crate::OpenRaftKeyStore>,
        node: Arc<OneNode>,
        records: Arc<Records>,
        grpc: KeyManagerGrpc<crate::OpenRaftKeyStore>,
        id: uuid::Uuid,
    }

    impl Retiring {
        async fn new() -> Self {
            let peers = std::collections::BTreeMap::new();
            let group = crate::OpenRaftKeyStore::new(1, &peers, None, None).await;
            let group = Arc::new(group.unwrap());
            group.rotate().await.unwrap();
            let wanted = Retirement {
                id: uuid::Uuid::from_u128(5),
                up_to: 1,
                by: "CN=ops".into(),
                reason: "old".into(),
                at_ms: crate::tenant_grpc::now_ms(),
            };
            group.retire(wanted.clone()).await.unwrap();
            let node = Arc::new(OneNode {
                known: vec!["n1:9100".into()],
                has_something: false.into(),
                asked: 0.into(),
            });
            let records = Arc::new(Records::default());
            let askers = Askers::new(std::time::Duration::ZERO);
            let grpc = KeyManagerGrpc::delivering(group.clone(), records.clone())
                .with_retired_keep(std::time::Duration::ZERO)
                .with_storage(node.clone(), askers);
            Self {
                group,
                node,
                records,
                grpc,
                id: wanted.id,
            }
        }

        async fn is_quiet(&self) {
            let now = crate::tenant_grpc::now_ms();
            self.group.storage_said(self.id, true, now).await.unwrap();
        }

        async fn destroy(&self) -> Result<u64, Status> {
            let audit = self.records.clone();
            self.grpc
                .destroy_recorded(audit, self.id, "CN=ops", "old")
                .await
        }

        async fn has_the_key(&self) -> bool {
            let key = self.group.fetch_master_key(DomainKeyEpoch(1)).await;
            key.is_ok()
        }

        fn said(&self) -> Vec<String> {
            self.records.said.lock().unwrap().clone()
        }
    }

    /// What is hopeless is refused before anything is recorded.
    #[tokio::test]
    async fn keys_that_are_needed_are_not_destroyed_and_nothing_is_recorded() {
        let there = Retiring::new().await;
        let early = there.destroy().await.unwrap_err();
        assert!(early.message().contains("is not through"), "{early:?}");
        assert_eq!(there.node.asked.load(SeqCst), 0);
        there.is_quiet().await;
        there.node.has_something.store(true, SeqCst);
        let needed = there.destroy().await.unwrap_err();
        assert_eq!(needed.code(), tonic::Code::FailedPrecondition);
        assert!(needed.message().contains("has something"), "{needed:?}");
        let other = there.grpc.destroy_recorded(
            there.records.clone(),
            uuid::Uuid::from_u128(6),
            "CN=ops",
            "old",
        );
        let other = other.await.unwrap_err();
        assert!(other.message().contains("does not go on"), "{other:?}");
        assert!(there.said().is_empty(), "{:?}", there.said());
        assert!(there.has_the_key().await);
    }

    /// To record it takes a while. Who finds something meanwhile is heard.
    #[tokio::test]
    async fn the_nodes_are_asked_again_once_it_is_recorded() {
        let there = Retiring::new().await;
        there.is_quiet().await;
        let node = there.node.clone();
        let finds = move || node.has_something.store(true, SeqCst);
        *there.records.then.lock().unwrap() = Some(Box::new(finds));
        let needed = there.destroy().await.unwrap_err();
        assert!(needed.message().contains("has something"), "{needed:?}");
        assert_eq!(there.node.asked.load(SeqCst), 2);
        assert!(there.has_the_key().await);
        let said = there.said();
        assert_eq!(
            said.len(),
            2,
            "that it is asked for, and how it ended: {said:?}"
        );
    }

    #[tokio::test]
    async fn keys_that_nobody_needs_are_destroyed_on_record_and_once() {
        let there = Retiring::new().await;
        there.is_quiet().await;
        assert_eq!(there.destroy().await.unwrap(), 1);
        assert!(!there.has_the_key().await);
        let said = there.said();
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(said[0].contains("Destruction"), "{said:?}");
        assert!(said[1].contains("applied, up to epoch "), "{said:?}");
        // The answer was lost, and somebody asks again. No node is needed for that.
        let asked = there.node.asked.load(SeqCst);
        there.node.has_something.store(true, SeqCst);
        assert_eq!(there.destroy().await.unwrap(), 1);
        assert_eq!(there.node.asked.load(SeqCst), asked);
    }

    /// Also for a repetition. Another member knows who asks it, and not who asks the leader.
    #[tokio::test]
    async fn a_follower_destroys_nothing() {
        let audit: Arc<dyn KeyAudit> = Arc::new(NoRecord);
        let grpc = KeyManagerGrpc::delivering(Arc::new(Follower), audit.clone());
        let id = uuid::Uuid::from_u128(5);
        let refused = grpc.destroy_recorded(audit, id, "CN=ops", "test").await;
        assert_eq!(refused.unwrap_err().message(), NOT_LEADER);
    }
}
