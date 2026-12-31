//! Shard topology — namespace-to-shard mapping and initial placement.
//!
//! ADR-033: initial shard topology, ratio-floor splits, persistent
//! namespace shard map. Gateway routing via `route_to_shard()`.
//!
//! Key types: `ShardRange`, `NamespaceShardMap`, `ShardTopologyConfig`.

use std::collections::HashMap;
use std::sync::RwLock;

use kiseki_common::ids::{NodeId, OrgId, ShardId};

use crate::error::ControlError;
use crate::shard_topology_kernel::{
    compute_initial_shards_u32, prefer_leader_candidate, ratio_floor_satisfied_milli,
    resolve_tenant_requested_shards,
};
use kiseki_common::locks::LockOrDie;
use kiseki_common::shard_range::key_in_shard_range_bytes32;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Cluster-wide shard topology parameters (ADR-033 §1).
#[derive(Clone, Debug)]
pub struct ShardTopologyConfig {
    /// Multiplier applied to active node count. Default: 3.
    pub multiplier: u32,
    /// Maximum shards per namespace. Default: 64.
    pub shard_cap: u32,
    /// Minimum shards per namespace. Default: 3.
    pub shard_floor: u32,
    /// Minimum shards-per-node ratio before auto-split fires. Default: 1.5.
    pub ratio_floor: f64,
}

impl ShardTopologyConfig {
    /// The ratio floor in thousandths, as the proven checks take it (`I-L11`).
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn ratio_floor_milli(&self) -> u32 {
        (self.ratio_floor.max(0.0) * 1000.0).round() as u32
    }
}

impl Default for ShardTopologyConfig {
    fn default() -> Self {
        Self {
            multiplier: 3,
            shard_cap: 64,
            shard_floor: 3,
            ratio_floor: 1.5,
        }
    }
}

/// Per-tenant shard bounds set by cluster admin (ADR-033 §1).
#[derive(Clone, Debug)]
pub struct TenantShardBounds {
    /// Minimum shards for this tenant.
    pub min_shards: u32,
    /// Maximum shards for this tenant.
    pub max_shards: u32,
}

// ---------------------------------------------------------------------------
// Domain types
// ---------------------------------------------------------------------------

/// Namespace lifecycle state during creation (ADV-033-1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NamespaceCreationState {
    /// Raft groups being formed.
    Creating,
    /// All shards healthy, map committed.
    Active,
}

/// A single shard's key range within a namespace (ADR-033 §4).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShardRange {
    /// Unique shard identifier.
    pub shard_id: ShardId,
    /// Inclusive lower bound of the 256-bit key range.
    pub range_start: [u8; 32],
    /// Exclusive upper bound of the 256-bit key range.
    pub range_end: [u8; 32],
    /// Best-effort leader placement (may be stale).
    pub leader_node: NodeId,
    /// The shard's Raft voters (ADR-026: 3, on distinct nodes), chosen by
    /// [`place_members`]. D28g.
    pub members: Vec<NodeId>,
}

/// Voters per log shard (ADR-026 §"Raft group configuration", I-N3's RF=3).
pub const SHARD_REPLICATION_FACTOR: usize = 3;

/// The voters of a shard whose leader is `leader` (D28g, ADR-026).
///
/// The leader, then the next nodes after it in `nodes`' order, wrapping, all
/// distinct, up to `rf`. With fewer than `rf` distinct nodes every node is a
/// member. Deterministic, so every replica computes the same set.
#[must_use]
pub fn place_members(leader: NodeId, nodes: &[NodeId], rf: usize) -> Vec<NodeId> {
    let mut members = vec![leader];
    let start = nodes.iter().position(|n| *n == leader).map_or(0, |i| i + 1);
    for k in 0..nodes.len() {
        if members.len() >= rf {
            break;
        }
        let n = nodes[(start + k) % nodes.len()];
        if !members.contains(&n) {
            members.push(n);
        }
    }
    members
}

/// Persistent namespace-to-shard mapping (ADR-033 §4).
#[derive(Clone, Debug)]
pub struct NamespaceShardMap {
    /// Namespace identifier.
    pub namespace_id: String,
    /// Owning tenant identifier.
    pub tenant_id: OrgId,
    /// Monotonically increasing version on every mutation.
    pub version: u64,
    /// Sorted by `range_start` — disjoint, covering full key space.
    pub shards: Vec<ShardRange>,
    /// Creation state (ADV-033-1).
    pub state: NamespaceCreationState,
}

// ---------------------------------------------------------------------------
// Topology computation
// ---------------------------------------------------------------------------

/// Compute the initial shard count for a new namespace (ADR-033 §1).
///
/// ```text
/// initial_shards = max(min(multiplier × node_count, shard_cap), shard_floor)
/// ```
#[must_use]
pub fn compute_initial_shards(config: &ShardTopologyConfig, active_node_count: u32) -> u32 {
    compute_initial_shards_u32(
        config.multiplier,
        active_node_count,
        config.shard_cap,
        config.shard_floor,
    )
}

/// Select the eligible node currently hosting the fewest shard leaders for a
/// namespace, breaking ties deterministically on lowest [`NodeId`] (`I-L12`).
#[must_use]
pub fn select_min_leader_node(candidates: &[(NodeId, u32)]) -> Option<NodeId> {
    let mut best: Option<(NodeId, u32)> = None;
    for &(cand_id, cand_count) in candidates {
        match best {
            None => best = Some((cand_id, cand_count)),
            Some((curr_id, curr_count)) => {
                if prefer_leader_candidate(curr_id.0, curr_count, cand_id.0, cand_count) {
                    best = Some((cand_id, cand_count));
                }
            }
        }
    }
    best.map(|(id, _)| id)
}

/// Compute disjoint shard ranges covering the full 256-bit key space.
///
/// Uniform subdivision: each shard gets `(2^256 - 1) / shard_count` width.
/// The last shard absorbs any remainder (its `range_end` is `[0xFF; 32]`).
#[must_use]
pub fn compute_shard_ranges(shard_count: u32, nodes: &[NodeId]) -> Vec<ShardRange> {
    assert!(shard_count > 0, "shard_count must be > 0");

    // We work with 256-bit integers represented as [u8; 32] big-endian.
    // For uniform subdivision, compute step = (2^256 - 1) / shard_count.
    // Simplified: we divide the 256-bit space uniformly.

    let mut ranges = Vec::with_capacity(shard_count as usize);

    for i in 0..shard_count {
        let range_start = range_point(i, shard_count);
        let range_end = if i == shard_count - 1 {
            [0xFF; 32]
        } else {
            range_point(i + 1, shard_count)
        };

        // Round-robin leader placement across available nodes.
        let leader = if nodes.is_empty() {
            NodeId(1)
        } else {
            nodes[i as usize % nodes.len()]
        };

        ranges.push(ShardRange {
            shard_id: ShardId(uuid::Uuid::new_v4()),
            range_start,
            range_end,
            leader_node: leader,
            members: place_members(leader, nodes, SHARD_REPLICATION_FACTOR),
        });
    }

    ranges
}

/// Compute the i-th subdivision point of the 256-bit key space.
///
/// Returns `(i * (2^256 / shard_count))` as `[u8; 32]` big-endian.
fn range_point(i: u32, shard_count: u32) -> [u8; 32] {
    if i == 0 {
        return [0u8; 32];
    }

    // We need to compute (i * 2^256) / shard_count in 256-bit arithmetic.
    // Since we don't have a bigint library, we'll use a simpler approach:
    // divide byte-by-byte with carry, computing (i / shard_count) * 2^256.

    // Start with numerator = i, shift left 256 bits, divide by shard_count.
    // This is equivalent to long division of (i << 256) / shard_count.
    let mut result = [0u8; 32];
    let mut remainder: u64 = u64::from(i);
    let divisor = u64::from(shard_count);

    for byte in &mut result {
        remainder <<= 8;
        // Safe: quotient is always <= 255 because remainder < divisor * 256.
        #[allow(clippy::cast_possible_truncation)]
        let q = (remainder / divisor) as u8;
        *byte = q;
        remainder %= divisor;
    }

    result
}

/// Route a hashed key to the correct shard (ADR-033 §5).
///
/// Binary search over sorted `ShardRange` list. O(log N) where N ≤ 64.
#[must_use]
pub fn route_to_shard(map: &NamespaceShardMap, hashed_key: &[u8; 32]) -> Option<ShardId> {
    // Shards are sorted by range_start. Find the last shard whose
    // range_start <= hashed_key.
    let idx = map
        .shards
        .partition_point(|s| s.range_start.as_slice() <= hashed_key.as_slice());

    if idx == 0 {
        return None;
    }

    let shard = &map.shards[idx - 1];
    // The same check as the shard's own log makes, and the cut (I-L17).
    key_in_shard_range_bytes32(hashed_key, &shard.range_start, &shard.range_end)
        .then_some(shard.shard_id)
}

/// Check whether the ratio floor is violated for a namespace and compute
/// how many shards are needed (ADR-033 §3).
///
/// Returns `Some(target_shards)` if splits are needed, `None` if ratio is satisfied.
#[must_use]
pub fn check_ratio_floor(
    config: &ShardTopologyConfig,
    current_shard_count: u32,
    active_node_count: u32,
) -> Option<u32> {
    if active_node_count == 0 {
        return None;
    }

    let floor = config.ratio_floor_milli();
    if ratio_floor_satisfied_milli(current_shard_count, active_node_count, floor) {
        return None;
    }

    // Safe: ratio_floor and node count are both small positive values.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let target = (config.ratio_floor * f64::from(active_node_count)).ceil() as u32;
    let capped = target.min(config.shard_cap);

    if capped > current_shard_count {
        Some(capped)
    } else {
        None
    }
}

/// Maximum concurrent ratio-floor splits allowed (ADR-033 §3, ADV-033-7).
#[must_use]
pub fn max_concurrent_splits(active_node_count: u32) -> u32 {
    (active_node_count / 5).max(1)
}

// ---------------------------------------------------------------------------
// Namespace shard map store
// ---------------------------------------------------------------------------

/// In-memory store for namespace shard maps.
///
/// In production this would be backed by the control plane Raft group (I-L15).
/// For @integration tests, this in-memory implementation is sufficient to
/// validate topology logic.
pub struct NamespaceShardMapStore {
    maps: RwLock<HashMap<String, NamespaceShardMap>>,
    /// Per-tenant shard bounds (cluster admin configuration).
    tenant_bounds: RwLock<HashMap<String, TenantShardBounds>>,
    /// Failure injection: if set, the N-th shard creation fails (ADV-033-1 testing).
    fail_at_shard: RwLock<Option<u32>>,
}

impl NamespaceShardMapStore {
    /// Create an empty namespace shard map store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            maps: RwLock::new(HashMap::new()),
            tenant_bounds: RwLock::new(HashMap::new()),
            fail_at_shard: RwLock::new(None),
        }
    }

    /// Inject a failure at the N-th shard during creation (1-indexed).
    /// Used for testing atomic rollback (ADV-033-1).
    pub fn inject_failure_at_shard(&self, shard_number: u32) {
        *self
            .fail_at_shard
            .write()
            .lock_or_die("shard_topology.unknown") = Some(shard_number);
    }

    /// Clear failure injection.
    pub fn clear_failure_injection(&self) {
        *self
            .fail_at_shard
            .write()
            .lock_or_die("shard_topology.unknown") = None;
    }

    /// Create a namespace with the computed shard topology.
    ///
    /// Returns the created `NamespaceShardMap` or an error if the namespace
    /// already exists or is currently being created.
    #[tracing::instrument(skip(self, config, active_nodes), fields(namespace = namespace_id, tenant = %tenant_id.0, requested_shards = requested_shards))]
    pub fn create_namespace(
        &self,
        namespace_id: &str,
        tenant_id: OrgId,
        config: &ShardTopologyConfig,
        active_nodes: &[NodeId],
        requested_shards: Option<u32>,
    ) -> Result<NamespaceShardMap, ControlError> {
        let mut maps = self.maps.write().lock_or_die("shard_topology.unknown");

        // ADV-033-1: reject concurrent creation.
        if let Some(existing) = maps.get(namespace_id) {
            if existing.state == NamespaceCreationState::Creating {
                return Err(ControlError::Rejected(
                    "namespace creation in progress".into(),
                ));
            }
            return Err(ControlError::AlreadyExists(format!(
                "namespace {namespace_id}"
            )));
        }

        // Determine shard count.
        let shard_count = if let Some(requested) = requested_shards {
            // Validate against tenant bounds if set.
            let bounds = self
                .tenant_bounds
                .read()
                .lock_or_die("shard_topology.unknown");
            if let Some(b) = bounds.get(&tenant_id.0.to_string()) {
                let resolved =
                    resolve_tenant_requested_shards(requested, b.min_shards, b.max_shards);
                if resolved == 0 && requested > b.max_shards {
                    return Err(ControlError::Rejected(format!(
                        "initial_shards exceeds tenant ceiling ({})",
                        b.max_shards
                    )));
                }
                resolved
            } else {
                requested
            }
        } else {
            compute_initial_shards(
                config,
                u32::try_from(active_nodes.len()).unwrap_or(u32::MAX),
            )
        };

        // ADV-033-1: failure injection — simulate partial Raft group failure.
        let fail_at = *self
            .fail_at_shard
            .read()
            .lock_or_die("shard_topology.unknown");
        if let Some(fail_shard) = fail_at {
            if fail_shard <= shard_count {
                return Err(ControlError::Rejected(format!(
                    "namespace creation failed: shard {fail_shard} did not reach quorum"
                )));
            }
        }

        let shards = compute_shard_ranges(shard_count, active_nodes);

        let map = NamespaceShardMap {
            namespace_id: namespace_id.to_owned(),
            tenant_id,
            version: 1,
            shards,
            state: NamespaceCreationState::Active,
        };

        maps.insert(namespace_id.to_owned(), map.clone());
        Ok(map)
    }

    /// Register a namespace with caller-supplied shard ranges.
    ///
    /// Unlike [`Self::create_namespace`] this does NOT generate fresh
    /// shard IDs — the caller provides exact `ShardRange` entries.
    /// Used by the control-plane state-machine apply hook so the
    /// gateway-readable `NamespaceShardMapStore` reflects the SAME
    /// shard IDs that the per-shard Raft groups were registered
    /// under. `create_namespace`'s `compute_shard_ranges` call would
    /// invent new UUIDs and the resulting routing would point at
    /// shards that don't exist locally — fail mode observed on the
    /// 2026-05-17 dev compose with the first-touch provisioner.
    ///
    /// Idempotent on `AlreadyExists` (returns `Err` with that
    /// variant so callers can downgrade it to a debug message).
    /// Replay through snapshot install is safe.
    pub fn register_namespace_with_shards(
        &self,
        namespace_id: &str,
        tenant_id: OrgId,
        shards: Vec<ShardRange>,
    ) -> Result<NamespaceShardMap, ControlError> {
        let mut maps = self.maps.write().lock_or_die("shard_topology.unknown");
        if let Some(existing) = maps.get(namespace_id) {
            if existing.state == NamespaceCreationState::Creating {
                return Err(ControlError::Rejected(
                    "namespace creation in progress".into(),
                ));
            }
            return Err(ControlError::AlreadyExists(format!(
                "namespace {namespace_id}"
            )));
        }
        let mut shards_sorted = shards;
        shards_sorted.sort_by_key(|s| s.range_start);
        let map = NamespaceShardMap {
            namespace_id: namespace_id.to_owned(),
            tenant_id,
            version: 1,
            shards: shards_sorted,
            state: NamespaceCreationState::Active,
        };
        maps.insert(namespace_id.to_owned(), map.clone());
        Ok(map)
    }

    /// The control plane recorded a split (I-L17): `source` keeps the keys
    /// below `midpoint`, and the new shard, with its leader and members, has
    /// the rest. Nothing changes if the map has the new shard already.
    pub fn record_split(
        &self,
        namespace_id: &str,
        source: ShardId,
        midpoint: [u8; 32],
        (new, leader_node, members): (ShardId, NodeId, Vec<NodeId>),
    ) {
        let mut maps = self.maps.write().lock_or_die("shard_topology.unknown");
        let Some(map) = maps.get_mut(namespace_id) else {
            return;
        };
        if map.shards.iter().any(|s| s.shard_id == new) {
            return;
        }
        let Some(at) = map.shards.iter().position(|s| s.shard_id == source) else {
            return;
        };
        let range_end = std::mem::replace(&mut map.shards[at].range_end, midpoint);
        let new = ShardRange {
            shard_id: new,
            range_start: midpoint,
            range_end,
            leader_node,
            members,
        };
        map.shards.insert(at + 1, new);
        map.version += 1;
    }

    /// The control plane recorded a merge (I-L14): `upper` has the keys of
    /// `lower` too, which leaves the map. Nothing changes if it has left.
    pub fn record_merge(&self, lower: ShardId, upper: ShardId) {
        let mut maps = self.maps.write().lock_or_die("shard_topology.unknown");
        for map in maps.values_mut() {
            let at = |id| map.shards.iter().position(|s| s.shard_id == id);
            let (Some(below), Some(above)) = (at(lower), at(upper)) else {
                continue;
            };
            map.shards[above].range_start = map.shards[below].range_start;
            map.shards.remove(below);
            map.version += 1;
        }
    }

    /// Take `map` from a snapshot of the control plane, unless this node has a
    /// newer one.
    pub fn install(&self, map: NamespaceShardMap) {
        let mut maps = self.maps.write().lock_or_die("shard_topology.unknown");
        let newer = |here: &NamespaceShardMap| here.version >= map.version;
        if !maps.get(&map.namespace_id).is_some_and(newer) {
            maps.insert(map.namespace_id.clone(), map);
        }
    }

    /// Get the shard map for a namespace, validating tenant authorization (ADV-033-9).
    pub fn get(
        &self,
        namespace_id: &str,
        caller_tenant: OrgId,
    ) -> Result<NamespaceShardMap, ControlError> {
        let maps = self.maps.read().lock_or_die("shard_topology.unknown");
        let map = maps
            .get(namespace_id)
            .ok_or_else(|| ControlError::NotFound(format!("namespace {namespace_id}")))?;

        if map.tenant_id != caller_tenant {
            return Err(ControlError::NotPermitted("PermissionDenied".into()));
        }

        Ok(map.clone())
    }

    /// Set per-tenant shard bounds (cluster admin operation).
    pub fn set_tenant_bounds(&self, tenant_id: &str, bounds: TenantShardBounds) {
        self.tenant_bounds
            .write()
            .lock_or_die("shard_topology.unknown")
            .insert(tenant_id.to_owned(), bounds);
    }

    /// Evaluate and execute ratio-floor splits for a namespace (ADR-033 §3).
    ///
    /// If the shards-per-node ratio is below `ratio_floor`, splits the
    /// largest shard(s) until the target count is reached (capped by `shard_cap`).
    /// Returns the new shard count, or `None` if no splits were needed.
    #[tracing::instrument(skip(self, config, active_nodes), fields(namespace = namespace_id, active_nodes = active_nodes.len()))]
    pub fn evaluate_ratio_floor(
        &self,
        namespace_id: &str,
        config: &ShardTopologyConfig,
        active_nodes: &[NodeId],
    ) -> Option<u32> {
        let mut maps = self.maps.write().lock_or_die("shard_topology.unknown");
        let map = maps.get_mut(namespace_id)?;

        let current = u32::try_from(map.shards.len()).unwrap_or(u32::MAX);
        let target = check_ratio_floor(
            config,
            current,
            u32::try_from(active_nodes.len()).unwrap_or(u32::MAX),
        )?;

        // Split shards until we reach the target.
        // Each split divides the largest shard's key range at its midpoint.
        while u32::try_from(map.shards.len()).unwrap_or(u32::MAX) < target {
            // Find the shard with the widest range (simplification: pick the first
            // shard that hasn't been split yet in this cycle, or the one with the
            // widest range).
            let split_idx = find_widest_shard(&map.shards);

            let old = map.shards.remove(split_idx);
            let midpoint = midpoint_256(&old.range_start, &old.range_end);

            // Leader placement: round-robin across active nodes.
            let new_leader_idx = map.shards.len() % active_nodes.len();
            let new_leader = active_nodes
                .get(new_leader_idx)
                .copied()
                .unwrap_or(NodeId(1));

            let left = ShardRange {
                shard_id: old.shard_id,
                range_start: old.range_start,
                range_end: midpoint,
                leader_node: old.leader_node,
                members: old.members.clone(),
            };
            let right = ShardRange {
                shard_id: ShardId(uuid::Uuid::new_v4()),
                range_start: midpoint,
                range_end: old.range_end,
                leader_node: new_leader,
                members: place_members(new_leader, active_nodes, SHARD_REPLICATION_FACTOR),
            };

            map.shards.push(left);
            map.shards.push(right);

            // Keep sorted by range_start.
            map.shards.sort_by_key(|s| s.range_start);
        }

        map.version += 1;
        Some(u32::try_from(map.shards.len()).unwrap_or(u32::MAX))
    }

    /// Get the current shard count for a namespace (unauthenticated, internal use).
    pub fn shard_count(&self, namespace_id: &str) -> Option<u32> {
        let maps = self.maps.read().lock_or_die("shard_topology.unknown");
        maps.get(namespace_id)
            .and_then(|m| u32::try_from(m.shards.len()).ok())
    }

    /// Check whether a namespace exists in the store (any state).
    pub fn namespace_exists(&self, namespace_id: &str) -> bool {
        self.maps
            .read()
            .lock_or_die("shard_topology.unknown")
            .contains_key(namespace_id)
    }

    /// The tenant that owns the namespace, if it is in the store.
    pub fn namespace_tenant(&self, namespace_id: &str) -> Option<OrgId> {
        self.maps
            .read()
            .lock_or_die("shard_topology.unknown")
            .get(namespace_id)
            .map(|m| m.tenant_id)
    }

    /// Create an alias: lookups for `alias` resolve to `target`.
    pub fn alias(&self, alias: &str, target: &str) {
        let maps = self.maps.read().lock_or_die("shard_topology.unknown");
        if let Some(map) = maps.get(target) {
            let aliased = map.clone();
            drop(maps);
            self.maps
                .write()
                .lock_or_die("shard_topology.unknown")
                .insert(alias.to_owned(), aliased);
        }
    }

    /// Insert a namespace in Creating state (for testing ADV-033-1).
    pub fn insert_creating(&self, namespace_id: &str, tenant_id: OrgId) {
        let map = NamespaceShardMap {
            namespace_id: namespace_id.to_owned(),
            tenant_id,
            version: 0,
            shards: Vec::new(),
            state: NamespaceCreationState::Creating,
        };
        self.maps
            .write()
            .lock_or_die("shard_topology.unknown")
            .insert(namespace_id.to_owned(), map);
    }
}

/// Find the shard with the widest key range.
fn find_widest_shard(shards: &[ShardRange]) -> usize {
    shards
        .iter()
        .enumerate()
        .max_by_key(|(_, s)| range_width(&s.range_start, &s.range_end))
        .map_or(0, |(i, _)| i)
}

/// Approximate range width for comparison (first 8 bytes as u64).
fn range_width(start: &[u8; 32], end: &[u8; 32]) -> u64 {
    let s = u64::from_be_bytes(
        start[..8]
            .try_into()
            .expect("byte slice has the exact fixed length required"),
    );
    let e = u64::from_be_bytes(
        end[..8]
            .try_into()
            .expect("byte slice has the exact fixed length required"),
    );
    e.saturating_sub(s)
}

/// Compute midpoint of two 256-bit values (big-endian).
fn midpoint_256(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let mut result = [0u8; 32];
    let mut carry: u16 = 0;

    // Add a + b byte-by-byte from LSB to MSB.
    let mut sum = [0u16; 32];
    for i in (0..32).rev() {
        let s = u16::from(a[i]) + u16::from(b[i]) + carry;
        sum[i] = s & 0xFF;
        carry = s >> 8;
    }

    // Divide by 2 (shift right by 1).
    let mut borrow: u16 = carry; // carry from addition becomes MSB
    for i in 0..32 {
        let val = (borrow << 8) | sum[i];
        // Safe: val >> 1 is at most 255 when inputs are bytes.
        #[allow(clippy::cast_possible_truncation)]
        let byte = (val >> 1) as u8;
        result[i] = byte;
        borrow = val & 1;
    }

    result
}

impl Default for NamespaceShardMapStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {

    /// D28g: 3 distinct voters starting at the leader, wrapping; fewer
    /// nodes than RF means every node; leaders spread across nodes.
    #[test]
    fn shard_members_are_three_distinct_nodes_from_the_leader() {
        let nodes: Vec<NodeId> = (1..=6).map(NodeId).collect();
        assert_eq!(
            place_members(NodeId(5), &nodes, 3),
            vec![NodeId(5), NodeId(6), NodeId(1)]
        );
        assert_eq!(
            place_members(NodeId(1), &nodes[..2], 3),
            vec![NodeId(1), NodeId(2)]
        );
        let ranges = compute_shard_ranges(6, &nodes);
        for r in &ranges {
            assert_eq!(r.members.len(), SHARD_REPLICATION_FACTOR);
            assert_eq!(r.members[0], r.leader_node);
            let mut m = r.members.clone();
            m.dedup();
            assert_eq!(m.len(), 3, "distinct");
        }
        // They lead in turn.
        let leaders = ranges.iter().map(|r| r.leader_node);
        let in_turn = nodes.iter().copied().cycle().take(6);
        assert!(leaders.eq(in_turn), "{ranges:?}");
    }

    use super::*;

    /// I-L17: the router answers a shard only for a key in that shard's own
    /// range, also when the map does not cover the key.
    #[test]
    fn a_key_in_no_shards_range_is_not_routed() {
        let mut shards = compute_shard_ranges(2, &[NodeId(1)]);
        shards[0].range_end = [0x10; 32];
        let map = NamespaceShardMap {
            namespace_id: "ns".to_owned(),
            tenant_id: OrgId(uuid::Uuid::nil()),
            version: 1,
            shards,
            state: NamespaceCreationState::Active,
        };
        assert_eq!(
            route_to_shard(&map, &[0x0F; 32]),
            Some(map.shards[0].shard_id)
        );
        assert_eq!(route_to_shard(&map, &[0x10; 32]), None);
        assert_eq!(
            route_to_shard(&map, &[0xFF; 32]),
            Some(map.shards[1].shard_id)
        );
    }

    /// `route_to_shard` picks a candidate from the map and then asks
    /// `kiseki_common::shard_range::key_in_shard_range_bytes32`, as the
    /// shard's own log does. The candidate must be the right one on every
    /// shard of a real computed topology, or a key the router
    /// sends to a shard will be refused by that shard's own append
    /// pre-check -- a write that fails with no correct destination.
    ///
    /// This is the drift guard for I-L15. It sweeps every shard count that
    /// `compute_shard_ranges` is used with, and for each shard probes its
    /// boundaries rather than its interior, because the boundaries are where
    /// the two forms could differ.
    #[test]
    fn scenario_router_and_replica_range_check_agree_on_every_boundary() {
        let nodes: Vec<NodeId> = (1..=3).map(NodeId).collect();
        for shard_count in [1u32, 2, 3, 4, 7, 9, 16, 64] {
            let ranges = compute_shard_ranges(shard_count, &nodes);
            let map = NamespaceShardMap {
                namespace_id: "ns-il15".to_owned(),
                tenant_id: OrgId(uuid::Uuid::nil()),
                version: 1,
                shards: ranges.clone(),
                state: NamespaceCreationState::Active,
            };

            for (idx, shard) in ranges.iter().enumerate() {
                // Probe keys: the inclusive start, one below the start, and
                // the exclusive end.
                let mut below = shard.range_start;
                let mut borrowed = false;
                for byte in below.iter_mut().rev() {
                    if *byte > 0 {
                        *byte -= 1;
                        borrowed = true;
                        break;
                    }
                    *byte = 0xFF;
                }

                let mut probes = vec![(shard.range_start, true)];
                if borrowed && idx > 0 {
                    probes.push((below, false));
                }
                // The end belongs to the *next* shard, unless this is the
                // final shard, which absorbs the tail.
                probes.push((shard.range_end, idx + 1 == ranges.len()));

                for (key, expected_in_range) in probes {
                    let replica =
                        key_in_shard_range_bytes32(&key, &shard.range_start, &shard.range_end);
                    assert_eq!(
                        replica,
                        expected_in_range,
                        "replica check disagreed for shard {idx}/{shard_count} on key \
                         {:02x?}..",
                        &key[..4],
                    );
                    // And the router must send an in-range key to this very
                    // shard, so the append would be accepted where it lands.
                    if replica {
                        assert_eq!(
                            route_to_shard(&map, &key),
                            Some(shard.shard_id),
                            "router sent a key to a different shard than the one \
                             whose replica check accepts it ({idx}/{shard_count})",
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn compute_initial_shards_default_3_nodes() {
        let config = ShardTopologyConfig::default();
        assert_eq!(compute_initial_shards(&config, 3), 9);
    }

    #[test]
    fn compute_initial_shards_cap() {
        let config = ShardTopologyConfig::default();
        // 100 nodes: 3 * 100 = 300, max(min(300, 64), 3) = 64
        assert_eq!(compute_initial_shards(&config, 100), 64);
    }

    #[test]
    fn shard_ranges_cover_full_keyspace() {
        let nodes = vec![NodeId(1), NodeId(2), NodeId(3)];
        let ranges = compute_shard_ranges(9, &nodes);
        assert_eq!(ranges.len(), 9);

        // First range starts at 0x00..00.
        assert_eq!(ranges[0].range_start, [0u8; 32]);
        // Last range ends at 0xFF..FF.
        assert_eq!(ranges[8].range_end, [0xFF; 32]);

        // Ranges are contiguous: each range_end == next range_start.
        for i in 0..8 {
            assert_eq!(
                ranges[i].range_end,
                ranges[i + 1].range_start,
                "gap between range {i} and {}",
                i + 1
            );
        }
    }

    #[test]
    fn route_to_shard_finds_correct_shard() {
        let nodes = vec![NodeId(1), NodeId(2), NodeId(3)];
        let shards = compute_shard_ranges(3, &nodes);
        let map = NamespaceShardMap {
            namespace_id: "test".into(),
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            version: 1,
            shards,
            state: NamespaceCreationState::Active,
        };

        // Key 0x00..00 should be in shard 0.
        let key_low = [0u8; 32];
        assert_eq!(route_to_shard(&map, &key_low), Some(map.shards[0].shard_id));

        // Key 0xFF..FF should be in the last shard.
        let key_high = [0xFF; 32];
        assert_eq!(
            route_to_shard(&map, &key_high),
            Some(map.shards[2].shard_id)
        );
    }

    #[test]
    fn ratio_floor_violated() {
        let config = ShardTopologyConfig::default();
        // 9 shards, 7 nodes: ratio = 1.29, floor = 1.5 → violated
        let result = check_ratio_floor(&config, 9, 7);
        assert_eq!(result, Some(11)); // ceil(1.5 * 7) = 11
    }

    #[test]
    fn ratio_floor_satisfied() {
        let config = ShardTopologyConfig::default();
        // 9 shards, 4 nodes: ratio = 2.25, floor = 1.5 → satisfied
        assert_eq!(check_ratio_floor(&config, 9, 4), None);
    }

    #[test]
    fn ratio_floor_respects_cap() {
        let config = ShardTopologyConfig::default();
        // 9 shards, 50 nodes: ratio = 0.18, target = ceil(1.5*50) = 75, cap = 64
        let result = check_ratio_floor(&config, 9, 50);
        assert_eq!(result, Some(64));
    }

    #[test]
    fn max_concurrent_splits_formula() {
        assert_eq!(max_concurrent_splits(3), 1); // max(1, 3/5) = 1
        assert_eq!(max_concurrent_splits(10), 2); // max(1, 10/5) = 2
        assert_eq!(max_concurrent_splits(50), 10); // max(1, 50/5) = 10
    }
}
