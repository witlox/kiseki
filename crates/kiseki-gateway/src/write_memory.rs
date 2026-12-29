//! The memory for files that clients have written to and that are not stored
//! yet. A file is held whole for that, over NFS and the native POSIX verbs. One
//! limit covers all namespaces of a node, or one tenant could use up the memory
//! of a node that others use too (A-E4).
//!
//! Who finds no room gets a place in a queue. In a tenant nobody passes a
//! request that came earlier: a large one would lose to small ones for ever.
//! Between tenants they go by turns, or one with many clients would keep the
//! others waiting. The place is kept while the client is told to ask again.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::{CompositionId, OrgId};
use parking_lot::Mutex;
use tokio::sync::futures::Notified;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use crate::error::GatewayError;

/// How long a request waits for room before its client is told to ask again.
const ROOM_WAIT: Duration = Duration::from_millis(500);

/// How long a place is kept for a client that does not ask again. The NFS
/// clients of Linux do after 5 s, and after 15 s at most.
const PLACE_KEPT: Duration = Duration::from_secs(20);

/// How long a place keeps other tenants from room that is free.
const CLAIMED_WITHIN: Duration = Duration::from_secs(6);

/// Places of one tenant. Who gets none comes after all that have one.
const PLACES: usize = 64;

/// Where there is no room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Full {
    /// Never for this file: it is larger than what one tenant gets.
    TooLarge,
    /// In what one tenant gets.
    Tenant,
    /// On the node.
    Node,
    /// The file is being stored to make room, and takes no writes until then.
    Leaving,
}

/// A request for room that was not met yet. One for each file.
struct Place {
    file: CompositionId,
    tenant: OrgId,
    more: u64,
    /// So many of its tenant's are before it.
    nth: usize,
    /// When it was last asked for.
    asked: Instant,
    /// Since when there is room for it.
    free: Option<Instant>,
    /// The longest time between two requests for it. Clients take longer each
    /// time that they are told to ask again.
    gap: Duration,
    /// It is in the way of its own tenant only, until it is asked for again: it
    /// left room free for long.
    lapsed: bool,
    /// A request waited for it, and its client was told to ask again.
    refused: bool,
}

/// Who waits for room that a tenant could make.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Wanted {
    /// The tenant itself.
    Here,
    /// Another one.
    Elsewhere,
}

/// Bytes, of all and of each tenant.
#[derive(Clone, Default)]
struct Bytes {
    all: u64,
    by_tenant: HashMap<OrgId, u64>,
}

impl Bytes {
    fn of(&self, tenant: OrgId) -> u64 {
        self.by_tenant.get(&tenant).copied().unwrap_or(0)
    }

    fn add(&mut self, tenant: OrgId, more: u64) {
        self.all += more;
        *self.by_tenant.entry(tenant).or_default() += more;
    }

    fn take_away(&mut self, tenant: OrgId, bytes: u64) {
        self.all -= bytes;
        if let Some(of) = self.by_tenant.get_mut(&tenant) {
            *of -= bytes;
            if *of == 0 {
                self.by_tenant.remove(&tenant);
            }
        }
    }
}

#[derive(Default)]
struct Use {
    held: Bytes,
    /// Those of them whose files are being stored to make room.
    leaving: Bytes,
    /// In the order in which they get room.
    queue: VecDeque<Place>,
    /// When each tenant got room last, by the count of all times.
    served: HashMap<OrgId, u64>,
    times: u64,
    /// Bytes of the requests that wait now.
    bodies: Bytes,
    /// When the log last said that there is no room.
    told: Option<Instant>,
}

/// What the first places of the queue get before anybody behind them.
#[derive(Default)]
struct Ahead {
    by_tenant: HashMap<OrgId, u64>,
    all: u64,
}

impl Ahead {
    fn add(&mut self, held: &Bytes, share: u64, place: &Place) {
        let mine = self.by_tenant.entry(place.tenant).or_default();
        // More than its share a tenant does not get, however much it asks for.
        let free = share.saturating_sub(held.of(place.tenant));
        let before = (*mine).min(free);
        *mine = mine.saturating_add(place.more);
        if !place.lapsed {
            self.all += (*mine).min(free) - before;
        }
    }

    /// What is full for one that is behind them.
    fn full_for(&self, held: &Bytes, limit: u64, tenant: OrgId, more: u64) -> Option<Full> {
        let mine = self.by_tenant.get(&tenant).copied().unwrap_or(0);
        let mine = mine.saturating_add(held.of(tenant)).saturating_add(more);
        if mine > limit / 2 {
            return Some(Full::Tenant);
        }
        let all = held.all.saturating_add(self.all).saturating_add(more);
        (all > limit).then_some(Full::Node)
    }
}

impl Use {
    /// Take the places out that nobody asks for, and put the others in order.
    /// Whether anybody may have room now who had none.
    fn settle(&mut self, limit: u64) -> bool {
        let (now, held, places) = (Instant::now(), &self.held, self.queue.len());
        self.queue.retain(|p| now - p.asked < PLACE_KEPT);
        let mut places_of = HashMap::new();
        for place in &mut self.queue {
            let nth = places_of.entry(place.tenant).or_default();
            place.nth = *nth;
            *nth += 1;
        }
        let served = &self.served;
        // The first of each tenant before the second of any, and of those the
        // tenant that got none for longest.
        let turn = |p: &Place| (p.nth, served.get(&p.tenant).copied().unwrap_or(0));
        // Equal ones stay as they are, so a tenant's own never change places.
        self.queue.make_contiguous().sort_by_key(turn);
        let mut lapsed = false;
        let mut ahead = Ahead::default();
        for place in &mut self.queue {
            place.free = match ahead.full_for(held, limit, place.tenant, place.more) {
                None => place.free.or(Some(now)),
                Some(_) => None,
            };
            let claimed_within = CLAIMED_WITHIN.max(place.gap * 2);
            if !place.lapsed && place.free.is_some_and(|free| now - free >= claimed_within) {
                place.lapsed = true;
                lapsed = true;
            }
            ahead.add(held, limit / 2, place);
        }
        lapsed || self.queue.len() < places
    }

    fn place_of(&mut self, file: CompositionId) -> Option<&mut Place> {
        self.queue.iter_mut().find(|p| p.file == file)
    }
}

impl kiseki_advisory::served::OwnUse for WriteMemory {
    fn held_by(&self, tenants: &[OrgId]) -> Vec<u64> {
        Self::held_by(self, tenants)
    }

    fn share(&self) -> u64 {
        self.largest_file()
    }
}

/// See the module.
pub struct WriteMemory {
    limit: u64,
    held: Mutex<Use>,
    /// Places in the queue.
    places: AtomicUsize,
    /// Somebody waits for room.
    wanted: Notify,
    /// There may be room for one that waits.
    freed: Notify,
    /// Of one file at a time, see [`Room::grow_over`].
    over: Arc<Semaphore>,
}

impl WriteMemory {
    /// `limit` bytes for the node. One tenant gets half of them.
    #[must_use]
    pub fn new(limit: u64) -> Arc<Self> {
        Arc::new(Self {
            limit,
            held: Mutex::default(),
            places: AtomicUsize::new(0),
            wanted: Notify::new(),
            freed: Notify::new(),
            over: Arc::new(Semaphore::new(1)),
        })
    }

    /// `KISEKI_WRITE_MEMORY_MB`, or a sixth of the memory of this node: storing a
    /// file takes two more copies of it, and a third if it is written to then.
    #[must_use]
    pub fn of_this_node() -> Arc<Self> {
        const NAME: &str = "KISEKI_WRITE_MEMORY_MB";
        let set = std::env::var(NAME).ok();
        let limit = set.as_deref().and_then(megabytes);
        if let (Some(value), None) = (&set, limit) {
            tracing::warn!(
                value,
                "{NAME} is not a number of megabytes; using the default"
            );
        }
        Self::new(limit.unwrap_or_else(|| memory_of_this_node() / 6))
    }

    /// Bytes held now.
    #[must_use]
    pub fn held(&self) -> u64 {
        self.held.lock().held.all
    }

    /// The largest file that a client can write to: what one tenant gets.
    #[must_use]
    pub fn largest_file(&self) -> u64 {
        self.limit / 2
    }

    /// Bytes that each of `tenants` holds now.
    #[must_use]
    pub fn held_by(&self, tenants: &[OrgId]) -> Vec<u64> {
        let held = self.held.lock();
        tenants.iter().map(|tenant| held.held.of(*tenant)).collect()
    }

    /// Resolves when a request waits for room that `tenant` could make.
    pub(crate) async fn wanted_from(&self, tenant: OrgId) {
        loop {
            let wanted = self.wanted.notified();
            if self.is_wanted_from(tenant).is_some() {
                return;
            }
            wanted.await;
        }
    }

    /// Who has a place in the queue that is not free yet, and will not be when
    /// the files that are being stored are gone, and `tenant` has files in its
    /// way.
    pub(crate) fn is_wanted_from(&self, tenant: OrgId) -> Option<Wanted> {
        if self.places.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut held = self.held.lock();
        self.settle(&mut held);
        let mut soon = held.held.clone();
        for (tenant, bytes) in &held.leaving.by_tenant {
            soon.take_away(*tenant, *bytes);
        }
        let mut ahead = Ahead::default();
        let wanted = held.queue.iter().filter_map(|place| {
            let full = ahead.full_for(&soon, self.limit, place.tenant, place.more);
            ahead.add(&soon, self.largest_file(), place);
            match full? {
                _ if place.tenant == tenant => Some(Wanted::Here),
                Full::Node => Some(Wanted::Elsewhere),
                _ => None,
            }
        });
        wanted.max()
    }

    /// Room for a file, for whoever has locked it: none yet.
    pub(crate) fn room(self: &Arc<Self>, tenant: OrgId, file: CompositionId) -> Room {
        Room {
            memory: Arc::clone(self),
            tenant,
            file,
            bytes: 0,
            leaving: false,
            over: None,
        }
    }

    /// Whether the file's place in the queue is free. `None` if it has none.
    fn is_free(&self, file: CompositionId) -> Option<bool> {
        let mut held = self.held.lock();
        self.settle(&mut held);
        held.place_of(file).map(|p| p.free.is_some())
    }

    fn settle(&self, held: &mut Use) {
        if held.settle(self.limit) {
            self.places.store(held.queue.len(), Ordering::Release);
            self.look_again();
        }
    }

    /// The file has what it needs, or needs nothing any more.
    fn give_up_place(&self, file: CompositionId) {
        if self.places.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut held = self.held.lock();
        let places = held.queue.len();
        held.queue.retain(|p| p.file != file);
        self.places.store(held.queue.len(), Ordering::Release);
        if held.queue.len() < places {
            self.look_again();
        }
    }

    /// Whoever waits looks again.
    pub(crate) fn look_again(&self) {
        self.freed.notify_waiters();
    }

    /// `more` bytes for the file, when it is its turn in the queue, or before
    /// all that wait if it is the file's own `turn`.
    fn take(&self, tenant: OrgId, file: CompositionId, more: u64, turn: bool) -> Result<(), Full> {
        let mut held = self.held.lock();
        self.settle(&mut held);
        let place = held.queue.iter().position(|p| p.file == file);
        let mut ahead = Ahead::default();
        // A new one comes last, until it has its place in the order.
        let earlier = if turn {
            0
        } else {
            place.unwrap_or(held.queue.len())
        };
        for place in held.queue.iter().take(earlier) {
            ahead.add(&held.held, self.largest_file(), place);
        }
        let Some(full) = ahead.full_for(&held.held, self.limit, tenant, more) else {
            held.held.add(tenant, more);
            if let Some(place) = place {
                held.queue.remove(place);
                self.places.store(held.queue.len(), Ordering::Release);
                // Others that wait for this file need no room now.
                self.look_again();
            }
            held.times += 1;
            let now = held.times;
            held.served.insert(tenant, now);
            return Ok(());
        };
        let asked = Instant::now();
        if let Some(place) = place.and_then(|p| held.queue.get_mut(p)) {
            place.more = more;
            place.gap = place.gap.max(asked - place.asked);
            place.asked = asked;
            place.lapsed = false;
        } else if held.queue.iter().filter(|p| p.tenant == tenant).count() < PLACES {
            held.queue.push_back(Place {
                file,
                tenant,
                more,
                nth: 0,
                asked,
                gap: Duration::ZERO,
                free: None,
                lapsed: false,
                refused: false,
            });
            self.places.store(held.queue.len(), Ordering::Release);
        }
        drop(held);
        self.wanted.notify_waiters();
        Err(full)
    }

    fn say(&self, full: Full) {
        const EVERY: Duration = Duration::from_secs(60);
        let mut held = self.held.lock();
        if held.told.is_some_and(|told| told.elapsed() < EVERY) {
            return;
        }
        held.told = Some(Instant::now());
        tracing::warn!(
            ?full,
            held = held.held.all,
            limit = self.limit,
            waiting = held.queue.len(),
            "no room for what clients write to files; they are told to ask again"
        );
    }
}

/// What one file takes. It belongs to the file's buffer, or to a request that
/// has the file locked: one that waits has none, or storing the file would not
/// give it back.
pub(crate) struct Room {
    memory: Arc<WriteMemory>,
    tenant: OrgId,
    file: CompositionId,
    bytes: u64,
    /// The file is being stored to make room.
    leaving: bool,
    /// It went over the limit.
    over: Option<OwnedSemaphorePermit>,
}

impl Room {
    /// Have room for a file of `size` bytes. It keeps what it has if there is
    /// none, or if the file is smaller now.
    pub(crate) fn grow(&mut self, size: u64) -> Result<(), Full> {
        self.grow_in(size, false)
    }

    /// The same, before those that wait. A file whose turn it is has some of
    /// the room that they wait for, and if it waited for them, nobody went on.
    pub(crate) fn grow_in_turn(&mut self, size: u64) -> Result<(), Full> {
        self.grow_in(size, true)
    }

    fn grow_in(&mut self, size: u64, turn: bool) -> Result<(), Full> {
        let more = size.saturating_sub(self.bytes);
        if more == 0 {
            self.memory.give_up_place(self.file);
            return Ok(());
        }
        if size > self.memory.largest_file() {
            return Err(Full::TooLarge);
        }
        self.memory.take(self.tenant, self.file, more, turn)?;
        self.count(more);
        Ok(())
    }

    /// `more` of the bytes held are this file's.
    fn count(&mut self, more: u64) {
        self.bytes += more;
        if self.leaving {
            let mut held = self.memory.held.lock();
            held.leaving.add(self.tenant, more);
        }
    }

    pub(crate) fn is_leaving(&self) -> bool {
        self.leaving
    }

    /// Whether the file is being stored to make room. It takes no writes that
    /// could wait until then, or it would never go.
    pub(crate) fn set_leaving(&mut self, leaving: bool) {
        if self.leaving != leaving {
            self.leaving = leaving;
            let mut held = self.memory.held.lock();
            if leaving {
                held.leaving.add(self.tenant, self.bytes);
            } else {
                held.leaving.take_away(self.tenant, self.bytes);
            }
        }
    }

    /// As [`Self::grow`] for a file that is held already, got larger on another
    /// node, and is stored next. Two of them could wait for each other's room,
    /// so one at a time gets it in any case. Whether it did.
    pub(crate) fn grow_over(&mut self, size: u64) -> bool {
        if self.grow(size).is_ok() {
            return true;
        }
        if self.over.is_none() {
            self.over = Arc::clone(&self.memory.over).try_acquire_owned().ok();
        }
        if self.over.is_none() {
            return false;
        }
        let more = size.saturating_sub(self.bytes);
        self.memory.held.lock().held.add(self.tenant, more);
        self.count(more);
        self.memory.give_up_place(self.file);
        true
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        // Without room its place in the queue is all that it has.
        if self.bytes == 0 {
            return;
        }
        // One that had to go has not had what it needs.
        if !self.leaving {
            self.memory.give_up_place(self.file);
        }
        self.set_leaving(false);
        let mut held = self.memory.held.lock();
        held.held.take_away(self.tenant, self.bytes);
        drop(held);
        self.memory.look_again();
    }
}

/// One request that may have to wait, with the data that it holds meanwhile.
pub(crate) struct Patience<'a> {
    memory: &'a WriteMemory,
    tenant: OrgId,
    file: CompositionId,
    until: Instant,
    body: u64,
    /// The body counts among those that wait.
    counted: bool,
}

impl<'a> Patience<'a> {
    pub(crate) fn new(
        memory: &'a WriteMemory,
        tenant: OrgId,
        file: CompositionId,
        body: usize,
    ) -> Self {
        Self {
            memory,
            tenant,
            file,
            until: Instant::now() + ROOM_WAIT,
            body: body as u64,
            counted: false,
        }
    }

    /// Whether the request may wait. What waits takes memory too. And one that
    /// was refused is not waited for again: on a connection that is served one
    /// request at a time, each would hold up all that come after it.
    fn may_wait(&mut self) -> bool {
        if self.counted {
            return true;
        }
        let memory = self.memory;
        let mut held = memory.held.lock();
        if held.place_of(self.file).is_some_and(|p| p.refused) {
            return false;
        }
        let mine = held.bodies.of(self.tenant);
        self.counted = mine == 0
            || (mine.saturating_add(self.body) <= memory.limit / 8
                && held.bodies.all.saturating_add(self.body) <= memory.limit / 4);
        if self.counted {
            held.bodies.add(self.tenant, self.body);
        }
        self.counted
    }

    /// Before an attempt, for [`Self::wait`] after it: or room that is made in
    /// between goes unnoticed.
    pub(crate) fn freed(&self) -> Notified<'a> {
        self.memory.freed.notified()
    }

    /// Wait until it is worth another attempt. The caller has nothing locked.
    ///
    /// # Errors
    /// [`GatewayError::FileTooLarge`]: it never fits.
    /// [`GatewayError::ServiceUnavailable`]: ask again.
    pub(crate) async fn wait(
        &mut self,
        full: Full,
        mut freed: Notified<'a>,
    ) -> Result<(), GatewayError> {
        let memory = self.memory;
        if full == Full::TooLarge {
            return Err(GatewayError::FileTooLarge);
        }
        // Its place says nothing about a file that is being stored.
        let file = self.file;
        let look = || match full {
            Full::Leaving => None,
            _ => memory.is_free(file),
        };
        let mut free = look();
        while free != Some(true) {
            let woken = Instant::now() < self.until
                && self.may_wait()
                && tokio::time::timeout_at(self.until, freed).await.is_ok();
            // Room can come free without a word: other requests change who is
            // next, and places lapse.
            if !woken && look() == Some(true) {
                break;
            }
            if !woken {
                if let Some(place) = memory.held.lock().place_of(self.file) {
                    place.refused = true;
                }
                memory.say(full);
                return Err(no_room());
            }
            if free.is_none() {
                break;
            }
            freed = memory.freed.notified();
            free = look();
            // It had a place and has none now: another request for the file got
            // room, or it was given up. Nobody may free any for this one.
            if free.is_none() {
                break;
            }
        }
        Ok(())
    }
}

impl Drop for Patience<'_> {
    fn drop(&mut self) {
        if self.counted {
            let mut held = self.memory.held.lock();
            held.bodies.take_away(self.tenant, self.body);
        }
    }
}

/// The client is to ask again.
pub(crate) fn no_room() -> GatewayError {
    GatewayError::ServiceUnavailable("too much is written to files that are not stored yet".into())
}

/// 0 would refuse every write.
fn megabytes(value: &str) -> Option<u64> {
    let megabytes = value.trim().parse::<u64>().ok()?.checked_mul(1 << 20);
    megabytes.filter(|m| *m > 0)
}

/// The smallest of what the machine has and what this process may use. 8 GiB if
/// nothing can be read.
fn memory_of_this_node() -> u64 {
    let machine = std::fs::read_to_string("/proc/meminfo").ok();
    let machine = machine.as_deref().and_then(mem_total);
    let mine = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let allowed = limit_of_cgroups(Path::new("/sys/fs/cgroup"), &mine);
    machine.into_iter().chain(allowed).min().unwrap_or(8 << 30)
}

fn mem_total(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let kilobytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kilobytes.checked_mul(1024)
}

/// The smallest memory limit of the control groups that a process is in, and of
/// those around them. `mine` is its `/proc/self/cgroup`. In a container the path
/// may not exist, and the container's own limit is at the top.
fn limit_of_cgroups(root: &Path, mine: &str) -> Option<u64> {
    let mut limits = Vec::new();
    for line in mine.lines() {
        let mut parts = line.splitn(3, ':').skip(1);
        let (Some(kind), Some(path)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (root, file) = if kind.is_empty() {
            (root.to_owned(), "memory.max")
        } else if kind.split(',').any(|k| k == "memory") {
            (root.join("memory"), "memory.limit_in_bytes")
        } else {
            continue;
        };
        for at in Path::new(path.trim_start_matches('/')).ancestors() {
            let limit = std::fs::read_to_string(root.join(at).join(file));
            limits.extend(limit.ok().and_then(|l| l.trim().parse::<u64>().ok()));
        }
    }
    limits.into_iter().min()
}
#[cfg(test)]
mod tests {
    use super::*;

    const A: OrgId = OrgId(uuid::Uuid::from_u128(1));
    const B: OrgId = OrgId(uuid::Uuid::from_u128(2));
    const C: OrgId = OrgId(uuid::Uuid::from_u128(3));
    const D: OrgId = OrgId(uuid::Uuid::from_u128(4));

    fn of(memory: &Arc<WriteMemory>, tenant: OrgId, file: u128) -> Room {
        memory.room(tenant, id(file))
    }

    fn id(file: u128) -> CompositionId {
        CompositionId(uuid::Uuid::from_u128(file))
    }

    /// I-WA5: what a tenant is told of its use is its own, whatever the others hold.
    #[test]
    fn a_tenants_use_is_what_it_holds_itself() {
        use kiseki_advisory::served::OwnUse;
        let memory = WriteMemory::new(100);
        let (mut a, mut b) = (of(&memory, A, 1), of(&memory, B, 2));
        a.grow(10).unwrap();
        assert_eq!(OwnUse::held_by(&*memory, &[A, B]), [10, 0]);
        b.grow(40).unwrap();
        assert_eq!(OwnUse::held_by(&*memory, &[A, B]), [10, 40]);
        assert_eq!(OwnUse::share(&*memory), 50);
    }

    #[test]
    fn a_tenant_gets_half_and_all_get_the_limit() {
        let memory = WriteMemory::new(100);
        let mut a = of(&memory, A, 1);
        assert_eq!(a.grow(51), Err(Full::TooLarge));
        assert_eq!(memory.held(), 0);
        a.grow(30).unwrap();
        a.grow(20).unwrap(); // It has more already.
        a.grow(40).unwrap();
        assert_eq!(of(&memory, A, 2).grow(11), Err(Full::Tenant));
        let mut b = of(&memory, B, 3);
        b.grow(50).unwrap();
        assert_eq!(of(&memory, C, 4).grow(11), Err(Full::Node));
        assert_eq!(memory.held(), 90);
        drop((a, b));
        assert_eq!(memory.held(), 0);
        assert!(memory.held.lock().held.by_tenant.is_empty());
    }

    /// Nobody passes one of the same tenant that came earlier, and a tenant that
    /// has its share is in nobody's way.
    #[tokio::test(start_paused = true)]
    async fn first_come_first_served() {
        let memory = WriteMemory::new(100);
        let mut a = of(&memory, A, 1);
        a.grow(30).unwrap();
        let mut large = of(&memory, A, 2);
        assert_eq!(large.grow(40), Err(Full::Tenant));
        // 20 are free for A, but the large one is first.
        let mut small = of(&memory, A, 3);
        assert_eq!(small.grow(1), Err(Full::Tenant));
        // It cannot get more than A's share, so B has its own.
        let mut b = of(&memory, B, 4);
        b.grow(50).unwrap();
        drop(a);
        assert_eq!(small.grow(11), Err(Full::Tenant));
        large.grow(40).unwrap();
        small.grow(10).unwrap();
    }

    /// However many files of others wait, a tenant gets its turn.
    #[tokio::test(start_paused = true)]
    async fn tenants_take_turns() {
        let memory = WriteMemory::new(100);
        let mut held: VecDeque<Room> = [(A, 1), (B, 2)]
            .map(|(tenant, file)| {
                let mut room = of(&memory, tenant, file);
                room.grow(50).unwrap();
                room
            })
            .into();
        let mut waiting: Vec<_> = (0..20)
            .map(|i| of(&memory, if i % 2 == 0 { A } else { B }, 10 + i))
            .collect();
        for room in &mut waiting {
            assert!(room.grow(50).is_err());
        }
        // C came last, and is the only one that got nothing yet.
        let mut c = of(&memory, C, 99);
        assert_eq!(c.grow(10), Err(Full::Node));
        drop(held.pop_front());
        assert_eq!(waiting[0].grow(50), Err(Full::Node));
        c.grow(10).unwrap();
        // With C out of the way the others go by turns too, each in its order.
        drop(c);
        let mut order = Vec::new();
        for _ in 0..6 {
            let next = waiting.iter_mut().position(|r| r.grow(50).is_ok());
            let next = waiting.remove(next.expect("one of them gets room"));
            order.push(next.tenant == A);
            held.push_back(next);
            drop(held.pop_front());
        }
        assert_eq!(order, [true, false, true, false, true, false]);
    }

    /// However many files of a tenant wait, one of them is before the first of
    /// another tenant.
    #[test]
    fn many_files_are_one_turn() {
        let memory = WriteMemory::new(100);
        let mut held: Vec<Room> = [(A, 1, 30), (B, 2, 30), (C, 3, 20), (C, 4, 20)]
            .map(|(tenant, file, size)| {
                let mut room = of(&memory, tenant, file);
                room.grow(size).unwrap();
                room
            })
            .into();
        let [mut a, mut second, mut b] =
            [(A, 11), (A, 12), (B, 13)].map(|(tenant, file)| of(&memory, tenant, file));
        for room in [&mut a, &mut second, &mut b] {
            assert!(room.grow(10).is_err());
        }
        drop(held.pop());
        assert!(second.grow(10).is_err());
        b.grow(10).unwrap();
        a.grow(10).unwrap();
    }

    /// After how many files stored A gets room for one, if its client asks after
    /// these seconds, and then each time after the last of them. B and C always
    /// have a file that waits, and take what is free at once.
    async fn stored_before_a(gaps: &[u64]) -> usize {
        let memory = WriteMemory::new(100);
        let mut held: VecDeque<Room> = [(B, 1), (C, 2)]
            .map(|(tenant, file)| {
                let mut room = of(&memory, tenant, file);
                room.grow(50).unwrap();
                room
            })
            .into();
        let mut waiting: Vec<Room> = Vec::new();
        assert!(of(&memory, A, 3).grow(50).is_err());
        for round in 0..100 {
            for tenant in [B, C] {
                if !waiting.iter().any(|r| r.tenant == tenant) {
                    let mut next = of(
                        &memory,
                        tenant,
                        100 + waiting.len() as u128 + 2 * round as u128,
                    );
                    assert!(next.grow(50).is_err());
                    waiting.push(next);
                }
            }
            drop(held.pop_front());
            for _ in 0..=*gaps.get(round).or(gaps.last()).unwrap() {
                if let Some(next) = waiting.iter_mut().position(|r| r.grow(50).is_ok()) {
                    held.push_back(waiting.remove(next));
                }
                tokio::time::advance(Duration::from_secs(1)).await;
            }
            if of(&memory, A, 3).grow(50).is_ok() {
                return round;
            }
        }
        panic!("A gets no room");
    }

    /// A client that came late once, or always does, has its turn too.
    #[tokio::test(start_paused = true)]
    async fn who_comes_late_has_a_turn() {
        assert_eq!(stored_before_a(&[4]).await, 0);
        assert_eq!(stored_before_a(&[8, 4]).await, 1);
        assert_eq!(stored_before_a(&[8]).await, 1);
        assert_eq!(stored_before_a(&[14]).await, 1);
    }

    /// Room can come free without a word. Who waited for it gets it all the
    /// same, and nobody waits for longer than the time for a request.
    #[tokio::test(start_paused = true)]
    async fn the_last_look_is_at_the_end() {
        let memory = WriteMemory::new(100);
        let [mut a, mut b, mut c] =
            [(A, 1), (B, 2), (C, 3)].map(|(tenant, file)| of(&memory, tenant, file));
        a.grow(20).unwrap();
        c.grow(50).unwrap();
        b.grow(18).unwrap();
        // A is before B until it gets room once more.
        assert!(of(&memory, A, 4).grow(20).is_err());
        let full = of(&memory, B, 5).grow(10).unwrap_err();
        let mut asks = Patience::new(&memory, B, id(5), 1);
        let freed = asks.freed();
        let waiting = asks.wait(full, freed);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        a.grow_in_turn(21).unwrap();
        waiting.await.unwrap();

        let mut asks = Patience::new(&memory, A, id(6), 1);
        let began = Instant::now();
        loop {
            let freed = asks.freed();
            tokio::time::advance(ROOM_WAIT / 20).await;
            memory.look_again();
            if asks.wait(Full::Leaving, freed).await.is_err() {
                break;
            }
            assert!(began.elapsed() < 2 * ROOM_WAIT);
        }
    }

    /// Several requests can wait for one file. What the first one gets is
    /// enough for all, and nothing else may come free.
    #[tokio::test(start_paused = true)]
    async fn all_that_wait_for_a_file_go_on() {
        let memory = WriteMemory::new(100);
        let mut other = of(&memory, A, 1);
        other.grow(50).unwrap();
        let mut buffer = of(&memory, A, 2);
        let full = buffer.grow(40).unwrap_err();
        let (mut first, mut second) = (
            Patience::new(&memory, A, id(2), 1),
            Patience::new(&memory, A, id(2), 1),
        );
        let (one, two) = (first.freed(), second.freed());
        let first = async {
            first.wait(full, one).await.unwrap();
            buffer.grow(40).unwrap();
        };
        let second = async {
            // It looks after the first one was served.
            second.wait(full, two).await
        };
        let free = async {
            tokio::task::yield_now().await;
            drop(other);
        };
        let ((), second, ()) = tokio::join!(first, second, free);
        second.unwrap();
    }

    /// Room is not kept for who does not come for it.
    #[tokio::test(start_paused = true)]
    async fn a_place_does_not_last() {
        let memory = WriteMemory::new(100);
        let mut a = of(&memory, A, 1);
        a.grow(50).unwrap();
        assert_eq!(of(&memory, A, 2).grow(50), Err(Full::Tenant));
        // It is not free, so it stays until nobody has asked for long.
        tokio::time::advance(PLACE_KEPT / 2).await;
        assert_eq!(memory.is_wanted_from(A), Some(Wanted::Here));
        tokio::time::advance(PLACE_KEPT / 2).await;
        assert_eq!(memory.is_wanted_from(A), None);
        // It is free, and not claimed: it is in the way of its own tenant.
        assert_eq!(of(&memory, A, 2).grow(50), Err(Full::Tenant));
        drop(a);
        assert_eq!(of(&memory, A, 3).grow(1), Err(Full::Tenant));
        tokio::time::advance(PLACE_KEPT).await;
        of(&memory, A, 3).grow(1).unwrap();
    }

    /// However many places a tenant has, others wait for them once.
    #[tokio::test(start_paused = true)]
    async fn a_tenant_does_not_keep_others_out() {
        let memory = WriteMemory::new(100);
        {
            let mut full = [(A, 1), (B, 2)].map(|(t, f)| of(&memory, t, f));
            for room in &mut full {
                room.grow(50).unwrap();
            }
            for file in 10..20 {
                assert!(of(&memory, A, file).grow(50).is_err());
                assert!(of(&memory, B, 10 + file).grow(50).is_err());
            }
        }
        assert_eq!(memory.held(), 0);
        // C had its turn after them.
        memory.held.lock().served.insert(C, u64::MAX);
        let mut waited = Duration::ZERO;
        while of(&memory, C, 3).grow(1).is_err() {
            assert!(waited < CLAIMED_WITHIN, "{waited:?}");
            // They ask for all but the first ones, which could be served.
            for file in 11..20 {
                assert!(of(&memory, A, file).grow(50).is_err());
                assert!(of(&memory, B, 10 + file).grow(50).is_err());
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            waited += Duration::from_secs(1);
        }
        assert!(waited > Duration::ZERO);
        // One of them has its turn when it comes for it.
        of(&memory, A, 10).grow(49).unwrap();
    }

    /// Nor for a file that needs it no more.
    #[test]
    fn a_place_goes_with_its_need() {
        let memory = WriteMemory::new(100);
        let places = || memory.held.lock().queue.len();
        let [mut file, mut other] = [1, 2].map(|f| of(&memory, A, f));
        file.grow(20).unwrap();
        other.grow(20).unwrap();
        assert_eq!(file.grow(40), Err(Full::Tenant));
        assert_eq!(other.grow(21), Err(Full::Tenant));
        assert_eq!(places(), 2);
        // Another write to it needs no more than it has.
        file.grow(20).unwrap();
        other.grow(30).unwrap();
        assert_eq!(places(), 0);
        // It was stored.
        assert_eq!(file.grow(40), Err(Full::Tenant));
        drop(file);
        assert_eq!(places(), 0);
        // It was stored to make room, and its writer waits.
        assert_eq!(other.grow(51), Err(Full::TooLarge));
        let mut file = of(&memory, A, 1);
        file.grow(20).unwrap();
        assert_eq!(file.grow(40), Err(Full::Tenant));
        file.set_leaving(true);
        drop(file);
        assert_eq!(places(), 1);
        assert_eq!(memory.places.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_tenant_gets_so_many_places() {
        let memory = WriteMemory::new(100);
        let [mut a, mut b] = [(A, 1), (B, 2)].map(|(t, f)| of(&memory, t, f));
        a.grow(50).unwrap();
        b.grow(50).unwrap();
        for file in 0..PLACES as u128 + 9 {
            assert!(of(&memory, A, 100 + file).grow(1).is_err());
        }
        assert_eq!(memory.held.lock().queue.len(), PLACES);
        assert!(of(&memory, B, 3).grow(1).is_err());
        assert_eq!(memory.held.lock().queue.len(), PLACES + 1);
    }

    /// Room in a tenant's share is made by that tenant's files, and room on
    /// the node by anybody's. A place that is free wants nothing.
    #[tokio::test(start_paused = true)]
    async fn who_can_make_room() {
        const HERE: Option<Wanted> = Some(Wanted::Here);
        const ELSEWHERE: Option<Wanted> = Some(Wanted::Elsewhere);
        let memory = WriteMemory::new(100);
        let from = || [A, B, C].map(|t| memory.is_wanted_from(t));
        let [mut a, mut b] = [(A, 1), (B, 2)].map(|(t, f)| of(&memory, t, f));
        a.grow(45).unwrap();
        assert_eq!(of(&memory, A, 3).grow(10), Err(Full::Tenant));
        assert_eq!(from(), [HERE, None, None]);
        b.grow(50).unwrap();
        assert_eq!(of(&memory, C, 4).grow(10), Err(Full::Node));
        assert_eq!(from(), [ELSEWHERE, ELSEWHERE, HERE]);
        drop(a);
        assert_eq!(from(), [None; 3]);
        memory.held.lock().served.insert(D, u64::MAX);
        // 20 of the 50 that are free now belong to the two that came earlier.
        assert_eq!(of(&memory, D, 5).grow(31), Err(Full::Node));
        assert_eq!(from(), [ELSEWHERE; 3]);
        tokio::time::advance(CLAIMED_WITHIN).await;
        assert_eq!(from(), [None; 3]);
        of(&memory, D, 5).grow(31).unwrap();
    }

    /// What is on its way out is as good as free for whoever looks for more to
    /// store, and not yet for who waits.
    #[test]
    fn what_leaves_counts_until_it_is_gone() {
        let memory = WriteMemory::new(100);
        let mut files = [1, 2].map(|f| of(&memory, A, f));
        for file in &mut files {
            file.grow(20).unwrap();
        }
        let mut third = of(&memory, A, 3);
        assert_eq!(third.grow(30), Err(Full::Tenant));
        files[0].set_leaving(true);
        assert_eq!(memory.is_wanted_from(A), None);
        assert_eq!(third.grow(30), Err(Full::Tenant));
        // It could not be stored.
        files[0].set_leaving(false);
        assert!(memory.is_wanted_from(A).is_some());
        files[0].set_leaving(true);
        // Its turn: before the third one, for as much as there is.
        assert_eq!(files[1].grow(30), Err(Full::Tenant));
        files[1].grow_in_turn(30).unwrap();
        assert_eq!(files[1].grow_in_turn(31), Err(Full::Tenant));
        assert!(memory.is_wanted_from(A).is_some());
        drop(files);
        third.grow(30).unwrap();
        let held = memory.held.lock();
        assert_eq!((held.held.all, held.leaving.all), (30, 0));
        assert!(held.leaving.by_tenant.is_empty());
    }

    #[test]
    fn one_file_at_a_time_goes_over_the_limit() {
        let memory = WriteMemory::new(100);
        let mut files = [1, 2, 3].map(|f| of(&memory, A, f));
        for file in &mut files {
            file.grow(16).unwrap();
        }
        let got = files.each_mut().map(|f| f.grow_over(50));
        assert_eq!(got, [true, false, false]);
        assert_eq!(memory.held(), 50 + 16 + 16);
        assert!(files[0].grow_over(50));
        let [first, mut second, third] = files;
        drop(first);
        // This one fits, and the next one goes over.
        assert!(second.grow_over(34));
        assert!(second.grow_over(50));
        assert_eq!(memory.held(), 50 + 16);
        drop((second, third));
        assert_eq!(memory.held(), 0);
    }

    /// As the callers do.
    async fn with_room(
        asks: &mut Patience<'_>,
        room: &mut Room,
        size: u64,
    ) -> Result<(), GatewayError> {
        loop {
            let freed = asks.freed();
            match room.grow(size) {
                Ok(()) => return Ok(()),
                Err(full) => asks.wait(full, freed).await?,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_writer_waits_for_room_and_not_for_ever() {
        let memory = WriteMemory::new(100);
        let mut first = of(&memory, A, 1);
        first.grow(50).unwrap();
        let mut second = of(&memory, A, 2);
        let mut asks = Patience::new(&memory, A, second.file, 5);
        let began = Instant::now();
        let refused = with_room(&mut asks, &mut second, 1).await;
        assert!(matches!(refused, Err(GatewayError::ServiceUnavailable(_))));
        assert_eq!(began.elapsed(), ROOM_WAIT);
        // The time is for all of the request.
        let refused = with_room(&mut asks, &mut second, 1).await;
        assert!(matches!(refused, Err(GatewayError::ServiceUnavailable(_))));
        assert_eq!(began.elapsed(), ROOM_WAIT);
        let too_large = with_room(&mut asks, &mut second, 51).await;
        assert!(matches!(too_large, Err(GatewayError::FileTooLarge)));
        assert_eq!(memory.held.lock().bodies.all, 5);
        drop(asks);
        assert_eq!(memory.held.lock().bodies.all, 0);
        // Nor is the next request for the file waited for.
        let mut asks = Patience::new(&memory, A, second.file, 5);
        assert!(with_room(&mut asks, &mut second, 1).await.is_err());
        assert_eq!(began.elapsed(), ROOM_WAIT);
        let mut third = of(&memory, A, 3);
        let mut asks = Patience::new(&memory, A, third.file, 5);
        let free = async {
            tokio::task::yield_now().await;
            // Nothing is free yet.
            memory.look_again();
            tokio::task::yield_now().await;
            drop(first);
        };
        let (got, ()) = tokio::join!(with_room(&mut asks, &mut third, 49), free);
        got.unwrap();
        assert_eq!(began.elapsed(), ROOM_WAIT);
        second.grow(1).unwrap();
        assert_eq!(memory.is_wanted_from(A), None);
    }

    /// An attempt can mean to read the file, so it waits for its own room.
    #[tokio::test(start_paused = true)]
    async fn room_for_others_wakes_nobody() {
        let memory = WriteMemory::new(100);
        let mut first = of(&memory, A, 1);
        first.grow(50).unwrap();
        let full = of(&memory, A, 2).grow(40).unwrap_err();
        let mut asks = Patience::new(&memory, A, id(2), 5);
        let freed = asks.freed();
        let waiting = asks.wait(full, freed);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        memory.look_again();
        assert!(futures::poll!(&mut waiting).is_pending());
        drop(first);
        assert!(futures::poll!(&mut waiting).is_ready());
    }

    /// The data of requests that wait is limited too, for each tenant.
    #[tokio::test(start_paused = true)]
    async fn too_many_do_not_wait() {
        const NOT: Duration = Duration::ZERO;
        let memory = WriteMemory::new(800);
        let mut full = [(A, 1), (B, 2)].map(|(t, f)| of(&memory, t, f));
        for room in &mut full {
            room.grow(400).unwrap();
        }
        let ask = |tenant, file, body| {
            let mut room = of(&memory, tenant, file);
            let memory = &memory;
            async move {
                let began = Instant::now();
                let mut asks = Patience::new(memory, tenant, room.file, body);
                assert!(with_room(&mut asks, &mut room, 1).await.is_err());
                began.elapsed()
            }
        };
        let waited = tokio::join!(ask(A, 3, 200), ask(A, 4, 1), ask(B, 5, 1), ask(B, 6, 100));
        assert_eq!(waited, (ROOM_WAIT, NOT, ROOM_WAIT, NOT));
        let waited = tokio::join!(ask(A, 7, 60), ask(A, 8, 40), ask(A, 9, 1));
        assert_eq!(waited, (ROOM_WAIT, ROOM_WAIT, NOT));
    }

    #[test]
    fn the_default_is_read_from_the_system() {
        let meminfo = "MemFree:  1 kB\nMemTotal:       16384 kB\nSwapTotal: 5 kB\n";
        assert_eq!(mem_total(meminfo), Some(16 << 20));
        assert_eq!(mem_total("MemTotal: many kB"), None);
        assert_eq!(megabytes(" 512 "), Some(512 << 20));
        for wrong in ["1 GB", "0", "-1", ""] {
            assert_eq!(megabytes(wrong), None, "{wrong}");
        }
        assert!(memory_of_this_node() > 0);
        let root = tempfile::tempdir().unwrap();
        for (path, limit) in [
            ("memory.max", "max"),
            ("a/memory.max", "500\n"),
            ("a/b/memory.max", "700\n"),
            ("memory/c/memory.limit_in_bytes", "300\n"),
        ] {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, limit).unwrap();
        }
        let limit = |mine| limit_of_cgroups(root.path(), mine);
        assert_eq!(limit("0::/a/b\n"), Some(500));
        assert_eq!(limit("0::/\n"), None);
        assert_eq!(limit("5:cpu:/c\n4:hugetlb,memory:/c/gone\n"), Some(300));
    }
}
