//! Leases on the files of a shard (`I-NG10`, `I-NG12`, ADR-042 §9.1): what its replicated state
//! knows of them, how old they are, and whether a change may be made under one.

use std::collections::BTreeMap;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::view_pin_kernel::is_pin_expired;
use kiseki_proto::native_gateway_kernel::fenced_write_check_order;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::pins::Age;

/// So many rows a shard has at most, those of leases that are over included.
pub const MOST_LEASES: usize = 65_536;
/// So many of them one holder has at most.
pub const MOST_OF_A_HOLDER: usize = 1_024;
/// A lease holds so long at most, and its row stays as long after its end.
pub const MAX_TTL_MS: u64 = 300_000;

/// The id of a lease.
pub type LeaseId = Uuid;

/// The file that a lease is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LeasedFile {
    /// Its namespace.
    pub namespace: Uuid,
    /// Its id.
    pub file: Uuid,
}

impl LeasedFile {
    /// The file `file` of `namespace`.
    #[must_use]
    pub const fn new(namespace: NamespaceId, file: Uuid) -> Self {
        Self {
            namespace: namespace.0,
            file,
        }
    }
}

/// Who holds a lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    /// The tenant.
    pub tenant: OrgId,
    /// A digest of who it is in the tenant. The log does not name anybody.
    pub who: [u8; 32],
}

/// A lease that is asked for, or asked about by who holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedLease {
    /// Its id. For a new one it was made for this request.
    pub id: LeaseId,
    /// The file.
    pub file: LeasedFile,
    /// Who asks.
    pub holder: Holder,
}

/// What a change says about the lease that it is made under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseProof {
    /// The file.
    pub file: LeasedFile,
    /// The lease's id.
    pub id: LeaseId,
    /// Its fencing token. Never 0.
    pub token: u64,
}

/// What is done with a lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaseChange {
    /// Get it, for so many milliseconds. The same one again is the same.
    Take(AskedLease, u64),
    /// Keep it for so many from now on.
    Renew(AskedLease, u64),
    /// Give it back.
    Release(AskedLease),
}

impl LeaseChange {
    /// Which lease.
    #[must_use]
    pub const fn asked(&self) -> &AskedLease {
        match self {
            Self::Take(asked, _) | Self::Renew(asked, _) | Self::Release(asked) => asked,
        }
    }
}

/// The answer to a [`LeaseChange`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaseAnswer {
    /// The requester has the lease.
    Holds {
        /// Its fencing token.
        token: u64,
        /// How long it holds from now on, at least.
        ttl_ms: u64,
    },
    /// Somebody has it, for so long at most if they do not renew it.
    Held {
        /// By the shard's count.
        remaining_ms: u64,
    },
    /// The requester's lease ended, and nobody got another one since.
    Over {
        /// Its token.
        token: u64,
    },
    /// It was given back.
    Released,
    /// The requester has no such lease.
    NoSuch,
    /// There is no room for another one.
    NoRoom,
    /// The shard was cut since the leader looked for the file, or is being merged. Nothing was
    /// changed.
    LookAgain,
}

/// Whether the log took the same change before, when its lease was good.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TakenBefore {
    /// It is there.
    Yes,
    /// It is not, and never will be.
    No,
    /// The log does not remember so far back.
    NotKnown,
}

/// What the rows say about a change that is made under leases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Judged {
    /// It may be made.
    Goes,
    /// It may, and the log has it already.
    IsThere,
    /// One of its leases is not that of the file.
    Fenced {
        /// The token of the file's lease, 0 if it has none.
        current: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Row {
    id: LeaseId,
    holder: Holder,
    ttl_ms: u64,
    token: u64,
    age: Age,
    released: bool,
    /// The shard was split since the lease was granted, renewed or released. The other part has
    /// the row too, and nothing in it says which of them has the file.
    marked: bool,
}

impl Row {
    fn is_of(&self, asked: &AskedLease) -> bool {
        self.id == asked.id && self.holder == asked.holder
    }

    fn is_over(&self) -> bool {
        self.released || self.age.is_over(self.ttl_ms)
    }

    /// While it is not over: what `asked` hears that wants the file.
    fn to(&self, asked: &AskedLease) -> LeaseAnswer {
        let ttl_ms = self.ttl_ms.saturating_sub(self.age.ms());
        if self.is_of(asked) {
            let token = self.token;
            LeaseAnswer::Holds { token, ttl_ms }
        } else {
            let remaining_ms = ttl_ms;
            LeaseAnswer::Held { remaining_ms }
        }
    }

    fn may_go(&self) -> bool {
        is_pin_expired(0, self.ttl_ms.saturating_add(MAX_TTL_MS), self.age.ms())
    }

    /// The lease that a file has whose rows two parts have. Tokens go on from the same number
    /// in both, and only the part that has the file gives new ones for it.
    fn or(self, other: Self) -> Self {
        let first = |r: &Self| {
            let younger = std::cmp::Reverse(r.age.ms());
            (r.token, r.released, !r.marked, younger)
        };
        if first(&other) > first(&self) {
            other
        } else {
            self
        }
    }
}

/// What a cut gives to the other part.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GivenLeases {
    last_token: u64,
    rows: Vec<(LeasedFile, Given)>,
}

impl GivenLeases {
    /// There never was a lease, so there is nothing to tell the other part.
    pub(crate) fn is_nothing(&self) -> bool {
        self.last_token == 0
    }
}

/// A row, for who only carries it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Given(Row);

/// The leases of a shard. Replicated.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Leases {
    /// One for a file.
    rows: BTreeMap<LeasedFile, Row>,
    /// The token of the last grant.
    last_token: u64,
    /// How many additions to the ages there were.
    additions: u64,
    /// What the split in progress gives to the other part, from its cut to its end, and the
    /// split's number.
    given: Option<(u64, GivenLeases)>,
}

impl Leases {
    pub(crate) fn change(&mut self, change: &LeaseChange) -> LeaseAnswer {
        match change {
            LeaseChange::Take(asked, ttl_ms) => self.take(asked, *ttl_ms),
            LeaseChange::Renew(asked, ttl_ms) => self.renew(asked, *ttl_ms),
            LeaseChange::Release(asked) => self.release(asked),
        }
    }

    fn take(&mut self, asked: &AskedLease, ttl_ms: u64) -> LeaseAnswer {
        let there = self.rows.get(&asked.file);
        if let Some(row) = there.filter(|row| !row.is_over()) {
            return row.to(asked);
        }
        if there.is_none() && !self.has_room_for(&asked.holder) {
            return LeaseAnswer::NoRoom;
        }
        self.last_token += 1;
        let row = Row {
            id: asked.id,
            holder: asked.holder,
            ttl_ms: ttl_ms.min(MAX_TTL_MS),
            token: self.last_token,
            age: Age::default(),
            released: false,
            marked: false,
        };
        self.rows.insert(asked.file, row);
        LeaseAnswer::Holds {
            token: row.token,
            ttl_ms: row.ttl_ms,
        }
    }

    /// A tenant has as many as are still free with it, at most.
    fn has_room_for(&self, holder: &Holder) -> bool {
        let Some(free) = MOST_LEASES.checked_sub(self.rows.len() + 1) else {
            return false;
        };
        let (mut of_tenant, mut of_holder) = (1, 1);
        for row in self.rows.values() {
            of_tenant += usize::from(row.holder.tenant == holder.tenant);
            of_holder += usize::from(row.holder == *holder);
        }
        of_tenant <= free && of_holder <= MOST_OF_A_HOLDER
    }

    fn of(&mut self, asked: &AskedLease) -> Option<&mut Row> {
        self.rows.get_mut(&asked.file).filter(|r| r.is_of(asked))
    }

    fn renew(&mut self, asked: &AskedLease, ttl_ms: u64) -> LeaseAnswer {
        let Some(row) = self.of(asked).filter(|row| !row.released) else {
            return LeaseAnswer::NoSuch;
        };
        if row.is_over() {
            return LeaseAnswer::Over { token: row.token };
        }
        row.ttl_ms = ttl_ms.min(MAX_TTL_MS);
        row.age = Age::default();
        row.marked = false;
        LeaseAnswer::Holds {
            token: row.token,
            ttl_ms: row.ttl_ms,
        }
    }

    fn release(&mut self, asked: &AskedLease) -> LeaseAnswer {
        let Some(row) = self.of(asked) else {
            return LeaseAnswer::NoSuch;
        };
        if !std::mem::replace(&mut row.released, true) {
            row.ttl_ms = 0;
            row.age = Age::default();
        }
        row.marked = false;
        LeaseAnswer::Released
    }

    /// Whether a change with these `proofs` may be made that the log has already, or not
    /// (`I-NG18`: the leases first). One lease that is not the file's refuses all of it.
    pub(crate) fn judge(&self, proofs: &[LeaseProof], is_there: bool) -> Judged {
        let mut there = is_there;
        for proof in proofs {
            let row = self.rows.get(&proof.file).filter(|row| !row.released);
            let current = row.map_or(0, |row| row.token);
            let is_its = row.is_some_and(|row| row.id == proof.id);
            // To the function a 0 is a change that names no lease.
            let says_none = proof.token == 0;
            match fenced_write_check_order(is_its, current, proof.token, is_there) {
                0 | 1 if says_none => return Judged::Fenced { current },
                0 => there = false,
                1 => there = true,
                _ => return Judged::Fenced { current },
            }
        }
        if there {
            Judged::IsThere
        } else {
            Judged::Goes
        }
    }

    /// `ms` have passed since the addition number `after`. If that was not the last one,
    /// somebody has counted this time already.
    pub(crate) fn add_to_ages(&mut self, after: u64, ms: u64) {
        if after != self.additions {
            return;
        }
        self.additions += 1;
        for row in self.rows.values_mut() {
            row.age.add(ms);
        }
        self.rows.retain(|_, row| !row.may_go());
    }

    /// The answer to `change` if it changes nothing. Then it need not be in the log: whoever
    /// waits for somebody else's lease asks often.
    pub(crate) fn without_change(&self, change: &LeaseChange) -> Option<LeaseAnswer> {
        let asked = change.asked();
        let there = self.rows.get(&asked.file);
        let its = there.filter(|row| row.is_of(asked));
        match change {
            LeaseChange::Take(..) => match there {
                Some(row) if !row.is_over() => Some(row.to(asked)),
                None if !self.has_room_for(&asked.holder) => Some(LeaseAnswer::NoRoom),
                _ => None,
            },
            LeaseChange::Renew(..) => match its {
                Some(row) if !row.released => row
                    .is_over()
                    .then_some(LeaseAnswer::Over { token: row.token }),
                _ => Some(LeaseAnswer::NoSuch),
            },
            LeaseChange::Release(_) => match its {
                Some(row) => row.released.then_some(LeaseAnswer::Released),
                None => Some(LeaseAnswer::NoSuch),
            },
        }
    }

    /// The number of the last addition, if there is anything to count.
    pub(crate) fn counting(&self) -> Option<u64> {
        (!self.rows.is_empty()).then_some(self.additions)
    }

    /// Split `number` cuts the shard in two. A row does not say which part has its file now, so
    /// both have it. If the `whole` shard goes, there is no question.
    pub(crate) fn cut(&mut self, number: u64, whole: bool) {
        if !whole {
            for row in self.rows.values_mut() {
                row.marked = true;
            }
        }
        // The other shard's leader may have begun to count before the rows came.
        let given = self.rows.iter().map(|(file, row)| {
            let age = row.age.counted_by_another();
            (*file, Given(Row { age, ..*row }))
        });
        let given = GivenLeases {
            last_token: self.last_token,
            rows: given.collect(),
        };
        self.given = Some((number, given));
    }

    /// What split `number` gives to the other part.
    pub(crate) fn given(&self, number: u64) -> Option<&GivenLeases> {
        let (of, given) = self.given.as_ref()?;
        (*of == number).then_some(given)
    }

    /// The other part has it.
    pub(crate) fn end_split(&mut self) {
        self.given = None;
    }

    /// Those of a shard that begins with this.
    pub(crate) fn born(given: &GivenLeases) -> Self {
        Self {
            rows: given
                .rows
                .iter()
                .map(|(file, row)| (*file, row.0))
                .collect(),
            last_token: given.last_token,
            ..Self::default()
        }
    }

    /// The shard below comes with these. A marked row that the other one does not have may be of
    /// a lease that was given back there, or that somebody else had since: it goes.
    pub(crate) fn join(&mut self, given: &GivenLeases) {
        self.last_token = self.last_token.max(given.last_token);
        let mut own = std::mem::take(&mut self.rows);
        for (file, Given(row)) in &given.rows {
            let one = match own.remove(file) {
                Some(there) => there.or(*row),
                None if row.marked => continue,
                None => *row,
            };
            self.rows.insert(*file, one);
        }
        self.rows
            .extend(own.into_iter().filter(|(_, row)| !row.marked));
    }
}

#[cfg(test)]
#[path = "leases_tests.rs"]
mod tests;
