//! ADR-047 `LeaderSink` — the `IntentSync` auxiliary RPC.
//!
//! The committer core ([`crate::shard_committer`]) defines the abstract
//! [`PeerIntentGatherer`](crate::shard_committer::PeerIntentGatherer) seam: a
//! new leader gathers each peer's full pending set for **election
//! intent-recovery** (gate-1 O2). This module is the *RPC* half — the concrete
//! transport that rides the ADR-041 multiplexed Raft listener's auxiliary
//! tag mechanism (`RegistryHandle::register_aux` /
//! [`DispatchOutcome::UnknownTag`](kiseki_raft::tcp_transport::DispatchOutcome)):
//!
//! - The **server** side ([`build_intent_dispatcher`]) is an aux
//!   [`ShardDispatch`](kiseki_raft::tcp_transport::ShardDispatch) closure over
//!   a shard's [`IntentStore`]. It answers the two intent tags
//!   ([`INTENT_GATHER_PENDING_TAG`] for recovery, [`INTENT_PUT_TAG`] for the
//!   producer fan) and falls through (`UnknownTag`) for everything else, so a
//!   peer can serve its intent state without the Raft path ever touching it.
//! - The **client** side ([`TransportIntentGatherer`]) implements
//!   [`PeerIntentGatherer`](crate::shard_committer::PeerIntentGatherer) by
//!   fanning [`INTENT_GATHER_PENDING_TAG`] out to the shard's voter peers over
//!   [`rpc_call_aux`](kiseki_raft::tcp_transport::rpc_call_aux) — the
//!   request_id-multiplexed aux transport (GH #228 PR-1c), so N
//!   concurrent intent RPCs share one pooled connection instead of one
//!   connection each.
//!
//! **`LeaderSink`: no steady-state gossip.** The old `next_pending` watermark
//! gather is GONE — under `LeaderSink` the leader incorporates from its own store
//! (the fan includes the leader) with no peer consultation. Only the recovery
//! gather and the producer fan survive.
//!
//! # Wire encoding
//! Both tags ride postcard (the transport's codec). `gather_pending` cannot
//! postcard a [`WriteIntent`] directly — its `append` is not serde — so each
//! intent is reshaped into a [`WireIntent`] whose `append` is carried as its
//! prost proto bytes (`append_chunk_and_delta_request_to_proto(..).encode_to_vec()`),
//! exactly the byte form [`crate::intent::FjallIntentStore`] persists. The
//! response is `postcard(Vec<WireIntent>)`. The proto round-trip preserves the
//! append exactly (`chunk_refs` / payload / operation / `new_chunks`), pinned
//! by the round-trip test.

use std::sync::Arc;

use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use kiseki_common::ids::{NodeId, ShardId};
use kiseki_common::time::HybridLogicalClock;
use kiseki_proto::v1::AppendChunkAndDeltaRequest as ProtoChunkAppendReq;
use prost::Message;
use serde::{Deserialize, Serialize};

use kiseki_raft::tcp_transport::{rpc_call_aux, DispatchOutcome, ShardDispatch};
use kiseki_raft::VoterChanges;
use openraft::alias::LogIdOf;

use crate::error::LogError;
use crate::fence::{FenceOrder, FenceStamp};
use crate::grpc::{append_chunk_and_delta_request_to_proto, proto_to_append_chunk_and_delta};
use crate::intent::{IntentError, IntentStore, PerspectiveSeq, WriteIntent};
use crate::pins::{PinAnswer, PinCall};
use crate::raft::types::LogTypeConfig as C;
use crate::raft_shard_store::{LeaseCall, LeaseSaid};
use crate::round::Views;
use crate::shard_committer::{Ask, PeerIntentGatherer};
use crate::voter::VoterView;

/// Aux tag: "your view of this shard's intents, and first promise this floor"
/// (ADR-047 R3-2). The request is the floor or nothing, the answer a
/// [`VoterView`]. MUST NOT collide with the Raft tags
/// (`append_entries` / `vote` / `full_snapshot`).
///
/// Wire-compat coupling: `kiseki_raft::transport_metrics::op::INTENT_GATHER_PENDING`
/// MUST equal this string verbatim (the asserts in the tests below catch drift).
pub const INTENT_GATHER_PENDING_TAG: &str = "intent_gather_pending";

/// Aux tag: "your loss with this number is made good" (ADR-047 R3-3). The
/// answer says whether the voter has noted it.
///
/// Wire-compat coupling: `kiseki_raft::transport_metrics::op::INTENT_RESTORED`
/// MUST equal this string verbatim.
pub const INTENT_RESTORED_TAG: &str = "intent_restored";

/// Aux tag: "durably record this fanned intent on your local store" — the
/// quorum intent-write the producer fans to a shard's voter peers BEFORE the
/// gateway fast-acks (ADR-047 phase 5c, the no-loss floor I-L2/I-CS1). MUST
/// NOT collide with the Raft tags or the other intent tags.
///
/// Wire-compat coupling: `kiseki_raft::transport_metrics::op::INTENT_PUT`
/// MUST equal this string verbatim (the asserts in the tests below catch drift).
pub const INTENT_PUT_TAG: &str = "intent_put";

/// Test-only fault injection: when set, this node refuses every incoming
/// `intent_put` batch (one `false` per intent), so the producer counts no
/// ack from it. Process-wide, mirroring the fabric's
/// `set_fabric_deny_incoming`; the server exposes it only behind its test
/// knobs (`POST /admin/test/intent/deny-incoming/{0|1}`). Lets a scenario
/// starve the intent quorum (I-CS1) while the chunk fabric stays open.
static INTENT_PUT_DENY_INCOMING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set or clear [`INTENT_PUT_DENY_INCOMING`].
pub fn set_intent_put_deny_incoming(deny: bool) {
    INTENT_PUT_DENY_INCOMING.store(deny, std::sync::atomic::Ordering::Relaxed);
}

/// Aux tag: "your node-local reported consumer positions for this shard"
/// (P3 delta pruning, I-L4). The shard leader's watermark-advance round
/// gathers these from every voter and proposes `min` over the `hydrator`
/// positions as ONE replicated `AdvanceWatermark` — so the SM prune can
/// never outrun the slowest node's hydrator. Read-only: request body is
/// `()`, response is `postcard(Vec<(String, u64)>)`. MUST NOT collide
/// with the Raft tags or the intent tags.
///
/// Wire-compat coupling: `kiseki_raft::transport_metrics::op::CONSUMER_POSITIONS`
/// MUST equal this string verbatim (the asserts in the tests below catch drift).
pub const CONSUMER_POSITIONS_TAG: &str = "consumer_positions";

/// ADR-040 §D6.2 aux tag: one page of a shard base. The bytes are opaque
/// here; `kiseki-composition` defines them, since this crate cannot name
/// composition types. A node with no source registered answers
/// `NotServed`, which the caller treats as "this peer cannot serve".
pub const SHARD_BASE_PAGE_TAG: &str = "shard_base_page";

/// I-V3 aux tag: the POSIX read barrier. A follower serving a POSIX read
/// asks the shard leader for the delta position its store must have
/// applied before the read may be answered. Request `()`, response
/// `postcard(u64)`; a leader that cannot give one (not leader, recovery
/// not done, drain timed out, `ReadIndex` failed) answers `NotServed`.
///
/// Wire-compat coupling: `kiseki_raft::transport_metrics::op::READ_BARRIER`
/// MUST equal this string verbatim.
pub const READ_BARRIER_TAG: &str = "read_barrier";

/// I-V3 (adversary F2) aux tag: seal this replica's intent store against
/// new acks, then return its pending set, as [`INTENT_GATHER_PENDING_TAG`]
/// does. Sent by the shard leader before it removes this voter. Request
/// a [`FenceStamp`], or nothing from a leader of an older version; response a
/// [`VoterView`]. A store that cannot be
/// sealed answers `NotServed`, and a peer that predates the tag answers
/// `UnknownTag`, so the voter is not removed.
///
/// Wire-compat coupling:
/// `kiseki_raft::transport_metrics::op::INTENT_SEAL_AND_GATHER` MUST equal
/// this string verbatim.
pub const INTENT_SEAL_AND_GATHER_TAG: &str = "intent_seal_and_gather";

/// Ask a voter to fence another one that does not answer, or to lift such a
/// fence (ADR-047 R3-9). The request is a [`FenceOrder`]; the answer says
/// whether it is noted.
///
/// `kiseki_raft::transport_metrics::op::INTENT_FENCE` MUST equal this.
pub const INTENT_FENCE_TAG: &str = "intent_fence";

/// Tell a sealed voter that it stays: it may acknowledge again (ADR-047 R3-9).
/// The request is a [`FenceStamp`]; the answer says whether the seal is lifted.
///
/// `kiseki_raft::transport_metrics::op::INTENT_LIFT_SEAL` MUST equal this.
pub const INTENT_LIFT_SEAL_TAG: &str = "intent_lift_seal";

/// I-CS2 aux tag: an object read whose node's confirmation is older than
/// its staleness bound asks the shard leader for a tip confirmed by
/// openraft `ReadIndex`. Unlike [`READ_BARRIER_TAG`] it runs no recovery
/// round and drains no intents: I-CS2 bounds the log, not pending intents.
/// Request `()`, response `postcard(u64)`; a node that cannot confirm one
/// (not leader, `ReadIndex` failed) answers `NotServed`.
///
/// Wire-compat coupling: `kiseki_raft::transport_metrics::op::READ_INDEX`
/// MUST equal this string verbatim.
pub const READ_INDEX_TAG: &str = "read_index";

/// The rights barrier (ADR-059 D7): the position that has every change about
/// these keys that was acknowledged before the call. As [`READ_BARRIER_TAG`],
/// but it waits only for pending intents about one of them. The request is the
/// `hashed_key`s; the answer is the position, or `None` if the shard does not
/// have one of them now. A node that cannot tell answers `NotServed`.
///
/// `kiseki_raft::transport_metrics::op::RIGHTS_BARRIER` MUST equal this.
pub const RIGHTS_BARRIER_TAG: &str = "rights_barrier";

/// How many keys one [`RIGHTS_BARRIER_TAG`] request may ask about. The gateway
/// takes no name with more directories in it.
pub const RIGHTS_BARRIER_MAX_KEYS: usize = 4096;

/// As [`INTENT_GATHER_PENDING_TAG`] without a promise, for what is pending
/// about the `hashed_key`s in the request: the leader's half of the rights
/// barrier asks the voters this.
///
/// `kiseki_raft::transport_metrics::op::INTENT_GATHER_ABOUT` MUST equal this.
pub const INTENT_GATHER_ABOUT_TAG: &str = "intent_gather_about";

/// Ask the shard's leader to let the log decide on a sequence that nobody will
/// send again (ADR-047 R3-6). The request is a [`PerspectiveSeq`]; the answer
/// says whether the leader has noted it.
///
/// `kiseki_raft::transport_metrics::op::INTENT_GIVE_UP` MUST equal this.
pub const INTENT_GIVE_UP_TAG: &str = "intent_give_up";

/// Read pins (ADR-060): the request is a [`PinCall`], the answer a [`PinAnswer`]. A node that
/// cannot tell answers `NotServed`.
///
/// `kiseki_raft::transport_metrics::op::READ_PINS` MUST equal this.
pub const READ_PINS_TAG: &str = "read_pins";

/// Serves one [`READ_PINS_TAG`] request on this node.
pub type PinsFn =
    Arc<dyn Fn(PinCall) -> BoxFuture<'static, Result<PinAnswer, LogError>> + Send + Sync>;

/// Leases on files (ADR-042 §9.1): the request is a [`LeaseCall`], the answer a [`LeaseSaid`].
/// A node that cannot tell answers `ParseError`.
///
/// `kiseki_raft::transport_metrics::op::LEASES` MUST equal this.
pub const LEASES_TAG: &str = "leases";

/// Serves one [`LEASES_TAG`] request on this node.
pub type LeasesFn =
    Arc<dyn Fn(LeaseCall) -> BoxFuture<'static, Result<LeaseSaid, LogError>> + Send + Sync>;

/// Serves one [`READ_BARRIER_TAG`] request on this node: the barrier
/// position, or `None` when this node cannot give one.
pub type ReadBarrierFn = Arc<dyn Fn() -> BoxFuture<'static, Option<u64>> + Send + Sync>;

/// Serves one [`RIGHTS_BARRIER_TAG`] request on this node.
pub type RightsBarrierFn =
    Arc<dyn Fn(Vec<[u8; 32]>) -> BoxFuture<'static, Result<u64, LogError>> + Send + Sync>;

/// What only the shard's leader can answer.
#[derive(Clone)]
pub struct LeaderCalls {
    /// [`READ_BARRIER_TAG`].
    pub barrier: ReadBarrierFn,
    /// [`READ_INDEX_TAG`].
    pub read_index: ReadBarrierFn,
    /// [`RIGHTS_BARRIER_TAG`].
    pub rights: RightsBarrierFn,
    /// [`INTENT_GIVE_UP_TAG`].
    pub give_up: Arc<dyn Fn(PerspectiveSeq) -> bool + Send + Sync>,
    /// [`READ_PINS_TAG`].
    pub pins: PinsFn,
    /// [`LEASES_TAG`].
    pub leases: LeasesFn,
}

/// Aux tag (I-SF5): the bytes of small objects by the key they are stored
/// under, from the peer's own store. See [`crate::payloads`].
pub const INLINE_PAYLOADS_TAG: &str = "inline_payloads";

/// Serves one [`SHARD_BASE_PAGE_TAG`] request for a shard: request bytes
/// in, response bytes out (`None` = cannot serve).
pub type ShardBaseSourceFn =
    Arc<dyn Fn(ShardId, Vec<u8>) -> BoxFuture<'static, Option<Vec<u8>>> + Send + Sync>;

/// Late-bound [`ShardBaseSourceFn`]: the composition store is built after
/// the log, so the runtime sets it once both exist.
pub type SharedShardBaseSource = Arc<std::sync::OnceLock<ShardBaseSourceFn>>;

/// Source of this node's locally-reported consumer positions for ONE
/// shard, as `(consumer, position)` pairs — what the
/// [`CONSUMER_POSITIONS_TAG`] arm serves. A closure (not a map handle)
/// so the dispatcher stays decoupled from
/// [`crate::RaftShardStore`]'s storage shape.
pub type ConsumerPositionsFn = Arc<dyn Fn() -> Vec<(String, u64)> + Send + Sync>;

/// Wire form of a [`WriteIntent`] — used both for the `gather_pending`
/// response (server → committer) and the `intent_put` fan (producer → peer).
///
/// A `WriteIntent` is not directly serde (its `append` carries domain types
/// that derive no serde). The order (`seq`) and the idempotency key serialize
/// natively; the built append rides as its prost proto bytes — the SAME byte
/// form [`crate::intent::FjallIntentStore`] persists — so the proto's own
/// forward-compat covers the append and the round-trip is exact.
///
/// `pub(crate)` so [`crate::RaftShardStore::put_intent_and_fan`] can encode it
/// for the `intent_put` fan; the fields stay private to this module.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WireIntent {
    /// The ingress-assigned perspective seq (the order).
    seq: HybridLogicalClock,
    /// The client idempotency key, if any.
    idem: Option<[u8; 16]>,
    /// `append_chunk_and_delta_request_to_proto(&wi.append).encode_to_vec()`.
    /// `#[serde(with = "serde_bytes")]` triggers postcard's
    /// `serialize_bytes` / `deserialize_bytes` fast path (length-prefix +
    /// memcpy) instead of `SerializeSeq::serialize_element` per byte —
    /// see GH #194 for the flamegraph evidence.
    #[serde(with = "serde_bytes")]
    append_proto: Vec<u8>,
}

impl From<&WriteIntent> for WireIntent {
    /// Reshape a [`WriteIntent`] into its wire form (proto-encode the append).
    fn from(wi: &WriteIntent) -> Self {
        Self {
            seq: wi.perspective_seq.0,
            idem: wi.idempotency_key,
            append_proto: append_chunk_and_delta_request_to_proto(&wi.append).encode_to_vec(),
        }
    }
}

impl WireIntent {
    /// Decode back into a [`WriteIntent`], re-parsing the append from its
    /// proto bytes.
    ///
    /// # Errors
    /// [`IntentError::Codec`] if `append_proto` is not a valid
    /// [`ProtoChunkAppendReq`], a field is malformed, or the payload is not
    /// sealed (I-L7): whether a peer pushed the intent or was asked for it,
    /// it goes no further.
    pub(crate) fn into_intent(self) -> Result<WriteIntent, IntentError> {
        let proto = ProtoChunkAppendReq::decode(self.append_proto.as_slice())
            .map_err(|e| IntentError::Codec(format!("WireIntent proto decode: {e}")))?;
        let append = proto_to_append_chunk_and_delta(proto).map_err(IntentError::Codec)?;
        crate::grpc::require_sealed(&append.delta.payload)
            .map_err(|e| IntentError::Codec(e.into()))?;
        Ok(WriteIntent {
            perspective_seq: PerspectiveSeq(self.seq),
            idempotency_key: self.idem,
            append,
        })
    }
}

/// A voter's answer to a put.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct PutAnswer {
    /// For each intent of the batch, whether the voter holds it.
    pub(crate) held: Vec<bool>,
    /// The voters whose copies must not count (ADR-047 R3-9), read after the
    /// batch was stored.
    pub(crate) fenced: Vec<u64>,
    /// The entry that last changed the shard's voters in this voter's Raft log,
    /// committed or not (R3-13), read after the batch was stored.
    pub(crate) voters: Option<LogIdOf<C>>,
}

/// Wire form of a [`VoterView`].
#[derive(Clone, Debug, Serialize, Deserialize)]
struct WireView {
    pending: Vec<WireIntent>,
    loss: Option<u64>,
    promise: Option<PerspectiveSeq>,
    sealed: bool,
    wall_ms: u64,
    settled_ms: u64,
    fenced: Vec<u64>,
    barred: Vec<u64>,
}

impl From<&VoterView> for WireView {
    fn from(view: &VoterView) -> Self {
        Self {
            pending: view.pending.iter().map(WireIntent::from).collect(),
            loss: view.loss,
            promise: view.promise,
            sealed: view.sealed,
            wall_ms: view.wall_ms,
            settled_ms: view.settled_ms,
            fenced: view.fenced.clone(),
            barred: view.barred.clone(),
        }
    }
}

impl WireView {
    /// # Errors
    /// As [`WireIntent::into_intent`].
    fn into_view(self) -> Result<VoterView, IntentError> {
        let pending = self.pending.into_iter().map(WireIntent::into_intent);
        Ok(VoterView {
            pending: pending.collect::<Result<_, _>>()?,
            loss: self.loss,
            promise: self.promise,
            sealed: self.sealed,
            wall_ms: self.wall_ms,
            settled_ms: self.settled_ms,
            fenced: self.fenced,
            barred: self.barred,
        })
    }
}

// ---------------------------------------------------------------------------
// Server: the per-shard IntentSync aux dispatcher
// ---------------------------------------------------------------------------

/// Build the aux [`ShardDispatch`] closure for a shard's [`IntentStore`]
/// (ADR-047 phase 5b-rpc, server side).
///
/// Registered via `RegistryHandle::register_aux(shard_id, dispatch)`. The
/// listener routes a tag here only after the shard's Raft dispatcher returns
/// `UnknownTag`, so the consensus-critical path never touches this. The
/// closure answers the two intent tags from `store` and returns `UnknownTag`
/// for anything else (which the listener maps to the `ParseError` wire status,
/// indistinguishable from "no aux").
///
/// The read tag ([`INTENT_GATHER_PENDING_TAG`]) SERVES this replica's full
/// pending intent set to a new leader's recovery gather. The write tag
/// ([`INTENT_PUT_TAG`]) is the *server* side of the producer's quorum
/// intent-write: a peer fans a [`WireIntent`] here, this node decodes it and
/// durably records it in `store`, and the `Ok` reply counts as one durable copy
/// toward the producer's `min_acks`.
///
/// A store [`IntentError`] is logged and mapped to
/// [`DispatchOutcome::NotServed`]. For the read tag a non-`Ok` peer is skipped
/// by the client gatherer; for [`INTENT_PUT_TAG`] the producer counts a non-`Ok`
/// reply as a non-ack (it does NOT credit a durable copy), so a failed store
/// write can never inflate the ack count. A payload decode fault likewise
/// degrades to `ParseError` (a non-ack). Response encoding is wrapped so an
/// encode fault also degrades to `ParseError` rather than escaping as a panic.
#[must_use]
pub fn build_intent_dispatcher(
    store: Arc<dyn IntentStore>,
    voter_changes: VoterChanges<C>,
) -> ShardDispatch {
    Arc::new(
        move |tag: &str, payload: &[u8]| -> BoxFuture<'_, DispatchOutcome> {
            let store = Arc::clone(&store);
            let voter_changes = voter_changes.clone();
            let tag = tag.to_owned();
            let payload = payload.to_vec();
            Box::pin(async move {
                match tag.as_str() {
                    INTENT_SEAL_AND_GATHER_TAG => serve_seal(&payload, &*store).await,
                    INTENT_LIFT_SEAL_TAG => serve_lift(&payload, &*store).await,
                    INTENT_FENCE_TAG => serve_fence(&payload, &*store),
                    INTENT_GATHER_PENDING_TAG => {
                        match postcard::from_bytes::<Option<PerspectiveSeq>>(&payload) {
                            Ok(promise) => encode_view(&tag, store.view(promise).await),
                            Err(e) => {
                                tracing::warn!(error = %e, tag = %tag, "IntentSync request decode failed");
                                DispatchOutcome::ParseError
                            }
                        }
                    }
                    INTENT_GATHER_ABOUT_TAG => {
                        match postcard::from_bytes::<Vec<[u8; 32]>>(&payload) {
                            Ok(keys) => encode_view(&tag, store.view_about(&keys)),
                            Err(_) => DispatchOutcome::ParseError,
                        }
                    }
                    INTENT_RESTORED_TAG => {
                        let Ok(loss) = postcard::from_bytes::<u64>(&payload) else {
                            return DispatchOutcome::ParseError;
                        };
                        let noted = store.restored(loss);
                        if let Err(e) = &noted {
                            tracing::warn!(error = %e, tag = %tag, "intent voter record not stored");
                        }
                        encode_ok(&noted.is_ok())
                    }
                    INTENT_PUT_TAG => {
                        // W12 (2026-06-02): the wire is now a BATCH —
                        // `Vec<WireIntent>` in, `PutAnswer` out (one bool per
                        // input intent, true = held by this replica). The
                        // producer-side coalescer fans up to
                        // KISEKI_INTENT_FAN_BATCH_MAX intents per RPC; the
                        // receiver decodes the whole batch and does ONE
                        // `store.put_batch` so the fjall WAL sync amortises
                        // across the batch.
                        //
                        // ADR-047 hot-path timer (aux.handle_intent_put_total)
                        // — total server-side processing budget for ONE FAN
                        // (carrying N intents post-W12). Paired with the
                        // producer-side `pif.leader_first_hop` /
                        // `pif.topup` totals so we can split the
                        // round trip into (wire + scheduler queue) vs
                        // (server proc). Note: under W12 a higher mean means
                        // bigger batches, NOT slower receivers — pair with
                        // `kiseki_intent_put_batch_size` to interpret.
                        kiseki_tracing::hot_timer_guard!(
                            _ht_aux_total = "aux.handle_intent_put_total"
                        );
                        // ADR-047 hot-path timer (aux.decode) — the
                        // postcard decode of the Vec<WireIntent> + per-intent
                        // proto re-decode for the appends.
                        let wires: Vec<WireIntent> = {
                            kiseki_tracing::hot_timer_guard!(_ht_dec = "aux.decode");
                            match postcard::from_bytes(&payload) {
                                Ok(w) => w,
                                Err(e) => {
                                    tracing::warn!(error = %e, tag = %tag, "IntentSync intent_put decode failed");
                                    return DispatchOutcome::ParseError;
                                }
                            }
                        };
                        // Record the batch size metric so the per-RPC
                        // histogram remains interpretable post-coalescing.
                        crate::intent_metrics::observe_intent_put_batch_size(wires.len());
                        // Decode every intent up front. A decode fault on ANY
                        // one drops the whole batch — the producer treats
                        // that as a non-ack for every PUT in the batch and
                        // retries. (Pre-W12 the same fault dropped one PUT;
                        // the failure-mode aggregation is acceptable since
                        // any decode fault here points at a wire bug, not a
                        // legitimate per-PUT condition.)
                        let mut intents = Vec::with_capacity(wires.len());
                        for w in wires {
                            match w.into_intent() {
                                Ok(i) => intents.push(i),
                                Err(e) => {
                                    tracing::warn!(error = %e, tag = %tag, "IntentSync intent_put append decode failed");
                                    return DispatchOutcome::ParseError;
                                }
                            }
                        }
                        let n = intents.len();
                        if INTENT_PUT_DENY_INCOMING.load(std::sync::atomic::Ordering::Relaxed) {
                            tracing::warn!(n, "IntentSync intent_put refused: test deny knob set");
                            return encode_ok(&PutAnswer {
                                held: vec![false; n],
                                ..PutAnswer::default()
                            });
                        }
                        // ADR-047 hot-path timer (aux.store_put) — local
                        // IntentStore write on the peer, submit-to-complete.
                        // GH #228: routed through `submit_batch` so the fjall
                        // commit runs on the store's dedicated commit thread
                        // and group-commits with the producer-side coalescer's
                        // local puts (same per-shard store Arc) instead of
                        // blocking a tokio worker for the WAL sync.
                        let put_res = kiseki_tracing::hot_span!("aux.store_put", {
                            store.submit_batch(intents).await
                        });
                        match put_res {
                            // Only an intent this replica holds is a copy.
                            // One sent again under its own seq is Recorded.
                            // The reply is one bool per input intent in
                            // input order.
                            Ok(outcomes) => {
                                let acks: Vec<bool> =
                                    outcomes.iter().map(|o| o.is_held()).collect();
                                debug_assert_eq!(
                                    acks.len(),
                                    n,
                                    "put_batch must return one outcome per input"
                                );
                                kiseki_tracing::hot_span!("aux.encode_response", {
                                    encode_ok(&PutAnswer {
                                        held: acks,
                                        fenced: store.fenced(),
                                        voters: voter_changes.newest(),
                                    })
                                })
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, tag = %tag, "IntentSync intent_put store write failed");
                                DispatchOutcome::NotServed
                            }
                        }
                    }
                    // Not an intent tag — let the listener report it as the
                    // same ParseError wire status a truly-unknown tag gets.
                    _ => DispatchOutcome::UnknownTag,
                }
            })
        },
    )
}

/// Serve [`INTENT_FENCE_TAG`].
fn serve_fence(payload: &[u8], store: &dyn IntentStore) -> DispatchOutcome {
    let Ok(order) = postcard::from_bytes::<FenceOrder>(payload) else {
        return DispatchOutcome::ParseError;
    };
    let noted = store.set_fence(order);
    if let Err(e) = &noted {
        tracing::warn!(error = %e, ?order, "fence not noted");
    }
    encode_ok(&noted.is_ok())
}

/// Serve [`INTENT_SEAL_AND_GATHER_TAG`].
async fn serve_seal(payload: &[u8], store: &dyn IntentStore) -> DispatchOutcome {
    // Empty from a leader of an older version.
    let stamp = postcard::from_bytes(payload).ok();
    let view = store.seal_and_view(stamp).await;
    encode_view(INTENT_SEAL_AND_GATHER_TAG, view)
}

/// Serve [`INTENT_LIFT_SEAL_TAG`].
async fn serve_lift(payload: &[u8], store: &dyn IntentStore) -> DispatchOutcome {
    let Ok(stamp) = postcard::from_bytes(payload) else {
        return DispatchOutcome::ParseError;
    };
    let lifted = store.lift_seal(stamp).await;
    if let Err(e) = &lifted {
        tracing::debug!(error = %e, "seal not lifted");
    }
    encode_ok(&lifted.is_ok())
}

/// A voter that cannot answer truthfully does not answer.
fn encode_view(tag: &str, view: Result<VoterView, IntentError>) -> DispatchOutcome {
    match view {
        Ok(view) => encode_ok(&WireView::from(&view)),
        Err(e) => {
            tracing::warn!(error = %e, tag, "IntentSync view failed");
            DispatchOutcome::NotServed
        }
    }
}

/// What this node says as the shard's leader to a call that another node sent it.
fn at_leader<Q, A, F>(call: &Arc<F>, payload: &[u8]) -> BoxFuture<'static, DispatchOutcome>
where
    Q: serde::de::DeserializeOwned + Send + 'static,
    A: serde::Serialize + Send + 'static,
    F: Fn(Q) -> BoxFuture<'static, Result<A, LogError>> + Send + Sync + ?Sized + 'static,
{
    let (call, asked) = (Arc::clone(call), postcard::from_bytes(payload));
    Box::pin(async move {
        let Ok(asked) = asked else {
            return DispatchOutcome::ParseError;
        };
        match call(asked).await {
            Ok(said) => encode_ok(&said),
            Err(_) => DispatchOutcome::NotServed,
        }
    })
}

/// Build the FULL per-shard aux dispatcher: the two ADR-047 intent tags
/// (via [`build_intent_dispatcher`]) plus the P3 [`CONSUMER_POSITIONS_TAG`]
/// read. `RaftShardStore::create_shard` registers this one closure per
/// shard (the listener holds a single aux dispatcher per shard, so the
/// ops compose here rather than via multiple `register_aux` calls).
///
/// `positions` is invoked fresh per request — the response always
/// reflects the node's current local report state.
#[must_use]
pub fn build_shard_aux_dispatcher(
    store: Arc<dyn IntentStore>,
    positions: ConsumerPositionsFn,
    shard_id: ShardId,
    base_source: SharedShardBaseSource,
    leader: LeaderCalls,
    payloads: Option<crate::payloads::Source>,
    voter_changes: VoterChanges<C>,
) -> ShardDispatch {
    let intents = build_intent_dispatcher(store, voter_changes);
    Arc::new(
        move |tag: &str, payload: &[u8]| -> BoxFuture<'_, DispatchOutcome> {
            if tag == READ_INDEX_TAG {
                let read_index = Arc::clone(&leader.read_index);
                return Box::pin(async move {
                    match read_index().await {
                        Some(tip) => encode_ok(&tip),
                        None => DispatchOutcome::NotServed,
                    }
                });
            }
            if tag == READ_BARRIER_TAG {
                let barrier = Arc::clone(&leader.barrier);
                return Box::pin(async move {
                    match barrier().await {
                        Some(tip) => encode_ok(&tip),
                        None => DispatchOutcome::NotServed,
                    }
                });
            }
            if tag == RIGHTS_BARRIER_TAG {
                let rights = Arc::clone(&leader.rights);
                let keys: Option<Vec<[u8; 32]>> = postcard::from_bytes(payload).ok();
                return Box::pin(async move {
                    let few = keys.filter(|keys| keys.len() <= RIGHTS_BARRIER_MAX_KEYS);
                    let Some(keys) = few else {
                        return DispatchOutcome::ParseError;
                    };
                    match rights(keys).await {
                        Ok(tip) => encode_ok(&Some(tip)),
                        Err(LogError::KeyOutOfRange(_)) => encode_ok(&None::<u64>),
                        Err(_) => DispatchOutcome::NotServed,
                    }
                });
            }
            if tag == READ_PINS_TAG {
                return at_leader(&leader.pins, payload);
            }
            if tag == LEASES_TAG {
                return at_leader(&leader.leases, payload);
            }
            if tag == INTENT_GIVE_UP_TAG {
                let noted = postcard::from_bytes(payload).map(|seq| (leader.give_up)(seq));
                return Box::pin(async move {
                    noted.map_or(DispatchOutcome::ParseError, |noted| encode_ok(&noted))
                });
            }
            if tag == INLINE_PAYLOADS_TAG {
                let source = payloads.clone();
                let keys: Option<Vec<[u8; 32]>> = postcard::from_bytes(payload).ok();
                return Box::pin(async move {
                    let Some(keys) = keys else {
                        return DispatchOutcome::ParseError;
                    };
                    let Some(source) = source else {
                        return DispatchOutcome::NotServed;
                    };
                    match source.answer(keys).await {
                        Ok(answer) => encode_ok(&answer),
                        Err(e) => {
                            tracing::warn!(error = %e, "inline payloads not served");
                            DispatchOutcome::NotServed
                        }
                    }
                });
            }
            if tag == CONSUMER_POSITIONS_TAG {
                let positions = Arc::clone(&positions);
                return Box::pin(async move { encode_ok(&positions()) });
            }
            if tag == SHARD_BASE_PAGE_TAG {
                let source = base_source.get().cloned();
                let request: Option<serde_bytes::ByteBuf> = postcard::from_bytes(payload).ok();
                return Box::pin(async move {
                    let Some(request) = request else {
                        return DispatchOutcome::ParseError;
                    };
                    let Some(source) = source else {
                        return DispatchOutcome::NotServed;
                    };
                    match source(shard_id, request.into_vec()).await {
                        Some(bytes) => encode_ok(&serde_bytes::ByteBuf::from(bytes)),
                        None => DispatchOutcome::NotServed,
                    }
                });
            }
            intents(tag, payload)
        },
    )
}

/// Client half of [`SHARD_BASE_PAGE_TAG`] (ADR-040 §D6.2): send one page
/// request to a peer and return its response bytes.
///
/// # Errors
/// Transport/connect failure, a non-`Ok` wire status (including a peer
/// that cannot serve), or a decode fault.
pub async fn fetch_shard_base_page(
    addr: &str,
    shard_id: ShardId,
    tls_config: Option<&Arc<rustls::ClientConfig>>,
    request: Vec<u8>,
) -> std::io::Result<Vec<u8>> {
    let resp: serde_bytes::ByteBuf = rpc_call_aux(
        addr,
        shard_id,
        SHARD_BASE_PAGE_TAG,
        tls_config,
        &serde_bytes::ByteBuf::from(request),
    )
    .await?;
    Ok(resp.into_vec())
}

/// Client half of [`INLINE_PAYLOADS_TAG`]: those of `keys` that the peer has,
/// or the first part of them.
///
/// # Errors
/// As [`fetch_shard_base_page`].
pub async fn fetch_inline_payloads(
    addr: &str,
    shard_id: ShardId,
    keys: &[[u8; 32]],
) -> std::io::Result<crate::payloads::Answer> {
    rpc_call_aux(addr, shard_id, INLINE_PAYLOADS_TAG, None, &keys).await
}

/// Client half of [`CONSUMER_POSITIONS_TAG`]: fetch one peer's
/// node-local reported consumer positions for `shard_id` over the
/// multiplexed Raft transport. The caller (the shard leader's
/// watermark-advance round) treats ANY error as "voter did not answer"
/// and skips the round — safety first, a missed gather only delays
/// pruning.
///
/// # Errors
/// Transport/connect failure, a non-`Ok` wire status, or a postcard
/// decode fault.
pub async fn fetch_consumer_positions(
    addr: &str,
    shard_id: ShardId,
    tls_config: Option<&Arc<rustls::ClientConfig>>,
) -> std::io::Result<Vec<(String, u64)>> {
    rpc_call_aux(addr, shard_id, CONSUMER_POSITIONS_TAG, tls_config, &()).await
}

/// Client half of [`INTENT_SEAL_AND_GATHER_TAG`] (I-V3, adversary F2):
/// seal the intent store of the voter at `addr` and return its view.
///
/// # Errors
/// Any transport fault, non-`Ok` status (a store that cannot be sealed, a
/// peer that predates the tag) or decode fault: the voter is not removed.
pub async fn seal_and_gather(
    addr: &str,
    shard_id: ShardId,
    stamp: FenceStamp,
) -> Result<VoterView, IntentError> {
    let call = rpc_call_aux(addr, shard_id, INTENT_SEAL_AND_GATHER_TAG, None, &stamp);
    view_within(INTENT_SEAL_TIMEOUT, "seal_and_gather", addr, call).await
}

/// How long a voter that is to be removed has to seal itself. After that the
/// others fence it. A drain waits at least this long for each shard of a node that is
/// off the network.
const INTENT_SEAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// The view of the voter at `addr`. With a `promise`, it promises that first.
///
/// # Errors
/// It did not answer in time.
pub(crate) async fn fetch_view(
    addr: &str,
    shard_id: ShardId,
    promise: Option<PerspectiveSeq>,
) -> Result<VoterView, IntentError> {
    let call = rpc_call_aux(addr, shard_id, INTENT_GATHER_PENDING_TAG, None, &promise);
    view_within(INTENT_GATHER_PEER_TIMEOUT, "gather", addr, call).await
}

/// Client half of [`INTENT_FENCE_TAG`].
///
/// # Errors
/// The voter at `addr` did not answer in time, or could not note it.
pub(crate) async fn set_fence(
    addr: &str,
    shard_id: ShardId,
    order: FenceOrder,
) -> Result<(), IntentError> {
    let call = rpc_call_aux::<_, bool>(addr, shard_id, INTENT_FENCE_TAG, None, &order);
    match tokio::time::timeout(INTENT_GATHER_PEER_TIMEOUT, call).await {
        Ok(Ok(true)) => Ok(()),
        other => Err(IntentError::Fjall(format!("fence {addr}: {other:?}"))),
    }
}

/// Client half of [`INTENT_LIFT_SEAL_TAG`].
///
/// # Errors
/// The voter at `addr` did not answer in time, or keeps its seal.
pub(crate) async fn lift_seal(
    addr: &str,
    shard_id: ShardId,
    stamp: FenceStamp,
) -> Result<(), IntentError> {
    let call = rpc_call_aux::<_, bool>(addr, shard_id, INTENT_LIFT_SEAL_TAG, None, &stamp);
    match tokio::time::timeout(INTENT_GATHER_PEER_TIMEOUT, call).await {
        Ok(Ok(true)) => Ok(()),
        other => Err(IntentError::Fjall(format!("lift seal {addr}: {other:?}"))),
    }
}

/// Client half of [`INTENT_GIVE_UP_TAG`].
///
/// # Errors
/// The node at `addr` did not answer in time, or has not noted it.
pub(crate) async fn give_up(
    addr: &str,
    shard_id: ShardId,
    seq: PerspectiveSeq,
) -> Result<(), IntentError> {
    let call = rpc_call_aux::<_, bool>(addr, shard_id, INTENT_GIVE_UP_TAG, None, &seq);
    match tokio::time::timeout(INTENT_GATHER_PEER_TIMEOUT, call).await {
        Ok(Ok(true)) => Ok(()),
        other => Err(IntentError::Fjall(format!("give up {addr}: {other:?}"))),
    }
}

async fn view_within(
    limit: std::time::Duration,
    what: &str,
    addr: &str,
    call: impl std::future::Future<Output = std::io::Result<WireView>>,
) -> Result<VoterView, IntentError> {
    match tokio::time::timeout(limit, call).await {
        Ok(Ok(wire)) => wire.into_view(),
        Ok(Err(e)) => Err(IntentError::Fjall(format!("{what} {addr}: {e}"))),
        Err(_) => Err(IntentError::Fjall(format!("{what} {addr}: no answer"))),
    }
}

/// Client half of [`INTENT_RESTORED_TAG`]: tell the voter at `addr` that its
/// loss number `loss` is made good.
///
/// # Errors
/// It did not answer, or could not note it. The next round tells it again.
pub(crate) async fn tell_restored(
    addr: &str,
    shard_id: ShardId,
    loss: u64,
) -> Result<(), IntentError> {
    let call = rpc_call_aux::<_, bool>(addr, shard_id, INTENT_RESTORED_TAG, None, &loss);
    match tokio::time::timeout(INTENT_GATHER_PEER_TIMEOUT, call).await {
        Ok(Ok(true)) => Ok(()),
        other => Err(IntentError::Fjall(format!(
            "intent_restored {addr}: {other:?}"
        ))),
    }
}

/// Client half of [`READ_BARRIER_TAG`] (I-V3): ask the shard leader at
/// `addr` for the position a POSIX read must wait for.
///
/// # Errors
/// Transport/connect failure, a non-`Ok` wire status (the leader could
/// not give a barrier), or a decode fault.
pub async fn fetch_read_barrier(
    addr: &str,
    shard_id: ShardId,
    tls_config: Option<&Arc<rustls::ClientConfig>>,
) -> std::io::Result<u64> {
    rpc_call_aux(addr, shard_id, READ_BARRIER_TAG, tls_config, &()).await
}

/// Client half of [`RIGHTS_BARRIER_TAG`]: ask the shard leader at `addr`.
///
/// # Errors
/// [`LogError::KeyOutOfRange`] if the shard does not have one of the keys;
/// [`LogError::LeaderUnavailable`] if no answer came.
pub async fn fetch_rights_barrier(
    addr: &str,
    shard_id: ShardId,
    keys: &[[u8; 32]],
) -> Result<u64, LogError> {
    let asked = rpc_call_aux::<_, Option<u64>>(addr, shard_id, RIGHTS_BARRIER_TAG, None, &keys);
    match asked.await {
        Ok(Some(tip)) => Ok(tip),
        Ok(None) => Err(LogError::KeyOutOfRange(shard_id)),
        Err(_) => Err(LogError::LeaderUnavailable(shard_id)),
    }
}

/// Client half of [`READ_PINS_TAG`]: ask the shard leader at `addr`.
///
/// # Errors
/// As [`fetch_read_barrier`].
pub async fn fetch_pins(
    addr: &str,
    shard_id: ShardId,
    call: &PinCall,
) -> std::io::Result<PinAnswer> {
    rpc_call_aux(addr, shard_id, READ_PINS_TAG, None, call).await
}

/// Client half of [`LEASES_TAG`]: ask the shard leader at `addr`.
///
/// # Errors
/// As [`fetch_read_barrier`].
pub async fn ask_for_lease(
    addr: &str,
    shard_id: ShardId,
    call: &LeaseCall,
) -> std::io::Result<LeaseSaid> {
    rpc_call_aux(addr, shard_id, LEASES_TAG, None, call).await
}

/// I-CS2: an aux dispatcher that serves only [`READ_INDEX_TAG`], for a Raft
/// group with no intents (the control plane). Every other tag answers
/// `UnknownTag`.
#[must_use]
pub fn build_read_index_dispatcher(read_index: ReadBarrierFn) -> ShardDispatch {
    Arc::new(
        move |tag: &str, _payload: &[u8]| -> BoxFuture<'_, DispatchOutcome> {
            if tag != READ_INDEX_TAG {
                return Box::pin(async { DispatchOutcome::UnknownTag });
            }
            let read_index = Arc::clone(&read_index);
            Box::pin(async move {
                match read_index().await {
                    Some(index) => encode_ok(&index),
                    None => DispatchOutcome::NotServed,
                }
            })
        },
    )
}

/// Client half of [`READ_INDEX_TAG`] (I-CS2): ask the shard leader at
/// `addr` for a `ReadIndex`-confirmed tip.
///
/// # Errors
/// Transport/connect failure, a non-`Ok` wire status (the node could not
/// confirm a tip), or a decode fault.
pub async fn fetch_read_index(
    addr: &str,
    shard_id: ShardId,
    tls_config: Option<&Arc<rustls::ClientConfig>>,
) -> std::io::Result<u64> {
    rpc_call_aux(addr, shard_id, READ_INDEX_TAG, tls_config, &()).await
}

/// Postcard-encode an `Ok` response body, degrading an encode fault to
/// `ParseError` so the dispatcher never panics on a serialization error.
fn encode_ok<T: Serialize>(value: &T) -> DispatchOutcome {
    match postcard::to_stdvec(value) {
        Ok(bytes) => DispatchOutcome::Ok(bytes),
        Err(e) => {
            tracing::warn!(error = %e, "IntentSync response encode failed");
            DispatchOutcome::ParseError
        }
    }
}

// ---------------------------------------------------------------------------
// Client: TransportIntentGatherer
// ---------------------------------------------------------------------------

/// A reachable peer to gather from: its Raft node id and its transport addr.
#[derive(Clone, Debug)]
struct Peer {
    node_id: NodeId,
    addr: String,
}

/// The client half of `IntentSync` (ADR-047 `LeaderSink` — recovery gather).
///
/// Implements [`PeerIntentGatherer`] by fanning [`INTENT_GATHER_PENDING_TAG`]
/// out to a shard's voter peers (minus the local node) over the multiplexed
/// Raft transport. An unreachable peer (connect/transport failure or a non-`Ok`
/// status) is **skipped** — the new leader's recovery threshold guard
/// ([`ShardCommitter::recover`](crate::shard_committer::ShardCommitter::recover))
/// refuses if too few distinct peers answer, so a partial gather can never
/// silently restore an incomplete set.
///
/// Each entry in the result is keyed by the peer's [`NodeId`], and each voter
/// appears at most once (the peer set is built from a deduped voter list).
pub struct TransportIntentGatherer {
    shard_id: ShardId,
    /// The distinct voter peers to query — voters minus the local node, each
    /// resolved to an addr. Built once at construction from the shard's live
    /// membership; a peer that has no addr in the node map is dropped. When a
    /// `resolver` is set this is the *fallback* (used only if the resolver is
    /// absent); the live resolver wins.
    peers: Vec<Peer>,
    /// Optional **live** voter resolver, re-evaluated on every gather. The
    /// committer is spawned at `create_shard` time — BEFORE the shard's Raft
    /// membership is initialized, when `voter_ids()` is still empty — so a
    /// snapshot taken at construction would fan to nobody forever. The resolver
    /// re-reads the live voter set each tick so the gatherer tracks membership
    /// as it converges (and as it changes on reconfiguration).
    #[allow(clippy::type_complexity)]
    resolver: Option<Arc<dyn Fn() -> Vec<(NodeId, String)> + Send + Sync>>,
    /// Optional TLS client config (mirrors the Raft network's mTLS). `None`
    /// in dev / plaintext clusters.
    tls_config: Option<Arc<rustls::ClientConfig>>,
}

impl TransportIntentGatherer {
    /// Build a gatherer for `shard_id` from an explicit (static) peer set.
    ///
    /// `peers` is `(node_id, addr)` for each DISTINCT voter to query — already
    /// minus the local node. Prefer
    /// [`RaftShardStore::intent_gatherer`](crate::RaftShardStore::intent_gatherer),
    /// which derives this from the shard's live membership; this constructor is
    /// the seam tests (and any caller with a pre-resolved set) use.
    #[must_use]
    pub fn new(
        shard_id: ShardId,
        peers: Vec<(NodeId, String)>,
        tls_config: Option<Arc<rustls::ClientConfig>>,
    ) -> Self {
        let peers = peers
            .into_iter()
            .map(|(node_id, addr)| Peer { node_id, addr })
            .collect();
        Self {
            shard_id,
            peers,
            resolver: None,
            tls_config,
        }
    }

    /// Build a gatherer that re-resolves its voter peers LIVE on every gather
    /// via `resolver` (voters minus the local node, each mapped to its addr).
    ///
    /// Used by the phase-5c committer spawn, which is wired at `create_shard`
    /// time — before membership is initialized — so a static snapshot would be
    /// empty forever. See the `resolver` field.
    #[must_use]
    pub fn with_resolver(
        shard_id: ShardId,
        resolver: Arc<dyn Fn() -> Vec<(NodeId, String)> + Send + Sync>,
        tls_config: Option<Arc<rustls::ClientConfig>>,
    ) -> Self {
        Self {
            shard_id,
            peers: Vec::new(),
            resolver: Some(resolver),
            tls_config,
        }
    }

    /// The number of distinct voter peers this gatherer fans out to (NOT
    /// counting the local node). The committer's `cluster_size` is this + 1.
    /// For a live-resolver gatherer this reflects the current membership.
    #[must_use]
    pub fn peer_count(&self) -> usize {
        self.current_peers().len()
    }

    /// The voter peers to query right now: the live resolver's output if set,
    /// else the static snapshot.
    fn current_peers(&self) -> Vec<Peer> {
        match &self.resolver {
            Some(resolve) => resolve()
                .into_iter()
                .map(|(node_id, addr)| Peer { node_id, addr })
                .collect(),
            None => self.peers.clone(),
        }
    }
}

/// Per-peer bound on a pending-intent gather. Generous: a peer's whole
/// backlog travels in one answer, and a voter omitted here counts against
/// the recovery threshold.
const INTENT_GATHER_PEER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a gather that has enough answers waits for each further one. A
/// machine without power must not hold up every read barrier for
/// [`INTENT_GATHER_PEER_TIMEOUT`].
const INTENT_GATHER_GRACE: std::time::Duration = std::time::Duration::from_millis(200);

impl PeerIntentGatherer for TransportIntentGatherer {
    async fn gather(
        &self,
        ask: Ask<'_>,
        enough: &(dyn Fn(&Views) -> bool + Sync),
    ) -> Result<Views, IntentError> {
        // Concurrent, each under its own timeout: a peer that hangs is
        // omitted like one that is down, and costs the round one timeout.
        let call = |peer: Peer| async move {
            let (addr, shard, tls) = (&*peer.addr, self.shard_id, self.tls_config.as_ref());
            let call = async {
                match ask {
                    Ask::All(promise) => {
                        rpc_call_aux(addr, shard, INTENT_GATHER_PENDING_TAG, tls, &promise).await
                    }
                    Ask::About(keys) => {
                        rpc_call_aux(addr, shard, INTENT_GATHER_ABOUT_TAG, tls, &keys).await
                    }
                }
            };
            let answer: Result<std::io::Result<WireView>, _> =
                tokio::time::timeout(INTENT_GATHER_PEER_TIMEOUT, call).await;
            (peer, answer)
        };
        let mut asked: FuturesUnordered<_> = self.current_peers().into_iter().map(call).collect();
        let mut views = Views::new();
        loop {
            let limit = match (enough(&views), ask) {
                (true, Ask::About(_)) => break,
                (true, Ask::All(_)) => INTENT_GATHER_GRACE,
                (false, _) => INTENT_GATHER_PEER_TIMEOUT,
            };
            let Ok(Some((peer, answer))) = tokio::time::timeout(limit, asked.next()).await else {
                break;
            };
            match answer {
                // A decode fault of a peer that did answer is a protocol
                // fault, not an absent peer: the round fails.
                Ok(Ok(wire)) => {
                    views.insert(peer.node_id, wire.into_view()?);
                }
                Ok(Err(e)) => tracing::debug!(
                    node = peer.node_id.0,
                    addr = %peer.addr,
                    error = %e,
                    "IntentSync gather: peer unreachable, skipping",
                ),
                Err(_) => tracing::debug!(
                    node = peer.node_id.0,
                    addr = %peer.addr,
                    "IntentSync gather: peer timed out, skipping",
                ),
            }
        }
        Ok(views)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_sealed::sealed;
    use kiseki_common::ids::{ChunkId, OrgId};
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, WallTime};

    use crate::delta::OperationType;
    use crate::intent::{IdempotencyKey, InMemIntentStore};
    use crate::raft_store::NewChunkMeta;
    use crate::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest};

    fn seq(physical_ms: u64, logical: u32, node: u64) -> PerspectiveSeq {
        PerspectiveSeq(HybridLogicalClock {
            physical_ms,
            logical,
            node_id: NodeId(node),
        })
    }

    /// W9 (2026-06-02): the metric label strings in `kiseki-raft` are
    /// hard-coded literals because `kiseki-raft` can't depend on
    /// `kiseki-log` (the dep edge points the other way). This catches drift
    /// if either side renames its tag.
    #[test]
    fn metric_label_strings_match_aux_tag_strings() {
        assert_eq!(
            INTENT_PUT_TAG,
            kiseki_raft::transport_metrics::op::INTENT_PUT,
            "intent_put tag drift — metric label out of sync"
        );
        assert_eq!(
            INTENT_GATHER_PENDING_TAG,
            kiseki_raft::transport_metrics::op::INTENT_GATHER_PENDING,
            "intent_gather_pending tag drift — metric label out of sync"
        );
        assert_eq!(
            CONSUMER_POSITIONS_TAG,
            kiseki_raft::transport_metrics::op::CONSUMER_POSITIONS,
            "consumer_positions tag drift — metric label out of sync"
        );
        assert_eq!(
            SHARD_BASE_PAGE_TAG,
            kiseki_raft::transport_metrics::op::SHARD_BASE_PAGE,
            "shard_base_page tag drift — metric label out of sync"
        );
        assert_eq!(
            READ_BARRIER_TAG,
            kiseki_raft::transport_metrics::op::READ_BARRIER,
            "read_barrier tag drift — metric label out of sync"
        );
        assert_eq!(READ_PINS_TAG, kiseki_raft::transport_metrics::op::READ_PINS,);
        assert_eq!(
            RIGHTS_BARRIER_TAG,
            kiseki_raft::transport_metrics::op::RIGHTS_BARRIER,
            "rights_barrier tag drift — metric label out of sync"
        );
        assert_eq!(
            INTENT_GATHER_ABOUT_TAG,
            kiseki_raft::transport_metrics::op::INTENT_GATHER_ABOUT,
        );
        assert_eq!(
            READ_INDEX_TAG,
            kiseki_raft::transport_metrics::op::READ_INDEX,
            "read_index tag drift — metric label out of sync"
        );
        assert_eq!(
            INTENT_SEAL_AND_GATHER_TAG,
            kiseki_raft::transport_metrics::op::INTENT_SEAL_AND_GATHER,
            "intent_seal_and_gather tag drift — metric label out of sync"
        );
        assert_eq!(
            INTENT_FENCE_TAG,
            kiseki_raft::transport_metrics::op::INTENT_FENCE,
            "intent_fence tag drift — metric label out of sync"
        );
        assert_eq!(
            INTENT_LIFT_SEAL_TAG,
            kiseki_raft::transport_metrics::op::INTENT_LIFT_SEAL,
            "intent_lift_seal tag drift — metric label out of sync"
        );
        assert_eq!(
            INTENT_GIVE_UP_TAG,
            kiseki_raft::transport_metrics::op::INTENT_GIVE_UP,
            "intent_give_up tag drift — metric label out of sync"
        );
        assert_eq!(
            INTENT_RESTORED_TAG,
            kiseki_raft::transport_metrics::op::INTENT_RESTORED,
            "intent_restored tag drift — metric label out of sync"
        );
    }

    /// A machine that is gone may leave its connections open. The removal of
    /// its voter must not wait for them.
    #[tokio::test]
    async fn a_voter_that_accepts_and_never_answers_is_not_waited_for() {
        let hang = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = hang.local_addr().unwrap().to_string();
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let asked = seal_and_gather(&addr, shard, FenceStamp::default());
        let answer = tokio::time::timeout(INTENT_SEAL_TIMEOUT * 2, asked).await;
        assert!(answer.expect("it waits").is_err());
    }

    /// A non-trivial append: real `chunk_refs`, payload, operation, and a
    /// new chunk — so the proto round-trip is exercised on every field.
    fn rich_intent(s: PerspectiveSeq, key: Option<IdempotencyKey>) -> WriteIntent {
        WriteIntent {
            perspective_seq: s,
            idempotency_key: key,
            append: AppendChunkAndDeltaRequest {
                delta: AppendDeltaRequest {
                    shard_id: ShardId(uuid::Uuid::from_u128(0x5117)),
                    tenant_id: OrgId(uuid::Uuid::from_u128(0x7e_9a_11)),
                    operation: OperationType::Update,
                    timestamp: DeltaTimestamp {
                        hlc: s.0,
                        wall: WallTime {
                            millis_since_epoch: s.0.physical_ms,
                            timezone: "UTC".into(),
                        },
                        quality: ClockQuality::Ptp,
                    },
                    hashed_key: [0x2bu8; 32],
                    chunk_refs: vec![
                        kiseki_common::ids::ChunkRef::new(ChunkId([0x11u8; 32]), vec![0x5a; 68]),
                        kiseki_common::ids::ChunkRef::new(
                            ChunkId([0x22u8; 32]),
                            (0u8..68).collect(),
                        ),
                    ],
                    payload: sealed(&[0xde, 0xad, 0xbe, 0xef]),
                    has_inline_data: true,
                },
                new_chunks: vec![NewChunkMeta {
                    chunk_id: [0x33u8; 32],
                    placement: vec![7, 9],
                    original_len: 4096,
                }],
                inline_payloads: vec![(ChunkId([0x33u8; 32]), vec![0xc0, 0xff, 0xee, 0x00])],
            },
        }
    }

    fn assert_append_eq(a: &AppendChunkAndDeltaRequest, b: &AppendChunkAndDeltaRequest) {
        assert_eq!(a.delta.shard_id, b.delta.shard_id, "shard_id");
        assert_eq!(a.delta.tenant_id, b.delta.tenant_id, "tenant_id");
        assert_eq!(a.delta.operation, b.delta.operation, "operation");
        assert_eq!(a.delta.hashed_key, b.delta.hashed_key, "hashed_key");
        assert_eq!(a.delta.chunk_refs, b.delta.chunk_refs, "chunk_refs");
        assert_eq!(a.delta.payload, b.delta.payload, "payload");
        assert_eq!(
            a.delta.has_inline_data, b.delta.has_inline_data,
            "has_inline_data"
        );
        assert_eq!(a.new_chunks.len(), b.new_chunks.len(), "new_chunks len");
        for (x, y) in a.new_chunks.iter().zip(&b.new_chunks) {
            assert_eq!(x.chunk_id, y.chunk_id, "new_chunk.chunk_id");
            assert_eq!(x.placement, y.placement, "new_chunk.placement");
            assert_eq!(x.original_len, y.original_len, "new_chunk.original_len");
        }
        assert_eq!(
            a.inline_payloads.len(),
            b.inline_payloads.len(),
            "inline_payloads len",
        );
        for ((ac, ab), (bc, bb)) in a.inline_payloads.iter().zip(&b.inline_payloads) {
            assert_eq!(ac, bc, "inline_payload.chunk_id");
            assert_eq!(ab, bb, "inline_payload.bytes");
        }
    }

    /// `WireIntent` round-trip preserves the append EXACTLY (every field),
    /// plus `perspective_seq` and `idempotency_key`. This is the unit-level pin
    /// of the proto fidelity the transport test asserts end-to-end.
    #[test]
    fn wire_intent_round_trip_preserves_append() {
        let key = [9u8; 16];
        let original = rich_intent(seq(7, 3, 2), Some(key));
        let wire = WireIntent::from(&original);
        // postcard the WireIntent (what crosses the wire inside Vec<WireIntent>).
        let bytes = postcard::to_stdvec(&wire).unwrap();
        let decoded_wire: WireIntent = postcard::from_bytes(&bytes).unwrap();
        let decoded = decoded_wire.into_intent().unwrap();

        assert_eq!(decoded.perspective_seq, original.perspective_seq);
        assert_eq!(decoded.idempotency_key, original.idempotency_key);
        assert_append_eq(&decoded.append, &original.append);
    }

    /// The aux dispatcher answers `gather_pending` and the decoded intents
    /// (via the proto round-trip) equal the stored ones — append fidelity.
    #[tokio::test]
    async fn dispatcher_gather_pending_preserves_appends() {
        let store = Arc::new(InMemIntentStore::new());
        let i1 = rich_intent(seq(1, 0, 1), Some([1u8; 16]));
        let i2 = rich_intent(seq(2, 0, 1), None);
        store.put(i1.clone()).unwrap();
        store.put(i2.clone()).unwrap();
        let dispatch = build_intent_dispatcher(store, VoterChanges::default());

        let ask = postcard::to_stdvec(&None::<PerspectiveSeq>).unwrap();
        let outcome = dispatch(INTENT_GATHER_PENDING_TAG, &ask).await;
        let DispatchOutcome::Ok(bytes) = outcome else {
            panic!("expected Ok");
        };
        let view: WireView = postcard::from_bytes(&bytes).unwrap();
        let decoded = view.into_view().unwrap().pending;

        assert_eq!(decoded.len(), 2);
        // pending() is ascending by seq.
        assert_eq!(decoded[0].perspective_seq, i1.perspective_seq);
        assert_eq!(decoded[0].idempotency_key, i1.idempotency_key);
        assert_append_eq(&decoded[0].append, &i1.append);
        assert_eq!(decoded[1].perspective_seq, i2.perspective_seq);
        assert_eq!(decoded[1].idempotency_key, i2.idempotency_key);
        assert_append_eq(&decoded[1].append, &i2.append);
    }

    /// The `intent_put` arm decodes a fanned `Vec<WireIntent>` and durably
    /// records every intent in the peer's store — the server side of the
    /// producer's quorum intent-write (ADR-047 phase 5c, W12 batched).
    /// The Ok reply is a `Vec<bool>` (one true per durable intent).
    #[tokio::test]
    async fn dispatcher_intent_put_stores_fanned_intent() {
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let dispatch = build_intent_dispatcher(Arc::clone(&store), VoterChanges::default());

        let one = rich_intent(seq(7, 3, 2), Some([0xa1u8; 16]));
        let two = rich_intent(seq(7, 4, 2), Some([0xa2u8; 16]));
        let three = rich_intent(seq(7, 5, 2), None);
        let wires: Vec<WireIntent> = [&one, &two, &three]
            .iter()
            .map(|i| WireIntent::from(*i))
            .collect();
        let payload = postcard::to_stdvec(&wires).unwrap();
        let outcome = dispatch(INTENT_PUT_TAG, &payload).await;
        let DispatchOutcome::Ok(bytes) = outcome else {
            panic!("expected Ok ack");
        };
        // Reply body is `Vec<bool>` — one ack per input intent.
        let acks: Vec<bool> = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(acks.len(), 3, "one ack per input");
        assert!(acks.iter().all(|b| *b), "all three durably stored");

        // The intents now round-trip out of the peer's store, appends intact.
        let pending = store.pending().unwrap();
        assert_eq!(pending.len(), 3, "all three fanned intents stored");
        assert_eq!(pending[0].perspective_seq, one.perspective_seq);
        assert_append_eq(&pending[0].append, &one.append);
        assert_eq!(pending[1].perspective_seq, two.perspective_seq);
        assert_append_eq(&pending[1].append, &two.append);
        assert_eq!(pending[2].perspective_seq, three.perspective_seq);
        assert_append_eq(&pending[2].append, &three.append);
    }

    /// I-L7: a write intent whose payload is not sealed is not stored, and
    /// the batch it came in is not acked.
    #[tokio::test]
    async fn dispatcher_intent_put_refuses_an_unsealed_payload() {
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let dispatch = build_intent_dispatcher(Arc::clone(&store), VoterChanges::default());
        let good = rich_intent(seq(7, 3, 2), None);
        let mut bad = rich_intent(seq(7, 4, 2), None);
        bad.append.delta.payload = b"an object name in clear".to_vec();
        let wires: Vec<WireIntent> = [&good, &bad].map(WireIntent::from).to_vec();
        let outcome = dispatch(INTENT_PUT_TAG, &postcard::to_stdvec(&wires).unwrap()).await;
        assert!(matches!(outcome, DispatchOutcome::ParseError));
        assert!(store.pending().unwrap().is_empty());
    }

    /// I-V3 (adversary F2): `intent_seal_and_gather` returns what the
    /// replica holds, and after it `intent_put` acks nothing. A store that
    /// cannot be sealed answers `NotServed`, so its voter is not removed.
    #[tokio::test]
    async fn dispatcher_seal_and_gather_ends_the_replicas_acks() {
        let store: Arc<dyn IntentStore> = Arc::new(
            crate::intent_seal::SealableIntentStore::volatile(Arc::new(InMemIntentStore::new())),
        );
        let dispatch = build_intent_dispatcher(Arc::clone(&store), VoterChanges::default());
        let put = |i: &WriteIntent| postcard::to_stdvec(&vec![WireIntent::from(i)]).unwrap();
        let held = rich_intent(seq(9, 1, 2), Some([0xb1u8; 16]));
        assert!(matches!(
            dispatch(INTENT_PUT_TAG, &put(&held)).await,
            DispatchOutcome::Ok(_)
        ));

        let DispatchOutcome::Ok(bytes) = dispatch(INTENT_SEAL_AND_GATHER_TAG, &[]).await else {
            panic!("a sealable store must seal");
        };
        let view: WireView = postcard::from_bytes(&bytes).unwrap();
        assert!(view.sealed);
        assert_eq!(
            view.pending.len(),
            1,
            "the seal returns what the replica held"
        );

        let late = rich_intent(seq(9, 2, 2), Some([0xb2u8; 16]));
        let acked = match dispatch(INTENT_PUT_TAG, &put(&late)).await {
            DispatchOutcome::Ok(b) => postcard::from_bytes::<Vec<bool>>(&b)
                .unwrap()
                .into_iter()
                .any(|a| a),
            _ => false,
        };
        assert!(!acked, "a sealed replica acked an intent");
        assert_eq!(store.pending_len().unwrap(), 1);

        // ADR-047 R3-9: sealed by a leader that says when, and told that it stays.
        let at = |request| postcard::to_stdvec(&FenceStamp { term: 1, request }).unwrap();
        let sealed = dispatch(INTENT_SEAL_AND_GATHER_TAG, &at(2)).await;
        assert!(matches!(sealed, DispatchOutcome::Ok(_)));
        for (request, lifted) in [(1, false), (3, true)] {
            let DispatchOutcome::Ok(said) = dispatch(INTENT_LIFT_SEAL_TAG, &at(request)).await
            else {
                panic!("no answer");
            };
            assert_eq!(postcard::from_bytes::<bool>(&said).unwrap(), lifted);
        }
        let put = dispatch(INTENT_PUT_TAG, &put(&late)).await;
        assert!(matches!(put, DispatchOutcome::Ok(_)));
        assert_eq!(store.pending_len().unwrap(), 2);

        let plain: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let plain_dispatch = build_intent_dispatcher(plain, VoterChanges::default());
        assert!(matches!(
            plain_dispatch(INTENT_SEAL_AND_GATHER_TAG, &[]).await,
            DispatchOutcome::NotServed
        ));
    }

    /// ADR-047 R3-13: a voter's answer to a put names the last change of voters
    /// that its Raft log has, as of after the put.
    #[tokio::test]
    async fn the_answer_to_a_put_names_the_newest_voters() {
        let changes = VoterChanges::default();
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let dispatch = build_intent_dispatcher(store, changes.clone());
        let intent = rich_intent(seq(9, 1, 2), None);
        let put = postcard::to_stdvec(&vec![WireIntent::from(&intent)]).unwrap();
        let named = || async {
            let DispatchOutcome::Ok(bytes) = dispatch(INTENT_PUT_TAG, &put).await else {
                panic!("expected Ok");
            };
            let answer: PutAnswer = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(answer.held, [true]);
            answer.voters
        };
        assert_eq!(named().await, None);
        let leader = openraft::vote::leader_id_adv::LeaderId {
            term: 3,
            node_id: 1,
        };
        let entry = openraft::LogId::new(leader, 7);
        changes.installed(entry);
        assert_eq!(named().await, Some(entry));
    }

    /// I-L16: a promise asked for over the wire binds the replica's acks, and
    /// its answer says so.
    #[tokio::test]
    async fn dispatcher_gather_makes_the_replica_promise() {
        let store: Arc<dyn IntentStore> = Arc::new(
            crate::intent_seal::SealableIntentStore::volatile(Arc::new(InMemIntentStore::new())),
        );
        let dispatch = build_intent_dispatcher(Arc::clone(&store), VoterChanges::default());
        let floor = Some(seq(9, 1, 2));
        let ask = postcard::to_stdvec(&floor).unwrap();
        let DispatchOutcome::Ok(bytes) = dispatch(INTENT_GATHER_PENDING_TAG, &ask).await else {
            panic!("expected Ok");
        };
        let view: WireView = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(view.promise, floor);

        let batch = [seq(9, 1, 2), seq(9, 2, 2)].map(|s| WireIntent::from(&rich_intent(s, None)));
        let put = postcard::to_stdvec(&batch.to_vec()).unwrap();
        let DispatchOutcome::Ok(bytes) = dispatch(INTENT_PUT_TAG, &put).await else {
            panic!("expected Ok");
        };
        let held: Vec<bool> = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(held, [false, true]);
    }

    /// A malformed `intent_put` payload degrades to `ParseError` (a non-ack)
    /// rather than recording garbage — the producer counts it as a non-ack.
    #[tokio::test]
    async fn dispatcher_intent_put_bad_payload_is_parse_error() {
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let dispatch = build_intent_dispatcher(Arc::clone(&store), VoterChanges::default());
        let outcome = dispatch(INTENT_PUT_TAG, &[0xff, 0x00, 0x13, 0x37]).await;
        assert!(matches!(outcome, DispatchOutcome::ParseError));
        assert_eq!(store.pending_len().unwrap(), 0, "nothing recorded");
    }

    /// An unknown tag falls through to `UnknownTag` (the listener maps it to
    /// the same `ParseError` wire status a truly-unknown tag gets).
    #[tokio::test]
    async fn dispatcher_unknown_tag_falls_through() {
        let store = Arc::new(InMemIntentStore::new());
        let dispatch = build_intent_dispatcher(store, VoterChanges::default());
        let outcome = dispatch("not_an_intent_tag", &[]).await;
        assert!(matches!(outcome, DispatchOutcome::UnknownTag));
    }

    /// The aux tags do not collide with the Raft tags or each other.
    #[test]
    fn intent_tags_distinct_from_raft_tags() {
        let aux_tags = [
            INTENT_GATHER_PENDING_TAG,
            INTENT_PUT_TAG,
            INTENT_RESTORED_TAG,
            INTENT_GIVE_UP_TAG,
            CONSUMER_POSITIONS_TAG,
        ];
        for raft_tag in ["append_entries", "vote", "full_snapshot"] {
            for it in aux_tags {
                assert_ne!(it, raft_tag);
            }
        }
        // The aux tags are pairwise distinct.
        for i in 0..aux_tags.len() {
            for j in (i + 1)..aux_tags.len() {
                assert_ne!(aux_tags[i], aux_tags[j]);
            }
        }
    }

    /// ADR-040 §D6.2 — `shard_base_page` is refused until a source is
    /// registered, then routed to it with the dispatcher's shard and the
    /// request bytes intact.
    #[tokio::test]
    async fn shard_aux_dispatcher_routes_shard_base_pages_to_the_registered_source() {
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let shard = ShardId(uuid::Uuid::from_u128(7));
        let base: SharedShardBaseSource = Arc::new(std::sync::OnceLock::new());
        let dispatch = build_shard_aux_dispatcher(
            store,
            Arc::new(Vec::new),
            shard,
            Arc::clone(&base),
            LeaderCalls {
                barrier: Arc::new(|| Box::pin(async { None })),
                read_index: Arc::new(|| Box::pin(async { None })),
                rights: Arc::new(|_| Box::pin(async { Err(LogError::Unavailable) })),
                give_up: Arc::new(|_| false),
                pins: Arc::new(|_| Box::pin(async { Err(LogError::Unavailable) })),
                leases: Arc::new(|_| Box::pin(async { Err(LogError::Unavailable) })),
            },
            None,
            VoterChanges::default(),
        );
        let req = postcard::to_stdvec(&serde_bytes::ByteBuf::from(vec![1u8, 2, 3])).unwrap();
        assert!(matches!(
            dispatch(SHARD_BASE_PAGE_TAG, &req).await,
            DispatchOutcome::NotServed
        ));
        // Who does not lead says so for each question to a leader, and a
        // broken question is another matter.
        let keys = postcard::to_stdvec(&Vec::<[u8; 32]>::new()).unwrap();
        let of_leader = [
            (READ_INDEX_TAG, &[][..]),
            (READ_BARRIER_TAG, &[]),
            (RIGHTS_BARRIER_TAG, &keys),
        ];
        for (tag, asked) in of_leader {
            let answer = dispatch(tag, asked).await;
            assert!(matches!(answer, DispatchOutcome::NotServed), "{tag}");
        }
        for tag in [SHARD_BASE_PAGE_TAG, RIGHTS_BARRIER_TAG, READ_PINS_TAG] {
            let answer = dispatch(tag, &[0xff; 3]).await;
            assert!(matches!(answer, DispatchOutcome::ParseError), "{tag}");
        }
        let _ = base.set(Arc::new(
            |s: ShardId, r: Vec<u8>| -> BoxFuture<'static, Option<Vec<u8>>> {
                Box::pin(async move {
                    let mut out = s.0.as_bytes().to_vec();
                    out.extend(r);
                    Some(out)
                })
            },
        ));
        let DispatchOutcome::Ok(bytes) = dispatch(SHARD_BASE_PAGE_TAG, &req).await else {
            panic!("expected Ok once a source is registered");
        };
        let resp: serde_bytes::ByteBuf = postcard::from_bytes(&bytes).unwrap();
        let mut want = shard.0.as_bytes().to_vec();
        want.extend([1u8, 2, 3]);
        assert_eq!(resp.into_vec(), want);
    }

    /// A leader that has the pin 5, and can do nothing with it.
    fn looks_only() -> PinsFn {
        Arc::new(|call| {
            Box::pin(async move {
                match call {
                    PinCall::Look => Ok(PinAnswer::There(vec![uuid::Uuid::from_u128(5)])),
                    _ => Err(LogError::Unavailable),
                }
            })
        })
    }

    /// A call that failed has no answer.
    async fn assert_looks_only(dispatch: &ShardDispatch) {
        let id = uuid::Uuid::from_u128(5);
        let tenant = kiseki_common::ids::OrgId(id);
        for (call, served) in [
            (PinCall::Look, true),
            (PinCall::Release { tenant, id }, false),
        ] {
            let call = postcard::to_stdvec(&call).unwrap();
            let said = match dispatch(READ_PINS_TAG, &call).await {
                DispatchOutcome::Ok(bytes) => Some(postcard::from_bytes(&bytes).unwrap()),
                _ => None,
            };
            assert_eq!(said, served.then(|| PinAnswer::There(vec![id])));
        }
    }

    /// P3 — the composed shard aux dispatcher serves `consumer_positions`
    /// (postcard round-trip of `Vec<(String, u64)>`, re-invoking the
    /// source per request) AND still falls through to the intent arms /
    /// `UnknownTag` for everything else.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // One dispatcher, each of its calls.
    async fn shard_aux_dispatcher_serves_consumer_positions_round_trip() {
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let positions = Arc::new(std::sync::Mutex::new(vec![("hydrator".to_owned(), 42u64)]));
        let source = Arc::clone(&positions);
        let dispatch = build_shard_aux_dispatcher(
            Arc::clone(&store),
            Arc::new(move || source.lock().unwrap().clone()),
            ShardId(uuid::Uuid::from_u128(1)),
            Arc::new(std::sync::OnceLock::new()),
            LeaderCalls {
                barrier: Arc::new(|| Box::pin(async { Some(42) })),
                read_index: Arc::new(|| Box::pin(async { Some(7) })),
                // It has the key of ones and not the one of twos.
                rights: Arc::new(|keys| {
                    Box::pin(async move {
                        match keys[..] {
                            [[1, ..], ..] => Ok(43),
                            [[2, ..], ..] => {
                                Err(LogError::KeyOutOfRange(ShardId(uuid::Uuid::nil())))
                            }
                            _ => Err(LogError::Unavailable),
                        }
                    })
                }),
                give_up: Arc::new(|asked| asked == seq(1, 0, 1)),
                pins: looks_only(),
                leases: Arc::new(|_| Box::pin(async { Ok(LeaseSaid::NotHere) })),
            },
            None,
            VoterChanges::default(),
        );
        assert_looks_only(&dispatch).await;

        // Round-trip: request body is `()` (empty postcard), response
        // decodes to exactly the source pairs.
        let outcome = dispatch(CONSUMER_POSITIONS_TAG, &postcard::to_stdvec(&()).unwrap()).await;
        let DispatchOutcome::Ok(bytes) = outcome else {
            panic!("expected Ok");
        };
        let decoded: Vec<(String, u64)> = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, vec![("hydrator".to_owned(), 42)]);

        // The source is re-read per request — a fresher report is
        // visible on the next dispatch.
        positions.lock().unwrap()[0].1 = 99;
        let DispatchOutcome::Ok(bytes) =
            dispatch(CONSUMER_POSITIONS_TAG, &postcard::to_stdvec(&()).unwrap()).await
        else {
            panic!("expected Ok");
        };
        let decoded: Vec<(String, u64)> = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, vec![("hydrator".to_owned(), 99)]);

        // The I-V3 barrier arm answers the barrier closure's position.
        let DispatchOutcome::Ok(bytes) =
            dispatch(READ_BARRIER_TAG, &postcard::to_stdvec(&()).unwrap()).await
        else {
            panic!("expected Ok from the read-barrier arm");
        };
        assert_eq!(postcard::from_bytes::<u64>(&bytes).unwrap(), 42);

        // ADR-059 D7: "not here" is an answer. "I can't tell" is none.
        for (key, said) in [(1u8, Some(Some(43))), (2, Some(None)), (3, None)] {
            let keys = postcard::to_stdvec(&vec![[key; 32]]).unwrap();
            let answer = match dispatch(RIGHTS_BARRIER_TAG, &keys).await {
                DispatchOutcome::Ok(bytes) => {
                    Some(postcard::from_bytes::<Option<u64>>(&bytes).unwrap())
                }
                _ => None,
            };
            assert_eq!(answer, said);
        }
        // One request cannot make a leader look for any number of keys.
        for (more, served) in [(0, true), (1, false)] {
            let keys = postcard::to_stdvec(&vec![[1u8; 32]; RIGHTS_BARRIER_MAX_KEYS + more]);
            let answer = dispatch(RIGHTS_BARRIER_TAG, &keys.unwrap()).await;
            assert_eq!(matches!(answer, DispatchOutcome::Ok(_)), served);
        }

        // A read-index-only dispatcher (the control group) serves the tag
        // and nothing else.
        let only = build_read_index_dispatcher(Arc::new(|| Box::pin(async { Some(9) })));
        let DispatchOutcome::Ok(bytes) =
            only(READ_INDEX_TAG, &postcard::to_stdvec(&()).unwrap()).await
        else {
            panic!("expected Ok from the read-index-only dispatcher");
        };
        assert_eq!(postcard::from_bytes::<u64>(&bytes).unwrap(), 9);
        assert!(matches!(
            only(READ_BARRIER_TAG, &[]).await,
            DispatchOutcome::UnknownTag
        ));

        for (asked, takes) in [(1, true), (2, false)] {
            let asked = postcard::to_stdvec(&seq(asked, 0, 1)).unwrap();
            let DispatchOutcome::Ok(noted) = dispatch(INTENT_GIVE_UP_TAG, &asked).await else {
                panic!("expected Ok from the give-up arm");
            };
            assert_eq!(noted, postcard::to_stdvec(&takes).unwrap());
        }

        // The I-CS2 read-index arm answers its own closure, not the barrier.
        let DispatchOutcome::Ok(bytes) =
            dispatch(READ_INDEX_TAG, &postcard::to_stdvec(&()).unwrap()).await
        else {
            panic!("expected Ok from the read-index arm");
        };
        assert_eq!(postcard::from_bytes::<u64>(&bytes).unwrap(), 7);

        // The intent arms still work through the composed dispatcher...
        let intent = rich_intent(seq(1, 0, 1), None);
        store.put(intent.clone()).unwrap();
        let ask = postcard::to_stdvec(&None::<PerspectiveSeq>).unwrap();
        let DispatchOutcome::Ok(bytes) = dispatch(INTENT_GATHER_PENDING_TAG, &ask).await else {
            panic!("expected Ok from intent arm");
        };
        let view: WireView = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(view.pending.len(), 1);
        // ...and unknown tags still fall through.
        assert!(matches!(
            dispatch("not_an_aux_tag", &[]).await,
            DispatchOutcome::UnknownTag
        ));
    }
}
