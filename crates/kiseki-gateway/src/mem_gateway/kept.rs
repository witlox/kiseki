//! Where HIPAA applies, what a tenant ends stays for six years (ADR-010, amendment of
//! 2027-01-01): a delete takes the name, and the row keeps all that it references (`I-C2`).

use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_composition::node::NamedChange;
use kiseki_composition::rights::RightsNote;
use kiseki_composition::Composition;

use super::{name_error, wall_clock_ms, InMemoryGateway};
use crate::error::GatewayError;
use crate::logged_change::LoggedChange;

/// Six years (T1), leap days included. As long as the audit log has its own events (`I-A8`).
pub const KEPT: Duration = Duration::from_secs(2192 * 24 * 3600);

/// The time that the nodes have together, in milliseconds since 1970. `None`: this one has not
/// heard from the others.
pub type ClusterClock = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// Clocks that differ by no more are taken to say the same.
const SAME_TIME_MS: u64 = 1_000;

/// When what ended at `ended_ms` may leave, in milliseconds since 1970.
pub(super) fn kept_until_ms(ended_ms: u64) -> u64 {
    ended_ms.saturating_add(u64::try_from(KEPT.as_millis()).unwrap_or(u64::MAX))
}

impl InMemoryGateway {
    /// Whether what `tenant` ends in `namespace` stays. So it is where this node does not know the
    /// namespace. The caller has waited for the control plane as of now.
    pub(super) async fn keeps_what_ends(&self, namespace: NamespaceId, tenant: OrgId) -> bool {
        // The audit log is the cluster's own, and has its own rule.
        if tenant == OrgId::CLUSTER {
            return false;
        }
        let control = self
            .control_read
            .read()
            .lock_or_die("mem_gateway.control_read")
            .clone();
        let here = self.compositions.namespace(namespace);
        Self::staleness_terms(control.as_ref(), here.as_ref())
            .await
            .has_hipaa
    }

    /// What the clocks of the nodes say together: see [`Self::time_of_change`].
    pub fn set_cluster_clock(&self, clock: ClusterClock) {
        let _ = self.cluster_clock.set(clock);
    }

    /// When a change that is made now is made (T5). Six years can be counted from it, so it is this
    /// node's clock only while that is about what the clocks of the nodes say together, and never a
    /// time from behind what the shards have settled.
    ///
    /// # Errors
    /// `ServiceUnavailable`: what ends has to stay, and no other node has told its time.
    pub(super) async fn time_of_change(
        &self,
        namespace: NamespaceId,
        tenant: OrgId,
    ) -> Result<u64, GatewayError> {
        let here = self.ingress_ms();
        let Some(clock) = self.cluster_clock.get() else {
            return Ok(here);
        };
        match clock() {
            Some(theirs) if theirs.abs_diff(wall_clock_ms()) > SAME_TIME_MS => {
                Ok(theirs.max(self.settled_ms()))
            }
            None if self.keeps_what_ends(namespace, tenant).await => {
                Err(GatewayError::ServiceUnavailable(
                    "HIPAA applies here, and this node does not know the time of the others yet"
                        .into(),
                ))
            }
            _ => Ok(here),
        }
    }

    /// `rights`, and when the write was made if the time that its Create has is too early.
    pub(super) async fn with_time(
        &self,
        (namespace, tenant): (NamespaceId, OrgId),
        mut rights: RightsNote,
    ) -> Result<RightsNote, GatewayError> {
        let now = self.time_of_change(namespace, tenant).await?;
        rights.at_ms = (now > wall_clock_ms()).then_some(now);
        Ok(rights)
    }

    /// The entry after which `row` has no name, and stays. `change` is its id, the same each time
    /// that it is sent, and `at_ms` when it was made.
    pub(super) fn end_of(
        &self,
        row: &Composition,
        (change, at_ms): (uuid::Uuid, u64),
    ) -> Result<LoggedChange, GatewayError> {
        let named = NamedChange {
            id: change,
            namespace_id: row.namespace_id,
            file: row.id,
            // So it is about this object, whatever its name is.
            name: String::new(),
            to: None,
        };
        let note = RightsNote {
            at_ms: Some(at_ms),
            stays: true,
            ..RightsNote::default()
        };
        let payload = kiseki_composition::encode_named_change(&named, &note);
        Ok(LoggedChange {
            payload: payload.map_err(|e| name_error(&e))?,
            named: Some(change),
            ..self.delete_of(row)?
        })
    }
}
