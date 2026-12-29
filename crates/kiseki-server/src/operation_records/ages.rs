//! The audit group's own events leave the log when their time is over (`I-A8`, ADR-009 §8).
//! The group's leader looks what is due, and the group itself decides.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use kiseki_audit::operations::ship::NotTaken;
use kiseki_audit::raft::{Age, AppendFromError, EventsDue, OpenRaftAuditStore, Overdue, Stays};
use kiseki_common::ids::OrgId;
use tokio::time::Instant;

use super::running::now_ms;
use crate::cluster_control::current::{Current, MAX_AGE};

/// So many times [`EVENT_REMOVALS`](kiseki_audit::raft::EVENT_REMOVALS), and so many marks of a
/// stream, in a round at most.
const BATCHES: usize = 32;
const EVERY: Duration = Duration::from_secs(60);
/// When the admin hears of it that no mark is set.
const NO_MARK: Duration = Duration::from_secs(2 * 24 * 60 * 60);

/// In seconds since 1970. Both are 0 at a node that does not lead the group.
#[derive(Clone)]
pub struct Gauges {
    /// When the last mark was set.
    pub marked: prometheus::IntGauge,
    /// Since when the oldest event is past its time.
    pub overdue: prometheus::IntGauge,
}

/// What the leader does once a minute.
pub(super) struct Ages {
    /// Says to whom HIPAA applies. A server of one node has none, and sets no mark either.
    control: Arc<Current>,
    gauges: Option<Gauges>,
    marks: Marks,
    warned: bool,
    /// Of what, and why, the log of this node says that it stays.
    told: Option<Overdue>,
}

/// The last mark that this node knows of, and since when. By no clock that somebody can set: a wrong one
/// is what there is to be heard of.
struct Marks {
    last_ms: u64,
    since: Instant,
}

impl Marks {
    fn is_late(&mut self, last_ms: u64, now: Instant) -> bool {
        if self.last_ms != last_ms {
            (self.last_ms, self.since) = (last_ms, now);
        }
        now.duration_since(self.since) > NO_MARK
    }
}

impl Ages {
    pub fn new(control: Arc<Current>, gauges: Option<Gauges>) -> Self {
        Self {
            control,
            gauges,
            marks: Marks {
                last_ms: 0,
                since: Instant::now(),
            },
            warned: false,
            told: None,
        }
    }

    /// For as long as the process runs.
    pub async fn watch(mut self, group: Arc<OpenRaftAuditStore>) {
        loop {
            tokio::time::sleep(EVERY).await;
            self.round(&group).await;
        }
    }

    async fn round(&mut self, group: &OpenRaftAuditStore) {
        let hipaa = || async {
            let state = self.control.recent(MAX_AGE).await.ok()?;
            Some(state.hipaa_tenants().await)
        };
        let due = round(group, hipaa, now_ms()).await;
        let due = due.unwrap_or_else(|error| {
            tracing::warn!(%error, "old audit events are not removed now: tried again later");
            None
        });
        self.tell(due.as_ref());
        // Another node leads: it says so there.
        let is_late = due.is_some_and(|due| self.marks.is_late(due.last_mark_ms, Instant::now()));
        if is_late && !self.warned {
            tracing::warn!(
                "no audit event grows old, and none is removed: for two days the clock of the audit \
                 log's leader and those of most nodes that hand over records were never within a \
                 minute of each other. A node that was replaced has to be evicted"
            );
        }
        self.warned = is_late;
    }

    fn tell(&mut self, due: Option<&EventsDue>) {
        let overdue = due.and_then(|due| due.overdue);
        let what = |of: Option<Overdue>| of.map(|of| (of.of, of.why, of.by));
        if let Some(of) = overdue.filter(|_| what(overdue) != what(self.told)) {
            let whose = of.of.map(|tenant| tenant.0);
            let why = match of.why {
                Stays::Held => "somebody has a hold on audit records",
                Stays::Pipeline => "the receiver of the tenant's pipeline has not confirmed them: it does not come, or does not ask for events",
                Stays::No => "they are being removed, or it is not known now to whom HIPAA applies",
            };
            let by = of.by.map(|tenant| tenant.0);
            tracing::info!(tenant = ?whose, why, by = ?by, "audit events are there past their time");
        }
        self.told = overdue;
        let Some(gauges) = &self.gauges else { return };
        let seconds = |ms: u64| i64::try_from(ms / 1000).unwrap_or(i64::MAX);
        let marked = due.map_or(0, |due| seconds(due.last_mark_ms));
        gauges.marked.set(marked);
        let since = overdue.map_or(0, |overdue| seconds(overdue.since_ms));
        gauges.overdue.set(since);
    }
}

fn not_taken(error: &AppendFromError) -> Result<Option<EventsDue>, NotTaken> {
    match error {
        AppendFromError::NotLeader(_) => Ok(None),
        AppendFromError::Unavailable => Err(NotTaken("the audit group does not answer".into())),
    }
}

/// `hipaa` says to whom it applies, or `None` if nobody knows now, and then nothing is removed.
/// Gives what is due after it, or `None` if another node leads the group.
async fn round<F>(
    group: &OpenRaftAuditStore,
    hipaa: impl Fn() -> F,
    now_ms: u64,
) -> Result<Option<EventsDue>, NotTaken>
where
    F: Future<Output = Option<Vec<OrgId>>>,
{
    let mut batches = 0;
    loop {
        // Each time: a tag that comes meanwhile is not too late for what comes after it.
        let hipaa = hipaa().await;
        let due = group.events_due(now_ms, hipaa.as_deref().unwrap_or_default());
        let mut due = match due.await {
            Ok(due) => due,
            Err(error) => return not_taken(&error),
        };
        // First: what is removed after it is judged by it.
        let mut next = Vec::new();
        if !due.hipaa.is_empty() {
            next.push(Age::Hipaa(std::mem::take(&mut due.hipaa)));
        }
        if due.may_mark {
            next.push(Age::Mark { at_ms: now_ms });
        }
        if hipaa.is_some() {
            next.extend(due.removable.iter().copied().map(Age::Remove));
        }
        // Of each stream only the first mark can go, and then there may be another.
        if next.is_empty() || batches == BATCHES {
            return Ok(Some(due));
        }
        batches += 1;
        for age in next {
            let removed = match &age {
                Age::Remove(remove) => Some(*remove),
                _ => None,
            };
            match group.age(age).await {
                Ok(done) => {
                    if let Some(remove) = removed.filter(|_| done) {
                        tracing::info!(
                            tenant = ?remove.of.map(|t| t.0),
                            to_ms = remove.to_ms,
                            "old audit events were removed: their time was over"
                        );
                    }
                }
                Err(error) => return not_taken(&error),
            }
        }
    }
}

#[cfg(test)]
mod tests;
