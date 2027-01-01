//! `ReadSealed` and `ReadSealedKeys`: content that the client opens itself (`I-NG6c`, ADR-042
//! §10.1). The second gives the ciphertext over the sealed link (ADR-056).

use std::sync::Arc;

use kiseki_audit::operations::Operation;
use kiseki_common::ids::CompositionId;
use kiseki_crypto::aead::{random_key, vouch};
use kiseki_proto::native_contract::{BindingId, RequestPrincipal};
use kiseki_proto::v1::native as np;
use parking_lot::Mutex;
use tonic::Status;

use super::recording::Asking;
use super::sealed_link::tickets::Asker;
use super::server::{
    comp_from_proto, etag_for, map_gateway_error, ns_from_proto, require_control, ServerImpl,
};
use crate::mem_gateway::pieces::{HasRoom, SealedPart, SealedPiece};
use crate::ops::{ReadRequest, ReadSurface};
use crate::recording::{moved, refused, saw};

fn to_proto(piece: SealedPiece) -> np::SealedPiece {
    np::SealedPiece {
        start: piece.start,
        length: piece.len,
        compressed: piece.is_packed,
        chunk_id: piece.chunk.0.to_vec(),
        nonce: piece.nonce.to_vec(),
        tag: piece.tag.to_vec(),
        ciphertext: piece.ciphertext,
        dek: piece.dek.to_vec(),
    }
}

/// Who waits for the answer, as far as the connection says.
fn asker(by: &Asking<'_>) -> Asker {
    let named = |name: String| Asker::Known(Arc::from(name));
    match (by.who.identity(), by.principal.certificate()) {
        (Some(who), _) => named(format!("{}#{}", who.issuer, who.subject)),
        (None, Some(certificate)) => Asker::With(certificate),
        (None, None) => named(by.principal.cert_san_canonical().to_owned()),
    }
}

impl ServerImpl {
    /// Native `ReadSealed`: pieces of an object as they are stored, each with its key. Whoever may
    /// read the object may have them, in a bucket that the two admins opened for it.
    ///
    /// # Errors
    /// As `GetObject`. `Status::FailedPrecondition`: the bucket is not open for it, or TLS did not
    /// check the client's certificate: a key goes over no other connection. Or this server keeps no
    /// records, and each key that is given has to be on one.
    /// `Status::OutOfRange`: a piece of the object is too long for an answer.
    pub async fn read_sealed(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::ReadSealedRequest,
    ) -> Result<np::ReadSealedResponse, Status> {
        let cf = require_control(&req.control)?;
        let by = self.asks(principal, cf, Operation::ReadSealed).await?;
        let act = Box::pin(async {
            let (id, part) = self.sealed_for(&by, &req, None, &|_| true).await?;
            Ok(np::ReadSealedResponse {
                etag: Some(etag_for(id)),
                size: part.size,
                pieces: part.pieces.into_iter().map(to_proto).collect(),
            })
        });
        self.recorded(&by, act).await
    }

    /// Native `ReadSealedKeys`: the same pieces without the ciphertext, which waits at the sealed
    /// link for who presents the ticket in the answer.
    ///
    /// # Errors
    /// As [`Self::read_sealed`]. `Status::FailedPrecondition`: this node has no sealed link.
    /// `Status::Unavailable`: it has no room for more that waits, or this client has much of it
    /// already. `Status::Unimplemented`: over gRPC.
    pub async fn read_sealed_keys(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::ReadSealedRequest,
    ) -> Result<np::ReadSealedKeysResponse, Status> {
        let cf = require_control(&req.control)?;
        let by = self.asks(principal, cf, Operation::ReadSealed).await?;
        let act = Box::pin(async {
            let link = self.sealed_link.as_ref();
            let no = if principal.binding_id() == BindingId::Grpc {
                Some(Status::unimplemented("only the framed binding has this"))
            } else if link.is_none() {
                Some(Status::failed_precondition("this node has no sealed link"))
            } else {
                None
            };
            let taken = Mutex::new(None);
            let has_room = |bytes| {
                let mut taken = taken.lock();
                // What was taken for an object that has the name no more.
                *taken = None;
                let tickets = link.map(|link| link.tickets());
                *taken = tickets.and_then(|of| of.room(by.who.tenant(), asker(&by), bytes));
                taken.is_some()
            };
            let (id, part) = self.sealed_for(&by, &req, no, &has_room).await?;
            let mut answer = np::ReadSealedKeysResponse {
                etag: Some(etag_for(id)),
                size: part.size,
                ..Default::default()
            };
            let room = taken.into_inner().filter(|_| !part.pieces.is_empty());
            if let (Some(link), Some(room)) = (link, room) {
                let why = |e: &dyn std::fmt::Display| Status::internal(e.to_string());
                let (key, ticket) = (random_key(), random_key());
                let key = key.map_err(|e| why(&e))?;
                let ticket = ticket.map_err(|e| why(&e))?;
                answer.seal_key = key.to_vec();
                answer.ticket = ticket.to_vec();
                link.address().clone_into(&mut answer.address);
                let apart = tokio::task::spawn_blocking(move || apart(part.pieces, &key)).await;
                let (pieces, sealed) = apart.map_err(|e| why(&e))?.map_err(|e| why(&e))?;
                answer.pieces = pieces;
                link.tickets().keep(*ticket, sealed, room);
            }
            Ok(answer)
        });
        self.recorded(&by, act).await
    }

    /// What `req` asks for, if it is given to who asks. `no`: why nobody gets it in this way.
    async fn sealed_for(
        &self,
        by: &Asking<'_>,
        req: &np::ReadSealedRequest,
        no: Option<Status>,
        has_room: HasRoom<'_>,
    ) -> Result<(CompositionId, SealedPart), Status> {
        use np::read_sealed_request::Key;
        let ns = ns_from_proto(req.namespace_id.as_ref())?;
        let against = if by.principal.valid_until_ms().is_none() {
            Some("keys are given only over a connection whose client certificate was checked")
        } else if self.recording.is_none() {
            Some("this server keeps no records of operations, and gives no keys")
        } else {
            None
        };
        if let Some(why) = against {
            saw(ns, None);
            refused();
            return Err(Status::failed_precondition(why));
        }
        if let Some(no) = no {
            saw(ns, None);
            return Err(no);
        }
        let who = by.who.clone();
        let read = |composition_id, surface| {
            let asked = ReadRequest {
                who: who.clone(),
                namespace_id: ns,
                composition_id,
                offset: req.from,
                length: u64::MAX,
                surface,
            };
            self.ops().read_sealed(asked, has_room)
        };
        let surface = ReadSurface::Object;
        let (id, part) = match &req.key {
            Some(Key::CompositionId(id)) => {
                let id = comp_from_proto(Some(id))?;
                let part = self.while_named((&who, ns), id, surface, |met| read(id, met));
                (id, part.await?)
            }
            Some(Key::Name(name)) if !name.is_empty() => {
                let lookup = || self.ops().lookup_object_by_name(&who, ns, name);
                let found = crate::ops::read_named(lookup, |id| read(id, surface)).await;
                let missing = || Status::not_found(format!("name not found: {name}"));
                found.map_err(map_gateway_error)?.ok_or_else(missing)?
            }
            _ => return Err(Status::invalid_argument("name or composition_id required")),
        };
        moved(part.pieces.iter().map(|piece| piece.len).sum());
        Ok((id, part))
    }
}

/// What the answer says of `pieces`, with a seal by `key` on each ciphertext, and the ciphertexts.
fn apart(
    pieces: Vec<SealedPiece>,
    key: &zeroize::Zeroizing<[u8; 32]>,
) -> Result<(Vec<np::SealedKey>, Vec<Vec<u8>>), kiseki_crypto::error::CryptoError> {
    let parts = (0..).zip(pieces).map(|(place, mut piece)| {
        let sealed = std::mem::take(&mut piece.ciphertext);
        let said = np::SealedKey {
            piece: Some(to_proto(piece)),
            // An answer has no more than 64 MiB, or one piece of as much.
            stored: u32::try_from(sealed.len()).unwrap_or(u32::MAX),
            seal: vouch(key, place, &sealed)?.to_vec(),
        };
        Ok((said, sealed))
    });
    parts
        .collect::<Result<Vec<_>, _>>()
        .map(|all| all.into_iter().unzip())
}
