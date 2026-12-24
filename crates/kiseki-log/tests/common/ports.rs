//! Shared by the integration tests.

use std::net::TcpListener;
use std::sync::atomic::{AtomicU16, Ordering};

/// Ports of one test process.
const BLOCK: u16 = 16;
/// Below the range that the system takes for outgoing connections (32768 up),
/// and with `BLOCKS` below that of the keyserver and acceptance tests (20000 up).
const FIRST: u16 = 10_240;
const BLOCKS: u16 = 600;

/// `n` ports for listeners that are opened later. A port that the system
/// chose and that is closed again can go to another test's outgoing
/// connection in between, so these come from a range it does not choose from,
/// and tests that run beside each other (one process each) begin in different blocks.
pub fn find_ports(n: usize) -> Vec<u16> {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let block = u16::try_from(std::process::id() % u32::from(BLOCKS)).expect("below BLOCKS");
    let first = block * BLOCK;
    let all = BLOCK * BLOCKS;
    std::iter::repeat_with(|| NEXT.fetch_add(1, Ordering::Relaxed))
        .take(usize::from(all))
        .map(|i| FIRST + (first + i % all) % all)
        .filter(|port| TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .take(n)
        .collect()
}
