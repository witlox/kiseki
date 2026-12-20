#![allow(clippy::unwrap_used, clippy::expect_used)]
//! GH #361: the BDD harness's port reservation must cover every port a
//! `kiseki-server` binds inside the reservation band.
//!
//! The server binds its TCP-framed fabric listener on
//! `0.0.0.0:(grpc_data + 50)` (`runtime.rs`, `fabric_tcp_port_offset`).
//! That port is in the band but was never reserved, so a later
//! reservation could hand it to another node's listener while the first
//! node was still booting; whichever bound second exited with
//! `EADDRINUSE`, taking a cached cluster and every scenario on it down.

#[path = "steps/ports.rs"]
#[allow(dead_code)]
mod ports;

use ports::{PortReservation, FABRIC_TCP_OFFSET};

/// Mirrors a multi-node cluster: many reservations alive at once, then
/// released together. No port handed out may be a node's fabric port.
#[test]
fn no_reservation_hands_out_a_nodes_fabric_port() {
    let held: Vec<PortReservation> = (0..40).map(|_| PortReservation::allocate()).collect();
    let ports: Vec<_> = held.iter().map(|r| r.ports().clone()).collect();
    let handed_out: std::collections::HashSet<u16> = ports
        .iter()
        .flat_map(|p| {
            [
                p.grpc_data,
                p.grpc_advisory,
                p.s3_http,
                p.nfs_tcp,
                p.metrics,
                p.raft,
                p.ds_tcp,
                p.grpc_mgmt,
            ]
        })
        .collect();
    for p in &ports {
        let fabric = p.grpc_data + FABRIC_TCP_OFFSET;
        assert!(
            !handed_out.contains(&fabric),
            "port {fabric} is node {}'s fabric listener and was also handed out",
            p.grpc_data
        );
    }
}

/// The fabric port is held while the reservation is, and freed on release.
#[test]
fn a_reservation_holds_its_fabric_port_until_release() {
    let r = PortReservation::allocate();
    let fabric = r.ports().grpc_data + FABRIC_TCP_OFFSET;
    assert!(
        std::net::TcpListener::bind(("0.0.0.0", fabric)).is_err(),
        "fabric port {fabric} must be held by the reservation"
    );
    drop(r.release());
    assert!(
        std::net::TcpListener::bind(("0.0.0.0", fabric)).is_ok(),
        "fabric port {fabric} must be free once the reservation is released"
    );
}

/// Single-node servers release their reservation at once and bind it
/// over the next seconds. A later reservation must not hand out a port
/// an earlier one already handed out, even though it now probes free:
/// each reservation's window must start where the previous one ended,
/// however many ports it skipped.
#[test]
fn released_reservations_never_share_a_port() {
    let mut seen = std::collections::HashMap::new();
    for i in 0..60 {
        let p = PortReservation::allocate().release();
        for port in [
            p.grpc_data,
            p.grpc_advisory,
            p.s3_http,
            p.nfs_tcp,
            p.metrics,
            p.raft,
            p.ds_tcp,
        ] {
            if let Some(prev) = seen.insert(port, i) {
                panic!("port {port} handed out to reservation {prev} and again to {i}");
            }
        }
    }
}
