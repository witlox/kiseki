//! The room that is let to writes whose rows are not in the store yet (`I-T2`; ADR-025,
//! amendment of 2026-12-30, Q3), so that two of them cannot both have the last of it.

use std::collections::HashMap;
use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId};

/// Bytes of a namespace that are let and not stored yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Waiting {
    /// For objects and files.
    pub writes: u64,
    /// For the parts of uploads.
    pub parts: u64,
}

/// Of one tenant.
type Let = Arc<parking_lot::Mutex<HashMap<NamespaceId, Waiting>>>;

/// All that is let on this node.
#[derive(Clone, Debug, Default)]
pub struct Rooms(Arc<parking_lot::Mutex<HashMap<OrgId, Let>>>);

/// What one write, or one upload, has. It is given back when nobody has it any more.
#[derive(Debug)]
pub struct Room {
    /// All that the tenant is let. Others do not wait for it.
    of_tenant: Let,
    namespace: NamespaceId,
    of_parts: bool,
    bytes: parking_lot::Mutex<u64>,
}

impl Rooms {
    /// One that has nothing yet.
    #[must_use]
    pub fn for_a_write(&self, tenant: OrgId, namespace: NamespaceId) -> Arc<Room> {
        self.room(tenant, namespace, false)
    }

    /// As [`Self::for_a_write`], for the parts of an upload.
    #[must_use]
    pub fn for_parts(&self, tenant: OrgId, namespace: NamespaceId) -> Arc<Room> {
        self.room(tenant, namespace, true)
    }

    fn room(&self, tenant: OrgId, namespace: NamespaceId, of_parts: bool) -> Arc<Room> {
        let of_tenant = Arc::clone(self.0.lock().entry(tenant).or_default());
        room(of_tenant, namespace, of_parts)
    }

    /// What is let for the parts of uploads, by namespace.
    #[must_use]
    pub fn parts(&self) -> Vec<(NamespaceId, u64)> {
        let tenants: Vec<Let> = self.0.lock().values().cloned().collect();
        let mut all = Vec::new();
        for waiting in tenants {
            let waiting = waiting.lock();
            let parts = waiting.iter().filter(|(_, w)| w.parts > 0);
            all.extend(parts.map(|(ns, w)| (*ns, w.parts)));
        }
        all
    }
}

fn room(of_tenant: Let, namespace: NamespaceId, of_parts: bool) -> Arc<Room> {
    Arc::new(Room {
        of_tenant,
        namespace,
        of_parts,
        bytes: parking_lot::Mutex::new(0),
    })
}

impl Room {
    /// Have `bytes` at least, if that is no more than now or `may` says so of what is needed
    /// more. `may` is told what waits in a namespace. Nobody else gets any room meanwhile.
    #[must_use]
    pub fn have(
        &self,
        bytes: u64,
        may: impl FnOnce(u64, &dyn Fn(NamespaceId) -> Waiting) -> bool,
    ) -> bool {
        let mut had = self.bytes.lock();
        if bytes <= *had {
            return true;
        }
        let mut waiting = self.of_tenant.lock();
        let of = |ns: NamespaceId| waiting.get(&ns).copied().unwrap_or_default();
        if !may(bytes - *had, &of) {
            return false;
        }
        self.change(&mut had, &mut waiting, bytes);
        true
    }

    fn change(&self, had: &mut u64, waiting: &mut HashMap<NamespaceId, Waiting>, bytes: u64) {
        let entry = waiting.entry(self.namespace).or_default();
        let sum = if self.of_parts {
            &mut entry.parts
        } else {
            &mut entry.writes
        };
        *sum = sum.saturating_sub(*had).saturating_add(bytes);
        if *entry == Waiting::default() {
            waiting.remove(&self.namespace);
        }
        *had = bytes;
    }

    /// Have `bytes`, whatever the limits say.
    pub fn set(&self, bytes: u64) {
        let mut had = self.bytes.lock();
        self.change(&mut had, &mut self.of_tenant.lock(), bytes);
    }

    /// Have `bytes` at least, whatever the limits say.
    pub fn at_least(&self, bytes: u64) {
        let _ = self.have(bytes, |_, _| true);
    }

    /// One in the same namespace that has nothing yet.
    #[must_use]
    pub fn another(&self) -> Arc<Self> {
        room(Arc::clone(&self.of_tenant), self.namespace, self.of_parts)
    }

    /// The bytes it has.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        *self.bytes.lock()
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.set(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(1));
    const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(2));

    fn waits(rooms: &Rooms) -> Waiting {
        let of = Arc::clone(rooms.0.lock().entry(TENANT).or_default());
        let waits = of.lock().get(&NS).copied();
        waits.unwrap_or_default()
    }

    #[test]
    fn a_room_is_given_back_when_nobody_has_it() {
        let rooms = Rooms::default();
        let (write, parts) = (rooms.for_a_write(TENANT, NS), rooms.for_parts(TENANT, NS));
        write.set(10);
        parts.set(5);
        let same = Arc::clone(&write);
        drop(write);
        assert_eq!(
            waits(&rooms),
            Waiting {
                writes: 10,
                parts: 5
            }
        );
        assert_eq!(rooms.parts(), [(NS, 5)]);
        same.set(4);
        assert_eq!(waits(&rooms).writes, 4);
        drop(same);
        drop(parts);
        assert!(rooms.0.lock()[&TENANT].lock().is_empty());
    }

    /// Two that ask at the same time do not both get the last of it.
    #[test]
    fn who_asks_is_judged_by_what_the_others_have() {
        let rooms = Rooms::default();
        let up_to_100 =
            |more: u64, waits: &dyn Fn(NamespaceId) -> Waiting| waits(NS).writes + more <= 100;
        let got: Vec<Arc<Room>> = std::thread::scope(|s| {
            let asks = (0..8).map(|_| {
                s.spawn(|| {
                    let room = rooms.for_a_write(TENANT, NS);
                    room.have(30, up_to_100).then_some(room)
                })
            });
            let asks: Vec<_> = asks.collect();
            asks.into_iter().filter_map(|a| a.join().unwrap()).collect()
        });
        assert_eq!(got.len(), 3);
        // More for one that has some is judged by what it needs more, and a refusal
        // leaves what it had.
        assert!(got[0].have(40, up_to_100));
        assert!(!got[0].have(41, up_to_100));
        assert_eq!((got[0].bytes(), waits(&rooms).writes), (40, 100));
        // Less is not asked.
        assert!(got[0].have(1, |_, _| false));
    }
}
