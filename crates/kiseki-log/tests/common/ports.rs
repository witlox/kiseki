//! Shared by the integration tests.

use std::net::TcpListener;
use std::sync::Mutex;

/// Ports that a test process claims at once.
const BLOCK: u16 = 16;
/// Below the range that the system takes for outgoing connections (32768 up),
/// and with `BLOCKS` below that of the keyserver and acceptance tests (20000 up).
const FIRST: u16 = 10_240;
const BLOCKS: u16 = 600;

/// The first port of a block that no other process has. Whoever listens there has
/// all of it, until the process ends.
fn claim() -> (u16, TcpListener) {
    let from = u16::try_from(std::process::id() % u32::from(BLOCKS)).expect("below BLOCKS");
    let blocks = (0..BLOCKS).map(|i| FIRST + (from + i) % BLOCKS * BLOCK);
    let mut free = blocks.filter_map(|port| {
        let ours = TcpListener::bind(("127.0.0.1", port));
        Some((port, ours.ok()?))
    });
    free.next().expect("a free block")
}

/// `n` ports for listeners that are opened later. A port that the system
/// chose and that is closed again can go to another test's outgoing
/// connection in between, so these come from a range it does not choose from.
/// Tests that run beside each other (one process each) have none in common,
/// also of those where nobody listens.
pub fn find_ports(n: usize) -> Vec<u16> {
    static OURS: Mutex<(Vec<TcpListener>, Vec<u16>)> = Mutex::new((Vec::new(), Vec::new()));
    let mut ours = OURS.lock().expect("no test panics in here");
    let (claims, left) = &mut *ours;
    while left.len() < n {
        let (first, listener) = claim();
        claims.push(listener);
        left.extend(first + 1..first + BLOCK);
    }
    left.drain(..n).collect()
}
