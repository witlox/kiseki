//! `ReadSealed`: content that the client opens itself (`I-NG6c`, ADR-042 §10.1).

use kiseki_audit::operations::Operation;
use kiseki_proto::native_contract::RequestPrincipal;
use kiseki_proto::v1::native as np;
use tonic::Status;

use super::server::{
    comp_from_proto, etag_for, map_gateway_error, ns_from_proto, require_control, ServerImpl,
};
use crate::mem_gateway::pieces::{SealedPart, SealedPiece};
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
        use np::read_sealed_request::Key;
        let cf = require_control(&req.control)?;
        let by = self.asks(principal, cf, Operation::ReadSealed).await?;
        let act = Box::pin(async {
            let ns = ns_from_proto(req.namespace_id.as_ref())?;
            let against = if principal.valid_until_ms().is_none() {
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
            let who = by.who.clone();
            let read = |composition_id, surface| {
                self.ops().read_sealed(ReadRequest {
                    who: who.clone(),
                    namespace_id: ns,
                    composition_id,
                    offset: req.from,
                    length: u64::MAX,
                    surface,
                })
            };
            let surface = ReadSurface::Object;
            let (id, part) = match req.key {
                Some(Key::CompositionId(id)) => {
                    let id = comp_from_proto(Some(&id))?;
                    let part = self.while_named((&who, ns), id, surface, |met| read(id, met));
                    (id, part.await?)
                }
                Some(Key::Name(name)) if !name.is_empty() => {
                    let lookup = || self.ops().lookup_object_by_name(&who, ns, &name);
                    let found = crate::ops::read_named(lookup, |id| read(id, surface)).await;
                    let missing = || Status::not_found(format!("name not found: {name}"));
                    found.map_err(map_gateway_error)?.ok_or_else(missing)?
                }
                _ => return Err(Status::invalid_argument("name or composition_id required")),
            };
            let SealedPart { size, pieces } = part;
            moved(pieces.iter().map(|piece| piece.len).sum());
            Ok(np::ReadSealedResponse {
                etag: Some(etag_for(id)),
                size,
                pieces: pieces.into_iter().map(to_proto).collect(),
            })
        });
        self.recorded(&by, act).await
    }
}
