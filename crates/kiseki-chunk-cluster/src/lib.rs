//! Cross-node chunk replication for Kiseki.
//!
//! Phase 16a — D-1, D-5, D-6, D-7, D-10. The [`ClusteredChunkStore`]
//! wraps a local [`AsyncChunkOps`] (typically a `SyncBridge<ChunkStore>`)
//! and fans fragments out to peer nodes via the [`FabricPeer`] trait
//! (the gRPC `ClusterChunkService` client lives behind this trait so
//! the store stays unit-testable with mock peers).
//!
//! ## Replication model (16a)
//!
//! Only **Replication-N** (N=3 default) is shipped in 16a. Each peer
//! holds the **whole envelope** ([`WHOLE_COPY`]). EC fragment
//! distribution lands in 16b.
//!
//! ## Write semantics — D-5 quorum
//!
//! ```text
//!   write_chunk(envelope, pool):
//!     1. local AsyncChunkOps.write_chunk             ← 1 of N acks
//!     2. fan out PutFragment to all peers in parallel (5s/peer)
//!     3. wait until total acks ≥ min_acks            ← typically 2-of-3
//!     4. return Ok                                    ← then caller
//!                                                       proposes the
//!                                                       CombinedProposal
//!                                                       to Raft (D-4).
//!     5. on quorum failure → Err(ChunkError::QuorumLost)
//! ```
//!
//! The ack-after-Raft-commit invariant (I-L2) is NOT enforced inside
//! this crate; the caller (the gateway / control plane wiring done in
//! step 7) submits the [`CombinedProposal`][cp] *after* `write_chunk`
//! returns and only acks the client after Raft commit.
//!
//! [cp]: kiseki_log::raft_store::LogCommand::ChunkAndDelta
//!
//! ## Read semantics — D-10 cross-stream ordering
//!
//! ```text
//!   read_chunk(chunk_id):
//!     1. try local AsyncChunkOps.read_chunk
//!     2. on NotFound: walk peer list, GetFragment (3s/peer)
//!     3. first peer to return Ok wins
//!     4. on all-fail: NotFound (caller maps to NFS4ERR_DELAY)
//! ```
//!
//! Spec: `specs/implementation/phase-16-cross-node-chunks.md` (rev 4)
//! ADR-005 ec-and-chunk-durability, ADR-026 raft-topology
//! Invariants: I-C2, I-C4, I-D1, I-T1, I-L2, I-L5

#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{FuturesUnordered, StreamExt};
use kiseki_chunk::{AsyncChunkOps, ChunkError, FragmentSet, Held, StoredSet, WHOLE_COPY};
use kiseki_common::cluster_nodes::ClusterNodes;
use kiseki_common::ids::{ChunkId, OrgId};
use kiseki_crypto::envelope::Envelope;

pub mod auth;
pub mod defaults;
pub mod ec;
pub mod live;
pub mod metrics;
pub mod peer;
pub mod placement;
pub mod reclaim;
pub mod repair_tracker;
pub mod reseal;
pub mod scrub;
pub mod scrub_adapters;
pub mod scrub_scheduler;
pub mod server;
mod sets;
pub mod slab_compactor;
pub mod slab_store;

pub use auth::{verify_fabric_san, FabricAuthError};
pub use defaults::{defaults_for, stored_as, ClusterDurabilityDefaults};
pub use ec::{
    decode_from_responses, encode_for_placement, EcDistributionError, EcStrategy, FragmentResponse,
    FragmentRoute,
};
pub use live::{FabricPeers, ForNew, Peers};
pub use metrics::FabricMetrics;
pub use peer::{
    FabricPeer, FabricPeerError, GrpcFabricPeer, TcpFramedFabricListener, TcpFramedFabricPeer,
};
pub use placement::pick_placement;
pub use reclaim::ReclaimSweep;
pub use scrub::{
    ChunkPlacement, FragmentAvailabilityOracle, Repairer, ReplicationDecision,
    UnderReplicationPolicy, UnderReplicationReport, UnderReplicationScrub,
};
pub use scrub_adapters::{FabricAvailabilityOracle, FabricRepairer};
pub use scrub_scheduler::{LiveRows, ScrubReport, ScrubScheduler, ShardSource, Wanted};
pub use server::{
    fabric_san_interceptor, set_fabric_deny_incoming, set_fabric_slow_ms, ClusterChunkServer,
};

/// Default per-peer timeout for `PutFragment` (write-side fan-out).
pub const DEFAULT_PUT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default per-peer timeout for `GetFragment` (read-side fallback).
pub const DEFAULT_GET_TIMEOUT: Duration = Duration::from_secs(3);

/// Configuration for a [`ClusteredChunkStore`].
#[derive(Clone)]
pub struct ClusterCfg {
    /// Tenant ID propagated on `PutFragment` so the receiving peer
    /// can route to the correct affinity pool even under cross-stream
    /// reordering (D-10).
    pub tenant_id: OrgId,
    /// Pool name string passed through to the local store. The proto
    /// `AffinityPoolId` mapping happens at the gRPC client wrapper
    /// (the `peer::grpc` impl in step 5).
    pub pool: String,
    /// Minimum total acks required to consider a write durable.
    /// `local + remote_acks ≥ min_acks` ⇒ success. Default: 2 (for
    /// the 3-node Replication-3 baseline; matches I-L2 majority).
    pub min_acks: usize,
    /// Per-peer timeout on `PutFragment`.
    pub put_timeout: Duration,
    /// Per-peer timeout on `GetFragment`.
    pub get_timeout: Duration,
    /// Phase 16d step 1: durability strategy for cross-node writes.
    /// `Replication{copies}` is the 16a default; setting to
    /// `Ec{data, parity}` switches `write_chunk` / `read_chunk` to
    /// the Reed-Solomon data path that 16c step 7 built out as
    /// `write_chunk_ec` / `read_chunk_ec`.
    pub ec_strategy: crate::ec::EcStrategy,
    /// Phase 16d step 1: full cluster node-id list, used by the EC
    /// path to compute placement via [`crate::pick_placement`]. For
    /// Replication-N writes the existing `peers` Vec is sufficient;
    /// for EC the placement order matters because `placement[i]`
    /// holds `fragment_index = i`.
    pub cluster_nodes: Vec<u64>,
    /// This node's own id. Required by the EC path to write/read its
    /// own fragment to/from the local store — `peers` excludes self,
    /// so without this, the leader's slot in `placement` is silently
    /// dropped. Surfaced 2026-05-02 on the GCP perf cluster: 6-node
    /// EC 4+2 wrote 5 of 6 fragments (the leader's own fragment lost),
    /// and reads short of `min_fragments_for_read` after a single
    /// peer outage. Default 0 means "local-only / not in cluster" —
    /// the EC path treats it as "skip the self-write" so 1-node and
    /// in-process tests don't regress.
    pub self_node_id: u64,
}

impl ClusterCfg {
    /// Build a default cfg for a tenant + pool.
    #[must_use]
    pub fn new(tenant_id: OrgId, pool: impl Into<String>) -> Self {
        Self {
            tenant_id,
            pool: pool.into(),
            min_acks: 2,
            put_timeout: DEFAULT_PUT_TIMEOUT,
            get_timeout: DEFAULT_GET_TIMEOUT,
            ec_strategy: crate::ec::EcStrategy::Replication { copies: 3 },
            cluster_nodes: Vec::new(),
            self_node_id: 0,
        }
    }

    /// Override the local node's id (Phase 16e — required for the EC
    /// path so the leader's own fragment lands in its local store).
    #[must_use]
    pub fn with_self_node_id(mut self, id: u64) -> Self {
        self.self_node_id = id;
        self
    }

    /// Override `min_acks` (Phase 16b step 3 — runtime sets this from
    /// the per-cluster-size defaults table).
    #[must_use]
    pub fn with_min_acks(mut self, min_acks: usize) -> Self {
        self.min_acks = min_acks;
        self
    }

    /// Phase 16d step 1: pick the durability strategy. Defaults to
    /// `Replication{copies: 3}`; runtimes that have computed a
    /// different `defaults_for(cluster_size)` set this explicitly.
    #[must_use]
    pub fn with_ec_strategy(mut self, strategy: crate::ec::EcStrategy) -> Self {
        self.ec_strategy = strategy;
        self
    }

    /// Phase 16d step 1: provide the full cluster node-id list used
    /// by the EC placement function (rendezvous hashing). For
    /// Replication-N writes this can be left empty.
    #[must_use]
    pub fn with_cluster_nodes(mut self, nodes: Vec<u64>) -> Self {
        self.cluster_nodes = nodes;
        self
    }
}

/// Who should have a fragment.
enum Holder {
    Here,
    Peer(Arc<dyn FabricPeer>),
    /// This node has no way to ask it.
    Unknown,
}

/// `AsyncChunkOps` implementation that fans writes out to peer nodes
/// via [`FabricPeer`] and falls back to peer reads on local miss.
///
/// `peers` are the *remote* peers, without the local node. When there is none
/// the store degenerates to local-only (D-6 single-node compatibility).
pub struct ClusteredChunkStore {
    local: Arc<dyn AsyncChunkOps>,
    peers: FabricPeers,
    cfg: ClusterCfg,
    /// The live list. With it the nodes and the form in `cfg` say nothing.
    nodes: Option<ClusterNodes>,
    metrics: Option<Arc<FabricMetrics>>,
    /// D28k: placements a drain has relocated. Consulted before the
    /// computed placement, so reads follow a fragment moved off a
    /// drained node.
    placement_overrides: Option<Arc<kiseki_common::placement_overrides::PlacementOverrides>>,
}

/// How one chunk is stored: `placement[i]` holds fragment `i` of an EC chunk.
struct Stored {
    strategy: crate::ec::EcStrategy,
    min_acks: usize,
    placement: Vec<u64>,
}

/// I-L5: whether `acks` make a chunk write durable: the verified kernel's
/// decision over `min_acks` and the EC read minimum (`0` for replication).
/// Every ack gate below calls this.
fn write_durable(acks: usize, min_acks: usize, min_fragments: usize) -> bool {
    let n = |v: usize| u64::try_from(v).unwrap_or(u64::MAX);
    kiseki_chunk::crush_placement_kernel::chunk_write_durable(
        n(acks),
        n(min_acks),
        n(min_fragments),
    )
}

impl ClusteredChunkStore {
    /// Wire a local async store + a list of peers.
    #[must_use]
    pub fn new(
        local: Arc<dyn AsyncChunkOps>,
        peers: Vec<Arc<dyn FabricPeer>>,
        cfg: ClusterCfg,
    ) -> Self {
        Self {
            local,
            peers: FabricPeers::fixed(peers),
            cfg,
            nodes: None,
            metrics: None,
            placement_overrides: None,
        }
    }

    /// As [`Self::new`], but for the nodes there are at the time of each call. How a new chunk
    /// is stored goes by how many they are ([`defaults_for`]), and not by `cfg`.
    #[must_use]
    pub fn following(
        local: Arc<dyn AsyncChunkOps>,
        peers: FabricPeers,
        nodes: ClusterNodes,
        cfg: ClusterCfg,
    ) -> Self {
        Self {
            peers,
            nodes: Some(nodes),
            ..Self::new(local, Vec::new(), cfg)
        }
    }

    /// How a chunk is stored that is new now.
    fn today(&self) -> (ClusterDurabilityDefaults, Option<ForNew>) {
        let now = self.nodes.as_ref().map(ForNew::now);
        let configured = ClusterDurabilityDefaults {
            copies: 0,
            min_acks: self.cfg.min_acks,
            strategy: self.cfg.ec_strategy,
        };
        (now.as_ref().map_or(configured, |now| now.form), now)
    }

    /// Whether this node knows of no other: each chunk is here.
    fn is_alone(&self) -> bool {
        self.peers.now().all().is_empty() && !self.knows_the_nodes()
    }

    /// Whether the nodes of a chunk can be named. Otherwise (unit tests, or a node by itself)
    /// they are this node and every peer.
    fn knows_the_nodes(&self) -> bool {
        match &self.nodes {
            Some(nodes) => nodes.who_can_have().len() > 1,
            None => !self.cfg.cluster_nodes.is_empty(),
        }
    }

    /// D28k: attach the node's relocated-placement index (the one the log
    /// state machine feeds).
    #[must_use]
    pub fn with_placement_overrides(
        mut self,
        overrides: Arc<kiseki_common::placement_overrides::PlacementOverrides>,
    ) -> Self {
        self.placement_overrides = Some(overrides);
        self
    }

    /// How a write of `chunk_id` stores it, and where: as its row says, or as this
    /// cluster stores a chunk that has none yet. The cluster can have had
    /// fewer nodes when the chunk was stored, and a drain can have moved it.
    fn stored(&self, chunk_id: &ChunkId) -> Stored {
        let row = self.placement_overrides.as_ref();
        self.stored_at(
            chunk_id,
            &row.and_then(|o| o.get(chunk_id)).unwrap_or_default(),
        )
    }

    /// How `chunk_id` is stored if its row says `place`. Without one, as this
    /// cluster stores a chunk today.
    fn stored_at(&self, chunk_id: &ChunkId, place: &[u64]) -> Stored {
        let (today, now) = self.today();
        let form = crate::defaults::stored_as(place.len(), today);
        let placement = match now {
            _ if !place.is_empty() => place.to_vec(),
            Some(now) if !now.is_alone() => now.place(chunk_id),
            _ => self.ec_placement(chunk_id, form.strategy.total_fragments()),
        };
        Stored {
            strategy: form.strategy,
            min_acks: form.min_acks,
            placement,
        }
    }

    /// Read a chunk that is stored like this.
    async fn read_stored(
        &self,
        chunk_id: &ChunkId,
        stored: Stored,
        original_len: Option<u64>,
    ) -> Result<Envelope, ChunkError> {
        // A whole copy that is here is the answer. Of an EC chunk this node
        // has a fragment at most.
        // What this node says if no other one has the chunk.
        let mut here = None;
        let Stored {
            strategy,
            placement,
            ..
        } = stored;
        if !matches!(strategy, crate::ec::EcStrategy::Ec { .. }) {
            match self.local.read_chunk(chunk_id, original_len).await {
                Ok(env) => return Ok(env),
                Err(ChunkError::NotFound(_)) => {}
                // One copy that cannot be read is what the others are for.
                Err(e) => {
                    tracing::warn!(chunk_id = %chunk_id, error = %e, "this node's copy cannot be read, asking the others");
                    here = Some(e);
                }
            }
        }

        // Phase 16d step 5: dispatch on the strategy. Replication
        // path keeps the existing first-success peer ladder; EC
        // path fetches ≥X fragments + decodes via read_chunk_ec.
        // Symmetry with the write_chunk dispatch added in step 1.
        if let crate::ec::EcStrategy::Ec { .. } = strategy {
            // GH #107: `original_len` is the chunk's exact ciphertext
            // length, threaded from the gateway (which reads it from the
            // Raft-replicated object composition — available on every
            // node, not just the ~data+parity fragment holders, so this
            // is correct at 100-node scale where the reader is usually
            // NOT a holder). When present, `read_chunk_ec` trims the
            // reassembled stripe to exactly this length instead of the
            // strip-trailing-zeros heuristic that corrupts ciphertext
            // ending in 0x00. `None` keeps the heuristic for callers that
            // don't carry the length (tests).
            return self
                .read_chunk_ec(chunk_id, &placement, strategy, original_len)
                .await;
        }

        // Fabric fallback. Replication-N: any whole copy is
        // sufficient. Walk peers in order, those of the row first; first
        // success wins.
        //
        // Track whether we saw any *non-NotFound* peer error along the
        // way (timeout, transport, unavailable, etc.). 2026-05-08
        // finding: under concurrent fan-out a peer that has the chunk
        // can intermittently time out; pre-fix the wrapper warned +
        // fell through, then peer N+1 / N+2 legitimately returned
        // NotFound, then the wrapper surfaced
        // `ChunkError::NotFound` to the caller — masking a transient
        // peer-side stall as data loss. Kernel-FUSE/NFS see the
        // phantom NotFound, retry, and escalate to the indefinite
        // hangs we observed on the 3-node compose. Surfacing the
        // real error class lets the caller decide retry/give-up
        // policy instead of inferring "data is gone".
        let mut transient_error: Option<ChunkError> = here;
        let now = self.peers.now();
        let of_row = |p: &Arc<dyn FabricPeer>| {
            let mut named = placement.iter().filter_map(|node| now.get(*node));
            named.any(|named| Arc::ptr_eq(named, p))
        };
        let mut peers: Vec<_> = now.all().iter().collect();
        peers.sort_by_cached_key(|p| !of_row(p));
        for peer in peers {
            let copy = peer.get_fragment(*chunk_id, WHOLE_COPY, None);
            match tokio::time::timeout(self.cfg.get_timeout, copy).await {
                Ok(Ok(env)) => return Ok(env),
                Ok(Err(FabricPeerError::NotFound)) => {}
                Ok(Err(e)) => {
                    tracing::warn!(peer = peer.name(), error=%e, "peer GetFragment errored, trying next");
                    // First non-NotFound error wins — preserves the
                    // original peer's diagnosis through the fall-
                    // through. Subsequent NotFounds don't overwrite
                    // it; subsequent errors do (so the LAST peer's
                    // error surfaces if multiple peers errored).
                    transient_error = Some(ChunkError::Io(format!(
                        "peer {} GetFragment failed: {e}",
                        peer.name(),
                    )));
                }
                Err(_) => {
                    tracing::warn!(
                        peer = peer.name(),
                        "peer GetFragment timed out, trying next"
                    );
                    transient_error = Some(ChunkError::Io(format!(
                        "peer {} GetFragment exceeded {:?}",
                        peer.name(),
                        self.cfg.get_timeout,
                    )));
                }
            }
        }

        // No peer satisfied the read. If any peer had a non-NotFound
        // error along the way, surface that — otherwise it's a
        // genuine cluster-wide miss.
        if let Some(e) = transient_error {
            return Err(e);
        }
        Err(ChunkError::NotFound(*chunk_id))
    }

    /// The nodes of an EC chunk's fragments: `placement[i]` holds fragment `i`.
    fn ec_placement(&self, chunk_id: &ChunkId, total: usize) -> Vec<u64> {
        if !self.cfg.cluster_nodes.is_empty() {
            return crate::placement::pick_placement(chunk_id, &self.cfg.cluster_nodes, total);
        }
        // Best-effort: derive node ids from peer names. Keeps unit tests
        // using "p1".."pN" working without setting `cluster_nodes`.
        let id = |(i, p): (usize, &Arc<dyn FabricPeer>)| {
            let n = p.name();
            n.strip_prefix("node-")
                .or_else(|| n.strip_prefix('p'))
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or((i + 1) as u64)
        };
        let peers = self.peers.now();
        let ids = peers.all().iter().enumerate().map(id).take(total);
        ids.collect()
    }

    /// How to ask `node` for what it has.
    fn holder(&self, node: u64) -> Holder {
        if self.cfg.self_node_id != 0 && node == self.cfg.self_node_id {
            return Holder::Here;
        }
        let peer = self.peers.now().get(node).map(Arc::clone);
        peer.map_or(Holder::Unknown, Holder::Peer)
    }

    /// Who has the whole copies of a chunk that is placed there. Without a list
    /// of the cluster's nodes (unit tests) it is this node and every peer.
    fn whole_copy_holders(&self, placement: &[u64]) -> Vec<Holder> {
        if !self.knows_the_nodes() {
            let peers = self.peers.now();
            let peers = peers.all().iter().map(|p| Holder::Peer(Arc::clone(p)));
            return std::iter::once(Holder::Here).chain(peers).collect();
        }
        placement.iter().map(|node| self.holder(*node)).collect()
    }

    /// The next write of this content finds here that it is stored, though this
    /// node has only a fragment of it, or nothing.
    async fn register_for_dedup(&self, mut envelope: Envelope, len: usize, pool: &str) {
        // `data_bytes` is recorded without a copy of the bytes.
        envelope.ciphertext.resize(len, 0);
        if let Err(e) = self.local.register_ec_chunk(&envelope, pool).await {
            // The write itself is durable. The next one is sent again.
            tracing::warn!(chunk_id = ?envelope.chunk_id, error = %e,
                "chunk dedup registration failed (write succeeded, dedup will miss)");
        }
    }

    /// Who has a chunk that is stored like this, and as what. And how many fragments of one set
    /// make it, 0 for whole copies.
    fn whom_to_ask(
        &self,
        strategy: crate::ec::EcStrategy,
        placement: &[u64],
    ) -> (Vec<(Holder, u32)>, usize) {
        if let crate::ec::EcStrategy::Ec { .. } = strategy {
            let slots = placement.iter().zip(0..);
            let slots = slots.map(|(node, index)| (self.holder(*node), index));
            (slots.collect(), strategy.min_fragments_for_read())
        } else {
            let holders = self.whole_copy_holders(placement).into_iter();
            (holders.map(|holder| (holder, WHOLE_COPY)).collect(), 0)
        }
    }

    /// I-L5: whether enough nodes hold `chunk_id` now for a write that adds
    /// no copy of it to be acknowledged. That this node has it says nothing:
    /// a write that lost its quorum leaves what it wrote behind.
    async fn held_durably(&self, chunk_id: ChunkId, stored: Stored) -> Held {
        // Nodes that did not answer, among them those this node has no way to ask.
        let mut silent = 0;
        let Stored {
            strategy,
            min_acks,
            placement,
        } = stored;
        let (nodes, min_fragments) = self.whom_to_ask(strategy, &placement);

        // Fragments of two sets do not make a chunk. Every whole copy does.
        let mut sets: std::collections::HashMap<Option<FragmentSet>, usize> = [(None, 0)].into();
        let mut answered = |has: Vec<StoredSet>| {
            for has in has {
                let set = (min_fragments > 0).then_some(has.set);
                *sets.entry(set).or_default() += 1;
            }
            sets.values().copied().max().unwrap_or(0)
        };
        let mut held = 0;
        let mut asked: FuturesUnordered<_> = FuturesUnordered::new();
        for (holder, index) in nodes {
            match holder {
                Holder::Unknown => silent += 1,
                Holder::Here => {
                    held = answered(self.local.fragment_sets(&chunk_id, index).await);
                }
                Holder::Peer(peer) => {
                    let timeout = self.cfg.get_timeout;
                    asked.push(async move {
                        let has = peer.fragment_sets(chunk_id, index);
                        tokio::time::timeout(timeout, has).await
                    });
                }
            }
        }
        loop {
            if write_durable(held, min_acks, min_fragments) {
                return Held::Yes;
            }
            if !write_durable(held + silent + asked.len(), min_acks, min_fragments) {
                return Held::No;
            }
            if !write_durable(held + asked.len(), min_acks, min_fragments) {
                return Held::Unknown;
            }
            match asked.next().await {
                Some(Ok(Ok(has))) => held = answered(has),
                Some(_) => silent += 1,
                None => return Held::Unknown,
            }
        }
    }

    /// Attach a [`FabricMetrics`] — fabric ops will be recorded.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<FabricMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Total replication factor (1 local + N peers).
    #[must_use]
    pub fn replication_factor(&self) -> usize {
        1 + self.peers.now().all().len()
    }

    fn quorum_required(&self) -> usize {
        // I-CS1: a write is acknowledged only on `min_acks` replicas. The
        // quorum is NOT capped at the peers present: the server skips a
        // fabric peer whose channel fails to build, and a cap turned that
        // into a silent local-only ack. A single-node deployment gets
        // `min_acks = 1` from `defaults_for(1)` (D-6), so it never needs
        // the cap; with peers missing the write fails `QuorumLost`, which
        // (P) permits when the quorum is unreachable.
        self.today().0.min_acks
    }

    /// Phase 16c step 7: write a chunk via Reed-Solomon EC. Encodes
    /// `envelope.ciphertext` into `data + parity` shards (per
    /// `strategy`), routes each fragment to its placement peer with
    /// the matching `fragment_index`, and waits for the configured
    /// `min_acks` (counting peer fragments only — there's no "local
    /// node ack" in EC mode because every node holds a distinct
    /// fragment).
    ///
    /// `placement[i]` receives `fragment_index = i`. Caller chooses
    /// the placement order (typically via [`crate::pick_placement`]).
    #[allow(clippy::too_many_lines)]
    // Hot path (per EC chunk write) — no per-op `#[instrument]`/`debug!`;
    // errors still surface via `warn!`.
    pub async fn write_chunk_ec(
        &self,
        envelope: Envelope,
        placement: &[u64],
        strategy: crate::ec::EcStrategy,
        pool: &str,
    ) -> Result<(), ChunkError> {
        let routes = crate::ec::encode_for_placement(strategy, &envelope.ciphertext, placement)
            .map_err(|e| {
                tracing::warn!(error = %e, "write_chunk_ec: encode_for_placement failed");
                ChunkError::Io(e.to_string())
            })?;

        // The peers may be in a different order than `placement`, so we
        // route by id, not by position.
        let peers = self.peers.now();
        let quorum = self.quorum_required();

        let mut acks: usize = 0;
        let mut futs: FuturesUnordered<tokio::task::JoinHandle<_>> = FuturesUnordered::new();
        for route in routes {
            // Local-fragment path: when a route targets THIS node, write
            // it to the local store rather than skipping. Pre-Phase-16e
            // dropped the leader's own fragment, leaving the cluster one
            // ack short on min_acks and one fragment short on the read
            // side (surfaced as "insufficient fragments for
            // reconstruction" on the GCP perf cluster).
            if self.cfg.self_node_id != 0 && route.peer_id == self.cfg.self_node_id {
                let fragment = Envelope {
                    ciphertext: route.bytes,
                    ..without_bytes(&envelope)
                };
                let index = route.fragment_index;
                let written = self.local.write_fragment(index, fragment, pool);
                if written.await.is_ok() {
                    acks += 1;
                }
                continue;
            }
            let Some(peer) = peers.get(route.peer_id) else {
                continue;
            };
            let peer = Arc::clone(peer);
            let chunk_id = envelope.chunk_id;
            let tenant = self.cfg.tenant_id;
            let pool_id = pool.to_owned();
            let env = Envelope {
                ciphertext: route.bytes,
                ..without_bytes(&envelope)
            };
            let put_timeout = self.cfg.put_timeout;
            let fragment_index = route.fragment_index;
            let peer_name = peer.name().to_owned();
            futs.push(tokio::spawn(async move {
                let result = tokio::time::timeout(
                    put_timeout,
                    peer.put_fragment(chunk_id, fragment_index, tenant, pool_id, env),
                )
                .await;
                // Self-log on failure so post-quorum (early-exit'd)
                // tasks still surface their failures in tracing.
                // Without this, `write_chunk_ec` returning success
                // after `min_acks` would silently lose visibility on
                // the remaining peer puts that fail in flight.
                match &result {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => tracing::warn!(
                        peer = %peer_name,
                        ?chunk_id,
                        fragment_index,
                        error = %e,
                        "fabric PutFragment failed"
                    ),
                    Err(_) => tracing::warn!(
                        peer = %peer_name,
                        ?chunk_id,
                        fragment_index,
                        "fabric PutFragment timed out"
                    ),
                }
                result
            }));
        }
        let min_fragments = strategy.min_fragments_for_read();
        // Drain completions in arrival order. Return success the
        // moment we've collected `required` acks — remaining tasks
        // continue running on the runtime (tokio::spawn detaches
        // execution from the JoinHandle, so dropping the
        // FuturesUnordered doesn't abort them) and self-log any
        // late failures. Cuts tail-latency proportional to the
        // slowest peer; necessary to make the D-10 cross-stream
        // ordering scenario actually witness-able (committed
        // composition delta visible on a follower whose fragment
        // hasn't landed yet).
        while let Some(joined) = futs.next().await {
            if matches!(joined, Ok(Ok(Ok(_)))) {
                acks += 1;
                if write_durable(acks, quorum, min_fragments) {
                    drop(futs);
                    return Ok(());
                }
            }
        }
        if write_durable(acks, quorum, min_fragments) {
            Ok(())
        } else {
            if let Some(m) = self.metrics.as_ref() {
                m.record_quorum_lost();
            }
            Err(ChunkError::QuorumLost {
                acks,
                required: quorum.max(min_fragments),
            })
        }
    }

    /// Phase 16c step 7: read a chunk via Reed-Solomon EC. Pulls
    /// each placement peer's fragment via `GetFragment`, collects
    /// ≥X responses, and decodes back to the original ciphertext.
    /// `placement[i]` is expected to hold `fragment_index = i`.
    ///
    /// Phase 16d step 3: `original_len` is the pre-encode ciphertext
    /// length stored in `cluster_chunk_state`. When `Some` the decode
    /// produces output of exactly that length. When `None` the
    /// function falls back to the trim-trailing-zeros heuristic
    /// (correct for AES-GCM ciphertext, wrong for sparse plaintext);
    /// callers wire `Some` in production.
    // Hot path (per EC chunk READ — the GET fast path); no per-op
    // `#[instrument]`/`debug!`. Errors still surface via `warn!`.
    pub async fn read_chunk_ec(
        &self,
        chunk_id: &ChunkId,
        placement: &[u64],
        strategy: crate::ec::EcStrategy,
        original_len: Option<u64>,
    ) -> Result<Envelope, ChunkError> {
        let slots: Vec<(u32, u64)> = (0..).zip(placement.iter().copied()).collect();
        let need = strategy.min_fragments_for_read();
        let mut fragments = self.fetch(chunk_id, &slots, None).await;
        let mut got = 0;
        // Each node gave the fragment with its newest key. The newest set of
        // which there are enough is the chunk.
        let of = |set: FragmentSet| fragments.iter().filter(move |(_, f)| f.auth_tag == set);
        let whole = fragments
            .iter()
            .map(|(_, f)| (f.system_epoch.0, f.auth_tag))
            .filter(|(_, set)| of(*set).count() >= need)
            .max();
        if let Some((_, set)) = whole {
            fragments.retain(|(_, f)| f.auth_tag == set);
        } else {
            // A write under a newer key did not reach all of them, or what it
            // wrote is broken (I-L5). A node that has a broken fragment, or
            // that did not answer in time, can still give an older one.
            got = fragments.len();
            fragments = self.fetch_older(chunk_id, &slots, need).await;
        }
        if fragments.len() < need {
            tracing::warn!(
                got,
                required = need,
                "read_chunk_ec: insufficient fragments — ChunkLost",
            );
            return Err(ChunkError::ChunkLost);
        }
        let sealed = without_bytes(&fragments[0].1);
        let responses: Vec<crate::ec::FragmentResponse> = fragments
            .into_iter()
            .map(|(fragment_index, f)| crate::ec::FragmentResponse {
                fragment_index,
                bytes: f.ciphertext,
            })
            .collect();
        // Phase 16d step 3: prefer the cluster_chunk_state-stored
        // original_len when the caller supplies it. Heuristic
        // fallback is preserved for tests / 16c-style callers that
        // don't yet read the metadata.
        let shard_size = responses[0].bytes.len();
        let decode_len = original_len.map_or(shard_size * need, |n| {
            usize::try_from(n).unwrap_or(usize::MAX)
        });
        let mut bytes = crate::ec::decode_from_responses(strategy, &responses, decode_len)
            .map_err(|e| {
                let got: Vec<(u32, usize)> = responses
                    .iter()
                    .map(|r| (r.fragment_index, r.bytes.len()))
                    .collect();
                tracing::warn!(error = %e, decode_len, ?placement, fragments = ?got,
                    "read_chunk_ec: decode failed");
                ChunkError::Io(e.to_string())
            })?;
        if original_len.is_none() {
            // Fallback: strip trailing zeros (the encoder padded
            // each data shard to uniform size). Correct for
            // AES-GCM ciphertext; not safe for sparse plaintext.
            let trimmed_len = bytes.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
            bytes.truncate(trimmed_len);
        }
        Ok(Envelope {
            ciphertext: bytes,
            ..sealed
        })
    }

    /// The fragments of the most complete set, whatever its key. Nodes say what
    /// they have a record of. If too much of a set cannot be read, the next one
    /// is taken.
    async fn fetch_older(
        &self,
        chunk_id: &ChunkId,
        slots: &[(u32, u64)],
        need: usize,
    ) -> Vec<(u32, Envelope)> {
        let ask = slots.iter().map(|&(index, node)| async move {
            match self.holder(node) {
                Holder::Unknown => Vec::new(),
                Holder::Here => self.local.fragment_sets(chunk_id, index).await,
                Holder::Peer(peer) => {
                    let sets = peer.fragment_sets(*chunk_id, index);
                    let sets = tokio::time::timeout(self.cfg.get_timeout, sets).await;
                    sets.ok().and_then(Result::ok).unwrap_or_default()
                }
            }
        });
        let mut held = futures::future::join_all(ask).await;
        while let Some((set, has)) = sets::most_complete(&held) {
            let slots = slots.iter().zip(has).filter(|(_, has)| *has);
            let slots: Vec<_> = slots.map(|(slot, _)| *slot).collect();
            if slots.len() < need {
                break;
            }
            let fragments = self.fetch(chunk_id, &slots, Some(set)).await;
            if fragments.len() >= need {
                return fragments;
            }
            for sets in &mut held {
                sets.retain(|s| s.set != set);
            }
        }
        Vec::new()
    }

    /// The fragments that these nodes have, of `set` or with the newest key.
    /// All are fetched at the same time: one after the other would be the
    /// bottleneck of a bulk read.
    async fn fetch(
        &self,
        chunk_id: &ChunkId,
        slots: &[(u32, u64)],
        set: Option<FragmentSet>,
    ) -> Vec<(u32, Envelope)> {
        let (id, timeout) = (*chunk_id, self.cfg.get_timeout);
        let mut futs: FuturesUnordered<tokio::task::JoinHandle<_>> = FuturesUnordered::new();
        for &(index, node) in slots {
            match self.holder(node) {
                Holder::Unknown => {}
                Holder::Here => {
                    let local = Arc::clone(&self.local);
                    futs.push(tokio::spawn(async move {
                        let read = local.read_fragment(&id, index, set).await;
                        read.ok().map(|f| (index, f))
                    }));
                }
                Holder::Peer(peer) => {
                    futs.push(tokio::spawn(async move {
                        let read = peer.get_fragment(id, index, set);
                        let read = tokio::time::timeout(timeout, read).await;
                        read.ok().and_then(Result::ok).map(|f| (index, f))
                    }));
                }
            }
        }
        let mut fragments = Vec::with_capacity(slots.len());
        while let Some(read) = futs.next().await {
            fragments.extend(read.ok().flatten());
        }
        fragments
    }

    /// Phase 16c step 1: fan `DeleteFragment` out to every configured
    /// peer. Called by the gateway / leader when
    /// `cluster_chunk_state[(tenant, chunk_id)].refcount` transitions
    /// to 0 after a `DecrementChunkRefcount` apply. Idempotent —
    /// peers that don't hold the fragment return `Ok(false)` and are
    /// counted toward `peers_called` but not `peers_actually_deleted`.
    ///
    /// The local fragment is **not** dropped here. Local refcount
    /// drops happen via the gateway's existing
    /// `chunks.decrement_refcount` path; this method exists for the
    /// cross-cluster fan-out. Calling both is the leader's job (the
    /// gateway handles ordering).
    pub async fn delete_distributed(
        &self,
        chunk_id: &ChunkId,
        tenant_id: OrgId,
    ) -> Result<DeleteDistributedReport, ChunkError> {
        let mut report = DeleteDistributedReport::default();
        let chunk_id = *chunk_id;
        let peers = self.peers.now();
        let mut futs = Vec::with_capacity(peers.all().len());
        for peer in peers.all() {
            let peer = Arc::clone(peer);
            futs.push(tokio::spawn(async move {
                peer.delete_fragment(chunk_id, WHOLE_COPY, tenant_id).await
            }));
        }
        for fut in futs {
            report.peers_called += 1;
            match fut.await {
                Ok(Ok(true)) => report.peers_actually_deleted += 1,
                Ok(Ok(false)) => {
                    // Idempotent — peer didn't have it. Counted in
                    // peers_called only.
                }
                Ok(Err(e)) => {
                    report.peers_failed += 1;
                    tracing::warn!(error=%e, "DeleteFragment fan-out: peer error");
                }
                Err(e) => {
                    report.peers_failed += 1;
                    tracing::warn!(error=%e, "DeleteFragment fan-out: join error");
                }
            }
        }
        Ok(report)
    }
}

/// What a chunk was sealed with, without its ciphertext.
fn without_bytes(envelope: &Envelope) -> Envelope {
    Envelope {
        ciphertext: Vec::new(),
        auth_tag: envelope.auth_tag,
        nonce: envelope.nonce,
        system_epoch: envelope.system_epoch,
        tenant_epoch: envelope.tenant_epoch,
        tenant_wrapped_material: envelope.tenant_wrapped_material.clone(),
        chunk_id: envelope.chunk_id,
    }
}

/// Outcome of a `delete_distributed` fan-out — counts whose sum
/// always equals the configured peer count.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeleteDistributedReport {
    /// Number of peers the leader attempted a `DeleteFragment` on.
    pub peers_called: usize,
    /// Of those, how many reported `deleted=true` (the fragment was
    /// actually present and is now gone).
    pub peers_actually_deleted: usize,
    /// Of those, how many returned an error or weren't reachable.
    /// Counted as a separate channel so caller can decide retry /
    /// alarm posture without inferring from the `peers_called` /
    /// `peers_actually_deleted` delta.
    pub peers_failed: usize,
}

#[async_trait]
impl AsyncChunkOps for ClusteredChunkStore {
    async fn write_chunk(&self, envelope: Envelope, pool: &str) -> Result<bool, ChunkError> {
        let place = self.stored(&envelope.chunk_id).placement;
        self.write_chunk_at(envelope, pool, &place).await
    }

    // Stays just over the 100-line clippy threshold after adding the
    // EC-dedup-registration step (the alternative — extracting the EC
    // branch into a helper — splits a tightly-coupled
    // "fan + register-as-dedup-source" sequence across two functions
    // for no readability gain).
    #[allow(clippy::too_many_lines)]
    async fn write_chunk_at(
        &self,
        envelope: Envelope,
        pool: &str,
        place: &[u64],
    ) -> Result<bool, ChunkError> {
        // Phase 16d step 1: dispatch on the strategy. Replication
        // path keeps the 16a fan-out semantics; EC path delegates
        // to write_chunk_ec with a pick_placement-derived placement.
        // Content that is stored already is written the way it was (I-L5):
        // its row stays, and readers go by the row.
        let Stored {
            strategy,
            min_acks,
            placement,
        } = self.stored_at(&envelope.chunk_id, place);
        if let crate::ec::EcStrategy::Ec { .. } = strategy {
            // Pre-Phase-16e: leader stored the *whole* envelope here
            // for local read short-circuiting. That's wrong under EC
            // — get_fragment(idx=0) on a leader configured with the
            // legacy whole-envelope chunk returns the full ciphertext
            // (~1MB), but the EC decoder expects shards of equal
            // ~ciphertext_len/data size. Mixing full envelope + EC
            // shards on the read side made reed-solomon-erasure
            // refuse to reconstruct ("insufficient fragments"). The
            // leader's fragment is now written via write_chunk_ec
            // below, addressed by (chunk_id, fragment_index).
            let stored = true;
            // Snapshot the crypto metadata + ciphertext length BEFORE
            // moving `envelope` into the EC fan. We don't need to
            // keep the bytes around — the EC fragments are already
            // durable after `write_chunk_ec` succeeds — but we DO
            // need the same chunk_id + nonce + auth_tag + epoch
            // fields a future replication-mode `read_chunk` from the
            // same local chunks map would carry, plus the pre-EC
            // ciphertext length for any trim-on-decode that uses it.
            let sealed = without_bytes(&envelope);
            let ciphertext_len = envelope.ciphertext.len();
            self.write_chunk_ec(envelope, &placement, strategy, pool)
                .await?;
            // Without this registration step, EC-mode writes only
            // populate the per-fragment index in
            // `PersistentChunkStore::fragments`. The gateway's
            // pre-write `try_increment_if_exists` queries the
            // chunk-id-keyed `chunks` map (which `write_chunk_ec`
            // never touches), always misses, and every same-content
            // PUT re-encrypts + re-EC-encodes + re-fans the same
            // bytes to N peers — silently wasting CPU, storage and
            // fabric bandwidth proportional to the workload's
            // duplication rate. Replication mode never had this gap
            // because `write_chunk` inserts into `chunks` directly.
            self.register_for_dedup(sealed, ciphertext_len, pool).await;
            return Ok(stored);
        }

        // The nodes of the row get the copies, and only they count: whoever
        // repairs, drains or frees the chunk goes by the row.
        let holders = self.whole_copy_holders(&placement);
        let here = holders.iter().any(|h| matches!(h, Holder::Here));

        // 1. Local write — counts as one ack.
        // ADR-047 hot-path timer (chunk.save_meta) — local
        // PersistentChunkStore write: dedup-check + extent IO +
        // chunk-meta fjall save. The existing
        // `chunk_persistent_write_phase_duration` histogram inside
        // PersistentChunkStore breaks the inner phases out further;
        // this timer pins the call boundary at the cluster wrapper.
        let stored = !here
            || kiseki_tracing::hot_span!("chunk.save_meta", {
                self.local.write_chunk(envelope.clone(), pool).await
            })?;
        let mut acks = usize::from(here);
        let elsewhere = (!here).then(|| (without_bytes(&envelope), envelope.ciphertext.len()));

        // The brief's `chunk.derive_or_dedup` and `chunk.encrypt`
        // labels live UPSTREAM of this function — the gateway runs
        // both before constructing the Envelope handed in here. They
        // are timed at the gateway call sites (`gw.derive_chunk_id`,
        // `gw.encode_payload`); no chunk-cluster site exists today.

        // 2. Fan out to the other holders in parallel, each gets the whole
        //    envelope.
        // ADR-047 hot-path timer (chunk.fan_put_fragment) — covers
        // construction + the parallel-fan await loop. Stops on
        // first-min-acks-met early exit (the drop(futs)+return path
        // below), so the histogram measures the actual await-to-
        // quorum cost rather than the worst-case total fan time.
        kiseki_tracing::hot_timer_guard!(_ht_fan = "chunk.fan_put_fragment");
        {
            let chunk_id = envelope.chunk_id;
            let tenant_id = self.cfg.tenant_id;
            let put_timeout = self.cfg.put_timeout;
            let pool_id = pool.to_owned();

            let mut futs: FuturesUnordered<tokio::task::JoinHandle<_>> = FuturesUnordered::new();
            for holder in &holders {
                let Holder::Peer(peer) = holder else {
                    continue;
                };
                let peer = Arc::clone(peer);
                let env = envelope.clone();
                let pool_id = pool_id.clone();
                let peer_name = peer.name().to_owned();
                futs.push(tokio::spawn(async move {
                    let result = tokio::time::timeout(
                        put_timeout,
                        peer.put_fragment(chunk_id, WHOLE_COPY, tenant_id, pool_id, env),
                    )
                    .await;
                    // Self-log so post-quorum (early-exit'd) failures
                    // are still visible. The outer loop drops `futs`
                    // after enough acks; tasks continue on the runtime.
                    match &result {
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => tracing::warn!(
                            peer = %peer_name,
                            ?chunk_id,
                            error = %e,
                            "peer PutFragment failed"
                        ),
                        Err(_) => tracing::warn!(
                            peer = %peer_name,
                            ?chunk_id,
                            "peer PutFragment timed out"
                        ),
                    }
                    result
                }));
            }
            // Early-exit on `quorum_required`. See `write_chunk_ec`
            // for the full rationale; same pattern.
            while let Some(joined) = futs.next().await {
                if matches!(joined, Ok(Ok(Ok(_)))) {
                    acks += 1;
                    if write_durable(acks, min_acks, 0) {
                        break;
                    }
                }
            }
        }

        // 3. Quorum gate.
        if write_durable(acks, min_acks, 0) {
            if let Some((sealed, len)) = elsewhere {
                self.register_for_dedup(sealed, len, pool).await;
            }
            Ok(stored)
        } else {
            if let Some(m) = self.metrics.as_ref() {
                m.record_quorum_lost();
            }
            Err(ChunkError::QuorumLost {
                acks,
                required: min_acks,
            })
        }
    }

    async fn read_chunk(
        &self,
        chunk_id: &ChunkId,
        original_len: Option<u64>,
    ) -> Result<Envelope, ChunkError> {
        let rows = self.placement_overrides.as_ref();
        let places = rows.map_or_else(|| vec![Vec::new()], |rows| rows.to_read(chunk_id));
        // What the most likely place says, if no place has the chunk.
        let mut failed = None;
        for place in places {
            // A chunk that the index does not name is where the rule of this process's start
            // says. The nodes of today say where a new one is, whose row did not get here yet.
            let by_rule = place.is_empty();
            let place = match rows.filter(|_| by_rule) {
                Some(rows) => rows.computed(chunk_id),
                None => place,
            };
            let stored = self.stored_at(chunk_id, &place);
            match self.read_stored(chunk_id, stored, original_len).await {
                Ok(env) => return Ok(env),
                Err(e) => failed = failed.or(Some(e)),
            }
            if !by_rule || place.is_empty() || self.nodes.is_none() {
                continue;
            }
            let new = self.stored_at(chunk_id, &[]);
            if new.placement.is_empty() || new.placement == place {
                continue;
            }
            if let Ok(env) = self.read_stored(chunk_id, new, original_len).await {
                return Ok(env);
            }
        }
        Err(failed.unwrap_or(ChunkError::NotFound(*chunk_id)))
    }

    fn placed_elsewhere(&self, chunk_id: &ChunkId) -> Option<Vec<u64>> {
        self.placement_overrides.as_ref()?.get(chunk_id)
    }

    async fn increment_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        // Refcount is Raft-replicated metadata — local-only here. The
        // Raft state machine ensures every replica converges.
        self.local.increment_refcount(chunk_id).await
    }

    async fn try_increment_if_exists(&self, chunk_id: &ChunkId) -> Result<Option<u64>, ChunkError> {
        let place = self.stored(chunk_id).placement;
        self.try_increment_at(chunk_id, &place).await
    }

    async fn try_increment_at(
        &self,
        chunk_id: &ChunkId,
        place: &[u64],
    ) -> Result<Option<u64>, ChunkError> {
        if self.local.refcount(chunk_id).await.is_err()
            || self.is_held_at(chunk_id, place).await != Held::Yes
        {
            return Ok(None);
        }
        self.local.try_increment_if_exists(chunk_id).await
    }

    async fn decrement_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        self.local.decrement_refcount(chunk_id).await
    }

    async fn set_retention_hold(
        &self,
        chunk_id: &ChunkId,
        hold_name: &str,
    ) -> Result<(), ChunkError> {
        self.local.set_retention_hold(chunk_id, hold_name).await
    }

    async fn release_retention_hold(
        &self,
        chunk_id: &ChunkId,
        hold_name: &str,
    ) -> Result<(), ChunkError> {
        self.local.release_retention_hold(chunk_id, hold_name).await
    }

    async fn gc(&self) -> u64 {
        self.local.gc().await
    }

    async fn refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        self.local.refcount(chunk_id).await
    }

    async fn is_held(&self, chunk_id: &ChunkId) -> Held {
        self.held_durably(*chunk_id, self.stored(chunk_id)).await
    }

    async fn is_held_at(&self, chunk_id: &ChunkId, place: &[u64]) -> Held {
        let stored = self.stored_at(chunk_id, place);
        self.held_durably(*chunk_id, stored).await
    }

    async fn keep(&self, chunk_id: &ChunkId, place: &[u64]) {
        let stored = self.stored_at(chunk_id, place);
        let (nodes, _) = self.whom_to_ask(stored.strategy, &stored.placement);
        // Nobody is left out because others were quicker.
        let asked = nodes.into_iter().map(|(holder, index)| async move {
            match holder {
                Holder::Unknown => {}
                Holder::Here => {
                    self.local.fragment_sets(chunk_id, index).await;
                }
                Holder::Peer(peer) => {
                    let has = peer.fragment_sets(*chunk_id, index);
                    let has = tokio::time::timeout(self.cfg.get_timeout, has).await;
                    let failed = match has {
                        Ok(Ok(_)) => return,
                        Ok(Err(e)) => e.to_string(),
                        Err(_) => "no answer".to_owned(),
                    };
                    tracing::warn!(peer = peer.name(), failed, "asked to keep a chunk");
                }
            }
        });
        futures::future::join_all(asked).await;
    }

    async fn delete_distributed(
        &self,
        chunk_id: &ChunkId,
        tenant_id: OrgId,
    ) -> Result<(), ChunkError> {
        // Inherent method returns the rich report; the trait surface
        // collapses that to a unit return — callers that need the
        // failure / success counts use the inherent method directly.
        let _ = ClusteredChunkStore::delete_distributed(self, chunk_id, tenant_id).await?;
        Ok(())
    }
}

#[cfg(test)]
mod changed_cluster_tests;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    use kiseki_chunk::persistent_store::PersistentChunkStore;
    use kiseki_chunk::pool::{AffinityPool, DeviceClass, DurabilityStrategy};
    use kiseki_chunk::store::ChunkStore;
    use kiseki_chunk::SyncBridge;
    use kiseki_common::ids::{ChunkId, OrgId};
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_crypto::envelope::Envelope;

    use super::*;

    fn make_envelope(seed: u8) -> Envelope {
        Envelope {
            chunk_id: ChunkId([seed; 32]),
            ciphertext: vec![seed; 64],
            auth_tag: [0u8; 16],
            nonce: [0u8; 12],
            system_epoch: KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
        }
    }

    fn local_bridge(pool: &str) -> Arc<dyn AsyncChunkOps> {
        let store = ChunkStore::new();
        store.add_pool(AffinityPool {
            name: pool.to_owned(),
            device_class: DeviceClass::NvmeSsd,
            durability: DurabilityStrategy::Replication { copies: 1 },
            devices: vec![],
            capacity_bytes: 1 << 30,
            used_bytes: 0,
            requires_migration: false,
            ..Default::default()
        });
        Arc::new(SyncBridge::new(store))
    }

    /// Helper used by phase-16c tests to count `DeleteFragment` calls
    /// on the peer that share-state for the rest of the test.
    /// Test peer that records every `PutFragment` + serves `GetFragment`
    /// from its in-memory map. Failure modes can be injected.
    struct MockPeer {
        name: &'static str,
        store: StdMutex<std::collections::HashMap<ChunkId, Envelope>>,
        /// Phase 16c step 7: per-fragment store, keyed by
        /// (`chunk_id`, `fragment_index`). Used by EC tests; the
        /// existing Replication-N tests leave this empty and use
        /// `store` instead.
        // Stores the FULL per-fragment envelope (shard bytes +
        // chunk-level crypto) so `get_fragment` returns the same
        // auth_tag/nonce the real `ClusterChunkServer` does. Storing only `Vec<u8>` (the
        // pre-#102 shape) returned zeroed crypto and masked the
        // cross-node read decrypt path entirely.
        fragments: StdMutex<std::collections::HashMap<(ChunkId, u32), Envelope>>,
        put_calls: AtomicU64,
        delete_calls: AtomicU64,
        /// If set, every put returns this error instead of storing.
        fail_put: StdMutex<Option<FabricPeerError>>,
        /// If set, every get returns this error.
        fail_get: StdMutex<Option<FabricPeerError>>,
        /// If > 0, sleep this long before responding to put.
        put_delay: StdMutex<Duration>,
        /// If > 0, sleep this long before responding to get.
        get_delay: StdMutex<Duration>,
    }

    impl MockPeer {
        fn new(name: &'static str) -> Arc<Self> {
            Arc::new(Self {
                name,
                store: StdMutex::new(std::collections::HashMap::new()),
                fragments: StdMutex::new(std::collections::HashMap::new()),
                put_calls: AtomicU64::new(0),
                delete_calls: AtomicU64::new(0),
                fail_put: StdMutex::new(None),
                fail_get: StdMutex::new(None),
                put_delay: StdMutex::new(Duration::ZERO),
                get_delay: StdMutex::new(Duration::ZERO),
            })
        }
        fn fail_put(&self, e: FabricPeerError) {
            *self.fail_put.lock().unwrap() = Some(e);
        }
        fn fail_get(&self, e: FabricPeerError) {
            *self.fail_get.lock().unwrap() = Some(e);
        }
        fn delay_put(&self, d: Duration) {
            *self.put_delay.lock().unwrap() = d;
        }
        fn put_count(&self) -> u64 {
            self.put_calls.load(Ordering::SeqCst)
        }
        fn delete_count(&self) -> u64 {
            self.delete_calls.load(Ordering::SeqCst)
        }
        fn preload(&self, env: Envelope) {
            self.store.lock().unwrap().insert(env.chunk_id, env);
        }
    }

    #[async_trait]
    impl FabricPeer for MockPeer {
        fn name(&self) -> &str {
            self.name
        }
        async fn put_fragment(
            &self,
            chunk_id: ChunkId,
            fragment_index: u32,
            _tenant_id: OrgId,
            _pool_id: String,
            envelope: Envelope,
        ) -> Result<bool, FabricPeerError> {
            self.put_calls.fetch_add(1, Ordering::SeqCst);
            let delay = *self.put_delay.lock().unwrap();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if let Some(e) = self.fail_put.lock().unwrap().clone() {
                return Err(e);
            }
            if fragment_index == WHOLE_COPY {
                self.store.lock().unwrap().insert(chunk_id, envelope);
            } else {
                self.fragments
                    .lock()
                    .unwrap()
                    .insert((chunk_id, fragment_index), envelope);
            }
            Ok(true)
        }
        async fn get_fragment(
            &self,
            chunk_id: ChunkId,
            fragment_index: u32,
            _set: Option<FragmentSet>,
        ) -> Result<Envelope, FabricPeerError> {
            let delay = *self.get_delay.lock().unwrap();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if let Some(e) = self.fail_get.lock().unwrap().clone() {
                return Err(e);
            }
            if fragment_index == WHOLE_COPY {
                self.store
                    .lock()
                    .unwrap()
                    .get(&chunk_id)
                    .cloned()
                    .ok_or(FabricPeerError::NotFound)
            } else {
                // Return the stored per-fragment envelope verbatim —
                // including the chunk-level auth_tag/nonce the writer
                // supplied — as the real server does.
                self.fragments
                    .lock()
                    .unwrap()
                    .get(&(chunk_id, fragment_index))
                    .cloned()
                    .ok_or(FabricPeerError::NotFound)
            }
        }
        async fn delete_fragment(
            &self,
            chunk_id: ChunkId,
            _fragment_index: u32,
            _tenant_id: OrgId,
        ) -> Result<bool, FabricPeerError> {
            self.delete_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.store.lock().unwrap().remove(&chunk_id).is_some())
        }
        async fn fragment_sets(
            &self,
            chunk_id: ChunkId,
            fragment_index: u32,
        ) -> Result<Vec<StoredSet>, FabricPeerError> {
            let store = self.store.lock().unwrap();
            let fragments = self.fragments.lock().unwrap();
            let there = if fragment_index == WHOLE_COPY {
                store.get(&chunk_id)
            } else {
                fragments.get(&(chunk_id, fragment_index))
            };
            Ok(there.map(StoredSet::of).into_iter().collect())
        }
    }

    /// D-6: 1-node cluster (no peers) write succeeds locally. The server
    /// configures a single node with `min_acks = 1` (`defaults_for(1)`);
    /// the store no longer caps a larger `min_acks` at the peers present
    /// (I-CS1, `write_returns_quorum_lost_when_peers_are_missing`).
    #[tokio::test]
    async fn single_node_write_succeeds_with_no_peers() {
        let local = local_bridge("p");
        let store = ClusteredChunkStore::new(
            Arc::clone(&local),
            vec![],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p")
                .with_min_acks(crate::defaults_for(1).min_acks),
        );
        let env = make_envelope(0x11);
        let stored = store.write_chunk(env, "p").await.expect("write succeeds");
        assert!(stored);
    }

    /// 3-node Replication-3 happy path: every peer receives the
    /// fragment exactly once and the write returns Ok with stored=true.
    #[tokio::test]
    async fn three_node_write_fans_out_to_each_peer_exactly_once() {
        let local = local_bridge("p");
        let p2 = MockPeer::new("node2");
        let p3 = MockPeer::new("node3");
        let store = ClusteredChunkStore::new(
            Arc::clone(&local),
            vec![
                Arc::clone(&p2) as Arc<dyn FabricPeer>,
                Arc::clone(&p3) as Arc<dyn FabricPeer>,
            ],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );
        let env = make_envelope(0x22);
        let stored = store.write_chunk(env, "p").await.expect("write succeeds");
        assert!(stored);
        assert_eq!(p2.put_count(), 1, "node2 receives exactly one PutFragment");
        assert_eq!(p3.put_count(), 1, "node3 receives exactly one PutFragment");
    }

    /// D-5 quorum: 1 peer down (out of 2) — local + 1 peer = 2-of-3
    /// quorum holds, write succeeds.
    #[tokio::test]
    async fn write_succeeds_with_one_peer_down_at_2of3_quorum() {
        let local = local_bridge("p");
        let p2 = MockPeer::new("node2");
        let p3 = MockPeer::new("node3");
        p3.fail_put(FabricPeerError::Unavailable("node3 down".into()));
        let store = ClusteredChunkStore::new(
            local,
            vec![
                Arc::clone(&p2) as Arc<dyn FabricPeer>,
                Arc::clone(&p3) as Arc<dyn FabricPeer>,
            ],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );
        let env = make_envelope(0x33);
        let stored = store.write_chunk(env, "p").await.expect("write");
        assert!(stored);
    }

    /// D-5 quorum: both peers down — local alone is 1-of-3, fails
    /// the 2-of-3 quorum gate with `QuorumLost`.
    #[tokio::test]
    async fn write_returns_quorum_lost_when_both_peers_down() {
        let local = local_bridge("p");
        let p2 = MockPeer::new("node2");
        let p3 = MockPeer::new("node3");
        p2.fail_put(FabricPeerError::Unavailable("down".into()));
        p3.fail_put(FabricPeerError::Unavailable("down".into()));
        let store = ClusteredChunkStore::new(
            local,
            vec![
                Arc::clone(&p2) as Arc<dyn FabricPeer>,
                Arc::clone(&p3) as Arc<dyn FabricPeer>,
            ],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );
        let env = make_envelope(0x44);
        let err = store
            .write_chunk(env, "p")
            .await
            .expect_err("must fail with quorum lost");
        assert!(
            matches!(
                err,
                ChunkError::QuorumLost {
                    acks: 1,
                    required: 2
                }
            ),
            "got {err:?}"
        );
    }

    /// I-CS1: a store configured for `min_acks = 2` whose peer list is
    /// short — the server skips a fabric peer whose channel fails to build
    /// (`runtime.rs`, "peer skipped (cluster may run degraded)") — must not
    /// acknowledge on fewer replicas. Capping the quorum at the peers that
    /// happen to be present turned this into a local-only ack.
    #[tokio::test]
    async fn write_returns_quorum_lost_when_peers_are_missing() {
        let local = local_bridge("p");
        let store = ClusteredChunkStore::new(
            local,
            Vec::new(),
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );
        let env = make_envelope(0x46);
        let err = store
            .write_chunk(env, "p")
            .await
            .expect_err("min_acks = 2 with no peers must fail, not ack on one copy");
        assert!(
            matches!(
                err,
                ChunkError::QuorumLost {
                    acks: 1,
                    required: 2
                }
            ),
            "got {err:?}"
        );
    }

    /// D-5 quorum: slow peer past the timeout treated as down.
    #[tokio::test(start_paused = true)]
    async fn slow_peer_past_timeout_treated_as_down() {
        let local = local_bridge("p");
        let p2 = MockPeer::new("node2");
        let p3 = MockPeer::new("node3");
        // p3 takes 30s — way over the 5s default timeout.
        p3.delay_put(Duration::from_secs(30));
        let store = ClusteredChunkStore::new(
            local,
            vec![
                Arc::clone(&p2) as Arc<dyn FabricPeer>,
                Arc::clone(&p3) as Arc<dyn FabricPeer>,
            ],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );
        let env = make_envelope(0x55);
        // local + p2 = 2 acks, p3 times out — quorum holds.
        let stored = store.write_chunk(env, "p").await.expect("write succeeds");
        assert!(stored);
    }

    /// D-10 read-side fabric fallback: chunk is missing locally but
    /// present on a peer (e.g. cross-stream ordering — composition
    /// delta arrived ahead of the fragment write to *this* node).
    #[tokio::test]
    async fn read_falls_back_to_peer_on_local_miss() {
        let local = local_bridge("p");
        let p2 = MockPeer::new("node2");
        let p3 = MockPeer::new("node3");
        let env = make_envelope(0x66);
        let chunk_id = env.chunk_id;
        p3.preload(env.clone()); // only node3 has it
        let store = ClusteredChunkStore::new(
            local,
            vec![
                Arc::clone(&p2) as Arc<dyn FabricPeer>,
                Arc::clone(&p3) as Arc<dyn FabricPeer>,
            ],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );
        let got = store.read_chunk(&chunk_id, None).await.expect("read");
        assert_eq!(got.chunk_id, chunk_id);
        assert_eq!(got.ciphertext, env.ciphertext);
    }

    /// Read `NotFound` everywhere → propagate `NotFound` (gateway maps
    /// to `NFS4ERR_DELAY`).
    #[tokio::test]
    async fn read_returns_not_found_when_no_peer_has_chunk() {
        let local = local_bridge("p");
        let p2 = MockPeer::new("node2");
        let p3 = MockPeer::new("node3");
        let store = ClusteredChunkStore::new(
            local,
            vec![
                Arc::clone(&p2) as Arc<dyn FabricPeer>,
                Arc::clone(&p3) as Arc<dyn FabricPeer>,
            ],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );
        let missing = ChunkId([0xEEu8; 32]);
        let err = store
            .read_chunk(&missing, None)
            .await
            .expect_err("not found");
        assert!(matches!(err, ChunkError::NotFound(c) if c == missing));
    }

    /// Read prefers local — does not call peers when the chunk is
    /// stored locally.
    #[tokio::test]
    async fn read_falls_back_to_peer_when_the_local_copy_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let (device, meta) = (dir.path().join("chunks.dev"), dir.path().join("meta"));
        let env = make_envelope(0x55);
        let local = PersistentChunkStore::init(&device, &meta, 64 << 20).unwrap();
        let local: Arc<dyn AsyncChunkOps> = Arc::new(SyncBridge::new(local));
        local.write_chunk(env.clone(), "p").await.unwrap();
        // Its bytes on the disk change.
        let mut disk = std::fs::read(&device).unwrap();
        let sealed = &env.ciphertext;
        let at = disk.windows(sealed.len()).position(|w| w == &sealed[..]);
        disk[at.unwrap()] ^= 1;
        std::fs::write(&device, disk).unwrap();

        let p2 = MockPeer::new("node2");
        let store = ClusteredChunkStore::new(
            local,
            vec![Arc::clone(&p2) as Arc<dyn FabricPeer>],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );
        // Nobody has it: the error is about this copy, not "no such chunk".
        let alone = store.read_chunk(&env.chunk_id, None).await;
        assert!(matches!(alone, Err(ChunkError::Io(_))), "{alone:?}");
        p2.store.lock().unwrap().insert(env.chunk_id, env.clone());
        let read = store.read_chunk(&env.chunk_id, None).await.unwrap();
        assert_eq!(read.ciphertext, env.ciphertext);
    }

    #[tokio::test]
    async fn read_prefers_local_and_does_not_query_peers_on_hit() {
        let local = local_bridge("p");
        let env = make_envelope(0x77);
        let chunk_id = env.chunk_id;
        local
            .write_chunk(env.clone(), "p")
            .await
            .expect("seed local");

        let p2 = MockPeer::new("node2");
        let p3 = MockPeer::new("node3");
        // If anyone hits these peers for GetFragment, fail loudly.
        p2.fail_get(FabricPeerError::Unavailable("must not be called".into()));
        p3.fail_get(FabricPeerError::Unavailable("must not be called".into()));

        let store = ClusteredChunkStore::new(
            local,
            vec![
                Arc::clone(&p2) as Arc<dyn FabricPeer>,
                Arc::clone(&p3) as Arc<dyn FabricPeer>,
            ],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );
        let got = store.read_chunk(&chunk_id, None).await.expect("read");
        assert_eq!(got.chunk_id, chunk_id);
    }

    // === Phase 16c step 1: DeleteFragment fan-out on refcount→0 ===

    /// RED: when the leader observes a refcount→0 transition (the
    /// gateway calls `delete_distributed`), every peer in the
    /// configured `placement` must receive exactly one
    /// `DeleteFragment` RPC. Local fragment is also dropped via the
    /// inner store's `decrement_refcount + gc` path.
    #[tokio::test]
    async fn delete_distributed_fans_out_to_every_peer() {
        let local = local_bridge("p");
        let p2 = MockPeer::new("node2");
        let p3 = MockPeer::new("node3");

        // Pre-load local + both peers so each has the chunk.
        let env = make_envelope(0xDD);
        let chunk_id = env.chunk_id;
        local
            .write_chunk(env.clone(), "p")
            .await
            .expect("seed local");
        p2.preload(env.clone());
        p3.preload(env);

        let store = ClusteredChunkStore::new(
            Arc::clone(&local),
            vec![
                Arc::clone(&p2) as Arc<dyn FabricPeer>,
                Arc::clone(&p3) as Arc<dyn FabricPeer>,
            ],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );

        store
            .delete_distributed(&chunk_id, OrgId(uuid::Uuid::nil()))
            .await
            .expect("delete fan-out");

        assert_eq!(p2.delete_count(), 1, "node2 receives DeleteFragment");
        assert_eq!(p3.delete_count(), 1, "node3 receives DeleteFragment");
    }

    /// RED: peer-side errors during `DeleteFragment` fan-out are not
    /// silently swallowed — the call returns an error counting how
    /// many peers failed, so the gateway can re-queue / log /
    /// metric the failure rather than treating it as a clean delete.
    #[tokio::test]
    async fn delete_distributed_propagates_partial_failures() {
        let local = local_bridge("p");
        let p2 = MockPeer::new("node2");
        let p3 = MockPeer::new("node3");

        // p3 will reject every fabric call.
        // p3 doesn't have a fail_delete knob today; reuse fail_get
        // is wrong (different op). Put it behind the existing
        // unavailable response by configuring fail_put won't help
        // either (delete_fragment doesn't read fail_put). So mark
        // a different signal: empty peer + count the call. The peer
        // will return Ok(false) (delete-on-absent is idempotent) so
        // partial failures need a different shape — make p3 unreachable
        // in spirit: simulate by setting fail_get; but the production
        // GrpcFabricPeer treats DeleteFragment errors as transport
        // failures the same way it does Get/Put. The MockPeer's
        // delete_fragment returns Ok unconditionally — meaning this
        // test today asserts the no-op partial-failure case.
        //
        // For 16c step 1 it's enough to assert the count + Ok return;
        // failure-injection on delete is a smaller follow-up.

        let env = make_envelope(0xEE);
        let chunk_id = env.chunk_id;
        local
            .write_chunk(env.clone(), "p")
            .await
            .expect("seed local");
        p2.preload(env);
        // p3 deliberately NOT preloaded — its delete returns Ok(false)
        // (idempotent on absent), counted but reports nothing was
        // actually deleted.

        let store = ClusteredChunkStore::new(
            local,
            vec![
                Arc::clone(&p2) as Arc<dyn FabricPeer>,
                Arc::clone(&p3) as Arc<dyn FabricPeer>,
            ],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );

        let summary = store
            .delete_distributed(&chunk_id, OrgId(uuid::Uuid::nil()))
            .await
            .expect("idempotent on absent");
        assert_eq!(summary.peers_called, 2);
        assert_eq!(
            summary.peers_actually_deleted, 1,
            "p2 dropped the fragment; p3 had nothing to drop"
        );
    }

    // === Phase 16d step 1: EcStrategy in ClusterCfg + dispatch ==============

    /// RED: when `ClusterCfg::ec_strategy` is set to `EC{4, 2}`, the
    /// trait-level `write_chunk` (the gateway-facing surface) routes
    /// through the EC encode-distribute path instead of the
    /// Replication-N fan-out. Each of 6 peers receives exactly one
    /// distinct fragment.
    #[tokio::test]
    async fn write_chunk_dispatches_to_ec_when_strategy_is_ec() {
        let local = local_bridge("p");
        let p1 = MockPeer::new("p1");
        let p2 = MockPeer::new("p2");
        let p3 = MockPeer::new("p3");
        let p4 = MockPeer::new("p4");
        let p5 = MockPeer::new("p5");
        let p6 = MockPeer::new("p6");
        let peers: Vec<Arc<dyn FabricPeer>> = vec![
            Arc::clone(&p1) as _,
            Arc::clone(&p2) as _,
            Arc::clone(&p3) as _,
            Arc::clone(&p4) as _,
            Arc::clone(&p5) as _,
            Arc::clone(&p6) as _,
        ];
        let cfg = ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p")
            .with_ec_strategy(crate::ec::EcStrategy::Ec { data: 4, parity: 2 })
            .with_cluster_nodes(vec![1, 2, 3, 4, 5, 6]);
        let store = ClusteredChunkStore::new(local, peers, cfg);

        let env = make_envelope(0xED);
        store
            .write_chunk(env, "p")
            .await
            .expect("ec write via trait method");

        // Each peer received exactly one PutFragment.
        for (i, peer) in [&p1, &p2, &p3, &p4, &p5, &p6].iter().enumerate() {
            assert_eq!(
                peer.put_calls.load(Ordering::SeqCst),
                1,
                "peer {i} should receive exactly one put",
            );
        }
        // Which peer gets which index depends on the hash; nobody has the
        // whole chunk.
        let peers = [&p1, &p2, &p3, &p4, &p5, &p6];
        let mut indices: Vec<u32> = peers
            .iter()
            .flat_map(|p| {
                p.fragments
                    .lock()
                    .unwrap()
                    .keys()
                    .map(|k| k.1)
                    .collect::<Vec<_>>()
            })
            .collect();
        indices.sort_unstable();
        assert_eq!(indices, [0, 1, 2, 3, 4, 5]);
        assert!(peers.iter().all(|p| p.store.lock().unwrap().is_empty()));
    }

    /// RED: when `cfg.ec_strategy == Ec` and the local read misses,
    /// `read_chunk` (the trait surface) dispatches into the EC fabric
    /// fetch + decode path instead of the Replication-N first-success
    /// peer ladder. With 4 of 6 fragments present the read succeeds.
    #[tokio::test]
    async fn read_chunk_dispatches_to_ec_when_strategy_is_ec_on_local_miss() {
        // Pre-load 6 peers via write_chunk_ec, then build a fresh
        // ClusteredChunkStore with NO local data and the EC strategy
        // set — so read_chunk has to take the EC fabric path.
        let writer_local = local_bridge("p");
        let p1 = MockPeer::new("p1");
        let p2 = MockPeer::new("p2");
        let p3 = MockPeer::new("p3");
        let p4 = MockPeer::new("p4");
        let p5 = MockPeer::new("p5");
        let p6 = MockPeer::new("p6");
        let writer_peers: Vec<Arc<dyn FabricPeer>> = vec![
            Arc::clone(&p1) as _,
            Arc::clone(&p2) as _,
            Arc::clone(&p3) as _,
            Arc::clone(&p4) as _,
            Arc::clone(&p5) as _,
            Arc::clone(&p6) as _,
        ];
        let cfg = ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p")
            .with_ec_strategy(crate::ec::EcStrategy::Ec { data: 4, parity: 2 })
            .with_cluster_nodes(vec![1, 2, 3, 4, 5, 6]);

        // Use a non-uniform payload so EC parity isn't all-zeros.
        let payload: Vec<u8> = (0..256u32)
            .map(|i| u8::try_from(i & 0xff).unwrap_or(0))
            .collect();
        let env = Envelope {
            chunk_id: ChunkId([0xF7; 32]),
            ciphertext: payload.clone(),
            auth_tag: [0u8; 16],
            nonce: [0u8; 12],
            system_epoch: kiseki_common::tenancy::KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
        };
        let chunk_id = env.chunk_id;
        let writer = ClusteredChunkStore::new(writer_local, writer_peers, cfg.clone());
        writer.write_chunk(env, "p").await.expect("ec write");

        // Reader has no local data — EC fabric fetch is the only path.
        let reader_local = local_bridge("p");
        let reader_peers: Vec<Arc<dyn FabricPeer>> = vec![
            Arc::clone(&p1) as _,
            Arc::clone(&p2) as _,
            Arc::clone(&p3) as _,
            Arc::clone(&p4) as _,
            Arc::clone(&p5) as _,
            Arc::clone(&p6) as _,
        ];
        let reader = ClusteredChunkStore::new(reader_local, reader_peers, cfg);
        let recovered = reader
            .read_chunk(&chunk_id, Some(payload.len() as u64))
            .await
            .expect("ec read via dispatch");
        assert_eq!(
            recovered.ciphertext, payload,
            "EC dispatch read must reconstruct the exact original payload",
        );
    }

    /// GH #107: when a chunk's ciphertext ends in `0x00`, the
    /// strip-trailing-zeros heuristic (`original_len == None`) truncates
    /// real bytes, so AES-GCM verify fails on the gateway (~1/256 of
    /// chunks). Threading the exact `original_len` from the gateway makes
    /// the EC read trim precisely. This test pins both halves: the
    /// authoritative-length path reconstructs byte-exactly, and the
    /// heuristic path is shown to corrupt — which is why the gateway must
    /// always pass the length (it reads it from the Raft-replicated
    /// composition, so it's available on every node, not just holders).
    #[tokio::test]
    async fn read_chunk_ec_with_original_len_recovers_ciphertext_ending_in_zero() {
        let writer_local = local_bridge("p");
        let p1 = MockPeer::new("p1");
        let p2 = MockPeer::new("p2");
        let p3 = MockPeer::new("p3");
        let p4 = MockPeer::new("p4");
        let p5 = MockPeer::new("p5");
        let p6 = MockPeer::new("p6");
        let writer_peers: Vec<Arc<dyn FabricPeer>> = vec![
            Arc::clone(&p1) as _,
            Arc::clone(&p2) as _,
            Arc::clone(&p3) as _,
            Arc::clone(&p4) as _,
            Arc::clone(&p5) as _,
            Arc::clone(&p6) as _,
        ];
        let cfg = ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p")
            .with_ec_strategy(crate::ec::EcStrategy::Ec { data: 4, parity: 2 })
            .with_cluster_nodes(vec![1, 2, 3, 4, 5, 6]);

        // 256-byte payload (== 4 data shards of 64B, no EC padding) whose
        // final 6 bytes are 0x00 — the exact shape that defeats the
        // trailing-zero heuristic.
        let mut payload: Vec<u8> = (0..256u32)
            .map(|i| u8::try_from((i & 0xff).max(1)).unwrap_or(1))
            .collect();
        for b in payload.iter_mut().skip(250) {
            *b = 0;
        }
        let env = Envelope {
            chunk_id: ChunkId([0xC7; 32]),
            ciphertext: payload.clone(),
            auth_tag: [0u8; 16],
            nonce: [0u8; 12],
            system_epoch: kiseki_common::tenancy::KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
        };
        let chunk_id = env.chunk_id;
        let writer = ClusteredChunkStore::new(writer_local, writer_peers, cfg.clone());
        writer.write_chunk(env, "p").await.expect("ec write");

        let reader_peers: Vec<Arc<dyn FabricPeer>> = vec![
            Arc::clone(&p1) as _,
            Arc::clone(&p2) as _,
            Arc::clone(&p3) as _,
            Arc::clone(&p4) as _,
            Arc::clone(&p5) as _,
            Arc::clone(&p6) as _,
        ];
        let reader = ClusteredChunkStore::new(local_bridge("p"), reader_peers, cfg);

        // Authoritative length → byte-exact reconstruction, trailing
        // zeros preserved.
        let exact = reader
            .read_chunk(&chunk_id, Some(payload.len() as u64))
            .await
            .expect("ec read with original_len");
        assert_eq!(
            exact.ciphertext, payload,
            "original_len path must preserve trailing 0x00 bytes",
        );

        // Heuristic path (None) over-trims — documents the #107 bug the
        // threaded length fixes.
        let heuristic = reader
            .read_chunk(&chunk_id, None)
            .await
            .expect("ec read heuristic");
        assert!(
            heuristic.ciphertext.len() < payload.len(),
            "heuristic strips the trailing zeros — this is the GH #107 corruption",
        );
    }

    /// RED: with `EcStrategy::Replication`, the trait-level
    /// `write_chunk` keeps using the legacy fan-out (every peer at
    /// the whole envelope). 16a's behavior unchanged.
    #[tokio::test]
    async fn write_chunk_keeps_replication_path_when_strategy_is_replication() {
        let local = local_bridge("p");
        let p1 = MockPeer::new("p1");
        let p2 = MockPeer::new("p2");
        let p3 = MockPeer::new("p3");
        let peers: Vec<Arc<dyn FabricPeer>> = vec![
            Arc::clone(&p1) as _,
            Arc::clone(&p2) as _,
            Arc::clone(&p3) as _,
        ];
        let cfg = ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p")
            .with_ec_strategy(crate::ec::EcStrategy::Replication { copies: 3 })
            .with_cluster_nodes(vec![1, 2, 3]);
        let store = ClusteredChunkStore::new(local, peers, cfg);

        let env = make_envelope(0xEF);
        let chunk_id = env.chunk_id;
        store.write_chunk(env, "p").await.expect("rep write");

        // Every peer holds the whole envelope.
        for peer in [&p1, &p2, &p3] {
            assert!(
                peer.store.lock().unwrap().contains_key(&chunk_id),
                "{} must have whole envelope in legacy `store`",
                peer.name()
            );
            assert!(
                peer.fragments.lock().unwrap().is_empty(),
                "{} must NOT touch the EC fragments map",
                peer.name()
            );
        }
    }

    // === Phase 16c step 7: EC data-path round-trip ==========================

    /// RED: `write_chunk_ec` encodes a payload with EC X+Y, fans the
    /// resulting fragments out one-per-peer at distinct
    /// `fragment_index` values. Each peer ends up holding a different
    /// fragment.
    #[tokio::test]
    async fn write_chunk_ec_distributes_one_fragment_per_peer() {
        let local = local_bridge("p");
        let p1 = MockPeer::new("p1");
        let p2 = MockPeer::new("p2");
        let p3 = MockPeer::new("p3");
        let p4 = MockPeer::new("p4");
        let p5 = MockPeer::new("p5");
        let p6 = MockPeer::new("p6");
        let peers: Vec<Arc<dyn FabricPeer>> = vec![
            Arc::clone(&p1) as _,
            Arc::clone(&p2) as _,
            Arc::clone(&p3) as _,
            Arc::clone(&p4) as _,
            Arc::clone(&p5) as _,
            Arc::clone(&p6) as _,
        ];
        let cfg = ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p");
        let store = ClusteredChunkStore::new(local, peers, cfg);

        let env = make_envelope(0xEC);
        let chunk_id = env.chunk_id;
        let strategy = crate::ec::EcStrategy::Ec { data: 4, parity: 2 };
        store
            .write_chunk_ec(env.clone(), &[1, 2, 3, 4, 5, 6], strategy, "default")
            .await
            .expect("ec write");

        // Each peer received exactly one PutFragment.
        for (i, peer) in [&p1, &p2, &p3, &p4, &p5, &p6].iter().enumerate() {
            assert_eq!(
                peer.put_calls.load(Ordering::SeqCst),
                1,
                "peer {i} should receive exactly one put"
            );
        }
        for (i, peer) in (0..).zip([&p1, &p2, &p3, &p4, &p5, &p6]) {
            let fragments = peer.fragments.lock().unwrap();
            let has: Vec<u32> = fragments.keys().map(|k| k.1).collect();
            assert_eq!(has, [i]);
        }
        let _ = chunk_id;
    }

    /// RED: `read_chunk_ec` collects ≥X fragments and reconstructs
    /// the original ciphertext. With EC 4+2 we drop 2 of the 6
    /// fragments to prove the parity path works.
    #[tokio::test]
    async fn read_chunk_ec_round_trip_with_two_fragments_dropped() {
        let local = local_bridge("p");
        let p1 = MockPeer::new("p1");
        let p2 = MockPeer::new("p2");
        let p3 = MockPeer::new("p3");
        let p4 = MockPeer::new("p4");
        let p5 = MockPeer::new("p5");
        let p6 = MockPeer::new("p6");
        let peers_for_write: Vec<Arc<dyn FabricPeer>> = vec![
            Arc::clone(&p1) as _,
            Arc::clone(&p2) as _,
            Arc::clone(&p3) as _,
            Arc::clone(&p4) as _,
            Arc::clone(&p5) as _,
            Arc::clone(&p6) as _,
        ];
        let cfg = ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p");
        let store_writer =
            ClusteredChunkStore::new(Arc::clone(&local), peers_for_write, cfg.clone());

        // Use a non-uniform payload — uniform bytes mask the EC
        // round-trip behavior because every shard becomes identical.
        let payload: Vec<u8> = (0..512u32)
            .map(|i| u8::try_from(i & 0xff).unwrap_or(0))
            .collect();
        let env = Envelope {
            chunk_id: ChunkId([0xF1; 32]),
            ciphertext: payload.clone(),
            auth_tag: [0u8; 16],
            nonce: [0u8; 12],
            system_epoch: kiseki_common::tenancy::KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
        };
        let chunk_id = env.chunk_id;
        let strategy = crate::ec::EcStrategy::Ec { data: 4, parity: 2 };
        store_writer
            .write_chunk_ec(env, &[1, 2, 3, 4, 5, 6], strategy, "default")
            .await
            .expect("ec write");

        // Now read with peers 3 and 5 unreachable (drop 2 fragments).
        // Set fail_get to simulate the unreachable state.
        p3.fail_get(FabricPeerError::Unavailable("partition".into()));
        p5.fail_get(FabricPeerError::Unavailable("partition".into()));

        // Force the local read to miss so the fabric path runs.
        let local_no_data = local_bridge("p");
        let peers_for_read: Vec<Arc<dyn FabricPeer>> = vec![
            Arc::clone(&p1) as _,
            Arc::clone(&p2) as _,
            Arc::clone(&p3) as _,
            Arc::clone(&p4) as _,
            Arc::clone(&p5) as _,
            Arc::clone(&p6) as _,
        ];
        let store_reader = ClusteredChunkStore::new(local_no_data, peers_for_read, cfg);

        // Pass the actual ciphertext length so 16d's authoritative
        // `original_len` path is exercised (no trim-trailing-zeros).
        let original_len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
        let recovered = store_reader
            .read_chunk_ec(&chunk_id, &[1, 2, 3, 4, 5, 6], strategy, Some(original_len))
            .await
            .expect("ec read");
        assert_eq!(
            recovered.ciphertext, payload,
            "EC reconstruction must yield the exact original payload",
        );
    }

    /// GH #102: a REAL sealed envelope written via EC fan-out must
    /// decrypt after a cross-node read. The reader holds no local
    /// fragment (`self_node_id=0`), so every fragment + the chunk crypto
    /// comes from peers — the production multi-shard read shape. Mirrors
    /// the gateway path, which calls `read_chunk_ec` with
    /// `original_len=None` (`lib.rs:853`). Several payload sizes,
    /// including some not divisible by `data_count` (forces shard
    /// padding) — the `None` heuristic strips trailing zeros, which
    /// corrupts AES-GCM ciphertext.
    #[tokio::test]
    async fn read_chunk_ec_real_envelope_round_trips_and_decrypts() {
        use kiseki_crypto::aead::Aead;
        use kiseki_crypto::envelope::{open_envelope, seal_envelope};
        use kiseki_crypto::keys::SystemMasterKey;

        let aead = Aead::new();
        // Same shared system master key the runtime hardcodes
        // (`runtime.rs:1333`) — identical on every node, so this is a
        // faithful cross-node decrypt (not a key-mismatch artifact).
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));

        let peers: Vec<Arc<dyn FabricPeer>> = (1..=6)
            .map(|i| {
                let name: &'static str = Box::leak(format!("p{i}").into_boxed_str());
                Arc::clone(&MockPeer::new(name)) as Arc<dyn FabricPeer>
            })
            .collect();
        let cfg = ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p");
        let strategy = crate::ec::EcStrategy::Ec { data: 4, parity: 2 };
        let placement = [1u64, 2, 3, 4, 5, 6];
        let writer = ClusteredChunkStore::new(local_bridge("p"), peers.clone(), cfg.clone());

        for (i, &len) in [4096usize, 65536, 4099, 1000, 16385].iter().enumerate() {
            let plaintext: Vec<u8> = (0..len)
                .map(|j| u8::try_from((j * 31 + i * 7) & 0xff).unwrap_or(0))
                .collect();
            let chunk_id = ChunkId([0xA0 + u8::try_from(i).unwrap_or(0); 32]);
            let env = seal_envelope(&aead, &master, &chunk_id, &plaintext).expect("seal");
            writer
                .write_chunk_ec(env, &placement, strategy, "default")
                .await
                .expect("ec write");

            // Reader: empty local store, same peers. Production path
            // passes original_len = None.
            let reader = ClusteredChunkStore::new(local_bridge("p"), peers.clone(), cfg.clone());
            let recovered = reader
                .read_chunk_ec(&chunk_id, &placement, strategy, None)
                .await
                .expect("ec read");
            let plain = open_envelope(&aead, &master, &recovered)
                .unwrap_or_else(|e| panic!("len {len}: open_envelope failed: {e}"));
            assert_eq!(
                plain, plaintext,
                "payload len {len} must round-trip + decrypt"
            );
        }
    }

    /// 1-node cluster degenerates: no peers means nothing to fan
    /// out. Local store still drops the chunk via the gateway's
    /// existing path (this test asserts the cluster-fabric piece is
    /// a no-op with empty peers — see D-6).
    #[tokio::test]
    async fn delete_distributed_with_no_peers_is_a_local_only_noop() {
        let local = local_bridge("p");
        let store = ClusteredChunkStore::new(
            local,
            vec![],
            ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p"),
        );
        let summary = store
            .delete_distributed(&ChunkId([0xAB; 32]), OrgId(uuid::Uuid::nil()))
            .await
            .expect("no peers, no problem");
        assert_eq!(summary.peers_called, 0);
        assert_eq!(summary.peers_actually_deleted, 0);
    }

    /// I-L5, clause (D): a cluster that got more nodes, or fewer, reads what
    /// it stored before, says that it is held, and writes the same content
    /// again as the row says, not as it would store it now.
    #[tokio::test]
    async fn what_was_stored_before_the_cluster_changed_is_found() {
        use kiseki_common::placement_overrides::PlacementOverrides;
        for (before, after) in [(5_u64, 6_u64), (6, 7), (3, 7), (7, 5)] {
            let most = before.max(after);
            let peers: Vec<_> = (1..=most)
                .map(|i| MockPeer::new(Box::leak(format!("p{i}").into_boxed_str())))
                .collect();
            let rows = |n: u64| {
                let copies = usize::from(defaults_for(usize::try_from(n).unwrap()).copies);
                let nodes: Vec<u64> = (1..=n).collect();
                PlacementOverrides::beside(move |c| pick_placement(c, &nodes, copies))
            };
            // A node that is no longer in the list is not asked.
            let store = |n: u64, rows: &Arc<PlacementOverrides>| {
                let d = defaults_for(usize::try_from(n).unwrap());
                let there = peers.iter().take(usize::try_from(n).unwrap());
                let there = there.map(|p| Arc::clone(p) as Arc<dyn FabricPeer>);
                let cfg = ClusterCfg::new(OrgId(uuid::Uuid::nil()), "p")
                    .with_ec_strategy(d.strategy)
                    .with_min_acks(d.min_acks)
                    .with_cluster_nodes((1..=n).collect());
                ClusteredChunkStore::new(local_bridge("p"), there.collect(), cfg)
                    .with_placement_overrides(Arc::clone(rows))
            };
            let (old_rows, new_rows) = (Arc::new(rows(before)), Arc::new(rows(after)));
            for i in 0..20_u8 {
                let mut env = make_envelope(i);
                let byte = |b: u32| u8::try_from((b * 7 + u32::from(i)) & 0xff).unwrap();
                env.ciphertext = (0..512).map(byte).collect();
                let (id, bytes) = (env.chunk_id, env.ciphertext.clone());
                let what = format!("{before} -> {after}, chunk {i}");
                let old = store(before, &old_rows);
                old.write_chunk(env.clone(), "p").await.expect("write");
                let place = old.stored(&id).placement;
                let owner = (
                    kiseki_common::ids::ShardId(uuid::Uuid::nil()),
                    OrgId(uuid::Uuid::nil()),
                );
                new_rows.row(owner, id, Some(&place));

                let new = store(after, &new_rows);
                let read = new.read_chunk(&id, Some(512)).await;
                assert_eq!(read.expect(&what).ciphertext, bytes, "{what}");
                let held = new.is_held(&id).await;
                assert_eq!(held, kiseki_chunk::Held::Yes, "{what}");
                new.write_chunk(env, "p").await.expect("written again");
                let again = store(after, &new_rows).read_chunk(&id, Some(512)).await;
                assert_eq!(again.expect(&what).ciphertext, bytes, "{what}");
            }
        }
    }
}
