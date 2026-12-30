//! Workflow table — tracks active workflows per workload.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use kiseki_common::advisory::{
    HintBounds, HintBudget, InForce, PhaseId, Priority, WorkflowRef, WorkloadProfile,
};
use kiseki_common::advisory_policy_kernel::{uniform_scope_error_code, workflow_ttl_is_expired};
use kiseki_common::ids::OrgId;
use tokio::time::Instant;

use crate::error::AdvisoryError;
use crate::rules::RulesSlot;

/// Whose a workflow is, and until when it lives (ADR-021 §12 D4, D7).
#[derive(Clone, Copy, Debug, Default)]
pub struct Life {
    /// The tenant that declared it. Without TLS there are none, and it is everybody's.
    pub owner: Option<OrgId>,
    /// When it was declared.
    pub since: Option<Instant>,
    /// For how long it lives from then on. 0: until somebody ends it.
    pub ttl: Duration,
    /// How often the service had been switched off then (ADR-021 §14 D3).
    pub times_disabled: [u64; 2],
}

impl Life {
    /// Whether `caller` has it at `now`.
    #[must_use]
    pub fn is_of(&self, caller: Option<OrgId>, now: Instant) -> bool {
        self.owner.is_none_or(|owner| caller == Some(owner)) && !self.is_over(now)
    }

    /// Whether `caller` may hear of this workflow, if it is one at all. That it is not the caller's is
    /// answered as if there were none (I-WA6).
    fn is_theirs(life: Option<&Self>, caller: Option<OrgId>, now: Instant) -> bool {
        let owns = life.is_some_and(|life| life.is_of(caller, now));
        uniform_scope_error_code(life.is_some(), owns) == 0
    }

    /// Whether it goes on by what `holds` now for its owner: the service is not switched off, and
    /// was not since it was declared.
    #[must_use]
    pub fn goes_on(&self, holds: &InForce) -> bool {
        holds.state.allows_hints() && holds.times_disabled == self.times_disabled
    }

    /// As [`Self::goes_on`]. Who cannot tell what holds serves nobody.
    fn is_served(&self, rules: &RulesSlot) -> bool {
        rules
            .of(self.owner)
            .is_some_and(|holds| self.goes_on(&holds))
    }

    /// Whether its time is over.
    #[must_use]
    pub fn is_over(&self, now: Instant) -> bool {
        let ms = |time: Duration| u64::try_from(time.as_millis()).unwrap_or(u64::MAX);
        self.since.is_some_and(|since| {
            // Any unit does, if it is the same.
            workflow_ttl_is_expired(ms(self.ttl), ms(now.duration_since(since)))
        })
    }
}

/// How many phases a workflow remembers.
const HISTORY: usize = 10;

/// A single active workflow entry.
#[derive(Clone, Debug)]
pub struct WorkflowEntry {
    /// Opaque workflow reference.
    pub workflow_ref: WorkflowRef,
    /// Workload profile declared at creation.
    pub profile: WorkloadProfile,
    /// Current phase (monotonically increasing, I-WA13).
    pub current_phase: PhaseId,
    /// Phase history (last K phases).
    pub phase_history: Vec<PhaseId>,
    /// Max phases to retain in history.
    max_history: usize,
    /// Whether this workflow has been ended.
    pub ended: bool,
    /// End reason (if ended).
    pub end_reason: Option<String>,
    /// Count of evicted phases (for ring eviction tracking).
    pub evicted_phase_count: u64,
    /// What its hints may ask for: as the policy was when it was declared, or when its phase began
    /// (I-WA18).
    pub bounds: HintBounds,
    /// The highest priority that it hinted in this phase.
    pub class: Option<Priority>,
    /// Whose it is, and until when.
    pub life: Life,
    /// Something about it is being recorded that takes effect then: until that is done, its time
    /// does not end it.
    pub held: bool,
}

impl WorkflowEntry {
    /// Create a new workflow entry.
    #[must_use]
    pub fn new(
        workflow_ref: WorkflowRef,
        profile: WorkloadProfile,
        initial_phase: PhaseId,
        max_history: usize,
    ) -> Self {
        Self {
            workflow_ref,
            profile,
            current_phase: initial_phase,
            phase_history: vec![initial_phase],
            max_history,
            ended: false,
            end_reason: None,
            evicted_phase_count: 0,
            bounds: HintBounds::default(),
            class: None,
            life: Life::default(),
            held: false,
        }
    }

    /// Takes a hint for `priority`, if that is allowed in this phase (I-WA14).
    ///
    /// # Errors
    /// It is above the highest.
    pub fn hint_priority(&mut self, priority: Priority) -> Result<(), AdvisoryError> {
        if !self.bounds.allows(self.profile, Some(priority)) {
            return Err(AdvisoryError::PriorityNotAllowed);
        }
        self.class = self.class.max(Some(priority));
        Ok(())
    }

    /// Whether its next phase may begin by what `bounds` say now (I-WA18).
    ///
    /// # Errors
    /// Its profile, or a priority that it hinted in this phase, is not allowed any more.
    pub fn may_go_on(&self, bounds: &HintBounds) -> Result<(), AdvisoryError> {
        if bounds.allows(self.profile, self.class) {
            Ok(())
        } else if bounds.profiles.has(self.profile) {
            Err(AdvisoryError::PriorityRevoked)
        } else {
            Err(AdvisoryError::ProfileRevoked)
        }
    }

    /// Begins `next`, a later phase, under `bounds`.
    ///
    /// # Errors
    /// It is not a later one.
    pub fn begin_phase(&mut self, next: PhaseId, bounds: HintBounds) -> Result<(), AdvisoryError> {
        self.advance_phase(next)?;
        self.bounds = bounds;
        self.class = None;
        Ok(())
    }

    /// End this workflow with a reason.
    pub fn end(&mut self, reason: &str) {
        self.ended = true;
        self.end_reason = Some(reason.to_owned());
    }

    /// How many phases it has had.
    #[must_use]
    pub fn phases(&self) -> u64 {
        self.evicted_phase_count + self.phase_history.len() as u64
    }

    /// Advance to a new phase. Must be strictly greater than current (I-WA13).
    pub fn advance_phase(&mut self, new_phase: PhaseId) -> Result<(), AdvisoryError> {
        if !kiseki_common::advisory_policy_kernel::phase_advance_is_monotonic(
            self.current_phase.0,
            new_phase.0,
        ) {
            return Err(AdvisoryError::PhaseNotMonotonic {
                current: self.current_phase.0,
                requested: new_phase.0,
            });
        }
        self.current_phase = new_phase;
        self.phase_history.push(new_phase);
        if kiseki_common::advisory_policy_kernel::phase_ring_should_evict(
            self.phase_history.len() as u64,
            self.max_history as u64,
        ) {
            self.phase_history.remove(0);
            self.evicted_phase_count += 1;
        }
        Ok(())
    }
}

/// Whose the workflows are, for the data path: a copy that is replaced as a whole, so that a
/// write waits for nobody in the advisory service (ADR-021 §12 D8).
#[derive(Default)]
pub struct Known {
    lives: ArcSwap<HashMap<WorkflowRef, Life>>,
    rules: RulesSlot,
}

impl Known {
    /// Whether `caller` has this workflow now.
    #[must_use]
    pub fn is_of(&self, caller: Option<OrgId>, workflow_ref: &WorkflowRef) -> bool {
        let life = self.lives.load().get(workflow_ref).copied();
        let life = life.filter(|life| life.is_served(&self.rules));
        Life::is_theirs(life.as_ref(), caller, Instant::now())
    }
}

/// Table of active workflows indexed by `WorkflowRef`.
pub struct WorkflowTable {
    entries: HashMap<WorkflowRef, WorkflowEntry>,
    known: Arc<Known>,
}

impl WorkflowTable {
    /// Create an empty workflow table, for everybody and with the default budget.
    #[must_use]
    pub fn new() -> Self {
        Self::under(RulesSlot::fixed(HintBudget::default()))
    }

    /// Without workflows, and with what holds for tenants.
    #[must_use]
    pub fn under(rules: RulesSlot) -> Self {
        let lives = ArcSwap::default();
        Self {
            entries: HashMap::new(),
            known: Arc::new(Known { lives, rules }),
        }
    }

    /// What holds for tenants.
    #[must_use]
    pub fn rules(&self) -> RulesSlot {
        self.known.rules.clone()
    }

    /// The copy for the data path.
    #[must_use]
    pub fn known(&self) -> Arc<Known> {
        Arc::clone(&self.known)
    }

    /// Whoever has locked the table does this, so no older copy comes after a newer one.
    fn tell(&self) {
        let lives = self.entries.iter().map(|(of, entry)| (*of, entry.life));
        self.known.lives.store(Arc::new(lives.collect()));
    }

    /// The workflow, if `caller` has it at `now`. For one of another tenant the answer is that of
    /// one that is not there (I-WA6). It changes nothing.
    pub fn of(
        &mut self,
        caller: Option<OrgId>,
        workflow_ref: &WorkflowRef,
        now: Instant,
    ) -> Option<&mut WorkflowEntry> {
        let entry = self.entries.get_mut(workflow_ref);
        let entry = entry.filter(|entry| entry.life.is_served(&self.known.rules));
        let is_theirs = Life::is_theirs(entry.as_ref().map(|e| &e.life), caller, now);
        entry.filter(|_| is_theirs)
    }

    /// Those whose time is over, and marks them: whoever asked records their end.
    pub fn take_over(&mut self, now: Instant) -> Vec<(Option<OrgId>, WorkflowRef)> {
        self.take(|life| life.is_over(now))
    }

    /// As [`Self::take_over`], those that ended because the service was switched off. Who cannot tell ends none.
    pub fn take_switched_off(&mut self) -> Vec<(Option<OrgId>, WorkflowRef)> {
        let rules = self.rules();
        self.take(|life| {
            rules
                .of(life.owner)
                .is_some_and(|holds| !life.goes_on(&holds))
        })
    }

    fn take(&mut self, is_over: impl Fn(&Life) -> bool) -> Vec<(Option<OrgId>, WorkflowRef)> {
        let over = self.entries.values_mut();
        let over = over.filter(|entry| is_over(&entry.life) && !entry.held);
        over.map(|entry| {
            entry.held = true;
            (entry.life.owner, entry.workflow_ref)
        })
        .collect()
    }

    /// Declare a workflow of `life`.
    pub fn declare_for(
        &mut self,
        life: Life,
        workflow_ref: WorkflowRef,
        profile: WorkloadProfile,
        initial_phase: PhaseId,
        bounds: HintBounds,
    ) {
        // With its owner from the first moment on.
        let mut entry = WorkflowEntry::new(workflow_ref, profile, initial_phase, HISTORY);
        entry.life = life;
        entry.bounds = bounds;
        self.entries.insert(workflow_ref, entry);
        self.tell();
    }

    /// Declare a workflow that is everybody's and has no end. A server uses
    /// [`Self::declare_for`].
    #[tracing::instrument(skip(self, profile), fields(workflow_ref = ?workflow_ref, initial_phase = ?initial_phase))]
    pub fn declare(
        &mut self,
        workflow_ref: WorkflowRef,
        profile: WorkloadProfile,
        initial_phase: PhaseId,
    ) -> &WorkflowEntry {
        let entry = WorkflowEntry::new(workflow_ref, profile, initial_phase, HISTORY);
        self.entries.insert(workflow_ref, entry);
        self.tell();
        self.entries
            .get(&workflow_ref)
            .unwrap_or_else(|| unreachable!())
    }

    /// Get a workflow by ref.
    #[must_use]
    pub fn get(&self, workflow_ref: &WorkflowRef) -> Option<&WorkflowEntry> {
        self.entries.get(workflow_ref)
    }

    /// Get a mutable workflow by ref.
    pub fn get_mut(&mut self, workflow_ref: &WorkflowRef) -> Option<&mut WorkflowEntry> {
        self.entries.get_mut(workflow_ref)
    }

    /// End a workflow (remove from table).
    #[tracing::instrument(skip(self), fields(workflow_ref = ?workflow_ref))]
    pub fn end(&mut self, workflow_ref: &WorkflowRef) -> bool {
        let was = self.entries.remove(workflow_ref).is_some();
        self.tell();
        was
    }

    /// Number of active workflows.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.entries.len()
    }
}

impl Default for WorkflowTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ref() -> WorkflowRef {
        WorkflowRef([0x01; 16])
    }

    /// It is over when more than its time has passed, and one without a time never is.
    #[test]
    fn a_workflow_lives_as_long_as_was_asked() {
        let since = Instant::now();
        let of = |ttl| Life {
            owner: None,
            since: Some(since),
            ttl: Duration::from_millis(ttl),
            times_disabled: [0; 2],
        };
        let after = |ms| since + Duration::from_millis(ms);
        assert!(!of(1500).is_over(after(1500)));
        assert!(of(1500).is_over(after(1501)));
        assert!(!of(0).is_over(after(u64::from(u32::MAX))));
        assert!(!Life::default().is_over(since));
    }

    /// Also those that its history has no room for any more (I-WA7).
    #[test]
    fn all_phases_count() {
        let mut entry = WorkflowEntry::new(test_ref(), WorkloadProfile::AiTraining, PhaseId(1), 2);
        for next in 2..=6 {
            entry.advance_phase(PhaseId(next)).expect("a later one");
        }
        assert_eq!(entry.phase_history.len(), 2);
        assert_eq!(entry.phases(), 6);
    }

    #[test]
    fn declare_and_get() {
        let mut table = WorkflowTable::new();
        table.declare(test_ref(), WorkloadProfile::AiTraining, PhaseId(1));

        let entry = table.get(&test_ref());
        assert!(entry.is_some());
        assert_eq!(
            entry.unwrap_or_else(|| unreachable!()).current_phase,
            PhaseId(1)
        );
    }

    #[test]
    fn phase_monotonicity() {
        let mut table = WorkflowTable::new();
        table.declare(test_ref(), WorkloadProfile::AiTraining, PhaseId(1));

        let entry = table.get_mut(&test_ref()).unwrap_or_else(|| unreachable!());

        // Forward advance succeeds.
        assert!(entry.advance_phase(PhaseId(2)).is_ok());
        assert!(entry.advance_phase(PhaseId(5)).is_ok());

        // Backward fails (I-WA13).
        assert!(entry.advance_phase(PhaseId(3)).is_err());

        // Same value fails.
        assert!(entry.advance_phase(PhaseId(5)).is_err());
    }

    #[test]
    fn end_workflow() {
        let mut table = WorkflowTable::new();
        table.declare(test_ref(), WorkloadProfile::AiTraining, PhaseId(1));
        assert_eq!(table.active_count(), 1);

        assert!(table.end(&test_ref()));
        assert_eq!(table.active_count(), 0);
        assert!(table.get(&test_ref()).is_none());
    }

    #[test]
    fn phase_monotonicity_forward_then_backward_rejected() {
        let mut entry = WorkflowEntry::new(test_ref(), WorkloadProfile::AiTraining, PhaseId(1), 10);

        // Advance 1 → 2 → 3 succeeds.
        assert!(entry.advance_phase(PhaseId(2)).is_ok());
        assert!(entry.advance_phase(PhaseId(3)).is_ok());
        assert_eq!(entry.current_phase, PhaseId(3));

        // Going backward to phase 1 is rejected (I-WA13).
        let err = entry.advance_phase(PhaseId(1));
        assert!(err.is_err());
        assert!(matches!(
            err.unwrap_err(),
            AdvisoryError::PhaseNotMonotonic {
                current: 3,
                requested: 1
            }
        ));
    }

    #[test]
    fn concurrent_phase_advance_serialized() {
        // Spawn 2 threads that both call advance_phase(6) on the same
        // WorkflowEntry (protected by Mutex). Exactly one must succeed
        // and the other must get PhaseNotMonotonic (since 6 == 6 after
        // the first advance, violating monotonicity).
        use std::sync::{Arc, Barrier, Mutex};

        let entry = Arc::new(Mutex::new(WorkflowEntry::new(
            test_ref(),
            WorkloadProfile::AiTraining,
            PhaseId(1),
            10,
        )));

        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();

        for _ in 0..2 {
            let entry = Arc::clone(&entry);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let mut e = entry.lock().unwrap();
                e.advance_phase(PhaseId(6))
            }));
        }

        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        let successes = results.iter().filter(|r| r.is_ok()).count();
        let failures = results.iter().filter(|r| r.is_err()).count();
        assert_eq!(successes, 1, "exactly one thread must succeed");
        assert_eq!(failures, 1, "exactly one thread must fail");

        // The failing result must be PhaseNotMonotonic.
        let err = results
            .into_iter()
            .find(std::result::Result::is_err)
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(
                err,
                AdvisoryError::PhaseNotMonotonic {
                    current: 6,
                    requested: 6
                }
            ),
            "expected PhaseNotMonotonic(6, 6), got {err:?}"
        );

        // Final phase must be 6.
        let e = entry.lock().unwrap();
        assert_eq!(e.current_phase, PhaseId(6));
    }

    #[test]
    fn phase_history_tracks_advances() {
        let mut entry = WorkflowEntry::new(test_ref(), WorkloadProfile::AiTraining, PhaseId(1), 10);

        entry
            .advance_phase(PhaseId(2))
            .unwrap_or_else(|_| unreachable!());
        entry
            .advance_phase(PhaseId(3))
            .unwrap_or_else(|_| unreachable!());

        assert_eq!(
            entry.phase_history,
            vec![PhaseId(1), PhaseId(2), PhaseId(3)]
        );
    }
}
