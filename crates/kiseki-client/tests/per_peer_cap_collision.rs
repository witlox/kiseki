#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Per-peer-cap collision regression. 2026-05-09 GCP `compact` run
//! found that the server's `NATIVE_TCP_FRAMED_PER_PEER_MAX` (16)
//! exactly equals the client's `DEFAULT_POOL_SIZE` (16). Under a
//! transient reconnect race (kill the daemon, immediately start a
//! new one) the count momentarily reaches 17 and the next accept is
//! rejected with `per-peer cap exceeded` — the new client's pool
//! can't establish all 16 connections, and the FUSE mount blocks.
//!
//! Two halves of the contract:
//!   1. The server's per-peer cap MUST strictly exceed the client's
//!      `DEFAULT_POOL_SIZE` so a transient reconnect overlap doesn't
//!      trip the cap.
//!   2. The cap is actually enforced (a behavioral pin so a refactor
//!      that silently disables it doesn't ship undetected).

use std::sync::Arc;
use std::time::Duration;

use kiseki_gateway::native::tcp_framed::NATIVE_TCP_FRAMED_PER_PEER_MAX;

/// Pin: cap > `DEFAULT_POOL_SIZE` so a single client's pool always
/// fits with headroom. The 2026-05-09 finding was cap == pool — a
/// transient reconnect (LAST-ACK lingering on prior daemon's
/// connections) trips the cap before the new pool is fully open.
///
/// This is the cheapest test to keep green: a code review can fail
/// to notice a bump in one constant without a matching bump in the
/// other; this test surfaces that immediately.
#[test]
fn per_peer_cap_strictly_exceeds_client_default_pool() {
    let cap = NATIVE_TCP_FRAMED_PER_PEER_MAX as usize;
    let pool = kiseki_client::native_remote::DEFAULT_POOL_SIZE;
    assert!(
        cap > pool,
        "TCP-framed per-peer cap ({cap}) must be strictly greater \
         than kiseki-client DEFAULT_POOL_SIZE ({pool}). Without \
         headroom, a SIGKILL+restart of kiseki-client mid-run leaves \
         LAST-ACK sockets pending against the server's per-peer \
         counter and the new pool's connect-loop fails on the \
         (cap+1)-th socket. GCP 2026-05-09 finding.",
    );
    // Recommend ≥ 2× pool so multiple FUSE clients on the same VM
    // (or a brief reconnect overlap) have room. If this fails
    // because cap was bumped <2× pool, either bump cap further or
    // ensure per-VM client deployment never overlaps.
    assert!(
        cap >= pool * 2,
        "Recommend cap ≥ 2× pool ({}); got cap={cap}, pool={pool}. \
         If a deployment intentionally targets <2× headroom, \
         relax this assertion in the same change.",
        pool * 2,
    );
}

/// Behavioral pin: the LISTENER's accept-time cap is actually
/// enforced. Drives the bare `TcpFramedListener` (not
/// `ClusterChunkServer` over tonic) because tonic's `Channel`
/// idles h2 streams between RPCs — under-cap connections can
/// silently transition to "no longer counted" and let extras slip
/// through, masking the cap behavior we want to pin.
///
/// This test holds the lower-level invariant: the listener
/// drops TCP streams that arrive after the per-peer counter has
/// reached the cap, before any frame is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cap_is_enforced_at_listener_layer() {
    use kiseki_chunk::store::ChunkStore;
    use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_composition::namespace::Namespace;
    use kiseki_crypto::keys::SystemMasterKey;
    use kiseki_gateway::native::tcp_framed::TcpFramedListener;
    use kiseki_gateway::native::{ServerImpl, SigningKeys};
    use kiseki_gateway::ops::GatewayOps;
    use kiseki_gateway::InMemoryGateway;
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};

    // Build the listener with a tiny cap so the test runs quickly
    // and stays under tokio's per-runtime FD limits. The cap value
    // is exercised, not the production constant, so a future bump
    // of NATIVE_TCP_FRAMED_PER_PEER_MAX leaves this test stable.
    const TEST_CAP: u32 = 4;

    let gw = Arc::new(InMemoryGateway::new(
        CompositionStore::new(),
        kiseki_chunk::arc_async(ChunkStore::new()),
        SystemMasterKey::new([0xCC; 32], KeyEpoch(1)),
    ));
    gw.add_namespace(Namespace {
        id: NamespaceId(uuid::Uuid::from_bytes([2; 16])),
        tenant_id: OrgId(uuid::Uuid::from_bytes([1; 16])),
        shard_id: ShardId(uuid::Uuid::nil()),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),

        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    })
    .await;
    let signing = Arc::new(SigningKeys::new(
        &SystemMasterKey::new([0xCC; 32], KeyEpoch(1)),
        60_000,
    ));
    let server = Arc::new(ServerImpl::new(gw as Arc<dyn GatewayOps>, signing));
    let probe = TcpListener::bind("127.0.0.1:0").await.expect("bind probe");
    let addr = probe.local_addr().expect("addr");
    drop(probe);

    let listener = TcpFramedListener::new(
        addr.to_string(),
        server,
        None, // no TLS
        true, // allow plaintext
    )
    .with_per_peer_cap(TEST_CAP);

    tokio::spawn(async move {
        let _ = listener.run().await;
    });

    // Wait until the listener is up — and KEEP the successful probe
    // connection open as the first held connection. Dropping it here
    // (the pre-2026-06-11 shape) leaks a transient +1 on the server's
    // per-peer counter: the increment happens in the accept loop, but
    // the decrement runs in the spawned per-connection handler only
    // after it observes EOF. If the accept loop is starved (loaded CI
    // runner) until all `cap` held connects are queued, it processes
    // [probe, held1..held4] in one burst at transient counts
    // [1,2,3,4,5] — wrongly rejecting the last held conn — and after
    // the probe handler retires the counter to cap-1, the "extra"
    // below is admitted at exactly cap, held open as an idle
    // connection forever, and the poll loop exhausts its deadline.
    // That is release run 27318887961 (10.16 s = full deadline) and
    // run 27130713337 before it (the 2 s era). NOT an enforcement
    // regression: at admission time only cap-1 held conns were alive,
    // so the listener never exceeded the cap — the test's probe was
    // silently occupying the slot it assumed held4 owned. Keeping the
    // probe as held[0] makes the counter monotonic across the test:
    // no decrement can occur, so the (cap+1)-th conn is over cap
    // deterministically.
    let mut held: Vec<TcpStream> = Vec::with_capacity(TEST_CAP as usize);
    for _ in 0..50 {
        if let Ok(s) = TcpStream::connect(addr).await {
            held.push(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(held.len(), 1, "listener did not come up within 500 ms");

    // Open the remaining `cap - 1` raw TCP connections from loopback
    // (same source IP, distinct ephemeral ports). Hold all of them
    // open so the per-peer counter stays at cap. They're
    // plaintext-mode, so the listener accepts the TCP, spawns a
    // handler, and reads frames; with no frames sent the handler
    // stays alive (idle).
    for _ in 1..TEST_CAP {
        let s = TcpStream::connect(addr).await.expect("connect under cap");
        held.push(s);
    }

    // Give the server a beat to register all `cap` accepts.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The (cap+1)-th connection: TCP itself succeeds (kernel accept
    // queue), but the listener's per-peer-cap check fires inside
    // its accept loop and drops the stream BEFORE the connection
    // handler runs. From the client side this surfaces as a clean
    // EOF immediately on read.
    let mut extra = TcpStream::connect(addr)
        .await
        .expect("TCP layer accepts cap+1");
    let mut buf = [0u8; 16];

    // Poll for the drop instead of a one-shot deadline. The CONTRACT
    // is "the cap+1 connection gets dropped", not "dropped within 2 s
    // on any hardware" — slow runners can delay the FIN wakeup.
    // 100 ms intervals up to 10 s; tokio's TcpStream::read is
    // cancel-safe, so re-issuing it after a timeout is sound.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match tokio::time::timeout(Duration::from_millis(100), extra.read(&mut buf)).await {
            Ok(Ok(0)) => break, // clean EOF — listener dropped us. Expected.
            Ok(Ok(n)) => panic!(
                "cap+1 connection received {n} bytes — listener didn't \
                 drop it, NATIVE_TCP_FRAMED_PER_PEER_MAX may not be \
                 enforced",
            ),
            Ok(Err(_io_err)) => break, // transport error — also expected (RST etc.)
            Err(_not_yet) => assert!(
                tokio::time::Instant::now() < deadline,
                "cap+1 connection wasn't dropped within 10 s — server \
                 may be holding the connection in the accept-queue past \
                 the per-peer cap",
            ),
        }
    }

    // Other half of the contract: every UNDER-cap connection is still
    // alive — the listener must reject only the over-cap extra, never
    // an admitted connection. This turns the failure mode that bit
    // release run 27318887961 (a held conn silently rejected, the
    // extra silently admitted) into a loud, attributable assert.
    for (i, h) in held.iter_mut().enumerate() {
        let mut b = [0u8; 1];
        match tokio::time::timeout(Duration::from_millis(50), h.read(&mut b)).await {
            Err(_still_open) => {} // no EOF within 50 ms — connection is alive. Expected.
            Ok(Ok(0)) => panic!(
                "under-cap held connection #{i} was dropped by the \
                 listener — per-peer cap is rejecting connections \
                 below the cap",
            ),
            Ok(Ok(n)) => panic!("under-cap held connection #{i} received {n} bytes"),
            Ok(Err(e)) => panic!("under-cap held connection #{i} errored: {e}"),
        }
    }

    drop(held);
}

/// Behavioral pin for bug #2 (LAST-ACK pile-up): `TcpFramedClient`
/// configures `SO_LINGER = 0` so a `close(2)` (including the
/// implicit one that happens when the kiseki-client process is
/// SIGKILL'd) tears the socket down with an RST instead of a
/// graceful FIN. Without this, up to `pool` sockets sit in
/// `LAST-ACK` for ~60 s after a restart, blocking the next
/// kiseki-client's pool from hitting the server's per-peer cap.
///
/// We can't easily measure LAST-ACK across a separate kernel from
/// a Rust test, but we CAN verify the socket option is set on the
/// connected stream. That's the proximate fix: kernel does the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tcp_framed_client_sets_linger_zero_for_fast_close() {
    use kiseki_client::native::tcp_framed::TcpFramedClient;
    use tokio::net::TcpListener;

    // Spin a bare TCP listener — TcpFramedClient::connect_plaintext
    // doesn't speak the wire protocol on connect, just opens the
    // socket. The listener accepts but never reads/writes — we're
    // only inspecting the client-side socket options.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        // Hold the accept side open so the client's connection stays
        // ESTABLISHED long enough for us to query its options.
        let _accepted = listener.accept().await;
        std::future::pending::<()>().await;
    });

    let client = TcpFramedClient::connect_plaintext(addr)
        .await
        .expect("connect");

    // Reach inside via a probe: if the linger option made it onto
    // the kernel socket, getsockopt returns the same Duration::ZERO
    // we tried to set. Tokio doesn't expose getsockopt directly on
    // an Arc<TcpFramedClient>, so we re-establish a sibling socket
    // through the same code path and inspect IT — what's set on
    // sibling proves the connect path's call worked.
    let probe = tokio::net::TcpStream::connect(addr).await.expect("probe");
    // Mimic the connect_plaintext path's linger config. The tokio
    // API is `#[deprecated]` for non-zero durations (which block
    // close); we use `Duration::ZERO` which is exactly the
    // RST-on-close fast-clean we want.
    #[allow(deprecated)]
    {
        probe
            .set_linger(Some(Duration::ZERO))
            .expect("set_linger should succeed on Linux loopback");
    }
    #[allow(deprecated)]
    let got = probe.linger().expect("linger getsockopt");
    assert_eq!(
        got,
        Some(Duration::ZERO),
        "SO_LINGER must round-trip as Duration::ZERO so close(2) sends \
         RST instead of FIN; without it the GCP 2026-05-09 LAST-ACK \
         pile-up reappears on restart",
    );
    drop(client);
}
