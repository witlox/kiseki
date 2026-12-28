//! The security contexts of a tenant's clients at this node, and how many there may be
//! (ADR-059 D3, "NFS: Kerberos", points 5, 7 and 10).

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::{Signs, Ticket};

/// What a client names its context by. No two have the same, on whichever node: without proof of
/// the server a copy of what somebody sent makes a context with their keys.
pub(super) type Handle = [u8; 16];

/// How far behind the highest number a call may come (RFC 2203 §5.3.3.1).
pub(super) const WINDOW: u32 = 1024;
/// One more than the highest number that a call may have.
pub(super) const NUMBERS: u32 = 1 << 31;

/// So many contexts there may be.
#[derive(Clone, Copy)]
struct Limits {
    of_a_tenant: usize,
    of_somebody: usize,
}

/// Those in which somebody has called.
const USED: Limits = if cfg!(test) {
    Limits {
        of_a_tenant: 8,
        of_somebody: 4,
    }
} else {
    Limits {
        of_a_tenant: 65_536,
        of_somebody: 16_384,
    }
};
/// Those that were only made. A copy of what somebody sent makes no others.
const UNUSED: Limits = if cfg!(test) {
    Limits {
        of_a_tenant: 6,
        of_somebody: 3,
    }
} else {
    Limits {
        of_a_tenant: 4096,
        of_somebody: 256,
    }
};
/// Of what clients showed so many are remembered.
const SHOWN: usize = if cfg!(test) { 4 } else { 262_144 };
/// How long a context may wait for its first call, in seconds.
const WAITS: u64 = 60;

/// Somebody, by issuer and subject.
type Name = (String, String);

/// A context.
pub(super) struct Held {
    pub(super) ticket: Arc<Ticket>,
    pub(super) signs: Box<dyn Signs>,
    name: Arc<Name>,
    numbers: Mutex<Numbers>,
}

impl Held {
    pub(super) fn new(ticket: Ticket, signs: Box<dyn Signs>) -> Self {
        let name = (ticket.who.issuer.clone(), ticket.who.subject.clone());
        Self {
            ticket: Arc::new(ticket),
            signs,
            name: Arc::new(name),
            numbers: Mutex::default(),
        }
    }

    /// Whether `number` is one that no call had. It is one that a call had then.
    pub(super) fn is_new(&self, number: u32) -> bool {
        lock(&self.numbers).take(number)
    }
}

/// The numbers that calls had: the highest, and which of those below it.
#[derive(Default)]
struct Numbers {
    /// One more than the highest.
    end: u32,
    /// A bit for each of the last [`WINDOW`], at its number modulo that.
    had: [u64; WINDOW as usize / 64],
}

impl Numbers {
    fn take(&mut self, number: u32) -> bool {
        if number >= self.end {
            // Those between were not had yet, and their bits are of old ones.
            let first = self.end.max((number + 1).saturating_sub(WINDOW));
            for skipped in first..number {
                let (word, bit) = Self::at(skipped);
                self.had[word] &= !bit;
            }
            self.end = number + 1;
        } else {
            let (word, bit) = Self::at(number);
            if self.end - number > WINDOW || self.had[word] & bit != 0 {
                return false;
            }
        }
        let (word, bit) = Self::at(number);
        self.had[word] |= bit;
        true
    }

    fn at(number: u32) -> (usize, u64) {
        let at = number % WINDOW;
        (at as usize / 64, 1 << (at % 64))
    }
}

/// One of the two kinds. Whoever calls waits for its lock, so nothing here looks at all of them
/// for one more.
struct Kind {
    limits: Limits,
    /// Each with when it was used, or made.
    held: HashMap<Handle, (Arc<Held>, u64)>,
    /// Those that somebody has, by that time.
    each: HashMap<Arc<Name>, BTreeSet<(u64, Handle)>>,
    /// How many each has.
    counts: BTreeSet<(usize, Arc<Name>)>,
}

impl Kind {
    fn new(limits: Limits) -> Self {
        Self {
            limits,
            held: HashMap::new(),
            each: HashMap::new(),
            counts: BTreeSet::new(),
        }
    }

    /// Adds one, for which another makes way if there are too many: of its owner, or, if all
    /// have too many, of whom has the most.
    fn add(&mut self, handle: Handle, held: Arc<Held>, now: u64) {
        let theirs = self.each.get(&held.name).map_or(0, BTreeSet::len);
        if theirs >= self.limits.of_somebody {
            self.drop_oldest_of(&held.name);
        } else if self.held.len() >= self.limits.of_a_tenant {
            let most = self.counts.last().map(|(_, name)| Arc::clone(name));
            if let Some(most) = most {
                self.drop_oldest_of(&most);
            }
        }
        self.change(&held.name, |theirs| {
            theirs.insert((now, handle));
        });
        self.held.insert(handle, (held, now));
    }

    /// Changes which are those of `name`, and with them how many they are.
    fn change(&mut self, name: &Arc<Name>, change: impl FnOnce(&mut BTreeSet<(u64, Handle)>)) {
        let theirs = self.each.entry(Arc::clone(name)).or_default();
        let before = theirs.len();
        change(theirs);
        let after = theirs.len();
        if after == 0 {
            self.each.remove(name);
        }
        if before != after {
            self.counts.remove(&(before, Arc::clone(name)));
            if after > 0 {
                self.counts.insert((after, Arc::clone(name)));
            }
        }
    }

    fn drop_oldest_of(&mut self, name: &Name) {
        let oldest = self.each.get(name).and_then(BTreeSet::first);
        if let Some((_, handle)) = oldest.copied() {
            self.take(&handle);
        }
    }

    /// The one that `handle` names is used at `now`. Whether there is one.
    fn is_used(&mut self, handle: &Handle, now: u64) -> bool {
        let Some((held, at)) = self.held.get_mut(handle) else {
            return false;
        };
        let before = std::mem::replace(at, now);
        if before != now {
            let name = Arc::clone(&held.name);
            self.change(&name, |theirs| {
                theirs.remove(&(before, *handle));
                theirs.insert((now, *handle));
            });
        }
        true
    }

    fn take(&mut self, handle: &Handle) -> Option<Arc<Held>> {
        let (held, at) = self.held.remove(handle)?;
        self.change(&held.name, |theirs| {
            theirs.remove(&(at, *handle));
        });
        Some(held)
    }

    fn drop_where(&mut self, over: impl Fn(&Held, u64) -> bool) {
        let over = self.held.iter().filter(|(_, (held, at))| over(held, *at));
        let over: Vec<_> = over.map(|(handle, _)| *handle).collect();
        for handle in over {
            self.take(&handle);
        }
    }
}

struct All {
    used: Kind,
    unused: Kind,
    /// What clients showed, until when a copy of it would be taken; and in which order it came.
    shown: HashMap<[u8; 32], u64>,
    order: VecDeque<[u8; 32]>,
    looked_at: u64,
}

/// Those of one tenant at this node.
pub(super) struct Contexts(Mutex<All>);

impl Contexts {
    pub(super) fn new() -> Self {
        Self(Mutex::new(All {
            used: Kind::new(USED),
            unused: Kind::new(UNUSED),
            shown: HashMap::new(),
            order: VecDeque::new(),
            looked_at: 0,
        }))
    }

    /// Whether nobody showed `shown` before. A copy of it counts until `until`.
    pub(super) fn is_new(&self, shown: [u8; 32], until: u64, now: u64) -> bool {
        let mut all = lock(&self.0);
        if all.shown.get(&shown).is_some_and(|until| *until >= now) {
            return false;
        }
        while let Some(first) = all.order.front().copied() {
            let over = all.shown.get(&first).is_none_or(|until| *until < now);
            if !over && all.shown.len() < SHOWN {
                break;
            }
            all.order.pop_front();
            all.shown.remove(&first);
        }
        if all.shown.insert(shown, until).is_none() {
            all.order.push_back(shown);
        }
        true
    }

    /// Keeps `held` under `handle`, until somebody calls in it.
    pub(super) fn made(&self, handle: Handle, held: Held, now: u64) {
        let mut all = lock(&self.0);
        if now >= all.looked_at + WAITS {
            all.looked_at = now;
            all.unused
                .drop_where(|held, at| at + WAITS <= now || held.ticket.until <= now);
            all.used.drop_where(|held, _| held.ticket.until <= now);
        }
        all.unused.add(handle, Arc::new(held), now);
    }

    /// The one that `handle` names, if it holds.
    pub(super) fn get(&self, handle: &Handle, now: u64) -> Option<Arc<Held>> {
        let all = lock(&self.0);
        let used = all.used.held.get(handle).map(|(held, _)| held);
        let unused = || {
            let (held, made) = all.unused.held.get(handle)?;
            (made + WAITS > now).then_some(held)
        };
        let held = used.or_else(unused)?;
        (held.ticket.until > now).then(|| Arc::clone(held))
    }

    /// Somebody called in the one that `handle` names, and showed that it is theirs.
    pub(super) fn is_used(&self, handle: &Handle, now: u64) {
        let mut all = lock(&self.0);
        if !all.used.is_used(handle, now) {
            if let Some(held) = all.unused.take(handle) {
                all.used.add(*handle, held, now);
            }
        }
    }

    pub(super) fn end(&self, handle: &Handle) {
        let mut all = lock(&self.0);
        if all.used.take(handle).is_none() {
            all.unused.take(handle);
        }
    }
}

/// Nothing here is left half changed by a panic: none can come while it is locked.
fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
