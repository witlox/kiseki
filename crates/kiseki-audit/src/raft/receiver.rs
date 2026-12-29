//! The receiver of a tenant's pipeline gets the events of the tenant's own stream too (ADR-009 §8).
//!
//! It says up to which number it has them. The numbers of a stream never begin anew, and nothing
//! comes in before one that is there, so that is all there is to say.

use std::collections::BTreeMap;

use kiseki_common::ids::{NodeId, OrgId, SequenceNumber};
use serde::{Deserialize, Serialize};

use super::state_machine::{AuditSmInner, ShardKey};
use crate::event::AuditEvent;
use crate::operations::ledger::{Answer, Confirmed, UpTo, Waiting};

/// So many events are given at a time ...
pub const EVENTS_AT_ONCE: usize = 1000;
/// ... or so many bytes of text, but always one.
const BYTES_AT_ONCE: usize = 1 << 20;

/// An event as a tenant gets it: not by which node it came (D39d).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventTold {
    /// Its number in the stream.
    pub sequence: u64,
    /// When it happened, by the clock of the node where it did.
    pub at_ms: u64,
    /// What kind of event.
    pub kind: String,
    /// Who did it.
    pub actor: String,
    /// What it was.
    pub description: String,
}

/// Some events of a stream, and how far it is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsTold {
    /// In the order of their numbers.
    pub events: Vec<EventTold>,
    /// The receiver has those up to this one.
    pub confirmed: u64,
    /// The first that is still there, or the next one if there is none.
    pub first: u64,
    /// The last that the stream has had.
    pub last: u64,
    /// Before what time events may have left (`I-A8`). 0: none has.
    pub removed_before_ms: u64,
}

impl EventTold {
    fn new(event: &AuditEvent) -> Self {
        Self {
            sequence: event.sequence.0,
            at_ms: event.timestamp.wall.millis_since_epoch,
            kind: crate::raft_store::RaftAuditStore::event_type_to_str_pub(&event.event_type)
                .to_owned(),
            actor: event.actor.as_str().to_owned(),
            description: event.description.as_str().to_owned(),
        }
    }
}

fn size(event: &AuditEvent) -> usize {
    event.actor.as_str().len() + event.description.as_str().len()
}

impl AuditSmInner {
    /// The events of `tenant` after number `after`, or after the last that is confirmed, and
    /// `limit` at most.
    pub(crate) fn events_after(
        &self,
        tenant: OrgId,
        after: Option<u64>,
        limit: usize,
    ) -> EventsTold {
        let confirmed = self.operations.events_confirmed(tenant.0);
        let Some(stream) = self.shards.get(&ShardKey::Tenant(*tenant.0.as_bytes())) else {
            return EventsTold {
                confirmed,
                first: 1,
                ..EventsTold::default()
            };
        };
        let after = after.unwrap_or(confirmed);
        let from = stream.events.partition_point(|e| e.sequence.0 <= after);
        let mut bytes = 0;
        let fits = |(n, event): &(usize, &AuditEvent)| {
            bytes += size(event);
            *n == 0 || bytes <= BYTES_AT_ONCE
        };
        let some = stream.events[from..].iter().take(limit.min(EVENTS_AT_ONCE));
        let some = some.enumerate().take_while(fits);
        let first = stream.events.first().map(|e| e.sequence.0);
        EventsTold {
            events: some.map(|(_, event)| EventTold::new(event)).collect(),
            confirmed,
            first: first.unwrap_or(stream.tip.0.saturating_add(1)),
            last: stream.tip.0,
            removed_before_ms: stream.horizon_ms,
        }
    }

    /// For which nodes it holds what the receiver of the pipeline `generation` says, and whether
    /// it does for the events up to number `events`. The last is `false` if nothing of it is news.
    pub(crate) fn receives(
        &self,
        tenant: OrgId,
        generation: u64,
        of: &[UpTo],
        events: u64,
    ) -> (Vec<NodeId>, bool, bool) {
        let (nodes, is_news) = self.operations.holds(tenant, generation, of);
        let has = self.operations.events_confirmed(tenant.0);
        // The stream has to have got that far.
        let holds = self.operations.is_pipeline(tenant, generation)
            && SequenceNumber(events) <= self.tip(Some(tenant));
        (nodes, holds, is_news || holds && has < events)
    }

    /// The receiver of the pipeline `generation` has these.
    pub(super) fn received(
        &mut self,
        tenant: OrgId,
        generation: u64,
        of: &[UpTo],
        events: u64,
        by: &Confirmed,
    ) -> Answer {
        let (nodes, holds, _) = self.receives(tenant, generation, of, events);
        self.operations.confirm(tenant, generation, of, by);
        if holds {
            self.operations.confirm_events(tenant, events, by);
        }
        Answer::Received {
            nodes,
            events: holds,
        }
    }

    /// Of each tenant with a pipeline for whose receiver something waits. An event waits since the
    /// first mark after it: its own time is by the clock of one node.
    pub(crate) fn waiting(&self) -> Vec<Waiting> {
        let all = self.operations.waiting();
        let mut all: BTreeMap<_, _> = all.into_iter().map(|w| (w.tenant.0, w)).collect();
        for tenant in self.operations.with_receiver() {
            let Some(stream) = self.shards.get(&ShardKey::Tenant(*tenant.0.as_bytes())) else {
                continue;
            };
            let confirmed = SequenceNumber(self.operations.events_confirmed(tenant.0));
            let mark = stream.marks.iter().find(|mark| confirmed < mark.last);
            let Some(since_ms) = mark.map(|mark| mark.at_ms) else {
                continue;
            };
            let from = stream.events.partition_point(|e| e.sequence <= confirmed);
            let bytes: usize = stream.events[from..].iter().map(size).sum();
            let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
            let there = all.entry(tenant.0).or_insert(Waiting {
                tenant,
                bytes: 0,
                since_ms,
            });
            there.bytes = there.bytes.saturating_add(bytes);
            there.since_ms = there.since_ms.min(since_ms);
        }
        all.into_values().collect()
    }
}

#[cfg(test)]
mod tests;
