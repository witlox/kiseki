//! Identity and access management.
//!
//! Zero-trust boundary between cluster admin and tenant admin (I-T4):
//! cluster admin cannot access tenant config, logs, or data without
//! explicit tenant admin approval.
//!
//! Spec: `ubiquitous-language.md#Authentication`, I-T4, I-Auth4.

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use serde::{Deserialize, Serialize};

use crate::error::ControlError;

/// What the access request covers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AccessScope {
    /// Access to a specific namespace.
    Namespace,
    /// Access to the entire tenant.
    Tenant,
}

/// Permitted operations.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AccessLevel {
    /// Read operations only.
    ReadOnly,
    /// Read and write operations.
    ReadWrite,
}

/// Lifecycle state of an access request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RequestStatus {
    /// Awaiting tenant admin decision.
    Pending,
    /// Access granted for specified duration.
    Approved,
    /// Access request rejected.
    Denied,
    /// Access window has closed.
    Expired,
}

impl RequestStatus {
    /// Numeric code for formal lifecycle verification (`I-T4`).
    #[must_use]
    pub const fn as_code(&self) -> u8 {
        match self {
            Self::Pending => crate::tenant_policy_kernel::REQ_PENDING,
            Self::Approved => crate::tenant_policy_kernel::REQ_APPROVED,
            Self::Denied => crate::tenant_policy_kernel::REQ_DENIED,
            Self::Expired => crate::tenant_policy_kernel::REQ_EXPIRED,
        }
    }
}

/// A cluster admin requesting access to tenant data (I-T4: deny by default).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AccessRequest {
    /// Unique request identifier.
    pub id: String,
    /// Cluster admin identity.
    pub requester_id: String,
    /// Target tenant.
    pub tenant_id: String,
    /// Scope of access.
    pub scope: AccessScope,
    /// Namespace name (if scope is namespace).
    pub scope_target: String,
    /// Read-only or read-write.
    pub access_level: AccessLevel,
    /// Duration of the access window.
    pub duration_hours: u32,
    /// Current lifecycle state.
    pub status: RequestStatus,
    /// When it was asked, by the wall clock of the node that took it.
    pub requested_at_ms: u64,
    /// When it was approved, by the wall clock of the node that took the
    /// answer. The window runs from here.
    approved_at_ms: Option<u64>,
}

/// How far an approval may lie in a reading node's future (clock skew)
/// before that node refuses it.
const APPROVAL_SKEW_MS: u64 = 60_000;

/// How long a request without an open window is kept.
const UNUSED_REQUEST_MS: u64 = 30 * 24 * 3_600_000;

/// The longest window a request may ask for: 30 days.
pub const MAX_ACCESS_HOURS: u32 = 720;

/// How many unanswered requests one requester may have.
const MAX_UNANSWERED: usize = 100;

/// This node's wall clock, in milliseconds since the epoch.
#[must_use]
pub fn wall_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl AccessRequest {
    /// Create a new pending access request.
    #[must_use]
    pub fn new(
        id: &str,
        requester_id: &str,
        tenant_id: &str,
        scope: AccessScope,
        scope_target: &str,
        access_level: AccessLevel,
        duration_hours: u32,
    ) -> Self {
        Self {
            id: id.to_owned(),
            requester_id: requester_id.to_owned(),
            tenant_id: tenant_id.to_owned(),
            scope,
            scope_target: scope_target.to_owned(),
            access_level,
            duration_hours,
            status: RequestStatus::Pending,
            requested_at_ms: wall_clock_ms(),
            approved_at_ms: None,
        }
    }

    /// This request as first asked: unanswered, whatever it carried.
    #[must_use]
    pub fn unanswered(mut self) -> Self {
        self.status = RequestStatus::Pending;
        self.approved_at_ms = None;
        self
    }

    /// Whether the tenant already gave this answer.
    #[must_use]
    pub fn answered(&self, approve: bool) -> bool {
        self.status
            == if approve {
                RequestStatus::Approved
            } else {
                RequestStatus::Denied
            }
    }

    /// Approve the request now — transitions pending -> approved.
    pub fn approve(&mut self) -> Result<(), ControlError> {
        self.approve_at(wall_clock_ms())
    }

    /// Approve the request as of `now_ms`, which a replicated apply takes
    /// from the command, never from its own clock.
    pub fn approve_at(&mut self, now_ms: u64) -> Result<(), ControlError> {
        if !crate::tenant_policy_kernel::access_request_transition_valid(
            self.status.as_code(),
            crate::tenant_policy_kernel::REQ_APPROVED,
        ) {
            return Err(ControlError::Rejected(format!(
                "cannot approve request in status {:?}",
                self.status
            )));
        }
        self.status = RequestStatus::Approved;
        self.approved_at_ms = Some(now_ms);
        Ok(())
    }

    /// Deny the request — transitions pending -> denied.
    pub fn deny(&mut self) -> Result<(), ControlError> {
        if !crate::tenant_policy_kernel::access_request_transition_valid(
            self.status.as_code(),
            crate::tenant_policy_kernel::REQ_DENIED,
        ) {
            return Err(ControlError::Rejected(format!(
                "cannot deny request in status {:?}",
                self.status
            )));
        }
        self.status = RequestStatus::Denied;
        Ok(())
    }

    /// Is the approval *window* open — approved, and not yet expired?
    ///
    /// **This is not an authorization decision.** It passes `true` for
    /// `access_grant_is_active`'s tenant-match conjunct, so it answers only
    /// "has this grant been approved and is it still inside its duration",
    /// deliberately saying nothing about *which* tenant the holder may
    /// reach. Use [`AccessRequest::can_access`] to authorize access to a
    /// tenant; it passes the real comparison.
    ///
    /// Renamed from `is_active` (2026-12-12, N5). Under the old name this
    /// was a public method on an authorization type whose signature
    /// suggested it decided access while hardcoding the isolation conjunct
    /// — a strictly weaker duplicate of `can_access` that a caller reaching
    /// for the obvious-looking name would have used by mistake. No
    /// production caller existed; the name was the defect.
    #[must_use]
    pub fn grant_window_open(&self) -> bool {
        self.active(true, wall_clock_ms())
    }

    /// Authorize this grant's holder against `tenant_id` (`I-T1`).
    ///
    /// The authorization gate: unlike [`AccessRequest::grant_window_open`]
    /// this passes the real tenant comparison into the verified kernel, so
    /// an approved grant for one tenant does not authorize another.
    #[must_use]
    pub fn can_access(&self, tenant_id: &str) -> bool {
        self.can_access_at(tenant_id, wall_clock_ms())
    }

    /// [`Self::can_access`] as of `now_ms`.
    #[must_use]
    pub fn can_access_at(&self, tenant_id: &str, now_ms: u64) -> bool {
        self.active(self.tenant_id == tenant_id, now_ms)
    }

    /// Whether this is an approval, still open, that reaches what `tenant` has in `namespace`.
    /// `None`: what it has beside its namespaces, which an approval for one of them does not
    /// reach.
    #[must_use]
    pub fn reaches(&self, tenant: OrgId, namespace: Option<NamespaceId>) -> bool {
        self.covers(namespace) && self.can_access(&tenant.0.to_string())
    }

    /// Whether `namespace` of its tenant is in what it asks for. That says nothing of an approval:
    /// [`Self::can_access`].
    #[must_use]
    pub fn covers(&self, namespace: Option<NamespaceId>) -> bool {
        // One from before may name a namespace by its bucket.
        self.scope == AccessScope::Tenant
            || namespace.is_some_and(|ns| ns == NamespaceId::named(&self.scope_target))
    }

    /// When the window closes or closed. `None`: it was not approved.
    #[must_use]
    pub fn until_ms(&self) -> Option<u64> {
        let long = u64::from(self.duration_hours) * 3_600_000;
        self.approved_at_ms.map(|at| at.saturating_add(long))
    }

    /// The state as of `now_ms`. What is stored stays `Approved` when the window closes.
    #[must_use]
    pub fn status_at(&self, now_ms: u64) -> RequestStatus {
        match self.until_ms() {
            Some(until) if until <= now_ms => RequestStatus::Expired,
            _ => self.status.clone(),
        }
    }

    /// Whether nothing will need this request after `now_ms`: its window has
    /// closed, or it was denied or left unanswered for 30 days.
    #[must_use]
    pub fn spent_at(&self, now_ms: u64) -> bool {
        match self.approved_at_ms {
            Some(at) => now_ms.saturating_sub(at) >= u64::from(self.duration_hours) * 3_600_000,
            None => now_ms.saturating_sub(self.requested_at_ms) >= UNUSED_REQUEST_MS,
        }
    }

    fn active(&self, same_tenant: bool, now_ms: u64) -> bool {
        self.approved_at_ms.is_some_and(|at| {
            at <= now_ms.saturating_add(APPROVAL_SKEW_MS)
                && crate::tenant_policy_kernel::access_grant_is_active(
                    self.status.as_code(),
                    same_tenant,
                    self.duration_hours,
                    now_ms.saturating_sub(at) / 1000,
                )
        })
    }

    /// Build an audit event descriptor for this request.
    #[must_use]
    pub fn audit_event(&self) -> AuditEventDesc {
        AuditEventDesc {
            event_type: match self.status {
                RequestStatus::Pending => "access_request_created",
                RequestStatus::Approved => "access_request_approved",
                RequestStatus::Denied => "access_request_denied",
                RequestStatus::Expired => "access_request_expired",
            },
            requester_id: self.requester_id.clone(),
            tenant_id: self.tenant_id.clone(),
            scope_target: self.scope_target.clone(),
        }
    }
}

/// Where access requests and their answers are kept.
#[tonic::async_trait]
pub trait AccessRequestRegistry: Send + Sync {
    /// Keep a new request, unanswered.
    ///
    /// # Errors
    /// A `Status` the RPC returns as is.
    async fn record(&self, request: AccessRequest) -> Result<(), tonic::Status>;

    /// Record the tenant's answer. The first answer stands; giving it again
    /// succeeds.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION` if it was answered otherwise, `NOT_FOUND` if there
    /// is no such request; otherwise as [`Self::record`].
    async fn answer(&self, request_id: &str, approve: bool) -> Result<(), tonic::Status>;

    /// The request, as this node knows it. A follower may lag.
    async fn get(&self, request_id: &str) -> Option<AccessRequest>;

    /// All of them, as this node knows them.
    async fn all(&self) -> Vec<AccessRequest>;

    /// Wait until this node knows all that was there when this was called.
    ///
    /// # Errors
    /// `UNAVAILABLE`: it cannot tell now.
    async fn caught_up(&self) -> Result<(), tonic::Status>;
}

/// The requests of a cluster, or of one node that has no control plane.
/// Deterministic: time comes in as an argument.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AccessRequests(std::collections::BTreeMap<String, AccessRequest>);

impl AccessRequests {
    /// Keep `request`, unanswered, and drop what is spent as of its time. An
    /// id already present keeps its first request.
    ///
    /// # Errors
    /// [`ControlError::Rejected`] if its requester has [`MAX_UNANSWERED`]
    /// requests waiting already.
    pub fn record(&mut self, request: AccessRequest) -> Result<(), ControlError> {
        let now_ms = request.requested_at_ms;
        self.0.retain(|_, r| !r.spent_at(now_ms));
        let waiting = |r: &&AccessRequest| {
            r.status == RequestStatus::Pending && r.requester_id == request.requester_id
        };
        if !self.0.contains_key(&request.id)
            && self.0.values().filter(waiting).count() >= MAX_UNANSWERED
        {
            return Err(ControlError::Rejected(format!(
                "{MAX_UNANSWERED} access requests of this requester are unanswered"
            )));
        }
        self.0
            .entry(request.id.clone())
            .or_insert_with(|| request.unanswered());
        Ok(())
    }

    /// Answer a request as of `at_ms`. Giving the same answer again changes
    /// nothing, the window included, and succeeds: the first reply may have
    /// been lost.
    ///
    /// # Errors
    /// [`ControlError::NotFound`], or [`ControlError::Rejected`] if it was
    /// answered otherwise.
    pub fn answer(&mut self, id: &str, approve: bool, at_ms: u64) -> Result<(), ControlError> {
        let request = self
            .0
            .get_mut(id)
            .ok_or_else(|| ControlError::NotFound("access request".into()))?;
        if request.answered(approve) {
            Ok(())
        } else if approve {
            request.approve_at(at_ms)
        } else {
            request.deny()
        }
    }

    /// The request `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&AccessRequest> {
        self.0.get(id)
    }

    /// All of them.
    pub fn all(&self) -> impl Iterator<Item = &AccessRequest> {
        self.0.values()
    }
}

/// [`AccessRequestRegistry`] of a node without a control plane: in memory,
/// so a restart forgets every approval, which refuses.
#[derive(Default)]
pub struct LocalAccessRequests(std::sync::Mutex<AccessRequests>);

#[cfg(test)]
impl LocalAccessRequests {
    pub(crate) fn count(&self) -> usize {
        self.0.lock().unwrap().0.len()
    }

    /// The window of `id` is over now.
    pub(crate) fn end(&self, id: &str) {
        let mut all = self.0.lock().unwrap();
        all.0.get_mut(id).unwrap().duration_hours = 0;
    }
}

#[tonic::async_trait]
impl AccessRequestRegistry for LocalAccessRequests {
    async fn record(&self, request: AccessRequest) -> Result<(), tonic::Status> {
        self.0
            .lock()
            .lock_or_die("iam.access_requests")
            .record(request)
            .map_err(|e| tonic::Status::failed_precondition(e.to_string()))
    }

    async fn answer(&self, request_id: &str, approve: bool) -> Result<(), tonic::Status> {
        self.0
            .lock()
            .lock_or_die("iam.access_requests")
            .answer(request_id, approve, wall_clock_ms())
            .map_err(|e| match e {
                ControlError::NotFound(m) => tonic::Status::not_found(m),
                e => tonic::Status::failed_precondition(e.to_string()),
            })
    }

    async fn get(&self, request_id: &str) -> Option<AccessRequest> {
        self.0
            .lock()
            .lock_or_die("iam.access_requests")
            .get(request_id)
            .cloned()
    }

    async fn all(&self) -> Vec<AccessRequest> {
        let kept = self.0.lock().lock_or_die("iam.access_requests");
        kept.all().cloned().collect()
    }

    async fn caught_up(&self) -> Result<(), tonic::Status> {
        Ok(())
    }
}

/// Audit event descriptor produced by IAM operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditEventDesc {
    /// Event type string.
    pub event_type: &'static str,
    /// Who requested access.
    pub requester_id: String,
    /// Target tenant.
    pub tenant_id: String,
    /// Scope target (namespace name, etc.).
    pub scope_target: String,
}

/// Check whether `acting_tenant_admin` can access `target_tenant_id` (`I-T1`).
/// Returns `Ok(())` if they match, `Err` otherwise (full tenant isolation).
pub fn check_tenant_isolation(
    acting_tenant_id: &str,
    target_tenant_id: &str,
) -> Result<(), ControlError> {
    if acting_tenant_id == target_tenant_id {
        Ok(())
    } else {
        Err(ControlError::Rejected(format!(
            "tenant {acting_tenant_id} cannot access tenant {target_tenant_id}: full tenant isolation"
        )))
    }
}

/// Check 128-bit `OrgId` isolation directly via the formally verified `I-T1` kernel.
pub fn check_org_id_isolation(
    acting: kiseki_common::ids::OrgId,
    target: kiseki_common::ids::OrgId,
) -> Result<(), ControlError> {
    let (a_hi, a_lo) = acting.0.as_u64_pair();
    let (t_hi, t_lo) = target.0.as_u64_pair();
    if crate::tenant_policy_kernel::is_same_tenant_u128(a_hi, a_lo, t_hi, t_lo) {
        Ok(())
    } else {
        Err(ControlError::Rejected(format!(
            "tenant {} cannot access tenant {}: full tenant isolation",
            acting.0, target.0
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_request() -> AccessRequest {
        AccessRequest::new(
            "req-1",
            "admin-ops",
            "org-pharma",
            AccessScope::Namespace,
            "trials",
            AccessLevel::ReadOnly,
            4,
        )
    }

    #[test]
    fn cluster_admin_access_requires_approval() {
        // Scenario: Cluster admin requests access to tenant data - requires approval
        let req = pending_request();
        assert_eq!(req.status, RequestStatus::Pending);
        assert!(
            !req.can_access("org-pharma"),
            "pending request must not grant access"
        );
        let audit = req.audit_event();
        assert_eq!(audit.event_type, "access_request_created");
        assert_eq!(audit.requester_id, "admin-ops");
        assert_eq!(audit.tenant_id, "org-pharma");
    }

    #[test]
    fn approved_access_is_scoped_and_time_limited() {
        // Scenario: Cluster admin access request approved - scoped and time-limited
        let mut req = pending_request();
        req.approve().unwrap();
        assert_eq!(req.status, RequestStatus::Approved);
        assert!(
            req.grant_window_open(),
            "just-approved request should be inside its window"
        );
        assert_eq!(req.scope, AccessScope::Namespace);
        assert_eq!(req.scope_target, "trials");
        assert_eq!(req.access_level, AccessLevel::ReadOnly);
        assert_eq!(req.duration_hours, 4);
        // Can access the right tenant
        assert!(req.can_access("org-pharma"));
        // Cannot access a different tenant
        assert!(!req.can_access("org-biotech"));
        let audit = req.audit_event();
        assert_eq!(audit.event_type, "access_request_approved");
    }

    /// The window runs from the approval's own time and closes; an approval
    /// from a clock well ahead of this one is refused, not extended.
    #[test]
    fn an_approval_is_judged_by_the_time_it_carries() {
        const HOUR: u64 = 3_600_000;
        let at = 1_000 * HOUR;
        let mut req = pending_request();
        req.approve_at(at).unwrap();
        for (now, open) in [
            (at, true),
            (at + 4 * HOUR - 1_000, true),
            (at + 4 * HOUR, false),
            (at - 60_000, true),
            (at - 60_001, false),
        ] {
            assert_eq!(req.can_access_at("org-pharma", now), open, "at {now}");
            assert!(!req.can_access_at("org-biotech", now));
        }
        assert!(!req.spent_at(at + 4 * HOUR - 1));
        assert!(req.spent_at(at + 4 * HOUR));
        for (now, state) in [
            (at + 4 * HOUR - 1, RequestStatus::Approved),
            (at + 4 * HOUR, RequestStatus::Expired),
        ] {
            assert_eq!(req.status_at(now), state);
        }
        assert_eq!(req.until_ms(), Some(at + 4 * HOUR));
    }

    /// `I-T4`: an approval for one namespace, named by its id or its bucket, reaches that one. One
    /// for the tenant reaches all that the tenant has, and nothing of another's.
    #[test]
    fn an_approval_reaches_what_it_was_given_for() {
        let (tenant, other) = (
            OrgId(uuid::Uuid::from_u128(7)),
            OrgId(uuid::Uuid::from_u128(8)),
        );
        let trials = NamespaceId::named("trials");
        let id = trials.0.to_string();
        let ask = |scope, target: &str, hours| {
            let of = tenant.0.to_string();
            AccessRequest::new("r", "a", &of, scope, target, AccessLevel::ReadOnly, hours)
        };
        let whole = || ask(AccessScope::Tenant, "", 1);
        let one = |named: &str| ask(AccessScope::Namespace, named, 1);
        for (mut request, whole_tenant) in
            [(whole(), true), (one("trials"), false), (one(&id), false)]
        {
            assert!(!request.reaches(tenant, Some(trials)), "before the answer");
            request.approve().unwrap();
            assert!(request.reaches(tenant, Some(trials)));
            let elsewhere = NamespaceId::named("other");
            assert_eq!(request.reaches(tenant, Some(elsewhere)), whole_tenant);
            assert_eq!(request.reaches(tenant, None), whole_tenant);
            assert!(!request.reaches(other, Some(trials)) && !request.reaches(other, None));
        }
        let mut over = ask(AccessScope::Tenant, "", 0);
        over.approve().unwrap();
        assert!(!over.reaches(tenant, Some(trials)));
    }

    /// The first answer stands, a request cannot arrive already approved,
    /// and what is spent is dropped by the time a later request carries.
    #[test]
    fn the_first_answer_stands_and_spent_requests_are_dropped() {
        const HOUR: u64 = 3_600_000;
        let ask = |id: &str, at: u64| {
            let mut r = pending_request();
            (r.id, r.requested_at_ms) = (id.to_owned(), at);
            r
        };
        let mut all = AccessRequests::default();
        let mut forged = ask("a", HOUR);
        forged.approve_at(HOUR).unwrap();
        all.record(forged).unwrap();
        assert!(!all.get("a").unwrap().can_access_at("org-pharma", HOUR));

        all.answer("a", false, HOUR).unwrap();
        assert!(matches!(
            all.answer("a", true, HOUR),
            Err(ControlError::Rejected(_))
        ));
        assert!(!all.get("a").unwrap().can_access_at("org-pharma", HOUR));
        all.answer("a", false, HOUR).unwrap();
        assert!(matches!(
            all.answer("none", true, HOUR),
            Err(ControlError::NotFound(_))
        ));

        all.record(ask("b", HOUR)).unwrap();
        all.answer("b", true, HOUR).unwrap();
        all.record(ask("b", HOUR)).unwrap();
        all.answer("b", true, 3 * HOUR).unwrap();
        assert!(
            !all.get("b").unwrap().can_access_at("org-pharma", 5 * HOUR),
            "restarted"
        );
        assert!(
            all.get("b").unwrap().can_access_at("org-pharma", HOUR),
            "a repeated request keeps its answer"
        );
        all.record(ask("c", 5 * HOUR)).unwrap();
        assert!(all.get("b").is_none(), "its window closed");
        assert!(all.get("a").is_some(), "denied, kept 30 days");
        all.record(ask("d", 721 * HOUR)).unwrap();
        assert!(all.get("a").is_none() && all.get("c").is_some());
    }

    #[test]
    fn a_requester_has_a_bounded_number_waiting() {
        let mut all = AccessRequests::default();
        let ask = |n: usize, who: &str| {
            let mut r = pending_request();
            (r.id, r.requester_id) = (format!("{who}-{n}"), who.to_owned());
            r
        };
        for n in 0..MAX_UNANSWERED {
            all.record(ask(n, "alice")).unwrap();
        }
        assert!(all.record(ask(MAX_UNANSWERED, "alice")).is_err());
        all.record(ask(0, "alice")).unwrap();
        all.record(ask(0, "bob")).unwrap();
        all.answer("alice-0", false, 0).unwrap();
        all.record(ask(MAX_UNANSWERED, "alice")).unwrap();
    }

    #[test]
    fn denied_access_blocks_all_tenant_data() {
        // Scenario: Cluster admin access request denied
        let mut req = pending_request();
        req.deny().unwrap();
        assert_eq!(req.status, RequestStatus::Denied);
        assert!(
            !req.can_access("org-pharma"),
            "denied request must not grant access"
        );
        let audit = req.audit_event();
        assert_eq!(audit.event_type, "access_request_denied");
    }

    #[test]
    fn tenant_admin_cannot_access_other_tenant() {
        // Scenario: Tenant admin cannot access other tenant's data
        assert!(check_tenant_isolation("org-pharma", "org-pharma").is_ok());
        let err = check_tenant_isolation("org-pharma", "org-biotech");
        assert!(err.is_err());
        let msg = err.unwrap_err().to_string();
        assert!(
            msg.contains("tenant isolation"),
            "error should mention isolation: {msg}"
        );
    }
}
