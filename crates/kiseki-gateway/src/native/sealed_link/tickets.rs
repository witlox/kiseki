//! What a node keeps until the client fetches it over the sealed link (ADR-056 L2).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_proto::attestation::Ticket;
use parking_lot::Mutex;
use tokio::time::Instant;

/// How long a ticket may be presented.
pub(crate) const GOOD_FOR: Duration = Duration::from_secs(10);
/// How much longer there is something for who presented it in time and is still being judged.
const JUDGED_WITHIN: Duration = Duration::from_secs(10);
/// Each answer counts as so much at least, or small ones could be too many.
const AT_LEAST: u64 = 64 << 10;
/// With less room a full answer would have none.
pub const LEAST_ROOM: u64 = 256 << 20;

/// Who asks, as far as the connection says.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Asker {
    /// By a token, or the name of a tenant's admin.
    Known(Arc<str>),
    /// By a certificate alone.
    With([u8; 32]),
}

/// The ciphertexts of answers that are not fetched yet, and the room that they take.
pub struct Tickets {
    all: u64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    used: u64,
    /// What each tenant has of it.
    of: HashMap<OrgId, u64>,
    /// And each of its askers.
    of_asker: HashMap<(OrgId, Asker), u64>,
    kept: HashMap<Ticket, Kept>,
}

/// What a ticket stands for.
pub(crate) struct Kept {
    /// In the order of the answer.
    pub(crate) pieces: Vec<Vec<u8>>,
    made: Instant,
    /// In time. Whether it is given is still being judged.
    is_presented: bool,
    room: Room,
}

/// Room for one answer, until it is dropped.
pub(crate) struct Room {
    of: Arc<Tickets>,
    tenant: OrgId,
    bytes: u64,
    asker: Asker,
}

impl Tickets {
    /// With room for `all` bytes, or [`LEAST_ROOM`] if that is more.
    #[must_use]
    pub fn new(all: u64) -> Arc<Self> {
        Arc::new(Self {
            all: all.max(LEAST_ROOM),
            state: Mutex::default(),
        })
    }

    /// For one more answer, until it was sent. `None`: a tenant has no more than what stays free,
    /// so the first ones cannot take all of it. And who has some already gets more only up to half
    /// of what stays free, so nobody takes all that their tenant can have.
    pub(crate) fn room(self: &Arc<Self>, tenant: OrgId, asker: Asker, bytes: u64) -> Option<Room> {
        let bytes = bytes.max(AT_LEAST);
        let mut state = self.state.lock();
        let used = state.used.checked_add(bytes)?;
        let free = self.all.checked_sub(used)?;
        let has = state.of.get(&tenant).copied().unwrap_or(0) + bytes;
        let before = state.of_asker.get(&(tenant, asker.clone())).copied();
        let asker_has = before.unwrap_or(0) + bytes;
        if has > free || (before.is_some() && asker_has > free / 2) {
            return None;
        }
        state.used = used;
        state.of.insert(tenant, has);
        state.of_asker.insert((tenant, asker.clone()), asker_has);
        Some(Room {
            of: Arc::clone(self),
            tenant,
            bytes,
            asker,
        })
    }

    /// Keep `pieces` for who presents `ticket`.
    pub(crate) fn keep(self: &Arc<Self>, ticket: Ticket, pieces: Vec<Vec<u8>>, room: Room) {
        let made = Instant::now();
        let kept = Kept {
            pieces,
            made,
            is_presented: false,
            room,
        };
        self.state.lock().kept.insert(ticket, kept);
        let of = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(GOOD_FOR).await;
            if of.upgrade().is_some_and(|of| of.is_judged(&ticket)) {
                tokio::time::sleep(JUDGED_WITHIN).await;
            }
            if let Some(of) = of.upgrade() {
                // Its room is given back once the lock is.
                let _old = of.state.lock().kept.remove(&ticket);
            }
        });
    }

    /// Somebody presents `ticket`. Whose is it? `None`: it was not given, or is over.
    pub(crate) fn whose(&self, ticket: &Ticket) -> Option<OrgId> {
        let mut state = self.state.lock();
        let kept = state.kept.get_mut(ticket)?;
        if kept.made.elapsed() >= GOOD_FOR {
            return None;
        }
        kept.is_presented = true;
        Some(kept.room.tenant)
    }

    /// Whether somebody presented it in time who did not get it yet.
    fn is_judged(&self, ticket: &Ticket) -> bool {
        let state = self.state.lock();
        state.kept.get(ticket).is_some_and(|kept| kept.is_presented)
    }

    #[cfg(test)]
    pub(crate) fn used(&self) -> u64 {
        self.state.lock().used
    }

    /// What `ticket` stands for, once. Who asks has presented it in time. `None`: it is another
    /// tenant's, or somebody was faster.
    pub(crate) fn take(&self, ticket: &Ticket, tenant: OrgId) -> Option<Kept> {
        let mut state = self.state.lock();
        if state.kept.get(ticket)?.room.tenant != tenant {
            return None;
        }
        state.kept.remove(ticket)
    }
}

/// Takes `bytes` off what `who` has.
fn less<K: Eq + std::hash::Hash>(has: &mut HashMap<K, u64>, who: &K, bytes: u64) {
    if let Some(all) = has.get_mut(who) {
        *all -= bytes;
        if *all == 0 {
            has.remove(who);
        }
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        let mut state = self.of.state.lock();
        state.used -= self.bytes;
        less(&mut state.of, &self.tenant, self.bytes);
        let asker = (self.tenant, self.asker.clone());
        less(&mut state.of_asker, &asker, self.bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn tenant(n: u128) -> OrgId {
        OrgId(uuid::Uuid::from_u128(n))
    }

    fn asker(n: u8) -> Asker {
        Asker::With([n; 32])
    }

    fn is_empty(tickets: &Tickets) -> bool {
        let state = tickets.state.lock();
        state.used == 0 && state.of.is_empty() && state.of_asker.is_empty() && state.kept.is_empty()
    }

    /// Each tenant has to leave as much as it has, so there is some for the next one.
    #[test]
    fn no_tenant_takes_all_of_the_room() {
        let tickets = Tickets::new(1024 * MIB);
        let mut taken = Vec::new();
        for (n, wanted) in [(1, 8), (2, 4), (3, 2), (4, 1), (5, 0)] {
            let more = (0..20).map_while(|i| tickets.room(tenant(n), asker(i), 64 * MIB));
            let more: Vec<_> = more.collect();
            assert_eq!(more.len(), wanted, "tenant {n}");
            taken.extend(more);
        }
        taken.truncate(8);
        let again = tickets.room(tenant(5), asker(0), 64 * MIB);
        assert!(again.is_some());
        drop((taken, again));
        assert!(is_empty(&tickets));
        assert!(tickets.room(tenant(1), asker(0), u64::MAX).is_none());
        assert!(tickets.room(tenant(1), asker(0), 1025 * MIB).is_none());
        assert!(is_empty(&tickets));
    }

    #[test]
    fn there_is_room_for_a_full_answer_beside_another_whatever_is_set() {
        let tickets = Tickets::new(0);
        let room = |n| tickets.room(tenant(1), asker(n), 64 * MIB);
        let first = room(1).unwrap();
        assert!(room(1).is_none());
        assert!(room(2).is_some());
        assert!(tickets.room(tenant(2), asker(1), 64 * MIB).is_some());
        drop(first);
    }

    /// It counts until it was sent, so who reads slowly does not get more and more.
    #[tokio::test(start_paused = true)]
    async fn one_asker_leaves_room_for_the_others_of_the_tenant() {
        let tickets = Tickets::new(1024 * MIB);
        let room = |n| tickets.room(tenant(1), asker(n), 64 * MIB);
        let mut first: Vec<_> = (0..20).map_while(|_| room(1)).collect();
        assert_eq!(first.len(), 5);
        tickets.keep([1; 32], vec![], first.pop().unwrap());
        let on_its_way = tickets.take(&[1; 32], tenant(1)).unwrap();
        assert!(room(1).is_none());
        let others: Vec<_> = (2..20).map_while(room).collect();
        assert_eq!(others.len(), 3);
        // The same name in another tenant is another one.
        let same = (0..20).map_while(|_| tickets.room(tenant(2), asker(1), 64 * MIB));
        assert_eq!(same.collect::<Vec<_>>().len(), 2);
        drop(others);
        assert!(room(1).is_none(), "it has as much as it may");
        drop(on_its_way);
        assert!(room(1).is_some());
        drop(first);
        assert!(is_empty(&tickets));
    }

    #[test]
    fn small_answers_are_not_any_number() {
        let tickets = Tickets::new(0);
        let many = (0..10_000).map_while(|_| tickets.room(tenant(1), asker(1), 1));
        assert_eq!(many.collect::<Vec<_>>().len(), 1365);
        assert!(is_empty(&tickets));
    }

    #[tokio::test(start_paused = true)]
    async fn a_ticket_is_good_once_for_its_tenant_and_ten_seconds() {
        let tickets = Tickets::new(0);
        let keep = |n: u8| {
            let room = tickets.room(tenant(1), asker(n), 1).unwrap();
            tickets.keep([n; 32], vec![vec![n]], room);
        };
        keep(1);
        assert_eq!(tickets.whose(&[2; 32]), None);
        assert_eq!(tickets.whose(&[1; 32]), Some(tenant(1)));
        assert!(tickets.take(&[1; 32], tenant(2)).is_none());
        let taken = tickets.take(&[1; 32], tenant(1)).unwrap();
        assert_eq!(taken.pieces, [[1]]);
        assert_eq!(tickets.whose(&[1; 32]), None);
        assert!(tickets.take(&[1; 32], tenant(1)).is_none());
        drop(taken);
        keep(3);
        tokio::time::sleep(GOOD_FOR).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(is_empty(&tickets), "nobody came");
        // Who presented it in time is judged by now.
        for n in [3, 4] {
            keep(n);
            assert_eq!(tickets.whose(&[n; 32]), Some(tenant(1)));
        }
        tokio::time::sleep(GOOD_FOR + Duration::from_millis(1)).await;
        assert_eq!(tickets.whose(&[3; 32]), None);
        assert!(tickets.take(&[3; 32], tenant(1)).is_some());
        tokio::time::sleep(JUDGED_WITHIN).await;
        assert!(tickets.take(&[4; 32], tenant(1)).is_none());
        assert!(is_empty(&tickets));
    }
}
