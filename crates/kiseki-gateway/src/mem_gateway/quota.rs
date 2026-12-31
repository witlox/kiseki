//! Whether a tenant may take more room (`I-T2`; ADR-025, amendment of 2026-12-30, Q3).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::room::{Room, Waiting};
use kiseki_control::tenant_policy_kernel::quota_op_admitted;

use super::InMemoryGateway;
use crate::error::GatewayError;

/// How long a node looks whether it is behind before it refuses.
const LOOK_FOR: Duration = Duration::from_secs(1);

/// How often it looks whether what is being stored has been.
const LOOK_EVERY: Duration = Duration::from_millis(20);

/// The least time from the end of one such look to the next, for a tenant.
const LOOK_PAUSE: Duration = Duration::from_secs(10);

/// What bounds how much a tenant has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CapacityTerms {
    /// The bytes of all together. 0: no limit.
    pub limit: u64,
    /// All of its namespaces.
    pub namespaces: Vec<NamespaceCapacity>,
}

/// One of [`CapacityTerms::namespaces`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NamespaceCapacity {
    /// Which.
    pub namespace: NamespaceId,
    /// The bytes that it may have. 0: no limit of its own.
    pub limit: u64,
    /// Whether a retention hold keeps what is replaced in it.
    pub held: bool,
}

/// What parts of uploads other nodes have (ADR-025, amendment of 2026-12-30, Q3).
#[async_trait::async_trait]
pub trait PartsElsewhere: Send + Sync {
    /// The bytes of those in each namespace that has some, as last heard.
    fn parts(&self) -> HashMap<NamespaceId, u64>;
    /// Ask all of them again.
    async fn ask(&self);
}

/// When a node looked whether it was behind, for each tenant that was to be refused.
#[derive(Default)]
pub(super) struct Looks(parking_lot::Mutex<HashMap<OrgId, Arc<LastLook>>>);

type LastLook = tokio::sync::Mutex<Option<Instant>>;

/// Whose turn it is to look whether what is being stored has been, for each tenant.
#[derive(Default)]
pub(super) struct Waits(parking_lot::Mutex<HashMap<OrgId, Arc<tokio::sync::Mutex<()>>>>);

/// By what was used up.
fn refused_total() -> &'static prometheus::IntCounterVec {
    static C: OnceLock<prometheus::IntCounterVec> = OnceLock::new();
    C.get_or_init(|| {
        prometheus::register_int_counter_vec!(
            "kiseki_quota_refused_total",
            "Requests that were refused because the tenant has, or did, what its quota allows",
            &["what"]
        )
        .expect("metric")
    })
}

/// `what` of a quota is used up, and a request was refused for it.
pub(crate) fn refused(what: &str) {
    refused_total().with_label_values(&[what]).inc();
}

/// A refusal by the quota goes into the records and the metric.
pub(crate) fn on_record(refused: &GatewayError) {
    if matches!(refused, GatewayError::QuotaExceeded) {
        crate::recording::over_quota();
        self::refused("capacity");
    }
}

/// Whether `more` bytes in `namespace` fit into what bounds the tenant.
fn admits(
    terms: &CapacityTerms,
    namespace: NamespaceId,
    more: u64,
    has: impl Fn(&NamespaceCapacity) -> Result<u64, GatewayError>,
) -> Result<bool, GatewayError> {
    let own = terms.namespaces.iter().find(|n| n.namespace == namespace);
    // Its creation is on its way to this node's copy of the control plane.
    let new = NamespaceCapacity {
        namespace,
        limit: 0,
        held: false,
    };
    let of = own.unwrap_or(&new);
    if of.limit != 0 && !quota_op_admitted(has(of)?, more, of.limit) {
        return Ok(false);
    }
    if terms.limit == 0 {
        return Ok(true);
    }
    let mut used = 0u64;
    let unlisted = own.is_none().then_some(&new);
    for of in terms.namespaces.iter().chain(unlisted) {
        used = used.saturating_add(has(of)?);
    }
    Ok(quota_op_admitted(used, more, terms.limit))
}

/// All that counts in one namespace.
fn has(
    store: &CompositionStore,
    elsewhere: &HashMap<NamespaceId, u64>,
    waits: &dyn Fn(NamespaceId) -> Waiting,
    of: &NamespaceCapacity,
) -> Result<u64, GatewayError> {
    let counts = store.counts(of.namespace);
    let counts = counts.map_err(|e| GatewayError::Upstream(e.to_string()))?;
    let replaced = if of.held { counts.replaced() } else { 0 };
    let waiting = waits(of.namespace);
    let others = elsewhere.get(&of.namespace).copied().unwrap_or(0);
    Ok([replaced, waiting.writes, waiting.parts, others]
        .into_iter()
        .fold(counts.there(), u64::saturating_add))
}

impl InMemoryGateway {
    /// Where the parts are that other nodes have. Once, when the server starts.
    pub fn set_parts_elsewhere(&self, elsewhere: Arc<dyn PartsElsewhere>) {
        let _ = self.parts_elsewhere.set(elsewhere);
    }

    /// What bounds how much `tenant` has. `None`: nothing does. The error: this node does not know.
    async fn capacity_of(&self, tenant: OrgId) -> Result<Option<Arc<CapacityTerms>>, String> {
        // The cluster's own tenant has the audit log.
        if tenant == OrgId::CLUSTER {
            return Ok(None);
        }
        let control = self
            .control_read
            .read()
            .lock_or_die("mem_gateway.control_read")
            .clone();
        let Some(control) = control else {
            return Ok(None);
        };
        control.capacity_of(tenant).await
    }

    /// Have `room` for something in `namespace` that is to be `len` bytes long, and was `stored`
    /// bytes long: for what it grows by, or for all of it where a retention hold keeps the old one.
    /// The caller makes sure that it takes the place of the old one, or of nothing.
    ///
    /// # Errors
    /// `QuotaExceeded`, which the caller puts [`on_record`]. `ServiceUnavailable`: this node does
    /// not know yet what holds.
    pub(super) async fn have_room(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        room: &Room,
        stored: u64,
        len: u64,
    ) -> Result<(), GatewayError> {
        let more = len.saturating_sub(stored);
        let terms = match self.capacity_of(tenant).await {
            Ok(Some(terms)) => terms,
            Err(e) if more > 0 => return Err(GatewayError::ServiceUnavailable(e)),
            Ok(None) | Err(_) => {
                room.at_least(more);
                return Ok(());
            }
        };
        let mut own = terms.namespaces.iter();
        let held = own.any(|n| n.namespace == namespace && n.held);
        let needs = if held { len } else { more };
        if self.fits(&terms, namespace, room, needs, true)? {
            return Ok(());
        }
        let deadline = Instant::now() + LOOK_FOR;
        self.look_again(tenant, &terms).await;
        if self.fits(&terms, namespace, room, needs, true)? {
            return Ok(());
        }
        // For a moment what is being stored counts twice, or beside what it replaces. If it would
        // fit without that, it waits. One at a time looks whether it does.
        let turn = Arc::clone(self.quota_waits.0.lock().entry(tenant).or_default());
        let mut waits = None;
        while self.fits(&terms, namespace, room, needs, false)? {
            if waits.is_none() {
                let turn = tokio::time::timeout_at(deadline.into(), turn.lock());
                waits = turn.await.ok();
            } else {
                tokio::time::sleep(LOOK_EVERY).await;
            }
            if self.fits(&terms, namespace, room, needs, true)? {
                return Ok(());
            }
            if waits.is_none() || Instant::now() >= deadline {
                break;
            }
        }
        Err(GatewayError::QuotaExceeded)
    }

    /// Whether `needs` bytes fit; then `room` has them. Without `writes` it is only looked whether
    /// they would if nothing were being stored.
    fn fits(
        &self,
        terms: &CapacityTerms,
        namespace: NamespaceId,
        room: &Room,
        needs: u64,
        writes: bool,
    ) -> Result<bool, GatewayError> {
        let elsewhere = self.parts_elsewhere.get().map(|e| e.parts());
        let elsewhere = elsewhere.unwrap_or_default();
        let mut judged = Ok(false);
        let had = room.have(needs, |more, waits| {
            let waits = |ns| {
                let mut waiting = waits(ns);
                if !writes {
                    waiting.writes = 0;
                }
                waiting
            };
            let has = |of: &_| has(&self.compositions, &elsewhere, &waits, of);
            judged = admits(terms, namespace, more, has);
            writes && matches!(judged, Ok(true))
        });
        Ok(had || judged?)
    }

    /// Before a tenant is refused: make sure that this node is not behind. One at a time, and
    /// all who come meanwhile go by what it finds. It is not worse if a shard does not answer: then the
    /// tenant is judged by what is here.
    async fn look_again(&self, tenant: OrgId, terms: &CapacityTerms) {
        let came = Instant::now();
        let last = Arc::clone(self.quota_looks.0.lock().entry(tenant).or_default());
        let mut last = last.lock().await;
        if last.is_some_and(|ended| ended >= came || ended.elapsed() < LOOK_PAUSE) {
            return;
        }
        let known = |n: &NamespaceCapacity| self.compositions.namespace(n.namespace);
        let namespaces = terms.namespaces.iter().filter_map(known);
        let shards = namespaces.flat_map(|ns| self.namespace_read_shards(&ns));
        let shards: HashSet<_> = shards.map(|(shard, _)| shard).collect();
        let deadline = Instant::now() + LOOK_FOR;
        let rows = async {
            let Some(log) = self.compositions.log() else {
                return;
            };
            let log = &log;
            let applied = shards.into_iter().map(|shard| async move {
                let barrier = || log.read_barrier(shard);
                let applied = self.await_applied(shard, deadline, "I-T2: usage", barrier);
                applied.await.is_ok()
            });
            let applied = futures::future::join_all(applied).await;
            let missing = applied.iter().filter(|ok| !**ok).count();
            if missing > 0 {
                tracing::warn!(missing, "quota: a tenant is judged by rows that may be old");
            }
        };
        let parts = async {
            if let Some(elsewhere) = self.parts_elsewhere.get() {
                let _ = tokio::time::timeout(LOOK_FOR, elsewhere.ask()).await;
            }
        };
        tokio::join!(rows, parts);
        self.compositions.give_up_expired_rooms();
        *last = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(id: u128, limit: u64) -> NamespaceCapacity {
        NamespaceCapacity {
            namespace: NamespaceId(uuid::Uuid::from_u128(id)),
            limit,
            held: false,
        }
    }

    /// Both limits hold, that of the tenant for all of its namespaces together.
    #[test]
    fn what_fits_is_judged_by_both_limits() {
        let each_has = |n: u64| move |_: &NamespaceCapacity| Ok(n);
        for (limit, own, has, more, fits) in [
            (0, 0, 1000, 1000, true),
            (0, 100, 90, 10, true),
            (0, 100, 90, 11, false),
            (100, 0, 40, 20, true),
            (100, 0, 40, 21, false),
            (100, 50, 45, 6, false),
            // Lowered below what is there.
            (100, 0, 60, 1, false),
        ] {
            let terms = CapacityTerms {
                limit,
                namespaces: vec![of(1, own), of(2, 0)],
            };
            let judged = admits(&terms, of(1, 0).namespace, more, each_has(has));
            assert_eq!(judged.unwrap(), fits, "{terms:?} {has} {more}");
        }
    }

    /// One that the control plane's copy here does not have yet counts too.
    #[test]
    fn a_new_namespace_does_not_get_around_the_limit() {
        let terms = CapacityTerms {
            limit: 100,
            namespaces: vec![of(1, 0)],
        };
        let has = |_: &NamespaceCapacity| Ok(45);
        assert!(admits(&terms, of(2, 0).namespace, 10, has).unwrap());
        assert!(!admits(&terms, of(2, 0).namespace, 11, has).unwrap());
    }
}
