//! What a node answers on `/cluster/info` (ADR-008 rev 2).

/// Wire-shape mirror of `kiseki_server::web::api::ShardInfoJson` —
/// duplicated here so kiseki-client doesn't depend on kiseki-server.
/// The two structs MUST stay byte-equivalent on the wire; tests in
/// both crates round-trip the same fixture JSON.
///
/// Field semantics: ADR-008 rev 2 §"Wire shape".
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ShardInfoJson {
    /// UUID string form.
    pub shard_id: String,
    /// Owning namespace.
    pub namespace_id: String,
    /// Best-effort leader's `NodeId`. May be absent when the
    /// responding node has not yet observed a leader.
    #[serde(default)]
    pub leader_id: Option<u64>,
    /// Best-effort leader's data-port address (`host:port`).
    #[serde(default)]
    pub leader_data_addr: Option<String>,
    /// Hex-encoded 32-byte inclusive lower bound, prefixed `0x`.
    pub range_start: String,
    /// Hex-encoded 32-byte exclusive upper bound, prefixed `0x`.
    pub range_end: String,
}

/// Wire-shape mirror of `kiseki_server::web::api::PeerInfoJson`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PeerInfoJson {
    /// Peer `NodeId`.
    pub id: u64,
    /// Raft address.
    pub raft_addr: String,
    /// S3 address (`host:9000`).
    pub s3_addr: String,
    /// NFS address (`host:2049`).
    pub nfs_addr: String,
    /// Metrics address (`host:9090`).
    pub metrics_addr: String,
}

/// Wire-shape mirror of `kiseki_server::web::api::ClusterInfoResponse`.
/// kiseki-client deserializes the HTTP `/cluster/info` response into
/// this type; the typed surface keeps the client / server contract
/// readable in both crates.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ClusterInfoResponse {
    /// This node's `NodeId`.
    pub node_id: u64,
    /// This node's S3 address.
    pub s3_addr: String,
    /// This node's NFS address.
    pub nfs_addr: String,
    /// This node's metrics address.
    pub metrics_addr: String,
    /// Bootstrap-shard leader id (rev 1 retained).
    #[serde(default)]
    pub leader_id: Option<u64>,
    /// Bootstrap-shard leader S3 address (rev 1 retained).
    #[serde(default)]
    pub leader_s3: Option<String>,
    /// Cluster peers.
    pub peers: Vec<PeerInfoJson>,
    /// ADR-008 rev 2 per-shard leader map.
    #[serde(default)]
    pub shards: Vec<ShardInfoJson>,
}
