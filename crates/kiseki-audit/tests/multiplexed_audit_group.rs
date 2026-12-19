//! D29a-i: the audit group runs on each node's multiplexed Raft listener
//! (ADR-041) and replicates every record to every member, so a record
//! survives the loss of the node that wrote it (I-A1: "same durability
//! guarantees as the Log").

use std::collections::BTreeMap;
use std::time::Duration;

use kiseki_audit::raft::OpenRaftAuditStore;
use kiseki_raft::tcp_transport::RaftRpcListener;

fn find_ports(n: usize) -> Vec<u16> {
    (0..n)
        .map(|_| {
            std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .map(|a| a.port())
                .expect("a free local port")
        })
        .collect()
}

/// Append through whichever member leads. Followers refuse until
/// forwarding lands (D29a-iii), so try each in turn until one accepts.
async fn append_via_leader(stores: &[OpenRaftAuditStore], description: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        for s in stores {
            if s.append_event("AdminAction", "CN=ops", None, description)
                .await
                .is_ok()
            {
                return;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no member accepted the append"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn wait_for_count(store: &OpenRaftAuditStore, n: u64) -> u64 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let c = store.event_count().await;
        if c >= n || tokio::time::Instant::now() >= deadline {
            return c;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_audit_record_reaches_every_member_over_the_shared_listener() {
    let ports = find_ports(3);
    let peers: BTreeMap<u64, String> = ports
        .iter()
        .enumerate()
        .map(|(i, p)| ((i + 1) as u64, format!("127.0.0.1:{p}")))
        .collect();
    let mut registries = Vec::new();
    for p in &ports {
        let listener = RaftRpcListener::new(format!("127.0.0.1:{p}"), None);
        registries.push(listener.registry());
        tokio::spawn(async move {
            let _ = listener.run().await;
        });
    }
    let mut stores = Vec::new();
    for (i, registry) in registries.iter().enumerate() {
        stores.push(
            OpenRaftAuditStore::open((i + 1) as u64, &peers, None, Some(registry))
                .await
                .expect("open"),
        );
    }
    append_via_leader(&stores, "pool primary modified").await;
    for (i, s) in stores.iter().enumerate() {
        assert_eq!(
            wait_for_count(s, 1).await,
            1,
            "member {} holds the replicated record",
            i + 1
        );
    }
}
