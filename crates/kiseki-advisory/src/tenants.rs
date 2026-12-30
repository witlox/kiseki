//! What each tenant may ask of the advisory service of a node (I-WA7, ADR-021 §12 D5). What one
//! tenant uses up no other one misses, except the calls that all tenants of the node may have
//! recorded in a second: the audit records of a node share one rate, and the data path needs it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use kiseki_common::advisory::WorkflowRef;
use kiseki_common::ids::OrgId;
use kiseki_common::locks::LockOrWarn;
use tokio::time::Instant;

use crate::budget::BudgetEnforcer;
use crate::counting::{Count, Hinted};
use crate::error::AdvisoryError;
use crate::rules::RulesSlot;
use crate::telemetry::BatchedAuditCounter;

/// So many a second, and so many at once.
#[derive(Clone, Copy, Debug)]
pub struct Rate {
    /// Each second.
    pub per_sec: u32,
    /// At once.
    pub burst: u32,
}

/// The limits of a node that nobody sets. What an admin sets is in [`crate::rules`].
#[derive(Clone, Debug)]
pub struct Limits {
    /// Of one tenant: calls that are recorded.
    pub recorded: Rate,
    /// Of all tenants: calls that are recorded.
    pub recorded_of_all: Rate,
    /// Of all tenants: ends of workflows whose time is over.
    pub ends_of_all: Rate,
    /// Of all tenants: ends of workflows and subscriptions because the service was switched off.
    /// Apart, because there can be many at once.
    pub switched_off_of_all: Rate,
    /// Of one tenant: calls about a workflow that it does not have, and refused advances.
    pub refused: Rate,
    /// Of one tenant: hints that are refused with a record. Apart, so that a job that asks for too
    /// much keeps no other call of its tenant out.
    pub refused_hints: Rate,
    /// Of one tenant: streams of hints at a time, over gRPC and TCP together.
    pub streams: u32,
}

impl Default for Limits {
    fn default() -> Self {
        let rate = |per_sec, burst| Rate { per_sec, burst };
        Self {
            recorded: rate(10, 20),
            // A fifth of what the audit log takes from a node (D32b).
            recorded_of_all: rate(200, 400),
            // No more than can be declared: so ends keep up, and calls do not hold them up.
            ends_of_all: rate(200, 200),
            switched_off_of_all: rate(200, 200),
            refused: rate(1, 10),
            refused_hints: rate(1, 10),
            streams: 64,
        }
    }
}

#[derive(Debug)]
struct Bucket {
    rate: Rate,
    left: f64,
    last: Instant,
}

impl Bucket {
    fn new(rate: Rate, now: Instant) -> Self {
        let left = f64::from(rate.burst);
        let last = now;
        Self { rate, left, last }
    }

    fn fill(&mut self, now: Instant) {
        let more = now.duration_since(self.last).as_secs_f64() * f64::from(self.rate.per_sec);
        self.left = (self.left + more).min(f64::from(self.rate.burst));
        // Whoever was faster to the lock may have a later time.
        self.last = self.last.max(now);
    }

    fn take(&mut self, now: Instant) -> bool {
        self.fill(now);
        let is_there = self.left >= 1.0;
        if is_there {
            self.left -= 1.0;
        }
        is_there
    }

    fn is_full(&mut self, now: Instant) -> bool {
        self.fill(now);
        self.left >= f64::from(self.rate.burst)
    }
}

struct Tenant {
    budget: BudgetEnforcer,
    recorded: Bucket,
    refused: Bucket,
    refused_hints: Bucket,
    subscriptions: u32,
    streams: u32,
    /// What became of its hints since [`Tenants::counted`]. Of its own workflows only, so they
    /// are not many.
    hints: HashMap<Option<WorkflowRef>, BatchedAuditCounter>,
    /// Calls that are recorded wait for each other.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// Places for the threads that look for what its hints name.
    lookups: Arc<tokio::sync::Semaphore>,
}

impl Tenant {
    fn is_unused(&mut self, now: Instant) -> bool {
        self.subscriptions == 0
            && self.streams == 0
            && self.hints.is_empty()
            && Arc::strong_count(&self.turn) == 1
            && Arc::strong_count(&self.lookups) == 1
            && self.budget.is_unused(now)
            && self.recorded.is_full(now)
            && self.refused.is_full(now)
            && self.refused_hints.is_full(now)
    }
}

struct Held {
    of_all: Bucket,
    ends: Bucket,
    switched_off: Bucket,
    tenants: HashMap<Option<OrgId>, Tenant>,
}

/// See the module. `None` is whoever asks without TLS.
pub struct Tenants {
    limits: Limits,
    rules: RulesSlot,
    held: Mutex<Held>,
    /// Changes and is asked only with `held` locked.
    closed: AtomicBool,
}

/// A hint that was taken out of its tenant's budget. If nobody says what became of it, because the
/// stream ended before, it counts as throttled.
#[must_use]
pub struct Charged<'a> {
    tenants: &'a Tenants,
    who: Option<OrgId>,
    of: Option<WorkflowRef>,
    is_counted: bool,
}

impl Charged<'_> {
    /// Counts it as what its client is told.
    ///
    /// # Errors
    /// The node stops, and counts it no more.
    pub fn settle(mut self, hinted: Hinted) -> Result<(), AdvisoryError> {
        self.is_counted = true;
        self.tenants.count(self.who, self.of, hinted)
    }
}

impl Drop for Charged<'_> {
    fn drop(&mut self) {
        if !self.is_counted {
            let _ = self.tenants.count(self.who, self.of, Hinted::Throttled);
        }
    }
}

impl Tenants {
    /// With nothing used.
    #[must_use]
    pub fn new(limits: Limits, rules: RulesSlot) -> Arc<Self> {
        let of_all = Bucket::new(limits.recorded_of_all, Instant::now());
        let ends = Bucket::new(limits.ends_of_all, Instant::now());
        let switched_off = Bucket::new(limits.switched_off_of_all, Instant::now());
        let tenants = HashMap::new();
        let held = Mutex::new(Held {
            of_all,
            ends,
            switched_off,
            tenants,
        });
        let closed = AtomicBool::new(false);
        Arc::new(Self {
            limits,
            rules,
            held,
            closed,
        })
    }

    fn with<T>(&self, who: Option<OrgId>, f: impl FnOnce(&mut Tenant, &mut Bucket) -> T) -> T {
        let now = Instant::now();
        let holds = self.rules.of(who);
        let mut held = self.held.lock().lock_or_warn("advisory.tenants");
        let Held {
            of_all, tenants, ..
        } = &mut *held;
        if !tenants.contains_key(&who) {
            tenants.retain(|_, tenant| !tenant.is_unused(now));
        }
        let tenant = tenants.entry(who).or_insert_with(|| Tenant {
            budget: BudgetEnforcer::new(holds.unwrap_or_default().budget),
            recorded: Bucket::new(self.limits.recorded, now),
            refused: Bucket::new(self.limits.refused, now),
            refused_hints: Bucket::new(self.limits.refused_hints, now),
            subscriptions: 0,
            streams: 0,
            hints: HashMap::new(),
            turn: Arc::default(),
            lookups: Arc::new(tokio::sync::Semaphore::new(crate::bounds::LOOKUPS)),
        });
        if let Some(holds) = holds {
            tenant.budget.set(holds.budget);
        }
        f(tenant, of_all)
    }

    /// Whether `who` may have one more call recorded now.
    #[must_use]
    pub fn may_record(&self, who: Option<OrgId>) -> bool {
        let now = Instant::now();
        self.with(who, |of, all| of.recorded.take(now) && all.take(now))
    }

    /// Whether one more end of a workflow may be recorded now. Its tenant does not ask for it, so
    /// it counts for the node only, and apart from what is asked for: neither holds the other up.
    #[must_use]
    pub fn may_end(&self) -> bool {
        let mut held = self.held.lock().lock_or_warn("advisory.tenants");
        held.ends.take(Instant::now())
    }

    /// As [`Self::may_end`], for what ends because the service was switched off.
    #[must_use]
    pub fn may_end_switched_off(&self) -> bool {
        let mut held = self.held.lock().lock_or_warn("advisory.tenants");
        held.switched_off.take(Instant::now())
    }

    /// What holds for tenants.
    #[must_use]
    pub fn rules(&self) -> &RulesSlot {
        &self.rules
    }

    /// Whether `who` may be told once more, with a record, that something is not so.
    #[must_use]
    pub fn may_be_refused(&self, who: Option<OrgId>) -> bool {
        self.with(who, |of, _| of.refused.take(Instant::now()))
    }

    /// Whether one more hint of `who` may be refused with a record.
    #[must_use]
    pub fn may_refuse_hint(&self, who: Option<OrgId>) -> bool {
        let now = Instant::now();
        self.with(who, |of, all| of.refused_hints.take(now) && all.take(now))
    }

    /// The places of `who` for threads that look for what a hint names.
    pub(crate) fn lookups(&self, who: Option<OrgId>) -> Arc<tokio::sync::Semaphore> {
        self.with(who, |of, _| Arc::clone(&of.lookups))
    }

    /// The turn of `who`, to wait for.
    #[must_use]
    pub fn turn(&self, who: Option<OrgId>) -> Arc<tokio::sync::Mutex<()>> {
        self.with(who, |of, _| Arc::clone(&of.turn))
    }

    /// One hint of `who`, `judged` as it is. It is counted, whatever becomes of it.
    /// `of` is a workflow of `who`, if the hint names one, and `prefetch` how many bytes it says it
    /// will read.
    ///
    /// # Errors
    /// As it was judged, or those of [`Self::charge`].
    pub fn hint(
        &self,
        who: Option<OrgId>,
        of: Option<WorkflowRef>,
        judged: Result<(), AdvisoryError>,
        prefetch: u64,
    ) -> Result<(), AdvisoryError> {
        let charged = self.charge(who, of, prefetch)?;
        let hinted = if judged.is_ok() {
            Hinted::Accepted
        } else {
            Hinted::Invalid
        };
        charged.settle(hinted)?;
        judged
    }

    /// Takes a hint out of the budget of `who`, before anybody looks at what it asks for. It is
    /// counted in any case.
    ///
    /// # Errors
    /// The tenant's hints or prefetches of this second are used up, or the node stops.
    pub fn charge(
        &self,
        who: Option<OrgId>,
        of: Option<WorkflowRef>,
        prefetch: u64,
    ) -> Result<Charged<'_>, AdvisoryError> {
        self.with(who, |tenant, _| {
            if self.closed.load(Ordering::Relaxed) {
                return Err(AdvisoryError::Stopping);
            }
            let budget = tenant.budget.at(Instant::now());
            let taken = budget.try_hint();
            let taken = taken.and_then(|()| budget.try_prefetch(prefetch));
            if taken.is_err() {
                let counted = tenant.hints.entry(of).or_default();
                counted.add(Hinted::Throttled);
            }
            taken
        })?;
        Ok(Charged {
            tenants: self,
            who,
            of,
            is_counted: false,
        })
    }

    /// Counts one, if the node does not stop.
    fn count(
        &self,
        who: Option<OrgId>,
        of: Option<WorkflowRef>,
        hinted: Hinted,
    ) -> Result<(), AdvisoryError> {
        self.with(who, |tenant, _| {
            if self.closed.load(Ordering::Relaxed) {
                return Err(AdvisoryError::Stopping);
            }
            tenant.hints.entry(of).or_default().add(hinted);
            Ok(())
        })
    }

    /// `who` sent something that is no hint. `of` as in [`Self::hint`].
    pub fn no_hint(&self, who: Option<OrgId>, of: Option<WorkflowRef>) {
        self.with(who, |tenant, _| {
            if !self.closed.load(Ordering::Relaxed) {
                tenant.hints.entry(of).or_default().add(Hinted::Invalid);
            }
        });
    }

    /// The hints of all tenants since the last call, each counted once.
    #[must_use]
    pub fn counted(&self) -> Vec<Count> {
        Self::drained(&mut self.held.lock().lock_or_warn("advisory.tenants"))
    }

    /// The last ones. From now on no hint is taken, so none is told that it was and then not
    /// counted.
    #[must_use]
    pub fn close(&self) -> Vec<Count> {
        let mut held = self.held.lock().lock_or_warn("advisory.tenants");
        self.closed.store(true, Ordering::Relaxed);
        Self::drained(&mut held)
    }

    fn drained(held: &mut Held) -> Vec<Count> {
        let mut all = Vec::new();
        for (who, tenant) in &mut held.tenants {
            for (of, mut counter) in tenant.hints.drain() {
                all.extend(counter.flush().map(|(hinted, number)| Count {
                    who: *who,
                    of,
                    hinted,
                    number,
                }));
            }
        }
        all
    }

    /// A place for one more workflow of `who`.
    ///
    /// # Errors
    /// It has as many as it gets, or declared too many in this second.
    pub fn declare(self: &Arc<Self>, who: Option<OrgId>) -> Result<Place, AdvisoryError> {
        self.with(who, |of, _| of.budget.at(Instant::now()).try_declare())?;
        let tenants = Arc::clone(self);
        let what = Some(What::Workflow);
        Ok(Place { tenants, who, what })
    }

    /// A place for one more subscription of `who`, if there is one.
    #[must_use]
    pub fn subscribe(self: &Arc<Self>, who: Option<OrgId>) -> Option<Place> {
        let is_free = self.with(who, |of, _| {
            let most = of.budget.at(Instant::now()).budget().subscriptions;
            let is_free = of.subscriptions < most;
            of.subscriptions += u32::from(is_free);
            is_free
        });
        let tenants = Arc::clone(self);
        let what = Some(What::Subscription);
        // Not `then_some`: a place that is made and dropped gives one back.
        is_free.then(|| Place { tenants, who, what })
    }

    /// A place for one more stream of hints of `who`, if there is one.
    #[must_use]
    pub fn stream(self: &Arc<Self>, who: Option<OrgId>) -> Option<Place> {
        let most = self.limits.streams;
        let is_free = self.with(who, |of, _| {
            let is_free = of.streams < most;
            of.streams += u32::from(is_free);
            is_free
        });
        let tenants = Arc::clone(self);
        let what = Some(What::Stream);
        is_free.then(|| Place { tenants, who, what })
    }

    /// A workflow of `who` is gone, and its place is free.
    pub fn is_gone(&self, who: Option<OrgId>) {
        self.with(who, |of, _| of.budget.release_workflow());
    }

    /// Workflows of all tenants.
    #[must_use]
    pub fn workflows(&self) -> u32 {
        let held = self.held.lock().lock_or_warn("advisory.tenants");
        held.tenants
            .values()
            .map(|of| of.budget.active_workflows())
            .sum()
    }

    /// Those that have a subscription.
    #[must_use]
    pub fn subscribed(&self) -> Vec<OrgId> {
        let held = self.held.lock().lock_or_warn("advisory.tenants");
        let of = held.tenants.iter().filter(|(_, of)| of.subscriptions > 0);
        of.filter_map(|(who, _)| *who).collect()
    }

    /// How many tenants it remembers.
    #[must_use]
    pub fn remembered(&self) -> usize {
        let held = self.held.lock().lock_or_warn("advisory.tenants");
        held.tenants.len()
    }
}

#[derive(Clone, Copy)]
enum What {
    Workflow,
    Subscription,
    Stream,
}

/// A place that is free again when this is dropped.
#[must_use]
pub struct Place {
    tenants: Arc<Tenants>,
    who: Option<OrgId>,
    /// `None`: it stays taken.
    what: Option<What>,
}

impl Place {
    /// It stays taken, until [`Tenants::is_gone`].
    pub fn keep(mut self) {
        self.what = None;
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        match self.what {
            Some(What::Workflow) => self.tenants.is_gone(self.who),
            Some(What::Subscription) => self.tenants.with(self.who, |of, _| {
                of.subscriptions = of.subscriptions.saturating_sub(1);
            }),
            Some(What::Stream) => self.tenants.with(self.who, |of, _| {
                of.streams = of.streams.saturating_sub(1);
            }),
            None => {}
        }
    }
}
