//! Read pins (`I-V4`, ADR-060): a namespace is read as it was when the pin was made.
//!
//! A pin has an entry in each shard of the namespace. This node makes them, and answers
//! by a pin from the states that it kept at their positions.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::{join_all, try_join_all};
use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::rights::Requester;
use kiseki_common::view_pin_kernel::{clamp_pin_ttl_ms, DEFAULT_MAX_PIN_TTL_MS};
use kiseki_composition::look::{Look, Looked};
use kiseki_composition::namespace::Namespace;
use kiseki_composition::pinned::PinnedView;
use kiseki_composition::Composition;
use kiseki_log::error::LogError;
use kiseki_log::member_watch::READ_CONFIRMATION_MAX;
use kiseki_log::pins::{AskedPin, PinAnswer, PinCall, PinEntry, PinId};
use kiseki_log::traits::LogOps;

use super::asked::{heard, Counts};
use super::judge::{Judge, Verdict, Wants};
use super::{
    composition_error, composition_missing, confirm_clock_ms, gateway_read_retry_budget,
    name_error, read_bound_ms, same_tenant, InMemoryGateway,
};
use crate::error::GatewayError;
use crate::ops::{ByPin, MadePin, ObjectRef};

type Log = Arc<dyn LogOps + Send + Sync>;
/// The entries of one pin, each with its shard.
type Entries = Vec<(ShardId, PinEntry)>;

/// How long a pin holds if whoever makes it does not say.
const DEFAULT_TTL_MS: u64 = 60_000;

/// How long it may take to make or to release one.
const MAKE_WITHIN: Duration = Duration::from_secs(10);

/// The pause before a shard's leader, or this node, is asked again.
const PAUSE: Duration = Duration::from_millis(25);

/// How many pins' entries a node remembers. They are in the log's state too.
const MOST_KNOWN: usize = 4096;

/// What this node remembers of pins.
#[derive(Default)]
pub(super) struct KnownPins {
    /// An entry never changes, so those of a pin are looked for once.
    entries: Mutex<HashMap<PinId, Arc<Entries>>>,
    /// Which pins the leader of a shard has.
    told: Mutex<HashMap<ShardId, Arc<Told>>>,
}

#[derive(Default)]
struct Told {
    /// Whoever asks the leader has it. Those that wait take the answer.
    turn: tokio::sync::Mutex<()>,
    /// The last answer, and when it was asked for.
    last: Mutex<Option<(Instant, HashSet<PinId>)>>,
}

impl Told {
    /// Whether the pin is there. `None`: the leader has to be asked. A "yes" holds for a
    /// while, unless `now` has to be known; a "no" only for who began before it was asked
    /// for, as the pin may be new.
    fn says(&self, id: PinId, began: Instant, now: bool) -> Option<bool> {
        let last = self.last.lock().lock_or_die("pins.told.last");
        let (asked_at, there) = last.as_ref()?;
        // What is answered now may be read for two budgets more.
        let trusted = READ_CONFIRMATION_MAX.saturating_sub(gateway_read_retry_budget() * 2);
        let is_there = there.contains(&id);
        let counts = *asked_at >= began || (is_there && !now && asked_at.elapsed() < trusted);
        counts.then_some(is_there)
    }
}

fn over() -> GatewayError {
    let why = "the read pin is over, or there is none of that id in this namespace";
    GatewayError::PreconditionFailed(why.into())
}

fn unavailable(why: &str) -> GatewayError {
    GatewayError::ServiceUnavailable(format!("ADR-060: {why}"))
}

/// [`are_all`], as far as this node knows.
async fn is_whole(log: &Log, entries: &[(ShardId, PinEntry)]) -> bool {
    let mut nothing = HashSet::new();
    for from in entries.iter().flat_map(|(_, entry)| &entry.born_of) {
        if !nothing.contains(from) && has_nothing(log, *from).await {
            nothing.insert(*from);
        }
    }
    are_all(entries, &nothing)
}

/// Whether these are all entries of a pin (ADR-060 D1): their ranges are the whole key
/// space, each key once, and every shard that rows of one of them came from has one, or
/// is one of those that have `nothing` any more.
fn are_all(entries: &[(ShardId, PinEntry)], nothing: &HashSet<ShardId>) -> bool {
    let is_there = |shard: &ShardId| {
        nothing.contains(shard) || entries.iter().any(|(there, _)| there == shard)
    };
    if !entries.iter().all(|(_, e)| e.born_of.iter().all(is_there)) {
        return false;
    }
    let ranges = entries.iter().map(|(_, entry)| entry.range);
    // One that gave all its keys away has none.
    let mut ranges: Vec<_> = ranges.filter(|(start, end)| start < end).collect();
    ranges.sort_unstable();
    let mut next = [0; 32];
    for (start, end) in ranges {
        if start != next {
            return false;
        }
        next = end;
    }
    next == [0xff; 32]
}

/// Whether the shard was merged into another one that has its counts too (ADR-034 §2b), as
/// far as this node knows. It takes no pins any more, but can have older ones.
async fn has_nothing(log: &Log, shard: ShardId) -> bool {
    log.counts_went_to(shard).await.is_ok_and(|to| to.is_some())
}

/// In which order the entries are made: the shards of one step can be asked at once.
type Steps = Vec<Vec<ShardId>>;

/// `mapped` are the shards that have the namespace's keys, in the order of those, and
/// `came_from` says for each shard which ones its rows came from. Who counts the references
/// of a row (ADR-033 §3a) gets its entry before who has the row: then an object is deleted
/// after both, or before the second one.
///
/// Rows and counts only go to a shard of higher keys. So who counts for a row has lower keys
/// than who has it, and both come from the one that had the row when it was written, or are it.
fn in_order(mapped: &[ShardId], came_from: &HashMap<ShardId, Vec<ShardId>>) -> Steps {
    let line_of = |shard: ShardId| {
        let mut line = vec![shard];
        let mut next = 0;
        while let Some(one) = line.get(next) {
            next += 1;
            for from in came_from.get(one).into_iter().flatten() {
                if !line.contains(from) {
                    line.push(*from);
                }
            }
        }
        line
    };
    // Those that were merged have no rows any more.
    let mut steps: Steps = vec![Vec::new()];
    let mut placed: Vec<(usize, Vec<ShardId>)> = Vec::new();
    for shard in mapped {
        let line = line_of(*shard);
        for from in &line {
            if !mapped.contains(from) && !steps[0].contains(from) {
                steps[0].push(*from);
            }
        }
        let related = |(_, other): &&(_, Vec<ShardId>)| other.iter().any(|s| line.contains(s));
        let after = placed.iter().filter(related).map(|(step, _)| *step).max();
        let step = after.unwrap_or(0) + 1;
        if step == steps.len() {
            steps.push(Vec::new());
        }
        steps[step].push(*shard);
        placed.push((step, line));
    }
    steps.retain(|step| !step.is_empty());
    steps
}

/// Ask until there is an answer, but not after `until`.
async fn ask(
    log: &Log,
    shard: ShardId,
    call: PinCall,
    until: Instant,
) -> Result<PinAnswer, GatewayError> {
    loop {
        let answer = tokio::time::timeout_at(until.into(), log.pin_call(shard, call)).await;
        match answer {
            Ok(Ok(answer)) => return Ok(answer),
            Ok(Err(LogError::ShardNotFound(_))) | Err(_) => break,
            Ok(Err(e)) => {
                tracing::debug!(shard = %shard.0, error = %e, "read pin: asking the shard again");
            }
        }
        if Instant::now() + PAUSE >= until {
            break;
        }
        tokio::time::sleep(PAUSE).await;
    }
    Err(unavailable("a shard did not answer about a read pin"))
}

/// Take the pin out of these shards. What cannot be reached ends by its time.
async fn release(log: &Log, shards: &[ShardId], tenant: OrgId, id: PinId, until: Instant) -> bool {
    let calls = shards.iter().map(|shard| {
        let call = PinCall::Release { tenant, id };
        ask(log, *shard, call, until)
    });
    join_all(calls).await.iter().all(Result::is_ok)
}

/// A pin that is not whole.
enum NotMade {
    /// The shards changed meanwhile.
    Again,
    No(GatewayError),
}

impl InMemoryGateway {
    /// The log, if it can have pins.
    fn log_with_pins(&self) -> Result<Log, GatewayError> {
        let log = self.compositions.log().filter(|log| log.keeps_pins());
        log.ok_or_else(|| {
            let why = "read pins need a cluster: a server of one node has none";
            GatewayError::OperationNotSupported(why.into())
        })
    }

    /// The namespace, if it is here and of this tenant.
    fn its(&self, tenant: OrgId, id: NamespaceId) -> Option<Namespace> {
        let ns = self.compositions.namespace(id);
        ns.filter(|ns| same_tenant(ns.tenant_id, tenant))
    }

    /// Wait as for any object read, which may bring the namespace. `I-T1`: another tenant's
    /// is looked for as one that is nowhere, so the answer is the same.
    async fn its_floor(&self, tenant: OrgId, id: NamespaceId) -> Result<(), GatewayError> {
        let nowhere = NamespaceId(PinId::new_v4());
        let asked = if self.is_foreign(tenant, id) {
            nowhere
        } else {
            id
        };
        self.await_object_read_floor(asked).await.map(|_| ())
    }

    /// The namespace, if `who` may know of it and it takes pins now, and how long the longest
    /// may hold (ADR-060 D2, D5). By the control plane as of a moment ago, as for any object
    /// read.
    async fn takes_pins(
        &self,
        who: &Requester,
        id: NamespaceId,
        until: Instant,
    ) -> Result<(Namespace, u64), GatewayError> {
        let tenant = who.tenant();
        let control = self.control_read.read();
        let control = control.lock_or_die("mem_gateway.control_read").clone();
        let ns = self.its(tenant, id);
        let mut terms = Self::staleness_terms(control.as_ref(), ns.as_ref()).await;
        if let Some(control) = &control {
            let spend = u64::try_from(gateway_read_retry_budget().as_millis()).unwrap_or(0) * 2;
            let answer_by = confirm_clock_ms().saturating_add(spend);
            let bound = read_bound_ms(terms);
            self.confirm_control(control.as_ref(), bound, answer_by, until)
                .await?;
            let ns = self.its(tenant, id);
            terms = Self::staleness_terms(Some(control), ns.as_ref()).await;
        }
        let ns = self.its(tenant, id).ok_or_else(|| no_namespace(id))?;
        crate::recording::saw(id, None);
        // First: if the tenant's key is destroyed, that is the answer.
        self.tenant_name_key(tenant).await?;
        self.seen(who, id).await?;
        let longest = terms.longest_pin_ms.unwrap_or(DEFAULT_MAX_PIN_TTL_MS);
        let longest = clamp_pin_ttl_ms(longest, DEFAULT_MAX_PIN_TTL_MS);
        if terms.has_hipaa || longest == 0 {
            // `I-K9`: a compliance bound on the age of a read cannot be overridden.
            let why = "this namespace takes no read pins";
            return Err(GatewayError::PreconditionFailed(why.into()));
        }
        Ok((ns, longest))
    }

    /// The shards that have the namespace's keys, in the order of those, as this node knows
    /// them.
    fn mapped(&self, ns: &Namespace) -> Vec<ShardId> {
        let map = self.shard_map.read();
        let map = map.lock_or_die("mem_gateway.shard_map");
        let map = map.as_ref().and_then(|(map, _)| {
            let map = map.get(&ns.id.0.to_string(), ns.tenant_id).ok()?;
            let mut ranges: Vec<_> = map.shards.iter().collect();
            ranges.sort_unstable_by_key(|range| range.range_start);
            Some(ranges.iter().map(|range| range.shard_id).collect())
        });
        // Without a map all is in the namespace's own shard.
        map.unwrap_or_else(|| vec![ns.shard_id])
    }

    /// The shards that can have an entry of a pin of the namespace, as this node knows them.
    async fn steps_of(&self, log: &Log, ns: &Namespace) -> Result<Steps, GatewayError> {
        let mapped = self.mapped(ns);
        let mut came_from = HashMap::new();
        // Each has its whole line: who gives keys away gives its own line with them.
        for shard in mapped.iter().copied() {
            let info = log.shard_health(shard).await;
            let info = info.map_err(|_| unavailable("this node has not got all the shards"))?;
            let from = info.born.iter().map(|born| born.of).collect();
            came_from.insert(shard, from);
        }
        let mut steps = in_order(&mapped, &came_from);
        for step in &mut steps {
            step.retain(|shard| log.closed(*shard).is_none());
        }
        Ok(steps)
    }

    /// [`GatewayOps::make_pin`](crate::ops::GatewayOps::make_pin).
    pub(super) async fn pin_made(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        ttl_ms: Option<u64>,
    ) -> Result<MadePin, GatewayError> {
        let log = self.log_with_pins()?;
        let until = Instant::now() + MAKE_WITHIN;
        if ttl_ms == Some(0) {
            let why = "a read pin has to hold for some time";
            return Err(GatewayError::InvalidArgument(why.into()));
        }
        self.its_floor(who.tenant(), namespace).await?;
        loop {
            // As of now: every shard that has acknowledged a write is in the map.
            self.await_control_of_now(until).await?;
            let (ns, longest) = self.takes_pins(who, namespace, until).await?;
            let ttl_ms = clamp_pin_ttl_ms(ttl_ms.unwrap_or(DEFAULT_TTL_MS), longest);
            let mut steps = Steps::new();
            for step in self.steps_of(&log, &ns).await? {
                let mut asked = Vec::new();
                for shard in step {
                    if !has_nothing(&log, shard).await {
                        asked.push(shard);
                    }
                }
                steps.push(asked);
            }
            let asked = AskedPin {
                id: PinId::new_v4(),
                tenant: who.tenant(),
                namespace,
                ttl_ms,
            };
            let began = Instant::now();
            let made = Self::entries_made(&log, &steps, asked, until).await;
            let left = Duration::from_millis(ttl_ms).saturating_sub(began.elapsed());
            let failed = match made {
                Ok(()) if left.is_zero() => {
                    NotMade::No(unavailable("the read pin was over before it was made"))
                }
                Ok(()) => {
                    return Ok(MadePin {
                        id: asked.id,
                        left_ms: u64::try_from(left.as_millis()).unwrap_or(u64::MAX),
                    })
                }
                Err(failed) => failed,
            };
            Self::let_go(log.clone(), &steps, asked);
            match failed {
                NotMade::No(e) => return Err(e),
                NotMade::Again if Instant::now() + PAUSE >= until => {
                    return Err(unavailable("the namespace's shards keep changing"));
                }
                NotMade::Again => tokio::time::sleep(PAUSE).await,
            }
        }
    }

    async fn entries_made(
        log: &Log,
        steps: &Steps,
        asked: AskedPin,
        until: Instant,
    ) -> Result<(), NotMade> {
        let make = |shards: Vec<ShardId>, asked: AskedPin| async move {
            let calls = shards.into_iter().map(|shard| async move {
                let gives_nothing = async {
                    while !has_nothing(log, shard).await {
                        tokio::time::sleep(PAUSE).await;
                    }
                };
                let answer = tokio::select! {
                    answer = ask(log, shard, PinCall::Make(asked), until) => answer,
                    () = gives_nothing => return Err(NotMade::Again),
                };
                match answer.map_err(NotMade::No)? {
                    PinAnswer::Made(Some(entry)) => Ok((shard, entry)),
                    PinAnswer::Made(None) => {
                        let why = "this tenant has too many read pins in this namespace";
                        let why = GatewayError::InsufficientStorage(why.into());
                        Err(NotMade::No(why))
                    }
                    _ => Err(NotMade::No(unavailable(
                        "a shard gave another answer than was asked for",
                    ))),
                }
            });
            try_join_all(calls).await
        };
        let mut entries = Vec::new();
        for step in steps {
            entries.extend(make(step.clone(), asked).await?);
        }
        let is_whole = is_whole(log, &entries).await;
        is_whole.then_some(()).ok_or(NotMade::Again)
    }

    /// Release what was made of a pin that nobody was told of.
    fn let_go(log: Log, steps: &Steps, asked: AskedPin) {
        let shards = steps.concat();
        tokio::spawn(async move {
            let until = Instant::now() + MAKE_WITHIN;
            release(&log, &shards, asked.tenant, asked.id, until).await;
        });
    }

    /// [`GatewayOps::release_pin`](crate::ops::GatewayOps::release_pin).
    pub(super) async fn pin_released(
        &self,
        who: &Requester,
        by: ByPin,
    ) -> Result<(), GatewayError> {
        let log = self.log_with_pins()?;
        let until = Instant::now() + MAKE_WITHIN;
        self.its_floor(who.tenant(), by.namespace).await?;
        let ns = self.its(who.tenant(), by.namespace);
        let ns = ns.ok_or_else(|| no_namespace(by.namespace))?;
        crate::recording::saw(by.namespace, None);
        self.seen(who, by.namespace).await?;
        let steps = self.steps_of(&log, &ns).await?;
        let shards = steps.concat();
        let all = release(&log, &shards, who.tenant(), by.pin, until).await;
        self.forget(&shards, by.pin);
        if all {
            return Ok(());
        }
        Err(unavailable(
            "not every shard has released the read pin; it ends by its time",
        ))
    }

    /// What these shards said of the pin does not count any more.
    fn forget(&self, shards: &[ShardId], id: PinId) {
        self.known_entries().remove(&id);
        let told = self.pins.told.lock().lock_or_die("mem_gateway.pins.told");
        for told in shards.iter().filter_map(|shard| told.get(shard)) {
            let mut last = told.last.lock().lock_or_die("pins.told.last");
            if let Some((_, there)) = last.as_mut() {
                there.remove(&id);
            }
        }
    }

    fn known_entries(&self) -> std::sync::MutexGuard<'_, HashMap<PinId, Arc<Entries>>> {
        let known = self.pins.entries.lock();
        known.lock_or_die("mem_gateway.pins.entries")
    }

    /// Whether the shard's leader still has the pin, `now` or as of a moment ago (ADR-060
    /// D4).
    async fn pin_is_there(
        &self,
        log: &Log,
        shard: ShardId,
        (id, now): (PinId, bool),
        until: Instant,
    ) -> Result<bool, GatewayError> {
        let began = Instant::now();
        let told = {
            let mut all = self.pins.told.lock().lock_or_die("mem_gateway.pins.told");
            Arc::clone(all.entry(shard).or_default())
        };
        if let Some(is_there) = told.says(id, began, now) {
            return Ok(is_there);
        }
        let turn = tokio::time::timeout_at(until.into(), told.turn.lock()).await;
        let _turn = turn.map_err(|_| unavailable("a shard did not say which read pins it has"))?;
        if let Some(is_there) = told.says(id, began, now) {
            return Ok(is_there);
        }
        let asked_at = Instant::now();
        let PinAnswer::There(ids) = ask(log, shard, PinCall::Look, until).await? else {
            return Err(unavailable(
                "a shard gave another answer than was asked for",
            ));
        };
        let ids: HashSet<PinId> = ids.into_iter().collect();
        let is_there = ids.contains(&id);
        *told.last.lock().lock_or_die("pins.told.last") = Some((asked_at, ids));
        Ok(is_there)
    }

    /// The pin's entries, if every shard of it still has it.
    async fn entries_of(
        &self,
        log: &Log,
        ns: &Namespace,
        id: PinId,
        until: Instant,
    ) -> Result<Arc<Entries>, GatewayError> {
        let there = self.known_entries().get(&id).cloned();
        let its = |entry: &PinEntry| {
            let asked = &entry.asked;
            let same_place = asked.namespace == ns.id && same_tenant(asked.tenant, ns.tenant_id);
            asked.id == id && same_place
        };
        if let Some(entries) = there {
            if !entries.iter().all(|(_, entry)| its(entry)) {
                return Err(over());
            }
            self.all_there(log, &entries, id, until).await?;
            return Ok(entries);
        }
        let mut is_known_there = false;
        loop {
            let steps = self.steps_of(log, ns).await?;
            let mut entries = Vec::new();
            for shard in steps.iter().flatten().copied() {
                let pins = log.pins_here(shard).await;
                let pins = pins.map_err(|_| unavailable("this node has not got all the shards"))?;
                entries.extend(pins.into_iter().find(its).map(|pin| (shard, pin)));
            }
            if is_whole(log, &entries).await {
                self.all_there(log, &entries, id, until).await?;
                let entries = Arc::new(entries);
                let mut known = self.known_entries();
                if known.len() >= MOST_KNOWN {
                    known.clear();
                }
                known.insert(id, Arc::clone(&entries));
                return Ok(entries);
            }
            // Either this node is behind, or no shard has the pin.
            if !is_known_there {
                let asked = steps
                    .iter()
                    .flatten()
                    .copied()
                    .map(|shard| self.pin_is_there(log, shard, (id, true), until));
                is_known_there = try_join_all(asked).await?.contains(&true);
            }
            if !is_known_there {
                return Err(over());
            }
            if Instant::now() + PAUSE >= until {
                return Err(unavailable("this node has not got all of the read pin yet"));
            }
            tokio::time::sleep(PAUSE).await;
        }
    }

    async fn all_there(
        &self,
        log: &Log,
        entries: &Entries,
        id: PinId,
        until: Instant,
    ) -> Result<(), GatewayError> {
        let shards = entries.iter().map(|(shard, _)| *shard);
        let asked = shards.map(|shard| self.pin_is_there(log, shard, (id, false), until));
        let there = try_join_all(asked).await?;
        if !there.contains(&false) {
            return Ok(());
        }
        self.known_entries().remove(&id);
        Err(over())
    }

    /// What a pinned read is answered from and judged by. Nothing else of the store may be
    /// used for it.
    async fn by_pin(
        &self,
        who: &Requester,
        by: ByPin,
    ) -> Result<(PinnedView, Counts), GatewayError> {
        let log = self.log_with_pins()?;
        let until = Instant::now() + gateway_read_retry_budget();
        let (ns, _) = self.takes_pins(who, by.namespace, until).await?;
        let Some(counts) = self.what_counts(who.tenant(), by.namespace).await? else {
            let why = "read pins need a cluster that keeps rights";
            return Err(GatewayError::OperationNotSupported(why.into()));
        };
        let entries = self.entries_of(&log, &ns, by.pin, until).await?;
        // This node may be on its way to one of the positions.
        let states = self.compositions.pinned();
        let is_past = |(shard, entry): &(ShardId, PinEntry)| {
            let applied = self.compositions.applied(*shard);
            states.at(*shard, entry.position).is_some()
                || applied.is_ok_and(|applied| applied > entry.position)
        };
        let arrived = || entries.iter().all(is_past);
        self.compositions
            .hydration()
            .wait_until(until, arrived)
            .await;
        let view = PinnedView::of(states, ns.shard_id, &entries);
        let why = "this node has not kept the state of the read pin; another one may have";
        let view = view.ok_or_else(|| unavailable(why))?;
        // Before anything is looked for: whether it is there is not told by which answer comes.
        let has = view.has(&counts.now.judged_by);
        if !has.map_err(|e| composition_error(&e.into()))? {
            return Err(judged_later());
        }
        Ok((view, counts))
    }

    /// The object as the pin has it, if `who` may do this with it now.
    ///
    /// # Errors
    /// `AccessDenied`. `NotFound`: it was not there, or they may not know of it.
    /// `PreconditionFailed`: the pin is over. `ServiceUnavailable`: this node cannot tell,
    /// or never will by this pin (ADR-060 D4, D6).
    pub(super) async fn pinned_object(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
        wants: Wants,
    ) -> Result<Composition, GatewayError> {
        let (view, counts) = self.by_pin(who, by).await?;
        let missing = || match which {
            ObjectRef::Id(id) => composition_missing(id),
            ObjectRef::Name(name) => GatewayError::NotFound(format!("name not found: {name}")),
        };
        let name = match which {
            ObjectRef::Name(name) => name.to_owned(),
            ObjectRef::Id(id) => {
                let found = view.object(id).map_err(|e| composition_error(&e.into()))?;
                // An id is not a way in (ADR-059 D1): what counts is whether its name leads to
                // it in this namespace, which is asked below.
                let name = found.and_then(|(_, name)| name).ok_or_else(missing)?;
                let name = counts.key.open(&name.name);
                name.map_err(|e| name_error(&e.into()))?
            }
        };
        let seen = &counts.now.judged_by;
        let look = self
            .compositions
            .look_pinned(&view, by.namespace, &name, seen, &*counts.key);
        let look = whole(look.map_err(|e| name_error(&e))?)?;
        let verdict = Judge::new(who, &counts.now.rights, &look).says(wants);
        match heard(&counts, look.there.as_ref(), verdict) {
            Verdict::Yes => {}
            Verdict::Refused => return Err(GatewayError::AccessDenied),
            Verdict::NotThere => return Err(missing()),
        }
        let Look { there, .. } = look;
        let object = there.map(|there| there.object).filter(|object| {
            let is_it = match which {
                ObjectRef::Id(id) => object.id == id,
                ObjectRef::Name(_) => true,
            };
            is_it && object.node.is_file() && same_tenant(object.tenant_id, who.tenant())
        });
        object.ok_or_else(missing)
    }

    /// What a listing by the pin shows to `who`, as [`Self::names_for`].
    pub(super) async fn pinned_names(
        &self,
        who: &Requester,
        by: ByPin,
        prefix: &str,
    ) -> Result<Vec<(String, kiseki_composition::look::There)>, GatewayError> {
        let (view, counts) = self.by_pin(who, by).await?;
        let seen = &counts.now.judged_by;
        let comps = &self.compositions;
        let below = comps.look_below_pinned(&view, by.namespace, prefix, seen, &*counts.key);
        let below = whole(below.map_err(|e| name_error(&e))?)?;
        Self::names_shown(who, &counts, below)
    }
}

/// A look by a pin cannot wait for what the pin has not got.
fn whole<T>(looked: Looked<T>) -> Result<T, GatewayError> {
    match looked {
        Looked::All(look) => Ok(*look),
        Looked::Behind(_) => Err(judged_later()),
    }
}

fn judged_later() -> GatewayError {
    unavailable(
        "rights here changed after the read pin was made, so it cannot be judged by; \
         make another",
    )
}

fn no_namespace(id: NamespaceId) -> GatewayError {
    GatewayError::NamespaceNotFound(format!("namespace not found: {}", id.0))
}

#[cfg(test)]
mod tests;
