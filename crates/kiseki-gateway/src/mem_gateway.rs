//! In-memory gateway — wires Composition + Chunk + Crypto for protocol gateways.
//!
//! Handles the full data path: plaintext from protocol client → encrypt →
//! chunk store → composition metadata, and reverse for reads.
//!
//! Several `pub async fn` here became await-free after the 2026-05-05
//! `tokio::sync::Mutex` → `parking_lot::Mutex` conversion (the perf
//! spike). Their signatures stay async so the wide `.await` caller set
//! (BDD steps, profile drivers, `complete_multipart_internal` chain)
//! does not have to flip in lockstep — and any future re-introduction
//! of awaitable inner state would not become a breaking change.

#![allow(clippy::unused_async)]
#![allow(clippy::similar_names)]

use kiseki_chunk::dying::Stopwatch;
use kiseki_chunk::Held;
use kiseki_common::rights::view::View;
use kiseki_common::rights::{Identity, Requester, Rights};
use kiseki_control::control_audit::ControlAuditRecorder;
use std::sync::atomic::{AtomicU64, Ordering};

use std::sync::Arc;

use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{CompositionId, NamespaceId};
use kiseki_common::tenancy::DedupPolicy;
use kiseki_composition::composition::{CompositionOps, CompositionStore, ConditionalCheck};
use kiseki_composition::hydration_signal::{Judged, Outcome as Verdict};
use kiseki_composition::log_bridge;
use kiseki_composition::naming::{NameKey, NameKeySource as _};
use kiseki_composition::node::{NameCondition, NamedChange, NodeCreate, NodeKind};
use kiseki_composition::rights::{RightsNote, SealedRights};
use kiseki_composition::room::Room;
use kiseki_log::maintenance::Taken;
use kiseki_log::traits::Placed;

/// Pre-resolved children of the put-phase `HistogramVec` — one
/// `prometheus::Histogram` per fixed write-path phase label, so the
/// hot path observes without label hashing or prometheus's internal
/// `MetricVec` lock (#226 100k attempt: up to 9 observes per PUT).
struct PutPhaseChildren {
    encrypt: prometheus::Histogram,
    chunk_write: prometheus::Histogram,
    raft_commit: prometheus::Histogram,
    composition_record: prometheus::Histogram,
    inline_cache_insert: prometheus::Histogram,
    inline_store_put: prometheus::Histogram,
}

impl PutPhaseChildren {
    fn resolve(vec: &prometheus::HistogramVec) -> Self {
        Self {
            encrypt: vec.with_label_values(&["encrypt"]),
            chunk_write: vec.with_label_values(&["chunk_write"]),
            raft_commit: vec.with_label_values(&["raft_commit"]),
            composition_record: vec.with_label_values(&["composition_record"]),
            inline_cache_insert: vec.with_label_values(&["inline_cache_insert"]),
            inline_store_put: vec.with_label_values(&["inline_store_put"]),
        }
    }
}

/// Per-chunk landing record used by `MemGateway::write` to track each
/// piece of a multi-chunk composition for the post-write Raft delta.
struct ChunkLanded {
    id: kiseki_common::ids::ChunkId,
    ciphertext_len: u64,
    /// In the chunk store, so that the shard keeps a row for it. An inline
    /// piece travels in the delta.
    in_chunk_store: bool,
    /// Its compressed form is what is stored (ADR-044).
    is_packed: bool,
    /// Where its row will say it is, and so where it is written and looked
    /// for (I-L5).
    place: Vec<u64>,
}

/// A chunk, and where the row of this write will say it is.
type ChunkAt = (kiseki_common::ids::ChunkId, Vec<u64>);

/// `data` as it is cut into chunks. No data is one empty piece.
fn pieces_of(data: &[u8]) -> impl Iterator<Item = &[u8]> + Send {
    let empty = data.is_empty().then_some(data);
    empty
        .into_iter()
        .chain(data.chunks(MAX_PLAINTEXT_PER_CHUNK))
}

/// Maximum plaintext bytes per chunk on the write path.
///
/// Bug 4 (GCP 2026-05-04): without this cap the gateway emitted one
/// envelope per S3 PUT, so any payload larger than the fabric's
/// per-envelope cap (`FABRIC_CIPHERTEXT_MAX_BYTES = 256 MiB`) failed
/// cross-node replication with an h2 / "quorum lost" error. Splitting
/// at this boundary keeps every fabric envelope well under the cap
/// (AES-256-GCM ciphertext == plaintext length + headroom for the
/// envelope wrapper) while keeping per-PUT chunk count bounded for
/// metadata / refcount overhead.
pub const MAX_PLAINTEXT_PER_CHUNK: usize = 64 * 1024 * 1024;

/// A chunk up to this size may be a small object, whose bytes came with the log. Well above
/// `inline_ceiling_bytes`; a row does not say which kind it is.
const SMALL_AT_MOST: usize = 1 << 20;

/// Map a chunk-store write failure to a gateway error, surfacing an
/// out-of-space condition as a clean [`GatewayError::InsufficientStorage`]
/// (HTTP 507 / POSIX `ENOSPC`) rather than a generic 500. A full device
/// reports `device full` locally and, across the EC fabric, surfaces a
/// `quorum lost` wrapper whose chain still carries the underlying
/// `peer unavailable: ... device full` marker (the GH #115 chain); we
/// match the out-of-space markers on the rendered error.
///
/// We deliberately do NOT treat a *bare* `quorum lost` as out-of-space.
/// A fabric/replica quorum loss with no space marker (peers denied,
/// unreachable, or partitioned — e.g. the D-5 `2-of-3 quorum` scenario)
/// is a durability/availability failure, not a full pool: classifying it
/// as 507 `InsufficientStorage` tells the client "pool full" when the
/// pool has space, which is both wrong and un-actionable. Such errors
/// fall through to [`GatewayError::Upstream`] (HTTP 5xx, message
/// preserved) so the real `quorum lost` reason reaches the caller.
/// ADR-024 §"three-tier durability" cross-ref: map an S3-style
/// `req.tier` hint or a namespace `tier_policy` entry name into the
/// chunk-side [`kiseki_chunk::pool::DeviceClass`] the pool selector
/// honours as `preferred_class`. Recognised labels are the public
/// pool-class names (`fast`/`bulk`/`cold`) plus the literal device
/// class names (`nvme`/`ssd`/`hdd`). Anything else returns `None` so
/// the selector falls back to band-driven auto-routing.
fn device_class_from_label(label: &str) -> Option<kiseki_chunk::pool::DeviceClass> {
    use kiseki_chunk::pool::DeviceClass;
    match label.to_ascii_lowercase().as_str() {
        "fast" | "nvme" => Some(DeviceClass::NvmeSsd),
        "bulk" | "ssd" => Some(DeviceClass::Ssd),
        "cold" | "hdd" => Some(DeviceClass::Hdd),
        _ => None,
    }
}

fn map_chunk_write_error(e: &kiseki_chunk::ChunkError) -> GatewayError {
    // Too few nodes answered: the same write can succeed later.
    if matches!(e, kiseki_chunk::ChunkError::QuorumLost { .. }) {
        return GatewayError::ServiceUnavailable(e.to_string());
    }
    let rendered = e.to_string();
    let lower = rendered.to_ascii_lowercase();
    if lower.contains("device full")
        || lower.contains("largest free extent")
        || lower.contains("no space")
        || lower.contains("enospc")
    {
        GatewayError::InsufficientStorage(rendered)
    } else {
        GatewayError::Upstream(rendered)
    }
}

/// Copy the bytes of one chunk's plaintext that fall inside the
/// requested `[start, end)` range into `out`. Used by the range-aware
/// read path; pulled out so the cache-hit and cache-miss branches
/// share the same offset arithmetic.
///
/// `chunk_start_in_file` is the byte offset at which this chunk's
/// plaintext begins in the composition. The caller has already
/// verified that the chunk index falls within
/// `[first_chunk, last_chunk]`, so at least one byte of intersection
/// exists when the chunk's plaintext length matches the expected
/// `MAX_PLAINTEXT_PER_CHUNK`. The defensive `byte_lo < byte_hi`
/// guard handles the corner case of a short last chunk shorter than
/// the chunk arithmetic predicted (stale composition record, etc.)
/// without panicking.
fn copy_chunk_range_into(
    out: &mut Vec<u8>,
    plaintext: &[u8],
    chunk_start_in_file: usize,
    start: usize,
    end: usize,
) {
    let chunk_end_in_file = chunk_start_in_file.saturating_add(plaintext.len());
    let byte_lo = start.saturating_sub(chunk_start_in_file);
    let byte_hi = std::cmp::min(end, chunk_end_in_file).saturating_sub(chunk_start_in_file);
    let byte_hi = std::cmp::min(byte_hi, plaintext.len());
    if byte_lo < byte_hi {
        out.extend_from_slice(&plaintext[byte_lo..byte_hi]);
    }
}

use kiseki_crypto::aead::Aead;
use kiseki_crypto::chunk_id::derive_chunk_id;
use kiseki_crypto::envelope;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_view::view::{ViewOps, ViewStore};

use crate::error::GatewayError;
use crate::ops::{
    ByPin, Directory, FileNow, FileRef, GatewayOps, ListedFile, ListedObject, ListedPart, MadePin,
    NextVersion, ObjectAttributes, ObjectRef, ReadRequest, ReadResponse, ReadSurface, Sends, Tells,
    Upload, WriteRequest, WriteResponse,
};
use judge::Wants;
use kiseki_common::locks::LockOrDie;
use kiseki_common::time::is_too_far_ahead;
#[cfg(feature = "nfs")]
pub(crate) use quota::on_record as quota_on_record;
pub(crate) use quota::refused as quota_refused;
pub use quota::{CapacityTerms, NamespaceCapacity, PartsElsewhere};
use seal::Sealed;

mod asked;
mod changes;
mod file_rights;
pub mod judge;
mod leases;
mod made;
pub mod namespaces;
mod packed;
mod pins;
mod quota;
mod replaced;
pub mod rights;
mod seal;
pub mod unnamed;
pub use namespaces::NewNamespace;
pub use replaced::ReplacedSweep;
pub use unnamed::UnnamedObject;

/// First-touch namespace provisioner (ADR-033 §1 + §4).
///
/// The runtime injects an impl backed by the control-plane Raft
/// group so the gateway can auto-create multi-shard topology for any
/// namespace touched by the data path — without operator-side
/// `kiseki-admin namespace-create-sharded` plumbing. Without this
/// hook the gateway falls back to local-only single-shard
/// registration (`comps.add_namespace`), which routes every write
/// for that namespace through one Raft leader.
///
/// `provision` is contracted to be:
/// - **Made once** (ADR-059 D8): `Ok` means that this call made the namespace, with
///   its list and its name in the same step. If somebody has it already, or was
///   faster, the answer is [`namespaces::name_is_taken`]: whoever asked would
///   otherwise take somebody else's list for theirs.
/// - **Synchronous on the data path**: returns once the cluster-wide
///   shard topology is committed so the immediately-following gateway
///   write routes through `shard_map`. The data path serializes on
///   this call only when a namespace is made.
/// - **Recorded** (I-A7): the creation is in the audit log before it takes
///   effect. An error means the caller must not create the namespace itself.
#[async_trait::async_trait]
pub trait NamespaceProvisioner: Send + Sync {
    /// Make the namespace.
    async fn provision(&self, new: &NewNamespace) -> Result<(), GatewayError>;
}

/// ADR-048 §"Backpressure" — type alias for the per-pool slab-backlog
/// tracker registry. Boxes the deeply-nested map so the field type on
/// [`InMemoryGateway`] stays readable.
pub type SlabBacklogRegistry = Arc<
    parking_lot::RwLock<
        std::collections::HashMap<String, Arc<parking_lot::Mutex<kiseki_chunk::slab::SlabBacklog>>>,
    >,
>;

/// What a chunk write needs from the tenant's keys (GH #332).
struct ChunkKeys {
    tenant: kiseki_common::ids::OrgId,
    kek: kiseki_crypto::keys::TenantKek,
    /// When the tenant key entry these came from expires.
    not_after: std::time::Instant,
    dedup_key: Option<zeroize::Zeroizing<[u8; 32]>>,
    scope_key: zeroize::Zeroizing<[u8; 32]>,
}

fn tenant_key_error(e: kiseki_composition::sealing::DeltaCodecError) -> GatewayError {
    use kiseki_composition::sealing::DeltaCodecError;
    match e {
        DeltaCodecError::TenantShredded => {
            GatewayError::TenantShredded("the tenant was crypto-shredded; its data is gone".into())
        }
        _ => GatewayError::ServiceUnavailable(
            "tenant keys are unavailable on this node (GH #332); retry".into(),
        ),
    }
}

/// Whether an append refused with `e` may succeed if it is tried again.
fn append_retriable(e: &kiseki_log::error::LogError) -> bool {
    use kiseki_log::error::LogError as E;
    matches!(
        e,
        E::ShardSplitting(_)
            | E::LeaderUnavailable(_)
            | E::ForwardToLeader { .. }
            | E::QuorumLost(_)
            | E::Unavailable
            | E::ShardBusy { .. }
            | E::MaintenanceMode(_)
            | E::TenantKeyUnavailable(_)
            // The shard was split, and this node still waits for the new map.
            | E::KeyOutOfRange(_)
    )
}

/// A write whose delta the log refused. A surface keeps the client's data,
/// or says "not done", only for an error it can tell is retriable, so the
/// refusal keeps its kind.
fn append_error(what: &str, e: &kiseki_log::error::LogError) -> GatewayError {
    match e {
        kiseki_log::error::LogError::TenantShredded(_) => {
            tenant_key_error(kiseki_composition::sealing::DeltaCodecError::TenantShredded)
        }
        kiseki_log::error::LogError::LeaseFenced {
            current,
            taken_before,
        } => GatewayError::LeaseFenced {
            current: *current,
            taken_before: *taken_before,
        },
        e if append_retriable(e) => GatewayError::ServiceUnavailable(format!("{what}: {e}")),
        e => GatewayError::Upstream(format!("{what}: {e}")),
    }
}

/// A composition error from an operation on object names (I-L7): a key
/// that is missing or shredded keeps its own meaning, and is not an answer
/// about the object.
fn name_error(e: &kiseki_composition::error::CompositionError) -> GatewayError {
    match e {
        kiseki_composition::error::CompositionError::Name(k) => tenant_key_error(*k),
        kiseki_composition::error::CompositionError::PendingFull
        | kiseki_composition::error::CompositionError::MultipartChanged(_)
        | kiseki_composition::error::CompositionError::MultipartNotFinalized(_) => {
            GatewayError::ServiceUnavailable(e.to_string())
        }
        kiseki_composition::error::CompositionError::MultipartNotFound(_) => {
            GatewayError::NotFound(e.to_string())
        }
        kiseki_composition::error::CompositionError::NameIsDirectory
        | kiseki_composition::error::CompositionError::NameTaken => {
            GatewayError::AlreadyExists(e.to_string())
        }
        kiseki_composition::error::CompositionError::FileChanged => GatewayError::FileChanged,
        kiseki_composition::error::CompositionError::PartNotFound(_) => {
            GatewayError::InvalidArgument(e.to_string())
        }
        _ => GatewayError::Upstream(e.to_string()),
    }
}

/// The parts that a client lists, by the chunk that each `ETag` stands for.
fn listed_chunks(
    parts: &[ListedPart],
) -> Result<Vec<(u32, kiseki_common::ids::ChunkId)>, GatewayError> {
    let refused = |why: String| Err(GatewayError::InvalidArgument(why));
    if parts.is_empty() {
        return refused("the list has no parts".into());
    }
    if !parts.windows(2).all(|two| two[0].number < two[1].number) {
        return refused("the parts are not in the order of their numbers".into());
    }
    let mut listed = Vec::with_capacity(parts.len());
    for part in parts {
        let Some(chunk) = chunk_of_etag(&part.etag) else {
            return refused(format!("part {}: no such ETag", part.number));
        };
        listed.push((part.number, chunk));
    }
    Ok(listed)
}

/// The chunk that a part's `ETag` stands for: `upload_part` answers its id in hex.
fn chunk_of_etag(etag: &str) -> Option<kiseki_common::ids::ChunkId> {
    let digit = |c: &u8| {
        char::from(*c)
            .to_digit(16)
            .and_then(|d| u8::try_from(d).ok())
    };
    let digits: Vec<u8> = etag.as_bytes().iter().map(digit).collect::<Option<_>>()?;
    let digits: [u8; 64] = digits.try_into().ok()?;
    let byte = |i: usize| digits[2 * i] << 4 | digits[2 * i + 1];
    Some(kiseki_common::ids::ChunkId(std::array::from_fn(byte)))
}

/// A row this node holds for a write that is not in the log yet (I-V2). It
/// is dropped unless the write goes through, also when the client goes away
/// and the request is cancelled. A completion's upload is then open again,
/// for a retry or an abort.
struct HeldRow<'a> {
    compositions: &'a CompositionStore,
    id: Option<kiseki_common::ids::CompositionId>,
    upload: Option<&'a str>,
}

impl HeldRow<'_> {
    /// The write is acknowledged: the hydrator stores the row when it
    /// applies the delta, and reads wait for that.
    fn accept(mut self) {
        if let Some(id) = self.id.take() {
            self.compositions.accept_pending(id);
        }
    }
}

impl Drop for HeldRow<'_> {
    fn drop(&mut self) {
        match (self.id, self.upload) {
            (Some(id), Some(upload)) => self.compositions.undo_finalize(upload, id),
            (Some(id), None) => {
                self.compositions.discard_volatile(id);
            }
            (None, _) => {}
        }
    }
}

use kiseki_composition::multipart::MultipartState;

/// How a try of a completion ended: [`Outcome`], once it is decided.
enum Ended {
    Logged,
    Never,
    Unknown,
}

/// What a completion has to do, given the one before it.
enum Completion {
    /// Nothing: that one made this object.
    Done(kiseki_common::ids::CompositionId),
    /// Send what that one sent, if it may still say what it says about rights.
    Repeat(Box<kiseki_composition::multipart::SentCompletion>),
    /// Write the object.
    New,
}

/// What became of a completion that was sent.
enum Outcome {
    /// It is in the log, and applied here.
    Logged,
    /// It is not in the log and will not be.
    Never,
    /// This node took a base that may lead past it, and has no row of it: it is not in the log
    /// and will not be, or its object is gone since.
    Unknown,
    /// The log may still take it.
    Open,
}

/// Where the system master key is installed (GH #109), shareable with
/// whatever else must see the same key (GH #332: the delta codec's key
/// source). Empty while the node is keyless.
pub use crate::master_keys::MasterKeySlot;

/// In-memory gateway backed by composition store, chunk store, and crypto.
///
/// Uses `tokio::sync::Mutex` for interior mutability so `GatewayOps` methods can
/// take `&self`, enabling concurrent access.
pub struct InMemoryGateway {
    /// Shared with the Phase 16f composition hydrator (`compositions_handle`)
    /// so leader-emitted Create deltas land in the same store the gateway
    /// reads from on followers.
    compositions: Arc<CompositionStore>,
    /// Lock-free namespace metadata cache for the write hot path.
    /// `add_namespace` populates this; `setattr` invalidates. The
    /// gateway's `write` no longer needs to acquire the composition
    /// mutex just to check `ns.read_only` for the simple non-
    /// conditional path — saves one tokio-Mutex round-trip per
    /// write under contention. (2026-05-05 perf spike, option #3.)
    namespace_meta: std::sync::Arc<
        parking_lot::RwLock<
            std::collections::HashMap<kiseki_common::ids::NamespaceId, NamespaceMeta>,
        >,
    >,
    chunks: Arc<dyn AsyncChunkOps>,
    aead: Aead,
    /// The system master key, installed when the node obtains it from
    /// the keyserver (GH #109). Empty until then: every seal and open
    /// refuses with [`GatewayError::ServiceUnavailable`] rather than
    /// use a stand-in key.
    master_key: MasterKeySlot,
    dedup_policy: DedupPolicy,
    /// Per-tenant keys (ADR-003 Rev 2, GH #332): the KEK that wraps each
    /// chunk's secret and the root its dedup and secret keys derive
    /// from. `None`: every chunk seal and open refuses (fail closed).
    tenant_keys: Option<Arc<crate::tenant_key_cache::TenantKeyCache>>,
    /// #111: re-issues a write to the shard leader when this node is a
    /// follower for the target shard (`ForwardToLeader`). When wired,
    /// distributed-multi-shard writes commit for every ingress (S3 / NFS
    /// / FUSE / native), not just the native proxy path. `None` →
    /// single-node / tests → the old `ForwardToLeader` error surfaces.
    forwarder: Option<Arc<dyn kiseki_log::traits::AppendForwarder>>,
    /// `parking_lot::RwLock`: read-mostly (every gateway read takes
    /// a read lock; only the stream processor's 100 ms watermark
    /// advance takes a write lock). `std::sync::Mutex` here was a
    /// 9.78% CPU hog on the post-V3+LRU native flame at 64 KiB GET
    /// — sixteen concurrent readers all serialized through one
    /// futex.
    view_store: Option<Arc<parking_lot::RwLock<ViewStore>>>,
    /// I-CS2: per shard, when this node last confirmed its store covers
    /// the shard's log (see [`ShardReadConfirm`]).
    /// Read pins (I-V4).
    pins: pins::KnownPins,
    read_confirm: std::sync::Mutex<
        std::collections::HashMap<kiseki_common::ids::ShardId, Arc<ShardReadConfirm>>,
    >,
    /// I-CS2: the control plane's confirmed read, when this node runs one.
    control_read: std::sync::RwLock<Option<Arc<dyn ControlReadIndex>>>,
    /// I-CS2: when this node last confirmed its namespace registry and shard
    /// map against the control-plane leader.
    control_confirm: ShardReadConfirm,
    /// ADR-059: what the control plane keeps of rights, when this node runs one.
    rights_source: std::sync::RwLock<Option<Arc<dyn rights::RightsSource>>>,
    /// Total gateway requests (reads + writes).
    pub requests_total: AtomicU64,
    /// Cumulative bytes written through the gateway.
    pub bytes_written: AtomicU64,
    /// Cumulative bytes read through the gateway.
    pub bytes_read: AtomicU64,
    /// See [`GatewayOps::write_memory`].
    write_memory: Arc<crate::write_memory::WriteMemory>,
    /// Inline data threshold (ADR-030). Files with encrypted payload
    /// at or below this size are stored inline in the delta payload
    /// instead of as chunk extents. 0 = disable inline.
    inline_threshold: u64,
    /// ADR-048 — optional cold-tier `SlabStore`. When wired, the
    /// gateway's read path branches on `Composition.location_for(i)`
    /// and serves Cold chunks through this store; Hot chunks
    /// continue through the chunk fabric. Empty by default; the
    /// runtime registers a `FabricSlabStore` after constructing the
    /// chunk-cluster fabric.
    slab_store: std::sync::RwLock<Option<Arc<dyn kiseki_chunk::slab::SlabStore>>>,
    /// ADR-048 §"Backpressure" — per-pool slab-backlog tracker the
    /// compactor maintains. The gateway reads
    /// `is_over_threshold(now)` to gate `is_async_ack_eligible`.
    slab_backlog: std::sync::RwLock<Option<SlabBacklogRegistry>>,
    /// ADR-030 §3 + 2026-05-31 amendment — per-shard live inline
    /// threshold map. Populated by the runtime's per-shard recompute
    /// task (`shard_inline_threshold`) on every `SetShardConfig`
    /// commit. When present for a shard, this value overrides
    /// `inline_threshold` on the write path; absent → fall back to
    /// the global value (test fixtures, fresh shard before first
    /// recompute). Read on every write via `effective_inline_threshold`.
    per_shard_inline_threshold:
        Arc<parking_lot::RwLock<std::collections::HashMap<kiseki_common::ids::ShardId, u64>>>,
    /// Inline content store for small-file reads (ADR-030).
    small_store: Option<Arc<dyn kiseki_common::inline_store::InlineStore>>,
    /// Shard map store for multi-shard routing (ADR-033).
    /// When present, `write_shard` routes by `hashed_key`; with it, the one
    /// namespace that has no map. When absent, a namespace has one shard, its
    /// `shard_id`.
    shard_map: std::sync::RwLock<
        Option<(
            Arc<kiseki_control::shard_topology::NamespaceShardMapStore>,
            Option<NamespaceId>,
        )>,
    >,
    /// Optional shared workflow table (ADR-021 §3.b). When attached,
    /// the data-path validates `x-kiseki-workflow-ref` headers against
    /// active workflows declared via the advisory gRPC service. Hits
    /// become observable via `kiseki_gateway_workflow_ref_writes_total
    /// {result}` (`valid` / `invalid` / `absent`). Misses fall through
    /// to a normal write (I-WA1: header is advisory, never blocks the
    /// data path). The gateway never mutates the table — only reads.
    known_workflows: std::sync::RwLock<Option<Arc<kiseki_advisory::workflow::Known>>>,
    /// Per-result counter for `workflow_ref` header validation.
    /// Indexed `[absent, valid, invalid]` — three buckets keep us out
    /// of a `HashMap` on the hot path. Reset to 0 on construction;
    /// scraped via `workflow_ref_writes_total(result)`.
    workflow_ref_writes: [AtomicU64; 3],
    /// Optional Prometheus counter mirror (`kiseki_gateway_workflow_
    /// ref_writes_total{result=...}`). When set, every `workflow_ref`
    /// validation also `.inc()`s the labeled counter so the
    /// `/metrics` endpoint scrapes the live count without polling
    /// the atomic. Tests + single-node deployments without metrics
    /// wiring leave this `None` and fall back to the atomic.
    workflow_ref_writes_metric: std::sync::RwLock<Option<Arc<prometheus::IntCounterVec>>>,
    /// Optional Prometheus counter mirror for `kiseki_chunk_write_
    /// bytes` (cumulative bytes the gateway has written through the
    /// chunk store, including the inline + chunk + EC paths). The
    /// runtime wires this from `metrics::Metrics::chunk_write_bytes`
    /// so `/metrics` always reflects the gateway's atomic
    /// `bytes_written`. Without the wiring, the metric stays at 0
    /// even under load — the GCP 2026-05-02 perf cluster surfaced
    /// this. Optional so tests + library users without metrics
    /// configured aren't forced to set it.
    chunk_write_bytes_metric: std::sync::RwLock<Option<Arc<prometheus::IntCounter>>>,
    /// Optional Prometheus counter mirror for `kiseki_chunk_read_
    /// bytes` — same shape as `chunk_write_bytes_metric`.
    chunk_read_bytes_metric: std::sync::RwLock<Option<Arc<prometheus::IntCounter>>>,
    /// Optional histogram for `kiseki_gateway_get_phase_duration_
    /// seconds{phase}` (phases: `composition_lookup`, `chunk_fetch`,
    /// `decrypt`). Wired by the runtime so an operator can read off
    /// where time goes inside a single GET. Without this the only
    /// signal is end-to-end request duration and we can't separate
    /// metadata-lookup time from chunk-fetch time from decrypt time.
    /// `None` in tests + library callers that don't wire metrics.
    get_phase_duration_metric: std::sync::RwLock<Option<Arc<prometheus::HistogramVec>>>,
    /// Optional histogram for `kiseki_gateway_put_phase_duration_
    /// seconds{phase}` (phases: `encrypt`, `chunk_write`, `raft_commit`,
    /// `composition_record`). `raft_commit` is a sub-span of
    /// `composition_record` — the Raft/forward commit latency, split out
    /// (#126) so the multi-node write bottleneck decomposes from metrics.
    /// Symmetric to `get_phase_duration_metric` for the write path.
    put_phase_duration_metric: std::sync::RwLock<Option<Arc<prometheus::HistogramVec>>>,
    /// Pre-resolved per-phase children of `put_phase_duration_metric`
    /// (#226 100k attempt) — `with_label_values` per observe costs a
    /// label hash + prometheus-internal lock, ×9 phases per PUT.
    put_phase_children: std::sync::RwLock<Option<Arc<PutPhaseChildren>>>,
    /// Candidate cluster nodes used by the placement function
    /// (Phase 16b step 2). The full set of node ids; the actual
    /// per-chunk placement is the rendezvous-hashing-selected
    /// subset of size `target_copies`.
    cluster_placement: Vec<u64>,
    /// Number of fragments stamped into `NewChunkMeta.placement`
    /// per fresh write (Phase 16c step 2). 0 means "carry the whole
    /// `cluster_placement` list" — kept as a backwards-compatible
    /// fallback for clusters that haven't been updated to set a
    /// target. Production runtimes set this from the per-cluster-
    /// size durability defaults table.
    target_copies: usize,
    /// A write that took longer than this asks the nodes again whether they
    /// have its chunks (I-C2).
    ask_again_after: std::time::Duration,
    /// Optional read-path retry metrics (ADR-040 §D7 + §D10 — F-4
    /// closure). When `Some`, the read path increments
    /// `read_retry_total` on every retry-loop hit and
    /// `read_retry_exhausted_total` on every budget-exhausted miss.
    /// Tests and single-node deployments that don't wire metrics
    /// get no-op behavior.
    retry_metrics: Option<Arc<crate::metrics::GatewayRetryMetrics>>,
    /// Optional fsync-pending hooks. When set, `GatewayOps::fsync_pending`
    /// invokes them in order; each one is responsible for forcing a
    /// real fsync on its store (composition fjall, chunk-store
    /// device, etc.). Wired by the runtime when group-commit is on
    /// so FUSE / NFS clients calling `fsync(2)` get POSIX-compliant
    /// durability under the eventual-durability optimization.
    ///
    /// `Vec` rather than `Option<Box>` so the runtime can register
    /// multiple subsystems independently without re-entrancy.
    /// Each closure runs synchronously on a `spawn_blocking` worker
    /// inside the RPC; failures propagate as `GatewayError`.
    #[allow(clippy::type_complexity)]
    fsync_hooks: std::sync::RwLock<
        Vec<Arc<dyn Fn() -> Result<(), crate::error::GatewayError> + Send + Sync>>,
    >,
    /// Chunk plaintext cache (Phase 15c.5 perf fix). Chunks are
    /// content-addressed (`chunk_id` = HMAC over plaintext + salt)
    /// so caching decrypted bytes by `chunk_id` is correct: the
    /// same id always yields the same plaintext and chunks are
    /// immutable.
    ///
    /// The cache eliminates re-decryption on sequential NFS reads:
    /// without it, every NFS3 READ call (kernel chunks at ~1 MiB)
    /// re-decrypts every chunk in the composition, turning a
    /// 32 MiB / 32 reads sequence into 32x redundant decrypt work.
    /// Measured baseline before this cache: 0.7 MB/s `NFSv3`
    /// `seq-read`.
    ///
    /// Bounded eviction: when the cache exceeds `MAX_CACHE_BYTES`
    /// (256 MiB), oldest entries are dropped FIFO. Memory pressure
    /// is bounded; correctness is unaffected because the chunk store
    /// is the source of truth.
    /// `parking_lot::Mutex` not `std::sync::Mutex`: locked twice per
    /// read (cache check + cache insert), once per chunk. With 16
    /// concurrent readers std's futex contention costed ~11% of CPU
    /// on the post-V3+LRU native flame at 64 KiB GET. `parking_lot`'s
    /// adaptive spin + word-sized lock body is meaningfully cheaper
    /// for short, contended critical sections.
    decrypt_cache: parking_lot::Mutex<DecryptCache>,
    /// First-touch namespace provisioner (ADR-033). When wired,
    /// a new namespace is made through the control-plane Raft
    /// group to register a multi-shard topology for namespaces
    /// touched for the first time. Without this, fresh-namespace
    /// PUTs land on a single primary shard and PUT throughput
    /// collapses to one Raft leader.
    namespace_provisioner: std::sync::RwLock<Option<Arc<dyn NamespaceProvisioner>>>,
    /// `I-T2`: see [`quota::PartsElsewhere`].
    parts_elsewhere: std::sync::OnceLock<Arc<dyn PartsElsewhere>>,
    quota_looks: quota::Looks,
    quota_waits: quota::Waits,
    /// Set once, when the server starts.
    changes_policies: std::sync::OnceLock<Arc<dyn rights::ChangesPolicies>>,
    /// Where a change of a file's rights is recorded before it is made.
    rights_records: std::sync::OnceLock<Arc<dyn ControlAuditRecorder>>,
    /// What the namespaces made here are called, and whose each is. `ListBuckets` has
    /// only these where nothing keeps the names: on a server of one node.
    names_here: std::sync::Mutex<
        std::collections::HashMap<
            kiseki_common::ids::NamespaceId,
            (kiseki_common::ids::OrgId, String),
        >,
    >,
    /// This node's Raft id — the tie-breaker baked into every
    /// `PerspectiveSeq` so two writes ingressed on different nodes in
    /// the same physical millisecond still totally order (ADR-047 §1).
    node_id: kiseki_common::ids::NodeId,
    /// Per-node hybrid logical clock — the ingress total-order source
    /// (ADR-047 §1). `next_perspective_seq` ticks it with the current
    /// wall-ms and returns the assigned [`kiseki_log::intent::PerspectiveSeq`].
    perspective_clock: std::sync::Mutex<crate::perspective::PerspectiveClock>,
}

/// Lock-free snapshot of the namespace metadata fields the write hot
/// path needs. Cached by the gateway so a simple non-conditional
/// PUT doesn't acquire the composition mutex just to look up
/// `ns.read_only`.
#[derive(Clone, Copy, Debug)]
struct NamespaceMeta {
    read_only: bool,
}

impl NamespaceMeta {
    fn from_namespace(ns: &kiseki_composition::namespace::Namespace) -> Self {
        Self {
            read_only: ns.read_only,
        }
    }
}

const MAX_CACHE_BYTES: usize = 256 * 1024 * 1024;
/// Default plaintext TTL for the decrypt cache. Matches F-CC3's
/// 30-second exposure-window contract for cached plaintext under
/// crypto-shred. Operators with stricter requirements set
/// `KISEKI_DECRYPT_CACHE_TTL_MS=0` to disable the cache (sacrifice
/// throughput for zero residual exposure).
const DEFAULT_CACHE_TTL_MS: u64 = 30_000;

/// Read the configured plaintext-cache TTL from
/// `KISEKI_DECRYPT_CACHE_TTL_MS` (milliseconds). `0` disables the
/// cache; unset uses the default. Parsed at gateway construction
/// time; subsequent env changes do not retroactively affect a
/// running gateway.
fn read_decrypt_cache_ttl() -> std::time::Duration {
    let ms = std::env::var("KISEKI_DECRYPT_CACHE_TTL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_CACHE_TTL_MS);
    std::time::Duration::from_millis(ms)
}

/// Adapter that translates the gateway's protocol-shaped
/// [`crate::ops::WriteConditional`] into the composition store's
/// transport-agnostic [`ConditionalCheck`] trait. Lives only for the
/// duration of a single `create_with_name_conditional` call — borrows
/// the conditional from the request. What it says has no name in it: it
/// goes to the server's log and to the audit log (I-A3).
struct ConditionalCheckAdapter<'a> {
    cond: &'a crate::ops::WriteConditional,
}

impl ConditionalCheck for ConditionalCheckAdapter<'_> {
    fn check(&self, existing: Option<CompositionId>) -> Result<(), String> {
        match (self.cond, existing) {
            (crate::ops::WriteConditional::IfNoneMatch, Some(_)) => {
                Err("the object already exists; If-None-Match: * requires it not to".into())
            }
            (crate::ops::WriteConditional::IfMatch(_), None) => {
                Err("the object does not exist; If-Match requires existing match".into())
            }
            (crate::ops::WriteConditional::IfMatch(want), Some(got)) if *want != got => {
                Err(format!(
                    "the object's etag does not match (have {}, want {})",
                    got.0, want.0
                ))
            }
            _ => Ok(()),
        }
    }
}

/// Per-entry plaintext with bookkeeping for TTL + zeroize-on-drop.
/// `Zeroizing<Vec<u8>>` clears the bytes when the entry is evicted
/// (or the whole cache is wiped on a crypto-shred signal). Without
/// this wrapper a plain `Vec<u8>` only deallocates on drop — the
/// memory pages stay populated with plaintext until the allocator
/// reuses them, leaving a residual-exposure window beyond the TTL.
struct DecryptCacheEntry {
    /// `Arc<Zeroizing<Vec<u8>>>`: the Arc lets `get` return a cheap
    /// refcount-bump under the cache mutex (no full Vec clone), so
    /// concurrent readers don't serialize through a memcpy. The
    /// `Zeroizing` inner still scrubs the bytes when the last Arc
    /// reference drops — crypto-shred semantics preserved (a reader
    /// that's actively slicing the plaintext keeps it alive past
    /// cache eviction, and the bytes are zeroed when that reader
    /// also releases its Arc).
    ///
    /// Pre-2026-05-09: `Zeroizing<Vec<u8>>` only — every `get` did a
    /// full Vec clone under the `parking_lot::Mutex`, forcing all
    /// concurrent readers to serialize through one memcpy. The
    /// in-process probe in `tests/get_concurrency_scaling.rs` showed
    /// flat aggregate throughput at c=1/4/16/64 (8.2/8.1/8.1/7.8 Gbps)
    /// — exactly the GET-asymmetry shape from the 2026-05-07 GCP
    /// `compact` run.
    plaintext: Arc<zeroize::Zeroizing<Vec<u8>>>,
    /// The earlier of insert time + the cache TTL and the expiry of the
    /// tenant key cache entry the plaintext was opened with (I-K15,
    /// I-CC12: cached plaintext must not outlive its key, GH #332).
    expires_at: std::time::Instant,
}

#[derive(Default)]
struct DecryptCache {
    /// Insertion-ordered (`chunk_id` → entry) for FIFO eviction.
    /// FIFO is good enough — sequential reads on a single composition
    /// hit the same chunk repeatedly within a short window, so even
    /// FIFO retains the hot chunk for the duration of a streaming
    /// read.
    map: std::collections::HashMap<kiseki_common::ids::ChunkId, DecryptCacheEntry>,
    /// Eviction queue: front = oldest. Pop here when total exceeds cap.
    queue: std::collections::VecDeque<kiseki_common::ids::ChunkId>,
    /// Sum of `plaintext.len()` across the map.
    total_bytes: usize,
    /// Per-entry TTL. Reads observe expiry as a miss and the entry
    /// is removed (and zeroized via `Zeroizing`) on the next mutation
    /// of the cache or on the next read. `Duration::ZERO` disables
    /// the cache entirely (every read does a fresh decrypt).
    ttl: std::time::Duration,
}

impl DecryptCache {
    fn new(ttl: std::time::Duration) -> Self {
        Self {
            map: std::collections::HashMap::new(),
            queue: std::collections::VecDeque::new(),
            total_bytes: 0,
            ttl,
        }
    }

    /// `false` when `KISEKI_DECRYPT_CACHE_TTL_MS=0` made every
    /// `insert` a no-op. The inline PUT path branches on this: with
    /// the cache disabled it must keep the synchronous
    /// `small_store.put` or async-ack read-your-writes would have a
    /// hole until the state-machine apply lands the delta-borne copy.
    fn is_enabled(&self) -> bool {
        !self.ttl.is_zero()
    }

    fn get(
        &mut self,
        id: &kiseki_common::ids::ChunkId,
    ) -> Option<Arc<zeroize::Zeroizing<Vec<u8>>>> {
        let entry = self.map.get(id)?;
        if !self.ttl.is_zero() && std::time::Instant::now() > entry.expires_at {
            // TTL expired — evict on read so the residual-exposure
            // window is bounded by the TTL rather than the FIFO
            // eviction pressure. The Zeroizing drop clears the bytes
            // when the last Arc reference (this map slot + any
            // in-flight reader holding an earlier `get` result) is
            // dropped.
            let _ = self.evict(id);
            return None;
        }
        // Arc clone — refcount bump only, no memcpy. Caller derefs
        // through Arc → Zeroizing → Vec → &[u8] to slice the
        // plaintext.
        Some(entry.plaintext.clone())
    }

    /// Cache `plaintext` until the TTL or `not_after`, whichever is
    /// first. `not_after` is the expiry of the tenant key entry that
    /// opened (or sealed) it.
    fn insert(
        &mut self,
        id: kiseki_common::ids::ChunkId,
        plaintext: Vec<u8>,
        not_after: std::time::Instant,
    ) {
        if self.ttl.is_zero() {
            return; // cache disabled
        }
        if self.map.contains_key(&id) {
            return; // duplicate insert — keep the existing entry
        }
        let len = plaintext.len();
        self.total_bytes += len;
        let entry = DecryptCacheEntry {
            plaintext: Arc::new(zeroize::Zeroizing::new(plaintext)),
            expires_at: std::cmp::min(std::time::Instant::now() + self.ttl, not_after),
        };
        self.map.insert(id, entry);
        self.queue.push_back(id);
        while self.total_bytes > MAX_CACHE_BYTES {
            let Some(victim) = self.queue.pop_front() else {
                break;
            };
            if let Some(v) = self.map.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(v.plaintext.len());
                // `v` is dropped here — Zeroizing clears the bytes.
            }
        }
    }

    /// Evict a single entry by id. Used on TTL expiry on read; the
    /// `Zeroizing` drop clears the plaintext bytes.
    fn evict(&mut self, id: &kiseki_common::ids::ChunkId) -> Option<DecryptCacheEntry> {
        let entry = self.map.remove(id)?;
        self.total_bytes = self.total_bytes.saturating_sub(entry.plaintext.len());
        // queue retains the id but the next FIFO sweep will skip
        // missing keys; cheaper than a linear scan here.
        Some(entry)
    }

    /// Wipe every entry. Called on a crypto-shred signal from the
    /// keymanager (e.g., a tenant-key rotation that destroys the
    /// previous epoch). Every plaintext byte is zeroized via the
    /// `Zeroizing` drop.
    fn wipe(&mut self) {
        self.map.clear(); // drops every Zeroizing → bytes cleared
        self.queue.clear();
        self.total_bytes = 0;
    }
}

impl InMemoryGateway {
    /// Create a new in-memory gateway with the given crypto material.
    ///
    /// Uses `CrossTenant` dedup policy by default. Call
    /// `with_dedup_policy` to configure per-tenant isolation (I-X2).
    #[must_use]
    pub fn new(
        compositions: CompositionStore,
        chunks: Arc<dyn AsyncChunkOps>,
        master_key: SystemMasterKey,
    ) -> Self {
        let gw = Self::new_keyless(compositions, chunks);
        gw.install_master_key(master_key);
        // Tenant keys held in this process only: random per tenant, never
        // persisted, never shredded. For an in-memory gateway with no
        // keyserver (tests, embedded use); the server wires its
        // keyserver-backed cache with `with_tenant_keys`.
        let slot = Arc::clone(&gw.master_key);
        gw.with_tenant_keys(Arc::new(crate::tenant_key_cache::TenantKeyCache::new(
            Arc::new(crate::tenant_key_cache::InProcessTenantKeys::default()),
            Arc::new(move || slot.load_full()),
            crate::tenant_key_cache::MAX_TTL,
        )))
    }

    /// A gateway with no system master key yet (GH #109). Reads and
    /// writes refuse with [`GatewayError::ServiceUnavailable`] until
    /// [`Self::install_master_key`] is called.
    #[must_use]
    pub fn new_keyless(compositions: CompositionStore, chunks: Arc<dyn AsyncChunkOps>) -> Self {
        // Prime the lock-free namespace_meta cache from whatever's
        // already in the store. add_namespace was historically the
        // only path that populated this cache, so a gateway built
        // from a pre-populated store (test setup, restart, hydration)
        // would silently skip the `read_only` check on every PUT
        // until a follow-up gateway.add_namespace landed. Snapshot
        // here so the gateway and the store agree from t=0.
        let namespace_meta_init: std::collections::HashMap<NamespaceId, NamespaceMeta> =
            compositions
                .list_namespaces()
                .iter()
                .map(|ns| (ns.id, NamespaceMeta::from_namespace(ns)))
                .collect();
        let compositions = Arc::new(compositions);
        Self {
            compositions,
            chunks,
            aead: Aead::new(),
            master_key: Arc::new(arc_swap::ArcSwapOption::empty()),
            dedup_policy: DedupPolicy::CrossTenant,
            tenant_keys: None,
            forwarder: None,
            view_store: None,
            read_confirm: std::sync::Mutex::new(std::collections::HashMap::new()),
            pins: pins::KnownPins::default(),
            control_read: std::sync::RwLock::new(None),
            rights_source: std::sync::RwLock::new(None),
            control_confirm: ShardReadConfirm::default(),
            requests_total: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            write_memory: crate::write_memory::WriteMemory::of_this_node(),
            inline_threshold: 0, // disabled by default; set via with_inline_threshold
            slab_store: std::sync::RwLock::new(None),
            slab_backlog: std::sync::RwLock::new(None),
            per_shard_inline_threshold: Arc::new(parking_lot::RwLock::new(
                std::collections::HashMap::new(),
            )),
            small_store: None,
            shard_map: std::sync::RwLock::new(None),
            known_workflows: std::sync::RwLock::new(None),
            workflow_ref_writes: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
            workflow_ref_writes_metric: std::sync::RwLock::new(None),
            chunk_write_bytes_metric: std::sync::RwLock::new(None),
            chunk_read_bytes_metric: std::sync::RwLock::new(None),
            get_phase_duration_metric: std::sync::RwLock::new(None),
            put_phase_duration_metric: std::sync::RwLock::new(None),
            put_phase_children: std::sync::RwLock::new(None),
            cluster_placement: Vec::new(),
            target_copies: 0,
            ask_again_after: kiseki_chunk::dying::ASK_AGAIN_AFTER,
            retry_metrics: None,
            fsync_hooks: std::sync::RwLock::new(Vec::new()),
            decrypt_cache: parking_lot::Mutex::new(DecryptCache::new(read_decrypt_cache_ttl())),
            namespace_meta: std::sync::Arc::new(parking_lot::RwLock::new(namespace_meta_init)),
            namespace_provisioner: std::sync::RwLock::new(None),
            changes_policies: std::sync::OnceLock::new(),
            rights_records: std::sync::OnceLock::new(),
            names_here: std::sync::Mutex::default(),
            parts_elsewhere: std::sync::OnceLock::new(),
            quota_looks: quota::Looks::default(),
            quota_waits: quota::Waits::default(),
            // ADR-047: default to node 0. The runtime calls `with_node_id`
            // to wire the real id; single-node / in-memory tests keep 0.
            // Decoupled-ack is THE write path for async-eligible surfaces —
            // no capability gate (per-surface synchronous semantic is
            // selected via `WriteSurface::is_async_ack_eligible`).
            node_id: kiseki_common::ids::NodeId(0),
            perspective_clock: std::sync::Mutex::new(crate::perspective::PerspectiveClock::new(
                kiseki_common::ids::NodeId(0),
                0,
            )),
        }
    }

    /// ADR-047 — set this node's Raft id, the tie-breaker for every minted
    /// `PerspectiveSeq`. Re-seeds the per-node perspective clock so the HLC
    /// carries the right `node_id` from t=0. Call BEFORE any write.
    ///
    /// `starts` is how often this node has started, counted durably: a node
    /// that starts again must not mint a sequence that it minted before
    /// (ADR-047 R3-0).
    #[must_use]
    pub fn with_node_id(mut self, node_id: u64, starts: u32) -> Self {
        let nid = kiseki_common::ids::NodeId(node_id);
        self.node_id = nid;
        self.perspective_clock =
            std::sync::Mutex::new(crate::perspective::PerspectiveClock::new(nid, starts));
        self
    }

    /// The time that sequences are given from: the wall clock, or what the
    /// shards have settled if that is later (ADR-047 R3-4). At or below the
    /// settled floor a write would be refused, also one of a node whose clock
    /// is behind.
    fn ingress_ms(&self) -> u64 {
        let settled = self.compositions.log().map_or(0, |log| log.settled_ms());
        wall_clock_ms().max(settled)
    }

    /// Mint the next ingress total-order [`kiseki_log::intent::PerspectiveSeq`]
    /// (ADR-047 §1).
    fn next_perspective_seq(&self) -> kiseki_log::intent::PerspectiveSeq {
        let now_ms = self.ingress_ms();
        let mut clock = self
            .perspective_clock
            .lock()
            .lock_or_die("mem_gateway.perspective_clock");
        clock.mint(now_ms)
    }

    /// Attach the copy of the workflow table (ADR-021 §3.b, §12 D8). The data-path
    /// uses it to validate `x-kiseki-workflow-ref` headers against
    /// active workflows declared via the advisory gRPC service. The
    /// table replaces it before a declaration is answered, so a `DeclareWorkflow` RPC is observable to the next
    /// S3 PUT immediately, without an out-of-band sync window.
    pub fn set_known_workflows(&self, known: Arc<kiseki_advisory::workflow::Known>) {
        *self
            .known_workflows
            .write()
            .lock_or_die("mem_gateway.known_workflows") = Some(known);
    }

    /// Wipe the plaintext decrypt cache. Every cached plaintext byte is
    /// zeroized via the `Zeroizing` drop. Returns the number of entries
    /// wiped.
    ///
    /// **NOT WIRED. Nothing calls this.** The previous version of this
    /// comment said it was "called by the runtime on crypto-shred signals
    /// from the keymanager" and that the return value was "for the audit
    /// event". Neither is true: this function has no callers anywhere,
    /// `kiseki-server` has no crypto-shred signal handling (only the
    /// `kiseki_crypto_shred_total` metric and the `kiseki-admin` CLI
    /// subcommand), and no audit event exists for it.
    ///
    /// The cache is otherwise live — inserted at the two decrypt sites and
    /// read on the chunk-read path — so **plaintext bytes currently
    /// outlive a crypto-shred of their tenant key by up to one
    /// `read_decrypt_cache_ttl`**. Server-side counterpart of I-CC7 / N2.
    /// Escalated in
    /// `specs/escalations/2026-12-13-comments-that-claim-wiring-that-does-not-exist.md`
    /// §1; the shred-signal subscriber that should call this is specified
    /// in ADR-057 §1 and §5.
    pub fn wipe_decrypt_cache(&self) -> usize {
        let mut cache = self.decrypt_cache.lock();
        let n = cache.map.len();
        cache.wipe();
        n
    }

    /// Register a fsync-pending hook. Called by the runtime when
    /// group-commit is enabled on a backing store (composition
    /// fjall, chunk-store device). Each hook runs synchronously
    /// inside `GatewayOps::fsync_pending` to honor POSIX
    /// `fsync(2)` semantics for FUSE / NFS clients.
    #[allow(clippy::type_complexity)]
    pub fn register_fsync_hook(
        &self,
        hook: Arc<dyn Fn() -> Result<(), crate::error::GatewayError> + Send + Sync>,
    ) {
        self.fsync_hooks
            .write()
            .lock_or_die("mem_gateway.fsync_hooks")
            .push(hook);
    }

    /// Snapshot the `workflow_ref` counters as
    /// `[absent, valid, invalid]`. Used by metrics/observability —
    /// the BDD harness scrapes these to assert end-to-end behavior of
    /// the header validation path.
    #[must_use]
    pub fn workflow_ref_writes_total(&self) -> [u64; 3] {
        [
            self.workflow_ref_writes[0].load(Ordering::Relaxed),
            self.workflow_ref_writes[1].load(Ordering::Relaxed),
            self.workflow_ref_writes[2].load(Ordering::Relaxed),
        ]
    }

    /// Attach a Prometheus counter for `workflow_ref` outcomes. The
    /// runtime wires the registered `kiseki_gateway_workflow_ref_
    /// writes_total` counter so metrics scrapes return live values.
    pub fn set_workflow_ref_writes_metric(&self, counter: Arc<prometheus::IntCounterVec>) {
        *self
            .workflow_ref_writes_metric
            .write()
            .lock_or_die("mem_gateway.unknown") = Some(counter);
    }

    /// Attach Prometheus counters for chunk byte traffic. The
    /// gateway's existing `bytes_written`/`bytes_read` `AtomicU64s`
    /// are mirrored to these counters per-request so `/metrics`
    /// scrapes always reflect the live values.
    pub fn set_chunk_byte_metrics(
        &self,
        write_bytes: Arc<prometheus::IntCounter>,
        read_bytes: Arc<prometheus::IntCounter>,
    ) {
        *self
            .chunk_write_bytes_metric
            .write()
            .lock_or_die("mem_gateway.unknown") = Some(write_bytes);
        *self
            .chunk_read_bytes_metric
            .write()
            .lock_or_die("mem_gateway.unknown") = Some(read_bytes);
    }

    /// Attach the GET/PUT phase-duration histograms. Once set, the
    /// gateway records per-phase latency so an operator can see
    /// where a single request actually spends its time
    /// (composition lookup vs chunk fetch vs decrypt on the read
    /// side; encrypt vs chunk write vs composition record on the
    /// write side). Tests + library users that don't wire metrics
    /// see no observation overhead — both slots stay `None` and the
    /// observe helpers short-circuit.
    pub fn set_phase_duration_metrics(
        &self,
        get_phase: Arc<prometheus::HistogramVec>,
        put_phase: Arc<prometheus::HistogramVec>,
    ) {
        // #226 100k attempt: resolve the per-phase Histogram children
        // ONCE here. `with_label_values` costs a label hash + an
        // internal lock per call inside prometheus, and the write
        // path observes up to 9 phases PER PUT — at 100k op/s that
        // is ~1M label resolutions/s of pure overhead. The observe
        // helpers below hit the pre-resolved children via a string
        // match (length + memcmp, no lock, no hash).
        *self
            .put_phase_children
            .write()
            .lock_or_die("mem_gateway.unknown") =
            Some(Arc::new(PutPhaseChildren::resolve(&put_phase)));
        *self
            .get_phase_duration_metric
            .write()
            .lock_or_die("mem_gateway.unknown") = Some(get_phase);
        *self
            .put_phase_duration_metric
            .write()
            .lock_or_die("mem_gateway.unknown") = Some(put_phase);
    }

    fn observe_get_phase(&self, phase: &str, dur: std::time::Duration) {
        if let Some(h) = self
            .get_phase_duration_metric
            .read()
            .lock_or_die("mem_gateway.get_phase_duration_metric")
            .as_ref()
        {
            h.with_label_values(&[phase]).observe(dur.as_secs_f64());
        }
    }

    fn observe_put_phase(&self, phase: &str, dur: std::time::Duration) {
        if let Some(c) = self
            .put_phase_children
            .read()
            .lock_or_die("mem_gateway.put_phase_children")
            .as_ref()
        {
            let secs = dur.as_secs_f64();
            match phase {
                "encrypt" => c.encrypt.observe(secs),
                "chunk_write" => c.chunk_write.observe(secs),
                "raft_commit" => c.raft_commit.observe(secs),
                "composition_record" => c.composition_record.observe(secs),
                "inline_cache_insert" => c.inline_cache_insert.observe(secs),
                "inline_store_put" => c.inline_store_put.observe(secs),
                // Unknown label (future phase added without a child):
                // fall through to the generic vec so data is never
                // dropped silently.
                other => {
                    if let Some(h) = self
                        .put_phase_duration_metric
                        .read()
                        .lock_or_die("mem_gateway.put_phase_duration_metric")
                        .as_ref()
                    {
                        h.with_label_values(&[other]).observe(secs);
                    }
                }
            }
        }
    }

    /// Clear the shard map (simulates stale cache — falls back to namespace `shard_id`).
    pub fn clear_shard_map(&self) {
        *self.shard_map.write().lock_or_die("mem_gateway.unknown") = None;
    }

    /// I-CS2: attach the control plane's confirmed read, so an object read
    /// confirms the namespace registry and shard map it consults.
    pub fn set_control_read_index(&self, control: Arc<dyn ControlReadIndex>) {
        *self
            .control_read
            .write()
            .lock_or_die("mem_gateway.control_read") = Some(control);
    }

    /// Attach the control plane's shard maps. Every namespace has one but
    /// `unmapped`, the one a cluster starts with (see `write_shard`).
    pub fn set_shard_map(
        &self,
        store: Arc<kiseki_control::shard_topology::NamespaceShardMapStore>,
        unmapped: Option<NamespaceId>,
    ) {
        *self.shard_map.write().lock_or_die("mem_gateway.unknown") = Some((store, unmapped));
    }

    /// From now on, buckets' policies are changed there (ADR-059 D9).
    pub fn set_changes_policies(&self, there: Arc<dyn rights::ChangesPolicies>) {
        let _ = self.changes_policies.set(there);
    }

    /// Attach a `NamespaceProvisioner` so the gateway can auto-create
    /// multi-shard topology on first touch of a fresh namespace
    /// (ADR-033 §1). Production runtime wires an impl backed by the
    /// control-plane Raft group; tests and single-node deployments
    /// leave this `None` and fall back to the local single-shard
    /// `comps.add_namespace` path.
    pub fn set_namespace_provisioner(&self, p: Arc<dyn NamespaceProvisioner>) {
        *self
            .namespace_provisioner
            .write()
            .lock_or_die("mem_gateway.unknown") = Some(p);
    }

    /// Simulate a gateway crash: drop all ephemeral state.
    ///
    /// Clears namespace cache, session tracking, and counters.
    /// Durable state (log store, chunk store) is unaffected.
    /// NFS opens/locks and in-flight multipart uploads are lost.
    pub async fn crash(&self) {
        // Clear composition namespace cache (ephemeral).
        self.compositions.clear_namespaces();
        // Reset counters.
        self.requests_total.store(0, Ordering::Relaxed);
        self.bytes_written.store(0, Ordering::Relaxed);
        self.bytes_read.store(0, Ordering::Relaxed);
    }

    /// Set the inline data threshold (ADR-030).
    ///
    /// Files with encrypted payload at or below this size are stored
    /// inline in the delta payload. Set to 0 to disable.
    #[must_use]
    pub fn with_inline_threshold(
        mut self,
        threshold: u64,
        store: Arc<dyn kiseki_common::inline_store::InlineStore>,
    ) -> Self {
        self.inline_threshold = threshold;
        self.small_store = Some(store);
        self
    }

    /// ADR-048 — wire the cold-tier [`SlabStore`]. Once set, the
    /// gateway's read path branches on `Composition.location_for(i)`:
    /// `Cold` chunks are reconstructed via this store, `Hot` chunks
    /// continue through the chunk fabric.
    pub fn set_slab_store(&self, store: Arc<dyn kiseki_chunk::slab::SlabStore>) {
        *self
            .slab_store
            .write()
            .lock_or_die("mem_gateway.slab_store") = Some(store);
    }

    /// ADR-048 §"Backpressure" — wire the per-pool slab-backlog
    /// registry. The gateway reads through this when answering
    /// `is_async_ack_eligible` for a pool.
    pub fn set_slab_backlog_registry(&self, registry: SlabBacklogRegistry) {
        *self
            .slab_backlog
            .write()
            .lock_or_die("mem_gateway.slab_backlog") = Some(registry);
    }

    /// ADR-048 §"Backpressure" — `false` when the named pool's
    /// compactor backlog has crossed its hard threshold (chunks
    /// queued for migration > 60 s by default). The gateway uses
    /// this to gate async-ack eligibility — clients fall back to
    /// sync ack until the compactor catches up.
    #[must_use]
    pub fn pool_is_async_ack_eligible(&self, pool: &str) -> bool {
        let Some(registry) = self
            .slab_backlog
            .read()
            .lock_or_die("mem_gateway.slab_backlog")
            .clone()
        else {
            // No registry wired → pool isn't tracked → ack-eligible.
            return true;
        };
        let bp_opt = {
            let g = registry.read();
            g.get(pool).cloned()
        };
        let Some(bp) = bp_opt else {
            return true;
        };
        let over = bp.lock().is_over_threshold(std::time::Instant::now());
        !over
    }

    /// ADR-030 §3 — set the live inline threshold for `shard_id`.
    /// Called by the runtime's per-shard recompute task on every
    /// `SetShardConfig` commit. The gateway's write path reads from
    /// the per-shard map; an unset shard falls back to the global
    /// `inline_threshold`.
    pub fn set_shard_inline_threshold(
        &self,
        shard_id: kiseki_common::ids::ShardId,
        threshold: u64,
    ) {
        self.per_shard_inline_threshold
            .write()
            .insert(shard_id, threshold);
    }

    /// Effective inline threshold for `shard_id`: the per-shard
    /// value if set, otherwise the global default. Surfaced for
    /// tests and the band-classifier; called inside the PUT critical
    /// path so kept tiny.
    #[must_use]
    pub fn effective_inline_threshold(&self, shard_id: kiseki_common::ids::ShardId) -> u64 {
        if let Some(v) = self.per_shard_inline_threshold.read().get(&shard_id) {
            return *v;
        }
        self.inline_threshold
    }

    /// Snapshot of the per-shard inline threshold map. Used by the
    /// admin endpoint to surface what's currently in effect across
    /// the cluster.
    #[must_use]
    pub fn per_shard_inline_thresholds(
        &self,
    ) -> std::collections::HashMap<kiseki_common::ids::ShardId, u64> {
        self.per_shard_inline_threshold.read().clone()
    }

    /// Register a namespace in the gateway's composition store.
    ///
    /// Namespaces are created by the Control Plane and must be registered
    /// with the gateway before any write/read operations can target them.
    pub async fn add_namespace(&self, ns: kiseki_composition::namespace::Namespace) {
        self.add_namespace_sync(ns);
    }

    /// Synchronous body of [`Self::add_namespace`]. GH #192: callable
    /// from non-async contexts — the control-plane Raft apply hook
    /// re-registers namespaces through this seam when the topology
    /// log replays on restart (the registration is two short
    /// `parking_lot` writes, no await points).
    pub fn add_namespace_sync(&self, ns: kiseki_composition::namespace::Namespace) {
        // Snapshot the hot-path fields into the lock-free metadata
        // cache BEFORE inserting into the composition store. This
        // ordering guarantees that a writer that sees the namespace
        // in the composition store also sees it in the cache (and
        // vice versa, modulo the brief window between the two
        // mutations — gateways serialize add_namespace through the
        // outer GatewayOps interface so concurrent add+write on the
        // same namespace_id is not a real workload).
        let meta = NamespaceMeta::from_namespace(&ns);
        self.namespace_meta.write().insert(ns.id, meta);
        self.compositions.add_namespace(ns);
    }

    /// I-V2: no read answers from a write that is not in the log. One that
    /// asks for an acknowledged row waits until it is incorporated, up to the
    /// read retry budget, and then answers from the store. So a GET right
    /// after a PUT to the same node finds the object. A write that is not
    /// acknowledged yet delays nobody.
    async fn await_incorporated(
        &self,
        held: &[kiseki_common::ids::CompositionId],
        deadline: std::time::Instant,
    ) -> Result<(), GatewayError> {
        self.compositions
            .hydration()
            .wait_until(deadline, || !self.compositions.any_awaited(held))
            .await;
        // A create that is late is absent, as it was. A deleted object is not
        // shown again by the node that said it was gone.
        if held.iter().any(|id| self.compositions.awaits_delete(*id)) {
            let why = "a delete is not applied here yet".to_owned();
            return Err(GatewayError::ServiceUnavailable(why));
        }
        Ok(())
    }

    /// List compositions in a namespace (for S3 `ListObjectsV2`).
    pub async fn list_compositions(
        &self,
        ns_id: kiseki_common::ids::NamespaceId,
    ) -> Vec<(kiseki_common::ids::CompositionId, u64)> {
        let compositions = self.compositions.as_ref();
        compositions
            .list_by_namespace(ns_id)
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.id, c.size))
            .collect()
    }

    /// Start a multipart upload.
    pub async fn start_multipart_internal(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        name: &str,
    ) -> Result<Upload, GatewayError> {
        crate::ops::path_fits(name)?;
        let missing = kiseki_composition::error::CompositionError::NamespaceNotFound(namespace_id);
        self.compositions
            .namespace(namespace_id)
            .filter(|ns| same_tenant(ns.tenant_id, who.tenant()))
            .ok_or_else(|| GatewayError::NamespaceNotFound(missing.to_string()))?;
        self.may_start_upload(who, namespace_id, name).await?;
        let id = self
            .compositions
            .start_upload(who, namespace_id, name)
            .map_err(|e| GatewayError::Upstream(e.to_string()))?;
        Ok(Upload {
            who: who.clone(),
            namespace_id,
            id,
            name: Some(name.to_owned()),
        })
    }

    /// The id of `upload`, if it is open in that namespace, under that name,
    /// whoever asks started it, and the namespace is that tenant's (I-T1, ADR-058
    /// D6, ADR-059 D6).
    fn own_upload<'a>(&self, upload: &'a Upload) -> Result<&'a str, GatewayError> {
        let open_in = self.compositions.multipart_namespace(&upload.id);
        open_in
            .filter(|ns| *ns == upload.namespace_id)
            .and_then(|ns| self.compositions.namespace(ns))
            .filter(|ns| same_tenant(ns.tenant_id, upload.who.tenant()))
            .filter(|_| {
                let name = self.compositions.upload_name(&upload.id);
                upload.name.is_none() || upload.name == name
            })
            .filter(|_| {
                crate::recording::saw(upload.namespace_id, None);
                let own = self.compositions.started_upload(&upload.who, &upload.id);
                if !own {
                    // They are told that it is not there.
                    crate::recording::refused();
                }
                own
            })
            .map(|_| upload.id.as_str())
            .ok_or_else(|| GatewayError::NotFound(format!("multipart upload {}", upload.id)))
    }

    /// Upload a part: encrypt + store chunk, then register it with the upload.
    pub async fn upload_part_internal(
        &self,
        upload: &Upload,
        part_number: u32,
        data: &[u8],
    ) -> Result<kiseki_common::ids::ChunkId, GatewayError> {
        let upload_id = self.own_upload(upload)?;
        self.rights_to_go_on(upload).await?;
        // Which shard gets the object is asked when it is completed.
        let _taken = self.take(upload.who.tenant(), || None)?;
        // As S3 has it, for every surface.
        if !(1..=10_000).contains(&part_number) {
            return Err(GatewayError::InvalidArgument(
                "a part's number is 1 to 10000".into(),
            ));
        }
        // The row of the object keeps the length of each part in 32 bits.
        if u32::try_from(data.len()).is_err() {
            return Err(GatewayError::InvalidArgument(
                "a part takes less than 4 GiB".into(),
            ));
        }
        let master_key = self.master_key()?;
        let keys = self.chunk_keys(upload.who.tenant()).await?;
        let compresses = self.compresses(upload.who.tenant(), upload.namespace_id);
        // `I-T2`: the upload has the room for its parts, and this until it has the part.
        let room = self
            .compositions
            .rooms()
            .for_parts(upload.who.tenant(), upload.namespace_id);
        let (was, len) = (
            self.compositions.part_len(upload_id, part_number),
            data.len() as u64,
        );
        self.have_room(upload.who.tenant(), upload.namespace_id, &room, was, len)
            .await
            .inspect_err(quota::on_record)?;
        let packed = if compresses.await {
            packed::packed(upload.who.tenant(), data).await?
        } else {
            None
        };
        let stored = packed.as_ref().map_or(data, |p| p.as_slice());
        let (chunk_id, secret, wrapped) = self.chunk_identity(&keys, stored, packed.is_some())?;

        let env = kiseki_crypto::object_key::seal_object(
            &self.aead,
            &master_key,
            &chunk_id,
            &secret,
            stored,
        )
        .map_err(|e| GatewayError::Upstream(e.to_string()))?;

        let size = data.len() as u64;

        // Counts its own reference when the chunk is there already.
        self.chunks
            .write_chunk(env, kiseki_chunk::pool_of(upload.who.tenant(), "default"))
            .await
            .map_err(|e| map_chunk_write_error(&e))?;

        self.compositions
            .upload_part(
                upload_id,
                part_number,
                kiseki_common::ids::ChunkRef::new(chunk_id, wrapped),
                size,
            )
            // It may have ended while the part was stored.
            .map_err(|e| name_error(&e))?;

        Ok(chunk_id)
    }

    /// Complete a multipart upload.
    ///
    /// `name` is the optional S3 URL key. When `Some`, the resulting
    /// composition is bound to it in the per-bucket name index AND
    /// the binding is replicated via the Raft Create-delta's `name`
    /// field so followers' hydrators install the same name binding.
    /// Without this, multipart-uploaded objects would be addressable
    /// by key only on the leader — followers would see the
    /// composition (via the delta) but not the name binding (via the
    /// local-only `bind_name` call), and a GET-by-key on a follower
    /// would silently 404.
    ///
    /// The Create-delta also carries `new_chunks` (every part's chunk) so `cluster_chunk_state` is
    /// seeded for the multipart's chunks. Cross-node fabric reads
    /// rely on that state — without it, a GET routed to a follower
    /// would `ChunkLost` because no peer knows where the fragment
    /// went.
    pub async fn complete_multipart_internal(
        &self,
        upload: &Upload,
        name: Option<&str>,
    ) -> Result<kiseki_common::ids::CompositionId, GatewayError> {
        self.complete_parts_internal(upload, name, None).await
    }

    /// [`Self::complete_multipart_internal`] with the parts that the client
    /// lists, or with all.
    #[allow(clippy::too_many_lines)]
    async fn complete_parts_internal(
        &self,
        upload: &Upload,
        name: Option<&str>,
        listed: Option<&[ListedPart]>,
    ) -> Result<kiseki_common::ids::CompositionId, GatewayError> {
        let upload_id = self.own_upload(upload)?;
        let asked = name;
        let name = self.compositions.upload_name(upload_id);
        let name = name.as_deref();
        if asked.is_some() && asked != name {
            return Err(GatewayError::NotFound(format!(
                "multipart upload {}",
                upload.id
            )));
        }
        let listed = listed.map(listed_chunks).transpose()?;
        // I-L7: the key first, and proof that it seals this name, so a
        // missing or wrong one refuses the completion before the upload is
        // finalized and the client can retry it.
        let name_key = match name {
            Some(n) => {
                let ns_id = upload.namespace_id;
                let key = self.tenant_name_key(upload.who.tenant()).await?;
                self.compositions
                    .seal_name(ns_id, n, key.as_ref())
                    .map_err(|e| name_error(&e))?;
                Some(key)
            }
            None => None,
        };

        // ADR-047 R3-6: a try before this one may be in the log, or get there.
        // A part that comes from here on is found out below.
        let begun = self
            .compositions
            .begin_completion(upload_id, name, listed.as_deref());
        let (parts, tried) = begun.map_err(|e| name_error(&e))?;
        let mut sent = match self.settle_completion(upload_id, tried).await? {
            Completion::Done(id) => {
                self.compositions
                    .retire_multipart(upload_id, MultipartState::InProgress);
                return Ok(id);
            }
            Completion::Repeat(sent) => Some(*sent),
            Completion::New => None,
        };
        let rights = match name {
            Some(name) => {
                let (who, ns) = (&upload.who, upload.namespace_id);
                self.rights_to_store(who, ns, name, NameCondition::Any)
                    .await?
            }
            None => RightsNote::default(),
        };
        // What was sealed cannot be changed. If it was judged by something else than
        // this request, the log must not take it for this one (ADR-059 D7).
        if let Some(old) = sent.take_if(|old| old.rights != rights) {
            let deadline = std::time::Instant::now() + gateway_read_retry_budget();
            match self.end_completion(upload_id, &old, deadline).await? {
                Ended::Never => {}
                Ended::Unknown => return Err(outcome_unknown()),
                Ended::Logged => {
                    return Err(GatewayError::ServiceUnavailable(
                        "the completion before this one was just applied".into(),
                    ))
                }
            }
        }
        let sent = sent.and_then(|sent| sent.intent);

        let relied_since = Stopwatch::start();
        // Wherever the parts were sent: this is what the row will say.
        let placed = |p: &kiseki_composition::multipart::MultipartPart| {
            (p.chunk_id, self.placement_of(&p.chunk_id))
        };
        let part_chunks: Vec<ChunkAt> = parts.iter().map(placed).collect();
        self.parts_still_held(&part_chunks).await?;

        // Phase 1: lock store, finalize, gather everything we need
        // for the Raft emit + name bind, drop the lock before any
        // await on Raft consensus (ADR-032).
        //
        // I-V2: with a log, the object and its name are held in the overlay
        // until the log has them.
        let (comp_id, log, emit_params, new_chunks_sized) = {
            let comps = self.compositions.as_ref();
            let log = comps.log();
            let comp_id = comps
                .finalize_upload(
                    upload_id,
                    name,
                    log.is_some(),
                    sent.as_ref().map(|i| i.perspective_seq),
                )
                .map_err(|e| {
                    tracing::warn!(error = %e, "complete_multipart: finalize_multipart failed");
                    name_error(&e)
                })?;
            // Pull part-level metadata while we still hold the lock.
            // The length that is stored (the part's, or that of its compressed form: the
            // AEAD stores the tag separately) to record each
            // chunk's `original_len`. Without it the EC scrub/repair path
            // reads `cluster_chunk_state.original_len == 0`, and
            // `ec::decode` reconstructs the chunk EMPTY → it would write a
            // corrupt repaired fragment (GH #107, scrub side).
            let new_chunks_sized: Vec<(kiseki_common::ids::ChunkId, u64)> = comps
                .multipart_parts(upload_id)
                .into_iter()
                .map(|p| {
                    let packed = kiseki_crypto::object_key::packed_len(&p.wrapped_secret);
                    (p.chunk_id, packed.map_or(p.size, u64::from))
                })
                .collect();
            if !(new_chunks_sized.iter().map(|c| c.0)).eq(part_chunks.iter().map(|c| c.0)) {
                comps.undo_finalize(upload_id, comp_id);
                return Err(GatewayError::ServiceUnavailable(
                    "a part was uploaded while the upload was completed".into(),
                ));
            }
            let comp = comps.get_written(comp_id).map_err(|e| {
                tracing::warn!(error = %e, "complete_multipart: get post-finalize failed");
                GatewayError::Upstream(e.to_string())
            })?;
            let params = (
                comp.shard_id,
                comp.tenant_id,
                comp.namespace_id,
                comp.chunks.clone(),
                comp.size,
                comp.chunk_plaintext_lens.clone(),
            );
            if let (Some(n), Some(key)) = (name, name_key.as_ref()) {
                let bound = if log.is_some() {
                    comps.bind_name_pending(comp.namespace_id, n, comp_id, key.as_ref())
                } else {
                    comps.bind_name(comp.namespace_id, n, comp_id, key.as_ref())
                };
                if let Err(e) = bound {
                    tracing::warn!(error = %e, "complete_multipart: local bind_name failed");
                    comps.undo_finalize(upload_id, comp_id);
                    return Err(name_error(&e));
                }
            }
            // Applied since the row was held: nothing would drain the name.
            if comps.is_completion_logged(comp_id) {
                comps.undo_finalize(upload_id, comp_id);
                return Err(GatewayError::ServiceUnavailable(
                    "the completion before this one was just applied".into(),
                ));
            }
            (comp_id, log, params, new_chunks_sized)
        };
        let held_row = HeldRow {
            compositions: self.compositions.as_ref(),
            id: log.is_some().then_some(comp_id),
            upload: Some(upload_id),
        };
        tracing::debug!(
            comp_id = %comp_id.0,
            shard_id = %emit_params.0.0,
            new_chunks = new_chunks_sized.len(),
            "complete_multipart: pre-Raft",
        );

        // Phase 2: emit Create delta — payload carries the optional
        // name; new_chunks list seeds cluster_chunk_state for cross-
        // node reads. This is structurally identical to the regular
        // `write` path above; sharing the boilerplate would muddy
        // both code paths.
        if let Some(ref log) = log {
            let repeated = sent.is_some();
            let route = Route {
                tenant: emit_params.1,
                namespace: emit_params.2,
                home: emit_params.0,
                key: match (name, &name_key) {
                    (Some(name), Some(key)) => key.token(emit_params.2, name).0,
                    _ => kiseki_composition::composition_hash_key(emit_params.2, comp_id),
                },
            };
            let new_chunks: Vec<kiseki_log::raft_store::NewChunkMeta> = new_chunks_sized
                .iter()
                .zip(&part_chunks)
                .map(|((chunk_id, original_len), (_, place))| {
                    // `original_len` is the ciphertext length (the AEAD tag is stored
                    // separately). Recording it — rather than the old
                    // `0` punt — gives the EC read AND scrub/repair paths
                    // the exact decode length from one source
                    // (`cluster_chunk_state`), closing the GH #107
                    // corruption on both sides.
                    kiseki_log::raft_store::NewChunkMeta {
                        chunk_id: chunk_id.0,
                        placement: place.clone(),
                        original_len: *original_len,
                    }
                })
                .collect();

            // ADR-047 decoupled-ack: multipart-complete is an S3-surface
            // write (always async-ack-eligible), so this is THE write path
            // — no capability gate, no synchronous fallback. Mint a
            // perspective-seq, record the intent on a quorum, and FAST-ACK.
            // The parts' chunks are already `min_acks`-durable (uploaded
            // BEFORE finalize — I-L5); the committer replays the Create delta +
            // `cluster_chunk_state` asynchronously. On ANY error the error
            // propagates to the client — pre-production: no legacy fallback.
            // ADR-047 MF-1: encode the payload with `Some(seq)` so the
            // hydrator's per-name LWW guard sees it.
            let route_key = route.key;
            let new_intent = |shard_id| {
                let (log, emit_params, new_chunks) = (&log, &emit_params, &new_chunks);
                let rights = &rights;
                let part_chunks = &part_chunks;
                async move {
                    log.await_intent_room(shard_id).await;
                    // I-L5: the log hears only of parts that are held.
                    self.parts_kept(relied_since, part_chunks).await?;
                    let seq = self.next_perspective_seq();
                    let async_comp_payload = kiseki_composition::encode_composition_create_payload(
                        comp_id,
                        emit_params.2,
                        emit_params.4,
                        name,
                        &emit_params.5,
                        Some(seq),
                    );
                    let async_comp_payload =
                        describe_object(None, NameCondition::Any, rights, async_comp_payload)?;
                    let append = kiseki_composition::log_bridge::build_chunk_and_delta_request(
                        shard_id,
                        emit_params.1,
                        kiseki_log::delta::OperationType::Create,
                        route_key,
                        emit_params.3.clone(),
                        async_comp_payload,
                        new_chunks.clone(),
                    );
                    // The upload is the client's retry token: it keeps the intent.
                    let intent = kiseki_log::intent::WriteIntent {
                        perspective_seq: seq,
                        idempotency_key: None,
                        append,
                    };
                    let sealed = log.seal_intent(intent).await;
                    let sealed = sealed.map_err(|e| append_error("multipart intent", &e))?;
                    self.compositions
                        .completion_sent(upload_id, comp_id, &sealed, rights);
                    Ok::<_, GatewayError>(sealed)
                }
            };
            let mut intent = match sent {
                Some(sent) => sent,
                None => new_intent(self.shard_by(&route)?).await?,
            };
            let deadline = std::time::Instant::now() + OUTCOME_WAIT;
            loop {
                let shard_id = intent.append.delta.shard_id;
                let seq = intent.perspective_seq;
                let Err(e) = log.put_sealed_intent(shard_id, intent).await else {
                    break;
                };
                let moved = if repeated {
                    None
                } else {
                    self.moved_to(&e, &route, deadline).await
                };
                if let Some(shard_id) = moved {
                    intent = new_intent(shard_id).await?;
                    continue;
                }
                // These come before anything is stored.
                let never = matches!(
                    e,
                    kiseki_log::error::LogError::ShardNotFound(_)
                        | kiseki_log::error::LogError::KeyOutOfRange(_)
                );
                if never && repeated {
                    // The shard may still have the first try. If not, the
                    // next one is a new write.
                    let deadline = std::time::Instant::now() + gateway_read_retry_budget();
                    self.give_up(shard_id, seq, deadline).await;
                } else if never {
                    self.compositions.completion_failed(upload_id, comp_id);
                }
                tracing::warn!(
                    comp_id = %comp_id.0,
                    shard_id = %shard_id.0,
                    error = %e,
                    "complete_multipart: put_intent_and_fan failed — write rejected",
                );
                return Err(append_error("multipart intent quorum", &e));
            }
            tracing::debug!(
                comp_id = %comp_id.0,
                "complete_multipart: decoupled fast-ack (intent durable)",
            );
            self.parts_kept(relied_since, &part_chunks).await?;
        }
        held_row.accept();
        // #374 item 1: the upload id is retired once the completion has
        // gone through; before, the multipart map was never pruned.
        self.compositions
            .retire_multipart(upload_id, MultipartState::Finalized);
        Ok(comp_id)
    }

    /// What a completion of `upload_id` has to do about the try that it
    /// repeats (ADR-047 R3-6).
    async fn settle_completion(
        &self,
        upload_id: &str,
        tried: Option<kiseki_composition::multipart::SentCompletion>,
    ) -> Result<Completion, GatewayError> {
        let Some(sent) = tried else {
            return Ok(Completion::New);
        };
        let deadline = std::time::Instant::now() + gateway_read_retry_budget();
        match self.outcome_of(&sent, deadline).await? {
            Outcome::Logged => {
                let stored = self
                    .compositions
                    .with_storage_locked(|s| s.get(sent.object))
                    .map_err(|e| GatewayError::ServiceUnavailable(e.to_string()))?;
                // It may be gone by now: it was completed, and deleted since.
                if let Some(row) = stored {
                    // It has its row: that says where they are.
                    let at = |c: &kiseki_common::ids::ChunkId| (*c, self.placement_of(c));
                    let parts: Vec<ChunkAt> = row.chunks.iter().map(|c| at(&c.chunk_id)).collect();
                    self.parts_still_held(&parts).await?;
                }
                Ok(Completion::Done(sent.object))
            }
            Outcome::Never => {
                self.compositions.completion_failed(upload_id, sent.object);
                Ok(Completion::New)
            }
            // Another object would take the name from whatever got it since. The client can
            // look, and begin another upload.
            Outcome::Unknown => Err(outcome_unknown()),
            Outcome::Open if sent.intent.is_none() => Ok(Completion::New),
            Outcome::Open => Ok(Completion::Repeat(Box::new(sent))),
        }
    }

    /// What became of a completion that was sent, as far as this node knows.
    ///
    /// # Errors
    /// `ServiceUnavailable` if the log has decided and this node has not
    /// applied it up to there by `deadline`.
    async fn outcome_of(
        &self,
        sent: &kiseki_composition::multipart::SentCompletion,
        deadline: std::time::Instant,
    ) -> Result<Outcome, GatewayError> {
        let logged = || self.compositions.is_completion_logged(sent.object);
        if logged() {
            return Ok(Outcome::Logged);
        }
        let Some(log) = self.compositions.log() else {
            return Ok(Outcome::Never);
        };
        let decided = log.settled_at(sent.shard_id, sent.seq).await;
        let Some(at) = decided.map_err(|e| append_error("multipart completion", &e))? else {
            return Ok(Outcome::Open);
        };
        let what = "the completion before this one";
        self.await_applied(sent.shard_id, deadline, what, || async { Ok(at) })
            .await?;
        Ok(if logged() {
            Outcome::Logged
        } else if sent.bases == self.compositions.bases(sent.shard_id) {
            Outcome::Never
        } else {
            Outcome::Unknown
        })
    }

    /// Abort a multipart upload. If its completion was tried before, that can
    /// still get into the log, and the object would appear after the abort:
    /// the answer waits until it cannot (ADR-047 R3-6).
    ///
    /// # Errors
    /// `NotFound` if there is no such upload, or it is complete;
    /// `ServiceUnavailable` while a try is open.
    pub async fn abort_multipart_internal(&self, upload: &Upload) -> Result<(), GatewayError> {
        // It takes away only what the starter sent, so no right is asked (ADR-059 D6).
        let upload_id = self.own_upload(upload)?;
        let deadline = std::time::Instant::now() + gateway_read_retry_budget();
        let mut unknown = Vec::new();
        for sent in self.compositions.completions_sent(upload_id) {
            match self.end_completion(upload_id, &sent, deadline).await? {
                Ended::Never => {}
                // It does not get into the log any more, and that is what an abort asks for. The
                // upload keeps it until it goes itself.
                Ended::Unknown => unknown.push(sent.object),
                Ended::Logged => {
                    self.compositions
                        .retire_multipart(upload_id, MultipartState::InProgress);
                    return Err(GatewayError::NotFound(format!(
                        "multipart upload is complete: {upload_id}"
                    )));
                }
            }
        }
        self.compositions
            .drop_upload(upload_id, &unknown, std::time::Duration::ZERO)
            .map_err(|e| name_error(&e))
    }

    /// Give up the try `sent` of a completion, and wait until it cannot get into the
    /// log any more.
    ///
    /// # Errors
    /// `ServiceUnavailable` if that is not decided by `deadline`.
    async fn end_completion(
        &self,
        upload_id: &str,
        sent: &kiseki_composition::multipart::SentCompletion,
        deadline: std::time::Instant,
    ) -> Result<Ended, GatewayError> {
        let mut given_up = false;
        loop {
            match self.outcome_of(sent, deadline).await? {
                Outcome::Logged => return Ok(Ended::Logged),
                Outcome::Unknown => return Ok(Ended::Unknown),
                Outcome::Never => {
                    self.compositions.completion_failed(upload_id, sent.object);
                    return Ok(Ended::Never);
                }
                Outcome::Open if std::time::Instant::now() >= deadline => {
                    return Err(GatewayError::ServiceUnavailable(
                        "a completion of this upload is not decided yet".into(),
                    ))
                }
                Outcome::Open => {
                    if !given_up {
                        self.give_up(sent.shard_id, sent.seq, deadline).await;
                        given_up = true;
                    }
                    tokio::time::sleep(POSIX_FLOOR_POLL_MAX).await;
                }
            }
        }
    }

    /// Attach a shared view store for staleness enforcement (I-K9).
    #[must_use]
    pub fn with_view_store(mut self, vs: Arc<parking_lot::RwLock<ViewStore>>) -> Self {
        self.view_store = Some(vs);
        self
    }

    /// [`LogOps::give_up`], without waiting longer for a leader that is silent.
    async fn give_up(
        &self,
        shard: kiseki_common::ids::ShardId,
        seq: kiseki_log::intent::PerspectiveSeq,
        deadline: std::time::Instant,
    ) {
        if let Some(log) = self.compositions.log() {
            let asked = log.give_up(shard, seq);
            let _ = tokio::time::timeout_at(deadline.into(), asked).await;
        }
    }

    /// Shared handle to the composition store.
    ///
    /// The Phase 16f composition hydrator (a sibling of the view stream
    /// processor) holds a clone of this `Arc` so it can install
    /// leader-emitted compositions into the same store the gateway reads
    /// from. **B1 (2026-05-06):** the outer `Mutex` is gone — the
    /// `CompositionStore` itself holds per-field locks (storage,
    /// namespaces, multiparts), so concurrent gateway writes no longer
    /// serialize on a single mutex.
    #[must_use]
    pub fn compositions_handle(&self) -> Arc<CompositionStore> {
        Arc::clone(&self.compositions)
    }

    /// I-SF5: a small object's bytes from another member of its shard, for a
    /// node that caught up by a snapshot and does not have them all yet.
    async fn inline_from_member(
        &self,
        shard: kiseki_common::ids::ShardId,
        chunk: &kiseki_common::ids::ChunkId,
        is_small: bool,
    ) -> Option<envelope::Envelope> {
        self.small_store.as_ref()?;
        let log = self.compositions.log()?;
        let bytes = log
            .fetch_inline_payload(shard, *chunk, is_small)
            .await
            .ok()??;
        postcard::from_bytes(&bytes).ok()
    }

    /// Configure the dedup policy (I-X2). `TenantIsolated` keys chunk ids
    /// on each tenant's dedup key, derived from the tenant root (#110,
    /// GH #332), so it needs the gateway's tenant key source.
    #[must_use]
    pub fn with_dedup_policy(mut self, policy: DedupPolicy) -> Self {
        self.dedup_policy = policy;
        self
    }

    /// Install (or replace, on rotation) the system master key (GH #109).
    /// Until the first call every seal and open refuses.
    pub fn install_master_key(&self, master_key: SystemMasterKey) {
        self.install_master_keys(crate::master_keys::MasterKeyRing::single(master_key));
    }

    /// Install a whole ring: its current epoch seals, every epoch in it
    /// opens (GH #358, I-K6).
    pub fn install_master_keys(&self, ring: crate::master_keys::MasterKeyRing) {
        self.master_key.store(Some(Arc::new(ring)));
    }

    /// The slot the master key is installed into, shared with whatever
    /// else must see the same key (the delta codec's key source, GH #332).
    #[must_use]
    pub fn master_key_slot(&self) -> MasterKeySlot {
        Arc::clone(&self.master_key)
    }

    /// Install into `slot` instead of a private one, keeping any key the
    /// slot already holds.
    #[must_use]
    pub fn with_master_key_slot(mut self, slot: MasterKeySlot) -> Self {
        if slot.load().is_none() {
            if let Some(k) = self.master_key.load_full() {
                slot.store(Some(k));
            }
        }
        self.master_key = slot;
        self
    }

    /// Draw tenant keys from `keys` (GH #332).
    #[must_use]
    pub fn with_tenant_keys(mut self, keys: Arc<crate::tenant_key_cache::TenantKeyCache>) -> Self {
        self.tenant_keys = Some(keys);
        self
    }

    /// Pin the plaintext decrypt cache's TTL (`ZERO` disables it),
    /// bypassing `KISEKI_DECRYPT_CACHE_TTL_MS`.
    #[must_use]
    pub fn with_decrypt_cache_ttl(self, ttl: std::time::Duration) -> Self {
        *self.decrypt_cache.lock() = DecryptCache::new(ttl);
        self
    }

    /// The keys a chunk write or read for `tenant` needs (GH #332).
    async fn chunk_keys(
        &self,
        tenant: kiseki_common::ids::OrgId,
    ) -> Result<ChunkKeys, GatewayError> {
        use kiseki_crypto::object_key::{
            chunk_scope_key, tenant_dedup_key, ChunkScope, HashProfile, TenantRoot,
        };
        let cache = self.tenant_keys.as_ref().ok_or_else(|| {
            GatewayError::ServiceUnavailable(
                "this gateway has no tenant key source (GH #332)".into(),
            )
        })?;
        let (keys, not_after) = cache.tenant_until(tenant).await.map_err(tenant_key_error)?;
        let root = TenantRoot::from_bytes(*keys.root());
        let (dedup_key, scope_key) = match self.dedup_policy {
            DedupPolicy::TenantIsolated => (
                Some(tenant_dedup_key(&root)),
                chunk_scope_key(HashProfile::selected(), ChunkScope::Tenant(&root)),
            ),
            DedupPolicy::CrossTenant => (
                None,
                chunk_scope_key(HashProfile::selected(), ChunkScope::CrossTenant),
            ),
        };
        let kek = keys.current_kek();
        // I-O3 (D26c): the per-request copies are locked like the cache.
        cache
            .admit_locked(root.mlocked() && kek.mlocked())
            .map_err(tenant_key_error)?;
        Ok(ChunkKeys {
            tenant,
            kek,
            not_after,
            dedup_key,
            scope_key,
        })
    }

    /// The key the names in `namespace` are sealed under (I-L7): its
    /// owner's. `None` if that owner is not `tenant`, decided before any
    /// key is fetched (I-T1).
    async fn name_key(
        &self,
        tenant: kiseki_common::ids::OrgId,
        namespace: kiseki_common::ids::NamespaceId,
    ) -> Result<Option<Arc<dyn NameKey>>, GatewayError> {
        if self.is_foreign(tenant, namespace) {
            return Ok(None);
        }
        self.tenant_name_key(tenant).await.map(Some)
    }

    /// Whether `namespace` is known here to be another tenant's (I-T1).
    fn is_foreign(
        &self,
        tenant: kiseki_common::ids::OrgId,
        namespace: kiseki_common::ids::NamespaceId,
    ) -> bool {
        let known = self.compositions.namespace(namespace);
        let foreign = known.is_some_and(|ns| !same_tenant(ns.tenant_id, tenant));
        if foreign {
            tracing::warn!("gateway: refusing names of another tenant's namespace");
        }
        foreign
    }

    /// Whether the namespace is there and of the requester's tenant, once this node has what an
    /// object read must see (`I-CS2`), and with `strict` all that was acknowledged before
    /// (`I-V3`).
    async fn own_namespace(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        strict: bool,
    ) -> Result<(), GatewayError> {
        let tenant_id = who.tenant();
        let absent = || GatewayError::NamespaceNotFound("no such namespace".into());
        // I-T1: another tenant's is looked for as one that is nowhere, so the
        // answer, and how long it takes, are the same.
        let foreign = self.is_foreign(tenant_id, namespace_id);
        let nowhere = kiseki_common::ids::NamespaceId(uuid::Uuid::new_v4());
        let asked = if foreign { nowhere } else { namespace_id };
        self.await_object_read_floor(asked).await?;
        if (strict && !self.await_posix_read_floor(asked).await?) || foreign {
            return Err(absent());
        }
        self.names_readable(namespace_id).await?;
        // The floor may have brought the namespace.
        let known = self.compositions.namespace(namespace_id);
        let ours = known.is_some_and(|ns| same_tenant(ns.tenant_id, tenant_id));
        ours.then_some(()).ok_or_else(absent)?;
        crate::recording::saw(namespace_id, None);
        Ok(())
    }

    /// I-CS2: the object read floor, and what a read of names needs after it:
    /// the key they are sealed under (`None` as [`Self::name_key`]) and by when
    /// to look. The key is fetched first, because a keyserver may take longer
    /// than the floor allows for.
    async fn named_floor(
        &self,
        tenant: kiseki_common::ids::OrgId,
        namespace: kiseki_common::ids::NamespaceId,
    ) -> Result<(bool, Option<Arc<dyn NameKey>>, std::time::Instant), GatewayError> {
        let key = self.name_key(tenant, namespace).await?;
        let floor = self.await_object_read_floor(namespace).await?;
        // The floor may have brought the namespace.
        let key = key.filter(|_| !self.is_foreign(tenant, namespace));
        Ok((floor.confirmed, key, floor.until))
    }

    async fn tenant_name_key(
        &self,
        tenant: kiseki_common::ids::OrgId,
    ) -> Result<Arc<dyn NameKey>, GatewayError> {
        let cache = self.tenant_keys.as_ref().ok_or_else(|| {
            GatewayError::ServiceUnavailable(
                "this gateway has no tenant key source (GH #332)".into(),
            )
        })?;
        cache.name_key(tenant).await.map_err(tenant_key_error)
    }

    /// The chunk id, secret and wrapped secret of what is stored for a piece (ADR-003 Rev 2):
    /// the piece, or `packed`, its compressed form.
    fn chunk_identity(
        &self,
        keys: &ChunkKeys,
        stored: &[u8],
        is_packed: bool,
    ) -> Result<
        (
            kiseki_common::ids::ChunkId,
            kiseki_crypto::object_key::ObjectSecret,
            Vec<u8>,
        ),
        GatewayError,
    > {
        use kiseki_crypto::object_key::{
            chunk_secret, packed_key, wrap_object_secret, wrap_packed_secret,
        };
        let fault = |e: kiseki_crypto::error::CryptoError| GatewayError::Upstream(e.to_string());
        // ADR-044 C2: a compressed chunk has an id that no other content gets.
        let own = |key: &zeroize::Zeroizing<[u8; 32]>| {
            if is_packed {
                packed_key(key).map_err(fault)
            } else {
                Ok(key.clone())
            }
        };
        let dedup_key = keys.dedup_key.as_ref().map(own).transpose()?;
        let chunk_id = derive_chunk_id(
            stored,
            self.dedup_policy,
            dedup_key.as_ref().map(|k| k.as_slice()),
        )
        .map_err(|e| {
            tracing::warn!(error = %e, "gateway write: derive_chunk_id failed");
            GatewayError::Upstream(e.to_string())
        })?;
        let secret = chunk_secret(&*own(&keys.scope_key)?, stored);
        let wrapped = if is_packed {
            let len = u32::try_from(stored.len());
            let len = len.map_err(|e| GatewayError::Upstream(e.to_string()))?;
            wrap_packed_secret(&self.aead, &keys.kek, &chunk_id.0, &secret, len)
        } else {
            wrap_object_secret(&self.aead, &keys.kek, &chunk_id.0, &secret)
        };
        Ok((chunk_id, secret, wrapped.map_err(fault)?))
    }

    /// Open a chunk envelope with the secret on its reference (I-K4). A
    /// reference with no secret is refused: there is no other way in.
    async fn open_chunk(
        &self,
        tenant: kiseki_common::ids::OrgId,
        chunk: &kiseki_common::ids::ChunkRef,
        env: &envelope::Envelope,
    ) -> Result<(Vec<u8>, std::time::Instant), GatewayError> {
        let (secret, not_after) = self.secret_of(tenant, chunk).await?;
        let master = self.master_key_for(env.system_epoch)?;
        let opened = kiseki_crypto::object_key::open_object(&self.aead, &master, &secret, env);
        let plaintext = opened.map_err(|e| GatewayError::Upstream(e.to_string()))?;
        Ok((plaintext, not_after))
    }

    /// The secret on a reference, and until when the tenant's key was confirmed.
    async fn secret_of(
        &self,
        tenant: kiseki_common::ids::OrgId,
        chunk: &kiseki_common::ids::ChunkRef,
    ) -> Result<(kiseki_crypto::object_key::ObjectSecret, std::time::Instant), GatewayError> {
        use kiseki_crypto::object_key::{unwrap_object_secret, wrapped_secret_epoch};
        if chunk.wrapped_secret.is_empty() {
            return Err(GatewayError::Upstream(format!(
                "chunk {:?} has no wrapped secret; only ADR-003 Rev 2 data is readable (GH #332)",
                chunk.chunk_id
            )));
        }
        let cache = self.tenant_keys.as_ref().ok_or_else(|| {
            GatewayError::ServiceUnavailable(
                "this gateway has no tenant key source (GH #332)".into(),
            )
        })?;
        let epoch = wrapped_secret_epoch(&chunk.wrapped_secret)
            .map_err(|e| GatewayError::Upstream(e.to_string()))?;
        let (kek, not_after) = cache
            .kek_until(tenant, Some(epoch))
            .await
            .map_err(tenant_key_error)?;
        let secret =
            unwrap_object_secret(&self.aead, &kek, &chunk.chunk_id.0, &chunk.wrapped_secret)
                .map_err(|e| GatewayError::Upstream(e.to_string()))?;
        Ok((secret, not_after))
    }

    /// Whether the tenant's key can be had, so that the chunk can be opened.
    ///
    /// # Errors
    /// It cannot.
    pub async fn can_open(
        &self,
        tenant: kiseki_common::ids::OrgId,
        chunk: &kiseki_common::ids::ChunkRef,
    ) -> Result<(), GatewayError> {
        self.secret_of(tenant, chunk).await.map(drop)
    }

    /// Whether the tenant's current key can be had.
    ///
    /// # Errors
    /// It cannot.
    pub async fn has_tenant_key(
        &self,
        tenant: kiseki_common::ids::OrgId,
    ) -> Result<(), GatewayError> {
        let cache = self.tenant_keys.as_ref().ok_or_else(|| {
            GatewayError::ServiceUnavailable("this gateway has no tenant key source".into())
        })?;
        let key = cache.kek_until(tenant, None).await;
        key.map(drop).map_err(tenant_key_error)
    }

    /// A stored chunk under the key of `epoch`, which must be the one that this node seals under
    /// now (ADR-003 Rev 3). It is what anybody else would make of it.
    ///
    /// # Errors
    /// The tenant's key or the system's cannot be had, or `old` is not the chunk.
    pub async fn seal_again(
        &self,
        tenant: kiseki_common::ids::OrgId,
        chunk: &kiseki_common::ids::ChunkRef,
        old: &envelope::Envelope,
        epoch: u64,
    ) -> Result<envelope::Envelope, GatewayError> {
        use kiseki_crypto::object_key::{open_object, seal_object};
        let fault = |e: kiseki_crypto::error::CryptoError| GatewayError::Upstream(e.to_string());
        let (secret, _) = self.secret_of(tenant, chunk).await?;
        let old_master = self.master_key_for(old.system_epoch)?;
        let master = self.master_key()?;
        if master.epoch.0 != epoch || old.chunk_id != chunk.chunk_id {
            let why = "the key or the chunk is another one than was asked for";
            return Err(GatewayError::ServiceUnavailable(why.into()));
        }
        let plaintext = zeroize::Zeroizing::new(
            open_object(&self.aead, &old_master, &secret, old).map_err(fault)?,
        );
        let new = seal_object(&self.aead, &master, &chunk.chunk_id, &secret, &plaintext);
        let new = new.map_err(fault)?;
        // The old one goes, so this is the last time that anybody can compare them.
        let again = open_object(&self.aead, &master, &secret, &new).map_err(fault)?;
        if zeroize::Zeroizing::new(again) != plaintext {
            return Err(GatewayError::Upstream(
                "a chunk sealed again is another one".into(),
            ));
        }
        Ok(new)
    }

    /// The epoch that this node seals under now.
    #[must_use]
    pub fn seals_under(&self) -> Option<u64> {
        self.master_key().ok().map(|key| key.epoch.0)
    }

    /// Whether the system master key is installed (GH #109 readiness).
    #[must_use]
    pub fn has_master_key(&self) -> bool {
        self.master_key.load().is_some()
    }

    /// The installed master keys, or the typed refusal.
    fn master_keys(&self) -> Result<Arc<crate::master_keys::MasterKeyRing>, GatewayError> {
        self.master_key.load_full().ok_or_else(|| {
            GatewayError::ServiceUnavailable(
                "this node has not yet obtained the system master key from the keyserver \
                 (GH #109); retry"
                    .into(),
            )
        })
    }

    /// The master key new data is sealed under.
    fn master_key(&self) -> Result<Arc<SystemMasterKey>, GatewayError> {
        self.master_keys().map(|r| r.current())
    }

    /// The master key for data sealed under `epoch`. An epoch this node
    /// does not hold is a retriable refusal, never an open under the
    /// wrong key (GH #358, I-K6).
    fn master_key_for(
        &self,
        epoch: kiseki_common::tenancy::KeyEpoch,
    ) -> Result<Arc<SystemMasterKey>, GatewayError> {
        self.master_keys()?.get(epoch).ok_or_else(|| {
            GatewayError::ServiceUnavailable(format!(
                "this node does not hold system master key epoch {} (GH #358); retry",
                epoch.0
            ))
        })
    }

    /// Configure cluster placement for fresh chunks (Phase 16b step 2).
    /// `placement` lists the candidate node ids; the actual per-chunk
    /// placement is selected via rendezvous hashing in the write path.
    /// Empty list = single-node mode.
    #[must_use]
    pub fn with_cluster_placement(mut self, placement: Vec<u64>) -> Self {
        self.cluster_placement = placement;
        self
    }

    /// Hold at most `bytes` of files that were written to over NFS or the
    /// native POSIX verbs and are not stored yet.
    #[must_use]
    pub fn with_write_memory(mut self, bytes: u64) -> Self {
        self.write_memory = crate::write_memory::WriteMemory::new(bytes);
        self
    }

    /// Phase 16c step 2: cap the per-chunk placement at `target_copies`
    /// nodes, picked deterministically via rendezvous hashing. When 0
    /// (default) the gateway carries the whole `cluster_placement`
    /// list — preserves the 16b behaviour for clusters that haven't
    /// been updated to set a target.
    #[must_use]
    pub fn with_target_copies(mut self, target_copies: usize) -> Self {
        self.target_copies = target_copies;
        self
    }

    /// How long this node's chunk store keeps a chunk after it said that it has
    /// it. The other nodes may differ, so a longer period does not make a write
    /// wait longer than [`ASK_AGAIN_AFTER`](kiseki_chunk::dying::ASK_AGAIN_AFTER)
    /// before it asks again.
    #[must_use]
    pub fn with_reclaim_grace(mut self, grace: std::time::Duration) -> Self {
        self.ask_again_after = (grace / 2).min(kiseki_chunk::dying::ASK_AGAIN_AFTER);
        self
    }

    /// #111: wire the leader append-forwarder. With it set, any metadata
    /// mutation (write / delete / multipart-complete) that hits a shard
    /// this node doesn't lead is transparently re-issued to the leader's
    /// `LogService`, for every ingress — instead of surfacing
    /// `ForwardToLeader` (a 500 on S3/NFS).
    #[must_use]
    pub fn with_append_forwarder(
        mut self,
        forwarder: Arc<dyn kiseki_log::traits::AppendForwarder>,
    ) -> Self {
        self.forwarder = Some(forwarder);
        self
    }

    /// Attach Prometheus retry metrics (ADR-040 §D7 / F-4 closure).
    /// Once wired, every read that exits the retry loop with a hit
    /// increments `kiseki_gateway_read_retry_total`; every read
    /// that exhausts the budget increments
    /// `kiseki_gateway_read_retry_exhausted_total`.
    #[must_use]
    pub fn with_retry_metrics(mut self, metrics: Arc<crate::metrics::GatewayRetryMetrics>) -> Self {
        self.retry_metrics = Some(metrics);
        self
    }
}

impl InMemoryGateway {
    /// The owner the control plane's shard map names.
    fn mapped_tenant(
        &self,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Option<kiseki_common::ids::OrgId> {
        self.shard_map
            .read()
            .lock_or_die("mem_gateway.unknown")
            .as_ref()
            .and_then(|(maps, _)| maps.namespace_tenant(&namespace_id.0.to_string()))
    }
}

/// A namespace as a first touch makes it: writable, with no policy.
fn new_namespace(
    tenant_id: kiseki_common::ids::OrgId,
    namespace_id: kiseki_common::ids::NamespaceId,
) -> kiseki_composition::namespace::Namespace {
    kiseki_composition::namespace::Namespace {
        id: namespace_id,
        tenant_id,
        shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    }
}

/// Register a new namespace in `compositions` and, with a log attached, tell
/// the followers (a `NamespaceCreate` delta, ADR-040). If they cannot be told
/// it is taken out again: they would skip every object written to it.
///
/// # Errors
/// [`GatewayError::PreconditionFailed`] if another tenant has it, and
/// [`GatewayError::Upstream`] if the delta did not commit.
pub async fn register_new_namespace(
    compositions: &CompositionStore,
    tenant_id: kiseki_common::ids::OrgId,
    namespace_id: kiseki_common::ids::NamespaceId,
) -> Result<(), GatewayError> {
    let ns = new_namespace(tenant_id, namespace_id);
    // Whoever checked before did so without a lock: two tenants can get here.
    let there = compositions.add_namespace_if_absent(ns.clone());
    if there
        .as_ref()
        .is_some_and(|t| !same_tenant(t.tenant_id, tenant_id))
    {
        return Err(GatewayError::PreconditionFailed(
            "the namespace name is taken".into(),
        ));
    }
    let Some(log) = compositions.log() else {
        return Ok(());
    };
    let sent = kiseki_composition::log_bridge::emit_namespace_create(
        log.as_ref(),
        ns.shard_id,
        tenant_id,
        &ns,
    )
    .await;
    match sent {
        Ok(_) => Ok(()),
        Err(e) => {
            if there.is_none() {
                compositions.remove_namespace(namespace_id);
            }
            tracing::warn!(
                namespace_id = %namespace_id.0,
                error = %e,
                "NamespaceCreate not replicated; the local registration is rolled back",
            );
            Err(GatewayError::Upstream(format!(
                "namespace replication failed: {e}"
            )))
        }
    }
}

/// I-T1: whether `owner` and `acting` are the same tenant, decided by the
/// verified kernel (`inplace_tenant_policy_kernel`). Every tenant-ownership
/// check in the gateway crate goes through it.
///
/// For a chunk in the decrypt cache (keyed by chunk id alone, filled by
/// every read and by inline writes) this check is the only barrier: the
/// cached plaintext is served without the tenant-bound AEAD open.
pub(crate) fn same_tenant(
    owner: kiseki_common::ids::OrgId,
    acting: kiseki_common::ids::OrgId,
) -> bool {
    let (o_hi, o_lo) = owner.0.as_u64_pair();
    let (a_hi, a_lo) = acting.0.as_u64_pair();
    kiseki_control::tenant_policy_kernel::is_same_tenant_u128(a_hi, a_lo, o_hi, o_lo)
}

/// The strictest staleness bound there is: what HIPAA asks for (I-K9). No
/// preference can be below it, because a read may take this long to answer
/// after it asked for its confirmation.
pub const MIN_READ_STALENESS_MS: u64 =
    kiseki_control::tenant_policy_kernel::effective_staleness_ms(u64::MAX, true);

/// The gateway read retry budget, `KISEKI_GATEWAY_READ_RETRY_BUDGET_MS`
/// (default and maximum 1000). Parsed once: `std::env::var` takes a
/// process-global lock, and reading it per call was 9.78% of CPU at 64 KiB
/// GET.
pub(crate) fn gateway_read_retry_budget() -> std::time::Duration {
    static BUDGET: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        let set = std::env::var("KISEKI_GATEWAY_READ_RETRY_BUDGET_MS").ok();
        parse_read_retry_budget(set.as_deref())
    })
}

/// A read can spend the budget twice after its confirmation was asked for,
/// at the floor and at its own lookup. It is answered within the strictest
/// compliance floor all the same (I-K9), which is below
/// `READ_CONFIRMATION_MAX` (GH #540).
fn parse_read_retry_budget(set: Option<&str>) -> std::time::Duration {
    let ms = set.and_then(|s| s.parse::<u64>().ok()).unwrap_or(1000);
    std::time::Duration::from_millis(ms.min(MIN_READ_STALENESS_MS / 2))
}

/// What a read has once it met the object read floor (I-CS2).
#[derive(Clone, Copy)]
struct ReadFloor {
    /// Whether the namespace's own shards were confirmed.
    confirmed: bool,
    /// By when the read looks at the store for its answer. One deadline for
    /// all it waits for in between: one budget, and never more than two after
    /// the read began, the instant freshness was judged at (I-K9).
    until: std::time::Instant,
}

/// When a wait for a write ends that may stay out of the log until then. What is in
/// it is shown after that, so some of the time is left to look at the rights
/// (ADR-059 D7: not after `until`).
fn most_of(until: std::time::Instant) -> std::time::Instant {
    let now = std::time::Instant::now();
    now + until.saturating_duration_since(now) / 4 * 3
}

/// One refresh of `confirm` at a time. Waiting for the turn is part of the
/// read's budget.
async fn refresh_turn(
    confirm: &ShardReadConfirm,
    deadline: std::time::Instant,
) -> Result<tokio::sync::MutexGuard<'_, ()>, GatewayError> {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let turn = tokio::time::timeout(remaining, confirm.refresh.lock()).await;
    turn.map_err(|_| {
        let why = "I-CS2: no confirmation within the read budget: other reads wait for one";
        GatewayError::ServiceUnavailable(why.into())
    })
}

/// Add to the payload of an object's Create what is not in it yet.
fn describe_object(
    content_type: Option<&str>,
    condition: NameCondition,
    rights: &RightsNote,
    mut payload: Vec<u8>,
) -> Result<Vec<u8>, GatewayError> {
    let has_rights = *rights != RightsNote::default();
    if content_type.is_some() || condition != NameCondition::Any || has_rights {
        let node = NodeCreate {
            condition,
            content_type: content_type.map(str::to_owned),
            ..NodeCreate::default()
        };
        kiseki_composition::describe_object(&mut payload, &node, rights)
            .map_err(|e| name_error(&e))?;
    }
    Ok(payload)
}

/// How long a change that is in the log waits for this node to apply it, to
/// know its outcome. Longer than a read waits: a client that is told to try
/// again finds its own change, or what came after it, and gets that wrong.
/// An NFS client itself waits a minute.
const OUTCOME_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// I-CS2: one shard's object-read freshness on this node.
///
/// `confirmed_at_ms` is this node's wall time when it *asked* the shard
/// leader for a `ReadIndex`-confirmed tip that its hydrator then applied.
/// Every log entry at that instant is at or below the tip, so the store
/// covers the log as of `confirmed_at_ms`. Only this node's clock is
/// compared with itself. `refresh` lets one refresh run per shard; reads
/// that queue behind it re-check and usually find the shard fresh.
#[derive(Default)]
struct ShardReadConfirm {
    confirmed_at_ms: std::sync::atomic::AtomicU64,
    /// Written after `confirmed_at_ms`, and read before it.
    seen: std::sync::Mutex<ShardSeen>,
    refresh: tokio::sync::Mutex<()>,
    /// Requests for a refresh that begins after them, and how many of them a
    /// finished refresh has served.
    asked: std::sync::atomic::AtomicU64,
    served: std::sync::atomic::AtomicU64,
}

/// What a confirmation found of a shard.
#[derive(Default)]
struct ShardSeen {
    /// The shards it had given keys to by then (ADR-033 §3a).
    children: Vec<kiseki_common::ids::ShardId>,
    /// The first key it had in the map when it was asked. It gets others by a
    /// merge (ADR-034 §2a), and the confirmation is not about those.
    from: Option<[u8; 32]>,
}

/// A shard that a read has to ask, and its first key in this node's map.
type ReadShard = (kiseki_common::ids::ShardId, [u8; 32]);

/// For a shard that is not in the map: the keys it had at any time.
const NOT_MAPPED: [u8; 32] = [0xff; 32];

/// I-CS2: a confirmed read of the control plane, which owns the namespace
/// registry and shard map an object read consults. Implemented by the
/// server's control-plane Raft store.
#[async_trait::async_trait]
pub trait ControlReadIndex: Send + Sync {
    /// A control-plane log index the leader confirmed by `ReadIndex` after
    /// this call began.
    async fn read_index(&self) -> Result<u64, String>;
    /// The highest control-plane log index this node has applied, with its
    /// namespace registry and shard map updated through it.
    fn applied_index(&self) -> u64;
    /// I-K9: what bounds the age of a read of `namespace`, `tenant`'s, as this
    /// node has it applied.
    async fn staleness_terms(
        &self,
        namespace: kiseki_common::ids::NamespaceId,
        tenant: kiseki_common::ids::OrgId,
    ) -> StalenessTerms;
    /// I-K14: whether what `tenant` writes in `namespace` now is to be compressed. Only a control
    /// plane that knows the tenant's setting and the tags says so.
    async fn compresses(
        &self,
        _namespace: kiseki_common::ids::NamespaceId,
        _tenant: kiseki_common::ids::OrgId,
    ) -> bool {
        false
    }
    /// `I-T2`: what bounds how much `tenant` has. `None`: nothing does.
    ///
    /// # Errors
    /// This node does not know yet.
    async fn capacity_of(
        &self,
        _tenant: kiseki_common::ids::OrgId,
    ) -> Result<Option<Arc<CapacityTerms>>, String> {
        Ok(None)
    }
}

/// I-K9: what bounds the age of a read.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StalenessTerms {
    /// The namespace's preference; `None` is
    /// [`kiseki_composition::namespace::DEFAULT_OBJECT_READ_STALENESS_MS`].
    pub preference_ms: Option<u64>,
    /// Whether HIPAA applies to its data.
    pub has_hipaa: bool,
    /// How long a read pin may hold, if the tenant's admin has said it (ADR-060 D2).
    pub longest_pin_ms: Option<u64>,
}

impl StalenessTerms {
    /// For a namespace whose rules this node does not know yet. Taken for
    /// one without a tag, a tagged one would be read too old.
    pub const UNKNOWN: Self = Self {
        preference_ms: None,
        has_hipaa: true,
        longest_pin_ms: None,
    };
}

/// I-CS2: how old a confirmation may be when a read is answered.
fn read_bound_ms(terms: StalenessTerms) -> u64 {
    let pref = terms
        .preference_ms
        .unwrap_or(kiseki_composition::namespace::DEFAULT_OBJECT_READ_STALENESS_MS);
    // The log is pruned past a node that has been gone for long on the
    // promise that no confirmation is used longer than this (GH #540).
    let max = kiseki_log::member_watch::READ_CONFIRMATION_MAX.as_millis();
    kiseki_control::tenant_policy_kernel::effective_staleness_ms(pref, terms.has_hipaa)
        .min(u64::try_from(max).unwrap_or(u64::MAX))
}

/// The clock that confirmations are dated by, in milliseconds.
///
/// Not the wall clock: one set back would keep an old confirmation fresh for
/// as long as the step. It starts a day in, so that 0 is never fresh.
fn confirm_clock_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let up = START.get_or_init(std::time::Instant::now).elapsed();
    86_400_000 + u64::try_from(up.as_millis()).unwrap_or(u64::MAX / 2)
}

/// How far ahead of this node's clock a presented perspective sequence may
/// be: `ADR-047`'s bound B, at the hard limit of `ClockSkewDetector` (I-T6).
/// A node further off is not fit to order writes, and a client must not be
/// able to push this one's clock out there.
const MAX_PRESENTED_AHEAD_MS: u64 = 5_000;

fn wall_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// I-V3: first poll interval while a POSIX read waits for its floor. It
/// doubles per retry up to [`POSIX_FLOOR_POLL_MAX`], so a refusing or
/// slow leader is not asked for a barrier every 5 ms.
const POSIX_FLOOR_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// I-V3: the longest pause between floor polls.
const POSIX_FLOOR_POLL_MAX: std::time::Duration = std::time::Duration::from_millis(100);

impl InMemoryGateway {
    /// The shards a namespace's reads can touch: its own shard, plus every
    /// shard of its shard map (ADR-033). The own shard has the namespace's
    /// policy, and all of its objects where it has no map.
    fn namespace_read_shards(
        &self,
        ns: &kiseki_composition::namespace::Namespace,
    ) -> Vec<ReadShard> {
        let mut shards = vec![(ns.shard_id, NOT_MAPPED)];
        if let Some((ref shard_map, _)) =
            *self.shard_map.read().lock_or_die("mem_gateway.shard_map")
        {
            if let Ok(map) = shard_map.get(&ns.id.0.to_string(), ns.tenant_id) {
                let others = map.shards.iter().filter(|r| r.shard_id != ns.shard_id);
                shards.extend(others.map(|r| (r.shard_id, r.range_start)));
                if let Some(own) = map.shards.iter().find(|r| r.shard_id == ns.shard_id) {
                    shards[0].1 = own.range_start;
                }
            }
        }
        shards
    }

    /// Ask for the position this node must apply (`fetch`, retried with
    /// backoff), then wait until its hydrator has applied it. The wait's
    /// decision is the verified `posix_read_floor_met`. Either step past
    /// `deadline` answers `ServiceUnavailable`.
    async fn await_applied<F, Fut>(
        &self,
        shard_id: kiseki_common::ids::ShardId,
        deadline: std::time::Instant,
        what: &str,
        fetch: F,
    ) -> Result<(), GatewayError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<
            Output = Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError>,
        >,
    {
        let mut pause = POSIX_FLOOR_POLL;
        let required = loop {
            // The leader may take longer than this read's budget; never
            // wait past the deadline.
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match tokio::time::timeout(remaining, fetch()).await {
                Ok(Ok(seq)) => break seq,
                _ if std::time::Instant::now() >= deadline => {
                    return Err(GatewayError::ServiceUnavailable(format!(
                        "{what}: none for shard {} within the read budget",
                        shard_id.0
                    )));
                }
                _ => {
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(POSIX_FLOOR_POLL_MAX);
                }
            }
        };
        let applied = || self.compositions.applied(shard_id).map_or(0, |seq| seq.0);
        let met = self
            .compositions
            .hydration()
            .wait_until(deadline, || {
                kiseki_view::view_pin_kernel::posix_read_floor_met(applied(), required.0)
            })
            .await;
        if met {
            return Ok(());
        }
        Err(GatewayError::ServiceUnavailable(format!(
            "{what}: shard {} applied {}, required {}",
            shard_id.0,
            applied(),
            required.0
        )))
    }

    fn read_confirm_of(&self, shard_id: kiseki_common::ids::ShardId) -> Arc<ShardReadConfirm> {
        Arc::clone(
            self.read_confirm
                .lock()
                .lock_or_die("mem_gateway.read_confirm")
                .entry(shard_id)
                .or_default(),
        )
    }

    /// I-CS2, the object read floor. Every source the read consults must be
    /// confirmed within the namespace's effective bound (the verified
    /// `effective_staleness_ms` of its preference and compliance tags):
    /// first the control plane, which owns the namespace registry and the
    /// shard map; then each of the namespace's shards. For each, the
    /// verified `is_within_staleness_bound` decides whether this node's
    /// confirmation is recent enough; if not, the node refreshes it (a
    /// `ReadIndex`-confirmed index, applied here). A refresh that does not
    /// finish within the read budget answers `ServiceUnavailable`, never a
    /// read older than the bound.
    ///
    /// A namespace still unknown once the control plane is confirmed may
    /// have been created on another node's first touch, which only the
    /// bootstrap shard's `NamespaceCreate` delta carries; that shard is
    /// confirmed too before the absence is answered.
    ///
    /// No log (in-memory gateway): no floor.
    ///
    /// Returns whether the namespace's own shards were confirmed. `false`
    /// is a namespace confirmed unknown: "absent" is a sound answer for it,
    /// but a row found under it is not (a row survives a restart, its
    /// namespace's registration need not), see [`unconfirmed_namespace`].
    async fn await_object_read_floor(
        &self,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<ReadFloor, GatewayError> {
        let budget = gateway_read_retry_budget();
        let began = std::time::Instant::now();
        let met = |confirmed| ReadFloor {
            confirmed,
            until: (std::time::Instant::now() + budget).min(began + budget * 2),
        };
        let Some(log) = self.compositions.log() else {
            return Ok(met(true));
        };
        // The kernel must accept at the instant the store is looked at for the
        // answer, not when the confirmation is checked. The read can spend
        // this floor's budget and then one more (`ReadFloor::until`), so
        // freshness is judged at the end of both. The kernel is monotone in
        // `now`. Counted from the start, a confirmation asked for since then
        // serves every read that was waiting, also at the strictest bound.
        let spend = u64::try_from(budget.as_millis().saturating_mul(2)).unwrap_or(u64::MAX);
        let answer_by = confirm_clock_ms().saturating_add(spend);
        let deadline = began + budget;

        let control = self
            .control_read
            .read()
            .lock_or_die("mem_gateway.control_read")
            .clone();
        let mut asked_for = u64::MAX;
        if let Some(control) = &control {
            let known = self.compositions.namespace(namespace_id);
            let terms = Self::staleness_terms(Some(control), known.as_ref()).await;
            asked_for = read_bound_ms(terms);
            self.confirm_control(control.as_ref(), asked_for, answer_by, deadline)
                .await?;
        }
        let ns = if let Some(ns) = self.compositions.namespace(namespace_id) {
            ns
        } else {
            let bootstrap = kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1));
            self.confirm_shard(
                log.as_ref(),
                (bootstrap, NOT_MAPPED),
                read_bound_ms(Self::staleness_terms(control.as_ref(), None).await),
                answer_by,
                deadline,
            )
            .await?;
            match self.compositions.namespace(namespace_id) {
                Some(ns) => ns,
                // Confirmed absent on every source within the bound.
                None => return Ok(met(false)),
            }
        };
        // Asked again: the confirmation may have brought a stricter rule, and
        // a namespace unknown until now has its own.
        let bound = read_bound_ms(Self::staleness_terms(control.as_ref(), Some(&ns)).await);
        if let Some(control) = control.as_ref().filter(|_| bound < asked_for) {
            self.confirm_control(control.as_ref(), bound, answer_by, deadline)
                .await?;
        }
        let mut shards = self.namespace_read_shards(&ns);
        let mut next = 0;
        while let Some(shard) = shards.get(next).copied() {
            next += 1;
            self.confirm_shard(log.as_ref(), shard, bound, answer_by, deadline)
                .await?;
            self.with_children(shard.0, &mut shards);
        }
        Ok(met(true))
    }

    /// I-K9: the terms for reads of `ns`. The control plane has them; a
    /// gateway without one has what its namespace was registered with.
    async fn staleness_terms(
        control: Option<&Arc<dyn ControlReadIndex>>,
        ns: Option<&kiseki_composition::namespace::Namespace>,
    ) -> StalenessTerms {
        let (Some(ns), Some(control)) = (ns, control) else {
            return ns.map_or(StalenessTerms::UNKNOWN, |ns| StalenessTerms {
                preference_ms: ns.read_staleness_pref_ms,
                has_hipaa: ns
                    .compliance_tags
                    .contains(&kiseki_composition::namespace::ComplianceTag::Hipaa),
                longest_pin_ms: None,
            });
        };
        control.staleness_terms(ns.id, ns.tenant_id).await
    }

    /// Whether `confirm`'s time is within `bound_ms` at the latest answer
    /// instant, `answer_by_ms`: the verified kernel decides.
    fn confirmation_fresh(confirm: &ShardReadConfirm, bound_ms: u64, answer_by_ms: u64) -> bool {
        kiseki_view::view_pin_kernel::is_within_staleness_bound(
            confirm
                .confirmed_at_ms
                .load(std::sync::atomic::Ordering::Acquire),
            answer_by_ms,
            bound_ms,
        )
    }

    /// I-CS2: confirm one shard's store within `bound_ms`, refreshing it by
    /// the shard leader's `ReadIndex` tip if needed (one refresh at a time).
    async fn confirm_shard(
        &self,
        log: &(dyn kiseki_log::traits::LogOps + Send + Sync),
        (shard_id, start): ReadShard,
        bound_ms: u64,
        answer_by_ms: u64,
        deadline: std::time::Instant,
    ) -> Result<(), GatewayError> {
        let confirm = self.read_confirm_of(shard_id);
        let fresh = || {
            let seen = confirm.seen.lock().lock_or_die("read_confirm.seen").from;
            seen.is_some_and(|from| from <= start)
                && Self::confirmation_fresh(&confirm, bound_ms, answer_by_ms)
        };
        if fresh() {
            return Ok(());
        }
        let _one_refresh = refresh_turn(&confirm, deadline).await?;
        if fresh() {
            return Ok(());
        }
        let asked_at = confirm_clock_ms();
        self.await_applied(shard_id, deadline, "I-CS2: read index", || {
            log.read_index(shard_id)
        })
        .await?;
        self.shard_confirmed((shard_id, start), asked_at)
    }

    /// This node's store has what the shard's leader had at `asked_at`, when
    /// the map said that the shard begins at `start`.
    fn shard_confirmed(
        &self,
        (shard_id, start): ReadShard,
        asked_at: u64,
    ) -> Result<(), GatewayError> {
        let confirm = self.read_confirm_of(shard_id);
        // Read under the lock: two reads can confirm at once, and the one
        // that looked first must not take a new shard off the list again.
        let mut seen = confirm.seen.lock().lock_or_die("read_confirm.seen");
        let given = self.compositions.with_storage_locked(|s| s.given(shard_id));
        let given = given.map_err(|e| {
            let text = format!("the splits of a shard are unreadable: {e}");
            GatewayError::ServiceUnavailable(text)
        })?;
        seen.children = given.into_iter().map(|part| part.to).collect();
        confirm
            .confirmed_at_ms
            .fetch_max(asked_at, std::sync::atomic::Ordering::AcqRel);
        seen.from = Some(seen.from.map_or(start, |from| from.min(start)));
        Ok(())
    }

    /// Add the shards that a confirmed one was split into. This node's map may
    /// not have them yet, and a write in one of them can be acknowledged.
    fn with_children(&self, shard_id: kiseki_common::ids::ShardId, shards: &mut Vec<ReadShard>) {
        let confirm = self.read_confirm_of(shard_id);
        let children = {
            let seen = confirm.seen.lock().lock_or_die("read_confirm.seen");
            seen.children.clone()
        };
        let Some(log) = self.compositions.log() else {
            return;
        };
        for child in kiseki_log::counts::still_open(log.as_ref(), children) {
            if !shards.iter().any(|(shard, _)| *shard == child) {
                shards.push((child, NOT_MAPPED));
            }
        }
    }

    /// I-CS2: confirm this node's namespace registry and shard map within
    /// `bound_ms`: the control-plane leader's `ReadIndex`, then this node's
    /// control-plane apply reaching it.
    async fn confirm_control(
        &self,
        control: &dyn ControlReadIndex,
        bound_ms: u64,
        answer_by_ms: u64,
        deadline: std::time::Instant,
    ) -> Result<(), GatewayError> {
        let confirm = &self.control_confirm;
        if Self::confirmation_fresh(confirm, bound_ms, answer_by_ms) {
            return Ok(());
        }
        let _one_refresh = refresh_turn(confirm, deadline).await?;
        if Self::confirmation_fresh(confirm, bound_ms, answer_by_ms) {
            return Ok(());
        }
        self.refresh_control(control, deadline).await
    }

    /// The control plane as of now: a refresh that begins after this call.
    /// Callers waiting together are served by one refresh.
    async fn confirm_control_now(
        &self,
        control: &dyn ControlReadIndex,
        deadline: std::time::Instant,
    ) -> Result<(), GatewayError> {
        use std::sync::atomic::Ordering::SeqCst;
        let confirm = &self.control_confirm;
        let ticket = confirm.asked.fetch_add(1, SeqCst) + 1;
        let _one_refresh = refresh_turn(confirm, deadline).await?;
        if confirm.served.load(SeqCst) >= ticket {
            return Ok(());
        }
        let serves = confirm.asked.load(SeqCst);
        self.refresh_control(control, deadline).await?;
        confirm.served.store(serves, SeqCst);
        Ok(())
    }

    /// One control-plane refresh. The caller holds `control_confirm.refresh`.
    async fn refresh_control(
        &self,
        control: &dyn ControlReadIndex,
        deadline: std::time::Instant,
    ) -> Result<(), GatewayError> {
        let confirm = &self.control_confirm;
        let asked_at = confirm_clock_ms();
        let mut pause = POSIX_FLOOR_POLL;
        let required = loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match tokio::time::timeout(remaining, control.read_index()).await {
                Ok(Ok(index)) => break index,
                _ if std::time::Instant::now() >= deadline => {
                    return Err(GatewayError::ServiceUnavailable(
                        "I-CS2: no control-plane read index within the read budget".into(),
                    ));
                }
                _ => {
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(POSIX_FLOOR_POLL_MAX);
                }
            }
        };
        loop {
            let applied = control.applied_index();
            if kiseki_view::view_pin_kernel::posix_read_floor_met(applied, required) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(GatewayError::ServiceUnavailable(format!(
                    "I-CS2: control plane applied {applied}, required {required}"
                )));
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(POSIX_FLOOR_POLL_MAX);
        }
        confirm
            .confirmed_at_ms
            .fetch_max(asked_at, std::sync::atomic::Ordering::AcqRel);
        Ok(())
    }

    /// I-V3, the POSIX read floor. For every shard of the namespace: take
    /// the shard leader's read barrier (the tip once every write acked
    /// before now is incorporated, confirmed by `ReadIndex`), then wait
    /// until this node's hydrator has applied up to it. The decision is
    /// the verified `posix_read_floor_met`. A floor not reached within the
    /// read retry budget answers `ServiceUnavailable`, never a stale read.
    ///
    /// No log (in-memory gateway): no floor. A namespace unknown here is
    /// looked for as the object floor does, on the control plane and the
    /// bootstrap shard. Returns whether the namespace's own shards were
    /// confirmed, as [`Self::await_object_read_floor`] does.
    async fn await_posix_read_floor(
        &self,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<bool, GatewayError> {
        let Some(log) = self.compositions.log() else {
            return Ok(true);
        };
        let deadline = std::time::Instant::now() + gateway_read_retry_budget();
        let ns = if let Some(ns) = self.compositions.namespace(namespace_id) {
            ns
        } else {
            let control = self
                .control_read
                .read()
                .lock_or_die("mem_gateway.control_read")
                .clone();
            if let Some(control) = control {
                self.confirm_control_now(control.as_ref(), deadline).await?;
            }
            let bootstrap = kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1));
            self.await_applied(bootstrap, deadline, "I-V3: read barrier", || {
                log.read_barrier(bootstrap)
            })
            .await?;
            match self.compositions.namespace(namespace_id) {
                Some(ns) => ns,
                None => return Ok(false),
            }
        };
        let mut shards = self.namespace_read_shards(&ns);
        let mut next = 0;
        while let Some(shard) = shards.get(next).copied() {
            next += 1;
            let shard_id = shard.0;
            let asked_at = confirm_clock_ms();
            self.await_applied(shard_id, deadline, "I-V3: read barrier", || {
                log.read_barrier(shard_id)
            })
            .await?;
            // A completed barrier is also a leader-confirmed tip (I-CS2).
            self.shard_confirmed(shard, asked_at)?;
            self.with_children(shard_id, &mut shards);
        }
        Ok(true)
    }
}

impl InMemoryGateway {
    /// What a delete waits for before it looks: every write acknowledged
    /// before it is in the log. A Delete carries no perspective sequence, so
    /// one that lands before the write it deletes is undone by it. The
    /// control plane is asked first: that write may be on a shard this node
    /// has not heard of. Returns whether the namespace's shards were
    /// confirmed.
    async fn await_delete_floor(
        &self,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<ReadFloor, GatewayError> {
        let barrier = self.await_floor_of_now(namespace_id).await?;
        let floor = self.await_object_read_floor(namespace_id).await?;
        Ok(ReadFloor {
            confirmed: floor.confirmed && barrier,
            ..floor
        })
    }

    /// The shard leaders' barrier (I-V3) on every shard the namespace has
    /// now, not on those this node last heard of. `false` is a namespace
    /// confirmed absent.
    async fn await_floor_of_now(
        &self,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<bool, GatewayError> {
        let deadline = std::time::Instant::now() + gateway_read_retry_budget();
        self.await_control_of_now(deadline).await?;
        self.await_posix_read_floor(namespace_id).await
    }

    /// Wait until this node has what the control plane had committed when this began.
    /// A gateway without a control plane has nothing to wait for.
    ///
    /// # Errors
    /// `ServiceUnavailable`: not by the `deadline`.
    async fn await_control_of_now(&self, deadline: std::time::Instant) -> Result<(), GatewayError> {
        let control = self
            .control_read
            .read()
            .lock_or_die("mem_gateway.control_read")
            .clone();
        match control {
            Some(control) => self.confirm_control_now(control.as_ref(), deadline).await,
            None => Ok(()),
        }
    }

    /// The object a delete or a rename names, if it is this tenant's, in
    /// `requested_ns`, and that namespace's floor was `confirmed`.
    fn owned_object(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        requested_ns: kiseki_common::ids::NamespaceId,
        composition_id: kiseki_common::ids::CompositionId,
        confirmed: bool,
    ) -> Result<kiseki_composition::Composition, GatewayError> {
        let comp = self.compositions.get(composition_id).map_err(|e| {
            tracing::warn!(error = %e, "gateway: the object to change is not in the store");
            composition_error(&e)
        })?;
        if !same_tenant(comp.tenant_id, tenant_id) {
            tracing::warn!(
                expected_tenant = %tenant_id.0,
                actual_tenant = %comp.tenant_id.0,
                "gateway: tenant mismatch on the object to change",
            );
            return Err(GatewayError::AuthenticationFailed("tenant mismatch".into()));
        }
        // The floor covered the named namespace only (as in `read`).
        if comp.namespace_id != requested_ns {
            return Err(composition_missing(composition_id));
        }
        if !confirmed {
            return Err(unconfirmed_namespace(requested_ns));
        }
        Ok(comp)
    }

    /// The nodes that a chunk's row names. If the content was stored before
    /// the cluster grew, it is where it was. Else the computed ones: when
    /// `target_copies` is set, exactly that many nodes via rendezvous hashing;
    /// when 0 (the 16b posture) the whole cluster set.
    fn placement_of(&self, chunk_id: &kiseki_common::ids::ChunkId) -> Vec<u64> {
        let (nodes, copies) = (&self.cluster_placement, self.target_copies);
        self.chunks.placed_elsewhere(chunk_id).unwrap_or_else(|| {
            if copies > 0 {
                kiseki_chunk_cluster::pick_placement(chunk_id, nodes, copies)
            } else {
                nodes.clone()
            }
        })
    }

    /// Whether enough nodes hold every one of `chunks`: `No` if one is gone.
    async fn all_held(&self, chunks: &[ChunkAt]) -> Held {
        use futures::StreamExt as _;
        let mut answers = futures::stream::iter(chunks.to_vec())
            .map(|(id, place)| async move { self.chunks.is_held_at(&id, &place).await })
            .buffer_unordered(16);
        let mut all = Held::Yes;
        while let Some(held) = answers.next().await {
            match held {
                Held::Yes => {}
                Held::No => return Held::No,
                Held::Unknown => all = Held::Unknown,
            }
        }
        all
    }

    /// I-C2: a node keeps a chunk it received, or said it has, for a grace
    /// period, and the row of a write keeps it once it is in the log. Whether
    /// that took so long that `chunks` may be gone from too many nodes.
    async fn may_be_gone(&self, since: Stopwatch, chunks: &[ChunkAt]) -> bool {
        since.elapsed() > self.ask_again_after && self.all_held(chunks).await != Held::Yes
    }

    /// If the chunks of a write may be gone, send them again. Before the log
    /// hears of them (I-L5), and once more before the write is acknowledged:
    /// its row is in the log then, and nothing frees what is stored from there
    /// on.
    ///
    /// # Errors
    /// `ServiceUnavailable` if too few nodes hold them.
    async fn keep_whole(
        &self,
        since: Stopwatch,
        landed: &[ChunkLanded],
        data: &[u8],
        keys: &ChunkKeys,
        master_key: &SystemMasterKey,
        pool: &str,
    ) -> Result<(), GatewayError> {
        let stored = landed.iter().filter(|l| l.in_chunk_store);
        let named: Vec<ChunkAt> = stored.map(|l| (l.id, l.place.clone())).collect();
        if !self.may_be_gone(since, &named).await {
            return Ok(());
        }
        tracing::warn!(
            chunks = named.len(),
            "gateway write: slow; sending its chunks again"
        );
        for (piece, landed) in pieces_of(data)
            .zip(landed)
            .filter(|(_, l)| l.in_chunk_store)
        {
            let packed = if landed.is_packed {
                packed::packed(keys.tenant, piece).await?
            } else {
                None
            };
            let stored = packed.as_ref().map_or(piece, |p| p.as_slice());
            let (id, secret, _) = self.chunk_identity(keys, stored, landed.is_packed)?;
            let sealed = kiseki_crypto::object_key::seal_object(
                &self.aead, master_key, &id, &secret, stored,
            )
            .map_err(|e| GatewayError::Upstream(e.to_string()))?;
            // Whatever the reason, whoever still has the data must keep it.
            let sent = self.chunks.write_chunk_at(sealed, pool, &landed.place);
            let sent = sent.await;
            sent.map_err(|e| GatewayError::ServiceUnavailable(e.to_string()))?;
        }
        // Sending many can take as long again. Who says it has one keeps it.
        if self.all_held(&named).await != Held::Yes {
            return Err(GatewayError::ServiceUnavailable(
                "too few nodes keep the data of this write".into(),
            ));
        }
        Ok(())
    }

    /// I-L5, I-C2: a part's chunks have no row until the upload completes. If
    /// other objects with the same content were deleted meanwhile, they may be
    /// gone.
    async fn parts_still_held(&self, chunks: &[ChunkAt]) -> Result<(), GatewayError> {
        match self.all_held(chunks).await {
            Held::Yes => Ok(()),
            Held::No => Err(GatewayError::InvalidArgument(
                "a part of this upload is no longer stored; upload it again".into(),
            )),
            Held::Unknown => Err(GatewayError::ServiceUnavailable(
                "too few nodes answer for the parts of this upload".into(),
            )),
        }
    }

    /// F-D7: the nodes free a chunk that no row names after a while. The parts of the uploads that
    /// go on here are such chunks, and only this gateway knows of them: it asks for them again.
    /// Uploads for which nothing was done for `idle` are dropped.
    pub async fn keep_open_uploads(&self, idle: std::time::Duration) {
        use futures::StreamExt as _;
        let parts = futures::stream::iter(self.compositions.open_parts());
        let keep = |id| async move { self.chunks.keep(&id, &self.placement_of(&id)).await };
        parts.for_each_concurrent(16, keep).await;
        // `I-O6`: a client that is refused cannot go on, and has the whole time again afterwards.
        let mark = self.compositions.log().and_then(|log| log.maintenance());
        if mark.is_some_and(|mark| mark.now().all) {
            self.compositions.uploads_go_on();
            return;
        }
        // After the others: each of these can take a second.
        let mut dropped = 0;
        for id in self.compositions.idle_uploads(idle) {
            let deadline = std::time::Instant::now() + gateway_read_retry_budget();
            let mut unknown = Vec::new();
            for sent in self.compositions.completions_sent(&id) {
                match self.end_completion(&id, &sent, deadline).await {
                    // The object is there, and its client never asked again.
                    Ok(Ended::Logged) => self
                        .compositions
                        .retire_multipart(&id, MultipartState::InProgress),
                    Ok(Ended::Never) => {}
                    Ok(Ended::Unknown) => unknown.push(sent.object),
                    Err(e) => {
                        tracing::debug!(error = %e, "an idle upload stays until its completion is decided");
                    }
                }
            }
            if self.compositions.drop_upload(&id, &unknown, idle).is_ok() {
                dropped += 1;
            }
        }
        if dropped > 0 {
            tracing::info!(
                dropped,
                ?idle,
                "uploads that nobody went on with were given up"
            );
        }
    }

    /// As [`Self::keep_whole`] for a completion that relies on its parts
    /// `since`. Their bytes are with the client.
    async fn parts_kept(&self, since: Stopwatch, parts: &[ChunkAt]) -> Result<(), GatewayError> {
        if self.may_be_gone(since, parts).await {
            return Err(GatewayError::ServiceUnavailable(
                "the completion took too long and a part may be gone".into(),
            ));
        }
        Ok(())
    }

    /// The shard that what is said under `hashed_key` goes to (ADR-033 §6).
    ///
    /// A node can have the namespace before its shard map. It must not guess:
    /// what it wrote elsewhere would have no order with the rest of what is
    /// said about the name (I-V2). Only without a control plane, and for the
    /// bootstrap namespace, is there no map; those have one shard, `home`.
    ///
    /// # Errors
    /// `ServiceUnavailable` while this node has no map for the namespace.
    fn write_shard(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
        home: kiseki_common::ids::ShardId,
        hashed_key: &[u8; 32],
    ) -> Result<kiseki_common::ids::ShardId, GatewayError> {
        let shard_map = self.shard_map.read().lock_or_die("mem_gateway.unknown");
        let Some((ref maps, unmapped)) = *shard_map else {
            return Ok(home);
        };
        let map = maps.get(&namespace_id.0.to_string(), tenant_id).ok();
        map.and_then(|map| kiseki_control::shard_topology::route_to_shard(&map, hashed_key))
            .or_else(|| (unmapped == Some(namespace_id)).then_some(home))
            .ok_or_else(|| {
                GatewayError::ServiceUnavailable(format!(
                    "this node does not know the shards of namespace {} yet",
                    namespace_id.0
                ))
            })
    }

    /// How large an object may be to go into the log of the shard that this key is in. `None`
    /// until that shard has said.
    fn limit_of_log(
        &self,
        ns: &kiseki_composition::namespace::Namespace,
        key: Option<[u8; 32]>,
    ) -> Option<u64> {
        let shard = key.map(|key| self.write_shard(ns.tenant_id, ns.id, ns.shard_id, &key));
        // Without a map the write is refused later.
        let shard = shard.and_then(Result::ok).unwrap_or(ns.shard_id);
        self.per_shard_inline_threshold.read().get(&shard).copied()
    }

    /// The shard that the object is in: that of its Create, and of all that
    /// the log says about it later (I-V2).
    ///
    /// # Errors
    /// `ServiceUnavailable` while this node has no map for the namespace.
    pub fn shard_of(
        &self,
        row: &kiseki_composition::Composition,
    ) -> Result<kiseki_common::ids::ShardId, GatewayError> {
        self.write_shard(
            row.tenant_id,
            row.namespace_id,
            row.shard_id,
            &row.hashed_key,
        )
    }

    /// `I-O6`: take new data, which goes to `shard`, if this node takes any now (ADR-025, W2). The
    /// log asks as well, when the data are stored already.
    fn take(
        &self,
        tenant: kiseki_common::ids::OrgId,
        shard: impl FnOnce() -> Option<kiseki_common::ids::ShardId>,
    ) -> Result<Option<Taken>, GatewayError> {
        let Some(mark) = self.compositions.log().and_then(|log| log.maintenance()) else {
            return Ok(None);
        };
        let why = "no new data is taken: maintenance, or this node cannot tell; retry";
        let taken = mark.lets(tenant, shard);
        taken
            .map(Some)
            .ok_or_else(|| GatewayError::ServiceUnavailable(why.into()))
    }

    /// Whether the namespace takes changes.
    fn writable(&self, ns: kiseki_common::ids::NamespaceId) -> Result<(), GatewayError> {
        match self.namespace_meta.read().get(&ns) {
            Some(meta) if meta.read_only => Err(GatewayError::ReadOnlyNamespace),
            _ => Ok(()),
        }
    }

    /// Whether this node has the row, for a caller that waited until its own
    /// change was applied. That is all it needs: asking the leader for a newer
    /// position could refuse an outcome that is known.
    fn has_row(&self, id: kiseki_common::ids::CompositionId) -> Result<bool, GatewayError> {
        match self.compositions.get(id) {
            Ok(_) => Ok(true),
            Err(kiseki_composition::CompositionError::CompositionNotFound(_)) => Ok(false),
            Err(e) => Err(composition_error(&e)),
        }
    }

    /// Why the log refused `name`.
    async fn name_refused(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
        name: &str,
    ) -> Result<GatewayError, GatewayError> {
        let named = self.named_row(tenant_id, namespace_id, name).await?;
        Ok(match named {
            Some(_) => GatewayError::AlreadyExists("the name is taken".into()),
            // The other is gone since: ask again.
            None => GatewayError::ServiceUnavailable("the name changed meanwhile".into()),
        })
    }

    async fn content_type(
        &self,
        row: &kiseki_composition::Composition,
    ) -> Result<Option<String>, GatewayError> {
        let Some(sealed) = &row.content_type else {
            return Ok(None);
        };
        let key = self.tenant_name_key(row.tenant_id).await?;
        let opened = key.open_attribute(row.id, sealed);
        Ok(Some(opened.map_err(tenant_key_error)?))
    }

    /// The row `id`, if the namespace has it and it is this tenant's, and by when it
    /// is to be shown ([`ReadFloor::until`]).
    async fn row(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
        id: kiseki_common::ids::CompositionId,
    ) -> Result<Option<(kiseki_composition::Composition, std::time::Instant)>, GatewayError> {
        let ReadFloor { confirmed, until } = self.await_object_read_floor(namespace_id).await?;
        self.await_incorporated(&[id], until).await?;
        let row = match self.compositions.get(id) {
            Ok(c) if same_tenant(c.tenant_id, tenant_id) && c.namespace_id == namespace_id => c,
            Ok(_) | Err(kiseki_composition::error::CompositionError::CompositionNotFound(_)) => {
                return Ok(None);
            }
            Err(e) => return Err(composition_error(&e)),
        };
        if !confirmed {
            return Err(unconfirmed_namespace(namespace_id));
        }
        Ok(Some((row, until)))
    }

    /// Whether this node stopped to follow a shard of the namespace. Of one
    /// that it does not know, any shard may be.
    fn hydrator_halted(&self, namespace_id: kiseki_common::ids::NamespaceId) -> bool {
        let shards = self.compositions.namespace(namespace_id).map(|ns| {
            let mut shards = self.namespace_read_shards(&ns);
            let mut next = 0;
            while let Some((shard, _)) = shards.get(next).copied() {
                next += 1;
                self.with_children(shard, &mut shards);
            }
            shards
        });
        // What cannot be read is no proof that nothing is missing.
        self.compositions.with_storage_locked(|s| match shards {
            Some(shards) => shards
                .iter()
                .any(|(shard, _)| s.halted(*shard).unwrap_or(true)),
            None => s.halted_any().unwrap_or(true),
        })
    }

    /// What `name` leads to, and whether it is a file.
    async fn named_row(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
        name: &str,
    ) -> Result<Option<(kiseki_common::ids::CompositionId, bool)>, GatewayError> {
        // I-CS2 / clause (R): "absent" must come from a prefix within the
        // bound too, so the name lookup meets the object read floor.
        let (confirmed, key, until) = self.named_floor(tenant_id, namespace_id).await?;
        let comps = self.compositions.as_ref();
        let Some(key) = key else {
            return Ok(None);
        };
        let pending = comps.pending_named(namespace_id, name, key.as_ref());
        self.await_incorporated(&pending, until).await?;
        let named = || {
            comps
                .lookup_by_name(namespace_id, name, key.as_ref())
                .map_err(|e| {
                    tracing::warn!(error = %e, "gateway named_row: lookup_by_name failed");
                    name_error(&e)
                })
        };
        let mut id = named()?;
        if let Some(found) = id.filter(|id| comps.awaits_delete(*id)) {
            self.await_incorporated(&[found], until).await?;
            id = named()?;
        }
        if id.is_some() && !confirmed {
            return Err(unconfirmed_namespace(namespace_id));
        }
        // As a read by id does: a node whose hydrator has stopped may lack it.
        if id.is_none() && self.hydrator_halted(namespace_id) {
            return Err(GatewayError::ServiceUnavailable(
                "composition hydrator halted; retry against another node".into(),
            ));
        }
        // Tenant ownership check: a composition's tenant must match
        // the requesting tenant. Without this, two tenants who happen
        // to use the same namespace_id (administrative misconfiguration)
        // would see each other's keys.
        let mut file = true;
        if let Some(comp_id) = id {
            match comps.get(comp_id) {
                Ok(comp) => {
                    file = comp.node.is_file();
                    if !same_tenant(comp.tenant_id, tenant_id) {
                        tracing::warn!(
                            expected_tenant = %tenant_id.0,
                            actual_tenant = %comp.tenant_id.0,
                            "gateway named_row: tenant mismatch — returning None",
                        );
                        return Ok(None);
                    }
                }
                // Replaced or removed since: the caller's read says so.
                Err(kiseki_composition::CompositionError::CompositionNotFound(_)) => {}
                Err(e) => return Err(composition_error(&e)),
            }
        }
        tracing::debug!(found = id.is_some(), "gateway named_row: done");
        Ok(id.map(|id| (id, file)))
    }

    /// Every name with its row, in order, directories and symlinks included.
    async fn named_rows(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
        prefix: Option<&str>,
    ) -> Result<Vec<(ListedFile, kiseki_composition::Composition)>, GatewayError> {
        // I-CS2: a listing reports absence too; it meets the object floor.
        let (confirmed, key, until) = self.named_floor(tenant_id, namespace_id).await?;
        let comps = self.compositions.as_ref();
        let Some(key) = key else {
            return Ok(Vec::new());
        };
        self.await_incorporated(&comps.pending_in(namespace_id), until)
            .await?;
        let names = comps
            .list_names(namespace_id, prefix, key.as_ref())
            .map_err(|e| {
                tracing::warn!(error = %e, "gateway named_rows: list_names failed");
                name_error(&e)
            })?;
        if !names.is_empty() && !confirmed {
            return Err(unconfirmed_namespace(namespace_id));
        }
        let out = self.rows_of(tenant_id, namespace_id, names, key.as_ref())?;
        tracing::debug!(returned = out.len(), "gateway named_rows: done");
        Ok(out)
    }

    /// The rows of `names`, as listed a moment ago.
    fn rows_of(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: NamespaceId,
        names: Vec<(String, CompositionId, CompositionId)>,
        key: &dyn NameKey,
    ) -> Result<Vec<(ListedFile, kiseki_composition::Composition)>, GatewayError> {
        let comps = self.compositions.as_ref();
        let mut out: Vec<(ListedFile, _)> = Vec::with_capacity(names.len());
        // Files that took a listed name since.
        let mut moved = std::collections::HashMap::new();
        for (name, object, file) in names {
            // Pull the composition for size + tenant filter.
            let found = match comps.get(object) {
                Ok(object) => Some(FoundFile {
                    file,
                    name,
                    object,
                    view: None,
                }),
                // Replaced since the names were listed, or removed. It may have
                // been renamed as well, and had this name then.
                Err(kiseki_composition::CompositionError::CompositionNotFound(_)) => {
                    if let Some(now) = self.find_file(namespace_id, FileRef::Id(file), key)? {
                        Some(FoundFile { name, ..now })
                    } else {
                        let now = self.find_file(namespace_id, FileRef::Name(&name), key)?;
                        if let Some(now) = &now {
                            moved.insert(now.file, now.name.clone());
                        }
                        now
                    }
                }
                Err(e) => return Err(composition_error(&e)),
            };
            let Some(FoundFile {
                file, name, object, ..
            }) = found
            else {
                continue;
            };
            if same_tenant(object.tenant_id, tenant_id) {
                let listed = ListedFile {
                    name,
                    file,
                    object: object.id,
                    kind: object.node.kind.without_target(),
                };
                out.push((listed, object));
            }
        }
        // One that had another listed name is not there twice.
        out.retain(|(f, _)| moved.get(&f.file).is_none_or(|name| *name == f.name));
        Ok(out)
    }

    /// What `which` leads to in this node's store.
    fn find_file(
        &self,
        namespace_id: NamespaceId,
        which: FileRef<'_>,
        key: &dyn NameKey,
    ) -> Result<Option<FoundFile>, GatewayError> {
        let failed =
            |e: kiseki_composition::persistent::PersistentStoreError| composition_error(&e.into());
        let comps = self.compositions.as_ref();
        let name = match which {
            FileRef::Id(file) => {
                let now = comps.with_storage_locked(|s| s.file_lookup(file));
                let Some(now) = now.map_err(failed)?.filter(|now| now.ns == namespace_id) else {
                    return Ok(None);
                };
                let name = key.open(&now.name).map_err(|e| name_error(&e.into()))?;
                let object = now.object;
                return Ok(Some(FoundFile {
                    file,
                    name,
                    object,
                    view: None,
                }));
            }
            FileRef::Name(name) => name,
        };
        let token = key.token(namespace_id, name);
        for _ in 0..crate::ops::FIND_TRIES {
            let there = comps.with_storage_locked(|s| s.file_named(namespace_id, &token));
            let Some((id, file)) = there.map_err(failed)? else {
                return Ok(None);
            };
            match comps.get(id) {
                Ok(object) => {
                    let name = name.to_owned();
                    return Ok(Some(FoundFile {
                        file,
                        name,
                        object,
                        view: None,
                    }));
                }
                // Replaced or removed since the line above.
                Err(kiseki_composition::CompositionError::CompositionNotFound(_)) => {}
                Err(e) => return Err(composition_error(&e)),
            }
        }
        Err(GatewayError::ServiceUnavailable(
            "the name keeps changing".into(),
        ))
    }

    /// Why the log refused to make `change`.
    async fn change_refused(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        change: &NamedChange,
        key: &dyn NameKey,
    ) -> Result<GatewayError, GatewayError> {
        let ns = change.namespace_id;
        let now = self.find_file(ns, FileRef::Id(change.file), key)?;
        match (&change.to, now) {
            (Some(to), Some(now)) if now.name == change.name => {
                self.name_refused(tenant_id, ns, to).await
            }
            // Removed, or renamed by somebody else.
            _ => Ok(composition_missing(change.file)),
        }
    }

    /// Give up the references of an object that a gateway without a log removed. With a
    /// log, its shard counts them.
    async fn release_references(&self, released: &[kiseki_common::ids::ChunkId]) {
        for chunk_id in released {
            let _ = self.chunks.decrement_refcount(chunk_id).await;
        }
    }

    /// Put `change` into the log and wait until this node has applied it. The
    /// log goes on without this request, and gives up the references of what
    /// it removed, if the request is given up or `deadline` passes.
    async fn log_change(
        &self,
        log: &SharedLog,
        change: LoggedChange,
        what: &str,
        deadline: std::time::Instant,
    ) -> Result<Became, GatewayError> {
        let sender = self.sender(log);
        let (tell, mut told) = tokio::sync::oneshot::channel();
        let sent = tokio::spawn(sender.send(change, deadline, tell));
        match tokio::time::timeout_at(deadline.into(), sent).await {
            Ok(Ok(Ok(became))) => Ok(became),
            Ok(Ok(Err(e))) => {
                tracing::warn!(error = %e, "gateway: {what} is not logged");
                Err(append_error(what, &e))
            }
            Ok(Err(e)) => Err(GatewayError::Upstream(format!("{what}: {e}"))),
            // It may be applied, with many references still to give up.
            Err(_) => told.try_recv().map_err(|_| {
                let text = format!("I-V2: {what}: not applied here in time");
                GatewayError::ServiceUnavailable(text)
            }),
        }
    }

    fn sender(&self, log: &SharedLog) -> ChangeSender {
        ChangeSender {
            log: Arc::clone(log),
            forwarder: self.forwarder.clone(),
            compositions: Arc::clone(&self.compositions),
            chunks: Arc::clone(&self.chunks),
        }
    }

    /// The entry that removes `row`.
    fn delete_of(
        &self,
        row: &kiseki_composition::Composition,
    ) -> Result<LoggedChange, GatewayError> {
        Ok(LoggedChange {
            shard: self.shard_of(row)?,
            tenant_id: row.tenant_id,
            operation: kiseki_log::delta::OperationType::Delete,
            hashed_key: row.hashed_key,
            payload: kiseki_composition::encode_composition_delete_payload(row.id),
            named: None,
            once: None,
            deletes: Some(row.id),
            under: Vec::new(),
        })
    }

    /// Delete an object once [`Self::await_delete_floor`] was met.
    async fn delete_confirmed(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        requested_ns: kiseki_common::ids::NamespaceId,
        composition_id: kiseki_common::ids::CompositionId,
        confirmed: bool,
    ) -> Result<(), GatewayError> {
        let find = || self.owned_object(tenant_id, requested_ns, composition_id, confirmed);
        let mut comp = find()?;
        let Some(log) = self.compositions.log() else {
            let removed = self.compositions.delete(composition_id);
            let removed = removed.map_err(|e| composition_error(&e))?;
            if let kiseki_composition::DeleteResult::Removed(released) = removed {
                self.release_references(&released).await;
            }
            return Ok(());
        };
        // The Delete goes into the log, and every node's hydrator removes the
        // object, this node's too (I-V2).
        let deadline = std::time::Instant::now() + OUTCOME_WAIT;
        loop {
            let delete = self.delete_of(&comp)?;
            match self.log_change(&log, delete, "delete", deadline).await? {
                // By this delete or by another one.
                Became::Judged(Verdict::Made | Verdict::Refused | Verdict::Outdated) => {
                    return Ok(());
                }
                Became::Judged(Verdict::Elsewhere) | Became::Moved => {
                    self.pause_before_again(deadline).await?;
                }
                _ if !self.has_row(composition_id)? => return Ok(()),
                Became::Unknown | Became::RuledOut => return Err(outcome_unknown()),
            }
            comp = match find() {
                Err(GatewayError::NotFound(_)) => return Ok(()),
                found => found?,
            };
        }
    }

    /// Put `append` into the log of the shard that takes its key, and return
    /// which one that is.
    async fn append_by_key(
        &self,
        log: &SharedLog,
        mut append: kiseki_log::traits::AppendChunkAndDeltaRequest,
        route: &Route,
    ) -> (
        kiseki_common::ids::ShardId,
        Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError>,
    ) {
        let deadline = std::time::Instant::now() + OUTCOME_WAIT;
        loop {
            let logged = kiseki_composition::log_bridge::append_forwarding_to(
                log.as_ref(),
                self.forwarder.as_deref(),
                &append,
            )
            .await;
            let moved = match &logged {
                Err(refused) => self.moved_to(refused, route, deadline).await,
                Ok(_) => None,
            };
            match moved {
                Some(shard) => append.delta.shard_id = shard,
                None => return (append.delta.shard_id, logged),
            }
        }
    }

    /// The sequence that all sends of the change `id` are sent as.
    fn seq_of(
        &self,
        sends: &Sends,
        id: uuid::Uuid,
        shard: kiseki_common::ids::ShardId,
    ) -> kiseki_log::intent::PerspectiveSeq {
        let bases = || self.compositions.all_bases();
        let keep = || self.compositions.hydration().keep(id);
        sends.seq(shard, bases, || self.next_perspective_seq(), keep)
    }

    /// `seq` did nothing, and never will: the next send of `id` is as another.
    fn send_anew(&self, sends: &Sends, seq: kiseki_log::intent::PerspectiveSeq, id: uuid::Uuid) {
        self.compositions.hydration().forget_elsewhere(id);
        sends.renew(seq);
    }

    /// Whether the file is as `change` leaves it, for one that was sent before
    /// and that this node did not judge.
    fn looks_made(
        &self,
        change: &NamedChange,
        key: &dyn kiseki_composition::naming::NameKey,
    ) -> Result<bool, GatewayError> {
        let now = self.find_file(change.namespace_id, FileRef::Id(change.file), key)?;
        Ok(now.map(|now| now.name) == change.to)
    }

    /// [`Self::append_by_key`] for the next version of a file, which can be
    /// sent again: the log has it once (`I-L16`). Returns what it was sent as,
    /// too. When this returns a position up to which this node has applied it,
    /// the outcome or the rows say what became of it.
    async fn append_version(
        &self,
        log: &SharedLog,
        mut append: kiseki_log::traits::AppendChunkAndDeltaRequest,
        route: &Route,
        id: kiseki_common::ids::CompositionId,
        next: &NextVersion,
    ) -> (
        kiseki_common::ids::ShardId,
        kiseki_log::intent::PerspectiveSeq,
        Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError>,
    ) {
        use kiseki_log::error::LogError;
        let deadline = std::time::Instant::now() + OUTCOME_WAIT;
        loop {
            let shard = append.delta.shard_id;
            let seq = self.seq_of(&next.sends, id.0, shard);
            let (fwd, under) = (self.forwarder.as_deref(), next.sends.proofs());
            let placed =
                log_bridge::append_once_forwarding_to(log.as_ref(), fwd, &append, seq, under).await;
            match placed {
                Ok(Placed::In(at)) => return (shard, seq, Ok(at)),
                Ok(Placed::RuledOut(at)) => {
                    let what = "I-L16: flush";
                    let applied = self.await_applied(shard, deadline, what, || async { Ok(at) });
                    if applied.await.is_err() {
                        return (shard, seq, Err(LogError::Unavailable));
                    }
                    match self.fate(id, next) {
                        Ok(Fate::NotMade) => self.send_anew(&next.sends, seq, id.0),
                        Ok(_) => return (shard, seq, Ok(at)),
                        Err(_) => return (shard, seq, Err(LogError::Unavailable)),
                    }
                    if std::time::Instant::now() >= deadline {
                        return (shard, seq, Err(LogError::Unavailable));
                    }
                }
                Err(refused) => match self.moved_to(&refused, route, deadline).await {
                    Some(to) => append.delta.shard_id = to,
                    None => return (shard, seq, Err(refused)),
                },
            }
        }
    }

    /// What became of `id`, sent as the `next` version of a file, once this node is past
    /// where the log decided it.
    fn fate(
        &self,
        id: kiseki_common::ids::CompositionId,
        next: &NextVersion,
    ) -> Result<Fate, GatewayError> {
        if self.outcome(id.0).is_some() || self.has_row(id)? {
            return Ok(Fate::Judged);
        }
        let store = self.compositions.as_ref();
        let (now, from) = store
            .with_storage_locked(|s| Ok((s.file_lookup(next.file)?, s.get(next.from)?)))
            .map_err(|e: kiseki_composition::persistent::PersistentStoreError| {
                GatewayError::Upstream(format!("composition store: {e}"))
            })?;
        let Some(now) = now else {
            return Ok(Fate::Judged);
        };
        Ok(match from.and_then(|from| from.node.replaced_by) {
            Some(by) if by == id => Fate::Made,
            Some(_) => Fate::NotMade,
            _ if now.object.id == next.from => Fate::NotMade,
            _ if next.sends.all_judged_here(&store.all_bases()) => Fate::NotMade,
            None => Fate::Unknown,
        })
    }

    /// Where to send a write that a shard `refused`, because a split gave its
    /// key to another one (ADR-033 §3a). The shard kept nothing of it. The map
    /// follows once the new shard takes writes, so until then this can be the
    /// same shard again. `None`: the refusal stands.
    async fn moved_to(
        &self,
        refused: &kiseki_log::error::LogError,
        route: &Route,
        deadline: std::time::Instant,
    ) -> Option<kiseki_common::ids::ShardId> {
        use kiseki_log::error::LogError::KeyOutOfRange;
        if !matches!(refused, KeyOutOfRange(_)) || !self.has_shard_map() {
            return None;
        }
        self.pause_before_again(deadline).await.ok()?;
        self.shard_by(route).ok()
    }

    fn has_shard_map(&self) -> bool {
        self.shard_map
            .read()
            .lock_or_die("mem_gateway.unknown")
            .is_some()
    }

    fn shard_by(&self, route: &Route) -> Result<kiseki_common::ids::ShardId, GatewayError> {
        self.write_shard(route.tenant, route.namespace, route.home, &route.key)
    }

    /// The object went to another shard, and with it the change has to
    /// (ADR-033 §3a). This node may still have to learn of that shard.
    async fn pause_before_again(&self, deadline: std::time::Instant) -> Result<(), GatewayError> {
        if std::time::Instant::now() >= deadline {
            return Err(outcome_unknown());
        }
        tokio::time::sleep(POSIX_FLOOR_POLL_MAX).await;
        Ok(())
    }
}

/// What says which shard something goes to: see
/// [`InMemoryGateway::write_shard`].
struct Route {
    tenant: kiseki_common::ids::OrgId,
    namespace: NamespaceId,
    home: kiseki_common::ids::ShardId,
    key: [u8; 32],
}

/// What became of a version of a file: see [`InMemoryGateway::fate`].
enum Fate {
    /// There is an outcome or a row of it, or the file has ended.
    Judged,
    /// It was made, though its row is gone.
    Made,
    /// It is no version of the file.
    NotMade,
    /// A base came here, and what says it is gone (ADR-040 §D12).
    Unknown,
}

fn outcome_unknown() -> GatewayError {
    GatewayError::ServiceUnavailable("this node does not know the outcome".into())
}

/// What [`InMemoryGateway::find_file`] finds.
struct FoundFile {
    file: CompositionId,
    name: String,
    object: kiseki_composition::Composition,
    /// See [`crate::ops::FileNow::view`]. Only what a look at its rights found has one.
    view: Option<View>,
}

use crate::logged_change::{Became, ChangeSender, LoggedChange, SharedLog};

/// I-V1 (D5): the refusal for something found under a namespace no read
/// floor could confirm, because this node does not know the namespace.
fn unconfirmed_namespace(namespace_id: kiseki_common::ids::NamespaceId) -> GatewayError {
    tracing::warn!(
        namespace_id = %namespace_id.0,
        "gateway: namespace not registered on this node; its shards cannot be confirmed",
    );
    GatewayError::ServiceUnavailable("the namespace's shards cannot be confirmed".into())
}

/// The answer for a composition this node does not hold in the namespace
/// the request names.
fn composition_missing(composition_id: kiseki_common::ids::CompositionId) -> GatewayError {
    composition_error(
        &kiseki_composition::error::CompositionError::CompositionNotFound(composition_id),
    )
}

fn written_ms(row: &kiseki_composition::Composition) -> Option<u64> {
    (row.node.at_ms != 0).then_some(row.node.at_ms)
}

/// The name of an object, as `name_now` has it, if it `leads` to the object. It may
/// be renamed between the two looks, and has a name all the time.
async fn name_that_leads<F>(
    name_now: impl Fn() -> Result<Option<String>, GatewayError>,
    leads: impl Fn(String) -> F,
) -> Result<Option<String>, GatewayError>
where
    F: std::future::Future<Output = Result<bool, GatewayError>>,
{
    let mut named = name_now()?;
    while let Some(name) = named {
        if leads(name.clone()).await? {
            return Ok(Some(name));
        }
        named = name_now()?.filter(|new| *new != name);
    }
    Ok(None)
}

/// A failed lookup of a composition by id. Only the store saying that it
/// holds none is "not found"; a surface answers that as absence.
fn composition_error(e: &kiseki_composition::error::CompositionError) -> GatewayError {
    match e {
        kiseki_composition::error::CompositionError::CompositionNotFound(_) => {
            GatewayError::NotFound(e.to_string())
        }
        e => GatewayError::Upstream(e.to_string()),
    }
}

impl InMemoryGateway {
    /// The part of the object that `req` asks for. Whoever calls this has judged that they
    /// may read `comp`, and when it was so.
    #[allow(clippy::too_many_lines)]
    async fn content_of(
        &self,
        req: &ReadRequest,
        comp: kiseki_composition::Composition,
    ) -> Result<ReadResponse, GatewayError> {
        // Range-aware decrypt: only fetch + decrypt chunks that
        // intersect [start, end). Per-chunk plaintext is cached by
        // content-addressed chunk_id; cache hits skip the
        // envelope::open_envelope call (the dominant cost on
        // sequential reads).
        //
        // Pre-2026-05-07 the read path always reconstructed the
        // FULL plaintext (sum of all chunks) and then sliced. With
        // MAX_PLAINTEXT_PER_CHUNK = 64 MiB and a 256 MiB decrypt
        // cache, any composition larger than 4 chunks made every
        // range read thrash: 16 chunks × 12 misses/read × 64 MiB ≈
        // 786 GiB of AES-GCM for one 1 GiB sequential `dd`. The
        // window-only loop fixes that.
        //
        // I-L7: the attribute is opened only for a caller that returns it.
        let written_ms = written_ms(&comp);
        let content_type = match req.surface {
            crate::ops::ReadSurface::Object | crate::ops::ReadSurface::ServersOwn => {
                self.content_type(&comp).await?
            }
            _ => None,
        };
        let comp_size = usize::try_from(comp.size).unwrap_or(usize::MAX);

        // Resolve [start, end) against `comp.size` rather than against
        // an accumulating plaintext — this lets us short-circuit
        // beyond-EOF and zero-length reads without touching any
        // chunk.
        let start = usize::try_from(req.offset).unwrap_or(usize::MAX);
        if start >= comp_size {
            tracing::debug!(
                comp_size,
                "gateway read: offset beyond EOF — returning empty",
            );
            return Ok(ReadResponse {
                data: Vec::new(),
                eof: true,
                content_type,
                written_ms,
            });
        }
        let length = usize::try_from(req.length).unwrap_or(usize::MAX);
        let end = std::cmp::min(start.saturating_add(length), comp_size);
        let eof = end >= comp_size;

        if start == end {
            // Zero-length read inside the file. No chunks needed.
            return Ok(ReadResponse {
                data: Vec::new(),
                eof,
                content_type,
                written_ms,
            });
        }

        // Chunk window. Two layouts coexist:
        //
        // (a) Regular PUT — the write path splits payloads at
        //     `MAX_PLAINTEXT_PER_CHUNK` boundaries, so chunk `i`
        //     covers `[i * MAX_PLAINTEXT_PER_CHUNK,
        //     i * MAX_PLAINTEXT_PER_CHUNK + plaintext.len())` with
        //     `plaintext.len() == MAX_PLAINTEXT_PER_CHUNK` for every
        //     chunk except (possibly) the last. We can skip
        //     non-overlapping chunks by simple division.
        //
        // (b) Multipart-uploaded composition — parts are 1:1 with
        //     chunks but have arbitrary plaintext sizes
        //     (`comp.chunk_plaintext_lens` carries them). The
        //     division shortcut would map every multipart chunk to
        //     "chunk 0" for tiny objects and silently drop parts 2+;
        //     we walk every chunk and use the recorded lens to compute
        //     each chunk's offset.
        let n_chunks = comp.chunks.len();
        // chunks_to_read: ordered (i, chunk_id, chunk_start_in_file)
        // for every chunk that overlaps `[start, end)`. Built without
        // any I/O so the existing cache/fetch loop below stays the same.
        // 4th tuple element is the chunk's exact plaintext length. Since
        // this AEAD stores the tag separately, plaintext length ==
        // ciphertext length == the `original_len` the EC read path needs
        // to trim the reassembled stripe (GH #107). The composition is
        // Raft-replicated, so this is known on every reader node, not just
        // the fragment holders — correct at 100-node scale.
        let chunks_to_read: Vec<(usize, kiseki_common::ids::ChunkRef, usize, usize)> =
            if comp.chunk_plaintext_lens.is_empty() {
                // Regular grid.
                let first_chunk = start / MAX_PLAINTEXT_PER_CHUNK;
                let last_chunk = std::cmp::min(
                    (end - 1) / MAX_PLAINTEXT_PER_CHUNK,
                    n_chunks.saturating_sub(1),
                );
                comp.chunks
                    .iter()
                    .enumerate()
                    .skip(first_chunk)
                    .take(last_chunk.saturating_sub(first_chunk).saturating_add(1))
                    .map(|(i, c)| {
                        let chunk_start = i.saturating_mul(MAX_PLAINTEXT_PER_CHUNK);
                        // Every grid chunk is MAX_PLAINTEXT_PER_CHUNK
                        // except the last, which holds the remainder.
                        let chunk_plaintext_len = std::cmp::min(
                            MAX_PLAINTEXT_PER_CHUNK,
                            comp_size.saturating_sub(chunk_start),
                        );
                        (i, c.clone(), chunk_start, chunk_plaintext_len)
                    })
                    .collect()
            } else {
                // Explicit per-chunk lens (multipart). Walk every chunk,
                // accumulate offset, keep only those that overlap.
                let mut out = Vec::with_capacity(n_chunks);
                let mut chunk_start_in_file: usize = 0;
                for (i, chunk_id) in comp.chunks.iter().enumerate() {
                    let chunk_plaintext_len =
                        comp.chunk_plaintext_lens.get(i).copied().unwrap_or(0) as usize;
                    let chunk_end_in_file = chunk_start_in_file.saturating_add(chunk_plaintext_len);
                    if chunk_end_in_file > start && chunk_start_in_file < end {
                        out.push((
                            i,
                            chunk_id.clone(),
                            chunk_start_in_file,
                            chunk_plaintext_len,
                        ));
                    }
                    chunk_start_in_file = chunk_end_in_file;
                }
                out
            };

        let mut data = Vec::with_capacity(end - start);

        for (chunk_idx, chunk_ref, chunk_start_in_file, chunk_plaintext_len) in chunks_to_read {
            let chunk_id = &chunk_ref.chunk_id;
            // ADR-048 §"Read path" — per-chunk Hot/Cold branch. When
            // the composition's `chunk_locations[i]` says Cold, we
            // ignore the chunk fabric and reconstruct via the slab
            // store. Hot (or the empty/legacy sentinel) falls
            // through to the existing path.
            let chunk_location = comp.location_for(chunk_idx);

            // Cache lookup first — `get` returns `Arc<Zeroizing<Vec<u8>>>`,
            // so the work under the cache mutex is one refcount bump.
            // The slice memcpy into `data` happens AFTER the lock is
            // released (the `lock()` MutexGuard temporary is dropped
            // at the end of the `if let` head expression). This is
            // what unblocks concurrent readers — pre-2026-05-09 the
            // cache returned `Vec<u8>` and the 64 MiB clone happened
            // under the lock, serializing every reader. See the
            // probe in tests/get_concurrency_scaling.rs.
            if let Some(cached) = self.decrypt_cache.lock().get(chunk_id) {
                copy_chunk_range_into(&mut data, &cached[..], chunk_start_in_file, start, end);
                continue;
            }

            // Cache miss — read from inline store first (ADR-030),
            // then block device.
            let chunk_fetch_started = std::time::Instant::now();
            // ADR-048 cold-path branch: when the chunk lives in a
            // slab, fetch the slab + extract the chunk's envelope
            // bytes + open as usual. Same `Envelope` shape the hot
            // path produces; the compactor packed the full
            // serialised envelope into the slab specifically so the
            // read path can re-use `envelope::open_envelope` here.
            let cold_envelope: Option<envelope::Envelope> =
                if let kiseki_common::ChunkRefLocation::Cold {
                    slab_id,
                    offset_in_slab,
                    length,
                    ..
                } = chunk_location
                {
                    let slab_handle = self
                        .slab_store
                        .read()
                        .lock_or_die("mem_gateway.slab_store_read")
                        .clone();
                    if let Some(store) = slab_handle {
                        let slab_opt = tokio::task::spawn_blocking(move || store.get_slab(slab_id))
                            .await
                            .ok()
                            .and_then(Result::ok);
                        if let Some(slab) = slab_opt {
                            let offset_usize =
                                usize::try_from(offset_in_slab).unwrap_or(usize::MAX);
                            let end = offset_usize.saturating_add(length as usize);
                            if end <= slab.data.len() {
                                // GH #196: postcard (matches the encode site)
                                postcard::from_bytes::<envelope::Envelope>(
                                    &slab.data[offset_usize..end],
                                )
                                .ok()
                            } else {
                                tracing::warn!(
                                    ?chunk_id,
                                    slab_id = %slab_id.0,
                                    offset_in_slab,
                                    length,
                                    slab_len = slab.data.len(),
                                    "gateway read: slab extract out of range",
                                );
                                None
                            }
                        } else {
                            tracing::warn!(
                                ?chunk_id,
                                slab_id = %slab_id.0,
                                "gateway read: slab fetch failed",
                            );
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
            let inline_hit = if cold_envelope.is_some() {
                None
            } else if let Some(ref store) = self.small_store {
                store
                    .get(&kiseki_common::inline_store::InlineKey::Object(chunk_id.0))
                    .ok()
                    .flatten()
                    .and_then(|d| postcard::from_bytes::<envelope::Envelope>(&d).ok())
            } else {
                None
            };

            let env = if let Some(env) = cold_envelope {
                env
            } else if let Some(env) = inline_hit {
                env
            } else {
                // Fall back to chunk store (block device). Pass the exact
                // chunk length so the EC read path trims the reassembled
                // stripe precisely instead of stripping trailing zeros
                // (GH #107 — corrupts ciphertext ending in 0x00).
                let packed = kiseki_crypto::object_key::packed_len(&chunk_ref.wrapped_secret);
                let original_len = packed.map_or(u64::try_from(chunk_plaintext_len).ok(), |len| {
                    Some(u64::from(len))
                });
                match self.chunks.read_chunk(chunk_id, original_len).await {
                    Ok(env) => env,
                    Err(e) => {
                        let shard = self.shard_of(&comp)?;
                        let sent = self
                            .inline_from_member(
                                shard,
                                chunk_id,
                                chunk_plaintext_len <= SMALL_AT_MOST,
                            )
                            .await;
                        sent.ok_or_else(|| {
                            tracing::warn!(?chunk_id, error = %e, "gateway read: chunks.read_chunk failed");
                            GatewayError::Upstream(e.to_string())
                        })?
                    }
                }
            };
            self.observe_get_phase("chunk_fetch", chunk_fetch_started.elapsed());

            let decrypt_started = std::time::Instant::now();
            let (decrypted, key_not_after) = self
                .open_chunk(req.who.tenant(), &chunk_ref, &env)
                .await
                .inspect_err(|e| {
                    tracing::warn!(?chunk_id, error = %e, "gateway read: open_chunk failed");
                })?;
            let decrypted =
                packed::piece_of(req.who.tenant(), &chunk_ref, decrypted, chunk_plaintext_len)
                    .await?;
            self.observe_get_phase("decrypt", decrypt_started.elapsed());

            // Borrow first (slice into output), then move into cache.
            // Same "borrow then move" pattern as the pre-fix path —
            // no extra clone on the miss path.
            copy_chunk_range_into(&mut data, &decrypted, chunk_start_in_file, start, end);

            // Bounded eviction ensures cache stays under MAX_CACHE_BYTES.
            self.decrypt_cache
                .lock()
                .insert(*chunk_id, decrypted, key_not_after);
        }

        self.requests_total.fetch_add(1, Ordering::Relaxed);
        let returned: u64 = (end - start) as u64;
        self.bytes_read.fetch_add(returned, Ordering::Relaxed);
        if let Some(c) = self
            .chunk_read_bytes_metric
            .read()
            .lock_or_die("mem_gateway.chunk_read_bytes_metric")
            .as_ref()
        {
            c.inc_by(returned);
        }

        Ok(ReadResponse {
            data,
            eof,
            content_type,
            written_ms,
        })
    }
}

#[async_trait::async_trait]
impl GatewayOps for InMemoryGateway {
    async fn identity(
        &self,
        tenant: kiseki_common::ids::OrgId,
        token: &str,
    ) -> Result<Identity, GatewayError> {
        self.who_shows(tenant, token).await
    }

    async fn posix_read_floor(
        &self,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<(), GatewayError> {
        // NFS checks this floor once, before a request changes anything,
        // and the calls it makes after that meet the object floor. Meeting
        // that here as well puts its refusal before the change. The other
        // POSIX surfaces have one call per request and do not need it.
        self.await_object_read_floor(namespace_id).await?;
        if !self.await_posix_read_floor(namespace_id).await? {
            return Err(unconfirmed_namespace(namespace_id));
        }
        self.names_readable(namespace_id).await
    }

    async fn posix_namespace(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<(), GatewayError> {
        self.own_namespace(who, namespace_id, true).await
    }

    async fn object_namespace(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<(), GatewayError> {
        self.own_namespace(who, namespace_id, false).await
    }

    async fn presented_read_floor(
        &self,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<(), GatewayError> {
        // `false`, a namespace confirmed absent, is met: no write was
        // acknowledged in it.
        self.await_floor_of_now(namespace_id).await.map(|_| ())
    }

    fn perspective_now(&self) -> Option<kiseki_log::intent::PerspectiveSeq> {
        Some(self.next_perspective_seq())
    }

    fn observe_perspective(
        &self,
        seq: kiseki_log::intent::PerspectiveSeq,
    ) -> Result<(), GatewayError> {
        let now_ms = self.ingress_ms();
        if is_too_far_ahead(seq.0.physical_ms, now_ms, MAX_PRESENTED_AHEAD_MS) {
            return Err(GatewayError::ServiceUnavailable(
                "the presented perspective sequence is too far ahead of this node's clock".into(),
            ));
        }
        let mut clock = self
            .perspective_clock
            .lock()
            .lock_or_die("mem_gateway.perspective_clock");
        clock.observe(seq);
        Ok(())
    }

    async fn names_readable(
        &self,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<(), GatewayError> {
        // An unknown namespace has no names.
        match self.compositions.namespace(namespace_id) {
            Some(ns) => self.tenant_name_key(ns.tenant_id).await.map(|_| ()),
            None => Ok(()),
        }
    }

    async fn cache_owner(
        &self,
        who: &Requester,
        certificate: &str,
    ) -> Result<[u8; 16], GatewayError> {
        let unknown = || GatewayError::ServiceUnavailable("no key source answers".into());
        let keys = self.tenant_keys.as_ref().ok_or_else(unknown)?;
        let keys = keys.tenant(who.tenant()).await.map_err(tenant_key_error)?;
        // An admin may see what the same identity without the office may not.
        let whose = who.identity().map_or(Err(certificate), |who| {
            Ok((who.issuer.as_str(), who.subject.as_str()))
        });
        let whose = postcard::to_allocvec(&(who.is_tenant_admin(), whose));
        let whose = whose.map_err(|e| GatewayError::Upstream(e.to_string()))?;
        keys.cache_owner(who.tenant(), &whose)
            .map_err(|_| unknown())
    }

    async fn tenant_key_state(
        &self,
        who: &Requester,
    ) -> Result<crate::ops::TenantKeyState, GatewayError> {
        use kiseki_composition::sealing::DeltaCodecError;
        let tenant_id = who.tenant();
        let unknown = || GatewayError::ServiceUnavailable("no key source answers".into());
        let keys = self.tenant_keys.as_ref().ok_or_else(unknown)?;
        match keys.key_age(tenant_id).await {
            Ok(age) => Ok(crate::ops::TenantKeyState::Healthy { age }),
            Err(DeltaCodecError::TenantShredded) => Ok(crate::ops::TenantKeyState::Destroyed),
            Err(_) => Err(unknown()),
        }
    }

    /// Run all registered fsync hooks. Each drives a real `fsync(2)`
    /// on its backing store (composition fjall, chunk-store block
    /// device). FUSE / NFS callers invoke this from their
    /// `fsync(2)` handlers when group-commit is enabled — without
    /// it the eventual-durability optimization would silently
    /// weaken POSIX `fsync(2)` semantics.
    async fn fsync_pending(&self) -> Result<(), GatewayError> {
        let hooks: Vec<_> = self
            .fsync_hooks
            .read()
            .lock_or_die("mem_gateway.fsync_hooks")
            .clone();
        for hook in hooks {
            // Run on a blocking worker — fsync may block for
            // milliseconds, and we don't want to stall the tokio
            // executor on an OS-level call.
            tokio::task::spawn_blocking(move || hook())
                .await
                .map_err(|e| GatewayError::Upstream(format!("fsync hook join: {e}")))??;
        }
        Ok(())
    }

    // The read path is a single sequence (composition lookup with bounded
    // retry → per-chunk decrypt with cache → offset/length slice + view
    // staleness check) that doesn't decompose cleanly. Splitting would
    // obscure the read-path data flow more than it would help.
    #[allow(clippy::too_many_lines)]
    // tracing::instrument removed from hot path (B3 — 2026-05-05 spike).
    // Outer-fn span machinery cost ~3-5 % per call; drop it here and
    // rely on the request_duration / phase-duration histograms for
    // observability. Internal `tracing::debug!` calls remain.
    async fn read(&self, req: ReadRequest) -> Result<ReadResponse, GatewayError> {
        // (B9: dropped "entry" debug — phase histograms cover this.)
        // I-V3: a POSIX read first waits for the shard leader's barrier.
        // I-CS2: an object read first meets its staleness bound.
        let one_budget = |confirmed| ReadFloor {
            confirmed,
            until: std::time::Instant::now() + gateway_read_retry_budget(),
        };
        let floor = match req.surface {
            crate::ops::ReadSurface::Posix => {
                one_budget(self.await_posix_read_floor(req.namespace_id).await?)
            }
            crate::ops::ReadSurface::Object => {
                // I-K9: the keys first, as in `named_floor`. What the read
                // opens below finds them in the cache.
                self.name_key(req.who.tenant(), req.namespace_id).await?;
                self.await_object_read_floor(req.namespace_id).await?
            }
            // The caller met `posix_read_floor`, which refuses a namespace
            // it could not confirm.
            crate::ops::ReadSurface::PosixFloorMet | crate::ops::ReadSurface::ServersOwn => {
                one_budget(true)
            }
        };
        let ReadFloor {
            confirmed,
            until: deadline,
        } = floor;
        let composition_lookup_started = std::time::Instant::now();
        if self.compositions.awaits_delete(req.composition_id) {
            self.await_incorporated(&[req.composition_id], deadline)
                .await?;
            // Gone: nothing to wait for below.
            let row = self.compositions.get(req.composition_id);
            row.map_err(|e| composition_error(&e))?;
        }
        // Phase 16f / ADR-040 §D7: on a follower, the hydrator may not
        // have applied the create-delta yet for a composition the
        // client just PUT on the leader. Retry briefly so a tight
        // PUT-then-GET pattern doesn't 404 spuriously.
        //
        // Budget is configurable via `KISEKI_GATEWAY_READ_RETRY_BUDGET_MS`
        // (default 1000). Operators on slow disks or under load can
        // tune up; the default fits well-provisioned NVMe.
        //
        // ADR-040 §D6.3 + I-2: if the persistent hydrator is in halt
        // mode (compaction outran it), missing-composition lookups
        // map to `ServiceUnavailable` so the S3 gateway returns 503
        // and load balancers route around. Existing-composition
        // lookups (cache or fjall hit) still serve normally.
        #[allow(clippy::items_after_statements)]
        const COMP_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);
        // Parse env once via OnceLock — `std::env::var` takes a
        // process-global RwLock under the hood (futex-contended on
        // Linux). Reading it on every gateway.read() was 9.78% of
        // CPU at 64 KiB GET on the perf flame.
        let comp_retry_budget = gateway_read_retry_budget();
        // Loop, cloning the composition out before releasing the lock,
        // so the parking_lot guard is never held across the
        // tokio::time::sleep().await. Composition is `Clone` (cheap —
        // chunks: Vec<ChunkId>, version, sizes, plus optional content
        // type), so the per-retry clone is fine.
        let comp = loop {
            // Inner block scopes the guard so it drops before the
            // possible `.await` in the retry path.
            let outcome: Result<kiseki_composition::composition::Composition, GatewayError> = {
                let guard = self.compositions.as_ref();
                let row = guard.get(req.composition_id);
                // I-T1: another tenant's is waited for like one that is not
                // there. The time an answer takes would tell them apart.
                let of_the_tenant = row
                    .as_ref()
                    .ok()
                    .filter(|c| same_tenant(c.tenant_id, req.who.tenant()));
                if let Some(c) = of_the_tenant {
                    if let Some(ref m) = self.retry_metrics {
                        m.read_retry_total.inc();
                    }
                    Ok(c.clone())
                } else if guard.with_storage_locked(|s| s.halted_any().unwrap_or(false)) {
                    // Halt-mode short-circuit: on lookup-miss, if any
                    // shard's hydrator is halted, surface 503 so the
                    // client retries elsewhere. The composition record
                    // doesn't carry `shard_id` (it's keyed by UUIDv4,
                    // not by a routable key), so we can't cheaply ask
                    // "is THIS composition's shard halted" — we'd need
                    // a data-model change. The trade-off after I-CP5
                    // tightened the trip predicate (positive compaction
                    // evidence only) is acceptable: real halts are
                    // rare, lookup-misses are rare on healthy clusters,
                    // and a false 503 just causes the client to retry
                    // against another node. See `halted_any()` doc.
                    tracing::warn!(
                        "gateway read: composition hydrator halted — returning ServiceUnavailable"
                    );
                    Err(GatewayError::ServiceUnavailable(format!(
                        "composition hydrator halted; retry against another node (composition_id={})",
                        req.composition_id.0
                    )))
                } else if std::time::Instant::now() >= deadline {
                    if let Some(ref m) = self.retry_metrics {
                        m.read_retry_exhausted_total.inc();
                    }
                    tracing::warn!(
                        budget_ms = u64::try_from(comp_retry_budget.as_millis())
                            .unwrap_or(u64::MAX),
                        "gateway read: composition not found within retry budget — surfacing inner error",
                    );
                    Err(match row {
                        Ok(_) => GatewayError::AuthenticationFailed("tenant mismatch".into()),
                        Err(e) => composition_error(&e),
                    })
                } else {
                    // Need to retry — drop guard, sleep, loop.
                    Err(GatewayError::Upstream("retry".into()))
                }
                // guard drops at end of block
            };
            match outcome {
                Ok(c) => break c,
                Err(GatewayError::Upstream(ref s)) if s == "retry" => {
                    // The wait wakes this node's hydrators.
                    let next = std::time::Instant::now() + COMP_RETRY_INTERVAL;
                    self.compositions
                        .hydration()
                        .wait_until(next, || {
                            let row = self.compositions.get(req.composition_id);
                            row.is_ok_and(|c| same_tenant(c.tenant_id, req.who.tenant()))
                        })
                        .await;
                }
                Err(e) => return Err(e),
            }
        };
        self.observe_get_phase("composition_lookup", composition_lookup_started.elapsed());

        // I-V1, I-V3, I-CS2: the read floor confirmed the shards of the
        // namespace the request names. An object of another namespace was
        // not covered by it, and is not in the one named: answer as missing.
        if comp.namespace_id != req.namespace_id {
            tracing::warn!(
                requested_namespace = %req.namespace_id.0,
                "gateway read: composition is not in the requested namespace",
            );
            return Err(composition_missing(req.composition_id));
        }
        if !comp.node.is_file() {
            return Err(composition_missing(req.composition_id));
        }
        if !confirmed {
            return Err(unconfirmed_namespace(req.namespace_id));
        }
        // I-Acc2: what an object's id leads to never changes, so this judges the
        // content that is fetched below.
        if req.surface != crate::ops::ReadSurface::ServersOwn {
            let (who, ns) = (&req.who, comp.namespace_id);
            self.may(who, ns, comp.id, Wants::Read, deadline).await?;
        }

        // Check view staleness and ReadYourWrites consistency (I-K9, I-V3).
        if let Some(ref vs) = self.view_store {
            let view_store = vs.read();
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));

            for view_id in view_store.view_ids() {
                if let Ok(view) = view_store.get_view(view_id) {
                    // BoundedStaleness: check lag.
                    if view.check_staleness(now_ms).is_err() {
                        let lag_ms = now_ms.saturating_sub(view.last_advanced_ms);
                        tracing::warn!(
                            view_id = %view_id.0,
                            lag_ms,
                            "gateway read: view BoundedStaleness exceeded",
                        );
                        return Err(GatewayError::StaleView { lag_ms });
                    }
                    // ReadYourWrites is not checked here: the shipped POSIX
                    // read-your-writes rule is I-V3's read floor
                    // (`await_posix_read_floor`), measured on the store the
                    // read is served from, not on a kiseki-view watermark.
                }
            }
        }

        self.content_of(&req, comp).await
    }

    // tracing::instrument removed from hot path (B3). Same rationale
    // as `read` above — phase histograms cover the observability
    // surface; the per-call span was a measurable per-op cost on the
    // 2026-05-05 in-process flamegraph.
    async fn write(&self, req: WriteRequest) -> Result<WriteResponse, GatewayError> {
        // Default: legacy semantics. `LogError::ForwardToLeader` (if
        // it slipped through any path) is post-translated below to
        // `GatewayError::Upstream(...)` so existing S3 / NFS / FUSE
        // callers see no behavior change from the ADR-042 §4 work.
        match self.write_impl(req, /* with_forwarding = */ false).await {
            Err(GatewayError::ForwardToLeader {
                shard_id,
                leader_node_id,
            }) => Err(GatewayError::Upstream(format!(
                "delta emission failed: forward to leader: shard={shard_id:?} leader_node_id={leader_node_id:?}",
            ))),
            other => other,
        }
    }

    /// ADR-042 §4 override — surfaces `GatewayError::ForwardToLeader`
    /// with the leader's node id, if there is no append forwarder.
    async fn write_with_forwarding(
        &self,
        req: WriteRequest,
    ) -> Result<WriteResponse, GatewayError> {
        self.write_impl(req, /* with_forwarding = */ true).await
    }

    #[tracing::instrument(
        skip(self, who),
        fields(tenant_id = %who.tenant().0, namespace_id = %namespace_id.0),
    )]
    async fn list(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<Vec<(kiseki_common::ids::CompositionId, u64)>, GatewayError> {
        let tenant_id = who.tenant();
        if let Some(shown) = self.names_for(who, namespace_id, "").await? {
            let files = shown.into_iter().map(|(_, there)| there.object);
            let files = files.filter(|object| object.node.is_file());
            return Ok(files.map(|object| (object.id, object.size)).collect());
        }
        // I-CS2: as `list_named`, a listing meets the object read floor.
        let ReadFloor { confirmed, until } = self.await_object_read_floor(namespace_id).await?;
        // Filter by tenant_id to prevent cross-tenant composition ID leak.
        let compositions = self.compositions.as_ref();
        self.await_incorporated(&compositions.pending_in(namespace_id), until)
            .await?;
        let entries: Vec<(kiseki_common::ids::CompositionId, u64)> = compositions
            .list_by_namespace(namespace_id)
            .map_err(|e| {
                tracing::warn!(error = %e, "gateway list: list_by_namespace failed");
                GatewayError::Upstream(e.to_string())
            })?
            .into_iter()
            .filter(|c| same_tenant(c.tenant_id, tenant_id) && c.node.is_file())
            .map(|c| (c.id, c.size))
            .collect();
        if !entries.is_empty() && !confirmed {
            return Err(unconfirmed_namespace(namespace_id));
        }
        tracing::debug!(returned = entries.len(), "gateway list: success");
        Ok(entries)
    }

    async fn attributes(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        composition_id: kiseki_common::ids::CompositionId,
    ) -> Result<ObjectAttributes, GatewayError> {
        let row = self.row_for(who, namespace_id, composition_id).await?;
        let row = row.ok_or_else(|| composition_missing(composition_id))?;
        Ok(ObjectAttributes {
            size: row.size,
            content_type: self.content_type(&row).await?,
            written_ms: written_ms(&row),
        })
    }

    async fn create_node(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        name: &str,
        node: NodeCreate,
    ) -> Result<kiseki_common::ids::CompositionId, GatewayError> {
        crate::ops::path_fits(name)?;
        let tenant_id = who.tenant();
        self.writable(namespace_id)?;
        // As a rename: a write acknowledged before this must be in the log
        // before it, or that write takes the name from it.
        self.await_delete_floor(namespace_id).await?;
        let unknown = || {
            GatewayError::NamespaceNotFound(
                kiseki_composition::CompositionError::NamespaceNotFound(namespace_id).to_string(),
            )
        };
        let ns = self
            .compositions
            .namespace(namespace_id)
            .ok_or_else(unknown)?;
        let key = self.name_key(tenant_id, namespace_id).await?;
        let key = key.ok_or_else(unknown)?;
        let rights = self.rights_to_make(who, namespace_id, name, &node).await?;
        let id = kiseki_common::ids::CompositionId(uuid::Uuid::new_v4());
        let Some(log) = self.compositions.log() else {
            self.compositions
                .create_node(id, namespace_id, name, node, key.as_ref())
                .map_err(|e| name_error(&e))?;
            return Ok(id);
        };
        let route = Route {
            tenant: tenant_id,
            namespace: namespace_id,
            home: ns.shard_id,
            key: key.token(namespace_id, name).0,
        };
        let payload =
            kiseki_composition::encode_node_create_payload(id, namespace_id, name, &node, &rights);
        let payload = payload.map_err(|e| name_error(&e))?;
        let append = kiseki_composition::log_bridge::build_chunk_and_delta_request(
            self.shard_by(&route)?,
            tenant_id,
            kiseki_log::delta::OperationType::Create,
            route.key,
            Vec::new(),
            payload,
            Vec::new(),
        );
        let (shard, logged) = self.append_by_key(&log, append, &route).await;
        let seq = logged.map_err(|e| append_error("create delta emit", &e))?;
        // The log has it. Whether it got the name is known once this node has
        // applied it: every node decides alike.
        let deadline = std::time::Instant::now() + OUTCOME_WAIT;
        self.await_applied(shard, deadline, "I-V2: create", || async { Ok(seq) })
            .await?;
        if self.outcome(id.0) == Some(true) || self.has_row(id)? {
            crate::recording::saw(namespace_id, Some(id));
            crate::recording::took_effect();
            return Ok(id);
        }
        Err(self.name_refused(tenant_id, namespace_id, name).await?)
    }

    #[tracing::instrument(skip(self, who, name), fields(tenant_id = %who.tenant().0, namespace_id = %namespace_id.0))]
    async fn start_multipart(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        name: &str,
    ) -> Result<Upload, GatewayError> {
        let upload = self
            .start_multipart_internal(who, namespace_id, name)
            .await?;
        tracing::debug!(upload_id = %upload.id, "gateway start_multipart: success");
        Ok(upload)
    }

    #[tracing::instrument(skip(self, upload, data), fields(upload_id = %upload.id, part_number, bytes = data.len()))]
    async fn upload_part(
        &self,
        upload: &Upload,
        part_number: u32,
        data: &[u8],
    ) -> Result<String, GatewayError> {
        let chunk_id = self
            .upload_part_internal(upload, part_number, data)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "gateway upload_part: upload_part_internal failed");
                e
            })?;
        let mut hex = String::with_capacity(64);
        for b in &chunk_id.0 {
            use std::fmt::Write;
            let _ = write!(hex, "{b:02x}");
        }
        tracing::debug!(?chunk_id, "gateway upload_part: success");
        Ok(hex)
    }

    // `name` is skipped: no object name in a span (I-L7).
    #[tracing::instrument(skip(self, upload, name, parts), fields(upload_id = %upload.id, has_name = name.is_some()))]
    async fn complete_parts(
        &self,
        upload: &Upload,
        name: Option<&str>,
        parts: Option<&[ListedPart]>,
    ) -> Result<kiseki_common::ids::CompositionId, GatewayError> {
        let comp_id = self
            .complete_parts_internal(upload, name, parts)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "gateway complete_multipart: failed");
                e
            })?;
        tracing::debug!(comp_id = %comp_id.0, "gateway complete_multipart: success");
        crate::recording::saw(upload.namespace_id, Some(comp_id));
        Ok(comp_id)
    }

    #[tracing::instrument(skip(self, upload), fields(upload_id = %upload.id))]
    async fn abort_multipart(&self, upload: &Upload) -> Result<(), GatewayError> {
        self.abort_multipart_internal(upload).await.map_err(|e| {
            tracing::warn!(error = %e, "gateway abort_multipart: failed");
            e
        })?;
        tracing::debug!("gateway abort_multipart: success");
        Ok(())
    }

    // I-L7: not its name.
    #[tracing::instrument(
        skip(self, who, name),
        fields(tenant_id = %who.tenant().0, namespace_id = %namespace_id.0),
    )]
    async fn make_namespace(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        name: &str,
    ) -> Result<(), GatewayError> {
        self.make(who, namespace_id, name).await
    }

    async fn see_namespace(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<(), GatewayError> {
        self.posix_namespace(who, namespace_id).await?;
        self.seen(who, namespace_id).await
    }

    async fn namespace_names(&self, who: &Requester) -> Result<Vec<String>, GatewayError> {
        self.names_of_namespaces(who).await
    }

    async fn remove_namespace(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<(), GatewayError> {
        self.see_namespace(who, namespace_id).await?;
        self.remove(who, namespace_id).await
    }

    async fn namespace_policy(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<Option<kiseki_common::rights::Policy>, GatewayError> {
        self.posix_namespace(who, namespace_id).await?;
        self.policy_of(who, namespace_id).await
    }

    async fn change_namespace_policy(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        policy: rights::AskedPolicy<'_>,
    ) -> Result<String, GatewayError> {
        self.posix_namespace(who, namespace_id).await?;
        self.change_policy(who, namespace_id, policy).await
    }

    // tracing::instrument removed from delete (B3 — same rationale).
    async fn delete(
        &self,
        who: &Requester,
        requested_ns: kiseki_common::ids::NamespaceId,
        composition_id: kiseki_common::ids::CompositionId,
    ) -> Result<(), GatewayError> {
        let tenant_id = who.tenant();
        self.writable(requested_ns)?;
        let ReadFloor { confirmed, until } = self.await_delete_floor(requested_ns).await?;
        self.await_incorporated(&[composition_id], most_of(until))
            .await?;
        let row = self.compositions.get(composition_id);
        if row.is_ok_and(|r| !r.node.is_file()) {
            return Err(composition_missing(composition_id));
        }
        self.may_change_object(who, requested_ns, composition_id, judge::Wants::Remove)
            .await?;
        self.delete_confirmed(tenant_id, requested_ns, composition_id, confirmed)
            .await
    }

    // I-L7: no object name in a span; spans reach the node's logs.
    async fn current_name(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        composition_id: kiseki_common::ids::CompositionId,
        surface: crate::ops::ReadSurface,
    ) -> Result<Option<String>, GatewayError> {
        let tenant_id = who.tenant();
        if surface == crate::ops::ReadSurface::Posix {
            self.posix_read_floor(namespace_id).await?;
        } else if !self.await_object_read_floor(namespace_id).await?.confirmed {
            return Err(unconfirmed_namespace(namespace_id));
        }
        let known = self.compositions.namespace(namespace_id);
        if known.is_some_and(|ns| same_tenant(ns.tenant_id, tenant_id)) {
            crate::recording::saw(namespace_id, None);
        }
        // Before the name is opened, which fails for another tenant's.
        match self.compositions.get(composition_id) {
            Ok(object) if object.namespace_id == namespace_id => {}
            Ok(_) | Err(kiseki_composition::CompositionError::CompositionNotFound(_)) => {
                return Ok(None)
            }
            Err(e) => return Err(composition_error(&e)),
        }
        let Some(key) = self.name_key(tenant_id, namespace_id).await? else {
            return Ok(None);
        };
        let name_now = || {
            let named = self.compositions.name_for(composition_id, key.as_ref());
            let named = named.map_err(|e| name_error(&e))?;
            let here = named.filter(|(ns, _)| *ns == namespace_id);
            Ok(here.map(|(_, name)| name))
        };
        // As every reader finds it: a write that is acknowledged and not applied
        // yet may have taken the name.
        let leads_to_it = |name: String| async move {
            let now = self.named_row(tenant_id, namespace_id, &name).await?;
            Ok(now.map(|(id, _)| id) == Some(composition_id))
        };
        name_that_leads(name_now, leads_to_it).await
    }

    #[tracing::instrument(skip(self, who, name), fields(tenant_id = %who.tenant().0, namespace_id = %namespace_id.0))]
    async fn lookup_object_by_name(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        name: &str,
    ) -> Result<Option<kiseki_common::ids::CompositionId>, GatewayError> {
        let tenant_id = who.tenant();
        // I-K9: the key first, as in `named_floor`. Counted from here, the time is up
        // before the floor below no longer holds ([`ReadFloor::until`]).
        self.name_key(tenant_id, namespace_id).await?;
        let until = std::time::Instant::now() + gateway_read_retry_budget() * 2;
        let named = self.named_row(tenant_id, namespace_id, name).await?;
        self.object_named(who, namespace_id, name, named, until)
            .await
    }

    async fn delete_by_name(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        name: &str,
    ) -> Result<bool, GatewayError> {
        let tenant_id = who.tenant();
        // The floor comes first: the name may be bound to a newer object
        // that this node has not applied yet.
        let confirmed = self.await_delete_floor(namespace_id).await?.confirmed;
        // Not the lookup of a reader: who may only delete it is not told of it.
        let which = FileRef::Name(name);
        let named = match self
            .may_change(who, namespace_id, which, judge::Wants::Remove)
            .await
        {
            // What was judged is what is deleted.
            Ok(Some(allowed)) => {
                let there = allowed.look.there;
                there.map(|there| (there.object.id, there.object.node.is_file()))
            }
            Ok(None) => self.named_row(tenant_id, namespace_id, name).await?,
            Err(GatewayError::NotFound(_)) => None,
            Err(e) => return Err(e),
        };
        let Some((comp_id, _)) = named.filter(|(_, file)| *file) else {
            tracing::debug!("gateway delete_by_name: name not bound");
            return Ok(false);
        };
        self.delete_confirmed(tenant_id, namespace_id, comp_id, confirmed)
            .await?;
        Ok(true)
    }

    async fn file_now(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        which: FileRef<'_>,
        surface: ReadSurface,
        tells: Tells,
    ) -> Result<Option<FileNow>, GatewayError> {
        let tenant_id = who.tenant();
        if surface == ReadSurface::Posix {
            self.posix_read_floor(namespace_id).await?;
        }
        let (confirmed, key, until) = self.named_floor(tenant_id, namespace_id).await?;
        let Some(key) = key else {
            return Ok(None);
        };
        let find = || self.find_file(namespace_id, which, key.as_ref());
        let mut found = find()?;
        let name = match which {
            FileRef::Name(name) => Some(name),
            FileRef::Id(_) => found.as_ref().map(|f| f.name.as_str()),
        };
        // As every reader finds it: a write or a delete that this node has
        // acknowledged and not applied yet changes what is there.
        if let Some(name) = name {
            let comps = self.compositions.as_ref();
            let writes = comps.pending_named(namespace_id, name, key.as_ref());
            if !writes.is_empty() {
                self.await_incorporated(&writes, most_of(until)).await?;
                found = find()?;
            }
            let object = found.as_ref().map(|f| f.object.id);
            if let Some(object) = object.filter(|id| comps.awaits_delete(*id)) {
                self.await_incorporated(&[object], most_of(until)).await?;
                found = find()?;
            }
        }
        let theirs = |f: &FoundFile| same_tenant(f.object.tenant_id, tenant_id);
        let mut found = found.filter(theirs);
        if !confirmed {
            return match found {
                None => Ok(None),
                Some(_) => Err(unconfirmed_namespace(namespace_id)),
            };
        }
        let wants = match tells {
            Tells::Nothing | Tells::Changed => None,
            Tells::Attributes => Some(judge::Wants::Attributes),
            Tells::Content => Some(judge::Wants::Read),
            Tells::May(wants) => Some(wants),
        };
        if let Some(wants) = wants {
            // Also if nothing is there: a directory that lets nobody through does
            // not say so.
            let told = self.told(who, namespace_id, which, found, wants, until);
            found = told.await?.filter(theirs);
        } else if let Some(found) = found.as_mut().filter(|_| tells == Tells::Changed) {
            // The change is made: that this node cannot tell now does not undo it.
            let view = self.view_now(who, namespace_id, FileRef::Id(found.file), until);
            found.view = view.await.ok().flatten();
        }
        let Some(FoundFile {
            file,
            name,
            object,
            view,
        }) = found
        else {
            return Ok(None);
        };
        let kind = match object.node.kind {
            NodeKind::File => NodeKind::File,
            NodeKind::Directory => NodeKind::Directory,
            NodeKind::Symlink(target) => {
                let target = key.open_attribute(object.id, &target);
                NodeKind::Symlink(target.map_err(tenant_key_error)?)
            }
        };
        Ok(Some(FileNow {
            file,
            name,
            object: object.id,
            kind,
            size: object.size,
            verifier: object.node.verifier,
            at_ms: object.node.at_ms,
            rights: object.node.rights.as_ref().map(SealedRights::set_by),
            view,
        }))
    }

    async fn file_list(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        which: FileRef<'_>,
    ) -> Result<Option<crate::ops::FileList>, GatewayError> {
        self.list_of_file(who, namespace_id, which).await
    }

    // I-L7, I-Acc8: no name and nobody in a span.
    #[tracing::instrument(skip(self, who, which, new, request), fields(tenant_id = %who.tenant().0, namespace_id = %namespace_id.0))]
    async fn change_file_rights(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        which: FileRef<'_>,
        new: crate::ops::NewRights,
        request: Option<[u8; 8]>,
    ) -> Result<crate::ops::RightsChange, GatewayError> {
        self.set_file_rights(who, namespace_id, which, new, request)
            .await
    }

    // I-L7: no object name in a span; spans reach the node's logs.
    #[tracing::instrument(skip(self, who, change), fields(tenant_id = %who.tenant().0, file = %change.file.0))]
    async fn change_name(
        &self,
        who: &Requester,
        change: NamedChange,
        sends: &Sends,
    ) -> Result<(), GatewayError> {
        crate::ops::path_fits(change.to.as_deref().unwrap_or_default())?;
        let tenant_id = who.tenant();
        let ns = change.namespace_id;
        self.writable(ns)?;
        if !sends.proofs().is_empty() {
            self.log_with_leases()?;
        }
        // As a delete: a write acknowledged before this must be in the log
        // before it, or that write takes the new name back.
        let confirmed = self.await_delete_floor(ns).await?.confirmed;
        let Some(key) = self.name_key(tenant_id, ns).await? else {
            return Err(GatewayError::AuthenticationFailed("tenant mismatch".into()));
        };
        // What became of a send that a request before this one had no answer to.
        let mut unsure = sends.begun();
        // `None`: an earlier send was made.
        let find = |unsure: bool| {
            if self.outcome(change.id) == Some(true) {
                return Ok(None);
            }
            let found = self.find_file(ns, FileRef::Id(change.file), key.as_ref())?;
            let found = found.filter(|f| f.name == change.name);
            match found {
                Some(found) => {
                    (self.owned_object(tenant_id, ns, found.object.id, confirmed)).map(Some)
                }
                None if unsure && self.looks_made(&change, key.as_ref())? => Ok(None),
                None => Err(composition_missing(change.file)),
            }
        };
        let Some(mut object) = find(unsure)? else {
            return self.made_before(who, sends.proofs()).await;
        };
        let (from, to) = (FileRef::Id(change.file), change.to.as_deref());
        let mut rights = self.rights_to_rename(who, ns, from, to).await?;
        let mut proofs = sends.proofs().iter();
        let over = proofs.find(|p| p.file.file != change.file.0);
        rights.over = over.map(|p| CompositionId(p.file.file));
        let Some(log) = self.compositions.log() else {
            let comps = self.compositions.as_ref();
            if let Some(to) = &change.to {
                let moved = comps.bind_name(ns, to, object.id, key.as_ref());
                return moved.map_err(|e| name_error(&e));
            }
            let removed = comps.delete(object.id).map_err(|e| composition_error(&e))?;
            if let kiseki_composition::DeleteResult::Removed(released) = removed {
                self.release_references(&released).await;
            }
            return Ok(());
        };
        let deadline = std::time::Instant::now() + OUTCOME_WAIT;
        loop {
            // The key of the object's Create, so this follows it in one shard.
            let hashed_key = object.hashed_key;
            let shard = self.write_shard(tenant_id, ns, object.shard_id, &hashed_key)?;
            // I-L8: shards have no common order. Nodes that apply two of them in a
            // different one would keep different files on the new name.
            if let Some(to) = &change.to {
                let to = key.token(ns, to).0;
                let to = self.write_shard(tenant_id, ns, object.shard_id, &to)?;
                if kiseki_composition::crosses_shard_consensus_domain(shard, to) {
                    return Err(GatewayError::CrossShardRename);
                }
            }
            let operation = match change.to {
                Some(_) => kiseki_log::delta::OperationType::Rename,
                None => kiseki_log::delta::OperationType::Delete,
            };
            let payload = kiseki_composition::encode_named_change(&change, &rights);
            let seq = self.seq_of(sends, change.id, shard);
            let logged = LoggedChange {
                shard,
                tenant_id,
                operation,
                hashed_key,
                payload: payload.map_err(|e| name_error(&e))?,
                named: Some(change.id),
                once: Some(seq),
                deletes: change.to.is_none().then_some(object.id),
                under: sends.proofs().to_vec(),
            };
            // The log judges it: by then the file may have another name, or
            // something else the new one.
            match self
                .log_change(&log, logged, "named change", deadline)
                .await?
            {
                Became::Judged(Verdict::Made) => return Ok(()),
                // Whoever has a lease saw the files that it is of.
                Became::Judged(Verdict::Refused | Verdict::Outdated)
                    if !sends.proofs().is_empty() =>
                {
                    return Err(GatewayError::FileChanged);
                }
                Became::Judged(Verdict::Refused | Verdict::Outdated) => {
                    let refused = self.change_refused(tenant_id, &change, key.as_ref());
                    return Err(refused.await?);
                }
                // The log has it, and it did nothing there.
                Became::Judged(Verdict::Elsewhere) => {
                    unsure = false;
                    self.send_anew(sends, seq, change.id);
                }
                Became::Moved => {}
                Became::RuledOut => {
                    if self.looks_made(&change, key.as_ref())? {
                        return Ok(());
                    }
                    unsure = true;
                    self.send_anew(sends, seq, change.id);
                }
                Became::Unknown => return Err(outcome_unknown()),
            }
            self.pause_before_again(deadline).await?;
            object = match find(unsure)? {
                Some(object) => object,
                None => return self.made_before(who, sends.proofs()).await,
            };
        }
    }

    fn write_memory(&self) -> Arc<crate::write_memory::WriteMemory> {
        Arc::clone(&self.write_memory)
    }

    fn outcome(&self, change: uuid::Uuid) -> Option<bool> {
        match self
            .compositions
            .hydration()
            .outcome(Judged::Change(change))?
        {
            Verdict::Made => Some(true),
            Verdict::Refused | Verdict::Outdated => Some(false),
            // It says nothing about the file.
            Verdict::Elsewhere => None,
        }
    }

    async fn make_pin(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        ttl_ms: Option<u64>,
    ) -> Result<MadePin, GatewayError> {
        self.pin_made(who, namespace_id, ttl_ms).await
    }

    async fn release_pin(&self, who: &Requester, by: ByPin) -> Result<(), GatewayError> {
        self.pin_released(who, by).await
    }

    async fn change_lease(
        &self,
        who: &Requester,
        file: kiseki_log::leases::LeasedFile,
        id: uuid::Uuid,
        wish: crate::ops::LeaseWish,
    ) -> Result<kiseki_log::raft_shard_store::LeaseSaid, GatewayError> {
        self.lease_changed(who, file, id, wish).await
    }

    async fn judge_leases(
        &self,
        who: &Requester,
        proofs: &[kiseki_log::leases::LeaseProof],
    ) -> Result<(), GatewayError> {
        self.leases_judged(who, proofs).await
    }

    async fn read_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
        (offset, length): (u64, u64),
    ) -> Result<(CompositionId, ReadResponse), GatewayError> {
        let row = self.pinned_object(who, by, which, judge::Wants::Read);
        let row = row.await?;
        let id = row.id;
        let req = ReadRequest {
            who: who.clone(),
            namespace_id: by.namespace,
            composition_id: id,
            offset,
            length,
            surface: ReadSurface::Object,
        };
        Ok((id, self.content_of(&req, row).await?))
    }

    async fn attributes_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
    ) -> Result<(CompositionId, ObjectAttributes), GatewayError> {
        let row = self.pinned_object(who, by, which, judge::Wants::Attributes);
        let row = row.await?;
        let told = ObjectAttributes {
            size: row.size,
            content_type: self.content_type(&row).await?,
            written_ms: written_ms(&row),
        };
        Ok((row.id, told))
    }

    async fn list_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        prefix: &str,
    ) -> Result<Vec<ListedObject>, GatewayError> {
        let shown = self.pinned_names(who, by, prefix).await?.into_iter();
        let files = shown.filter(|(_, there)| there.object.node.is_file());
        let listed = files.map(|(key, there)| ListedObject {
            key,
            file: there.file,
            object: there.object.id,
            size: there.object.size,
            written_ms: there.object.node.at_ms,
        });
        Ok(listed.collect())
    }

    #[tracing::instrument(skip(self, who, prefix), fields(tenant_id = %who.tenant().0, namespace_id = %namespace_id.0))]
    async fn list_named(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
        prefix: Option<&str>,
    ) -> Result<Vec<ListedObject>, GatewayError> {
        let shown = self.names_for(who, namespace_id, prefix.unwrap_or_default());
        let rows: Vec<(String, _, _)> = if let Some(shown) = shown.await? {
            let rows = shown.into_iter();
            rows.map(|(name, there)| (name, there.file, there.object))
                .collect()
        } else {
            let rows = self.named_rows(who.tenant(), namespace_id, prefix).await?;
            rows.into_iter()
                .map(|(file, row)| (file.name, file.file, row))
                .collect()
        };
        let files = rows.into_iter().filter(|(_, _, row)| row.node.is_file());
        let listed = files.map(|(key, file, row)| ListedObject {
            key,
            file,
            object: row.id,
            size: row.size,
            written_ms: row.node.at_ms,
        });
        Ok(listed.collect())
    }

    fn take_edit(
        &self,
        who: &Requester,
        file: CompositionId,
    ) -> Result<Option<Taken>, GatewayError> {
        let shard = || {
            let now = self
                .compositions
                .with_storage_locked(|s| s.file_lookup(file));
            self.shard_of(&now.ok()??.object).ok()
        };
        self.take(who.tenant(), shard)
    }

    async fn room_for_file(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        room: Option<Arc<Room>>,
        stored: u64,
        len: u64,
    ) -> Result<Option<Arc<Room>>, GatewayError> {
        let room = room.unwrap_or_else(|| {
            let rooms = self.compositions.rooms();
            rooms.for_a_write(who.tenant(), namespace_id)
        });
        self.have_room(who.tenant(), namespace_id, &room, stored, len)
            .await?;
        Ok(Some(room))
    }

    async fn file_rights(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: FileRef<'_>,
    ) -> Result<Option<(Rights, Option<View>)>, GatewayError> {
        self.rights_on(who, namespace_id, which).await
    }

    async fn list_directory(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        directory: Option<CompositionId>,
    ) -> Result<Option<Directory>, GatewayError> {
        self.directory_for(who, namespace_id, directory).await
    }

    async fn list_files(
        &self,
        who: &Requester,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<Vec<ListedFile>, GatewayError> {
        let tenant_id = who.tenant();
        let rows = self.named_rows(tenant_id, namespace_id, None).await?;
        Ok(rows.into_iter().map(|(file, _)| file).collect())
    }
}

impl InMemoryGateway {
    /// Shared `write` body. The `with_forwarding` flag toggles the
    /// `LogOps` call used to emit the composition delta: when `true`,
    /// the route through `*_with_forwarding` returns
    /// `LogError::ForwardToLeader { leader_node_id, .. }` which the
    /// outer `write_with_forwarding` maps to
    /// `GatewayError::ForwardToLeader`. When `false`, the openraft
    /// hint is collapsed onto `LeaderUnavailable` as in the legacy
    /// path.
    async fn write_impl(
        &self,
        req: WriteRequest,
        with_forwarding: bool,
    ) -> Result<WriteResponse, GatewayError> {
        let namespace = req.namespace_id;
        let written = self.write_judged(req, with_forwarding).await?;
        crate::recording::saw(namespace, Some(written.composition_id));
        crate::recording::took_effect();
        Ok(written)
    }

    /// `I-T2`: the room that a write takes until its object is stored. An object needs room for all
    /// of it, also if it takes the name of an older one: that one counts until the store has
    /// the new one, and somebody can give it another name before.
    async fn room_of_write(&self, req: &WriteRequest) -> Result<Arc<Room>, GatewayError> {
        let next = req.continues.as_ref();
        // It was asked for when the server took what it stores.
        if let Some(room) = next.and_then(|next| next.sends.room()) {
            return Ok(Arc::clone(room));
        }
        let (tenant, namespace) = (req.who.tenant(), req.namespace_id);
        let room = self.compositions.rooms().for_a_write(tenant, namespace);
        let len = req.data.len() as u64;
        // The object is there already, and only gets a name.
        if req.surface == crate::ops::WriteSurface::NameUnnamed || next.is_some() {
            room.at_least(len);
            return Ok(room);
        }
        self.have_room(tenant, namespace, &room, 0, len).await?;
        Ok(room)
    }

    /// Whether what a client made its write depend on is the case, as far as this node knows. The
    /// log has the last word where the write gets there.
    fn condition_holds(
        &self,
        req: &WriteRequest,
        key: Option<[u8; 32]>,
    ) -> Result<(), GatewayError> {
        let (Some(cond), Some(key)) = (&req.conditional, key) else {
            return Ok(());
        };
        let token = kiseki_composition::naming::NameToken(key);
        let there = self.compositions.named(req.namespace_id, &token);
        let there = there.map_err(|e| composition_error(&e))?;
        let check = ConditionalCheckAdapter { cond };
        check.check(there).map_err(GatewayError::PreconditionFailed)
    }

    #[allow(clippy::too_many_lines)]
    async fn write_judged(
        &self,
        req: WriteRequest,
        with_forwarding: bool,
    ) -> Result<WriteResponse, GatewayError> {
        // Without a log nobody judges the leases.
        let under = req.continues.as_ref().map(|next| next.sends.proofs());
        if under.is_some_and(|proofs| !proofs.is_empty()) {
            self.log_with_leases()?;
        }
        // ADR-059 D1: nobody could reach what is stored without a name. A later
        // version of a file (`continues`) has the file's.
        if req.name.is_none() && req.continues.is_none() {
            return Err(GatewayError::InvalidArgument(
                "an object needs a name".into(),
            ));
        }
        crate::ops::path_fits(req.name.as_deref().unwrap_or_default())?;
        // ADR-024 2026-05-31 amendment §"three-tier durability" +
        // ADR-045 §D4/D5: pick the pool that should receive this
        // write. Resolution chain:
        //
        //   1. Classify the PUT into a `WriteSizeBand` (Inline /
        //      Replicated / Erasure) based on `data.len()` against the
        //      band-leader pool's thresholds (cluster defaults if no
        //      pool sets them).
        //   2. If the namespace has a `size_band_pools` override for
        //      that band, use it (when the pool exists + has capacity).
        //   3. Otherwise auto-route by band → role + durability shape,
        //      honouring the legacy `req.tier` / namespace `tier_policy`
        //      device-class preference where it lines up.
        //
        // Fallback: when no pool has been registered (empty list — a
        // test-only chunk-store stub, or a cluster that hasn't migrated
        // past `default`), preserve the pre-amendment chain so existing
        // BDDs / acceptance tests stay green:
        //   `req.tier` → `namespace.tier_policy[0]` → `"default"`.
        let ns_for_pool = self.compositions.namespace(req.namespace_id);
        let no_such_namespace = || {
            let missing =
                kiseki_composition::error::CompositionError::NamespaceNotFound(req.namespace_id);
            GatewayError::NamespaceNotFound(missing.to_string())
        };
        // I-T1: a namespace belongs to one tenant. A write naming another
        // tenant is refused before any crypto or storage work, with the
        // same message as a namespace that does not exist. Before this,
        // the write went through and was stored under the namespace
        // owner's tenant (found 2026-12-20). The refusal still returns
        // sooner than the missing-namespace path, which fails only at
        // `create` after the chunk writes: a timing difference, recorded.
        if let Some(ns) = ns_for_pool.as_ref() {
            if !same_tenant(ns.tenant_id, req.who.tenant()) {
                tracing::warn!("gateway write: rejected — namespace belongs to another tenant");
                return Err(no_such_namespace());
            }
        }
        let preferred_class = req
            .tier
            .as_deref()
            .and_then(device_class_from_label)
            .or_else(|| {
                ns_for_pool.as_ref().and_then(|ns| {
                    ns.tier_policy
                        .first()
                        .and_then(|t| device_class_from_label(&t.tier))
                })
            });
        let tier_policy_for_select =
            ns_for_pool
                .as_ref()
                .map(|ns| kiseki_chunk::pool::NamespaceTierPolicy {
                    inline: ns.size_band_pools.inline.clone(),
                    replicated: ns.size_band_pools.replicated.clone(),
                    ec: ns.size_band_pools.ec.clone(),
                });
        // Hot path: snapshot_pools_arc returns an Arc<Vec<_>> from a
        // cached ArcSwap, avoiding the per-PUT clone of every pool
        // entry. The Vec contents (durability, devices, name, etc.)
        // are refreshed only on admin mutations; `used_bytes` may be
        // stale by some amount but the capacity gate is non-load-
        // bearing here — see PersistentChunkStore::refresh_pools_snapshot.
        let pool_snapshot = self.chunks.snapshot_pools_arc().await;
        let total_data_size = req.data.len() as u64;
        let selected_pool = kiseki_chunk::select_pool_for_write(
            pool_snapshot.as_slice(),
            total_data_size,
            tier_policy_for_select.as_ref(),
            preferred_class,
        );
        // ADR-048 §"Decision" + ADR-024 amendment §"three-tier" —
        // when the selector picks an Inline-durability pool, the
        // gateway short-circuits to the small_store inline path
        // BELOW. We surface the flag here so the chunking loop can
        // honour it without re-querying the snapshot. Pools whose
        // durability is Replication / EC stay on the chunk fabric.
        let pool_is_inline = selected_pool
            .is_some_and(|p| matches!(p.durability, kiseki_chunk::DurabilityStrategy::Inline));
        let mut pool = selected_pool.map_or_else(
            || {
                req.tier.clone().unwrap_or_else(|| {
                    ns_for_pool
                        .as_ref()
                        .and_then(|ns| ns.tier_policy.first().map(|t| t.tier.clone()))
                        .unwrap_or_else(|| "default".to_string())
                })
            },
            |p| p.name.clone(),
        );
        // #111: forwarding now happens inside the forward-aware emit
        // (`emit_chunk_and_delta_forwarding_to`), which re-issues the
        // built append to the leader. The leader's append commits locally
        // and does not re-forward (loop-safe).
        // (B9: dropped "entry" debug — phase histograms cover this.)
        // ADR-021 §3.b / I-WA1: validate the optional workflow_ref
        // header before any storage work. The header is advisory: an
        // unknown ref or one with no shared workflow table simply
        // records `invalid` / `absent` and the write proceeds. The
        // counter is observable via `workflow_ref_writes_total` and
        // the BDD harness asserts on it to prove the header path is
        // wired end-to-end.
        let bucket: usize = match req.workflow_ref {
            None => 0, // absent
            Some(handle) => {
                let table_arc = self
                    .known_workflows
                    .read()
                    .lock_or_die("mem_gateway.known_workflows")
                    .clone();
                // Another tenant's counts as none (ADR-021 §12 D4), and no lock of the
                // advisory service is taken (D8).
                let caller = Some(req.who.tenant());
                let of = kiseki_common::advisory::WorkflowRef(handle);
                table_arc.map_or(0, |known| if known.is_of(caller, &of) { 1 } else { 2 })
            }
        };
        self.workflow_ref_writes[bucket].fetch_add(1, Ordering::Relaxed);
        if let Some(counter) = self
            .workflow_ref_writes_metric
            .read()
            .lock_or_die("mem_gateway.workflow_ref_writes_metric")
            .as_ref()
        {
            let label = ["absent", "valid", "invalid"][bucket];
            counter.with_label_values(&[label]).inc();
        }

        // POSIX/NFS read-only namespace gate (POSIX.1-2024 EROFS,
        // NFS3ERR_ROFS, NFSv4 NFS4ERR_ROFS). Performed before any
        // crypto/storage work so the rejection is cheap and uniform.
        //
        // Fast path: lock-free namespace-metadata cache (populated by
        // add_namespace, no composition mutex required). Saves a
        // tokio-Mutex round-trip on every write that doesn't carry
        // an HTTP conditional. The S3 conditional path still acquires
        // the composition mutex so the existence-check + decision +
        // (later) bind are race-free against concurrent writers to
        // the same name (S3 If-None-Match: * semantics).
        if let Some(meta) = self.namespace_meta.read().get(&req.namespace_id) {
            if meta.read_only {
                tracing::warn!("gateway write: rejected — namespace is read-only");
                return Err(GatewayError::ReadOnlyNamespace);
            }
        }
        // A condition is judged by the log, in its order, for every node alike
        // (ADR-047 R3-12). So a write with one is answered when the log has
        // it, and not before.
        let condition = match (&req.conditional, &req.continues) {
            (None, _) | (_, Some(_)) => NameCondition::Any,
            (Some(crate::ops::WriteConditional::IfNoneMatch), _) => NameCondition::Absent,
            (Some(crate::ops::WriteConditional::IfMatch(object)), _) => NameCondition::Is(*object),
        };
        if condition != NameCondition::Any && req.name.is_none() {
            let why = "a condition is on a name, and this write has none";
            return Err(GatewayError::InvalidArgument(why.into()));
        }
        let decoupled = req.surface.is_async_ack_eligible()
            && req.continues.is_none()
            && condition == NameCondition::Any;
        // (B6: the conditional check used to live here in its own
        // composition-mutex critical section, then drop, then encrypt,
        // then re-acquire for create+bind_name. Two issues with that:
        // (a) two lock acquisitions per conditional PUT, (b) a real
        // race where between the check and the create, another writer
        // could PUT the same name and BOTH succeed — violating
        // S3 If-None-Match: * semantics.
        //
        // The conditional check is now folded into the create
        // critical section below. Cost: a write whose conditional
        // FAILS pays the encryption before the failure surfaces; its
        // chunks are sent after the check. Conditional failures are the
        // minority path, so this is a fair trade for atomicity + one
        // fewer lock.)
        // I-L7: and no name key, no write, before any chunk is stored. The
        // namespace's owner is `req.who.tenant()` (checked above).
        let named = match (req.name.as_deref(), req.comp_id_override) {
            (Some(name), None) if req.continues.is_none() => {
                Some((name, self.tenant_name_key(req.who.tenant()).await?))
            }
            _ => None,
        };
        // Which shard judges it (I-V2): the one of its name, or of the file
        // that it goes on with. Without either the object's id decides.
        let object_key = match (&req.name, req.continues.as_ref().map(|next| next.file)) {
            _ if self.compositions.log().is_none() => None,
            (_, Some(file)) => {
                let now = self
                    .compositions
                    .with_storage_locked(|s| s.file_lookup(file))
                    .map_err(|e| composition_error(&e.into()))?;
                Some(
                    now.ok_or_else(|| composition_missing(file))?
                        .object
                        .hashed_key,
                )
            }
            (Some(name), None) => {
                let key = self.tenant_name_key(req.who.tenant()).await?;
                Some(key.token(req.namespace_id, name).0)
            }
            (None, None) => None,
        };
        // The next version of a file was taken when its data came (`take_edit`).
        let _taken = if req.continues.is_none() {
            self.take(req.who.tenant(), || {
                let ns = ns_for_pool.as_ref()?;
                let shard = |key| self.write_shard(ns.tenant_id, ns.id, ns.shard_id, &key);
                shard(object_key?).ok()
            })?
        } else {
            None
        };
        // `I-SF1`, `I-SF2`, `I-SF7`: the shard that this goes to has the last word about its
        // log, whatever a pool says.
        let limit = (ns_for_pool.as_ref()).and_then(|ns| self.limit_of_log(ns, object_key));
        let fits_the_log = match limit {
            Some(limit) => total_data_size <= limit,
            None => !pool_snapshot.is_empty() || total_data_size <= self.inline_threshold,
        };
        if pool_is_inline && !fits_the_log {
            let others: Vec<_> = (pool_snapshot.iter())
                .filter(|p| !matches!(p.durability, kiseki_chunk::DurabilityStrategy::Inline))
                .cloned()
                .collect();
            let policy = tier_policy_for_select.as_ref();
            let other = kiseki_chunk::select_pool_for_write(
                &others,
                total_data_size,
                policy,
                preferred_class,
            );
            if let Some(other) = other {
                pool.clone_from(&other.name);
            }
        }
        let pool = kiseki_chunk::pool_of(req.who.tenant(), &pool).to_owned();
        // The answer to whether this may be done at all, beside the sealing: neither
        // has an effect that anybody sees. The sealing takes references on what is
        // stored, and `hits` gives them back if this comes to nothing.
        // What the audit log's segments take is measured on the data devices (ADR-009 §4), so
        // the small ones are there too.
        let may_inline = req.who.tenant() != kiseki_common::ids::OrgId::CLUSTER
            && fits_the_log
            && (pool_snapshot.is_empty() || pool_is_inline);
        let room = match self.room_of_write(&req).await {
            Ok(room) => room,
            Err(full) => {
                // Who may not write here is told that, and not how much there is. And who asked
                // for something that is not so is told that.
                self.rights_of_write(&req, condition, decoupled).await?;
                self.condition_holds(&req, object_key)?;
                quota::on_record(&full);
                return Err(full);
            }
        };
        let (rights, sealed) = futures::future::join(
            self.rights_of_write(&req, condition, decoupled),
            self.seal_pieces(req.who.tenant(), req.namespace_id, &req.data, may_inline),
        )
        .await;
        let (rights, mut sealed) = match (rights, sealed) {
            (Ok(rights), Ok(sealed)) => (rights, sealed),
            (Err(refused), sealed) => {
                if let Ok(sealed) = sealed {
                    sealed.hits.give_up().await;
                }
                return Err(refused);
            }
            (Ok(_), Err(e)) => return Err(e),
        };
        self.keep_inline(&mut sealed)?;
        let bytes_written = req.data.len() as u64;
        self.requests_total.fetch_add(1, Ordering::Relaxed);
        self.bytes_written
            .fetch_add(bytes_written, Ordering::Relaxed);
        if let Some(c) = self
            .chunk_write_bytes_metric
            .read()
            .lock_or_die("mem_gateway.chunk_write_bytes_metric")
            .as_ref()
        {
            c.inc_by(bytes_written);
        }

        let Sealed {
            master_key,
            chunk_keys,
            relied_since,
            mut hits,
            landed,
            wrapped_secrets,
            staged: mut staged_envelopes,
            inline_payloads: mut inline_payloads_for_delta,
        } = sealed;
        let new_chunk_ids: Vec<kiseki_common::ids::ChunkId> = landed.iter().map(|l| l.id).collect();

        // GH #332: each reference carries its chunk's wrapped secret.
        let chunk_ids: Vec<kiseki_common::ids::ChunkRef> = new_chunk_ids
            .iter()
            .zip(wrapped_secrets)
            .map(|(c, w)| kiseki_common::ids::ChunkRef::new(*c, w))
            .collect();

        // Create composition (sync, fast) — lock released before Raft.
        // Log emission happens after lock release to avoid holding the
        // Mutex across Raft consensus (ADR-032).
        //
        // B6 (atomic conditional check): if the request carries an
        // S3-style conditional, the check + create + bind_name run
        // in this single critical section so the atomicity contract
        // (e.g., If-None-Match: * → exactly one writer succeeds) is
        // race-free against concurrent writers.
        let composition_record_started = std::time::Instant::now();
        // I-V2: with a log, every surface holds its row in the overlay and
        // the hydrator stores it when the Create delta applies. Without a
        // log there is no delta and no hydrator, so the row is stored here.
        let log = self.compositions.log();
        let held = log.is_some();
        let (comp_id, emit_params) = {
            let comps = self.compositions.as_ref();
            // ----- Create (+ bind name atomically when a key is given) -----
            // The Raft delta below carries the name to followers via
            // the create payload's `name` field so their hydrators
            // stay consistent.
            //
            // When a name is present we fold create + bind_name into a
            // single storage-mutex + single backend-batch call so the
            // gateway PUT path takes one journal-mutex acquisition
            // instead of four (perf-spike 2026-05-06: this was the
            // dominant ceiling on the in-process-persistent floor).
            //
            // When a conditional check is also present
            // (`If-None-Match`, `If-Match`),
            // `create_with_name_conditional` holds the storage lock
            // across the lookup + check + put — race-free, and the
            // single fjall.get from the lookup feeds the cascade
            // decision directly so the backend skips its own pre-
            // flight read.
            // ADR-047 hot-path timer (gw.comp_create) — covers the
            // local CompositionStore write (one fjall append + the
            // in-memory map updates). Three-way match is a single
            // logical "create the comp" site; we time the whole
            // dispatch + storage call. Result captured into `comp_res`,
            // then `?`-mapped below so the guard drops BEFORE the
            // possible `?` propagation includes the map_err cost.
            // I-T1: a namespace that was not known above may be by now, and be
            // another tenant's. Its owner never changes, so what is judged
            // here holds for the row, its name and the delta.
            let ns = ns_for_pool
                .or_else(|| comps.namespace(req.namespace_id))
                .filter(|ns| same_tenant(ns.tenant_id, req.who.tenant()))
                .ok_or_else(no_such_namespace)?;
            let comp_res = {
                kiseki_tracing::hot_timer_guard!(_ht_comp = "gw.comp_create");
                // I-V2: with a log, every row is held in the overlay
                // until the log has the write; without one there is nothing
                // to wait for and the row is stored.
                match (&named, req.comp_id_override) {
                    // The log gives it its name.
                    (_, id) if req.continues.is_some() => {
                        let id = id.unwrap_or_else(|| {
                            kiseki_common::ids::CompositionId(uuid::Uuid::new_v4())
                        });
                        let (ns, chunks) = (req.namespace_id, chunk_ids.clone());
                        match req.continues.as_ref().map(|next| (next.file, next.from)) {
                            Some(file) if !held => {
                                comps.continue_file(id, ns, file, chunks, bytes_written)
                            }
                            _ => comps.hold_at(id, ns, chunks, bytes_written),
                        }
                        .map(|()| id)
                    }
                    // Cross-protocol comp-id pin (Group V #1). The NFS
                    // flush-on-COMMIT path supplies the placeholder UUID it
                    // returned to the client at CREATE time so the resulting
                    // composition lands under that exact id. `create_at` is
                    // idempotent on the supplied id — a follow-up flush
                    // with the same id is a no-op rather than a duplicate
                    // composition. `name` is incompatible with the
                    // override (S3 PUT doesn't use override; NFS doesn't
                    // use name); ignore name here.
                    (_, Some(target_id)) if held => comps
                        .hold_at(
                            target_id,
                            req.namespace_id,
                            chunk_ids.clone(),
                            bytes_written,
                        )
                        .map(|()| target_id),
                    (_, Some(target_id)) => comps
                        .create_at(
                            target_id,
                            req.namespace_id,
                            chunk_ids.clone(),
                            bytes_written,
                        )
                        .map(|()| target_id),
                    (Some((name, name_key)), None) => {
                        let check_owner = req
                            .conditional
                            .as_ref()
                            .map(|cond| ConditionalCheckAdapter { cond });
                        let check_ref = check_owner.as_ref().map(|c| c as &dyn ConditionalCheck);
                        if held {
                            // P4 (#226): volatile overlay create, no
                            // storage write. Durable materialization
                            // rides the hydrator.
                            comps.create_with_name_volatile(
                                req.namespace_id,
                                name,
                                check_ref,
                                chunk_ids.clone(),
                                bytes_written,
                                name_key.as_ref(),
                            )
                        } else {
                            comps.create_with_name(
                                req.namespace_id,
                                name,
                                check_ref,
                                chunk_ids.clone(),
                                bytes_written,
                                name_key.as_ref(),
                            )
                        }
                    }
                    (None, None) => {
                        if held {
                            // P4 (#226): see the named arm above.
                            comps.create_volatile(
                                req.namespace_id,
                                chunk_ids.clone(),
                                bytes_written,
                            )
                        } else {
                            comps.create(req.namespace_id, chunk_ids.clone(), bytes_written)
                        }
                    }
                }
            };
            let comp_id = comp_res.map_err(|e| {
                tracing::warn!(error = %e, "gateway write: compositions.create failed");
                // Map the typed NamespaceNotFound through to the
                // gateway's typed variant so the HTTP layer can
                // return 404 NoSuchBucket instead of an opaque 500.
                // PreconditionFailed surfaces directly to S3 as 412.
                if matches!(
                    e,
                    kiseki_composition::error::CompositionError::NamespaceNotFound(_)
                ) {
                    GatewayError::NamespaceNotFound(e.to_string())
                } else if let kiseki_composition::error::CompositionError::PreconditionFailed(
                    reason,
                ) = e
                {
                    GatewayError::PreconditionFailed(reason)
                } else {
                    name_error(&e)
                }
            });
            let comp_id = match comp_id {
                Ok(id) => id,
                Err(e) => {
                    hits.give_up().await;
                    return Err(e);
                }
            };
            if !held {
                hits.keep(); // The row is stored.
            }
            // The four params for the Raft delta are knowable without
            // re-reading the composition we just wrote: shard_id and
            // tenant_id come from the namespace metadata snapshot we
            // already have, namespace_id and chunks are in scope.
            // The previous impl did `comps.get(comp_id)` here — 7.9%
            // of single-thread 4 KiB PUT time on the
            // 2026-06-03 flamegraph for a value we already have.
            let params = (
                ns.shard_id,
                ns.tenant_id,
                req.namespace_id,
                chunk_ids.clone(),
            );
            (comp_id, params)
        }; // Lock dropped here — before Raft consensus.
           // (B9: dropped "composition created (pre-Raft)" debug.)

        // It takes room until it is a row of the store.
        self.compositions.keep_room(comp_id, room);
        // Dropped on every way out but an acknowledgement.
        let held_row = HeldRow {
            compositions: self.compositions.as_ref(),
            id: held.then_some(comp_id),
            upload: None,
        };

        // With a log it is in the object's Create.
        if let (None, Some(content_type)) = (&log, req.content_type.as_deref()) {
            let key = self.tenant_name_key(emit_params.1).await?;
            self.compositions
                .set_content_type(comp_id, content_type, key.as_ref())
                .map_err(|e| name_error(&e))?;
        }

        // Emit delta to log (async, slow — Raft consensus).
        if let Some(ref log) = log {
            let hashed_key = object_key.unwrap_or_else(|| {
                kiseki_composition::composition_hash_key(emit_params.2, comp_id)
            });
            let route = Route {
                tenant: emit_params.1,
                namespace: emit_params.2,
                home: emit_params.0,
                key: hashed_key,
            };
            let mut shard_id = self.shard_by(&route)?;

            // Phase 16b D-4: the delta names every chunk it refers to, so
            // that this shard has a `cluster_chunk_state[(tenant, chunk_id)]`
            // row for each and can repair it. A chunk this node already had
            // is named too: its row may be another shard's, or missing
            // because the write that stored it failed. A row that exists
            // stays as it is and only gains the reference.
            let new_chunks: Vec<kiseki_log::raft_store::NewChunkMeta> = landed
                .iter()
                .filter(|l| l.in_chunk_store)
                .map(|l| kiseki_log::raft_store::NewChunkMeta {
                    chunk_id: l.id.0,
                    placement: l.place.clone(),
                    original_len: l.ciphertext_len,
                })
                .collect();

            // Phase 16f: payload encodes (comp_id, namespace_id, size,
            // name?, lens?, perspective_seq?) so followers hydrate
            // their CompositionStore from the log. S3 per-key naming
            // carries the optional `name` so followers replay name
            // bindings; nameless callers (NFS metadata-only path,
            // internal) pass `None` and the hydrator's name index
            // stays untouched.
            //
            // ADR-047 MF-1: the synchronous emit below passes
            // `perspective_seq = None` (sync surface); the
            // asynchronous decoupled-ack producer re-encodes with
            // `Some(seq)` inside its branch so the hydrator-side
            // LWW guard engages on followers.
            let comp_payload = if let Some(NextVersion { file, from, .. }) = req.continues {
                let node = NodeCreate {
                    condition: NameCondition::Continues { file, from },
                    ..NodeCreate::default()
                };
                let name = req.name.as_deref().unwrap_or_default();
                kiseki_composition::encode_flush_payload(
                    comp_id,
                    emit_params.2,
                    name,
                    bytes_written,
                    &node,
                    &rights,
                )
                .map_err(|e| name_error(&e))?
            } else {
                let payload = kiseki_composition::encode_composition_create_payload(
                    comp_id,
                    emit_params.2,
                    bytes_written,
                    req.name.as_deref(),
                    // Regular PUTs always follow the MAX_PLAINTEXT_PER_CHUNK
                    // grid; readers derive per-chunk offsets via index math
                    // (no per-chunk lens needed in the delta).
                    &[],
                    None,
                );
                describe_object(req.content_type.as_deref(), condition, &rights, payload)?
            };
            tracing::debug!(
                comp_id = %comp_id.0,
                shard_id = %shard_id.0,
                new_chunks = new_chunks.len(),
                "gateway write: emit_chunk_and_delta start",
            );

            // I-L5: the chunks first, and nothing goes to the log before they
            // have their quorum. A shard's leader puts every intent it finds
            // in the log, also that of a write that was refused.
            let chunk_write_started = std::time::Instant::now();
            for (env, l) in staged_envelopes.drain(..).zip(&landed) {
                let Some(env) = env else { continue };
                let sent = self.chunks.write_chunk_at(env, &pool, &l.place);
                sent.await.map_err(|e| {
                    tracing::warn!(error = %e, "gateway write: chunk quorum failed");
                    map_chunk_write_error(&e)
                })?;
            }
            self.observe_put_phase("chunk_write", chunk_write_started.elapsed());
            // From here on the log may have it.
            hits.keep();
            let keep_whole = || {
                let (data, keys) = (&req.data, &chunk_keys);
                self.keep_whole(relied_since, &landed, data, keys, &master_key, &pool)
            };

            // ADR-047 decoupled-ack: for async-ack-eligible surfaces
            // (S3, Native) this is THE write path — no capability gate.
            // Mint a perspective-seq, record the intent on a quorum, and
            // FAST-ACK. The chunks are already `min_acks`-durable
            // (write_chunk happened above, BEFORE the intent — I-L5) and
            // the composition is already created locally
            // (read-your-writes holds on this node), so the committer
            // task incorporates the delta + `cluster_chunk_state`
            // asynchronously. POSIX surfaces (NFS, FUSE) fall through to
            // the synchronous emit below — `is_async_ack_eligible()`
            // returns false for them (ADR-013 close-to-open).
            //
            // Pre-production: on ANY put_intent_and_fan error (quorum
            // shortfall, non-durable, single-node) the error propagates
            // to the client — NO synchronous fallback. The legacy fall-
            // back lost data when min_acks couldn't be satisfied.
            if decoupled {
                // The wait comes before the sequence (ADR-047 R3-4). Two
                // concurrent writes of one name can bind above in the other
                // order than their sequences. The log's order decides; until
                // then a read may wait for the wrong one.
                log.await_intent_room(shard_id).await;
                keep_whole().await?;
                // ADR-047 MF-1: encode the seq INTO the Create payload
                // so the hydrator's LWW guard sees it.
                // ADR-047 hot-path timer (gw.encode_payload) — covers
                // postcard-encode + name copy for the Create payload.
                let intent_for = |shard_id, seq| -> Result<_, GatewayError> {
                    let async_comp_payload = kiseki_tracing::hot_span!("gw.encode_payload", {
                        kiseki_composition::encode_composition_create_payload(
                            comp_id,
                            emit_params.2,
                            bytes_written,
                            req.name.as_deref(),
                            &[],
                            Some(seq),
                        )
                    });
                    let async_comp_payload = describe_object(
                        req.content_type.as_deref(),
                        condition,
                        &rights,
                        async_comp_payload,
                    )?;
                    // ADR-047 hot-path timer (gw.build_append) — covers
                    // the AppendChunkAndDeltaRequest construction including
                    // the chunk-refs / new-chunks copies it folds in.
                    let append = kiseki_tracing::hot_span!("gw.build_append", {
                        let mut a = kiseki_composition::log_bridge::build_chunk_and_delta_request(
                            shard_id,
                            emit_params.1,
                            kiseki_log::delta::OperationType::Create,
                            hashed_key,
                            emit_params.3.clone(),
                            async_comp_payload,
                            new_chunks.clone(),
                        );
                        // #129 — attach inline ciphertexts so each replica's
                        // state-machine apply writes them to its local
                        // SmallObjectStore (ADR-030 §2 keyed by chunk_id).
                        a.delta.has_inline_data = !inline_payloads_for_delta.is_empty();
                        a.inline_payloads.clone_from(&inline_payloads_for_delta);
                        a
                    });
                    // The request's own key is not the intent's: a store keeps
                    // one intent per key, and a second write under it has an id
                    // of its own that would be acknowledged and never stored.
                    // Until I-NG5 is built, a retry is a write of its own (#338).
                    Ok(kiseki_log::intent::WriteIntent {
                        perspective_seq: seq,
                        idempotency_key: None,
                        append,
                    })
                };
                let mut intent = intent_for(shard_id, self.next_perspective_seq())?;
                kiseki_tracing::hot_timer_guard!(_ht_pif = "gw.put_intent_and_fan_call");
                let intent_fan_started = std::time::Instant::now();
                let deadline = intent_fan_started + OUTCOME_WAIT;
                while let Err(e) = log.put_intent_and_fan(shard_id, intent).await {
                    let moved = self.moved_to(&e, &route, deadline).await;
                    shard_id = moved.ok_or_else(|| {
                        tracing::warn!(
                            comp_id = %comp_id.0,
                            shard_id = %shard_id.0,
                            error = %e,
                            "gateway write: intent quorum failed — write rejected",
                        );
                        append_error("intent quorum", &e)
                    })?;
                    // The other shard may have settled the old sequence.
                    log.await_intent_room(shard_id).await;
                    intent = intent_for(shard_id, self.next_perspective_seq())?;
                }
                self.observe_put_phase("raft_commit", intent_fan_started.elapsed());
                self.observe_put_phase("composition_record", composition_record_started.elapsed());
                keep_whole().await?;
                held_row.accept();
                return Ok(WriteResponse {
                    composition_id: comp_id,
                    bytes_written,
                });
            }

            keep_whole().await?;

            // #111: forward-aware emit — commits locally, or re-issues
            // the built append to the shard leader (for EVERY ingress —
            // S3/NFS/FUSE/native) when this node is a follower. The
            // actual forward only fires when an `AppendForwarder` is
            // wired; otherwise the `ForwardToLeader` hint surfaces below.
            // #126 W1 (profile-first): time the Raft commit — the
            // suspected ~180 ms write bottleneck — as its own put-phase.
            // It was previously folded into `composition_record`; splitting
            // it lets the next cluster run decompose the latency from
            // metrics (`raft_commit` vs `composition_record` minus
            // `raft_commit`) without a pprof pass. Observability only — no
            // behaviour change.
            let raft_commit_started = std::time::Instant::now();
            let mut append = kiseki_composition::log_bridge::build_chunk_and_delta_request(
                shard_id,
                emit_params.1,
                kiseki_log::delta::OperationType::Create,
                hashed_key,
                emit_params.3,
                comp_payload,
                new_chunks,
            );
            append.delta.has_inline_data = !inline_payloads_for_delta.is_empty();
            append.inline_payloads = std::mem::take(&mut inline_payloads_for_delta);
            let (shard_id, sent_as, emit_result) = if let Some(next) = &req.continues {
                let sent = self.append_version(log, append, &route, comp_id, next);
                let (shard, seq, result) = sent.await;
                (shard, Some((next, seq)), result)
            } else {
                let (shard, result) = self.append_by_key(log, append, &route).await;
                (shard, None, result)
            };
            self.observe_put_phase("raft_commit", raft_commit_started.elapsed());
            match emit_result {
                Ok(seq) => {
                    tracing::debug!(
                        comp_id = %comp_id.0,
                        shard_id = %shard_id.0,
                        seq = ?seq,
                        "gateway write: emit_chunk_and_delta committed",
                    );
                    keep_whole().await?;
                    if let Some((next, sent_as)) = sent_as {
                        let NextVersion { file, sends, .. } = next;
                        // Whether the file still had a name is judged by the log.
                        let deadline = std::time::Instant::now() + OUTCOME_WAIT;
                        self.await_applied(shard_id, deadline, "I-V2: flush", || async { Ok(seq) })
                            .await?;
                        let judged = Judged::Change(comp_id.0);
                        let outcome = self.compositions.hydration().outcome(judged);
                        if outcome == Some(Verdict::Elsewhere) {
                            // The client sends it again, and then it goes there. The
                            // log has this one, and it did nothing.
                            self.send_anew(sends, sent_as, comp_id.0);
                            return Err(outcome_unknown());
                        }
                        // Not judged here, though this store is past it: it came
                        // with a base, and that has no row of it. A file that is
                        // still there has gone on from another version.
                        let fate = self.fate(comp_id, next)?;
                        if outcome == Some(Verdict::Outdated) || matches!(fate, Fate::NotMade) {
                            return Err(GatewayError::FileChanged);
                        }
                        if matches!(fate, Fate::Unknown) {
                            return Err(GatewayError::MayBeStored);
                        }
                        let made = matches!(fate, Fate::Made) || outcome == Some(Verdict::Made);
                        if !(made || self.has_row(comp_id)?) {
                            return Err(composition_missing(*file));
                        }
                    } else if condition != NameCondition::Any {
                        let deadline = std::time::Instant::now() + OUTCOME_WAIT;
                        let what = "I-V2: conditional write";
                        self.await_applied(shard_id, deadline, what, || async { Ok(seq) })
                            .await?;
                        let outcome = self.compositions.hydration();
                        match outcome.outcome(Judged::Change(comp_id.0)) {
                            Some(Verdict::Made) => {}
                            Some(Verdict::Refused) => {
                                let why = "another write got the name first";
                                return Err(GatewayError::PreconditionFailed(why.into()));
                            }
                            // Not judged here: this store came with a base.
                            _ if self.has_row(comp_id)? => {}
                            _ => return Err(outcome_unknown()),
                        }
                    } else {
                        held_row.accept();
                    }
                }
                Err(kiseki_log::error::LogError::ForwardToLeader {
                    shard_id: sid,
                    leader_node_id,
                }) => {
                    // Reached only when NO `AppendForwarder` is wired —
                    // the forward-aware emit already re-issued to the
                    // leader if one was present. Roll back the
                    // provisional composition; the authoritative entry is
                    // whatever the leader commits + replicates back.
                    if with_forwarding {
                        return Err(GatewayError::ForwardToLeader {
                            shard_id: sid,
                            leader_node_id,
                        });
                    }
                    // Legacy `write()` with no forwarder: preserve the
                    // pre-#111 retriable-error semantics.
                    return Err(GatewayError::Upstream(format!(
                        "leader unavailable: {sid:?}"
                    )));
                }
                Err(e) => {
                    // Rollback: re-acquire lock and remove (PIPE-ADV-1).
                    tracing::warn!(
                        comp_id = %comp_id.0,
                        shard_id = %shard_id.0,
                        error = %e,
                        "gateway write: emit_chunk_and_delta failed — rolling back composition",
                    );
                    return Err(append_error("delta emission failed", &e));
                }
            }
        }

        // Single-node / no-log path: when `log` is `None` (tests,
        // single-node MemGateway without Raft), the log-Some block
        // above never ran. Chunks are still staged in `staged_envelopes`; drain them here
        // before acking so the gateway's read path can find them.
        let single_node_chunk_started = std::time::Instant::now();
        let mut single_node_had_writes = false;
        for env in staged_envelopes.drain(..).flatten() {
            single_node_had_writes = true;
            self.chunks.write_chunk(env, &pool).await.map_err(|e| {
                tracing::warn!(
                    error = %e,
                    "gateway write: single-node chunk_write failed",
                );
                map_chunk_write_error(&e)
            })?;
        }
        if single_node_had_writes {
            self.observe_put_phase("chunk_write", single_node_chunk_started.elapsed());
        }

        self.observe_put_phase("composition_record", composition_record_started.elapsed());
        tracing::debug!(
            comp_id = %comp_id.0,
            delta_bytes = bytes_written,
            total_bytes = bytes_written,
            "gateway write: success",
        );
        Ok(WriteResponse {
            composition_id: comp_id,
            bytes_written,
        })
    }
}

#[cfg(test)]
mod read_bound_tests {
    use super::*;

    /// GH #540: the log's leader prunes past a node that has been gone for
    /// long, and counts on this limit.
    /// A read waits for its turn to refresh no longer than its budget: later,
    /// it would be answered after the instant its freshness is judged at.
    #[tokio::test]
    async fn waiting_for_a_turn_to_refresh_is_part_of_the_budget() {
        let confirm = ShardReadConfirm::default();
        let _held = confirm.refresh.lock().await;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(20);
        let turn = refresh_turn(&confirm, deadline);
        let turn = tokio::time::timeout(std::time::Duration::from_secs(1), turn).await;
        assert!(turn.expect("within the budget").is_err());
    }

    #[test]
    fn no_preference_makes_a_confirmation_last_longer_than_the_log_allows() {
        let bound = |preference_ms| {
            read_bound_ms(StalenessTerms {
                preference_ms,
                has_hipaa: false,
                ..StalenessTerms::default()
            })
        };
        assert_eq!(bound(None), 5_000);
        assert_eq!(bound(Some(9_000)), 9_000);
        assert_eq!(bound(Some(3_600_000)), 10_000);
    }

    /// I-K9: a preference cannot loosen what a tag requires.
    #[test]
    fn hipaa_bounds_every_preference() {
        let bound = |preference_ms| {
            read_bound_ms(StalenessTerms {
                preference_ms,
                has_hipaa: true,
                ..StalenessTerms::default()
            })
        };
        assert_eq!(bound(None), 2_000);
        assert_eq!(bound(Some(9_000)), 2_000);
        assert_eq!(bound(Some(2_000)), 2_000);
    }

    #[test]
    fn no_retry_budget_lets_an_answer_outlive_its_confirmation() {
        let ms = |set| parse_read_retry_budget(set).as_millis();
        assert_eq!(ms(None), 1000);
        assert_eq!(ms(Some("50")), 50);
        assert_eq!(ms(Some("soon")), 1000);
        assert_eq!(ms(Some("30000")), 1000);
        assert_eq!(MIN_READ_STALENESS_MS, 2000);
    }
}

/// Phase 17 ADR-040 §D7 + §D6.3 / I-2 closure tests (auditor finding A1).
///
/// Verifies that a composition lookup which misses while the local
/// persistent hydrator is in halt mode returns
/// `GatewayError::ServiceUnavailable` immediately, without waiting
/// out the retry budget. The S3-side mapping to HTTP 503 +
/// `Retry-After` is tested in `s3_server.rs`.
#[cfg(test)]
mod halt_mode_tests {
    use super::*;
    use kiseki_chunk::store::ChunkStore;
    use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_composition::persistent::{CompositionStorage, HydrationBatch, MemoryStorage};
    use kiseki_crypto::keys::SystemMasterKey;

    /// Serializes the four tests that mutate `KISEKI_GATEWAY_READ_RETRY_BUDGET_MS`.
    /// Tests in a single binary run in parallel by default, and env vars are
    /// process-shared, so without this lock one test's `set_var` can leak into
    /// another's read. Held for the full body (across `gw.read(...).await`) so
    /// no other env-test observes the in-flight value — async-aware so clippy's
    /// `await_holding_lock` lint stays happy.
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Build a `CompositionStore` whose storage has `halted = true`.
    fn make_halted_store() -> CompositionStore {
        let storage = MemoryStorage::new();
        storage
            .apply_hydration_batch(HydrationBatch {
                shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
                puts: Vec::new(),
                removes: Vec::new(),
                owned: Vec::new(),
                name_ops: Vec::new(),
                namespaces: Vec::new(),
                new_last_applied_seq: kiseki_common::ids::SequenceNumber(0),
                stuck_state: Some(None),
                halted: Some(true),
                migrated_chunk_evictions: Vec::new(),
                gone: kiseki_composition::rights::JudgedBy::default(),
                as_files: Vec::new(),
            })
            .expect("apply halt batch");
        CompositionStore::with_storage(Box::new(storage))
    }

    #[tokio::test]
    async fn read_returns_service_unavailable_when_storage_halted() {
        let gw = InMemoryGateway::new(
            make_halted_store(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0; 32], KeyEpoch(1)),
        );

        let req = ReadRequest {
            who: Requester::unidentified(OrgId(uuid::Uuid::from_u128(1))),
            namespace_id: NamespaceId(uuid::Uuid::from_u128(2)),
            composition_id: CompositionId(uuid::Uuid::new_v4()),
            offset: 0,
            length: u64::MAX,
            surface: crate::ops::ReadSurface::Object,
        };

        let started = std::time::Instant::now();
        let result = gw.read(req).await;
        let elapsed = started.elapsed();

        assert!(
            matches!(result, Err(GatewayError::ServiceUnavailable(_))),
            "expected ServiceUnavailable, got {result:?}"
        );
        // Halt-mode short-circuit must NOT wait out the budget of 1 s. A busy
        // machine took 130 ms for it (CI, 2026-12-24).
        assert!(
            elapsed < gateway_read_retry_budget() / 2,
            "halt-mode read took {elapsed:?} — should short-circuit",
        );
    }

    #[tokio::test]
    async fn read_does_not_short_circuit_when_storage_not_halted() {
        // Sanity: the same path on a healthy (non-halted) store
        // surfaces `Upstream(...)` after the budget expires, NOT
        // `ServiceUnavailable`. The halt-mode branch must be
        // gated on the flag, not on "composition missing."
        let _env_guard = ENV_LOCK.lock().await;
        let gw = InMemoryGateway::new(
            CompositionStore::new(), // fresh, halted=false by default
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0; 32], KeyEpoch(1)),
        );
        // Tighten the retry budget so the test runs fast.
        std::env::set_var("KISEKI_GATEWAY_READ_RETRY_BUDGET_MS", "50");

        let req = ReadRequest {
            who: Requester::unidentified(OrgId(uuid::Uuid::from_u128(1))),
            namespace_id: NamespaceId(uuid::Uuid::from_u128(2)),
            composition_id: CompositionId(uuid::Uuid::new_v4()),
            offset: 0,
            length: u64::MAX,
            surface: crate::ops::ReadSurface::Object,
        };
        let result = gw.read(req).await;
        std::env::remove_var("KISEKI_GATEWAY_READ_RETRY_BUDGET_MS");
        assert!(
            matches!(result, Err(GatewayError::NotFound(_))),
            "expected NotFound, got {result:?}"
        );
    }

    /// Auditor finding A6: `KISEKI_GATEWAY_READ_RETRY_BUDGET_MS`
    /// env-parsing — verify default + override + malformed-input
    /// fallback behavior.
    #[tokio::test]
    async fn retry_budget_env_override_is_honored() {
        let _env_guard = ENV_LOCK.lock().await;
        let gw = InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0; 32], KeyEpoch(1)),
        );

        // Override to a tight budget. The miss should surface as
        // Upstream(NotFound) within ≈ budget, not the 1 s default.
        std::env::set_var("KISEKI_GATEWAY_READ_RETRY_BUDGET_MS", "75");
        let req = ReadRequest {
            who: Requester::unidentified(OrgId(uuid::Uuid::from_u128(1))),
            namespace_id: NamespaceId(uuid::Uuid::from_u128(2)),
            composition_id: CompositionId(uuid::Uuid::new_v4()),
            offset: 0,
            length: u64::MAX,
            surface: crate::ops::ReadSurface::Object,
        };
        let started = std::time::Instant::now();
        let result = gw.read(req).await;
        let elapsed = started.elapsed();
        std::env::remove_var("KISEKI_GATEWAY_READ_RETRY_BUDGET_MS");

        assert!(matches!(result, Err(GatewayError::NotFound(_))));
        // Allow generous slack (CI variance, mutex acquire), but
        // strictly less than the 1 s default — otherwise the env
        // override didn't take effect.
        //
        // Under llvm-cov instrumentation (release.yml Coverage job),
        // the async loop is 5-15× slower than uninstrumented, so the
        // 75 ms-budgeted retry can easily blow past 500 ms. Skip the
        // timing check there; correctness (Upstream(NotFound)) is the
        // only invariant. We still gate functionally on the result.
        let under_coverage =
            std::env::var("LLVM_PROFILE_FILE").is_ok() || std::env::var("CARGO_LLVM_COV").is_ok();
        if !under_coverage {
            assert!(
                elapsed.as_millis() < 500,
                "override-budget read took {elapsed:?} — env var not honored",
            );
        }
    }

    #[tokio::test]
    async fn retry_budget_env_malformed_falls_back_to_default() {
        // Garbage input must not panic; it falls back to the 1 s
        // default. We verify by setting it to non-numeric and
        // observing the read takes ≈ 1 s.
        let _env_guard = ENV_LOCK.lock().await;
        let gw = InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0; 32], KeyEpoch(1)),
        );

        std::env::set_var("KISEKI_GATEWAY_READ_RETRY_BUDGET_MS", "not-a-number");
        let req = ReadRequest {
            who: Requester::unidentified(OrgId(uuid::Uuid::from_u128(1))),
            namespace_id: NamespaceId(uuid::Uuid::from_u128(2)),
            composition_id: CompositionId(uuid::Uuid::new_v4()),
            offset: 0,
            length: u64::MAX,
            surface: crate::ops::ReadSurface::Object,
        };
        let started = std::time::Instant::now();
        let _ = gw.read(req).await;
        let elapsed = started.elapsed();
        std::env::remove_var("KISEKI_GATEWAY_READ_RETRY_BUDGET_MS");

        // ≥ ~900 ms (default 1000 ms minus scheduling slop).
        assert!(
            elapsed.as_millis() >= 900,
            "malformed env should have fallen back to 1 s default, got {elapsed:?}",
        );
    }

    #[tokio::test]
    async fn read_retry_metrics_increment_on_exhausted_budget() {
        // Auditor finding A5 — verify the `_exhausted_total` counter
        // bumps when the budget runs out. Closes F-4 (configurable +
        // observable retry budget).
        use prometheus::Registry;
        let _env_guard = ENV_LOCK.lock().await;
        let registry = Registry::new();
        let metrics = std::sync::Arc::new(
            crate::metrics::GatewayRetryMetrics::register(&registry)
                .expect("register retry metrics"),
        );

        let gw = InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0; 32], KeyEpoch(1)),
        )
        .with_retry_metrics(std::sync::Arc::clone(&metrics));

        std::env::set_var("KISEKI_GATEWAY_READ_RETRY_BUDGET_MS", "30");
        let req = ReadRequest {
            who: Requester::unidentified(OrgId(uuid::Uuid::from_u128(1))),
            namespace_id: NamespaceId(uuid::Uuid::from_u128(2)),
            composition_id: CompositionId(uuid::Uuid::new_v4()),
            offset: 0,
            length: u64::MAX,
            surface: crate::ops::ReadSurface::Object,
        };
        let _ = gw.read(req).await;
        std::env::remove_var("KISEKI_GATEWAY_READ_RETRY_BUDGET_MS");

        assert_eq!(
            metrics.read_retry_exhausted_total.get(),
            1,
            "exhausted counter must bump when budget runs out",
        );
        assert_eq!(metrics.read_retry_total.get(), 0, "no successful retry hit");
    }
}

/// Bug 4 (GCP 2026-05-04): the gateway emitted exactly one envelope
/// per S3 PUT, regardless of size. Combined with Bug 1's fabric
/// envelope cap (256 MiB ciphertext), any PUT > ~256 MB returned 500
/// with the h2 protocol error / "quorum lost" symptom.
///
/// The fix is a chunking policy at the gateway: PUTs larger than
/// `MAX_PLAINTEXT_PER_CHUNK` are split into N chunks, each sealed
/// with its own envelope, and the resulting composition references
/// all of them in order.
#[cfg(test)]
mod chunking_tests {
    use super::*;
    use crate::ops::{WriteRequest, WriteSurface};
    use kiseki_chunk::store::ChunkStore;
    use kiseki_common::ids::{NamespaceId, OrgId};
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_crypto::keys::SystemMasterKey;

    async fn build_gateway() -> (InMemoryGateway, OrgId, NamespaceId) {
        let tenant = OrgId(uuid::Uuid::from_u128(900));
        let namespace = NamespaceId(uuid::Uuid::from_u128(901));
        let gw = InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0xCC; 32], KeyEpoch(1)),
        );
        let who = Requester::unidentified(tenant);
        gw.make(&who, namespace, "b").await.unwrap();
        (gw, tenant, namespace)
    }

    /// ADR-059 D1: an object that is renamed between the look at its name and the
    /// one at what the name leads to is not taken for one without a name.
    #[tokio::test]
    async fn a_name_that_changes_meanwhile_is_looked_up_again() {
        let ask = |names: &'static [&'static str], leads: &'static str| async move {
            let looks = std::cell::Cell::new(0);
            let name_now = || {
                let name = names.get(looks.get()).or(names.last());
                looks.set(looks.get() + 1);
                Ok(name.map(ToString::to_string))
            };
            let leads = |name: String| async move { Ok(name == leads) };
            super::name_that_leads(name_now, leads).await.unwrap()
        };
        assert_eq!(ask(&["a"], "a").await.as_deref(), Some("a"));
        assert_eq!(ask(&["a", "b"], "b").await.as_deref(), Some("b"));
        assert_eq!(ask(&["a", "b", "c"], "c").await.as_deref(), Some("c"));
        // Another object has the name.
        assert_eq!(ask(&["a"], "z").await, None);
        assert_eq!(ask(&[], "z").await, None);
    }

    struct RefusingProvisioner;

    #[async_trait::async_trait]
    impl NamespaceProvisioner for RefusingProvisioner {
        async fn provision(&self, _: &NewNamespace) -> Result<(), GatewayError> {
            Err(GatewayError::ServiceUnavailable("not recorded".into()))
        }
    }

    /// I-A7: a namespace the provisioner refused does not exist here either.
    /// The gateway used to log the refusal and register it locally.
    #[tokio::test]
    async fn a_refused_first_touch_creates_nothing() {
        let (gw, tenant, _) = build_gateway().await;
        gw.set_namespace_provisioner(Arc::new(RefusingProvisioner));
        let fresh = NamespaceId(uuid::Uuid::from_u128(902));
        let refused = gw.make(&Requester::unidentified(tenant), fresh, "b").await;
        assert!(
            matches!(refused, Err(GatewayError::ServiceUnavailable(_))),
            "{refused:?}"
        );
        assert!(gw.compositions_handle().namespace(fresh).is_none());
    }

    /// Clause (R): a file that is replaced between the two steps of a listing
    /// was there all the time, so the listing has it, as it is now.
    #[tokio::test]
    async fn a_listing_has_a_file_that_was_replaced_meanwhile() {
        use crate::ops::GatewayOps as _;
        let (gw, tenant, namespace) = build_gateway().await;
        let put = crate::ops::WriteRequest {
            who: Requester::unidentified(tenant),
            namespace_id: namespace,
            data: b"data".to_vec(),
            name: Some("f".into()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,
            comp_id_override: None,
            tier: None,
            surface: crate::ops::WriteSurface::S3,
            continues: None,
            content_type: None,
        };
        let now = gw.write(put).await.unwrap().composition_id;
        let key = gw.name_key(tenant, namespace).await.unwrap().unwrap();
        let gone = CompositionId(uuid::Uuid::from_u128(99));
        let listed = ["f", "removed"].map(|name| (name.to_owned(), gone, gone));
        let rows = gw.rows_of(tenant, namespace, listed.into(), key.as_ref());
        let rows = rows.unwrap();
        let there: Vec<_> = rows.iter().map(|(f, _)| (&*f.name, f.object)).collect();
        assert_eq!(there, [("f", now)]);

        // Renamed to "f", too: it had the name when the names were listed.
        let listed = vec![("before".to_owned(), gone, now)];
        let rows = gw.rows_of(tenant, namespace, listed, key.as_ref());
        let rows = rows.unwrap();
        let there: Vec<_> = rows.iter().map(|(f, _)| (&*f.name, f.object)).collect();
        assert_eq!(there, [("before", now)]);
    }

    /// ADR-021 §12 D4: a reference counts for the tenant that declared the workflow. Another
    /// tenant's counts as one that nobody has.
    #[tokio::test]
    async fn a_reference_to_another_tenants_workflow_counts_as_none() {
        use crate::ops::GatewayOps as _;
        use kiseki_advisory::workflow::{Life, WorkflowTable};
        use kiseki_common::advisory::{HintBounds, PhaseId, WorkflowRef, WorkloadProfile};
        let (gw, tenant, namespace) = build_gateway().await;
        let mut table = WorkflowTable::new();
        gw.set_known_workflows(table.known());
        let other = OrgId(uuid::Uuid::from_u128(0xB0B));
        for (of, id) in [(Some(tenant), 1), (Some(other), 2), (None, 3)] {
            let life = Life {
                owner: of,
                since: None,
                ttl: std::time::Duration::ZERO,
                times_disabled: [0; 2],
            };
            let profile = WorkloadProfile::AiTraining;
            let of = WorkflowRef([id; 16]);
            table.declare_for(life, of, profile, PhaseId(1), HintBounds::default());
        }
        for (id, counts) in [
            (1, [0, 1, 0]),
            (2, [0, 1, 1]),
            (4, [0, 1, 2]),
            (3, [0, 2, 2]),
        ] {
            let put = crate::ops::WriteRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                data: b"data".to_vec(),
                name: Some("f".into()),
                conditional: None,
                workflow_ref: Some([id; 16]),
                idempotency_key: None,
                comp_id_override: None,
                tier: None,
                surface: crate::ops::WriteSurface::S3,
                continues: None,
                content_type: None,
            };
            gw.write(put).await.expect("written");
            assert_eq!(gw.workflow_ref_writes_total(), counts, "workflow {id}");
        }
    }

    /// The same when "y" is renamed over "x" between the two steps: the file is
    /// listed once, by the name it has.
    #[tokio::test]
    async fn a_file_renamed_over_another_is_listed_once() {
        use crate::ops::GatewayOps as _;
        let (gw, tenant, namespace) = build_gateway().await;
        let put = |name: &str| crate::ops::WriteRequest {
            who: Requester::unidentified(tenant),
            namespace_id: namespace,
            data: name.as_bytes().to_vec(),
            name: Some(name.into()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,
            comp_id_override: None,
            tier: None,
            surface: crate::ops::WriteSurface::S3,
            continues: None,
            content_type: None,
        };
        let x = gw.write(put("x")).await.unwrap().composition_id;
        let y = gw.write(put("y")).await.unwrap().composition_id;
        let key = gw.name_key(tenant, namespace).await.unwrap().unwrap();
        // As the snapshot had them.
        let names = gw.compositions.list_names(namespace, None, key.as_ref());
        let names = names.unwrap();
        assert_eq!(names.len(), 2);
        gw.compositions
            .bind_name(namespace, "x", y, key.as_ref())
            .unwrap();
        gw.compositions.delete(x).ok();
        let rows = gw.rows_of(tenant, namespace, names, key.as_ref()).unwrap();
        let there: Vec<_> = rows.iter().map(|(f, _)| (&*f.name, f.file)).collect();
        assert_eq!(there, [("x", y)]);
    }

    /// Another tenant's namespace is not one's own to have created.
    #[tokio::test]
    async fn a_first_touch_of_another_tenants_namespace_is_refused() {
        let (gw, tenant, namespace) = build_gateway().await;
        let other = OrgId(uuid::Uuid::from_u128(903));
        let make = |who, id| {
            let (gw, who) = (&gw, Requester::unidentified(who));
            async move { gw.make(&who, id, "b").await }
        };
        let refused = make(other, namespace).await;
        assert!(
            matches!(refused, Err(GatewayError::PreconditionFailed(_))),
            "{refused:?}"
        );
        // Nor is it made twice: there is one list, and it is the first one's.
        let again = make(tenant, namespace).await;
        assert!(matches!(again, Err(GatewayError::PreconditionFailed(_))));

        // The same when only the shard map has it so far.
        let mapped = NamespaceId(uuid::Uuid::from_u128(904));
        let map = Arc::new(kiseki_control::shard_topology::NamespaceShardMapStore::new());
        map.create_namespace(
            &mapped.0.to_string(),
            tenant,
            &kiseki_control::shard_topology::ShardTopologyConfig::default(),
            &[kiseki_common::ids::NodeId(1)],
            None,
        )
        .unwrap();
        gw.set_shard_map(map, None);
        let refused = make(other, mapped).await;
        assert!(
            matches!(refused, Err(GatewayError::PreconditionFailed(_))),
            "{refused:?}"
        );
        assert!(gw.compositions_handle().namespace(mapped).is_none());
    }

    /// Two tenants that ask for one name at once can both have found it free.
    #[tokio::test]
    async fn a_namespace_that_was_just_taken_keeps_its_owner() {
        let (gw, tenant, _) = build_gateway().await;
        let store = gw.compositions_handle();
        let other = OrgId(uuid::Uuid::from_u128(903));
        let wanted = NamespaceId(uuid::Uuid::from_u128(905));
        let register = |who| register_new_namespace(&store, who, wanted);
        register(tenant).await.unwrap();
        let refused = register(other).await;
        assert!(
            matches!(refused, Err(GatewayError::PreconditionFailed(_))),
            "{refused:?}"
        );
        register(tenant).await.unwrap();
        assert_eq!(store.namespace(wanted).unwrap().tenant_id, tenant);
    }

    /// Composition for a 384 MiB write must reference at least 2 chunks.
    /// Today this fails: the gateway derives a single `chunk_id` over
    /// the entire payload and creates a 1-chunk composition. With the
    /// Bug 1 fabric cap in place, any subsequent fabric round-trip
    /// (replication, cross-node read) of that single chunk fails.
    #[tokio::test]
    async fn write_above_chunk_cap_yields_multi_chunk_composition() {
        let (gw, tenant, namespace) = build_gateway().await;

        // Use a deterministic payload pattern so dedup never collapses
        // separate chunks into one (different bytes per chunk position).
        let mut data = vec![0u8; 384 * 1024 * 1024];
        for (i, b) in data.iter_mut().enumerate() {
            *b = u8::try_from(i % 251).unwrap();
        }
        let resp = gw
            .write(WriteRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                data,
                name: Some("big-object".to_owned()),
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                comp_id_override: None,
                tier: None,
                surface: WriteSurface::S3,
                continues: None,
                content_type: None,
            })
            .await
            .expect("write must succeed");

        let comps = gw.compositions.as_ref();
        let comp = comps.get(resp.composition_id).expect("composition exists");
        assert!(
            comp.chunks.len() >= 2,
            "384 MiB PUT produced a single-chunk composition; gateway is \
             not chunking large payloads. chunks.len()={}",
            comp.chunks.len(),
        );
    }

    /// ADR-059 D1: nobody could reach what is stored without a name.
    #[tokio::test]
    async fn a_write_needs_a_name() {
        let (gw, tenant, namespace) = build_gateway().await;
        let who = Requester::unidentified(tenant);
        let write = WriteRequest::new(who, namespace, b"data".to_vec());
        for refused in [
            gw.write(write.clone()).await,
            gw.write_with_forwarding(write).await,
        ] {
            assert!(matches!(refused, Err(GatewayError::InvalidArgument(_))));
        }
    }

    /// ADR-059 D7: every directory in a name is asked about at each change.
    #[tokio::test]
    async fn a_name_has_a_limit() {
        let (gw, tenant, namespace) = build_gateway().await;
        let who = Requester::unidentified(tenant);
        let longest = "a/".repeat(crate::ops::MAX_PATH_BYTES / 2 - 1) + "ab";
        let too_long = format!("{longest}c");
        let mut write = WriteRequest::new(who.clone(), namespace, b"data".to_vec());
        write.name = Some(longest.clone());
        let id = gw.write(write.clone()).await.unwrap().composition_id;
        gw.await_rights_barrier(tenant, namespace, &longest)
            .await
            .unwrap();

        write.name = Some(too_long.clone());
        let node = NodeCreate::default();
        let rename = NamedChange {
            id: uuid::Uuid::from_u128(1),
            namespace_id: namespace,
            file: id,
            name: longest,
            to: Some(too_long.clone()),
        };
        for refused in [
            gw.write(write).await.map(drop),
            gw.create_node(&who, namespace, &too_long, node)
                .await
                .map(drop),
            gw.start_multipart(&who, namespace, &too_long)
                .await
                .map(drop),
            gw.change_name(&who, rename, &Sends::default()).await,
            gw.await_rights_barrier(tenant, namespace, &too_long).await,
        ] {
            assert!(matches!(refused, Err(GatewayError::NameTooLong)));
        }
    }

    /// Bug 6 (GCP 2026-05-04): NFS READ measured exactly 5.12 s
    /// per call regardless of object size, capping NFS read
    /// throughput at <1 MB/s. The fixed timing strongly implies a
    /// hidden ~5 s waiter on the read path.
    ///
    /// This test bounds the time of `MemGateway::read` against an
    /// in-memory backend where every dependency is fast: the chunk
    /// store is in-process, no fabric, no real I/O. If the call
    /// exceeds 200 ms there's a hidden timer/sleep on the gateway
    /// read path. If it returns fast, the bug is upstream of the
    /// gateway (fabric retry budget, NFS dispatch overhead, kernel-
    /// side retransmit) and must be hunted separately.
    #[tokio::test]
    async fn read_completes_under_200ms_on_fast_in_memory_backend() {
        let (gw, tenant, namespace) = build_gateway().await;

        // 4 MiB object — within a single chunk; same shape as the GCP
        // measurement (`4 MB read: 5.12 s`).
        let mut data = vec![0u8; 4 * 1024 * 1024];
        for (i, b) in data.iter_mut().enumerate() {
            *b = u8::try_from(i % 251).unwrap();
        }
        let resp = gw
            .write(WriteRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                data: data.clone(),
                name: Some(uuid::Uuid::new_v4().to_string()),
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                comp_id_override: None,
                tier: None,
                surface: WriteSurface::S3,
                continues: None,
                content_type: None,
            })
            .await
            .unwrap();

        let start = std::time::Instant::now();
        let read = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: resp.composition_id,
                offset: 0,
                length: data.len() as u64,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .unwrap();
        let elapsed = start.elapsed();

        assert_eq!(read.data.len(), data.len());
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "gateway read of 4 MiB took {elapsed:?}; expected <200 ms on \
             a fast in-memory backend. If this fails the 5 s NFS floor \
             is on the gateway read path; if it passes the floor must \
             be upstream (chunk-cluster fabric or NFS dispatch).",
        );
    }

    fn put_req(tenant: OrgId, namespace: NamespaceId, data: Vec<u8>) -> WriteRequest {
        WriteRequest {
            who: Requester::unidentified(tenant),
            namespace_id: namespace,
            data,
            name: Some(uuid::Uuid::new_v4().to_string()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,
            comp_id_override: None,
            tier: None,
            surface: WriteSurface::S3,
            continues: None,
            content_type: None,
        }
    }

    /// GH #109 — a gateway without the system master key refuses writes
    /// (inline and chunked) with the typed `ServiceUnavailable`, and
    /// serves once the key is installed. No stand-in key is ever used.
    #[tokio::test]
    async fn keyless_gateway_refuses_until_the_master_key_is_installed() {
        let tenant = OrgId(uuid::Uuid::from_u128(920));
        let namespace = NamespaceId(uuid::Uuid::from_u128(921));
        let gw = InMemoryGateway::new_keyless(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
        );
        let who = Requester::unidentified(tenant);
        gw.make(&who, namespace, "b").await.unwrap();
        assert!(!gw.has_master_key());
        for size in [16usize, 2 * 1024 * 1024] {
            let err = gw
                .write(put_req(tenant, namespace, vec![7u8; size]))
                .await
                .expect_err("a keyless gateway accepted a write");
            assert!(
                matches!(err, GatewayError::ServiceUnavailable(_)),
                "{size}-byte write: expected ServiceUnavailable, got {err:?}"
            );
        }

        gw.install_master_key(SystemMasterKey::new([0xCD; 32], KeyEpoch(1)));
        assert!(gw.has_master_key());
        // GH #332: the master key alone is not enough; no tenant keys, no
        // write.
        let err = gw
            .write(put_req(tenant, namespace, vec![7u8; 16]))
            .await
            .expect_err("a gateway without tenant keys accepted a write");
        assert!(
            matches!(err, GatewayError::ServiceUnavailable(_)),
            "{err:?}"
        );
        let slot = gw.master_key_slot();
        let gw = gw.with_tenant_keys(Arc::new(crate::tenant_key_cache::TenantKeyCache::new(
            Arc::new(crate::tenant_key_cache::InProcessTenantKeys::default()),
            Arc::new(move || slot.load_full()),
            crate::tenant_key_cache::DEFAULT_TTL,
        )));
        let data = vec![9u8; 2 * 1024 * 1024];
        let resp = gw
            .write(put_req(tenant, namespace, data.clone()))
            .await
            .unwrap();
        let read = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: resp.composition_id,
                offset: 0,
                length: data.len() as u64,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .unwrap();
        assert_eq!(read.data, data);
    }

    /// A multi-chunk composition must round-trip through `read` with
    /// the same plaintext as the original PUT.
    #[tokio::test]
    async fn write_then_read_round_trips_multi_chunk_composition() {
        let (gw, tenant, namespace) = build_gateway().await;

        let mut data = vec![0u8; 96 * 1024 * 1024];
        for (i, b) in data.iter_mut().enumerate() {
            *b = u8::try_from((i * 17 + 3) % 251).unwrap();
        }
        let original = data.clone();
        let resp = gw
            .write(WriteRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                data,
                name: Some(uuid::Uuid::new_v4().to_string()),
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                comp_id_override: None,
                tier: None,
                surface: WriteSurface::S3,
                continues: None,
                content_type: None,
            })
            .await
            .unwrap();

        let read = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: resp.composition_id,
                offset: 0,
                length: original.len() as u64,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .unwrap();

        assert_eq!(
            read.data.len(),
            original.len(),
            "round-trip length mismatch",
        );
        assert_eq!(read.data, original, "round-trip bytes diverged");
    }

    /// Range read against a multi-chunk composition must return the
    /// same bytes the offset/length specify, regardless of which
    /// chunks they land in. Pre-2026-05-07 the read path
    /// reconstructed the full plaintext before slicing, masking any
    /// chunk-boundary bug with a copy-then-slice. The range-aware
    /// path computes the chunk window directly from `MAX_PLAINTEXT_PER_CHUNK`,
    /// so a math error would surface as garbage bytes here.
    #[tokio::test]
    async fn range_read_within_first_chunk() {
        let (gw, tenant, namespace) = build_gateway().await;
        let mut data = vec![0u8; 96 * 1024 * 1024];
        for (i, b) in data.iter_mut().enumerate() {
            *b = u8::try_from((i * 17 + 3) % 251).unwrap();
        }
        let resp = gw
            .write(WriteRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                data: data.clone(),
                name: Some(uuid::Uuid::new_v4().to_string()),
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                comp_id_override: None,
                tier: None,
                surface: WriteSurface::S3,
                continues: None,
                content_type: None,
            })
            .await
            .unwrap();

        // 1 MiB read at offset 1 MiB — entirely inside chunk 0.
        let read = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: resp.composition_id,
                offset: 1024 * 1024,
                length: 1024 * 1024,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .unwrap();
        assert_eq!(read.data, data[1024 * 1024..2 * 1024 * 1024]);
        assert!(!read.eof);
    }

    /// Range read that straddles a 64 MiB chunk boundary must stitch
    /// the slices from the two chunks correctly. The first 1 MiB
    /// comes from the tail of chunk 0; the second from the head of
    /// chunk 1.
    #[tokio::test]
    async fn range_read_across_chunk_boundary() {
        let (gw, tenant, namespace) = build_gateway().await;
        let mut data = vec![0u8; 96 * 1024 * 1024];
        for (i, b) in data.iter_mut().enumerate() {
            *b = u8::try_from((i * 17 + 3) % 251).unwrap();
        }
        let resp = gw
            .write(WriteRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                data: data.clone(),
                name: Some(uuid::Uuid::new_v4().to_string()),
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                comp_id_override: None,
                tier: None,
                surface: WriteSurface::S3,
                continues: None,
                content_type: None,
            })
            .await
            .unwrap();

        // 2 MiB read centered on the chunk-0/chunk-1 boundary
        // (64 MiB - 1 MiB through 64 MiB + 1 MiB).
        let chunk = MAX_PLAINTEXT_PER_CHUNK;
        let read = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: resp.composition_id,
                offset: u64::try_from(chunk - 1024 * 1024).unwrap(),
                length: 2 * 1024 * 1024,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .unwrap();
        let lo = chunk - 1024 * 1024;
        let hi = lo + 2 * 1024 * 1024;
        assert_eq!(read.data, data[lo..hi]);
        assert!(!read.eof);
    }

    /// Range read entirely past the first chunk exercises the
    /// pre-fix cache-thrash hot path — pre-2026-05-07 it always
    /// touched chunk 0 even when the requested range was inside
    /// chunk 1. The new path must skip chunk 0 entirely; we verify
    /// the bytes match (correctness) and rely on perf to confirm
    /// the skip empirically.
    #[tokio::test]
    async fn range_read_inside_later_chunk_only() {
        let (gw, tenant, namespace) = build_gateway().await;
        let mut data = vec![0u8; 96 * 1024 * 1024];
        for (i, b) in data.iter_mut().enumerate() {
            *b = u8::try_from((i * 17 + 3) % 251).unwrap();
        }
        let resp = gw
            .write(WriteRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                data: data.clone(),
                name: Some(uuid::Uuid::new_v4().to_string()),
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                comp_id_override: None,
                tier: None,
                surface: WriteSurface::S3,
                continues: None,
                content_type: None,
            })
            .await
            .unwrap();

        let chunk = MAX_PLAINTEXT_PER_CHUNK;
        let read = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: resp.composition_id,
                offset: u64::try_from(chunk + 4 * 1024 * 1024).unwrap(),
                length: 1024 * 1024,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .unwrap();
        let lo = chunk + 4 * 1024 * 1024;
        let hi = lo + 1024 * 1024;
        assert_eq!(read.data, data[lo..hi]);
    }

    /// Read at offset == comp.size returns empty + EOF.
    #[tokio::test]
    async fn read_at_eof_returns_empty() {
        let (gw, tenant, namespace) = build_gateway().await;
        let data = vec![0x55u8; 1024 * 1024];
        let resp = gw
            .write(WriteRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                data: data.clone(),
                name: Some(uuid::Uuid::new_v4().to_string()),
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                comp_id_override: None,
                tier: None,
                surface: WriteSurface::S3,
                continues: None,
                content_type: None,
            })
            .await
            .unwrap();

        let read = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: resp.composition_id,
                offset: data.len() as u64,
                length: 4096,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .unwrap();
        assert_eq!(read.data, [] as [u8; 0]);
        assert!(read.eof);
    }

    /// Zero-length read inside the file returns empty without
    /// touching any chunk.
    #[tokio::test]
    async fn zero_length_read_inside_file_returns_empty() {
        let (gw, tenant, namespace) = build_gateway().await;
        let data = vec![0x77u8; 1024 * 1024];
        let resp = gw
            .write(WriteRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                data: data.clone(),
                name: Some(uuid::Uuid::new_v4().to_string()),
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                comp_id_override: None,
                tier: None,
                surface: WriteSurface::S3,
                continues: None,
                content_type: None,
            })
            .await
            .unwrap();

        let read = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: resp.composition_id,
                offset: 0,
                length: 0,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .unwrap();
        assert_eq!(read.data, [] as [u8; 0]);
        assert!(!read.eof); // start (0) < comp.size, so not at EOF
    }

    /// A read that asks for more bytes than the file holds returns
    /// only the bytes that exist plus EOF=true.
    #[tokio::test]
    async fn over_read_truncates_to_eof() {
        let (gw, tenant, namespace) = build_gateway().await;
        let data = vec![0x33u8; 100 * 1024];
        let resp = gw
            .write(WriteRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                data: data.clone(),
                name: Some(uuid::Uuid::new_v4().to_string()),
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                comp_id_override: None,
                tier: None,
                surface: WriteSurface::S3,
                continues: None,
                content_type: None,
            })
            .await
            .unwrap();

        let read = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: resp.composition_id,
                offset: 50 * 1024,
                length: 1024 * 1024, // way more than the remaining 50 KiB,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .unwrap();
        assert_eq!(read.data.len(), 50 * 1024);
        assert!(read.eof);
        assert!(read.data.iter().all(|&b| b == 0x33));
    }

    /// I-T1, ADR-058 D6 (D35): an upload is its tenant's, in its namespace. To
    /// anybody else there is none, whatever id they show.
    #[tokio::test]
    async fn an_upload_is_only_there_for_its_tenant_and_in_its_namespace() {
        let (gw, tenant, namespace) = build_gateway().await;
        let stranger = OrgId(uuid::Uuid::from_u128(0xBAD));
        let refused = gw
            .start_multipart(&Requester::unidentified(stranger), namespace, "obj")
            .await;
        assert!(matches!(refused, Err(GatewayError::NamespaceNotFound(_))));

        let upload = gw
            .start_multipart(&Requester::unidentified(tenant), namespace, "obj")
            .await
            .expect("start");
        gw.upload_part(&upload, 1, b"mine").await.expect("part");
        let not_theirs = Upload {
            who: Requester::unidentified(stranger),
            ..upload.clone()
        };
        let not_there = Upload {
            namespace_id: kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(0xBAD)),
            ..upload.clone()
        };
        for other in [not_theirs, not_there] {
            let part = gw.upload_part(&other, 1, b"theirs").await.map(drop);
            let done = gw.complete_multipart(&other, None).await.map(drop);
            let gone = gw.abort_multipart(&other).await;
            for refused in [part, done, gone] {
                assert!(
                    matches!(refused, Err(GatewayError::NotFound(_))),
                    "{refused:?}"
                );
            }
        }

        let made = gw.complete_multipart(&upload, None).await.expect("done");
        let read = ReadRequest {
            who: Requester::unidentified(tenant),
            namespace_id: namespace,
            composition_id: made,
            offset: 0,
            length: 100,
            surface: crate::ops::ReadSurface::Object,
        };
        assert_eq!(gw.read(read).await.expect("read").data, b"mine");
    }

    /// Regression pin for the 2026-05-15 Group IV data-corruption
    /// finding: S3 multipart parts are stored 1:1 with chunks but
    /// have arbitrary sizes, so the read path's `i × MAX_PLAINTEXT_PER_CHUNK`
    /// offset math (correct for the regular write-grid) silently
    /// truncated the response to chunk 0's plaintext. The fix wires
    /// `chunk_plaintext_lens` through `complete_multipart` and reads
    /// it back in the read path. This test concatenates 3 × 11-byte
    /// parts and asserts the full 33-byte body comes back.
    #[tokio::test]
    async fn multipart_complete_then_read_returns_concatenated_parts() {
        let (gw, tenant, namespace) = build_gateway().await;

        let upload_id = gw
            .start_multipart_internal(&Requester::unidentified(tenant), namespace, "obj")
            .await
            .expect("start_multipart");

        let parts: [&[u8]; 3] = [b"alpha-bravo", b"-charlie--d", b"-elta--echo"];
        for (i, payload) in parts.iter().enumerate() {
            let pn = u32::try_from(i + 1).unwrap();
            gw.upload_part_internal(&upload_id, pn, payload)
                .await
                .expect("upload_part");
        }

        let comp_id = gw
            .complete_multipart_internal(&upload_id, Some("obj"))
            .await
            .expect("complete_multipart");

        let comp = gw.compositions.get(comp_id).expect("composition");
        assert_eq!(comp.chunks.len(), 3, "one chunk per part");
        assert_eq!(comp.chunk_plaintext_lens, vec![11, 11, 11]);
        assert_eq!(comp.size, 33);

        // Read full body: must return all 33 bytes in part order.
        let expected: Vec<u8> = parts.iter().flat_map(|p| p.iter().copied()).collect();
        let read = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: comp_id,
                offset: 0,
                length: comp.size,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .expect("read");
        assert_eq!(
            read.data, expected,
            "multipart GET truncated or reordered — pre-fix would return only part 1 (11 bytes)",
        );

        // Range across part boundary: bytes 8..15 must include the
        // tail of part 1 + head of part 2.
        let range = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: comp_id,
                offset: 8,
                length: 7,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .expect("range read");
        assert_eq!(range.data, expected[8..15]);

        // Range entirely inside part 3: bytes 25..33.
        let tail = gw
            .read(crate::ops::ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: comp_id,
                offset: 25,
                length: 8,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .expect("tail read");
        assert_eq!(tail.data, expected[25..33]);
    }
}

/// Pin the GET/PUT phase-duration histograms (`kiseki_gateway_*_
/// phase_duration_seconds`). These were added after the 2026-05-04
/// GCP perf cluster left us blind on read-path latency: end-to-end
/// duration alone could not separate composition lookup from chunk
/// fetch from decrypt. Without observation, the histograms would
/// register but never tick — exactly the trap that
/// `gateway_request_duration` fell into until the same run.
/// Inline ack-path tests: the decrypt-cache insert replaced the
/// synchronous `small_store.put` on the PUT ack path (the durable
/// copy rides the delta; replicas — leader included — write it on
/// SM apply). These pin the three behaviors that matter:
/// read-your-writes pre-apply via the cache, the TTL=0 fallback to
/// the synchronous put, and duplicate-content idempotency.
#[cfg(test)]
mod inline_ack_path_tests {
    use super::*;
    use crate::ops::{ReadRequest, WriteRequest, WriteSurface};
    use kiseki_chunk::store::ChunkStore;
    use kiseki_common::ids::{NamespaceId, OrgId};
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_crypto::keys::SystemMasterKey;

    /// In-memory [`InlineStore`] double that records every put, so
    /// tests can assert whether the ack path wrote synchronously.
    #[derive(Default)]
    struct MemInlineStore {
        map: parking_lot::Mutex<
            std::collections::HashMap<kiseki_common::inline_store::InlineKey, Vec<u8>>,
        >,
        full: std::sync::atomic::AtomicBool,
    }

    impl MemInlineStore {
        fn len(&self) -> usize {
            self.map.lock().len()
        }
    }

    impl kiseki_common::inline_store::InlineStore for MemInlineStore {
        fn put(
            &self,
            key: &kiseki_common::inline_store::InlineKey,
            data: &[u8],
        ) -> std::io::Result<bool> {
            if self.full.load(Ordering::SeqCst) {
                return Err(std::io::ErrorKind::StorageFull.into());
            }
            Ok(self.map.lock().insert(*key, data.to_vec()).is_none())
        }
        fn get(
            &self,
            key: &kiseki_common::inline_store::InlineKey,
        ) -> std::io::Result<Option<Vec<u8>>> {
            Ok(self.map.lock().get(key).cloned())
        }
        fn delete(&self, key: &kiseki_common::inline_store::InlineKey) -> std::io::Result<bool> {
            Ok(self.map.lock().remove(key).is_some())
        }
    }

    /// Gateway with the inline tier wired (threshold 4 KiB) and the
    /// decrypt cache pinned to `ttl` — pinned directly (not via
    /// `KISEKI_DECRYPT_CACHE_TTL_MS`) so parallel tests can't race
    /// on process-shared env.
    async fn build_gateway(
        ttl: std::time::Duration,
    ) -> (InMemoryGateway, Arc<MemInlineStore>, OrgId, NamespaceId) {
        let tenant = OrgId(uuid::Uuid::from_u128(910));
        let namespace = NamespaceId(uuid::Uuid::from_u128(911));
        let store = Arc::new(MemInlineStore::default());
        let gw = InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0xDD; 32], KeyEpoch(1)),
        )
        .with_inline_threshold(4096, Arc::clone(&store) as _);
        *gw.decrypt_cache.lock() = DecryptCache::new(ttl);
        let who = Requester::unidentified(tenant);
        gw.make(&who, namespace, "b").await.unwrap();
        (gw, store, tenant, namespace)
    }

    fn write_req(tenant: OrgId, namespace: NamespaceId, data: Vec<u8>, name: &str) -> WriteRequest {
        WriteRequest {
            who: Requester::unidentified(tenant),
            namespace_id: namespace,
            data,
            name: Some(name.to_owned()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,
            comp_id_override: None,
            tier: None,
            surface: WriteSurface::S3,
            continues: None,
            content_type: None,
        }
    }

    async fn read_back(
        gw: &InMemoryGateway,
        tenant: OrgId,
        namespace: NamespaceId,
        comp_id: kiseki_common::ids::CompositionId,
        len: u64,
    ) -> Vec<u8> {
        gw.read(ReadRequest {
            who: Requester::unidentified(tenant),
            namespace_id: namespace,
            composition_id: comp_id,
            offset: 0,
            length: len,
            surface: crate::ops::ReadSurface::Object,
        })
        .await
        .expect("read must succeed")
        .data
    }

    /// Cache enabled: the ack path must NOT put to the small store
    /// (durability rides the delta), yet an immediate GET round-trips
    /// — which can only come from the decrypt cache, since neither
    /// the small store nor the chunk store hold the bytes pre-apply.
    #[tokio::test]
    async fn inline_put_serves_get_from_cache_without_small_store_entry() {
        let (gw, store, tenant, namespace) =
            build_gateway(std::time::Duration::from_secs(30)).await;

        let payload = vec![0x5Au8; 1024];
        let resp = gw
            .write(write_req(tenant, namespace, payload.clone(), "cached"))
            .await
            .expect("inline write must succeed");

        assert_eq!(
            store.len(),
            0,
            "ack path must not write the small store synchronously \
             (the durable copy rides the delta to the SM apply)",
        );
        let got = read_back(&gw, tenant, namespace, resp.composition_id, 1024).await;
        assert_eq!(
            got, payload,
            "pre-apply GET must be served by the decrypt cache"
        );
    }

    /// TTL=0 disables the cache (`insert` no-ops), so the ack path
    /// must keep the legacy synchronous `small_store.put` — otherwise
    /// every async-ack inline PUT has a read-your-writes hole until
    /// the SM apply lands.
    #[tokio::test]
    async fn ttl_zero_falls_back_to_synchronous_small_store_put() {
        let (gw, store, tenant, namespace) = build_gateway(std::time::Duration::ZERO).await;

        let payload = vec![0xA5u8; 1024];
        let resp = gw
            .write(write_req(tenant, namespace, payload.clone(), "uncached"))
            .await
            .expect("inline write must succeed");

        assert_eq!(
            store.len(),
            1,
            "with the decrypt cache disabled the small store must \
             hold the envelope right after PUT",
        );
        let got = read_back(&gw, tenant, namespace, resp.composition_id, 1024).await;
        assert_eq!(
            got, payload,
            "GET must resolve via the small-store inline hit"
        );
    }

    /// Nobody can tell what rights count.
    struct NotKnown;

    #[async_trait::async_trait]
    impl rights::RightsSource for NotKnown {
        async fn namespace(
            &self,
            _: OrgId,
            _: NamespaceId,
            _: std::time::Duration,
        ) -> Result<rights::NamespaceNow, rights::RightsUnavailable> {
            Err(rights::RightsUnavailable)
        }

        async fn new_namespace(
            &self,
            _: &Requester,
        ) -> Result<rights::MayMake, rights::RightsUnavailable> {
            Err(rights::RightsUnavailable)
        }
    }

    /// A write that may not be made leaves nothing in the small store: nothing would
    /// take it out again.
    #[tokio::test]
    async fn a_refused_put_leaves_nothing_in_the_small_store() {
        let (gw, store, tenant, namespace) = build_gateway(std::time::Duration::ZERO).await;
        gw.set_rights_source(Arc::new(NotKnown));
        let put = gw.write(write_req(tenant, namespace, vec![1; 1024], "f"));
        let refused = put.await;
        assert!(matches!(refused, Err(GatewayError::ServiceUnavailable(_))));
        assert_eq!(store.len(), 0);
    }

    /// ADR-030: what the small tier has no room for goes to the chunk tier.
    #[tokio::test]
    async fn a_full_small_store_sends_an_inline_put_to_the_chunks() {
        let (gw, store, tenant, namespace) = build_gateway(std::time::Duration::ZERO).await;
        store.full.store(true, Ordering::SeqCst);
        let payload = vec![0xA5u8; 1024];
        let put = gw.write(write_req(tenant, namespace, payload.clone(), "f"));
        let id = put.await.unwrap().composition_id;
        let chunk = gw.compositions.get(id).unwrap().chunks[0].chunk_id;
        assert_eq!(gw.chunks.refcount(&chunk).await.unwrap(), 1);
        assert_eq!(read_back(&gw, tenant, namespace, id, 1024).await, payload);
    }

    /// I-C2: each object that is stored has its own reference on a chunk that they share.
    #[tokio::test]
    async fn the_same_content_twice_has_two_references() {
        let (gw, _, tenant, namespace) = build_gateway(std::time::Duration::ZERO).await;
        for (name, count) in [("a", 1), ("b", 2)] {
            let put = gw.write(write_req(tenant, namespace, vec![7; 8192], name));
            let id = put.await.unwrap().composition_id;
            let chunk = gw.compositions.get(id).unwrap().chunks[0].chunk_id;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert_eq!(gw.chunks.refcount(&chunk).await.unwrap(), count);
        }
    }

    /// Duplicate-content PUT stays idempotent: the second insert is a
    /// dup-keep no-op in the cache, both compositions resolve, and
    /// the small store stays untouched.
    #[tokio::test]
    async fn duplicate_content_inline_put_is_idempotent() {
        let (gw, store, tenant, namespace) =
            build_gateway(std::time::Duration::from_secs(30)).await;

        let payload = vec![0x3Cu8; 512];
        let first = gw
            .write(write_req(tenant, namespace, payload.clone(), "dup-a"))
            .await
            .expect("first write must succeed");
        let second = gw
            .write(write_req(tenant, namespace, payload.clone(), "dup-b"))
            .await
            .expect("duplicate-content write must succeed");

        assert_ne!(
            first.composition_id, second.composition_id,
            "each PUT mints its own composition",
        );
        assert_eq!(store.len(), 0, "neither PUT may write the small store");
        let got_a = read_back(&gw, tenant, namespace, first.composition_id, 512).await;
        let got_b = read_back(&gw, tenant, namespace, second.composition_id, 512).await;
        assert_eq!(got_a, payload);
        assert_eq!(got_b, payload);
    }
}

#[cfg(test)]
mod phase_duration_tests {
    use super::*;
    use crate::ops::{ReadRequest, WriteRequest, WriteSurface};
    use kiseki_chunk::store::ChunkStore;
    use kiseki_common::ids::{NamespaceId, OrgId};
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_crypto::keys::SystemMasterKey;
    use prometheus::{HistogramOpts, HistogramVec};

    fn make_phase_histogram(name: &str) -> Arc<HistogramVec> {
        Arc::new(
            HistogramVec::new(
                HistogramOpts::new(name, "test").buckets(vec![0.0001, 0.001, 0.01, 0.1, 1.0]),
                &["phase"],
            )
            .unwrap(),
        )
    }

    /// A round-trip PUT then GET must move every phase histogram
    /// for both `get` and `put` above zero observations. If any
    /// label stays at 0 after a successful round-trip, the
    /// observation is missing at that phase boundary and an
    /// operator scraping `/metrics` would still be flying blind.
    #[tokio::test(flavor = "multi_thread")]
    async fn put_then_get_observes_every_phase() {
        let tenant = OrgId(uuid::Uuid::from_u128(0xC0DE_C0DE));
        let namespace = NamespaceId(uuid::Uuid::from_u128(0xBEEF_BEEF));
        let gw = InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0xAA; 32], KeyEpoch(1)),
        );
        let who = Requester::unidentified(tenant);
        gw.make(&who, namespace, "b").await.unwrap();

        let get_phase = make_phase_histogram("kiseki_gateway_get_phase_duration_seconds_test");
        let put_phase = make_phase_histogram("kiseki_gateway_put_phase_duration_seconds_test");
        gw.set_phase_duration_metrics(Arc::clone(&get_phase), Arc::clone(&put_phase));

        // PUT.
        let payload = vec![0x42u8; 1024];
        let resp = gw
            .write(WriteRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                data: payload.clone(),
                name: Some("phase-test".to_owned()),
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                comp_id_override: None,
                tier: None,
                surface: WriteSurface::S3,
                continues: None,
                content_type: None,
            })
            .await
            .expect("write must succeed");

        // GET.
        let _ = gw
            .read(ReadRequest {
                who: Requester::unidentified(tenant),
                namespace_id: namespace,
                composition_id: resp.composition_id,
                offset: 0,
                length: payload.len() as u64,
                surface: crate::ops::ReadSurface::Object,
            })
            .await
            .expect("read must succeed");

        for phase in ["encrypt", "chunk_write", "composition_record"] {
            let count = put_phase.with_label_values(&[phase]).get_sample_count();
            assert!(
                count >= 1,
                "kiseki_gateway_put_phase_duration_seconds{{phase={phase}}} \
                 must observe at least one sample after a PUT (got {count})",
            );
        }
        for phase in ["composition_lookup", "chunk_fetch", "decrypt"] {
            let count = get_phase.with_label_values(&[phase]).get_sample_count();
            assert!(
                count >= 1,
                "kiseki_gateway_get_phase_duration_seconds{{phase={phase}}} \
                 must observe at least one sample after a GET (got {count})",
            );
        }
    }
}
