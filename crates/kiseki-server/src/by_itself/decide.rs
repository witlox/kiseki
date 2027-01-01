//! Which shards are to be split (`I-L6`, `I-L11`; ADR-033 §3b). Only what one node can tell from
//! its own copy; what the others have to say is asked afterwards.

use kiseki_common::ids::ShardId;
use kiseki_control::shard_topology::{check_ratio_floor, ShardTopologyConfig};
use kiseki_log::split_merge_kernel::should_split_3d;

use crate::cluster_control::by_itself::{SplitLimits, TOO_LARGE};

/// These many shards the splits for the nodes may bring the cluster to, and a tenant. Each has
/// two databases on every node.
pub(super) const OF_CLUSTER: usize = 256;
pub(super) const OF_TENANT: usize = 128;

/// What a shard is split for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Why {
    Objects,
    Bytes,
    Writes,
    /// The namespace has too few shards for the nodes.
    Nodes,
}

impl Why {
    pub(super) const ALL: [Self; 4] = [Self::Objects, Self::Bytes, Self::Writes, Self::Nodes];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Objects => "objects",
            Self::Bytes => "bytes",
            Self::Writes => "writes",
            Self::Nodes => "nodes",
        }
    }
}

/// Why a shard is not split all the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Held {
    /// It was split a short time ago, or that was given up.
    Waits,
    Maintenance,
    TooLarge,
    /// The namespace has as many shards as it may.
    OfNamespace,
    OfTenant,
    OfCluster,
    /// Renames would fail afterwards.
    Files,
    /// A voter drains.
    Drains,
    /// A voter on a slow disk is to give up its vote first.
    Votes,
    /// The shard has no leader.
    NoLeader,
    /// A node has no room, or does not answer.
    Node,
}

impl Held {
    pub(super) const ALL: [Self; 11] = [
        Self::Waits,
        Self::Maintenance,
        Self::TooLarge,
        Self::OfNamespace,
        Self::OfTenant,
        Self::OfCluster,
        Self::Files,
        Self::Drains,
        Self::Votes,
        Self::NoLeader,
        Self::Node,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Waits => "waits",
            Self::Maintenance => "maintenance",
            Self::TooLarge => "too_large",
            Self::OfNamespace => "shards_of_namespace",
            Self::OfTenant => "shards_of_tenant",
            Self::OfCluster => "shards_of_cluster",
            Self::Files => "file_system",
            Self::Drains => "voter_drains",
            Self::Votes => "votes_move",
            Self::NoLeader => "no_leader",
            Self::Node => "node",
        }
    }
}

/// One shard of a namespace.
#[derive(Clone, Copy, Debug)]
pub(super) struct Of {
    pub(super) shard: ShardId,
    /// Of all keys, in parts of 2^64.
    pub(super) keys: u64,
    /// What its log takes in a second, if that is known.
    pub(super) writes: Option<u64>,
    /// A split or a merge of it is reserved, or it takes the counts of another one.
    pub(super) is_busy: bool,
    /// A split of it is reserved: the new shard is not in the map yet.
    pub(super) is_split: bool,
    pub(super) in_maintenance: bool,
    /// Whether it is left alone: for a busy log, and for everything.
    pub(super) waits: (bool, bool),
}

/// A namespace that is in a map.
#[derive(Clone, Debug, Default)]
pub(super) struct OfNamespace {
    pub(super) shards: Vec<Of>,
    /// All that it has.
    pub(super) objects: u64,
    pub(super) bytes: u64,
    /// The shards of its tenant, also those that a merge has left open.
    pub(super) of_tenant: usize,
}

/// The cluster.
#[derive(Clone, Copy, Debug)]
pub(super) struct Cluster {
    pub(super) limits: SplitLimits,
    /// Those that take shards.
    pub(super) nodes: u32,
    /// All shards, as in [`OfNamespace::of_tenant`].
    pub(super) shards: usize,
    /// By how much every limit is smaller. More than one in tests only.
    pub(super) smaller: u64,
}

/// A shard that is to be split, why, and what is against it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Found {
    pub(super) shard: ShardId,
    pub(super) why: Why,
    pub(super) held: Option<Held>,
}

/// What there is to split in a namespace: first what is at a ceiling, then the widest ones,
/// if the nodes need more shards.
pub(super) fn find(of: &OfNamespace, cluster: &Cluster) -> Vec<Found> {
    let config = ShardTopologyConfig::default();
    let limits = cluster.limits;
    let least = |limit: u64| (limit / cluster.smaller.max(1)).max(1);
    // Those that are on their way count: they are not in the map yet. A merge brings none.
    let on_their_way = of.shards.iter().filter(|s| s.is_split).count();
    let is_full = of.shards.len() + on_their_way >= config.shard_cap as usize;
    let mut found = Vec::new();
    for shard in of.shards.iter().filter(|s| !s.is_busy) {
        let part = |all: u64| part_of(all, shard.keys);
        let (objects, bytes) = (part(of.objects), part(of.bytes));
        // One name that is always written to makes one of the halves as busy as before.
        let writes = shard.writes.filter(|_| !shard.waits.0).unwrap_or(0);
        let (max, max_bytes) = (least(limits.objects), least(limits.bytes));
        let max_writes = least(limits.writes);
        if !should_split_3d(objects, max, bytes, max_bytes, writes, max_writes) {
            continue;
        }
        let why = if objects >= max {
            Why::Objects
        } else if bytes >= max_bytes {
            Why::Bytes
        } else {
            Why::Writes
        };
        let held = held(shard)
            .or((objects > least(TOO_LARGE)).then_some(Held::TooLarge))
            .or(is_full.then_some(Held::OfNamespace));
        let shard = shard.shard;
        found.push(Found { shard, why, held });
    }
    if of.objects < least(limits.floor_from) {
        return found;
    }
    let shards = of.shards.len() + on_their_way + found.iter().filter(|f| f.held.is_none()).count();
    let wanted = u32::try_from(shards).ok();
    let wanted = wanted.and_then(|now| Some(check_ratio_floor(&config, now, cluster.nodes)? - now));
    let is_found = |shard: ShardId| found.iter().any(|f| f.shard == shard);
    let mut widest: Vec<&Of> = of.shards.iter().filter(|s| !s.is_busy).collect();
    widest.retain(|s| !is_found(s.shard));
    widest.sort_by_key(|s| (std::cmp::Reverse(s.keys), s.shard.0));
    for (more, shard) in (0..wanted.unwrap_or(0) as usize).zip(widest) {
        let too_many = if of.of_tenant + more >= OF_TENANT {
            Some(Held::OfTenant)
        } else {
            (cluster.shards + more >= OF_CLUSTER).then_some(Held::OfCluster)
        };
        let objects = part_of(of.objects, shard.keys);
        let held = held(shard)
            .or((objects > least(TOO_LARGE)).then_some(Held::TooLarge))
            .or(too_many);
        let (shard, why) = (shard.shard, Why::Nodes);
        found.push(Found { shard, why, held });
    }
    found
}

fn held(shard: &Of) -> Option<Held> {
    if shard.in_maintenance {
        Some(Held::Maintenance)
    } else {
        shard.waits.1.then_some(Held::Waits)
    }
}

/// The part of `all` that has these keys: names are spread evenly over them.
pub(super) fn part_of(all: u64, keys: u64) -> u64 {
    let part = (u128::from(all) * (u128::from(keys) + 1)) >> 64;
    u64::try_from(part).unwrap_or(u64::MAX)
}

/// How many keys there are from `start` up to `end`, as [`Of::keys`].
pub(super) fn keys(start: &[u8; 32], end: &[u8; 32]) -> u64 {
    let first = |key: &[u8; 32]| u64::from_be_bytes(std::array::from_fn(|n| key[n]));
    first(end).saturating_sub(first(start))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: u64 = u64::MAX;

    fn shard(n: u128) -> ShardId {
        ShardId(uuid::Uuid::from_u128(n))
    }

    fn of(n: u128, keys: u64) -> Of {
        Of {
            shard: shard(n),
            keys,
            writes: None,
            is_busy: false,
            is_split: false,
            in_maintenance: false,
            waits: (false, false),
        }
    }

    fn cluster(nodes: u32) -> Cluster {
        Cluster {
            limits: SplitLimits::default(),
            nodes,
            shards: 1,
            smaller: 1,
        }
    }

    fn namespace(shards: Vec<Of>, objects: u64, bytes: u64) -> OfNamespace {
        let of_tenant = shards.len();
        OfNamespace {
            shards,
            objects,
            bytes,
            of_tenant,
        }
    }

    fn say(found: &[Found]) -> Vec<(u128, Why, Option<Held>)> {
        let say = |f: &Found| (f.shard.0.as_u128(), f.why, f.held);
        found.iter().map(say).collect()
    }

    #[test]
    fn each_ceiling_is_one_of_its_own() {
        let one = |objects, bytes, writes| {
            let mut only = of(1, ALL);
            only.writes = writes;
            say(&find(&namespace(vec![only], objects, bytes), &cluster(1)))
        };
        assert_eq!(one(99_999, (10 << 30) - 1, Some((8 << 20) - 1)), []);
        assert_eq!(one(1_000_000, 0, None), [(1, Why::Objects, None)]);
        assert_eq!(one(0, 10 << 30, None), [(1, Why::Bytes, None)]);
        assert_eq!(one(0, 0, Some(8 << 20)), [(1, Why::Writes, None)]);
        assert_eq!(one(0, 0, None), []);
        let too_large = Some(Held::TooLarge);
        assert_eq!(one(4_000_000, 0, None), [(1, Why::Objects, None)]);
        assert_eq!(one(4_000_001, 0, None), [(1, Why::Objects, too_large)]);
    }

    /// The rows of the other half are not counted, though they may not have moved yet.
    #[test]
    fn a_shard_has_its_part_of_the_rows() {
        let half = 1 << 63;
        let two = || vec![of(1, half - 1), of(2, half - 1)];
        let found = |shards, objects| say(&find(&namespace(shards, objects, 0), &cluster(1)));
        assert_eq!(found(two(), 1_999_999), []);
        assert_eq!(found(two(), 2_000_000).len(), 2);
        let uneven = vec![of(1, half - 1), of(2, half / 2 - 1), of(3, half / 2 - 1)];
        assert_eq!(found(uneven, 2_000_000), [(1, Why::Objects, None)]);
        assert_eq!(keys(&[0; 32], &[0xff; 32]), ALL);
        let mut middle = [0; 32];
        middle[0] = 0x80;
        assert_eq!(keys(&middle, &[0xff; 32]), half - 1);
        assert_eq!(keys(&[0; 32], &middle), half);
    }

    #[test]
    fn a_shard_is_left_alone() {
        let found = |change: &dyn Fn(&mut Of), objects| {
            let mut only = of(1, ALL);
            only.writes = Some(u64::MAX);
            change(&mut only);
            say(&find(&namespace(vec![only], objects, 0), &cluster(1)))
        };
        assert_eq!(found(&|_| {}, 0), [(1, Why::Writes, None)]);
        assert_eq!(found(&|s| s.is_busy = true, 1_000_000), []);
        let waits: &dyn Fn(&mut Of) = &|s| s.waits = (true, false);
        assert_eq!(found(waits, 0), [], "for a busy log only");
        assert_eq!(found(waits, 1_000_000), [(1, Why::Objects, None)]);
        let all: &dyn Fn(&mut Of) = &|s| s.waits = (true, true);
        assert_eq!(found(all, 0), []);
        assert_eq!(
            found(all, 1_000_000),
            [(1, Why::Objects, Some(Held::Waits))]
        );
        let kept: &dyn Fn(&mut Of) = &|s| s.in_maintenance = true;
        assert_eq!(found(kept, 0), [(1, Why::Writes, Some(Held::Maintenance))]);
        // No more than 64, also at a ceiling.
        let many = |count: u64| {
            let shards = (0..count).map(|n| of(u128::from(n), ALL / count)).collect();
            find(&namespace(shards, 1_000_001 * count, 0), &cluster(1))
        };
        assert!(many(63).iter().all(|f| f.held.is_none()));
        let held = many(64);
        assert_eq!(held.len(), 64);
        assert!(held.iter().all(|f| f.held == Some(Held::OfNamespace)));
        // One that is on its way counts.
        let mut shards: Vec<Of> = (0..63).map(|n| of(n, ALL / 63)).collect();
        shards[0].is_busy = true;
        let found = |shards| find(&namespace(shards, 1_000_001 * 63, 0), &cluster(1));
        // A merge brings none.
        let merged = found(shards.clone());
        assert_eq!(merged.len(), 62);
        assert!(merged.iter().all(|f| f.held.is_none()));
        shards[0].is_split = true;
        let split = found(shards);
        assert_eq!(split.len(), 62);
        assert!(split.iter().all(|f| f.held == Some(Held::OfNamespace)));
    }

    /// `I-L11`: three shards for two nodes, and none for a small namespace.
    #[test]
    fn more_nodes_need_more_shards() {
        let found = |shards: Vec<Of>, objects, nodes| {
            say(&find(&namespace(shards, objects, 0), &cluster(nodes)))
        };
        let part = ALL / 8;
        assert_eq!(found(vec![of(1, ALL)], 99_999, 10), []);
        assert_eq!(
            found(vec![of(1, ALL)], 100_000, 10),
            [(1, Why::Nodes, None)]
        );
        // Five for three nodes: the widest first, then the lowest id.
        let mut three = vec![of(5, part), of(4, part * 2), of(3, part * 2)];
        let two = [(3, Why::Nodes, None), (4, Why::Nodes, None)];
        assert_eq!(found(three.clone(), 100_000, 3), two);
        // One that is on its way counts, and so does one for a ceiling.
        three[1].is_busy = true;
        // If it is a split.
        let others = [(3, Why::Nodes, None), (5, Why::Nodes, None)];
        assert_eq!(found(three.clone(), 100_000, 3), others);
        three[1].is_split = true;
        assert_eq!(found(three.clone(), 100_000, 3), [(3, Why::Nodes, None)]);
        three[0].writes = Some(u64::MAX);
        assert_eq!(found(three.clone(), 100_000, 3), [(5, Why::Writes, None)]);
        three[0].waits = (true, true);
        three[0].writes = None;
        three[2].is_busy = true;
        three[2].is_split = true;
        assert_eq!(found(three, 100_000, 3), []);
        let five = (0..5).map(|n| of(n, part)).collect();
        assert_eq!(found(five, 100_000, 3), []);
    }

    /// 256 in the cluster and 128 for a tenant.
    #[test]
    fn shards_for_the_nodes_have_a_limit() {
        let found = |of_tenant, shards| {
            let mut namespace = namespace(vec![of(1, ALL / 2), of(2, ALL / 2)], 100_000, 0);
            namespace.of_tenant = of_tenant;
            let cluster = Cluster {
                shards,
                ..cluster(100)
            };
            let found = find(&namespace, &cluster);
            found.iter().map(|f| f.held).collect::<Vec<_>>()
        };
        assert_eq!(found(126, 254), [None, None]);
        assert_eq!(found(127, 254), [None, Some(Held::OfTenant)]);
        assert_eq!(found(126, 255), [None, Some(Held::OfCluster)]);
        // Not for a ceiling.
        let mut namespace = namespace(vec![of(1, ALL)], 1_000_000, 0);
        namespace.of_tenant = 1000;
        let cluster = Cluster {
            shards: 1000,
            ..cluster(100)
        };
        assert_eq!(say(&find(&namespace, &cluster)), [(1, Why::Objects, None)]);
    }
}
