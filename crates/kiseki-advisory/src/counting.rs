//! Hints are not recorded one by one: their number is, by the second (I-WA8, ADR-021 §13).
//!
//! The records go where those of the tenant's other operations go. The tenant's admin reads them
//! there, and they take no part of the rate that the audit events of a node share.

use std::sync::{Arc, OnceLock};

use kiseki_audit::operations::record::{Operation, Outcome, Surface, Who};
use kiseki_audit::operations::recorder::{Ended, Recorder, Request};
use kiseki_common::advisory::WorkflowRef;
use kiseki_common::ids::OrgId;

/// Set once by the runtime, when the node has where to record.
pub type RecorderSlot = Arc<OnceLock<Arc<Recorder>>>;

/// What became of a hint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Hinted {
    /// It was taken.
    Accepted,
    /// The tenant's hints of this second were used up.
    Throttled,
    /// It was too large, or is none.
    Invalid,
}

impl Hinted {
    const fn outcome(self) -> Outcome {
        match self {
            Self::Accepted => Outcome::Done,
            Self::Throttled => Outcome::Unavailable,
            Self::Invalid => Outcome::Invalid,
        }
    }
}

/// So many hints of one tenant ended like this since they were last taken.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Count {
    /// `None`: whoever hints without TLS.
    pub who: Option<OrgId>,
    /// `None`: the TCP stream names no workflow.
    pub of: Option<WorkflowRef>,
    /// How they ended.
    pub hinted: Hinted,
    /// How many. Never 0.
    pub number: u64,
}

/// Where the counts go.
#[derive(Clone)]
pub struct Counts {
    /// A node without a data directory never sets it, so what comes before is not kept.
    pub to: RecorderSlot,
    /// Whose the hints are that come without TLS.
    pub unnamed: OrgId,
}

impl Counts {
    /// One record for each.
    pub fn record(&self, taken: Vec<Count>) {
        let Some(recorder) = self.to.get() else {
            return;
        };
        for count in taken {
            let request = Request {
                surface: Surface::Advisory,
                operation: Operation::Hint,
                tenant: count.who.unwrap_or(self.unnamed),
                who: Who {
                    // Of all who hinted.
                    principal: Arc::from("-"),
                    identity: None,
                },
                workflow: count.of.map(|of| uuid::Uuid::from_bytes(of.0)),
                token: None,
            };
            recorder.note(
                request,
                Ended {
                    bytes: count.number,
                    ..Ended::with(count.hinted.outcome())
                },
            );
        }
    }
}
