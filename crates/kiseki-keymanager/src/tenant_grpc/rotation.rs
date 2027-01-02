//! Rotation of a tenant's key: who may ask for it, and its record. What it does is in
//! [`TenantKeyGroup::rotate_kek`](crate::tenant_keys::TenantKeyGroup::rotate_kek).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use kiseki_audit::{audit_text, Typed};
use kiseki_common::ids::OrgId;
use kiseki_proto::v1::{self as pb, TenantKeysRequest};
use tonic::{Request, Status};

use super::{require_tenant_admin, tenant_of, to_status, Caller, TenantKeyStoreGrpc};
use crate::error::KeyManagerError;
use crate::key_audit::{audited, KeyAction, KeyEventKind};

/// So often a tenant's key can be rotated in a day. Each key is kept for good, and there can be only
/// so many: whoever has stolen the admin's certificate must not use them up at once.
const A_DAY: usize = 24;
const DAY: Duration = Duration::from_secs(86_400);

/// The rotations of the last day that this member began. Another leader has its own count, and one
/// that starts again begins at nothing.
#[derive(Clone, Default)]
pub(super) struct Rotations(Arc<Mutex<HashMap<OrgId, Vec<Instant>>>>);

impl Rotations {
    fn in_the_last_day(&self, tenant: OrgId, now: Instant) -> usize {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|_, began| {
            began.retain(|at| now.saturating_duration_since(*at) < DAY);
            !began.is_empty()
        });
        all.get(&tenant).map_or(0, Vec::len)
    }

    fn begins(&self, tenant: OrgId, now: Instant) {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.entry(tenant).or_default().push(now);
    }
}

/// Only the tenant's own admin. The key is the tenant's matter, and a cluster admin is kept out of
/// those (`I-T4`).
fn who_may<R>(request: &Request<R>, tenant: OrgId) -> Result<Caller, Status> {
    let (of, caller) = require_tenant_admin(request)?;
    if of != tenant {
        let why = "this is the certificate of another tenant's admin";
        return Err(Status::permission_denied(why));
    }
    Ok(caller)
}

/// Nothing is attempted yet, so who asks may go on to the next member.
fn not_begun(e: &KeyManagerError) -> Status {
    match e {
        KeyManagerError::Unavailable => crate::grpc::not_leader(),
        KeyManagerError::TenantNotFound => Status::not_found(
            "there is no such tenant, or nothing was stored for it yet: its first key is made then",
        ),
        e => to_status(e),
    }
}

impl TenantKeyStoreGrpc {
    /// Recorded in the tenant's trail before it is done (`I-A7`). What is hopeless is refused
    /// before that.
    pub(super) async fn rotate(
        &self,
        request: Request<pb::RotateTenantKeyRequest>,
    ) -> Result<pb::RotateTenantKeyResponse, Status> {
        let tenant = tenant_of(&TenantKeysRequest {
            tenant_id: request.get_ref().tenant_id.clone(),
        })?;
        let caller = who_may(&request, tenant)?;
        let reason = request.into_inner().reason;
        if reason.trim().is_empty() {
            return Err(Status::invalid_argument(
                "the rotation of a tenant's key needs a reason",
            ));
        }
        self.rotate_recorded(tenant, caller, &reason).await
    }

    async fn rotate_recorded(
        &self,
        tenant: OrgId,
        caller: Caller,
        reason: &str,
    ) -> Result<pb::RotateTenantKeyResponse, Status> {
        if !self.group.is_leader().await {
            return Err(crate::grpc::not_leader());
        }
        // Whoever asks, and not in the way of a shred.
        let slot = self.in_flight.enter(format!("rotation/{}", tenant.0));
        let slot = slot.map_err(|_| to_status(&KeyManagerError::RotationInProgress))?;
        let may = self.group.may_rotate(tenant).await;
        may.map_err(|e| not_begun(&e))?;
        if self.rotations.in_the_last_day(tenant, Instant::now()) >= A_DAY {
            return Err(Status::resource_exhausted(format!(
                "a tenant's key can be rotated {A_DAY} times in a day: try again later"
            )));
        }
        let action = KeyAction {
            kind: KeyEventKind::Rotation,
            tenant: Some(tenant),
            actor: caller.actor,
            what: audit_text!["rotate the tenant's key (", Typed(reason), ")"],
            slot: Some(slot),
        };
        let (group, rotations) = (self.group.clone(), self.rotations.clone());
        let rotate = move || async move {
            // Also if nobody hears how it ends: it may have been made.
            rotations.begins(tenant, Instant::now());
            let rotated = group.rotate_kek(tenant).await;
            rotated.map_err(|e| to_status(&e))
        };
        let applied = |epoch: &u64| audit_text!["applied, epoch ", *epoch];
        let new_epoch = audited(self.audit.clone(), action, rotate, applied).await?;
        Ok(pb::RotateTenantKeyResponse { new_epoch })
    }

    pub(super) async fn epochs(
        &self,
        request: Request<TenantKeysRequest>,
    ) -> Result<pb::GetTenantKeyEpochsResponse, Status> {
        let tenant = tenant_of(request.get_ref())?;
        who_may(&request, tenant)?;
        let keys = self.group.committed(tenant).await;
        let keys = keys.map_err(|e| not_begun(&e))?;
        Ok(pb::GetTenantKeyEpochsResponse {
            epochs: keys.keks().map(|(epoch, _)| epoch).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;

    use super::super::tests::{caller, nobody, Trail, TENANT};
    use super::*;
    use crate::tenant_keys::TenantKeyGroup;

    async fn group() -> TenantKeyGroup {
        let alone = BTreeMap::new();
        let group = TenantKeyGroup::start(1, &alone, None, None, None);
        group.await.unwrap()
    }

    fn over(group: TenantKeyGroup) -> (TenantKeyStoreGrpc, Arc<Trail>) {
        let trail = Arc::new(Trail::default());
        let grpc = TenantKeyStoreGrpc::new(Arc::new(group), trail.clone(), nobody());
        (grpc, trail)
    }

    async fn rotate(grpc: &TenantKeyStoreGrpc, tenant: OrgId) -> Result<u64, Status> {
        let done = grpc.rotate_recorded(tenant, caller(), "quarterly").await;
        done.map(|done| done.new_epoch)
    }

    async fn epoch(grpc: &TenantKeyStoreGrpc) -> u64 {
        grpc.group.fetch(TENANT).await.unwrap().current_epoch()
    }

    #[tokio::test]
    async fn a_rotation_is_in_the_tenants_own_trail_and_none_is_made_without() {
        let (grpc, trail) = over(group().await);
        grpc.group.ensure(TENANT).await.unwrap();
        assert_eq!(rotate(&grpc, TENANT).await.unwrap(), 2);
        {
            let seen = trail.seen.lock().unwrap();
            let said: Vec<_> = seen.iter().map(|r| r.description.as_str()).collect();
            let what = r#"rotate the tenant's key ("quarterly")"#;
            let want = [
                format!("requested: {what}"),
                format!("applied, epoch 2: {what}"),
            ];
            assert_eq!(said, want);
            for record in seen.iter() {
                assert_eq!(record.kind, KeyEventKind::Rotation);
                assert_eq!(record.tenant, Some(TENANT));
                assert_eq!(record.actor, "tenant admin CN=t");
            }
        }
        trail.down.store(true, Ordering::SeqCst);
        let refused = rotate(&grpc, TENANT).await.unwrap_err();
        assert!(refused.message().contains("was not attempted"), "{refused}");
        assert_eq!(epoch(&grpc).await, 2);
    }

    /// What cannot be is refused with the reason, and leaves no record: the trail of a tenant
    /// that is not there is nobody's.
    #[tokio::test]
    async fn what_has_no_key_to_rotate_is_refused_unrecorded() {
        let (grpc, trail) = over(group().await);
        grpc.group.ensure(OrgId::CLUSTER).await.unwrap();
        let refused = rotate(&grpc, OrgId::CLUSTER).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(refused.message().contains("audit log"), "{refused}");

        let refused = rotate(&grpc, TENANT).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::NotFound, "{refused}");

        grpc.group.ensure(TENANT).await.unwrap();
        grpc.group.shred(TENANT).await.unwrap();
        let refused = rotate(&grpc, TENANT).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(refused.message().contains("shredded"), "{refused}");
        assert!(trail.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn two_at_once_are_one_and_a_shred_does_not_wait_for_it() {
        let (grpc, trail) = over(group().await);
        grpc.group.ensure(TENANT).await.unwrap();
        let other = OrgId(uuid::Uuid::from_u128(8));
        grpc.group.ensure(other).await.unwrap();
        let running = grpc.in_flight.enter(format!("rotation/{}", TENANT.0));
        let refused = rotate(&grpc, TENANT).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::AlreadyExists, "{refused}");
        assert!(trail.seen.lock().unwrap().is_empty());
        assert_eq!(rotate(&grpc, other).await.unwrap(), 2);
        grpc.shred_own(TENANT, &caller(), true, "over")
            .await
            .unwrap();
        drop(running);
    }

    /// What was not attempted does not count, and a day later there are as many again.
    #[tokio::test]
    async fn a_tenants_key_is_rotated_so_often_in_a_day() {
        let (grpc, trail) = over(group().await);
        grpc.group.ensure(TENANT).await.unwrap();
        trail.down.store(true, Ordering::SeqCst);
        for _ in 0..30 {
            rotate(&grpc, TENANT).await.unwrap_err();
        }
        trail.down.store(false, Ordering::SeqCst);
        for epoch in 2..=25 {
            assert_eq!(rotate(&grpc, TENANT).await.unwrap(), epoch);
        }
        let refused = rotate(&grpc, TENANT).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
        assert!(refused.message().contains("24 times in a day"), "{refused}");
        assert_eq!(epoch(&grpc).await, 25);
        // Two for each that was made: one that is refused leaves none.
        assert_eq!(trail.seen.lock().unwrap().len(), 48);

        let other = OrgId(uuid::Uuid::from_u128(8));
        grpc.group.ensure(other).await.unwrap();
        assert_eq!(rotate(&grpc, other).await.unwrap(), 2);
        let (now, of) = (Instant::now(), &grpc.rotations);
        assert_eq!(of.in_the_last_day(TENANT, now), 24);
        assert_eq!(of.in_the_last_day(TENANT, now + DAY), 0);
    }

    #[tokio::test]
    async fn a_follower_records_no_rotation() {
        let (grpc, trail) = over(group().await.led_by_another());
        let refused = rotate(&grpc, TENANT).await.unwrap_err();
        assert_eq!(refused.message(), crate::grpc::NOT_LEADER);
        assert!(trail.seen.lock().unwrap().is_empty());
    }

    /// Each is kept by every member for good, and fetched by every node each time.
    #[tokio::test]
    async fn a_tenant_has_no_more_than_a_thousand_keys() {
        let (grpc, _) = over(group().await);
        grpc.group.ensure(TENANT).await.unwrap();
        for _ in 1..1000 {
            grpc.group.rotate_kek(TENANT).await.unwrap();
        }
        let refused = rotate(&grpc, TENANT).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(refused.message().contains("1000 keys"), "{refused}");
        assert_eq!(epoch(&grpc).await, 1000);
    }
}
