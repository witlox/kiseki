//! Workflow table — tracks active workflows per workload.

use std::collections::HashMap;

use kiseki_common::advisory::{PhaseId, Priority, WorkflowRef, WorkloadProfile};

use crate::error::AdvisoryError;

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
    /// TTL in seconds (0 = no TTL).
    pub ttl_seconds: u64,
    /// Whether this workflow has been ended.
    pub ended: bool,
    /// End reason (if ended).
    pub end_reason: Option<String>,
    /// Count of evicted phases (for ring eviction tracking).
    pub evicted_phase_count: u64,
    /// Snapshotted priority at declare time.
    pub snapshotted_priority: Option<Priority>,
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
            ttl_seconds: 0,
            ended: false,
            end_reason: None,
            evicted_phase_count: 0,
            snapshotted_priority: None,
        }
    }

    /// Create with TTL.
    #[must_use]
    pub fn with_ttl(mut self, ttl_seconds: u64) -> Self {
        self.ttl_seconds = ttl_seconds;
        self
    }

    /// Create with snapshotted priority.
    #[must_use]
    pub fn with_priority(mut self, priority: Priority) -> Self {
        self.snapshotted_priority = Some(priority);
        self
    }

    /// End this workflow with a reason.
    pub fn end(&mut self, reason: &str) {
        self.ended = true;
        self.end_reason = Some(reason.to_owned());
    }

    /// Check TTL expiry. Returns true if expired.
    #[must_use]
    pub fn is_ttl_expired(&self, elapsed_seconds: u64) -> bool {
        kiseki_common::advisory_policy_kernel::workflow_ttl_is_expired(
            self.ttl_seconds,
            elapsed_seconds,
        )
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

/// Table of active workflows indexed by `WorkflowRef`.
pub struct WorkflowTable {
    entries: HashMap<WorkflowRef, WorkflowEntry>,
}

impl WorkflowTable {
    /// Create an empty workflow table.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// Declare a new workflow.
    #[tracing::instrument(skip(self, profile), fields(workflow_ref = ?workflow_ref, initial_phase = ?initial_phase))]
    pub fn declare(
        &mut self,
        workflow_ref: WorkflowRef,
        profile: WorkloadProfile,
        initial_phase: PhaseId,
    ) -> &WorkflowEntry {
        let entry = WorkflowEntry::new(workflow_ref, profile, initial_phase, 10);
        self.entries.insert(workflow_ref, entry);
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
        self.entries.remove(workflow_ref).is_some()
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
