//! How many operations a second a tenant may ask for (`I-T2`; ADR-025, amendment of
//! 2026-12-30, Q4). The edges of the protocols ask here, once for each request.
//!
//! A limit is for the whole cluster. Each node lets in its share of it, by how much was asked of
//! it and of the others in a second, which the nodes tell each other once a second.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_audit::operations::Operation;
use kiseki_common::ids::OrgId;
use kiseki_control::tenant_policy_kernel::quota_op_admitted;

const SECOND: Duration = Duration::from_secs(1);

/// What a request takes. In thousandths, so that a share can be less than one.
const ONE: u64 = 1000;

/// A tenant that has asked for nothing for so long is forgotten.
const FORGOTTEN_AFTER: Duration = Duration::from_secs(60);

/// What the others said last holds for so long. Then this node is alone.
const LASTS: Duration = Duration::from_secs(3);

/// A number of each kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ops {
    /// Reading, writing, sending a part and completing an upload.
    pub data: u64,
    /// All others.
    pub metadata: u64,
}

impl Ops {
    /// Both together.
    #[must_use]
    pub const fn and(self, other: Self) -> Self {
        Self {
            data: self.data.saturating_add(other.data),
            metadata: self.metadata.saturating_add(other.metadata),
        }
    }
}

/// Where the limits come from.
#[async_trait::async_trait]
pub trait RateSource: Send + Sync + 'static {
    /// What `tenant` may ask for in a second. 0 is no limit. `None`: neither is limited, or this
    /// node does not know.
    async fn limits(&self, tenant: OrgId) -> Option<Ops>;
}

/// Whether a request counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Counts {
    /// The tenant asks for it.
    Yes,
    /// It belongs to something that was let in, so it is too, and counts.
    Along,
    /// It is let in, and is none of those that the tenant asked for.
    Not,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Data,
    Metadata,
}

impl Kind {
    const fn of(operation: Operation) -> Self {
        match operation {
            Operation::Read
            | Operation::Write
            | Operation::UploadPart
            | Operation::CompleteUpload
            | Operation::ReadSealed => Self::Data,
            Operation::List
            | Operation::Look
            | Operation::Create
            | Operation::Delete
            | Operation::Rename
            | Operation::SetAttributes
            | Operation::ChangeRights
            | Operation::StartUpload
            | Operation::AbortUpload
            | Operation::Hint => Self::Metadata,
        }
    }

    const fn out_of(self, ops: Ops) -> u64 {
        match self {
            Self::Data => ops.data,
            Self::Metadata => ops.metadata,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Data => "data-ops",
            Self::Metadata => "metadata-ops",
        }
    }
}

/// One rate of one tenant at this node.
#[derive(Clone, Copy)]
struct Rate {
    began: Instant,
    /// How many were asked for since then, and in the second before.
    asked: u64,
    before: u64,
    /// How many there was room for.
    let_in: u64,
    /// What the seconds before left over, in thousandths: one request at most.
    kept: i128,
}

impl Rate {
    fn new(now: Instant, share: i128) -> Self {
        let one = i128::from(ONE);
        Self {
            began: now,
            asked: 0,
            before: 0,
            let_in: 0,
            // Nobody has asked for a while.
            kept: if share < one { one } else { 0 },
        }
    }

    /// Begin a new second if the last is over. `share` is what a second has.
    fn at(&mut self, now: Instant, share: i128) {
        let passed = now.saturating_duration_since(self.began).as_secs();
        if passed == 0 {
            return;
        }
        let one = i128::from(ONE);
        // The share can have become smaller meanwhile.
        let left = (share + self.kept - i128::from(self.let_in) * one).max(0);
        let idle = share.saturating_mul(i128::from(passed - 1));
        let kept = left.saturating_add(idle);
        // Less than one request is kept.
        self.kept = match (kept < one, share < one) {
            (true, _) => kept,
            (false, true) => one,
            (false, false) => kept % one,
        };
        if now.saturating_duration_since(self.began) >= FORGOTTEN_AFTER {
            self.kept = Self::new(now, share).kept;
        }
        self.before = if passed == 1 { self.asked } else { 0 };
        (self.asked, self.let_in) = (0, 0);
        self.began += SECOND * u32::try_from(passed).unwrap_or(u32::MAX);
    }

    /// Whether there is room for one more in this second.
    fn admits(&self, share: i128) -> bool {
        let has = u64::try_from((share + self.kept).max(0)).unwrap_or(u64::MAX);
        quota_op_admitted(self.let_in.saturating_mul(ONE), ONE, has)
    }
}

#[derive(Clone, Copy)]
struct OfTenant {
    data: Rate,
    metadata: Rate,
}

/// What was asked of each node at about the same time. The parts that the nodes give out add up to
/// the limit only if all of them go by the same numbers, so what was asked here is taken then too.
struct Round {
    at: Instant,
    /// With this one.
    nodes: u64,
    /// Here, and of all.
    asked: HashMap<OrgId, (Ops, Ops)>,
}

impl Round {
    /// This node's part of `limit` for a second, in thousandths. A tenant that asked for less than
    /// that has what it asked for, and the rest is for all nodes alike: it may ask any of them
    /// next. If it asked for more, all nodes that nobody asks have together as much as one
    /// request would.
    fn share(&self, tenant: OrgId, kind: Kind, limit: u64) -> i128 {
        let (here, all) = self.asked.get(&tenant).copied().unwrap_or_default();
        // No cluster is asked for more.
        let few = |n: u64| i128::from(n.min(u64::from(u32::MAX)));
        let (one, limit) = (i128::from(ONE), i128::from(limit.min(1 << 40)));
        let nodes = few(self.nodes);
        let (here, all) = (few(kind.out_of(here)), few(kind.out_of(all)));
        if all < limit {
            here * one + (limit - all) * one / nodes
        } else {
            limit * one * (here * nodes + 1) / (nodes * (all + 1))
        }
    }
}

#[derive(Default)]
struct State {
    tenants: HashMap<OrgId, OfTenant>,
    /// `None`: this node knows of no other.
    round: Option<Round>,
}

impl State {
    fn share(&self, now: Instant, tenant: OrgId, kind: Kind, limit: u64) -> i128 {
        let recent = |r: &&Round| now.saturating_duration_since(r.at) < LASTS;
        match self.round.as_ref().filter(recent) {
            Some(round) => round.share(tenant, kind, limit),
            None => i128::from(limit.min(1 << 40)) * i128::from(ONE),
        }
    }
}

/// What this node lets in.
pub struct Rates {
    source: Arc<dyn RateSource>,
    state: parking_lot::Mutex<State>,
}

impl std::fmt::Debug for Rates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Rates")
    }
}

impl Rates {
    /// By what `source` says.
    #[must_use]
    pub fn new(source: Arc<dyn RateSource>) -> Arc<Self> {
        let state = parking_lot::Mutex::default();
        Arc::new(Self { source, state })
    }

    /// Whether `tenant` may ask for `operation` now. It counts either way. Nobody waits here: that
    /// would keep what they sent in memory.
    pub async fn let_in(&self, tenant: OrgId, operation: Operation, counts: Counts) -> bool {
        self.let_in_at(tenant, operation, counts, Instant::now)
            .await
    }

    async fn let_in_at(
        &self,
        tenant: OrgId,
        operation: Operation,
        counts: Counts,
        now: impl FnOnce() -> Instant,
    ) -> bool {
        if counts == Counts::Not {
            return true;
        }
        let Some(limits) = self.source.limits(tenant).await else {
            return true;
        };
        let mut state = self.state.lock();
        let now = now();
        let kind = Kind::of(operation);
        let [data, metadata] = [Kind::Data, Kind::Metadata]
            .map(|kind| state.share(now, tenant, kind, kind.out_of(limits)));
        let of = state.tenants.entry(tenant).or_insert_with(|| OfTenant {
            data: Rate::new(now, data),
            metadata: Rate::new(now, metadata),
        });
        let (rate, share) = match kind {
            Kind::Data => (&mut of.data, data),
            Kind::Metadata => (&mut of.metadata, metadata),
        };
        rate.at(now, share);
        rate.asked = rate.asked.saturating_add(1);
        if counts == Counts::Yes && kind.out_of(limits) != 0 && !rate.admits(share) {
            crate::mem_gateway::quota_refused(kind.name());
            return false;
        }
        rate.let_in = rate.let_in.saturating_add(1);
        true
    }

    /// How much each tenant asked of this node in the last whole second, for the others. One that
    /// asked for nothing is left out.
    #[must_use]
    pub fn asked(&self) -> HashMap<OrgId, Ops> {
        self.state.lock().asked(Instant::now())
    }

    /// So many other nodes have told what was asked of them, when `here` was asked of this one.
    pub fn heard(&self, here: HashMap<OrgId, Ops>, nodes: u64, elsewhere: HashMap<OrgId, Ops>) {
        self.heard_at(here, nodes, elsewhere, Instant::now());
    }

    fn heard_at(
        &self,
        here: HashMap<OrgId, Ops>,
        nodes: u64,
        elsewhere: HashMap<OrgId, Ops>,
        at: Instant,
    ) {
        let mut asked: HashMap<_, _> = elsewhere
            .into_iter()
            .map(|(tenant, ops)| (tenant, (Ops::default(), ops)))
            .collect();
        for (tenant, here) in here {
            let of = asked.entry(tenant).or_default();
            *of = (here, of.1.and(here));
        }
        let nodes = nodes.saturating_add(1);
        self.state.lock().round = Some(Round { at, nodes, asked });
    }
}

impl State {
    fn asked(&mut self, now: Instant) -> HashMap<OrgId, Ops> {
        let since = |rate: &Rate| now.saturating_duration_since(rate.began);
        self.tenants
            .retain(|_, of| since(&of.data).min(since(&of.metadata)) < FORGOTTEN_AFTER);
        // Its second goes on until somebody asks again.
        let last = |rate: &Rate| match since(rate).as_secs() {
            0 => rate.before,
            1 => rate.asked,
            _ => 0,
        };
        let asked = self.tenants.iter().map(|(tenant, of)| {
            let (data, metadata) = (last(&of.data), last(&of.metadata));
            (*tenant, Ops { data, metadata })
        });
        asked.filter(|(_, ops)| *ops != Ops::default()).collect()
    }
}

#[cfg(test)]
mod tests;
