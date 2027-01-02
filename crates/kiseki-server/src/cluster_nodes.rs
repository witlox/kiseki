//! The nodes this process was given, and where each of their services is.

use kiseki_common::cluster_nodes::{ClusterNodes, NodeAddresses};

use crate::config::{admin_forward_peers, ServerConfig};
use crate::runtime;

/// The nodes of `KISEKI_RAFT_PEERS`, each with all its addresses, as the settings say them or as
/// they follow from its Raft address. `data_addrs`: `KISEKI_PEER_DATA_ADDRS`.
///
/// # Errors
/// This node has a management listener, and the settings do not say where that of another is.
pub(crate) fn as_set(
    cfg: &ServerConfig,
    data_addrs: &[(u64, String)],
) -> Result<ClusterNodes, String> {
    let set = cfg.peers_as_set_at_start();
    let data_port = cfg.data_addr.port();
    let admin = admin_forward_peers(
        cfg.mgmt_addr,
        &cfg.mgmt_peers,
        &cfg.fabric_peers,
        set,
        cfg.node_id,
        data_port,
    )?;
    for (name, others) in [
        ("KISEKI_FABRIC_PEERS", &cfg.fabric_peers[..]),
        ("KISEKI_MGMT_PEERS", &cfg.mgmt_peers),
        ("KISEKI_DS_PEERS", &cfg.ds_peers),
        ("KISEKI_PEER_DATA_ADDRS", data_addrs),
    ] {
        let unknown = strangers(others, set);
        if !unknown.is_empty() {
            tracing::warn!(
                setting = name,
                nodes = ?unknown,
                "names nodes that KISEKI_RAFT_PEERS does not; they are not used"
            );
        }
    }
    let ds = runtime::compute_storage_ds_by_node(&cfg.ds_peers, set, cfg.ds_addr);
    let s3 = runtime::compute_s3_peer_addrs(set, cfg.s3_addr);
    let of = |all: &[(u64, String)], node| {
        let its = all.iter().find(|(id, _)| *id == node);
        its.map(|(_, addr)| addr.clone())
    };
    let at = |(id, raft): &(u64, String)| {
        let derived = runtime::fabric_addr_from_raft_peer(raft, data_port);
        let at = NodeAddresses {
            admin: of(&admin, *id),
            data: if data_addrs.is_empty() {
                Some(derived.clone())
            } else {
                of(data_addrs, *id)
            },
            fabric: Some(of(&cfg.fabric_peers, *id).unwrap_or(derived)),
            s3: s3.get(id).cloned(),
            ds: ds.get(id).cloned(),
            metrics: Some(runtime::metrics_of_raft_peer(raft, cfg.metrics_addr)),
            raft: raft.clone(),
        };
        (*id, at)
    };
    Ok(ClusterNodes::new(set.iter().map(at).collect()))
}

/// Where a chunk is that the index of other places (`PlacementOverrides`) does not name. That
/// index was made with this rule and is empty for what fits it, so the rule stays as it was when
/// the process started, whatever nodes come and go: the next start makes both anew.
pub(crate) fn places_as_at_start(
    nodes: &ClusterNodes,
) -> impl Fn(&kiseki_common::ids::ChunkId) -> Vec<u64> + Send + Sync + 'static {
    let at_start = kiseki_chunk_cluster::ForNew::now(nodes);
    move |chunk| at_start.place(chunk)
}

/// Those of `named` that are not among `set`.
fn strangers(named: &[(u64, String)], set: &[(u64, String)]) -> Vec<u64> {
    let ids = named.iter().map(|(id, _)| *id);
    ids.filter(|id| !set.iter().any(|(known, _)| known == id))
        .collect()
}

/// For tests: nodes of which these addresses are set by `put`, and no others.
#[cfg(test)]
pub(crate) fn with(
    addresses: impl IntoIterator<Item = (u64, String)>,
    put: fn(&mut NodeAddresses, String),
) -> std::collections::BTreeMap<u64, NodeAddresses> {
    let one = |(id, addr)| {
        let mut at = NodeAddresses::default();
        put(&mut at, addr);
        (id, at)
    };
    addresses.into_iter().map(one).collect()
}

/// For tests: nodes that answer admin calls there.
#[cfg(test)]
pub(crate) fn answering(admin: impl IntoIterator<Item = (u64, String)>) -> ClusterNodes {
    ClusterNodes::new(with(admin, |at, addr| at.admin = Some(addr)))
}

/// For tests: nodes with these numbers, and no addresses.
#[cfg(test)]
pub(crate) fn numbered(ids: impl IntoIterator<Item = u64>) -> ClusterNodes {
    let ids = ids.into_iter().map(|id| (id, String::new()));
    ClusterNodes::new(with(ids, |_, _| {}))
}

#[cfg(test)]
mod tests {
    use kiseki_chunk_cluster::ForNew;
    use kiseki_common::ids::ChunkId;
    use kiseki_common::placement_overrides::PlacementOverrides;

    use super::*;

    fn given(all: &[(u64, &str)]) -> Vec<(u64, String)> {
        let all = all.iter().map(|(id, addr)| (*id, (*addr).to_owned()));
        all.collect()
    }

    /// Where nothing else is said, a node serves each thing at the port where this one does.
    #[test]
    fn an_address_that_is_not_set_follows_from_the_raft_address() {
        let mut cfg = ServerConfig::of_nodes(&[(1, "n1:9300"), (2, "n2:9300")]);
        cfg.data_addr = "0.0.0.0:9100".parse().unwrap();
        cfg.s3_addr = "0.0.0.0:9000".parse().unwrap();
        cfg.metrics_addr = "0.0.0.0:9090".parse().unwrap();
        cfg.ds_addr = None;
        let nodes = as_set(&cfg, &[]).unwrap().who_can_have();
        assert_eq!(nodes.ids(), [1, 2]);
        let expected = NodeAddresses {
            raft: "n2:9300".into(),
            admin: Some("n2:9100".to_owned()),
            data: Some("n2:9100".to_owned()),
            fabric: Some("n2:9100".to_owned()),
            s3: Some("n2:9000".to_owned()),
            ds: Some("n2:2052".to_owned()),
            metrics: Some("n2:9090".to_owned()),
        };
        assert_eq!(nodes.get(2), Some(&expected));
    }

    /// A list that is set says it alone. One that names a stranger makes no node of it.
    #[test]
    fn an_address_that_is_set_counts() {
        let mut cfg = ServerConfig::of_nodes(&[(1, "n1:9300"), (2, "n2:9300")]);
        cfg.data_addr = "0.0.0.0:9100".parse().unwrap();
        cfg.fabric_peers = given(&[(2, "f2:1"), (9, "f9:1")]);
        cfg.ds_peers = given(&[(2, "d2:1")]);
        let nodes = as_set(&cfg, &given(&[(2, "a2:1")])).unwrap();
        let nodes = nodes.who_can_have();
        assert_eq!(nodes.ids(), [1, 2]);
        let two = nodes.get(2).unwrap();
        let fabric = [&two.fabric, &two.admin, &two.data, &two.ds];
        let set = ["f2:1", "f2:1", "a2:1", "d2:1"].map(|addr| Some(addr.to_owned()));
        assert_eq!(fabric.map(Clone::clone), set);
        let one = nodes.get(1).unwrap();
        assert_eq!(
            (&one.fabric, &one.admin),
            (&Some("n1:9100".to_owned()), &Some("n1:9100".to_owned()))
        );
        assert_eq!((&one.data, &one.ds), (&None, &None));
        assert_eq!(
            strangers(&cfg.fabric_peers, cfg.peers_as_set_at_start()),
            [9]
        );
        // D38b S1: with a management listener, the addresses of those of the others are needed.
        cfg.mgmt_addr = Some("0.0.0.0:9200".parse().unwrap());
        cfg.node_id = 1;
        assert!(as_set(&cfg, &[]).is_err());
        cfg.mgmt_peers = given(&[(2, "m2:1")]);
        let nodes = as_set(&cfg, &[]).unwrap().who_can_have();
        assert_eq!(nodes.get(2).unwrap().admin, Some("m2:1".to_owned()));
    }

    /// `I-L5`: what the index of other places leaves out is found by the rule that it was made
    /// with. A sixth node changes where a new chunk goes, and not where an old one is.
    #[test]
    fn the_rule_beside_the_index_stays_as_it_was_at_the_start() {
        let nodes = numbered(1..=5);
        let rows = PlacementOverrides::beside(places_as_at_start(&nodes));
        let chunk = ChunkId([7; 32]);
        let before = rows.computed(&chunk);
        assert_eq!(before.len(), 3);
        nodes.replace((1..=6).map(|id| (id, NodeAddresses::default())).collect());
        assert_eq!(rows.computed(&chunk), before);
        assert_eq!(ForNew::now(&nodes).place(&chunk).len(), 6);
    }
}
