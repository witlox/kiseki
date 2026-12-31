//! Where a request leaves its record.
//!
//! A request asks for a [`Place`] before it has any effect, and fills it when it has
//! ended. What was filled is taken by the one task that writes the spool
//! ([`Recorder::take`]).
//!
//! For a tenant in backpressure mode the record comes first (`I-NG7`): the place is
//! given when the audit log has a record that the request was begun ([`Begun`]), and
//! without that the request is refused. So nothing is done for
//! such a tenant that is not recorded, and nothing has to be taken back. How it ended is a
//! second record, like that of anybody else. Any other tenant's request goes on without
//! room, and what cannot be kept is counted as [`Lost`], which becomes a gap record.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, Notify};

use super::places::Full;
use super::record::{Operation, Outcome, Record, Surface, Who};
use crate::audit_policy_kernel::backpressure_should_throttle;

/// What is known of a request before it is carried out.
#[derive(Clone, Debug)]
pub struct Request {
    /// The protocol.
    pub surface: Surface,
    /// What is asked.
    pub operation: Operation,
    /// Whose data.
    pub tenant: OrgId,
    /// Who asks.
    pub who: Who,
    /// The workflow that the client says it belongs to.
    pub workflow: Option<uuid::Uuid>,
    /// The token of the lease that it is made under.
    pub token: Option<u64>,
}

/// What is known of it when it has ended.
#[derive(Clone, Copy, Debug)]
pub struct Ended {
    /// How.
    pub outcome: Outcome,
    /// The namespace, if there is one of the name.
    pub namespace: Option<NamespaceId>,
    /// The object.
    pub object: Option<CompositionId>,
    /// How much content went in or out.
    pub bytes: u64,
}

impl Ended {
    /// It ended like this, and nothing more is known.
    #[must_use]
    pub const fn with(outcome: Outcome) -> Self {
        Self {
            outcome,
            namespace: None,
            object: None,
            bytes: 0,
        }
    }
}

/// Whether a request may be carried out before it is recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// Yes, and if the record is lost, that is recorded (D29b).
    Deferred,
    /// No: the tenant is in backpressure mode.
    First,
}

/// Who says that there is no room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    /// The audit group: the data devices have as much as they may.
    Group,
    /// This node: its own disk has.
    Spool,
}

/// The request cannot be recorded, and the tenant is in backpressure mode. It has had no
/// effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    /// There is no room.
    #[error("the audit log has no room for a record of this request")]
    NoRoom,
    /// The audit log did not say in time that it has the record.
    #[error("the audit log did not take the record of this request in time")]
    NotConfirmed,
}

/// The numbers of a tenant's records at a node go on over a restart: those of a start begin
/// here. One tenant would have to do a thousand things each millisecond, for as long as the
/// node runs, to reach the first one of the next start.
pub(super) const fn first_sequence(incarnation: u64) -> u64 {
    incarnation.saturating_mul(1000)
}

/// Records of a tenant that could not be kept. All of them ended in
/// `from_ms <= t < to_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lost {
    /// Whose.
    pub tenant: OrgId,
    /// The first ended then.
    pub from_ms: u64,
    /// The last ended before then.
    pub to_ms: u64,
    /// How many. If the node crashed meanwhile, how many at least.
    pub count: u64,
}

/// A record that a request was begun, for which the request waits.
#[derive(Debug)]
pub struct Begun {
    /// The record. It is in [`Taken::records`] too.
    pub record: Record,
    told: oneshot::Sender<()>,
}

impl Begun {
    /// The audit log has it. Dropped without this, the request is refused at once.
    pub fn recorded(self) {
        // The client may have gone away: its place says then that nothing was done.
        let _ = self.told.send(());
    }

    /// Nobody waits any more.
    #[must_use]
    pub fn given_up(&self) -> bool {
        self.told.is_closed()
    }
}

/// What was left since the last time.
#[derive(Debug)]
pub struct Taken {
    /// The records, each tenant's in the order of their sequences.
    pub records: Vec<Record>,
    /// What could not be kept, one for each tenant that lost something.
    pub lost: Vec<Lost>,
    /// Everything that ended before this has been taken, now or earlier.
    pub complete_to_ms: u64,
    /// Those that a request waits for.
    pub begun: Vec<Begun>,
}

struct State {
    /// The latest time that was given. It does not go back when the clock does by a
    /// little: a record that came later never looks older than `complete_to_ms`. When the
    /// clock was wrong and is corrected it follows, and [`super::ship`] keeps the order.
    at_ms: u64,
    /// The last number that each tenant's records got.
    sequences: HashMap<OrgId, u64>,
    pending: Vec<Record>,
    lost: BTreeMap<uuid::Uuid, Lost>,
    /// Records in memory: places that were given, and records not on disk yet.
    held: usize,
    /// Who gets no place, by what is in the segments and by what is in the spool.
    full: [Full; 2],
    begun: Vec<Begun>,
    /// How many requests were over a quota since the last [`Recorder::take`]. Each kind has the room
    /// of one record.
    over: HashMap<Alike, u64>,
    /// Places that were given and not filled yet.
    open: usize,
    /// The node stops: see [`Recorder::close`].
    closed: bool,
}

/// So many kinds of requests over a quota are told apart at a time. The others are counted for
/// their tenant.
const KINDS_MAX: usize = if cfg!(test) { 3 } else { 1024 };

/// Requests over a quota that are alike.
#[derive(PartialEq, Eq, Hash)]
struct Alike {
    surface: Surface,
    operation: Operation,
    tenant: OrgId,
    who: Who,
    namespace: Option<NamespaceId>,
}

/// One for each node.
pub struct Recorder {
    state: Mutex<State>,
    /// Records may take this many places in memory.
    room: usize,
    first_sequence: u64,
    now_ms: Box<dyn Fn() -> u64 + Send + Sync>,
    refused: AtomicU64,
    wake: Notify,
    filled: Notify,
}

impl Recorder {
    /// `room` is how many records may be in memory at a time. No record gets an earlier
    /// time than `not_before_ms`: what the node last said to be complete up to. Its clock
    /// may have gone back since (`I-A8`). `incarnation` is which start of the node it is.
    #[must_use]
    pub fn new(
        room: usize,
        incarnation: u64,
        not_before_ms: u64,
        now_ms: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                at_ms: not_before_ms,
                sequences: HashMap::new(),
                pending: Vec::new(),
                lost: BTreeMap::new(),
                held: 0,
                full: Default::default(),
                begun: Vec::new(),
                over: HashMap::new(),
                open: 0,
                closed: false,
            }),
            room,
            first_sequence: first_sequence(incarnation),
            now_ms: Box::new(now_ms),
            refused: AtomicU64::new(0),
            wake: Notify::new(),
            filled: Notify::new(),
        })
    }

    /// A place for the record of `request`, which has had no effect yet. For
    /// [`Need::First`] it is given when the audit log knows of the request. Never returns
    /// after [`Self::close`].
    ///
    /// # Errors
    /// Only for [`Need::First`]: there is no room, or the audit log did not take the record
    /// `within` that time.
    pub async fn place(
        self: &Arc<Self>,
        request: Request,
        need: Need,
        within: std::time::Duration,
    ) -> Result<Place, Refused> {
        let place = self.place_or_refuse(request, need, within).await;
        if place.is_err() {
            self.refused.fetch_add(1, Ordering::Relaxed);
        }
        place
    }

    /// Leaves a record of what has ended already and had no effect on data. Nobody waits: without
    /// room it is counted as [`Lost`], and after [`Self::close`] nothing is recorded.
    pub fn note(self: &Arc<Self>, request: Request, ended: Ended) {
        if let Ok(Some((place, _))) = self.give(request, Need::Deferred) {
            place.fill(ended);
        }
    }

    /// So many requests were refused because there could be no record of them. No record
    /// says so either.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    async fn place_or_refuse(
        self: &Arc<Self>,
        request: Request,
        need: Need,
        within: std::time::Duration,
    ) -> Result<Place, Refused> {
        let Some((mut place, recorded)) = self.give(request, need)? else {
            return std::future::pending().await;
        };
        if let Some(recorded) = recorded {
            self.wake.notify_one();
            let in_time = tokio::time::timeout(within, recorded).await;
            if !matches!(in_time, Ok(Ok(()))) {
                return Err(Refused::NotConfirmed);
            }
        }
        place.unless_filled = Outcome::Unknown;
        Ok(place)
    }

    /// The place, and for [`Need::First`] what says that the audit log knows. `None` if no
    /// more are given.
    fn give(self: &Arc<Self>, request: Request, need: Need) -> Result<Option<Given>, Refused> {
        // The second is for the end.
        let places = if need == Need::First { 2 } else { 1 };
        let mut state = self.state.lock().lock_or_die("audit.recorder");
        if state.closed {
            return Ok(None);
        }
        let room = state.held + places <= self.room
            && !state.full.iter().any(|full| full.is_for(&request.tenant));
        if backpressure_should_throttle(need == Need::First, !room) {
            return Err(Refused::NoRoom);
        }
        if room {
            state.held += places;
        }
        let (mut begun, mut wait) = (None, None);
        if need == Need::First {
            let ended = Ended::with(Outcome::Begun);
            let record = self.keep(&mut state, request.clone(), None, ended);
            let (told, recorded) = oneshot::channel();
            (begun, wait) = (Some(record.sequence), Some(recorded));
            state.begun.push(Begun { record, told });
        }
        state.open += 1;
        let place = Place {
            of: self.clone(),
            request: Some(request),
            room,
            begun,
            // Until it is given nothing can have had an effect.
            unless_filled: Outcome::Unavailable,
        };
        Ok(Some((place, wait)))
    }

    /// Add a record, for which there is room.
    fn keep(
        &self,
        state: &mut State,
        request: Request,
        begun: Option<u64>,
        ended: Ended,
    ) -> Record {
        let at_ms = self.now(state);
        let sequence = state.sequences.entry(request.tenant);
        let sequence = sequence.or_insert(self.first_sequence);
        *sequence += 1;
        let sequence = *sequence;
        let record = Record {
            sequence,
            at_ms,
            surface: request.surface,
            operation: request.operation,
            outcome: ended.outcome,
            begun,
            tenant: request.tenant,
            who: request.who,
            namespace: ended.namespace,
            object: ended.object,
            workflow: request.workflow,
            bytes: ended.bytes,
            token: request.token,
        };
        state.pending.push(record.clone());
        record
    }

    fn now(&self, state: &mut State) -> u64 {
        let clock = (self.now_ms)();
        let corrected = clock.saturating_add(super::AHEAD_MS) < state.at_ms;
        state.at_ms = if corrected {
            clock
        } else {
            state.at_ms.max(clock)
        };
        state.at_ms
    }

    /// Count a record for which there is no room.
    fn lose(&self, state: &mut State, tenant: OrgId) {
        let at_ms = self.now(state);
        let lost = state.lost.entry(tenant.0).or_insert(Lost {
            tenant,
            from_ms: at_ms,
            to_ms: at_ms,
            count: 0,
        });
        lost.from_ms = lost.from_ms.min(at_ms);
        lost.to_ms = lost.to_ms.max(at_ms + 1);
        lost.count += 1;
    }

    /// Everything that was begun or has ended, and was not taken yet. The records still take room in
    /// memory, until [`Self::spooled`].
    pub fn take(&self) -> Taken {
        let mut state = self.state.lock().lock_or_die("audit.recorder");
        // What ends from now on is at this time or later.
        self.now(&mut state);
        for (alike, number) in std::mem::take(&mut state.over) {
            let request = Request {
                surface: alike.surface,
                operation: alike.operation,
                tenant: alike.tenant,
                who: alike.who,
                workflow: None,
                token: None,
            };
            let ended = Ended {
                namespace: alike.namespace,
                bytes: number,
                ..Ended::with(Outcome::OverQuota)
            };
            self.keep(&mut state, request, None, ended);
        }
        Taken {
            records: std::mem::take(&mut state.pending),
            lost: std::mem::take(&mut state.lost).into_values().collect(),
            complete_to_ms: state.at_ms,
            begun: std::mem::take(&mut state.begun),
        }
    }

    /// `count` records that were taken are on disk, or are given up.
    pub fn spooled(&self, count: usize) {
        let mut state = self.state.lock().lock_or_die("audit.recorder");
        state.held = state.held.saturating_sub(count);
    }

    /// So many tenants get no place. `None`: nobody gets one.
    #[must_use]
    pub fn without_room(&self) -> Option<usize> {
        let state = self.state.lock().lock_or_die("audit.recorder");
        let mut all: HashSet<&OrgId> = HashSet::new();
        for full in &state.full {
            match full {
                Full::All => return None,
                Full::These(tenants) => all.extend(tenants),
            }
        }
        Some(all.len())
    }

    /// These tenants get no place until `by` says otherwise.
    pub fn set_full(&self, by: By, full: Full) {
        let mut state = self.state.lock().lock_or_die("audit.recorder");
        state.full[by as usize] = full;
    }

    /// The process ends soon. No more places are given: a request that asks for one waits
    /// until the end, and so has no effect. Returns whether every request that has a place
    /// ended `within` that time.
    pub async fn close(&self, within: std::time::Duration) -> bool {
        {
            let mut state = self.state.lock().lock_or_die("audit.recorder");
            state.closed = true;
            // Nobody has been told of them: those who wait are refused.
            state.begun.clear();
        }
        let all = async {
            loop {
                let filled = self.filled.notified();
                if self.state.lock().lock_or_die("audit.recorder").open == 0 {
                    return;
                }
                filled.await;
            }
        };
        tokio::time::timeout(within, all).await.is_ok()
    }

    /// Returns when somebody waits for a record, or did since the last call.
    pub async fn awaited(&self) {
        self.wake.notified().await;
    }
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder").finish_non_exhaustive()
    }
}

/// A place, and what a request in it waits for.
type Given = (Place, Option<oneshot::Receiver<()>>);

/// The place of one record. Dropped without an end it says that the end is not known: the
/// request may have had its effect.
#[derive(Debug)]
#[must_use = "the request is recorded when the place is filled"]
pub struct Place {
    of: Arc<Recorder>,
    request: Option<Request>,
    room: bool,
    begun: Option<u64>,
    unless_filled: Outcome,
}

impl Place {
    /// The request has ended.
    pub fn fill(mut self, ended: Ended) {
        self.end(ended);
    }

    /// The request was refused for a quota, in this namespace if it got that far, and nothing was
    /// done. If more like it come before the next [`Recorder::take`] there is one record of them all, or a client that
    /// goes on asking could push out what is on record of its tenant.
    pub fn over_quota(mut self, namespace: Option<NamespaceId>) {
        let ended = Ended {
            namespace,
            bytes: 1,
            ..Ended::with(Outcome::OverQuota)
        };
        if self.begun.is_some() || !self.room {
            return self.end(ended);
        }
        let Some(request) = self.request.take() else {
            return;
        };
        let mut state = self.of.state.lock().lock_or_die("audit.recorder");
        let mut alike = Alike {
            surface: request.surface,
            operation: request.operation,
            tenant: request.tenant,
            who: request.who,
            namespace,
        };
        if state.over.len() >= KINDS_MAX && !state.over.contains_key(&alike) {
            alike.namespace = None;
            alike.who = Who {
                principal: Arc::from("-"),
                identity: None,
            };
        }
        let number = state.over.entry(alike).or_default();
        *number += 1;
        if *number > 1 {
            // It is in the record of another one.
            state.held = state.held.saturating_sub(1);
        }
        state.open -= 1;
        if state.open == 0 {
            self.of.filled.notify_one();
        }
    }

    fn end(&mut self, ended: Ended) {
        let Some(request) = self.request.take() else {
            return;
        };
        let mut state = self.of.state.lock().lock_or_die("audit.recorder");
        if self.room {
            self.of.keep(&mut state, request, self.begun, ended);
        } else {
            self.of.lose(&mut state, request.tenant);
        }
        state.open -= 1;
        if state.open == 0 {
            self.of.filled.notify_one();
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.end(Ended::with(self.unless_filled));
    }
}

#[cfg(test)]
mod tests;
