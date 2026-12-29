use super::*;
use crate::raft::state_machine::{ShardSmInner, ShardStateMachine};
use crate::raft::types::{LogResponse, LogTypeConfig as C};
use crate::raft_store::{IncorporateItem, LogCommand};
use crate::splitting::Child;
use kiseki_common::ids::{NodeId, ShardId};
use kiseki_common::time::HybridLogicalClock;
use openraft::storage::RaftStateMachine as _;
use openraft::{Membership, RaftSnapshotBuilder as _, StoredMembership};
use std::sync::Arc;

const TENANT: OrgId = OrgId(Uuid::from_u128(7));
const LOWER: ShardId = ShardId(Uuid::from_u128(1));
const UPPER: ShardId = ShardId(Uuid::from_u128(2));
const TTL: u64 = 30_000;

fn file(n: u128) -> LeasedFile {
    LeasedFile::new(NamespaceId(Uuid::from_u128(1)), Uuid::from_u128(n))
}

/// The lease `id` on file `n`, of `who`.
fn asked(n: u128, id: u128, who: u8) -> AskedLease {
    AskedLease {
        id: Uuid::from_u128(id),
        file: file(n),
        holder: Holder {
            tenant: TENANT,
            who: [who; 32],
        },
    }
}

fn proof(of: &AskedLease, token: u64) -> LeaseProof {
    LeaseProof {
        file: of.file,
        id: of.id,
        token,
    }
}

const fn holds(token: u64, ttl_ms: u64) -> LeaseAnswer {
    LeaseAnswer::Holds { token, ttl_ms }
}

/// A change of a file whose name has the key `key`.
fn change(key: u8, seq: u64) -> IncorporateItem {
    IncorporateItem {
        tenant_id_bytes: *TENANT.0.as_bytes(),
        operation: 1,
        hashed_key: [key; 32],
        chunk_refs: Vec::new(),
        payload: Vec::new(),
        has_inline_data: false,
        new_chunks: Vec::new(),
        perspective_seq: at(seq),
        inline_payloads: Vec::new(),
    }
}

const fn at(ms: u64) -> HybridLogicalClock {
    HybridLogicalClock {
        physical_ms: ms,
        logical: 0,
        node_id: NodeId(1),
    }
}

/// The membership that a cut and a floor are asked for under.
const MEMBERS: u64 = 3;

struct Shard {
    state: ShardSmInner,
    index: u64,
}

impl Shard {
    fn new(id: ShardId) -> Self {
        let mut state = ShardSmInner::new(id, TENANT);
        state.last_membership = StoredMembership::new(
            Some(openraft::testing::log_id::<C>(1, 1, MEMBERS)),
            Membership::new_with_defaults(vec![[1, 2, 3].into()], []),
        );
        Self { state, index: 0 }
    }

    fn apply(&mut self, command: &LogCommand) -> LogResponse {
        self.index += 1;
        self.state.apply_command(command, self.index)
    }

    fn change(&mut self, change: LeaseChange) -> LeaseAnswer {
        let cut = self.state.splits.last_cut();
        self.change_after(change, cut)
    }

    fn change_after(&mut self, change: LeaseChange, cut: Option<u64>) -> LeaseAnswer {
        match self.apply(&LogCommand::Lease { change, cut }) {
            LogResponse::Lease(answer) => answer,
            other => panic!("{other:?}"),
        }
    }

    fn take(&mut self, asked: AskedLease) -> LeaseAnswer {
        self.change(LeaseChange::Take(asked, TTL))
    }

    fn token(&mut self, asked: AskedLease) -> u64 {
        match self.take(asked) {
            LeaseAnswer::Holds { token, .. } => token,
            other => panic!("{other:?}"),
        }
    }

    fn renew(&mut self, asked: AskedLease) -> LeaseAnswer {
        self.change(LeaseChange::Renew(asked, TTL))
    }

    fn release(&mut self, asked: AskedLease) -> LeaseAnswer {
        self.change(LeaseChange::Release(asked))
    }

    fn pass(&mut self, ms: u64) {
        let after = self.state.leases.additions;
        self.apply(&LogCommand::AgeLeases { after, ms });
    }

    /// The change `seq` under these leases.
    fn write(&mut self, key: u8, seq: u64, proofs: Vec<LeaseProof>) -> LogResponse {
        let item = change(key, seq);
        self.apply(&LogCommand::FencedOnce { item, proofs })
    }

    fn row(&self, n: u128) -> Option<Row> {
        self.state.leases.rows.get(&file(n)).copied()
    }

    /// Cut split `number` at `midpoint`, or all of it. What the other part gets.
    fn give(&mut self, number: u64, to: ShardId, midpoint: Option<u8>) -> (Child, GivenLeases) {
        let begin = match midpoint {
            Some(key) => LogCommand::BeginSplit {
                number,
                child: to,
                midpoint: [key; 32],
            },
            None => LogCommand::BeginMerge { number, into: to },
        };
        assert_eq!(self.apply(&begin), LogResponse::Ok);
        let cut = self.apply(&LogCommand::CutSplit {
            number,
            membership_index: MEMBERS,
        });
        assert!(matches!(cut, LogResponse::Appended(_)), "{cut:?}");
        let part = self.state.splits.to_be_born(to).unwrap().clone();
        let leases = self.state.leases.given(number).unwrap().clone();
        (part, leases)
    }

    fn end(&mut self, number: u64) {
        assert_eq!(
            self.apply(&LogCommand::EndSplit { number }),
            LogResponse::Ok
        );
    }

    fn born(id: ShardId, (part, leases): (Child, GivenLeases)) -> Self {
        let mut shard = Self::new(id);
        let birth = shard.apply(&LogCommand::BirthWithLeases { part, leases });
        assert!(matches!(birth, LogResponse::Appended(_)), "{birth:?}");
        shard
    }

    /// This shard, cut in two.
    fn split(mut self) -> (Self, Self) {
        let given = self.give(1, UPPER, Some(0x80));
        self.end(1);
        (self, Self::born(UPPER, given))
    }

    /// `lower` goes into this one, the upper.
    fn merge(mut self, lower: &mut Self) -> Self {
        let (part, leases) = lower.give(2, UPPER, None);
        let floor = part.settled.floor();
        assert_eq!(floor, None);
        let join = self.apply(&LogCommand::JoinWithLeases { part, leases });
        assert!(matches!(join, LogResponse::Appended(_)), "{join:?}");
        self
    }
}

fn fenced(current: u64, taken_before: TakenBefore) -> LogResponse {
    LogResponse::Fenced {
        current,
        taken_before,
    }
}

#[test]
fn one_has_the_file_until_its_time_is_over() {
    let mut shard = Shard::new(LOWER);
    let (a, b) = (asked(1, 10, 1), asked(1, 11, 2));
    assert_eq!(shard.take(a), holds(1, TTL));
    assert_eq!(shard.take(a), holds(1, TTL), "the same again is the same");
    assert_eq!(shard.take(b), LeaseAnswer::Held { remaining_ms: TTL });
    // It covers time from before the grant.
    shard.pass(100_000);
    shard.pass(TTL);
    assert_eq!(shard.take(b), LeaseAnswer::Held { remaining_ms: 0 });
    assert_eq!(
        shard.write(1, 5, vec![proof(&a, 1)]),
        LogResponse::Appended(1)
    );
    shard.pass(1);
    assert_eq!(shard.renew(a), LeaseAnswer::Over { token: 1 });
    assert_eq!(shard.take(b), holds(2, TTL));
    assert_eq!(shard.renew(a), LeaseAnswer::NoSuch);
    assert_eq!(shard.release(a), LeaseAnswer::NoSuch);
}

/// `I-NG12`: a write that is late under a lease that somebody else has got since.
#[test]
fn a_write_under_a_lost_lease_is_refused() {
    let mut shard = Shard::new(LOWER);
    let (a, b) = (asked(1, 10, 1), asked(1, 11, 2));
    shard.take(a);
    shard.pass(1);
    shard.pass(TTL + 1);
    // Its time is over, and nobody has the file: nothing was written in between.
    assert_eq!(
        shard.write(1, 1, vec![proof(&a, 1)]),
        LogResponse::Appended(1)
    );
    shard.take(b);
    let late = shard.write(1, 2, vec![proof(&a, 1)]);
    assert_eq!(late, fenced(2, TakenBefore::No));
    assert_eq!(shard.state.tip, 1, "nothing was changed");
    assert_eq!(
        shard.write(1, 2, vec![proof(&b, 2)]),
        LogResponse::Appended(2)
    );
    // The number can be guessed, the id cannot.
    assert_eq!(
        shard.write(1, 3, vec![proof(&a, 2)]),
        fenced(2, TakenBefore::No)
    );
    assert_eq!(
        shard.write(1, 3, vec![proof(&b, 1)]),
        fenced(2, TakenBefore::No)
    );
    assert_eq!(
        shard.write(1, 3, vec![proof(&b, 0)]),
        fenced(2, TakenBefore::No)
    );
    let of_none = proof(&asked(9, 10, 1), 1);
    assert_eq!(shard.write(1, 3, vec![of_none]), fenced(0, TakenBefore::No));
    // One of two is enough to refuse it.
    let two = vec![proof(&b, 2), of_none];
    assert_eq!(shard.write(1, 3, two), fenced(0, TakenBefore::No));
    // Who names no lease is not asked for one.
    assert_eq!(shard.write(1, 3, Vec::new()), LogResponse::Appended(3));
    shard.release(b);
    assert_eq!(
        shard.write(1, 4, vec![proof(&b, 2)]),
        fenced(0, TakenBefore::No)
    );
}

/// `I-NG18`: the lease first, and only then whether the log has it.
#[test]
fn a_change_that_is_sent_twice_is_judged_twice() {
    let mut shard = Shard::new(LOWER);
    let (a, b) = (asked(1, 10, 1), asked(1, 11, 2));
    shard.take(a);
    let first = shard.write(1, 1, vec![proof(&a, 1)]);
    assert_eq!(first, LogResponse::Appended(1));
    assert_eq!(shard.write(1, 1, vec![proof(&a, 1)]), first);
    shard.release(a);
    shard.take(b);
    let again = shard.write(1, 1, vec![proof(&a, 1)]);
    assert_eq!(again, fenced(2, TakenBefore::Yes));
    shard.apply(&LogCommand::SettleFloor {
        floor: at(1),
        membership_index: MEMBERS,
    });
    let again = shard.write(1, 1, vec![proof(&a, 1)]);
    assert_eq!(again, fenced(2, TakenBefore::NotKnown));
    let below = shard.write(1, 1, vec![proof(&b, 2)]);
    assert_eq!(below, LogResponse::RuledOut(1));
}

#[test]
fn a_renewal_keeps_the_number_and_starts_the_time_again() {
    let mut shard = Shard::new(LOWER);
    let a = asked(1, 10, 1);
    shard.take(a);
    shard.pass(1);
    shard.pass(TTL);
    assert_eq!(shard.renew(a), holds(1, TTL));
    // This one began before the renewal.
    shard.pass(TTL);
    shard.pass(TTL);
    assert_eq!(shard.renew(a), holds(1, TTL));
    let other = AskedLease {
        holder: asked(1, 10, 2).holder,
        ..a
    };
    assert_eq!(shard.renew(other), LeaseAnswer::NoSuch);
    assert_eq!(shard.release(other), LeaseAnswer::NoSuch);
    assert_eq!(shard.release(a), LeaseAnswer::Released);
    assert_eq!(shard.release(a), LeaseAnswer::Released);
    assert_eq!(shard.renew(a), LeaseAnswer::NoSuch);
    let long = LeaseChange::Take(asked(2, 20, 1), u64::MAX);
    assert_eq!(shard.change(long), holds(2, MAX_TTL_MS));
}

/// Two leaders have counted the same time, or one has sent it twice.
#[test]
fn time_is_counted_once() {
    let mut shard = Shard::new(LOWER);
    let a = asked(1, 10, 1);
    shard.take(a);
    shard.pass(1);
    for _ in 0..9 {
        shard.apply(&LogCommand::AgeLeases {
            after: 1,
            ms: TTL / 2,
        });
    }
    assert_eq!(shard.row(1).unwrap().age.ms(), TTL / 2);
    assert_eq!(shard.state.leases.counting(), Some(2));
}

#[test]
fn what_is_over_goes_later() {
    let mut shard = Shard::new(LOWER);
    shard.take(asked(1, 10, 1));
    shard.take(asked(2, 20, 1));
    shard.release(asked(2, 20, 1));
    shard.pass(1);
    shard.pass(MAX_TTL_MS);
    assert!(shard.row(1).is_some() && shard.row(2).is_some());
    shard.pass(1);
    assert!(shard.row(2).is_none());
    shard.pass(TTL - 1);
    assert!(shard.row(1).is_some());
    shard.pass(1);
    assert!(shard.row(1).is_none());
    assert_eq!(shard.state.leases.counting(), None);
    assert_eq!(shard.take(asked(1, 11, 1)), holds(3, TTL), "it only rises");
}

/// A cut cannot tell which part has the file.
#[test]
fn a_split_leaves_the_lease_with_the_file() {
    let mut whole = Shard::new(LOWER);
    let (a, b) = (asked(1, 10, 1), asked(1, 11, 2));
    whole.take(a);
    let (mut lower, mut upper) = whole.split();
    for shard in [&mut lower, &mut upper] {
        assert!(shard.row(1).unwrap().marked);
        let key = if shard.state.shard_id == LOWER {
            1
        } else {
            0x90
        };
        let written = shard.write(key, 100, vec![proof(&a, 1)]);
        assert!(matches!(written, LogResponse::Appended(_)), "{written:?}");
        assert_eq!(shard.take(b), LeaseAnswer::Held { remaining_ms: TTL });
        // The next number is higher than that of any lease that the file had.
        assert_eq!(shard.token(asked(5, 50, 1)), 2);
        assert_eq!(shard.renew(a), holds(1, TTL));
        assert!(!shard.row(1).unwrap().marked);
    }
    assert_eq!(lower.state.leases.given(1), None, "the split is over");
}

/// The leader looked for the file before the cut.
#[test]
fn a_lease_is_not_given_where_the_file_has_left() {
    let mut whole = Shard::new(LOWER);
    let a = asked(1, 10, 1);
    whole.take(a);
    let before = whole.state.splits.last_cut();
    let (mut lower, _) = whole.split();
    let late = [
        LeaseChange::Take(asked(2, 20, 1), TTL),
        LeaseChange::Renew(a, TTL),
        LeaseChange::Release(a),
    ];
    for change in late {
        let answer = lower.change_after(change, before);
        assert_eq!(answer, LeaseAnswer::LookAgain);
    }
    assert!(lower.row(2).is_none() && lower.row(1).unwrap().marked);
}

#[test]
fn a_merge_brings_the_leases() {
    let mut whole = Shard::new(LOWER);
    let (a, b) = (asked(1, 10, 1), asked(2, 20, 1));
    whole.take(a);
    whole.take(b);
    let (mut lower, mut upper) = whole.split();
    // File 1 is in the lower part, file 2 in the upper one.
    lower.renew(a);
    upper.renew(b);
    let c = asked(3, 30, 2);
    assert_eq!(lower.token(c), 3);
    let mut one = upper.merge(&mut lower);
    let rows = [1, 2, 3].map(|n| one.row(n).map(|row| (row.token, row.marked)));
    assert_eq!(rows, [Some((1, false)), Some((2, false)), Some((3, false))]);
    assert_eq!(one.token(asked(4, 40, 1)), 4);
    // Nobody is asked in the shard that has nothing any more.
    for change in [
        LeaseChange::Take(asked(5, 50, 1), TTL),
        LeaseChange::Release(a),
    ] {
        assert_eq!(lower.change(change), LeaseAnswer::LookAgain);
    }
    let left = lower.write(1, 9, vec![proof(&a, 1)]);
    assert_eq!(left, LogResponse::OutOfRange);
}

/// It was given back in the part that has the file, and the row there is gone.
#[test]
fn a_merge_does_not_bring_back_a_lease_that_is_over() {
    for file_is_in_upper in [true, false] {
        let mut whole = Shard::new(LOWER);
        let a = asked(1, 10, 1);
        whole.take(a);
        let (mut lower, mut upper) = whole.split();
        let has_file = if file_is_in_upper {
            &mut upper
        } else {
            &mut lower
        };
        has_file.release(a);
        has_file.pass(1);
        has_file.pass(MAX_TTL_MS + 1);
        assert!(has_file.row(1).is_none());
        let mut one = upper.merge(&mut lower);
        assert!(one.row(1).is_none());
        let late = one.write(1, 9, vec![proof(&a, 1)]);
        assert_eq!(late, fenced(0, TakenBefore::No));
    }
}

#[test]
fn of_two_rows_for_a_file_the_one_that_was_used_stays() {
    let (a, b) = (asked(1, 10, 1), asked(1, 11, 2));
    let parts = |in_upper: &dyn Fn(&mut Shard), in_lower: &dyn Fn(&mut Shard)| {
        let mut whole = Shard::new(LOWER);
        whole.take(a);
        whole.pass(1);
        let (mut lower, mut upper) = whole.split();
        in_upper(&mut upper);
        in_lower(&mut lower);
        upper.merge(&mut lower).row(1).unwrap()
    };
    let next = |s: &mut Shard| {
        s.release(a);
        assert_eq!(s.token(b), 2);
    };
    let release = |s: &mut Shard| assert_eq!(s.release(a), LeaseAnswer::Released);
    let renew = |s: &mut Shard| assert_eq!(s.renew(a), holds(1, TTL));
    let older = |s: &mut Shard| {
        s.pass(1);
        s.pass(5_000);
    };
    let nothing = |_: &mut Shard| ();
    for (uses, says) in [
        (&next as &dyn Fn(&mut Shard), (2, false, false)),
        (&release, (1, true, false)),
        (&renew, (1, false, false)),
        (&nothing, (1, false, true)),
    ] {
        for row in [parts(uses, &older), parts(&older, uses)] {
            assert_eq!((row.token, row.released, row.marked), says);
            assert_eq!(row.age.ms(), 0, "the younger one");
        }
    }
}

/// Half of what is free is the most that a tenant gets, and one holder has a limit.
#[test]
fn a_tenant_leaves_room_for_others() {
    let mut leases = Leases::default();
    let mut take = |tenant: u128, who: u16, n: u128| {
        let mut digest = [0; 32];
        digest[..2].copy_from_slice(&who.to_be_bytes());
        let asked = AskedLease {
            holder: Holder {
                tenant: OrgId(Uuid::from_u128(tenant)),
                who: digest,
            },
            ..asked(tenant << 64 | u128::from(who) << 32 | n, 1, 0)
        };
        // As `take` does. To count the rows for each of so many takes a minute.
        leases.has_room_for(&asked.holder) && {
            leases.take(&asked, TTL);
            true
        }
    };
    assert_eq!((0..2000).filter(|n| take(1, 0, *n)).count(), 1024);
    assert!(take(1, 1, 0));
    // The same file again needs no room.
    let there = leases.rows.values().next().unwrap().holder;
    let first = *leases.rows.keys().next().unwrap();
    assert!(!leases.has_room_for(&there));
    let again = AskedLease {
        id: Uuid::from_u128(5),
        file: first,
        holder: there,
    };
    leases.rows.get_mut(&first).unwrap().released = true;
    assert!(matches!(
        leases.take(&again, TTL),
        LeaseAnswer::Holds { .. }
    ));

    let row = *leases.rows.values().next().unwrap();
    let of = |tenant: u128, n: u128| Row {
        holder: Holder {
            tenant: OrgId(Uuid::from_u128(tenant)),
            who: blake(n),
        },
        ..row
    };
    leases.rows = (0..32_767).map(|n| (file(n), of(1, n))).collect();
    let holder = |tenant| Holder {
        tenant: OrgId(Uuid::from_u128(tenant)),
        who: [9; 32],
    };
    assert!(leases.has_room_for(&holder(1)));
    leases.rows.insert(file(32_767), of(1, 32_767));
    assert!(!leases.has_room_for(&holder(1)));
    assert!(leases.has_room_for(&holder(2)));
    leases.rows = (0..65_536).map(|n| (file(n), of(n, n))).collect();
    assert!(!leases.has_room_for(&holder(70_000)), "it is full");
}

/// A holder of its own for each number.
fn blake(n: u128) -> [u8; 32] {
    let mut who = [0; 32];
    who[..16].copy_from_slice(&n.to_be_bytes());
    who
}

#[tokio::test]
async fn a_node_that_gets_a_snapshot_has_the_leases() {
    let mut shard = Shard::new(LOWER);
    let a = asked(1, 10, 1);
    shard.take(a);
    shard.pass(1);
    shard.pass(5_000);
    // In the middle of a split: what the other part gets is there too.
    shard.give(1, UPPER, Some(0x80));
    let leases = shard.state.leases.clone();
    let machine = |state| ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(state)));
    let image = machine(shard.state).build_snapshot().await.unwrap();
    let there = Arc::new(parking_lot::Mutex::new(Shard::new(LOWER).state));
    let mut to = ShardStateMachine::new(Arc::clone(&there));
    let installed = to.install_snapshot(&image.meta, image.snapshot);
    installed.await.unwrap();
    assert_eq!(there.lock().leases, leases);
}
