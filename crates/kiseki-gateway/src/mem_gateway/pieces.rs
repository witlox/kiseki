//! Where the pieces of an object are, how they come out of the stores, and the ones that a client
//! opens itself (`I-NG6c`, ADR-042 §10.1).

use kiseki_common::ids::{ChunkId, ChunkRef, NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::tenancy::DedupPolicy;
use kiseki_composition::Composition;
use kiseki_crypto::envelope::Envelope;
use kiseki_crypto::object_key::{derive_object_dek_and_nonce, packed_len};
use zeroize::Zeroizing;

use super::{InMemoryGateway, MAX_PLAINTEXT_PER_CHUNK, SMALL_AT_MOST};
use crate::error::GatewayError;
use crate::ops::ReadRequest;

/// A piece of an object.
pub(super) struct PieceAt {
    /// Which one.
    index: usize,
    pub(super) chunk: ChunkRef,
    /// Where its content begins in the object.
    pub(super) start: usize,
    /// How long its content is.
    pub(super) len: usize,
}

impl PieceAt {
    /// How long its ciphertext is.
    fn stored(&self) -> u64 {
        let packed = packed_len(&self.chunk.wrapped_secret);
        packed.map_or(self.len as u64, u64::from)
    }
}

/// The pieces of `comp` that have anything of `[start, end)`. That is not empty, and within the
/// object.
pub(super) fn pieces_at(comp: &Composition, start: usize, end: usize) -> Vec<PieceAt> {
    let size = usize::try_from(comp.size).unwrap_or(usize::MAX);
    let mut at = 0_usize;
    let mut found = Vec::new();
    for (index, chunk) in comp.chunks.iter().enumerate() {
        // An object that came whole is cut on a grid. The parts of an upload are one piece each,
        // as long as they were sent.
        let len = if comp.chunk_plaintext_lens.is_empty() {
            size.saturating_sub(at).min(MAX_PLAINTEXT_PER_CHUNK)
        } else {
            let sent = comp.chunk_plaintext_lens.get(index).copied().unwrap_or(0);
            usize::try_from(sent).unwrap_or(usize::MAX)
        };
        if at >= end {
            break;
        }
        let after = at.saturating_add(len);
        if after > start && len > 0 {
            found.push(PieceAt {
                index,
                chunk: chunk.clone(),
                start: at,
                len,
            });
        }
        at = after;
    }
    found
}

/// What a client opens itself.
pub struct SealedPiece {
    /// Where its content begins in the object.
    pub start: u64,
    /// How long its content is.
    pub len: u64,
    /// Which chunk it is. Who opens it has to name it.
    pub chunk: ChunkId,
    /// What was sealed is the content compressed.
    pub is_packed: bool,
    /// As it is stored.
    pub nonce: [u8; 12],
    /// As it is stored.
    pub tag: [u8; 16],
    /// As it is stored.
    pub ciphertext: Vec<u8>,
    /// The key of this chunk, and of no other.
    pub dek: Zeroizing<[u8; 32]>,
}

/// Some of an object's pieces.
pub struct SealedPart {
    /// How long the object is.
    pub size: u64,
    /// Without a gap between them. None: what was asked for is not before the end.
    pub pieces: Vec<SealedPiece>,
}

/// Whether there is room for so many bytes of ciphertext. It is asked before any is read, and again
/// if the object has to be looked up again.
pub type HasRoom<'a> = &'a (dyn Fn(u64) -> bool + Send + Sync);

/// An answer has no more than this, unless it is one piece. That fits into a message of either
/// binding.
const IN_ONE_ANSWER: usize = 64 * 1024 * 1024;
/// What a piece takes in it beside its content, and more.
const BESIDE_CONTENT: usize = 256;

/// The first of `pieces`, as many as fit into an answer.
fn that_fit(pieces: Vec<PieceAt>) -> Vec<PieceAt> {
    let mut taken = 0_usize;
    let fits = move |piece: &PieceAt| {
        let is_first = taken == 0;
        taken = taken
            .saturating_add(piece.len)
            .saturating_add(BESIDE_CONTENT);
        is_first || taken <= IN_ONE_ANSWER
    };
    pieces.into_iter().take_while(fits).collect()
}

impl InMemoryGateway {
    /// Whether a client of `tenant` may open what is in `namespace` itself. The control plane says
    /// so. `None`: this node does not know what it says now.
    async fn client_decrypts(&self, tenant: OrgId, namespace: NamespaceId) -> Option<bool> {
        // Else a key opens what another tenant stored.
        if self.dedup_policy != DedupPolicy::TenantIsolated {
            return Some(false);
        }
        let control = self
            .control_read
            .read()
            .lock_or_die("mem_gateway.control_read")
            .clone();
        match control {
            Some(control) => control.client_decrypts(namespace, tenant).await,
            None => Some(false),
        }
    }

    /// Pieces of the object from `req.offset` on, sealed as they are stored, each with its key.
    /// How long `req.length` is has no meaning here.
    ///
    /// # Errors
    /// As a read. `PreconditionFailed`: the namespace is not one whose clients get keys.
    /// `ServiceUnavailable`: this node cannot tell whether it is, or has no room.
    /// `FileTooLarge`: a piece of it does not fit into an answer.
    pub(super) async fn sealed_part(
        &self,
        req: &ReadRequest,
        has_room: HasRoom<'_>,
    ) -> Result<SealedPart, GatewayError> {
        let comp = self.readable(req).await?;
        let tenant = req.who.tenant();
        // After the read floor, so the control plane was asked as lately as for any read.
        let is_open = self.client_decrypts(tenant, comp.namespace_id).await;
        let is_open = is_open.ok_or_else(|| {
            GatewayError::ServiceUnavailable(
                "this node does not hear from the control plane, and gives no keys".into(),
            )
        })?;
        if !is_open {
            crate::recording::refused();
            return Err(GatewayError::PreconditionFailed(
                kiseki_common::tenancy::SERVER_ONLY.into(),
            ));
        }
        let longest = comp.chunk_plaintext_lens.iter().max().copied();
        if longest.is_some_and(|len| len as usize > MAX_PLAINTEXT_PER_CHUNK) {
            return Err(GatewayError::FileTooLarge);
        }
        let size = usize::try_from(comp.size).unwrap_or(usize::MAX);
        let start = usize::try_from(req.offset).unwrap_or(usize::MAX);
        let wanted = that_fit(pieces_at(&comp, start, size));
        if !wanted.is_empty() && !has_room(wanted.iter().map(PieceAt::stored).sum()) {
            return Err(GatewayError::ServiceUnavailable(
                "this node keeps too much that is not fetched yet; try again".into(),
            ));
        }
        let mut pieces = Vec::new();
        for at in wanted {
            pieces.push(self.with_its_key(tenant, &comp, at).await?);
        }
        self.count_read(pieces.iter().map(|piece: &SealedPiece| piece.len).sum());
        Ok(SealedPart {
            size: comp.size,
            pieces,
        })
    }

    async fn with_its_key(
        &self,
        tenant: OrgId,
        comp: &Composition,
        at: PieceAt,
    ) -> Result<SealedPiece, GatewayError> {
        let sealed = self.sealed_piece(comp, &at).await?;
        // What is stored does not say for which chunk a key is made.
        if sealed.chunk_id != at.chunk.chunk_id {
            return Err(GatewayError::Upstream(
                "what is stored is another chunk".into(),
            ));
        }
        let (secret, _) = self.secret_of(tenant, &at.chunk).await?;
        // Sealed under an older epoch it has the key of that one.
        let master = self.master_key_for(sealed.system_epoch)?;
        let keys = derive_object_dek_and_nonce(&master, &sealed.chunk_id.0, &secret);
        let (dek, _) = keys.map_err(|e| GatewayError::Upstream(e.to_string()))?;
        Ok(SealedPiece {
            start: at.start as u64,
            len: at.len as u64,
            chunk: sealed.chunk_id,
            is_packed: packed_len(&at.chunk.wrapped_secret).is_some(),
            nonce: sealed.nonce,
            tag: sealed.auth_tag,
            ciphertext: sealed.ciphertext,
            dek,
        })
    }

    /// The piece as it is stored: in a slab (ADR-048), beside the log (ADR-030), on a device, or
    /// at a member that still has it.
    pub(super) async fn sealed_piece(
        &self,
        comp: &Composition,
        at: &PieceAt,
    ) -> Result<Envelope, GatewayError> {
        let chunk_id = &at.chunk.chunk_id;
        if let Some(sealed) = self.out_of_slab(comp, at).await {
            return Ok(sealed);
        }
        if let Some(ref store) = self.small_store {
            let key = kiseki_common::inline_store::InlineKey::Object(chunk_id.0);
            let there = store.get(&key).ok().flatten();
            if let Some(sealed) = there.and_then(|d| postcard::from_bytes(&d).ok()) {
                return Ok(sealed);
            }
        }
        // The exact length: an EC stripe is filled up with zeros, and a ciphertext can end in
        // some (GH #107).
        match self.chunks.read_chunk(chunk_id, Some(at.stored())).await {
            Ok(sealed) => Ok(sealed),
            Err(e) => {
                let shard = self.shard_of(comp)?;
                let sent = self.inline_from_member(shard, chunk_id, at.len <= SMALL_AT_MOST);
                sent.await.ok_or_else(|| {
                    tracing::warn!(?chunk_id, error = %e, "gateway read: chunks.read_chunk failed");
                    GatewayError::Upstream(e.to_string())
                })
            }
        }
    }

    /// The piece out of its slab, if it is in one that can be read.
    async fn out_of_slab(&self, comp: &Composition, at: &PieceAt) -> Option<Envelope> {
        let kiseki_common::ChunkRefLocation::Cold {
            slab_id,
            offset_in_slab,
            length,
            ..
        } = comp.location_for(at.index)
        else {
            return None;
        };
        let store = self
            .slab_store
            .read()
            .lock_or_die("mem_gateway.slab_store_read")
            .clone()?;
        let chunk_id = &at.chunk.chunk_id;
        let slab = tokio::task::spawn_blocking(move || store.get_slab(slab_id)).await;
        let Some(slab) = slab.ok().and_then(Result::ok) else {
            tracing::warn!(?chunk_id, slab_id = %slab_id.0, "gateway read: slab fetch failed");
            return None;
        };
        let start = usize::try_from(offset_in_slab).unwrap_or(usize::MAX);
        let end = start.saturating_add(length as usize);
        let Some(sealed) = slab.data.get(start..end) else {
            tracing::warn!(
                ?chunk_id,
                slab_id = %slab_id.0,
                offset_in_slab,
                length,
                slab_len = slab.data.len(),
                "gateway read: slab extract out of range",
            );
            return None;
        };
        // GH #196: postcard, as the compactor writes it.
        postcard::from_bytes(sealed).ok()
    }
}

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;

    fn lens(of: &[usize]) -> Vec<PieceAt> {
        let piece = |(index, len): (usize, &usize)| PieceAt {
            index,
            chunk: ChunkRef::without_secret(ChunkId([0; 32])),
            start: 0,
            len: *len,
        };
        of.iter().enumerate().map(piece).collect()
    }

    /// B3: an answer has one piece at least, and no more than fits into a message of either
    /// binding, however many small ones there are.
    #[test]
    fn an_answer_fits_into_a_message() {
        let most = MAX_PLAINTEXT_PER_CHUNK;
        assert_eq!(that_fit(lens(&[most, 1])).len(), 1);
        assert_eq!(that_fit(lens(&[1, most, 1])).len(), 1);
        assert_eq!(that_fit(lens(&[1, 2, 3])).len(), 3);
        assert_eq!(that_fit(lens(&[])).len(), 0);
        let many = that_fit(lens(&vec![6_700; 11_000])).len();
        let piece = kiseki_proto::v1::native::SealedPiece {
            start: u64::MAX,
            length: u64::MAX,
            compressed: true,
            chunk_id: vec![0; 32],
            nonce: vec![0; 12],
            tag: vec![0; 16],
            ciphertext: vec![0; 6_700],
            dek: vec![0; 32],
        };
        let each = prost::Message::encoded_len(&piece) + 8;
        let framed = postcard::to_allocvec(&piece).unwrap().len();
        assert!(each.max(framed) < 6_700 + BESIDE_CONTENT);
        assert!(many * each < kiseki_proto::native_contract::GRPC_MAX_MESSAGE);
        assert!((many + 1) * (6_700 + BESIDE_CONTENT) > IN_ONE_ANSWER);
    }
}
