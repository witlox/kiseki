//! The connections of this node to the data port of each other node, over which it
//! forwards the append of a write to the leader of its shard
//! ([`super::append_forwarder`]). The write was judged before, where it came in: the
//! leader is told what to append, and not who asks (ADR-042 §4, ADR-059 D3).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::cluster_nodes::ClusterNodes;
use kiseki_common::ids::NodeId;
use parking_lot::RwLock;
use rustls::pki_types::ServerName;
use tonic::transport::{Channel, Endpoint};

/// How long a connection to the leader may take, its TLS handshake included.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the leader may take to answer. After that the outcome is unknown,
/// as it is when the connection breaks. A commit takes as long as an election
/// at most, unless the shard has no quorum.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a leader that owes an answer is asked for a sign of life, and how
/// long it may take over it. One that lost power sends nothing at all, and the
/// next write must not go over the same connection.
const KEEPALIVE: Duration = Duration::from_secs(5);

/// Why there is no connection to the leader.
#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    /// This node has no address for the leader.
    #[error("leader data_addr unknown for node {0:?}")]
    LeaderAddrUnknown(NodeId),

    /// tonic transport failure when dialing the leader.
    #[error("tonic transport error: {0}")]
    Transport(String),
}

/// Per-node channel pool.
///
/// Holds a `tonic::transport::Channel` per leader node id, lazily
/// created on first forward. Channels are HTTP/2-multiplexed so
/// concurrent forwards to the same leader share one TCP connection.
pub struct ProxyClient {
    /// `NodeId → (data_addr, lazily-opened Channel)`.
    ///
    /// `data_addr` is duplicated alongside the channel so a topology
    /// update can detect when an existing channel points at a stale
    /// address (e.g., leader moved IPs) and refresh the channel.
    nodes: RwLock<HashMap<NodeId, ProxyEntry>>,
    /// Where the nodes are. Without it only those that were registered are known.
    live: Option<ClusterNodes>,
    /// What this node shows the others, and asks of them. `None` on a cluster
    /// without TLS.
    tls: Option<Arc<rustls::ClientConfig>>,
    answer_timeout: Duration,
}

/// One proxy-target entry. Channel is `Option<>` because the
/// `register_node` path stores the address up front (during topology
/// publication) and the channel is built lazily on first forward.
struct ProxyEntry {
    data_addr: String,
    channel: Option<Channel>,
}

impl Default for ProxyClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxyClient {
    /// A pool that knows no node yet.
    #[must_use]
    pub fn new() -> Self {
        Self {
            nodes: RwLock::new(HashMap::new()),
            live: None,
            tls: None,
            answer_timeout: ANSWER_TIMEOUT,
        }
    }

    /// Forward to the nodes there are when something is forwarded, where they are then.
    #[must_use]
    pub fn following(mut self, nodes: ClusterNodes) -> Self {
        self.live = Some(nodes);
        self
    }

    /// Registers `node` where it is now, or forgets it if it is gone.
    fn look_up(&self, node: NodeId) {
        let Some(now) = self.live.as_ref().map(ClusterNodes::who_can_have) else {
            return;
        };
        let at = now.get(node.0).and_then(|at| at.data.as_deref());
        let known = self.nodes.read();
        if known.get(&node).map(|entry| entry.data_addr.as_str()) == at {
            return;
        }
        drop(known);
        match at {
            Some(at) => self.register_node(node, at.to_owned()),
            None => self.forget_node(node),
        }
    }

    /// Wait `limit` for an answer, for tests.
    #[must_use]
    pub fn with_answer_timeout(mut self, limit: Duration) -> Self {
        self.answer_timeout = limit;
        self
    }

    /// Speak TLS with the other nodes, as the node whose certificate this is.
    /// A server that is not a storage node is refused, whoever signed its
    /// certificate: what answers here acknowledges writes.
    ///
    /// # Errors
    /// The PEM does not parse, or key and certificate do not belong together.
    pub fn with_tls(
        mut self,
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
    ) -> Result<Self, String> {
        let mut config = kiseki_transport::TlsConfig::client_config_requiring_server_role(
            ca_pem,
            cert_pem,
            key_pem,
            kiseki_transport::roles::ROLE_FABRIC,
        )
        .map_err(|e| e.to_string())?;
        config.alpn_protocols = vec![b"h2".to_vec()];
        self.tls = Some(Arc::new(config));
        Ok(self)
    }

    /// Register a peer node's data-path gRPC address. The channel is
    /// built lazily on first `forward(...)`. With [`Self::following`] nobody has to.
    pub fn register_node(&self, node_id: NodeId, data_addr: String) {
        let mut guard = self.nodes.write();
        // If the entry exists and the address didn't change, keep
        // the existing channel. Otherwise drop it so the next
        // forward rebuilds against the new address.
        match guard.get_mut(&node_id) {
            Some(entry) if entry.data_addr == data_addr => {}
            _ => {
                guard.insert(
                    node_id,
                    ProxyEntry {
                        data_addr,
                        channel: None,
                    },
                );
            }
        }
    }

    /// Discard a peer entry — used when a node is removed from the
    /// cluster (drain complete, decommission, etc.).
    pub fn forget_node(&self, node_id: NodeId) {
        self.nodes.write().remove(&node_id);
    }

    /// Acquire a `Channel` for `leader_node_id`. Builds the channel
    /// lazily if absent.
    ///
    /// # Errors
    /// The node has no address here, or does not answer.
    pub async fn acquire_channel(&self, leader_node_id: NodeId) -> Result<Channel, ProxyError> {
        self.look_up(leader_node_id);
        // Fast path: read lock, channel already built.
        {
            let guard = self.nodes.read();
            if let Some(entry) = guard.get(&leader_node_id) {
                if let Some(ch) = &entry.channel {
                    return Ok(ch.clone());
                }
            }
        }
        // Slow path: build the channel. Read the address under the
        // read lock to keep the build off the write lock; then write
        // the resulting channel.
        let addr = {
            let guard = self.nodes.read();
            guard
                .get(&leader_node_id)
                .map(|e| e.data_addr.clone())
                .ok_or(ProxyError::LeaderAddrUnknown(leader_node_id))?
        };
        let channel = self.connect(&addr).await?;
        let mut guard = self.nodes.write();
        if let Some(entry) = guard
            .get_mut(&leader_node_id)
            .filter(|entry| entry.data_addr == addr)
        {
            // Another concurrent acquire may have populated the
            // channel between the read-unlock and the write-lock;
            // if so, prefer the existing one and discard ours.
            if entry.channel.is_none() {
                entry.channel = Some(channel.clone());
            }
            Ok(entry.channel.as_ref().expect("populated above").clone())
        } else {
            // Entry vanished, or has another address by now — the node was
            // forgotten or moved between read and write. Return the freshly-built channel anyway so the
            // in-flight request can complete; the next forward will
            // re-register.
            Ok(channel)
        }
    }

    async fn connect(&self, addr: &str) -> Result<Channel, ProxyError> {
        let bad = |e: &dyn std::fmt::Display| {
            ProxyError::Transport(format!("invalid leader address {addr}: {e}"))
        };
        // The scheme only says that tonic itself is not to do TLS.
        // tonic 0.14 defaults to TCP_NODELAY=true (verified in commit
        // f362060); with TLS the socket is ours, and so is the option.
        let endpoint = Endpoint::from_shared(format!("http://{addr}"))
            .map_err(|e| bad(&e))?
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(self.answer_timeout)
            .http2_keep_alive_interval(KEEPALIVE)
            .keep_alive_timeout(KEEPALIVE);
        let connected = if let Some(tls) = &self.tls {
            let host = endpoint.uri().host().unwrap_or_default();
            let host = host.trim_start_matches('[').trim_end_matches(']');
            let name = ServerName::try_from(host.to_owned()).map_err(|e| bad(&e))?;
            let connector = tokio_rustls::TlsConnector::from(Arc::clone(tls));
            let target = addr.to_owned();
            let dial = tower::service_fn(move |_uri| {
                let (connector, name, target) = (connector.clone(), name.clone(), target.clone());
                async move {
                    let tcp = tokio::net::TcpStream::connect(&target).await?;
                    tcp.set_nodelay(true)?;
                    let tls = connector.connect(name, tcp).await?;
                    Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
                }
            });
            endpoint.connect_with_connector(dial).await
        } else {
            endpoint.connect().await
        };
        connected.map_err(|e| {
            let why = std::error::Error::source(&e).map_or_else(String::new, |s| format!(": {s}"));
            ProxyError::Transport(format!("{e}{why}"))
        })
    }

    /// Read-only snapshot of (node, addr) registrations. Used by
    /// tests + `kiseki-server` metrics endpoint.
    #[must_use]
    pub fn registered_nodes(&self) -> Vec<(NodeId, String)> {
        self.nodes
            .read()
            .iter()
            .map(|(k, v)| (*k, v.data_addr.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nid(n: u64) -> NodeId {
        NodeId(n)
    }

    #[tokio::test]
    async fn a_leader_without_an_address_is_not_dialed() {
        let err = ProxyClient::new().acquire_channel(nid(99)).await;
        assert!(matches!(err, Err(ProxyError::LeaderAddrUnknown(n)) if n == nid(99)));
    }

    /// Nobody tells it that there is another node, or that one is elsewhere.
    #[tokio::test]
    async fn it_forwards_to_where_the_nodes_are_now() {
        use kiseki_common::cluster_nodes::NodeAddresses;
        let at = |data: &[(u64, &str)]| {
            let one = |(id, data): &(u64, &str)| {
                let at = NodeAddresses {
                    data: Some((*data).to_owned()),
                    ..NodeAddresses::default()
                };
                (*id, at)
            };
            data.iter().map(one).collect()
        };
        // Nobody listens there: it is the address that is asked for.
        let nodes = ClusterNodes::new(at(&[(2, "127.0.0.1:1")]));
        let client = ProxyClient::new().following(nodes.clone());
        let ask = |n| client.acquire_channel(nid(n));
        assert!(matches!(
            ask(4).await,
            Err(ProxyError::LeaderAddrUnknown(_))
        ));
        nodes.replace(at(&[(2, "127.0.0.1:1"), (4, "127.0.0.2:1")]));
        assert!(matches!(ask(4).await, Err(ProxyError::Transport(_))));
        nodes.replace(at(&[(4, "127.0.0.3:1")]));
        assert!(matches!(ask(4).await, Err(ProxyError::Transport(_))));
        let known = client.registered_nodes();
        assert_eq!(known, [(nid(4), "127.0.0.3:1".to_owned())]);
        nodes.replace(at(&[]));
        assert!(matches!(
            ask(4).await,
            Err(ProxyError::LeaderAddrUnknown(_))
        ));
    }

    #[test]
    fn register_node_idempotent_for_same_addr_keeps_channel() {
        // Cannot directly inspect Channel; we test that re-registering
        // doesn't reset the entry (the address stays).
        let pc = ProxyClient::new();
        pc.register_node(nid(2), "127.0.0.1:9100".to_owned());
        pc.register_node(nid(2), "127.0.0.1:9100".to_owned());
        let nodes = pc.registered_nodes();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0], (nid(2), "127.0.0.1:9100".to_owned()));
    }

    #[test]
    fn register_node_replaces_entry_on_addr_change() {
        let pc = ProxyClient::new();
        pc.register_node(nid(2), "127.0.0.1:9100".to_owned());
        pc.register_node(nid(2), "127.0.0.2:9100".to_owned());
        let nodes = pc.registered_nodes();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0], (nid(2), "127.0.0.2:9100".to_owned()));
    }

    #[test]
    fn forget_node_removes_entry() {
        let pc = ProxyClient::new();
        pc.register_node(nid(2), "127.0.0.1:9100".to_owned());
        pc.forget_node(nid(2));
        assert_eq!(
            pc.registered_nodes(),
            [] as [(kiseki_common::NodeId, std::string::String); 0]
        );
    }
}
