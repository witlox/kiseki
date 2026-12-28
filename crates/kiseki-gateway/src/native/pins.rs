//! Read pins over the native API (`I-V4`, ADR-060 D8): to make one, to release it, and the
//! object verbs that answer by one. They are verbs of their own because the framed wire
//! has no room for another field in the messages that there are.

use kiseki_common::rights::Requester;
use kiseki_proto::native_contract::RequestPrincipal;
use kiseki_proto::v1::native as np;
use tonic::Status;

use super::server::{
    comp_from_proto, comp_to_proto, etag_for, map_gateway_error, ns_from_proto, require_control,
    ServerImpl,
};
use crate::ops::{ByPin, ObjectRef};
use crate::recording::moved;
use kiseki_audit::operations::Operation;

#[allow(clippy::result_large_err)]
fn by_pin(
    namespace: Option<&kiseki_proto::v1::NamespaceId>,
    pin_id: &[u8],
) -> Result<ByPin, Status> {
    let namespace = ns_from_proto(namespace)?;
    let pin = uuid::Uuid::from_slice(pin_id);
    let pin = pin.map_err(|_| Status::invalid_argument("pin_id: it has 16 bytes"))?;
    Ok(ByPin { namespace, pin })
}

/// Whoever sends an object's id. A name is taken as it is.
#[allow(clippy::result_large_err)]
fn object(which: Option<&np::PinnedObject>) -> Result<ObjectRef<'_>, Status> {
    use np::pinned_object::Key;
    match which.and_then(|which| which.key.as_ref()) {
        Some(Key::Name(name)) if !name.is_empty() => Ok(ObjectRef::Name(name)),
        Some(Key::CompositionId(id)) => Ok(ObjectRef::Id(comp_from_proto(Some(id))?)),
        _ => Err(Status::invalid_argument(
            "object: a name or a composition_id is required",
        )),
    }
}

impl ServerImpl {
    /// Native `MakeReadPin`: keep the namespace as it is now, for a while.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control or namespace;
    /// `Status::PermissionDenied` on SAN mismatch, or if the caller may not know of the
    /// namespace;
    /// `Status::NotFound`: there is no such namespace;
    /// `Status::FailedPrecondition`: it takes no pins;
    /// `Status::ResourceExhausted`: there are too many;
    /// `Status::Unimplemented`: this server has none;
    /// `Status::Unavailable`: not every shard answered. Nothing is kept then.
    pub async fn make_read_pin(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::MakeReadPinRequest,
    ) -> Result<np::MakeReadPinResponse, Status> {
        let cf = require_control(&req.control)?;
        let by = self.asks(principal, cf, Operation::Look).await?;
        let act = Box::pin(async {
            let who: &Requester = &by.who;
            let ns = ns_from_proto(req.namespace_id.as_ref())?;
            let made = self.ops().make_pin(who, ns, req.ttl_ms).await;
            let made = made.map_err(map_gateway_error)?;
            Ok(np::MakeReadPinResponse {
                pin_id: made.id.as_bytes().to_vec(),
                left_ms: made.left_ms,
            })
        });
        self.recorded(&by, act).await
    }

    /// Native `ReleaseReadPin`. One that is over already is no error.
    ///
    /// # Errors
    /// As [`Self::make_read_pin`]. `Status::Unavailable`: not every shard has answered;
    /// the pin ends by its time.
    pub async fn release_read_pin(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::ReleaseReadPinRequest,
    ) -> Result<np::ReleaseReadPinResponse, Status> {
        let cf = require_control(&req.control)?;
        let by = self.asks(principal, cf, Operation::Look).await?;
        let act = Box::pin(async {
            let pin = by_pin(req.namespace_id.as_ref(), &req.pin_id)?;
            let released = self.ops().release_pin(&by.who, pin).await;
            released.map_err(map_gateway_error)?;
            Ok(np::ReleaseReadPinResponse {})
        });
        self.recorded(&by, act).await
    }

    /// Native `GetObjectByPin`: the object as the pin has it.
    ///
    /// # Errors
    /// As [`Self::get_object`]. `Status::FailedPrecondition`: the pin is over, or its
    /// namespace takes none any more. `Status::Unavailable`: this node cannot answer by it;
    /// another one may.
    pub async fn get_object_by_pin(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::GetObjectByPinRequest,
    ) -> Result<np::GetObjectResponse, Status> {
        let cf = require_control(&req.control)?;
        let by = self.asks(principal, cf, Operation::Read).await?;
        let act = Box::pin(async {
            let pin = by_pin(req.namespace_id.as_ref(), &req.pin_id)?;
            let which = object(req.object.as_ref())?;
            let length = match req.range_end.checked_sub(req.range_start) {
                Some(length) if length > 0 => length,
                _ => u64::MAX,
            };
            let part = (req.range_start, length);
            let read = self.ops().read_pinned(&by.who, pin, which, part).await;
            let (id, read) = read.map_err(map_gateway_error)?;
            moved(read.data.len() as u64);
            Ok(np::GetObjectResponse {
                size: read.data.len() as u64,
                content_type: read.content_type.unwrap_or_default(),
                etag: Some(etag_for(id)),
                data: read.data,
                sealed_chunks: Vec::new(),
            })
        });
        self.recorded(&by, act).await
    }

    /// Native `HeadObjectByPin`: as [`Self::head_object`], as the pin has it. The etag is
    /// the object's id.
    ///
    /// # Errors
    /// As [`Self::get_object_by_pin`].
    pub async fn head_object_by_pin(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::HeadObjectByPinRequest,
    ) -> Result<np::HeadObjectResponse, Status> {
        let cf = require_control(&req.control)?;
        let by = self.asks(principal, cf, Operation::Look).await?;
        let act = Box::pin(async {
            let pin = by_pin(req.namespace_id.as_ref(), &req.pin_id)?;
            let which = object(req.object.as_ref())?;
            let told = self.ops().attributes_pinned(&by.who, pin, which).await;
            let (id, told) = told.map_err(map_gateway_error)?;
            Ok(np::HeadObjectResponse {
                size: told.size,
                content_type: told.content_type.unwrap_or_default(),
                etag: Some(etag_for(id)),
                last_modified_millis_since_epoch: told.written_ms.unwrap_or(0),
            })
        });
        self.recorded(&by, act).await
    }

    /// Native `ListObjectsByPin`: as [`Self::list_objects`], as the pin has it.
    ///
    /// # Errors
    /// As [`Self::get_object_by_pin`].
    pub async fn list_objects_by_pin(
        &self,
        principal: &dyn RequestPrincipal,
        req: np::ListObjectsByPinRequest,
    ) -> Result<np::ListObjectsResponse, Status> {
        let cf = require_control(&req.control)?;
        let by = self.asks(principal, cf, Operation::List).await?;
        let act = Box::pin(async {
            let pin = by_pin(req.namespace_id.as_ref(), &req.pin_id)?;
            let listed = self.ops().list_pinned(&by.who, pin, &req.prefix).await;
            let mut listed = listed.map_err(map_gateway_error)?;
            if req.limit > 0 {
                listed.truncate(req.limit as usize);
            }
            let objects = listed.into_iter().map(|listed| np::ObjectSummary {
                name: listed.key,
                composition_id: Some(comp_to_proto(listed.object)),
                size: listed.size,
                etag: Some(etag_for(listed.object)),
                last_modified_millis_since_epoch: listed.written_ms,
                file: listed.file.0.as_bytes().to_vec(),
            });
            Ok(np::ListObjectsResponse {
                objects: objects.collect(),
                continuation: Vec::new(),
            })
        });
        self.recorded(&by, act).await
    }
}
