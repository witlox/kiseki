//! The under-replication scrub (Phase 16b step 5): [`UnderReplicationScrub`]
//! probes the placement set with `HasFragment` and re-replicates from
//! a healthy peer when fewer than `copies` peers report present.
//!
//! - [`UnderReplicationPolicy`] is a pure function with no I/O.
//! - [`UnderReplicationScrub`] orchestrates it across a list of chunks; whom
//!   it asks and who repairs are trait objects.
//!
//! What no row ever named (F-D7) is not looked for here: only the server sees all the rows that can
//! name a chunk (its `orphan_chunks`).

use async_trait::async_trait;
use kiseki_common::ids::{ChunkId, OrgId};

// === Phase 16b step 5: under-replication scrub ===========================

/// Decision for a single chunk's repair status.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplicationDecision {
    /// Every placement peer holds the fragment — no action.
    Healthy,
    /// Fewer than `copies` peers hold the fragment but at least
    /// one does. Repair from a healthy peer.
    Repair,
    /// `min_acks` not satisfied — durability invariant broken.
    /// Repair if possible; otherwise the chunk is at risk of loss.
    Critical,
    /// No peer reports present. F-D5 territory: cannot repair from
    /// the cluster; the data may be permanently lost.
    Lost,
}

/// Pure-function policy for the under-replication scrub.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnderReplicationPolicy {
    /// Replication factor (`copies` from [`ClusterDurabilityDefaults`]).
    pub target_copies: u8,
    /// Minimum healthy copies for the durability invariant
    /// (`min_acks` from [`ClusterDurabilityDefaults`]).
    pub min_acks: usize,
}

impl UnderReplicationPolicy {
    /// Decide what to do given the per-peer presence vector. The
    /// length of `present` is the placement-list size (already
    /// reduced to peers that should hold the fragment).
    #[must_use]
    pub fn evaluate(&self, present: &[bool]) -> ReplicationDecision {
        let healthy = present.iter().filter(|p| **p).count();
        if healthy == 0 {
            ReplicationDecision::Lost
        } else if healthy < self.min_acks {
            ReplicationDecision::Critical
        } else if healthy < usize::from(self.target_copies) && healthy < present.len() {
            ReplicationDecision::Repair
        } else {
            ReplicationDecision::Healthy
        }
    }
}

/// Trait for asking each placement peer "do you hold this chunk?".
/// One call per (chunk, peer); production wiring uses the gRPC
/// `HasFragment` RPC, tests use a HashMap-backed fake.
#[async_trait]
pub trait FragmentAvailabilityOracle: Send + Sync {
    /// Returns one bool per peer in `peer_ids`, in order. `false`
    /// covers both "peer reachable + reports absent" and "peer
    /// unreachable" — both are signals the chunk needs repair.
    async fn check(&self, chunk_id: ChunkId, peer_ids: &[u64]) -> Vec<bool>;

    /// Presence of whole-envelope replicas: every placement entry holds
    /// the chunk at `fragment_index = 0` (Replication-N), unlike `check`,
    /// which probes slot `i` for fragment `i` (EC). Defaults to `check`
    /// for oracles that do not distinguish the two.
    async fn check_replicas(&self, chunk_id: ChunkId, peer_ids: &[u64]) -> Vec<bool> {
        self.check(chunk_id, peer_ids).await
    }
}

/// Trait for re-replicating a chunk from a known-good peer onto a
/// known-missing peer. Production wiring fetches via `GetFragment`
/// from the source and `PutFragment` on the destination.
#[async_trait]
pub trait Repairer: Send + Sync {
    /// Re-replicate `chunk_id` from `from_peer` to `to_peer`.
    /// Replication-N semantics — every peer holds the whole envelope
    /// at `fragment_index = 0`, so this is a simple GET + PUT.
    /// `tenant` is whose chunk it is, as its row says.
    async fn repair(
        &self,
        tenant: OrgId,
        chunk_id: ChunkId,
        from_peer: u64,
        to_peer: u64,
    ) -> Result<(), String>;

    /// Phase 16e step 2: EC repair. Gathers ≥X fragments from the
    /// healthy peer/index pairs, decodes to the original ciphertext
    /// (using `original_len`), re-encodes via the same EC strategy,
    /// and writes the missing peer's fragment via `PutFragment`.
    /// Closes I-D1 ("repaired from EC parity") for production
    /// 6+ node clusters where EC is the default per I-C4.
    ///
    /// `healthy_peers` is a slice of `(peer_id, fragment_index)`
    /// tuples — the `fragment_index` lets the repairer GET the right
    /// shard from each source. `missing` is the destination
    /// `(peer_id, fragment_index)` to populate.
    ///
    /// Default impl falls back to [`Self::repair`] from the first
    /// healthy peer — correct for Replication-N (where every index
    /// is 0) but wrong for EC (where each peer holds a distinct
    /// shard). Production EC implementations (e.g. `FabricRepairer`)
    /// override this.
    async fn repair_ec(
        &self,
        tenant: OrgId,
        chunk_id: ChunkId,
        healthy_peers: &[(u64, u32)],
        missing: (u64, u32),
        _strategy: crate::ec::EcStrategy,
        _original_len: usize,
    ) -> Result<(), String> {
        let Some(&(src, _)) = healthy_peers.first() else {
            return Err("no healthy source peers".into());
        };
        self.repair(tenant, chunk_id, src, missing.0).await
    }
}

/// Result of a repair-scrub pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UnderReplicationReport {
    /// Chunks scanned.
    pub scanned: u64,
    /// Chunks at full `target_copies`.
    pub healthy: u64,
    /// Chunks repaired (re-replicated to at least one missing peer).
    pub repaired: u64,
    /// Chunks at risk: too few healthy copies but >0.
    pub critical: u64,
    /// Chunks with zero healthy copies, or too few fragments to read them — F-D5. A node
    /// that does not answer has none.
    pub lost: u64,
    /// Chunks of which a missing copy could not be stored.
    pub repair_errors: u64,
}

impl UnderReplicationReport {
    /// Add what another part of the same pass found.
    pub(crate) fn add(&mut self, other: &Self) {
        self.scanned += other.scanned;
        self.healthy += other.healthy;
        self.repaired += other.repaired;
        self.critical += other.critical;
        self.lost += other.lost;
        self.repair_errors += other.repair_errors;
    }

    /// What came of storing the missing copies of one chunk. If some were
    /// stored and some not, it counts as repaired and as an error.
    fn count(&mut self, before: ReplicationDecision, stored: &[Result<(), String>]) {
        if stored.iter().any(Result::is_ok) {
            self.repaired += 1;
            self.critical += u64::from(matches!(before, ReplicationDecision::Critical));
        }
        self.repair_errors += u64::from(stored.iter().any(Result::is_err));
    }
}

/// Per-chunk input to the scrub.
#[derive(Clone, Debug)]
pub struct ChunkPlacement {
    /// Whose chunk it is.
    pub tenant: OrgId,
    /// Chunk id.
    pub chunk_id: ChunkId,
    /// Peer ids that should hold this chunk's fragment.
    pub placement: Vec<u64>,
}

/// Phase 16e step 3: per-chunk input for the EC scrub. Carries
/// `original_len` from `cluster_chunk_state` (16d step 3) so
/// `repair_ec` can size the decoded output exactly.
#[derive(Clone, Debug)]
pub struct ChunkPlacementWithLen {
    /// Whose chunk it is.
    pub tenant: OrgId,
    /// Chunk id.
    pub chunk_id: ChunkId,
    /// Peer ids that should hold this chunk's fragments — the
    /// `i`-th entry holds `fragment_index = i`.
    pub placement: Vec<u64>,
    /// Pre-encode ciphertext length, from `cluster_chunk_state`.
    pub original_len: usize,
}

/// Orchestrator for the under-replication scrub.
pub struct UnderReplicationScrub {
    policy: UnderReplicationPolicy,
    /// Phase 16e step 3: optional EC strategy. When set, [`run_ec`]
    /// dispatches via [`Repairer::repair_ec`] (decode + re-encode);
    /// otherwise the legacy [`run`] path uses [`Repairer::repair`]
    /// (Replication-N copy).
    strategy: Option<crate::ec::EcStrategy>,
}

impl UnderReplicationScrub {
    /// Build a scrub with the given policy.
    #[must_use]
    pub fn new(policy: UnderReplicationPolicy) -> Self {
        Self {
            policy,
            strategy: None,
        }
    }

    /// Phase 16e step 3: configure the EC strategy. Pass to enable
    /// [`run_ec`]; the legacy [`run`] path remains for Replication-N.
    #[must_use]
    pub fn with_strategy(mut self, strategy: crate::ec::EcStrategy) -> Self {
        self.strategy = Some(strategy);
        self
    }

    /// Run a scrub pass over `candidates`. The oracle answers per-
    /// peer presence; the repairer is invoked for chunks that need
    /// repair AND have at least one healthy source.
    pub async fn run<O, R>(
        &self,
        candidates: &[ChunkPlacement],
        oracle: &O,
        repairer: &R,
    ) -> UnderReplicationReport
    where
        O: FragmentAvailabilityOracle + ?Sized,
        R: Repairer + ?Sized,
    {
        let mut report = UnderReplicationReport::default();
        for cp in candidates {
            report.scanned += 1;
            let presence = oracle.check_replicas(cp.chunk_id, &cp.placement).await;
            match self.policy.evaluate(&presence) {
                ReplicationDecision::Healthy => report.healthy += 1,
                ReplicationDecision::Lost => report.lost += 1,
                ReplicationDecision::Repair | ReplicationDecision::Critical => {
                    let healthy_peers: Vec<u64> = cp
                        .placement
                        .iter()
                        .zip(&presence)
                        .filter(|(_, p)| **p)
                        .map(|(id, _)| *id)
                        .collect();
                    let missing_peers: Vec<u64> = cp
                        .placement
                        .iter()
                        .zip(&presence)
                        .filter(|(_, p)| !**p)
                        .map(|(id, _)| *id)
                        .collect();
                    let Some(&src) = healthy_peers.first() else {
                        report.lost += 1;
                        continue;
                    };
                    // One that is down must not keep the others from a copy.
                    let mut stored = Vec::with_capacity(missing_peers.len());
                    for dst in missing_peers {
                        stored.push(repairer.repair(cp.tenant, cp.chunk_id, src, dst).await);
                    }
                    report.count(self.policy.evaluate(&presence), &stored);
                }
            }
        }
        report
    }

    /// Phase 16e step 3: EC-aware scrub pass. For each candidate
    /// chunk, probe per-peer presence; if `healthy < target_copies`
    /// dispatch to [`Repairer::repair_ec`] with the full healthy
    /// `(peer, fragment_index)` set + the missing peer + the
    /// configured strategy + `original_len` from
    /// `cluster_chunk_state`.
    ///
    /// Falls back to the legacy [`Self::run`] path when no strategy
    /// is configured (Replication-N).
    pub async fn run_ec<O, R>(
        &self,
        candidates: &[ChunkPlacementWithLen],
        oracle: &O,
        repairer: &R,
    ) -> UnderReplicationReport
    where
        O: FragmentAvailabilityOracle + ?Sized,
        R: Repairer + ?Sized,
    {
        // A `Replication` strategy is not EC: its copies all sit at
        // `fragment_index = 0`. Before, any `Some(strategy)` took the EC
        // path, so every replicated chunk read as one copy and its
        // "repair" failed — on every cluster below the EC threshold.
        let Some(strategy @ crate::ec::EcStrategy::Ec { .. }) = self.strategy else {
            // No EC strategy: forward to the Replication-N path.
            let simple: Vec<ChunkPlacement> = candidates
                .iter()
                .map(|c| ChunkPlacement {
                    tenant: c.tenant,
                    chunk_id: c.chunk_id,
                    placement: c.placement.clone(),
                })
                .collect();
            return self.run(&simple, oracle, repairer).await;
        };

        let mut report = UnderReplicationReport::default();
        for cp in candidates {
            report.scanned += 1;
            let presence = oracle.check(cp.chunk_id, &cp.placement).await;
            match self.policy.evaluate(&presence) {
                ReplicationDecision::Healthy => report.healthy += 1,
                ReplicationDecision::Lost => report.lost += 1,
                ReplicationDecision::Repair | ReplicationDecision::Critical => {
                    let healthy_peers: Vec<(u64, u32)> = cp
                        .placement
                        .iter()
                        .zip(&presence)
                        .enumerate()
                        .filter(|(_, (_, p))| **p)
                        .map(|(i, (id, _))| (*id, u32::try_from(i).unwrap_or(u32::MAX)))
                        .collect();
                    if healthy_peers.len() < strategy.min_fragments_for_read() {
                        report.lost += 1;
                        continue;
                    }
                    let slots = (0..).zip(cp.placement.iter().zip(&presence));
                    let mut stored = Vec::new();
                    for (index, (&peer, _)) in slots.filter(|(_, (_, there))| !**there) {
                        let repair = repairer.repair_ec(
                            cp.tenant,
                            cp.chunk_id,
                            &healthy_peers,
                            (peer, index),
                            strategy,
                            cp.original_len,
                        );
                        stored.push(repair.await);
                    }
                    report.count(self.policy.evaluate(&presence), &stored);
                }
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// An oracle whose EC-slot answer and replica answer differ, as for a
    /// whole-envelope replica held by every node.
    struct ReplicaOnlyOracle;

    #[async_trait]
    impl FragmentAvailabilityOracle for ReplicaOnlyOracle {
        async fn check(&self, _chunk_id: ChunkId, peer_ids: &[u64]) -> Vec<bool> {
            let mut v = vec![false; peer_ids.len()];
            if let Some(first) = v.first_mut() {
                *first = true;
            }
            v
        }
        async fn check_replicas(&self, _chunk_id: ChunkId, peer_ids: &[u64]) -> Vec<bool> {
            vec![true; peer_ids.len()]
        }
    }

    struct NoRepair;

    #[async_trait]
    impl Repairer for NoRepair {
        async fn repair(&self, _t: OrgId, _c: ChunkId, _from: u64, _to: u64) -> Result<(), String> {
            Err("unexpected repair".into())
        }
    }

    /// A replicated chunk under a `Replication` strategy is checked as
    /// replicas, not EC fragments (Tier 2, PR #381: the 3-node `RepairChunk`
    /// scenario read a healthy chunk as one copy).
    #[tokio::test]
    async fn run_ec_with_a_replication_strategy_checks_replicas() {
        let report = UnderReplicationScrub::new(UnderReplicationPolicy {
            target_copies: 3,
            min_acks: 2,
        })
        .with_strategy(crate::ec::EcStrategy::Replication { copies: 3 })
        .run_ec(
            &[ChunkPlacementWithLen {
                tenant: OrgId(uuid::Uuid::nil()),
                chunk_id: ChunkId([0xE1; 32]),
                placement: vec![1, 2, 3],
                original_len: 10,
            }],
            &ReplicaOnlyOracle,
            &NoRepair,
        )
        .await;
        assert_eq!((report.healthy, report.repair_errors), (1, 0), "{report:?}");
    }

    // --- orchestrator tests --------------------------------------------------

    fn cid(b: u8) -> ChunkId {
        ChunkId([b; 32])
    }

    // === Phase 16b step 5: under-replication scrub ===========================

    #[test]
    fn replication_policy_all_present_is_healthy() {
        let p = UnderReplicationPolicy {
            target_copies: 3,
            min_acks: 2,
        };
        assert_eq!(
            p.evaluate(&[true, true, true]),
            ReplicationDecision::Healthy
        );
    }

    #[test]
    fn replication_policy_one_missing_is_repair() {
        let p = UnderReplicationPolicy {
            target_copies: 3,
            min_acks: 2,
        };
        // 2 of 3 healthy: still meets min_acks but below target → Repair.
        assert_eq!(
            p.evaluate(&[true, true, false]),
            ReplicationDecision::Repair,
        );
    }

    #[test]
    fn replication_policy_below_min_acks_is_critical() {
        let p = UnderReplicationPolicy {
            target_copies: 3,
            min_acks: 2,
        };
        // 1 of 3 healthy: under min_acks, still recoverable.
        assert_eq!(
            p.evaluate(&[true, false, false]),
            ReplicationDecision::Critical,
        );
    }

    #[test]
    fn replication_policy_all_missing_is_lost() {
        let p = UnderReplicationPolicy {
            target_copies: 3,
            min_acks: 2,
        };
        assert_eq!(
            p.evaluate(&[false, false, false]),
            ReplicationDecision::Lost,
        );
    }

    #[test]
    fn replication_policy_target_met_below_placement_size_is_healthy() {
        // EC-style edge case: placement might list 4 peers but only
        // target_copies=3 are required healthy. Today (Replication-N)
        // placement.len() == target_copies, but the policy must still
        // return Healthy when healthy >= target_copies.
        let p = UnderReplicationPolicy {
            target_copies: 3,
            min_acks: 2,
        };
        assert_eq!(
            p.evaluate(&[true, true, true, false]),
            ReplicationDecision::Healthy,
        );
    }

    /// Mock availability oracle: returns the bool vector exactly as
    /// stored, indexed by `chunk_id`'s first byte.
    struct FakeAvailability {
        responses: std::collections::HashMap<ChunkId, Vec<bool>>,
    }

    #[async_trait]
    impl FragmentAvailabilityOracle for FakeAvailability {
        async fn check(&self, chunk_id: ChunkId, _peer_ids: &[u64]) -> Vec<bool> {
            self.responses.get(&chunk_id).cloned().unwrap_or_default()
        }
    }

    type EcRepairCall = (
        ChunkId,
        Vec<(u64, u32)>,
        (u64, u32),
        crate::ec::EcStrategy,
        usize,
    );

    #[derive(Default)]
    struct FakeRepairer {
        repairs: Mutex<Vec<(ChunkId, u64, u64)>>,
        ec_repairs: Mutex<Vec<EcRepairCall>>,
        fail_on: Option<ChunkId>,
        down: Option<u64>,
    }

    #[async_trait]
    impl Repairer for FakeRepairer {
        async fn repair(
            &self,
            _tenant: OrgId,
            chunk_id: ChunkId,
            from_peer: u64,
            to_peer: u64,
        ) -> Result<(), String> {
            if Some(chunk_id) == self.fail_on || Some(to_peer) == self.down {
                return Err("simulated repair failure".into());
            }
            self.repairs
                .lock()
                .unwrap()
                .push((chunk_id, from_peer, to_peer));
            Ok(())
        }

        async fn repair_ec(
            &self,
            _tenant: OrgId,
            chunk_id: ChunkId,
            healthy_peers: &[(u64, u32)],
            missing: (u64, u32),
            strategy: crate::ec::EcStrategy,
            original_len: usize,
        ) -> Result<(), String> {
            if Some(chunk_id) == self.fail_on || Some(missing.0) == self.down {
                return Err("simulated ec repair failure".into());
            }
            self.ec_repairs.lock().unwrap().push((
                chunk_id,
                healthy_peers.to_vec(),
                missing,
                strategy,
                original_len,
            ));
            Ok(())
        }
    }

    #[tokio::test]
    async fn under_replication_scrub_repairs_missing_peers() {
        let policy = UnderReplicationPolicy {
            target_copies: 3,
            min_acks: 2,
        };
        let scrub = UnderReplicationScrub::new(policy);

        let healthy_chunk = cid(0x10);
        let one_missing = cid(0x20);
        let all_missing = cid(0x30);

        let oracle = FakeAvailability {
            responses: [
                (healthy_chunk, vec![true, true, true]),
                (one_missing, vec![true, true, false]),
                (all_missing, vec![false, false, false]),
            ]
            .into_iter()
            .collect(),
        };
        let repairer = FakeRepairer::default();

        let candidates = vec![
            ChunkPlacement {
                tenant: OrgId(uuid::Uuid::nil()),
                chunk_id: healthy_chunk,
                placement: vec![1, 2, 3],
            },
            ChunkPlacement {
                tenant: OrgId(uuid::Uuid::nil()),
                chunk_id: one_missing,
                placement: vec![1, 2, 3],
            },
            ChunkPlacement {
                tenant: OrgId(uuid::Uuid::nil()),
                chunk_id: all_missing,
                placement: vec![1, 2, 3],
            },
        ];

        let report = scrub.run(&candidates, &oracle, &repairer).await;
        assert_eq!(report.scanned, 3);
        assert_eq!(report.healthy, 1, "fully-replicated chunk left alone");
        assert_eq!(report.repaired, 1, "one-missing chunk got repaired");
        assert_eq!(report.lost, 1, "all-missing chunk reported as lost");
        assert_eq!(report.repair_errors, 0);

        let repairs = repairer.repairs.lock().unwrap();
        assert_eq!(repairs.len(), 1);
        let (cid_, from, to) = repairs[0];
        assert_eq!(cid_, one_missing);
        assert_eq!(from, 1, "first healthy peer drives the repair");
        assert_eq!(to, 3, "first missing peer is the destination");
    }

    /// Node 1 is down, node 3 lost its device: node 3 gets its copy again, and
    /// the pass says that a copy is still missing.
    #[tokio::test]
    async fn a_node_that_is_down_does_not_keep_another_from_its_copy() {
        let ec = crate::ec::EcStrategy::Ec { data: 4, parity: 2 };
        for (nodes, strategy) in [(3_u64, None), (6, Some(ec))] {
            let mut scrub = UnderReplicationScrub::new(UnderReplicationPolicy {
                target_copies: u8::try_from(nodes).unwrap(),
                min_acks: 2,
            });
            if let Some(ec) = strategy {
                scrub = scrub.with_strategy(ec);
            }
            let there = (1..=nodes).map(|n| n != 1 && n != 3).collect();
            let oracle = FakeAvailability {
                responses: [(cid(1), there)].into_iter().collect(),
            };
            let repairer = FakeRepairer {
                down: Some(1),
                ..Default::default()
            };
            let chunk = ChunkPlacementWithLen {
                tenant: OrgId(uuid::Uuid::nil()),
                chunk_id: cid(1),
                placement: (1..=nodes).collect(),
                original_len: 512,
            };
            let report = scrub.run_ec(&[chunk], &oracle, &repairer).await;
            let whole = repairer.repairs.lock().unwrap().clone();
            let fragments = repairer.ec_repairs.lock().unwrap().clone();
            let to = whole.iter().map(|r| r.2);
            let to: Vec<u64> = to.chain(fragments.iter().map(|r| r.2 .0)).collect();
            assert_eq!(to, [3], "{strategy:?}");
            assert_eq!((report.repaired, report.repair_errors), (1, 1));
        }
    }

    #[tokio::test]
    async fn under_replication_scrub_counts_critical_separately() {
        // critical = healthy < min_acks. The chunk is repaired, but
        // the report flags it for ops attention.
        let policy = UnderReplicationPolicy {
            target_copies: 3,
            min_acks: 2,
        };
        let scrub = UnderReplicationScrub::new(policy);

        let chunk = cid(0x77);
        let oracle = FakeAvailability {
            responses: [(chunk, vec![true, false, false])].into_iter().collect(),
        };
        let repairer = FakeRepairer::default();

        let report = scrub
            .run(
                &[ChunkPlacement {
                    tenant: OrgId(uuid::Uuid::nil()),
                    chunk_id: chunk,
                    placement: vec![1, 2, 3],
                }],
                &oracle,
                &repairer,
            )
            .await;
        assert_eq!(report.repaired, 1, "still repaired (1 source available)");
        assert_eq!(
            report.critical, 1,
            "but flagged as critical because healthy < min_acks"
        );
    }

    #[tokio::test]
    async fn under_replication_scrub_continues_past_repair_errors() {
        let policy = UnderReplicationPolicy {
            target_copies: 3,
            min_acks: 2,
        };
        let scrub = UnderReplicationScrub::new(policy);

        let bad = cid(0xBA);
        let good = cid(0x60);
        let oracle = FakeAvailability {
            responses: [
                (bad, vec![true, true, false]),
                (good, vec![true, true, false]),
            ]
            .into_iter()
            .collect(),
        };
        let repairer = FakeRepairer {
            fail_on: Some(bad),
            ..Default::default()
        };

        let report = scrub
            .run(
                &[
                    ChunkPlacement {
                        tenant: OrgId(uuid::Uuid::nil()),
                        chunk_id: bad,
                        placement: vec![1, 2, 3],
                    },
                    ChunkPlacement {
                        tenant: OrgId(uuid::Uuid::nil()),
                        chunk_id: good,
                        placement: vec![1, 2, 3],
                    },
                ],
                &oracle,
                &repairer,
            )
            .await;
        assert_eq!(report.repaired, 1, "good chunk repaired");
        assert_eq!(report.repair_errors, 1, "bad chunk's failure is counted");
    }

    /// Phase 16e step 3: when the scrub is configured with an EC
    /// strategy, missing-fragment repairs go through `repair_ec`
    /// (not `repair`), and the call carries the full set of healthy
    /// `(peer, fragment_index)` tuples — required so the EC repair
    /// can decode + re-encode the missing shard.
    #[tokio::test]
    async fn under_replication_scrub_uses_repair_ec_when_strategy_is_ec() {
        let strategy = crate::ec::EcStrategy::Ec { data: 4, parity: 2 };
        let policy = UnderReplicationPolicy {
            target_copies: 6,
            min_acks: 4,
        };
        let scrub = UnderReplicationScrub::new(policy).with_strategy(strategy);

        // Chunk with 6-peer placement, peer at index=3 missing.
        let chunk = cid(0xEC);
        let oracle = FakeAvailability {
            responses: [(chunk, vec![true, true, true, false, true, true])]
                .into_iter()
                .collect(),
        };
        let repairer = FakeRepairer::default();
        let placement = ChunkPlacementWithLen {
            tenant: OrgId(uuid::Uuid::nil()),
            chunk_id: chunk,
            placement: vec![1, 2, 3, 4, 5, 6],
            original_len: 512,
        };
        scrub
            .run_ec(std::slice::from_ref(&placement), &oracle, &repairer)
            .await;

        let plain_calls = repairer.repairs.lock().unwrap();
        let ec_calls = repairer.ec_repairs.lock().unwrap();
        assert!(
            plain_calls.is_empty(),
            "EC strategy must NOT use the simple repair path"
        );
        assert_eq!(ec_calls.len(), 1, "EC strategy must dispatch via repair_ec");
        let (cid_, healthy, missing, strat, len) = &ec_calls[0];
        assert_eq!(*cid_, chunk);
        assert_eq!(
            healthy,
            &vec![(1, 0), (2, 1), (3, 2), (5, 4), (6, 5)],
            "all 5 healthy (peer, index) pairs flow through to repair_ec"
        );
        assert_eq!(*missing, (4, 3), "missing peer + its fragment_index");
        assert_eq!(*strat, strategy);
        assert_eq!(*len, 512);
    }
}
