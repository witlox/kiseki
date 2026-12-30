//! Token-bucket budget enforcement per workload.
//!
//! Rate-limits advisory operations (hints/sec, declare/sec) to prevent
//! a single workload from overwhelming the advisory subsystem.

use std::time::Duration;

use tokio::time::Instant;

use crate::error::AdvisoryError;

pub use kiseki_common::advisory::HintBudget as BudgetConfig;

/// Token-bucket enforcer for a single workload.
pub struct BudgetEnforcer {
    config: BudgetConfig,
    /// The budget of the next window.
    next: BudgetConfig,
    /// Hints consumed in the current window.
    hints_this_window: u32,
    /// Bytes of prefetches declared in the current window.
    prefetched_this_window: u64,
    /// Workflows declared in the current window.
    declares_this_window: u32,
    /// When the window began.
    window: Option<Instant>,
    /// Active workflow count.
    active_workflows: u32,
}

/// Workflows that one tenant may declare in a second (I-WA17).
pub const DECLARES_PER_SEC: u32 = 10;

impl BudgetEnforcer {
    /// Create a new enforcer with the given budget.
    #[must_use]
    pub fn new(config: BudgetConfig) -> Self {
        Self {
            config,
            next: config,
            hints_this_window: 0,
            prefetched_this_window: 0,
            declares_this_window: 0,
            window: None,
            active_workflows: 0,
        }
    }

    /// Try to consume a hint token. Returns `Err` if budget exceeded.
    pub fn try_hint(&mut self) -> Result<(), AdvisoryError> {
        if !crate::telemetry_budget_kernel::hint_token_admitted(
            self.hints_this_window,
            self.config.hints_per_sec,
        ) {
            return Err(AdvisoryError::BudgetExceeded("hints/sec".into()));
        }
        self.hints_this_window += 1;
        Ok(())
    }

    /// Take `bytes` of the prefetches of this second. One that is larger than all of them is never
    /// taken.
    ///
    /// # Errors
    /// There are not so many left.
    pub fn try_prefetch(&mut self, bytes: u64) -> Result<(), AdvisoryError> {
        let all = self.prefetched_this_window.saturating_add(bytes);
        if all > self.config.prefetch_bytes_per_sec {
            return Err(AdvisoryError::PrefetchBudgetExceeded);
        }
        self.prefetched_this_window = all;
        Ok(())
    }

    /// From the next window on this is the budget (I-WA18).
    pub fn set(&mut self, config: BudgetConfig) {
        self.next = config;
    }

    /// Try to declare a new workflow. Returns `Err` if at capacity.
    pub fn try_declare(&mut self) -> Result<(), AdvisoryError> {
        if !crate::telemetry_budget_kernel::workflow_declare_admitted(
            self.declares_this_window,
            DECLARES_PER_SEC,
            self.active_workflows,
            self.config.max_concurrent_workflows,
        ) {
            return Err(
                if self.active_workflows < self.config.max_concurrent_workflows {
                    AdvisoryError::DeclareRateExceeded
                } else {
                    AdvisoryError::BudgetExceeded("concurrent workflows".into())
                },
            );
        }
        self.declares_this_window += 1;
        self.active_workflows += 1;
        Ok(())
    }

    /// Release a workflow slot (workflow ended or expired).
    pub fn release_workflow(&mut self) {
        self.active_workflows = self.active_workflows.saturating_sub(1);
    }

    /// Begin a new window.
    pub fn reset_window(&mut self) {
        self.config = self.next;
        self.hints_this_window = 0;
        self.prefetched_this_window = 0;
        self.declares_this_window = 0;
    }

    /// Begin a new window if the last one is a second old. Whoever counts asks this first.
    pub fn at(&mut self, now: Instant) -> &mut Self {
        let old = |from: Instant| now.duration_since(from) >= Duration::from_secs(1);
        if self.window.is_none_or(old) {
            self.window = Some(now);
            self.reset_window();
        }
        self
    }

    /// Whether nothing of it is used at `now`.
    pub fn is_unused(&mut self, now: Instant) -> bool {
        self.at(now);
        self.active_workflows == 0 && self.hints_this_window == 0 && self.declares_this_window == 0
    }

    /// What holds in this window.
    #[must_use]
    pub fn budget(&self) -> BudgetConfig {
        self.config
    }

    /// Current hint usage in this window.
    #[must_use]
    pub fn hints_used(&self) -> u32 {
        self.hints_this_window
    }

    /// Current active workflow count.
    #[must_use]
    pub fn active_workflows(&self) -> u32 {
        self.active_workflows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> BudgetConfig {
        BudgetConfig {
            hints_per_sec: 3,
            max_concurrent_workflows: 2,
            max_phases_per_workflow: 10,
            ..BudgetConfig::default()
        }
    }

    #[test]
    fn hint_budget_enforcement() {
        let mut enforcer = BudgetEnforcer::new(test_config());

        assert!(enforcer.try_hint().is_ok());
        assert!(enforcer.try_hint().is_ok());
        assert!(enforcer.try_hint().is_ok());
        // 4th hint exceeds budget.
        assert!(enforcer.try_hint().is_err());

        // Reset allows more.
        enforcer.reset_window();
        assert!(enforcer.try_hint().is_ok());
    }

    #[test]
    fn prefetches_of_a_second_add_up() {
        let mut enforcer = BudgetEnforcer::new(BudgetConfig {
            prefetch_bytes_per_sec: 1000,
            ..test_config()
        });
        assert!(enforcer.try_prefetch(600).is_ok());
        assert!(enforcer.try_prefetch(401).is_err());
        assert!(enforcer.try_prefetch(400).is_ok());
        assert!(enforcer.try_prefetch(1).is_err());
        enforcer.reset_window();
        assert!(enforcer.try_prefetch(1000).is_ok());
    }

    #[test]
    fn workflow_budget_enforcement() {
        let mut enforcer = BudgetEnforcer::new(test_config());

        assert!(enforcer.try_declare().is_ok());
        assert!(enforcer.try_declare().is_ok());
        // 3rd exceeds budget.
        assert!(enforcer.try_declare().is_err());

        // Release one, then can declare again.
        enforcer.release_workflow();
        assert!(enforcer.try_declare().is_ok());
    }

    #[test]
    fn budget_exceeded_returns_error_message() {
        let config = BudgetConfig {
            hints_per_sec: 1,
            max_concurrent_workflows: 1,
            max_phases_per_workflow: 10,
            ..BudgetConfig::default()
        };
        let mut enforcer = BudgetEnforcer::new(config);

        // First hint succeeds.
        assert!(enforcer.try_hint().is_ok());
        assert_eq!(enforcer.hints_used(), 1);

        // Second hint exceeds the budget of 1 hint/sec.
        let err = enforcer.try_hint().unwrap_err();
        assert!(
            matches!(err, AdvisoryError::BudgetExceeded(ref msg) if msg.contains("hints/sec")),
            "expected BudgetExceeded with hints/sec, got {err:?}"
        );
    }

    #[test]
    fn reset_window_clears_hint_counter() {
        let mut enforcer = BudgetEnforcer::new(test_config());

        // Fill the window.
        for _ in 0..3 {
            enforcer.try_hint().unwrap_or_else(|_| unreachable!());
        }
        assert_eq!(enforcer.hints_used(), 3);
        assert!(enforcer.try_hint().is_err());

        // Reset simulates a new 1-second window.
        enforcer.reset_window();
        assert_eq!(enforcer.hints_used(), 0);
        assert!(enforcer.try_hint().is_ok());
    }

    #[test]
    fn release_workflow_saturates_at_zero() {
        let mut enforcer = BudgetEnforcer::new(test_config());
        assert_eq!(enforcer.active_workflows(), 0);

        // Releasing with no active workflows should not underflow.
        enforcer.release_workflow();
        assert_eq!(enforcer.active_workflows(), 0);
    }
}
