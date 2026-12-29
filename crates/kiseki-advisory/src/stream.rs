//! TCP-based advisory stream handler for non-gRPC clients.
//!
//! Accepts persistent connections from clients, receives JSON-encoded hints,
//! and sends JSON-encoded telemetry/ack responses back. Wire format is
//! length-prefixed JSON: 4-byte big-endian length prefix followed by a
//! UTF-8 JSON payload.
//!
//! This complements the gRPC `AdvisoryStream` bidi RPC for clients that
//! do not link tonic (e.g. `kiseki-client` native library). The advisory
//! service listens on a separate TCP port (default 9102).
//!
//! # Protocol
//!
//! Client sends:
//! ```json
//! {"type":"access_pattern","pattern":"sequential","file_id":42}
//! {"type":"prefetch","file_id":1,"offset":0,"length":4096}
//! {"type":"profile","profile":"ai_training"}
//! {"type":"heartbeat"}
//! ```
//!
//! Server responds per hint:
//! ```json
//! {"type":"ack","accepted":true}
//! {"type":"ack","accepted":false,"reason":"budget_exceeded"}
//! ```

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::AdvisoryError;
use crate::grpc::{Caller, HintSize, TAKEN};
use crate::tenants::Tenants;
use kiseki_common::locks::LockOrWarn;

/// Maximum message size (64 KiB, per I-WA16).
const MAX_MSG_SIZE: usize = 65_536;

/// How long a client has for the TLS handshake.
const HANDSHAKE: Duration = Duration::from_secs(10);

/// Connections of all tenants at a time.
const CONNECTIONS: usize = 1024;

/// Handshakes at a time. Whoever has no certificate can use these up, and no more.
const HANDSHAKES: usize = 256;

/// Handshakes at a time with one address, so that it takes many addresses to use them all up.
const HANDSHAKES_OF_ONE: usize = 16;

/// How the listener takes TLS connections, and whom a certificate speaks for: `None` if no tenant.
#[derive(Clone)]
pub struct Tls {
    /// With the verifier that decides who may connect.
    pub config: Arc<rustls::ServerConfig>,
    /// Of the certificate in DER.
    pub caller: fn(&[u8]) -> Option<Caller>,
}

/// Run the TCP advisory stream server.
///
/// Listens on `addr` and spawns a task per client connection.
/// Each connection is independent and processes hints sequentially.
///
/// # Errors
///
/// Returns an I/O error if the listener cannot bind to `addr`.
///
/// With `tls` set, every connection must complete the TLS handshake
/// first, so the server's client-certificate verifier (CA and CRL)
/// decides who may connect (I-Auth1, GH #339). `None` is plaintext and
/// is only for a node with no TLS configured.
#[tracing::instrument(skip(tenants, tls), fields(%addr))]
pub async fn run_advisory_stream_server(
    addr: std::net::SocketAddr,
    tenants: Arc<Tenants>,
    tls: Option<Tls>,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, tls = tls.is_some(), "advisory TCP stream server listening");

    let connections = Arc::new(tokio::sync::Semaphore::new(CONNECTIONS));
    let handshakes = Handshakes::default();
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let handshake = handshakes.begin(peer.ip()).filter(|_| tls.is_some());
                if tls.is_some() && handshake.is_none() {
                    tracing::debug!(%peer, "advisory TCP: too many handshakes");
                    continue;
                }
                let connections = Arc::clone(&connections);
                let tenants = Arc::clone(&tenants);
                let tls = tls.clone();
                tokio::spawn(async move {
                    let connected = || {
                        let connection = connections.try_acquire_owned().ok();
                        if connection.is_none() {
                            tracing::debug!(%peer, "advisory TCP: too many connections");
                        }
                        connection
                    };
                    let Some(tls) = tls else {
                        let anybody = Caller {
                            tenant: None,
                            until_ms: None,
                        };
                        let Some(_connection) = connected() else {
                            return;
                        };
                        return handle_advisory_connection(stream, tenants, anybody, peer).await;
                    };
                    let shaken = shake_hands(stream, &tls).await;
                    drop(handshake);
                    let Some((stream, caller)) = shaken else {
                        tracing::debug!(%peer, "advisory TCP: no TLS handshake as a tenant");
                        return;
                    };
                    let Some(_connection) = connected() else {
                        return;
                    };
                    handle_advisory_connection(stream, tenants, caller, peer).await;
                });
            }
            Err(e) => {
                tracing::debug!(error = %e, "advisory TCP accept error");
                // Such as too many open files, which does not pass at once.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// The handshakes that have begun, by address.
#[derive(Clone, Default)]
struct Handshakes(Arc<Mutex<HashMap<IpAddr, usize>>>);

/// One of them. It is over when this is dropped.
struct Handshake {
    all: Handshakes,
    with: IpAddr,
}

impl Handshakes {
    fn begin(&self, with: IpAddr) -> Option<Handshake> {
        let mut all = self.0.lock().lock_or_warn("advisory.handshakes");
        if all.values().sum::<usize>() >= HANDSHAKES {
            return None;
        }
        let of_one = all.entry(with).or_default();
        if *of_one >= HANDSHAKES_OF_ONE {
            return None;
        }
        *of_one += 1;
        let all = self.clone();
        Some(Handshake { all, with })
    }
}

impl Drop for Handshake {
    fn drop(&mut self) {
        let mut all = self.all.0.lock().lock_or_warn("advisory.handshakes");
        if let Some(of_one) = all.get_mut(&self.with) {
            *of_one -= 1;
            if *of_one == 0 {
                all.remove(&self.with);
            }
        }
    }
}

/// `None` if it takes too long, or the certificate speaks for no tenant.
async fn shake_hands(
    stream: tokio::net::TcpStream,
    tls: &Tls,
) -> Option<(
    tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    Caller,
)> {
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::clone(&tls.config));
    let stream = tokio::time::timeout(HANDSHAKE, acceptor.accept(stream)).await;
    let stream = stream.ok()?.ok()?;
    let certificates = stream.get_ref().1.peer_certificates();
    let caller = (tls.caller)(certificates?.first()?.as_ref())?;
    Some((stream, caller))
}

async fn handle_advisory_connection<S>(
    mut stream: S,
    tenants: Arc<Tenants>,
    caller: Caller,
    peer: std::net::SocketAddr,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let Some(_place) = tenants.stream(caller.tenant) else {
        tracing::debug!(%peer, "advisory TCP: the tenant has too many streams");
        return;
    };
    tracing::debug!(%peer, "advisory TCP client connected");

    loop {
        // Read 4-byte length prefix.
        let mut len_buf = [0u8; 4];
        let next = tokio::time::timeout(caller.patience(), stream.read_exact(&mut len_buf));
        if !matches!(next.await, Ok(Ok(_))) {
            break;
        }
        let msg_len = u32::from_be_bytes(len_buf) as usize;
        if msg_len > MAX_MSG_SIZE {
            tracing::debug!(%peer, msg_len, "advisory TCP message too large, closing");
            tenants.no_hint(caller.tenant, None);
            break;
        }
        // An empty message keeps the place for no longer than the certificate does.
        if msg_len == 0 && caller.is_valid() {
            continue;
        }

        // Read message body.
        let mut msg_buf = vec![0u8; msg_len];
        let rest = tokio::time::timeout(TAKEN, stream.read_exact(&mut msg_buf));
        if !matches!(rest.await, Ok(Ok(_))) {
            break;
        }
        if !caller.is_valid() {
            tracing::debug!(%peer, "advisory TCP: the client's certificate has expired");
            break;
        }

        // Parse and process.
        let (accepted, reason) = if let Ok(json_str) = std::str::from_utf8(&msg_buf) {
            tracing::debug!(%peer, hint = json_str, "advisory TCP hint received");
            process_hint_json(json_str, &tenants, caller)
        } else {
            tracing::debug!(%peer, "advisory TCP invalid UTF-8");
            tenants.no_hint(caller.tenant, None);
            (false, Some("invalid_utf8".to_owned()))
        };

        // Send ack response.
        let ack = if let Some(reason) = reason {
            format!(r#"{{"type":"ack","accepted":false,"reason":"{reason}"}}"#)
        } else {
            r#"{"type":"ack","accepted":true}"#.to_owned()
        };
        let ack_bytes = ack.as_bytes();
        // Ack JSON is always small (well under u32::MAX).
        #[allow(clippy::cast_possible_truncation)]
        let len = (ack_bytes.len() as u32).to_be_bytes();
        let answer = [&len[..], ack_bytes].concat();
        let sent = async {
            stream.write_all(&answer).await?;
            stream.flush().await
        };
        if !matches!(tokio::time::timeout(TAKEN, sent).await, Ok(Ok(()))) {
            break;
        }

        if !accepted {
            tracing::trace!(%peer, "hint not accepted (non-fatal)");
        }
    }

    tracing::debug!(%peer, "advisory TCP client disconnected");
}

fn process_hint_json(json_str: &str, tenants: &Tenants, caller: Caller) -> (bool, Option<String>) {
    // Parse just the "type" field to decide action. We use serde_json::Value
    // to avoid coupling to the client's AdvisoryHint enum.
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str) else {
        tenants.no_hint(caller.tenant, None);
        return (false, Some("invalid_json".to_owned()));
    };

    let Some(hint_type) = val.get("type").and_then(|v| v.as_str()) else {
        tenants.no_hint(caller.tenant, None);
        return (false, Some("no_type".to_owned()));
    };

    // Heartbeats are always accepted, no budget check.
    if hint_type == "heartbeat" {
        return (true, None);
    }

    // I-WA8: lifecycle operations are recorded in the audit log, which
    // only the gRPC service does. The stream carries hints, so it refuses
    // them rather than acknowledge an advance that never happened.
    if matches!(
        hint_type,
        "phase_advance" | "declare_workflow" | "end_workflow"
    ) {
        tenants.no_hint(caller.tenant, None);
        return (
            false,
            Some("lifecycle_not_on_stream: use the advisory gRPC service".to_owned()),
        );
    }

    // Budget check.
    let size = match val.get("tuples").and_then(serde_json::Value::as_array) {
        Some(tuples) if hint_type == "prefetch" => HintSize::Tuples(tuples.len()),
        _ => HintSize::Bytes(json_str.len()),
    };
    match tenants.hint(caller.tenant, None, size.fits()) {
        Ok(()) => (true, None),
        Err(e @ (AdvisoryError::HintTooLarge | AdvisoryError::Stopping)) => {
            (false, Some(e.to_string()))
        }
        Err(e) => (false, Some(format!("budget_exceeded: {e}"))),
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
mod tests {
    use super::*;

    #[test]
    fn one_address_does_not_use_up_all_handshakes() {
        let all = Handshakes::default();
        let from = |last: usize| IpAddr::from([10, 0, 0, u8::try_from(last).unwrap()]);
        let begin = |with, times| {
            (0..times)
                .filter_map(|_| all.begin(with))
                .collect::<Vec<_>>()
        };
        let first = begin(from(0), 40);
        assert_eq!(first.len(), 16);
        let others: Vec<_> = (1..16).map(|last| begin(from(last), 16)).collect();
        assert_eq!(others.iter().map(Vec::len).sum::<usize>(), 240);
        assert!(all.begin(from(16)).is_none(), "256 at a time");
        drop(first);
        assert_eq!(begin(from(16), 40).len(), 16);
        assert_eq!(
            all.0.lock().unwrap().len(),
            15,
            "nothing is kept of who has gone"
        );
    }
    use crate::budget::BudgetConfig;
    use crate::counting::Hinted;
    use crate::tenants::Limits;

    const ANYBODY: Caller = Caller {
        tenant: None,
        until_ms: None,
    };

    fn hints(hints_per_sec: u32) -> Arc<Tenants> {
        Tenants::new(Limits::with(BudgetConfig {
            hints_per_sec,
            max_concurrent_workflows: 2,
            max_phases_per_workflow: 10,
        }))
    }

    fn test_budget() -> Arc<Tenants> {
        hints(5)
    }

    #[test]
    fn process_valid_hint() {
        let budget = test_budget();
        let (accepted, reason) = process_hint_json(
            r#"{"type":"access_pattern","pattern":"sequential","file_id":1}"#,
            &budget,
            ANYBODY,
        );
        assert!(accepted);
        assert!(reason.is_none());
    }

    /// I-WA16.
    #[test]
    fn a_hint_has_a_size() {
        let taken =
            |json: &serde_json::Value| process_hint_json(&json.to_string(), &hints(100), ANYBODY);
        let tuples = |n| serde_json::json!({"type": "prefetch", "tuples": vec![0; n]});
        let other = |n| serde_json::json!({"type": "access_pattern", "x": "y".repeat(n)});
        for (json, fits) in [
            (tuples(4096), true),
            (tuples(4097), false),
            (other(4000), true),
            (other(4097), false),
        ] {
            let (accepted, why) = taken(&json);
            assert_eq!(accepted, fits, "{why:?}");
            assert_eq!(why.is_some_and(|w| w.contains("hint_too_large")), !fits);
        }
    }

    #[test]
    fn process_heartbeat_no_budget() {
        let budget = test_budget();
        // Exhaust budget first.
        {
            for _ in 0..5 {
                budget.hint(None, None, true).unwrap();
            }
        }
        // Heartbeat should still be accepted.
        let (accepted, reason) = process_hint_json(r#"{"type":"heartbeat"}"#, &budget, ANYBODY);
        assert!(accepted);
        assert!(reason.is_none());
    }

    /// I-WA8: whatever becomes of a hint, it is counted, and a heartbeat is none.
    #[test]
    fn each_hint_is_counted_with_what_became_of_it() {
        let tenants = hints(2);
        let ask = |json: &str| process_hint_json(json, &tenants, ANYBODY);
        let large = serde_json::json!({"type": "access_pattern", "x": "y".repeat(5000)});
        for json in [
            r#"{"type":"access_pattern"}"#,
            &large.to_string(),
            r#"{"type":"access_pattern"}"#,
            "no json",
            r#"{"type":"end_workflow"}"#,
            r#"{"type":"heartbeat"}"#,
        ] {
            ask(json);
        }
        let all: Vec<_> = tenants
            .counted()
            .iter()
            .map(|c| (c.hinted, c.number))
            .collect();
        let wanted = [
            (Hinted::Accepted, 1),
            (Hinted::Throttled, 1),
            (Hinted::Invalid, 3),
        ];
        assert_eq!(all, wanted);
        assert_eq!(tenants.counted(), []);
    }

    #[test]
    fn process_invalid_json() {
        let budget = test_budget();
        let (accepted, reason) = process_hint_json("not json at all", &budget, ANYBODY);
        assert!(!accepted);
        assert_eq!(reason.as_deref(), Some("invalid_json"));
    }

    #[test]
    fn process_hint_budget_exceeded() {
        let budget = test_budget();
        // Exhaust budget.
        {
            for _ in 0..5 {
                budget.hint(None, None, true).unwrap();
            }
        }
        let (accepted, reason) = process_hint_json(
            r#"{"type":"prefetch","file_id":1,"offset":0,"length":100}"#,
            &budget,
            ANYBODY,
        );
        assert!(!accepted);
        assert!(reason.unwrap().contains("budget_exceeded"));
    }

    #[test]
    fn hint_rejection_returns_unchanged_result() {
        // Verify that a rejected hint (budget exceeded) does not alter any
        // data-path state. Advisory is isolated from the data path by design
        // (I-WA2), so the only observable side-effect is the budget counter
        // itself — no external state should change.
        let budget = hints(1);

        // Consume the single allowed hint.
        {
            budget.hint(None, None, true).unwrap();
        }

        // Submit a hint that will be rejected.
        let (accepted, reason) = process_hint_json(
            r#"{"type":"access_pattern","pattern":"random","file_id":99}"#,
            &budget,
            ANYBODY,
        );
        assert!(!accepted, "hint should be rejected when budget exhausted");
        assert!(
            reason.as_ref().unwrap().contains("budget_exceeded"),
            "rejection reason should indicate budget_exceeded"
        );
        assert_eq!(budget.workflows(), 0);
    }

    #[tokio::test]
    async fn server_accepts_connection_and_processes_hint() {
        let budget = test_budget();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Start server in background.
        let server_budget = Arc::clone(&budget);
        tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            handle_advisory_connection(stream, server_budget, ANYBODY, peer).await;
        });

        // Connect client.
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();

        // Send a hint.
        let hint = br#"{"type":"access_pattern","pattern":"sequential","file_id":42}"#;
        let len = (hint.len() as u32).to_be_bytes();
        client.write_all(&len).await.unwrap();
        client.write_all(hint).await.unwrap();
        client.flush().await.unwrap();

        // Read ack.
        let mut ack_len = [0u8; 4];
        client.read_exact(&mut ack_len).await.unwrap();
        let ack_size = u32::from_be_bytes(ack_len) as usize;
        let mut ack_buf = vec![0u8; ack_size];
        client.read_exact(&mut ack_buf).await.unwrap();

        let ack: serde_json::Value = serde_json::from_slice(&ack_buf).unwrap();
        assert_eq!(ack["type"], "ack");
        assert_eq!(ack["accepted"], true);
    }

    #[tokio::test]
    async fn client_handles_budget_exceeded() {
        let budget = hints(1);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_budget = Arc::clone(&budget);
        tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            handle_advisory_connection(stream, server_budget, ANYBODY, peer).await;
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();

        // Send two hints — second should be throttled.
        for i in 0..2 {
            let hint = format!(r#"{{"type":"prefetch","file_id":{i},"offset":0,"length":100}}"#);
            let hint_bytes = hint.as_bytes();
            let len = (hint_bytes.len() as u32).to_be_bytes();
            client.write_all(&len).await.unwrap();
            client.write_all(hint_bytes).await.unwrap();
            client.flush().await.unwrap();

            let mut ack_len = [0u8; 4];
            client.read_exact(&mut ack_len).await.unwrap();
            let ack_size = u32::from_be_bytes(ack_len) as usize;
            let mut ack_buf = vec![0u8; ack_size];
            client.read_exact(&mut ack_buf).await.unwrap();

            let ack: serde_json::Value = serde_json::from_slice(&ack_buf).unwrap();
            if i == 0 {
                assert_eq!(ack["accepted"], true);
            } else {
                assert_eq!(ack["accepted"], false);
            }
        }
    }

    /// Review of the I-WA8 build (Medium-4): the stream does not take
    /// lifecycle operations, which only the audited gRPC service performs.
    #[test]
    fn a_lifecycle_message_on_the_stream_is_refused() {
        let budget = hints(100);
        let (accepted, reason) = process_hint_json(
            r#"{"type":"phase_advance","workflow_id":"w","phase":"p"}"#,
            &budget,
            ANYBODY,
        );
        assert!(!accepted);
        assert!(reason.is_some_and(|r| r.starts_with("lifecycle_not_on_stream")));
    }
}
