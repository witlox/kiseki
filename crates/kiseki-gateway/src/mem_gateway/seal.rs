//! The content of a write, cut, sealed, and not sent yet.

use std::sync::Arc;

use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{ChunkId, NamespaceId, OrgId};
use kiseki_crypto::envelope;
use kiseki_crypto::keys::SystemMasterKey;

use super::{pieces_of, ChunkKeys, ChunkLanded, InMemoryGateway, Stopwatch};
use crate::error::GatewayError;

/// The pieces of one write. No other node has heard of them.
pub(super) struct Sealed {
    pub(super) master_key: Arc<SystemMasterKey>,
    pub(super) chunk_keys: ChunkKeys,
    /// Since when it relies on the chunks that were there already.
    pub(super) relied_since: Stopwatch,
    pub(super) hits: Hits,
    pub(super) landed: Vec<ChunkLanded>,
    /// Each piece's secret under the tenant's key, as `landed` has them.
    pub(super) wrapped_secrets: Vec<Vec<u8>>,
    /// What has to be sent, as `landed` has them. `None`: the chunk is there
    /// already, or goes in the delta.
    pub(super) staged: Vec<Option<envelope::Envelope>>,
    /// What goes in the delta.
    pub(super) inline_payloads: Vec<(ChunkId, Vec<u8>)>,
}

/// The references that a write took on chunks that were there already. They are given
/// up again, also if the request is, unless something may refer to the chunks by then.
pub(super) struct Hits {
    chunks: Arc<dyn AsyncChunkOps>,
    ids: Vec<ChunkId>,
}

impl Hits {
    /// Something refers to them, or may.
    pub(super) fn keep(&mut self) {
        self.ids.clear();
    }

    pub(super) async fn give_up(mut self) {
        while let Some(id) = self.ids.pop() {
            let _ = self.chunks.decrement_refcount(&id).await;
        }
    }
}

impl Drop for Hits {
    fn drop(&mut self) {
        if self.ids.is_empty() {
            return;
        }
        let (chunks, ids) = (Arc::clone(&self.chunks), std::mem::take(&mut self.ids));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(Self { chunks, ids }.give_up());
        }
    }
}

impl InMemoryGateway {
    /// Without the decrypt cache nothing would serve an inline write until the log is
    /// applied, so its bytes go in the small store at once. Only when it is known that
    /// it may be made: what nothing names stays for more than an hour (I-SF6).
    pub(super) fn keep_inline(&self, sealed: &mut Sealed) -> Result<(), GatewayError> {
        let (Some(store), Some((chunk_id, bytes))) =
            (&self.small_store, sealed.inline_payloads.first())
        else {
            return Ok(());
        };
        // KISEKI_DECRYPT_CACHE_TTL_MS=0: the operator chose zero plaintext exposure
        // over ack-path latency.
        if self.decrypt_cache.lock().is_enabled() {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let stored = store.put(
            &kiseki_common::inline_store::InlineKey::Object(chunk_id.0),
            bytes,
        );
        self.observe_put_phase("inline_store_put", started.elapsed());
        if let Err(e) = stored {
            // Small tier full / over budget → spill to the chunk tier (ADR-030
            // emergency response: disable inline, route to data tier).
            tracing::warn!(
                ?chunk_id,
                error = %e,
                "gateway write: small tier rejected put — spilling to chunk tier",
            );
            let env = postcard::from_bytes(bytes);
            let env = env.map_err(|e| GatewayError::Upstream(e.to_string()))?;
            sealed.inline_payloads.clear();
            sealed.staged = vec![Some(env)];
            for landed in &mut sealed.landed {
                landed.in_chunk_store = true;
            }
        }
        Ok(())
    }

    /// Cut `data` into pieces and seal those that are not stored yet. One small piece
    /// may go in the delta (`may_inline`).
    #[allow(clippy::too_many_lines)]
    pub(super) async fn seal_pieces(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        data: &[u8],
        may_inline: bool,
    ) -> Result<Sealed, GatewayError> {
        // Bug 4 fix: split payloads larger than MAX_PLAINTEXT_PER_CHUNK
        // across multiple chunks. Smaller payloads (the common case)
        // get a single-chunk composition, identical to the pre-fix
        // shape. The 0-byte case yields a 1-chunk composition with an
        // empty-payload chunk (POSIX `touch` / NFSv4 OPEN-CREATE).
        let raw_pieces: Vec<&[u8]> = pieces_of(data).collect();
        let pieces_len = raw_pieces.len();

        let mut landed: Vec<ChunkLanded> = Vec::with_capacity(pieces_len);
        let relied_since = Stopwatch::start();
        let mut hits = Hits {
            chunks: Arc::clone(&self.chunks),
            ids: Vec::new(),
        };
        // Envelopes are staged here and sent once the write is known to go
        // ahead, before anything in the log refers to them (I-L5).
        //
        // Staged envelopes alongside `landed`, indexed by piece. For
        // dedup-hit chunks the slot is `None` (no write to issue).
        let mut staged: Vec<Option<envelope::Envelope>> = Vec::with_capacity(pieces_len);
        // #129 — inline small-file ciphertexts collected during the
        // per-piece loop. When non-empty these ride on the
        // `AppendChunkAndDeltaRequest.inline_payloads` field; each
        // replica's state-machine apply writes them to its local
        // SmallObjectStore (ADR-022 rev-5) keyed by `chunk_id`
        // (ADR-030 §2 canonical key). Multi-node-correct: a GET on
        // any replica resolves the bytes from its local small store.
        let mut inline_payloads: Vec<(kiseki_common::ids::ChunkId, Vec<u8>)> = Vec::new();

        // GH #109: no key, no write — inline pieces included. GH #332: no
        // tenant keys, no write either.
        let master_key = self.master_key()?;
        let chunk_keys = self.chunk_keys(tenant).await?;
        // Each piece's secret wrapped under the tenant KEK, parallel to
        // `landed`; it rides on the chunk reference (ADR-003 Rev 2).
        let mut wrapped_secrets: Vec<Vec<u8>> = Vec::with_capacity(pieces_len);
        let compresses = self.compresses(tenant, namespace).await;
        for piece in raw_pieces {
            // From here on `stored` is what the chunk is (ADR-044 C1).
            let packed = if compresses {
                super::packed::packed(tenant, piece).await?
            } else {
                None
            };
            let stored = packed.as_ref().map_or(piece, |p| p.as_slice());
            // ADR-047 hot-path timer (per-piece chunk-id derivation —
            // HMAC-SHA256, ~100 µs/64 KiB localhost). Guard form emits
            // NO statement when `hot-path-trace` is OFF. The brief
            // says this should cover only the `derive_chunk_id` call;
            // since the guard lives until end-of-iter, we narrow the
            // measured region with an explicit inner scope.
            let (chunk_id, secret, wrapped) = {
                kiseki_tracing::hot_timer_guard!(_ht_derive = "gw.derive_chunk_id");
                self.chunk_identity(&chunk_keys, stored, packed.is_some())?
            };
            wrapped_secrets.push(wrapped);

            // Inline-eligibility is decided up front (hoisted from
            // the inline branch below; routing-neutral — all pool
            // inputs are loop-invariant). NOTE: the dedup preflight
            // below must run for inline-bound pieces TOO — the
            // adversary review of the #226 100k attempt refuted the
            // "inline content never enters the chunk store" premise
            // via the ADR-030 spillover arm in this very function
            // (small tier over budget → inline-eligible bytes land in
            // the chunk tier). Skipping the preflight then breaks
            // refcount symmetry: a later inline comp referencing the
            // same chunk_id never increments, and ITS delete
            // decrements an unowned count → GC frees another
            // object's data. A lock-free presence probe (bloom /
            // negative cache) is the sanctioned way to cut this cost.
            let stored_len = stored.len() as u64;
            let will_inline = pieces_len == 1 && may_inline && self.small_store.is_some();

            // Dedup short-circuit: if the chunk already exists, skip
            // the per-write HKDF + AEAD seal + nonce-RNG and just
            // bump the refcount. `try_increment_if_exists` does this
            // in ONE critical section (one SyncBridge round-trip)
            // instead of the two-step `refcount` + `increment_refcount`
            // pattern, which dominated the post-dedup-fix flamegraph.
            //
            // Also fixes the long-standing double-increment that
            // happened in the legacy seal-then-dedup path: chunk
            // store's `write_chunk` ALREADY increments on dedup
            // (returns is_new=false); the gateway's `else` branch
            // would then increment AGAIN. This pre-seal route
            // increments exactly once.
            let place = self.placement_of(&chunk_id);
            if let Ok(Some(_)) = self.chunks.try_increment_at(&chunk_id, &place).await {
                hits.ids.push(chunk_id);
                landed.push(ChunkLanded {
                    place,
                    id: chunk_id,
                    // The tag is stored apart: as long as what is sealed.
                    ciphertext_len: stored_len,
                    in_chunk_store: true,
                    is_packed: packed.is_some(),
                });
                staged.push(None);
                continue;
            }
            // Either the chunk didn't exist (Ok(None)) or the
            // try-increment errored — fall through to the normal
            // seal + write_chunk path.

            let encrypt_started = std::time::Instant::now();
            let env = kiseki_crypto::object_key::seal_object(
                &self.aead,
                &master_key,
                &chunk_id,
                &secret,
                stored,
            )
            .map_err(|e| {
                tracing::warn!(?chunk_id, error = %e, "gateway write: seal_object failed");
                GatewayError::Upstream(e.to_string())
            })?;
            self.observe_put_phase("encrypt", encrypt_started.elapsed());
            let ciphertext_len = env.ciphertext.len() as u64;

            // Inline path eligibility is per-chunk: a multi-chunk PUT
            // never goes inline (each chunk is large by definition).
            // Single-chunk PUTs ≤ inline_threshold still take the
            // fast path so small-object storage is unchanged.
            //
            // ADR-048 §"Decision" + ADR-024 amendment §"three-tier"
            // routing and the ADR-030 §3 per-shard threshold are
            // decided in `will_inline` ABOVE the dedup preflight (so
            // inline-bound pieces skip the global-mutex probe that
            // can only miss for them).
            if will_inline {
                // GH #196: postcard, not JSON. The inline path's
                // `env_bytes` rides into SmallObjectStore AND fans
                // out via the Raft delta; JSON used to inflate each
                // ciphertext byte to ~4 chars + comma through
                // `itoa::write` (~8% of node1 CPU on the 2026-06-03
                // flamegraph). postcard is length-prefix + memcpy.
                let env_bytes = postcard::to_stdvec(&env).map_err(|e| {
                    tracing::warn!(?chunk_id, error = %e, "gateway write: inline encode failed");
                    GatewayError::Upstream(e.to_string())
                })?;
                if self.decrypt_cache.lock().is_enabled() {
                    // The ack-path `small_store.put` (the #212-timed
                    // serial fsync) is gone: the durable copy rides
                    // the delta (`inline_payloads`) — EVERY replica's
                    // state-machine apply, leader included, writes it to
                    // its local SmallObjectStore under group commit
                    // (ADR-030 §2, keyed by `chunk_id`). Pre-apply
                    // read-your-writes is served by the decrypt
                    // cache: `piece` IS the full chunk plaintext (the
                    // `pieces_len == 1` gate above), keyed exactly as
                    // the GET cache hit expects.
                    //
                    // `to_vec` runs BEFORE taking the cache lock so
                    // the memcpy never serializes concurrent GET
                    // readers (same discipline as the GET miss path).
                    let plaintext = piece.to_vec();
                    let inline_cache_started = std::time::Instant::now();
                    self.decrypt_cache
                        .lock()
                        .insert(chunk_id, plaintext, chunk_keys.not_after);
                    self.observe_put_phase("inline_cache_insert", inline_cache_started.elapsed());
                }
                tracing::debug!(
                    ?chunk_id,
                    inline_threshold = self.inline_threshold,
                    "gateway write: inline path (staged for delta)",
                );
                inline_payloads.push((chunk_id, env_bytes));
                staged.push(None);
            } else {
                tracing::debug!(
                    ?chunk_id,
                    ciphertext_len,
                    "gateway write: chunk path → staged",
                );
                staged.push(Some(env));
            }
            landed.push(ChunkLanded {
                place,
                id: chunk_id,
                ciphertext_len,
                in_chunk_store: !will_inline,
                is_packed: packed.is_some(),
            });
        }
        Ok(Sealed {
            master_key,
            chunk_keys,
            relied_since,
            hits,
            landed,
            wrapped_secrets,
            staged,
            inline_payloads,
        })
    }
}
