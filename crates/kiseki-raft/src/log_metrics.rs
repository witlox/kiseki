//! Prometheus metrics for the Raft-log durability barrier (#151, W6).
//!
//! Escalation `specs/escalations/2026-12-14-raft-flush-interval-is-an-unmeasured-fixed-tax.md`
//! measured a **3.7× throughput difference** between
//! `KISEKI_RAFT_FLUSH_INTERVAL_MS=100` and `=5` and then could not
//! attribute it, because the barrier had no metrics at all: the only
//! batch-size series in a live scrape were `kiseki_intent_*`, which
//! measure the *intent store*, not the Raft log. Three series close
//! that gap:
//!
//! | metric | answers |
//! |---|---|
//! | `kiseki_raft_log_barrier_entries` | did group commit actually amortise anything? |
//! | `kiseki_raft_log_barrier_duration_seconds` | what does one fsync cost here? |
//! | `kiseki_raft_log_barrier_total` | how often do barriers run, and do they fail? |
//!
//! `barrier_entries` is the load-bearing one. A distribution piled in
//! the `le=1` bucket means every barrier covers a single entry — the
//! interval is pure latency and is buying nothing, which is the
//! precondition for ADR-046 §L1's depth-gate rule to be worth
//! applying to this barrier.
//!
//! Same shape as [`crate::transport_metrics`]: the kiseki-server
//! runtime builds one [`RaftLogMetrics`], registers it with the global
//! registry, and threads the `Arc` in via
//! `FjallLogStore::with_log_metrics`. `None` is a no-op so tests and
//! library users are not forced to configure metrics.

use std::time::Duration;

use prometheus::{Histogram, HistogramOpts, IntCounterVec, Opts, Registry};

/// Outcome label values for `kiseki_raft_log_barrier_total`.
pub mod outcome {
    /// The barrier's `persist(SyncAll)` returned `Ok`.
    pub const OK: &str = "ok";
    /// The barrier failed. Persistently non-zero means the configured
    /// loss window in `docs/operations/durability.md` is not being
    /// honoured — entries are buffered but never made durable.
    pub const ERROR: &str = "error";
}

/// Metrics for the Raft-log durability barrier.
#[derive(Debug)]
pub struct RaftLogMetrics {
    /// Entries coalesced into one durability barrier. `1` means no
    /// amortisation: that barrier covered a single appended entry.
    pub barrier_entries: Histogram,
    /// Wall time of the barrier itself (`persist(SyncAll)` or the
    /// coalescer's merged flush) — the device's fsync cost.
    pub barrier_duration_seconds: Histogram,
    /// Barriers driven, by outcome.
    pub barrier_total: IntCounterVec,
}

impl RaftLogMetrics {
    /// Build the metric families and register them with `registry`.
    ///
    /// # Errors
    /// Propagates a duplicate-registration error from `registry`.
    pub fn register(registry: &Registry) -> prometheus::Result<Self> {
        // Entry-count buckets: the interesting question is "1 or
        // more than 1", then how much more. openraft's
        // `max_payload_entries` is 300, so cover past it.
        let barrier_entries = Histogram::with_opts(
            HistogramOpts::new(
                "kiseki_raft_log_barrier_entries",
                "Raft log entries coalesced into one durability barrier (#151 W6). \
             1 = no amortisation (the barrier covered a single entry); >1 = \
             group commit is doing its job. A distribution piled at le=1 means \
             KISEKI_RAFT_FLUSH_INTERVAL_MS is paying latency for no batching.",
            )
            .buckets(vec![
                1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 300.0, 1024.0,
            ]),
        )?;

        // Duration buckets: an NVMe fsync is ~50 µs (the figure
        // `FjallLogStore::append_batch`'s doc comment cites); a
        // contended shared journal is milliseconds.
        let barrier_duration_seconds = Histogram::with_opts(
            HistogramOpts::new(
                "kiseki_raft_log_barrier_duration_seconds",
                "Wall time of one Raft-log durability barrier (fsync).",
            )
            .buckets(vec![
                0.000_05, 0.000_1, 0.000_25, 0.000_5, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1,
                0.25,
            ]),
        )?;

        let barrier_total = IntCounterVec::new(
            Opts::new(
                "kiseki_raft_log_barrier_total",
                "Raft-log durability barriers driven, by outcome.",
            ),
            &["outcome"],
        )?;

        registry.register(Box::new(barrier_entries.clone()))?;
        registry.register(Box::new(barrier_duration_seconds.clone()))?;
        registry.register(Box::new(barrier_total.clone()))?;

        Ok(Self {
            barrier_entries,
            barrier_duration_seconds,
            barrier_total,
        })
    }

    /// Record one completed barrier.
    ///
    /// `entries` is the number of log entries appended since the
    /// previous barrier — i.e. what this fsync made durable. A barrier
    /// that covered nothing (`entries == 0`) records its duration and
    /// outcome but is left out of the entry histogram, so idle ticks
    /// do not drag the amortisation distribution toward zero.
    pub fn observe_barrier(&self, entries: u64, elapsed: Duration, ok: bool) {
        if entries > 0 {
            #[allow(clippy::cast_precision_loss)] // entry counts are small
            self.barrier_entries.observe(entries as f64);
        }
        self.barrier_duration_seconds.observe(elapsed.as_secs_f64());
        self.barrier_total
            .with_label_values(&[if ok { outcome::OK } else { outcome::ERROR }])
            .inc();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_three_families() {
        let r = Registry::new();
        let m = RaftLogMetrics::register(&r).expect("register");
        m.observe_barrier(4, Duration::from_micros(80), true);
        let names: Vec<String> = r
            .gather()
            .into_iter()
            .map(|f| f.name().to_owned())
            .collect();
        for want in [
            "kiseki_raft_log_barrier_entries",
            "kiseki_raft_log_barrier_duration_seconds",
            "kiseki_raft_log_barrier_total",
        ] {
            assert!(
                names.iter().any(|n| n == want),
                "missing {want} in {names:?}"
            );
        }
    }

    #[test]
    fn an_empty_barrier_is_counted_but_not_in_the_entry_histogram() {
        let r = Registry::new();
        let m = RaftLogMetrics::register(&r).expect("register");
        m.observe_barrier(0, Duration::from_micros(10), true);
        assert_eq!(
            m.barrier_entries.get_sample_count(),
            0,
            "an idle tick must not land in the amortisation distribution"
        );
        assert_eq!(m.barrier_duration_seconds.get_sample_count(), 1);
        assert_eq!(m.barrier_total.with_label_values(&[outcome::OK]).get(), 1);
    }

    #[test]
    fn a_failed_barrier_lands_on_the_error_label() {
        let r = Registry::new();
        let m = RaftLogMetrics::register(&r).expect("register");
        m.observe_barrier(2, Duration::from_millis(1), false);
        assert_eq!(
            m.barrier_total.with_label_values(&[outcome::ERROR]).get(),
            1
        );
        assert_eq!(m.barrier_total.with_label_values(&[outcome::OK]).get(), 0);
    }
}
