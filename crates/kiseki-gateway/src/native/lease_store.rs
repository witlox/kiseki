//! In-process lease store (ADR-042 §9, I-NG10/I-NG12/I-NG14).
//!
//! Holds active write leases, one for a file. Each lease carries a fencing token
//! (monotonic for the file) so that a stale token from a renewed-but-expired holder is
//! rejected on subsequent writes (gate-1 F-H4 ordering).
//!
//! It is not replicated: another node knows nothing of these leases. ADR-042 §6 has
//! them in a Raft group, with the state that recognizes a repeated request.

use kiseki_common::ids::{CompositionId, NamespaceId};
use kiseki_common::rights::Requester;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// The file that a lease is for.
pub type Leased = (NamespaceId, CompositionId);

/// What we hand back to the client on `AcquireLease` / `RenewLease`.
#[allow(missing_docs)]
#[derive(Debug, Clone)]
pub struct LeaseGrant {
    pub lease_id: [u8; 16],
    pub fencing_token: u64,
    pub ttl_ms: u64,
    pub expires_at_millis_since_epoch: u64,
}

#[derive(Debug, Clone)]
struct LeaseRecord {
    lease_id: [u8; 16],
    fencing_token: u64,
    expires_at_millis_since_epoch: u64,
    holder: Requester,
}

impl LeaseRecord {
    fn is(&self, lease_id: [u8; 16], who: &Requester) -> bool {
        self.lease_id == lease_id && self.holder.is_who(who)
    }

    fn grant(&self, ttl_ms: u64) -> LeaseGrant {
        LeaseGrant {
            lease_id: self.lease_id,
            fencing_token: self.fencing_token,
            ttl_ms,
            expires_at_millis_since_epoch: self.expires_at_millis_since_epoch,
        }
    }
}

/// Outcome of an attempt to acquire.
#[allow(missing_docs)]
#[derive(Debug)]
pub enum AcquireOutcome {
    Granted(LeaseGrant),
    /// There is a lease that has not expired.
    Held {
        ttl_remaining_ms: u64,
    },
    /// This node is in drain mode and refusing new leases.
    Draining {
        quiesce_window_remaining_ms: u64,
    },
}

/// Outcome of a renewal attempt.
#[allow(missing_docs)]
#[derive(Debug)]
pub enum RenewOutcome {
    Renewed(LeaseGrant),
    /// The lease expired, and nobody has got another one since.
    Expired {
        current_fencing_token: u64,
    },
    /// The requester has no such lease.
    NotFound,
}

/// In-process lease store. See module docs.
#[derive(Debug, Default)]
pub struct LeaseStore {
    leases: Mutex<HashMap<Leased, LeaseRecord>>,
    /// The last fencing token of each file. Monotonically increases — token N+1
    /// always > token N — so a renewed-then-expired holder's stale token compares
    /// less than the new holder's (Lamport pattern, I-NG12).
    fencing: Mutex<HashMap<Leased, u64>>,
    /// Drain mode: when set to `Some(quiesce_deadline_ms)` future
    /// `acquire()` calls return `Draining` until the deadline passes.
    drain_until_ms: Mutex<Option<u64>>,
    /// How often a drain began or was cancelled.
    drain_changes: AtomicU64,
    /// Quiesce window length when drain is initiated. Reported back to
    /// callers so they can decide between waiting or routing elsewhere.
    quiesce_window_ms: u64,
}

impl LeaseStore {
    /// Build a new lease store. `quiesce_window_ms` is what
    /// `begin_drain` reports back to clients during graceful shutdown.
    #[must_use]
    pub fn new(quiesce_window_ms: u64) -> Self {
        Self {
            quiesce_window_ms,
            ..Self::default()
        }
    }

    /// Acquire a write lease on `file` for `who`, who may write to it. `now_ms` is the
    /// current wall clock, used for expiry; `ttl_ms` is what the caller asked for (server
    /// may clamp). `lease_id` is the server-side opaque 16-byte ID.
    pub fn acquire(
        &self,
        who: &Requester,
        file: Leased,
        ttl_ms: u64,
        lease_id: [u8; 16],
        now_ms: u64,
    ) -> AcquireOutcome {
        // I-NG14: while draining, admit only a lease that ends inside the
        // quiesce window (the verified kernel). Refusing every acquire,
        // as this did, contradicted the invariant.
        if let Some(deadline) = *self.drain_until_ms.lock() {
            if now_ms < deadline {
                let remaining = deadline - now_ms;
                if !kiseki_proto::native_gateway_kernel::lease_acquire_on_node_allowed(
                    true, ttl_ms, remaining,
                ) {
                    return AcquireOutcome::Draining {
                        quiesce_window_remaining_ms: remaining,
                    };
                }
            }
        }
        let mut leases = self.leases.lock();
        if let Some(existing) = leases.get(&file) {
            if existing.expires_at_millis_since_epoch > now_ms {
                return AcquireOutcome::Held {
                    ttl_remaining_ms: existing.expires_at_millis_since_epoch - now_ms,
                };
            }
            // Expired — fall through to mint a new fencing token + lease.
        }
        let fencing_token = {
            let mut fencing = self.fencing.lock();
            let last = fencing.entry(file).or_insert(0);
            *last += 1;
            *last
        };
        let record = LeaseRecord {
            lease_id,
            fencing_token,
            expires_at_millis_since_epoch: now_ms.saturating_add(ttl_ms),
            holder: who.clone(),
        };
        let granted = record.grant(ttl_ms);
        leases.insert(file, record);
        AcquireOutcome::Granted(granted)
    }

    /// The file of a lease that `who` holds, also if it has expired. `None`: there is no
    /// such lease, or it is somebody else's.
    #[must_use]
    pub fn held(&self, lease_id: [u8; 16], who: &Requester) -> Option<Leased> {
        let leases = self.leases.lock();
        let mut held = leases.iter().filter(|(_, lease)| lease.is(lease_id, who));
        held.next().map(|(file, _)| *file)
    }

    /// Renew an existing lease. Same fencing token (renewal does NOT bump it — only a
    /// fresh acquire after expiry does).
    pub fn renew(
        &self,
        lease_id: [u8; 16],
        who: &Requester,
        ttl_ms: u64,
        now_ms: u64,
    ) -> RenewOutcome {
        let mut leases = self.leases.lock();
        let Some(lease) = leases.values_mut().find(|lease| lease.is(lease_id, who)) else {
            return RenewOutcome::NotFound;
        };
        if lease.expires_at_millis_since_epoch <= now_ms {
            // It stays as it is until a fresh acquire overwrites it.
            return RenewOutcome::Expired {
                current_fencing_token: lease.fencing_token,
            };
        }
        lease.expires_at_millis_since_epoch = now_ms.saturating_add(ttl_ms);
        RenewOutcome::Renewed(lease.grant(ttl_ms))
    }

    /// Release a lease that `who` holds. Whether there was one.
    #[must_use]
    pub fn release(&self, lease_id: [u8; 16], who: &Requester) -> bool {
        let mut leases = self.leases.lock();
        let held = leases.iter().find(|(_, lease)| lease.is(lease_id, who));
        let held = held.map(|(file, _)| *file);
        held.is_some_and(|file| leases.remove(&file).is_some())
    }

    /// Validate a fencing token against the most recent lease for the file. Meant for the
    /// write path BEFORE the dedup short-circuit (gate-1 F-H4), so that a write with a
    /// stale token can't piggy-back on dedup. No write path asks it yet (I-NG12).
    #[must_use]
    pub fn check_fencing_token(&self, file: Leased, presented_token: u64) -> bool {
        let last = self.fencing.lock().get(&file).copied();
        kiseki_proto::native_gateway_kernel::fenced_write_check_order(
            last.is_some(),
            last.unwrap_or(0),
            presented_token,
            false,
        ) != 2
    }

    /// Initiate drain mode (I-NG14). Until `now_ms + quiesce_window_ms`,
    /// `acquire` returns `Draining` for any lease that would outlast the
    /// window. Existing leases continue to operate.
    ///
    /// Idempotent: a drain already begun keeps its deadline. The same
    /// drain can reach a node more than once (a repeated
    /// `SetNodeDraining`, a snapshot install, the sync at attach), and
    /// resetting the deadline each time would postpone it.
    pub fn begin_drain(&self, now_ms: u64) {
        let mut until = self.drain_until_ms.lock();
        if until.is_none() {
            *until = Some(now_ms.saturating_add(self.quiesce_window_ms));
            self.drain_changes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Leave drain mode: the drain was cancelled. New leases are admitted
    /// as on any node.
    pub fn end_drain(&self) {
        let mut until = self.drain_until_ms.lock();
        if until.take().is_some() {
            self.drain_changes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// How often that changed, and what is left of the window if this node drains.
    #[must_use]
    pub fn drain(&self, now_ms: u64) -> (u64, Option<u64>) {
        let until = self.drain_until_ms.lock();
        let changes = self.drain_changes.load(Ordering::SeqCst);
        (changes, until.map(|until| until.saturating_sub(now_ms)))
    }
}

#[cfg(test)]
#[allow(clippy::manual_let_else)]
mod tests {
    use super::*;
    use kiseki_common::ids::OrgId;
    use kiseki_common::rights::Identity;

    fn who(name: &str) -> Requester {
        let identity = Identity {
            issuer: "https://idp".into(),
            subject: name.into(),
            groups: vec![].into(),
        };
        Requester::identified(OrgId(uuid::Uuid::from_u128(1)), identity)
    }

    fn file(n: u128) -> Leased {
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        (ns, CompositionId(uuid::Uuid::from_u128(n)))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn acquire_grants_fresh_lease_with_fencing_token_1() {
        let s = LeaseStore::new(60_000);
        let outcome = s.acquire(&who("alice"), file(42), 30_000, [0xab; 16], 1_000);
        match outcome {
            AcquireOutcome::Granted(g) => {
                assert_eq!(g.fencing_token, 1);
                assert_eq!(g.expires_at_millis_since_epoch, 31_000);
            }
            other => panic!("expected Granted, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn second_acquire_while_held_returns_held() {
        let s = LeaseStore::new(60_000);
        let _ = s.acquire(&who("alice"), file(42), 30_000, [0xab; 16], 1_000);
        let outcome = s.acquire(&who("bob"), file(42), 30_000, [0xcd; 16], 1_500);
        assert!(matches!(outcome, AcquireOutcome::Held { .. }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fencing_token_monotonically_increases_after_expiry() {
        let s = LeaseStore::new(60_000);
        let g1 = match s.acquire(&who("alice"), file(42), 1_000, [0xab; 16], 1_000) {
            AcquireOutcome::Granted(g) => g,
            _ => unreachable!(),
        };
        // Wall clock advances past lease expiry; bob acquires.
        let g2 = match s.acquire(&who("bob"), file(42), 1_000, [0xcd; 16], 5_000) {
            AcquireOutcome::Granted(g) => g,
            _ => unreachable!(),
        };
        assert!(g2.fencing_token > g1.fencing_token);
        // Alice's token is now stale.
        assert!(!s.check_fencing_token(file(42), g1.fencing_token));
        assert!(s.check_fencing_token(file(42), g2.fencing_token));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn renew_keeps_same_fencing_token() {
        let s = LeaseStore::new(60_000);
        let g = match s.acquire(&who("alice"), file(42), 30_000, [0xab; 16], 1_000) {
            AcquireOutcome::Granted(g) => g,
            _ => unreachable!(),
        };
        match s.renew(g.lease_id, &who("alice"), 30_000, 5_000) {
            RenewOutcome::Renewed(r) => {
                assert_eq!(r.fencing_token, g.fencing_token);
                assert_eq!(r.expires_at_millis_since_epoch, 35_000);
            }
            _ => unreachable!(),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn renew_after_expiry_returns_expired() {
        let s = LeaseStore::new(60_000);
        let g = match s.acquire(&who("alice"), file(42), 1_000, [0xab; 16], 1_000) {
            AcquireOutcome::Granted(g) => g,
            _ => unreachable!(),
        };
        // Wait past expiry.
        let outcome = s.renew(g.lease_id, &who("alice"), 30_000, 5_000);
        assert!(matches!(outcome, RenewOutcome::Expired { .. }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_by_holder_succeeds() {
        let s = LeaseStore::new(60_000);
        let g = match s.acquire(&who("alice"), file(42), 30_000, [0xab; 16], 1_000) {
            AcquireOutcome::Granted(g) => g,
            _ => unreachable!(),
        };
        assert!(s.release(g.lease_id, &who("alice")));
        let again = s.acquire(&who("bob"), file(42), 30_000, [0xcd; 16], 1_500);
        assert!(matches!(again, AcquireOutcome::Granted(_)));
    }

    /// `I-Acc5`: a lease that somebody else holds is none, whatever is done with it.
    /// Which groups the holder is in by then says nothing.
    #[test]
    fn a_lease_is_its_holders() {
        let s = LeaseStore::new(60_000);
        let AcquireOutcome::Granted(g) =
            s.acquire(&who("alice"), file(42), 30_000, [0xab; 16], 1_000)
        else {
            panic!("granted");
        };
        let tenant = OrgId(uuid::Uuid::from_u128(1));
        let other = OrgId(uuid::Uuid::from_u128(3));
        let strangers = [
            who("bob"),
            Requester::unidentified(tenant),
            Requester::unidentified(other),
        ];
        for stranger in strangers {
            assert_eq!(s.held(g.lease_id, &stranger), None);
            let renewed = s.renew(g.lease_id, &stranger, 30_000, 2_000);
            assert!(matches!(renewed, RenewOutcome::NotFound));
            assert!(!s.release(g.lease_id, &stranger));
        }
        let mut alice = who("alice").identity().unwrap().clone();
        alice.groups = vec!["new".into()].into();
        let alice = Requester::identified(tenant, alice);
        assert_eq!(s.held(g.lease_id, &alice), Some(file(42)));
        assert!(s.release(g.lease_id, &alice));
    }

    /// A drain that reaches the node twice keeps its first deadline; a
    /// reset would postpone the window. A cancel clears it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_repeated_drain_keeps_its_first_deadline() {
        let s = LeaseStore::new(10_000);
        s.begin_drain(1_000); // window ends at 11_000
        s.begin_drain(9_000); // the same drain again; must not move it to 19_000
        match s.acquire(&who("alice"), file(42), 5_000, [0xab; 16], 9_000) {
            AcquireOutcome::Draining {
                quiesce_window_remaining_ms,
            } => assert_eq!(quiesce_window_remaining_ms, 2_000),
            _ => panic!("a 5 s lease outlasts the 2 s left in the first window"),
        }
        s.end_drain();
        assert!(matches!(
            s.acquire(&who("alice"), file(43), 5_000, [0xac; 16], 9_000),
            AcquireOutcome::Granted(_)
        ));
    }

    /// I-NG14: on a draining node a new lease is accepted only if its TTL
    /// ends inside the quiesce window; otherwise `Draining`. The old
    /// version of this test refused a 30 s lease inside a 59.5 s window,
    /// which the invariant admits.
    #[tokio::test(flavor = "multi_thread")]
    async fn drain_admits_only_a_lease_that_ends_inside_the_window() {
        let s = LeaseStore::new(60_000);
        s.begin_drain(1_000);
        // 59.5 s of the window remain at t = 1.5 s.
        assert!(matches!(
            s.acquire(&who("alice"), file(42), 90_000, [0xab; 16], 1_500),
            AcquireOutcome::Draining { .. }
        ));
        assert!(matches!(
            s.acquire(&who("alice"), file(43), 30_000, [0xac; 16], 1_500),
            AcquireOutcome::Granted(_)
        ));
    }
}
