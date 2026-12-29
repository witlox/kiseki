//! What a node asks of the audit group, as one question that can be sent to its leader.

use std::future::Future;

use kiseki_common::ids::{CompositionId, NodeId, OrgId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::events::Streams;
use super::ledger::{Answer, Change, Held, LimitsOf, PipelineOf, Told, Waiting};
use super::limits::SetLimits;
use super::merge::List;
use super::places::{Filled, Places};
use super::read::Lists;
use super::ship::{Group, HandOver, NotTaken, Position, Start, Stored};
use super::Record;
use crate::raft::EventsTold;

/// A question. New ones come last: it is sent by position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ask {
    /// Carry this out.
    Change(Change),
    /// [`Ledger::position`].
    Position {
        /// Of whom.
        node: NodeId,
        /// For a file of which start.
        of: Start,
    },
    /// [`Ledger::mergeable`].
    Mergeable {
        /// Of whom.
        node: NodeId,
        /// But for the rows that begin with these.
        without: Vec<CompositionId>,
    },
    /// [`Ledger::of`].
    Of(OrgId),
    /// [`Ledger::limits`].
    Limits,
    /// [`Ledger::held`].
    Held(OrgId),
    /// [`super::places::Fills::hear`], and what follows from it.
    Filled {
        /// Whose disks.
        node: NodeId,
        /// As it measured them.
        filled: Filled,
    },
    /// [`Ledger::pipeline`].
    Pipeline(OrgId),
    /// [`Ledger::waiting`].
    Waiting,
    /// So long are the events of the group's own streams to be kept.
    KeepEvents(u64),
    /// How long that is.
    EventsKept,
    /// Events of a tenant's own stream.
    Events {
        /// Whose.
        tenant: OrgId,
        /// Those after this number. `None`: after the last that the receiver has confirmed.
        after: Option<u64>,
        /// So many at most.
        limit: usize,
    },
}

impl Ask {
    /// Whose spool or segments it is about: no node may ask about another's. `None` if it is
    /// what an auditor asks, who may ask any node.
    #[must_use]
    pub const fn node(&self) -> Option<NodeId> {
        let node = match self {
            // By way of any node, whichever one an admin asks.
            Self::Of(_)
            | Self::Limits
            | Self::Held(_)
            | Self::Pipeline(_)
            | Self::Waiting
            | Self::KeepEvents(_)
            | Self::EventsKept
            | Self::Events { .. }
            | Self::Change(
                Change::Limits { .. }
                | Change::Hold { .. }
                | Change::Pipeline { .. }
                | Change::Confirm { .. }
                | Change::Received { .. }
                | Change::GiveUp { .. },
            ) => return None,
            Self::Change(Change::HandOver(file) | Change::Taken { file, .. }) => file.node,
            Self::Change(Change::Gone(gone)) => gone.node,
            Self::Change(Change::Remove(remove)) => remove.node,
            Self::Change(
                Change::Begun { node, .. } | Change::Merge { node, .. } | Change::Room { node, .. },
            )
            | Self::Position { node, .. }
            | Self::Mergeable { node, .. }
            | Self::Filled { node, .. } => *node,
        };
        Some(node)
    }

    /// Whether nobody but the group's leader may say this: it goes by the leader's clock.
    #[must_use]
    pub const fn is_the_leaders_own(&self) -> bool {
        matches!(self, Self::Change(Change::Remove(_)))
    }
}

/// The answer to an [`Ask`], each to the one of the same name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    /// To [`Ask::Change`].
    Change(Answer),
    /// To [`Ask::Position`].
    Position(Position),
    /// To [`Ask::Mergeable`].
    Mergeable(Vec<Vec<Stored>>),
    /// To [`Ask::Of`].
    Of(Vec<Told>),
    /// To [`Ask::Limits`].
    Limits(Vec<(LimitsOf, SetLimits)>),
    /// To [`Ask::Held`].
    Held(Held),
    /// To [`Ask::Filled`].
    Places(Places),
    /// To [`Ask::Pipeline`].
    Pipeline(PipelineOf),
    /// To [`Ask::Waiting`].
    Waiting(Vec<Waiting>),
    /// To [`Ask::EventsKept`], in milliseconds.
    EventsKept(u64),
    /// To [`Ask::Events`].
    Events(EventsTold),
}

impl<L: Link> Asked<L> {
    /// Say how full the disks of `node` are, and hear who gets no place for its records.
    ///
    /// # Errors
    /// Nobody knows now.
    pub async fn filled(&self, node: NodeId, filled: Filled) -> Result<Places, NotTaken> {
        match self.0.ask(Ask::Filled { node, filled }).await? {
            Reply::Places(places) => Ok(places),
            _ => Err(mixed_up()),
        }
    }
}

/// The way to the group's leader, wherever it is.
pub trait Link: Send + Sync + 'static {
    /// Ask. An error says nothing about whether it was carried out, and everything may be
    /// asked again.
    fn ask(&self, ask: Ask) -> impl Future<Output = Result<Reply, NotTaken>> + Send;
}

/// The group at the other end of a [`Link`].
#[derive(Clone, Debug)]
pub struct Asked<L>(pub L);

fn mixed_up() -> NotTaken {
    NotTaken("the audit group answered another question".to_owned())
}

impl<L: Link> Group for Asked<L> {
    async fn begun(
        &self,
        node: NodeId,
        spool: Uuid,
        records: Vec<Record>,
    ) -> Result<Vec<OrgId>, NotTaken> {
        let ask = Ask::Change(Change::Begun {
            node,
            spool,
            records,
        });
        match self.0.ask(ask).await? {
            Reply::Change(Answer::NotFor(tenants)) => Ok(tenants),
            _ => Err(mixed_up()),
        }
    }

    async fn position(&self, node: NodeId, of: Start) -> Result<Position, NotTaken> {
        match self.0.ask(Ask::Position { node, of }).await? {
            Reply::Position(position) => Ok(position),
            _ => Err(mixed_up()),
        }
    }

    async fn hand_over(&self, file: HandOver) -> Result<(), NotTaken> {
        let ask = Ask::Change(Change::HandOver(file));
        match self.0.ask(ask).await? {
            Reply::Change(Answer::Done) => Ok(()),
            Reply::Change(Answer::NotNow) => Err(NotTaken(
                "it took another file of this node last, or this node's clock is ahead".to_owned(),
            )),
            _ => Err(mixed_up()),
        }
    }
}

impl<L: Link> List for Asked<L> {
    async fn mergeable(
        &self,
        node: NodeId,
        without: Vec<CompositionId>,
    ) -> Result<Vec<Vec<Stored>>, NotTaken> {
        match self.0.ask(Ask::Mergeable { node, without }).await? {
            Reply::Mergeable(rows) => Ok(rows),
            _ => Err(mixed_up()),
        }
    }

    async fn merge(
        &self,
        node: NodeId,
        from: Vec<CompositionId>,
        into: Stored,
    ) -> Result<bool, NotTaken> {
        let ask = Ask::Change(Change::Merge { node, from, into });
        match self.0.ask(ask).await? {
            Reply::Change(Answer::Done) => Ok(true),
            Reply::Change(Answer::NotNow) => Ok(false),
            _ => Err(mixed_up()),
        }
    }
}

impl<L: Link> Lists for Asked<L> {
    async fn of(&self, tenant: OrgId) -> Result<Vec<Told>, NotTaken> {
        match self.0.ask(Ask::Of(tenant)).await? {
            Reply::Of(told) => Ok(told),
            _ => Err(mixed_up()),
        }
    }

    async fn pipeline(&self, tenant: OrgId) -> Result<PipelineOf, NotTaken> {
        match self.0.ask(Ask::Pipeline(tenant)).await? {
            Reply::Pipeline(pipeline) => Ok(pipeline),
            _ => Err(mixed_up()),
        }
    }
}

impl<L: Link> Streams for Asked<L> {
    async fn events(
        &self,
        tenant: OrgId,
        after: Option<u64>,
        limit: usize,
    ) -> Result<EventsTold, NotTaken> {
        let ask = Ask::Events {
            tenant,
            after,
            limit,
        };
        match self.0.ask(ask).await? {
            Reply::Events(told) => Ok(told),
            _ => Err(mixed_up()),
        }
    }
}
