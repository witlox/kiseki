//! Read pins over the native binding (`I-V4`, ADR-060).

use std::time::{Duration, Instant};

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::ops::{
    ByPin, ListedObject, MadePin, ObjectAttributes, ObjectRef, ReadResponse,
};
use kiseki_proto::native_contract::wire_tcp_framed::WireStatus;
use kiseki_proto::v1::native as np;

use super::NativeRemoteGateway;
use crate::native::TcpFramedClientError;

fn unreadable(verb: &str) -> GatewayError {
    GatewayError::ProtocolError(format!("native {verb}: the answer cannot be read"))
}

/// The caller has to tell a pin that is over from a node that cannot answer by it.
fn why_not(verb: &str, e: TcpFramedClientError) -> GatewayError {
    let TcpFramedClientError::ServerError { status, reason } = e else {
        return GatewayError::ServiceUnavailable(format!("native {verb}: {e}"));
    };
    match status {
        WireStatus::NotFound => GatewayError::NotFound(reason),
        WireStatus::PermissionDenied => GatewayError::AccessDenied,
        WireStatus::PreconditionFailed => GatewayError::PreconditionFailed(reason),
        WireStatus::ResourceExhausted => GatewayError::InsufficientStorage(reason),
        WireStatus::Unavailable => GatewayError::ServiceUnavailable(reason),
        WireStatus::InvalidArgument => GatewayError::InvalidArgument(reason),
        WireStatus::Unauthenticated => GatewayError::AuthenticationFailed(reason),
        // An older server does not know the verb, and one without a log has no pins.
        WireStatus::UnknownVerb => GatewayError::OperationNotSupported(reason),
        _ => GatewayError::ProtocolError(format!("native {verb}: {status:?}: {reason}")),
    }
}

#[allow(clippy::unnecessary_wraps)] // As the fields are.
fn namespace(id: NamespaceId) -> Option<kiseki_proto::v1::NamespaceId> {
    let value = id.0.to_string();
    Some(kiseki_proto::v1::NamespaceId { value })
}

#[allow(clippy::unnecessary_wraps)] // As the fields are.
fn object(which: ObjectRef<'_>) -> Option<np::PinnedObject> {
    use np::pinned_object::Key;
    let key = Some(match which {
        ObjectRef::Name(name) => Key::Name(name.to_owned()),
        ObjectRef::Id(id) => Key::CompositionId(kiseki_proto::v1::CompositionId {
            value: id.0.to_string(),
        }),
    });
    Some(np::PinnedObject { key })
}

/// Which object it is: its etag says so.
fn id_of(verb: &str, etag: Option<&np::Etag>) -> Result<CompositionId, GatewayError> {
    let id = etag.and_then(|etag| uuid::Uuid::from_slice(&etag.value).ok());
    id.map(CompositionId).ok_or_else(|| unreadable(verb))
}

fn content_type(told: String) -> Option<String> {
    (!told.is_empty()).then_some(told)
}

fn listed(there: &np::ObjectSummary) -> Option<ListedObject> {
    let object = there.composition_id.as_ref()?;
    Some(ListedObject {
        key: there.name.clone(),
        file: CompositionId(uuid::Uuid::from_slice(&there.file).ok()?),
        object: CompositionId(uuid::Uuid::parse_str(&object.value).ok()?),
        size: there.size,
        written_ms: there.last_modified_millis_since_epoch,
    })
}

impl NativeRemoteGateway {
    async fn about_pins<Q: serde::Serialize, A: serde::de::DeserializeOwned>(
        &self,
        verb: &'static str,
        asked: &Q,
    ) -> Result<(A, Vec<u8>), GatewayError> {
        let asked = postcard::to_allocvec(asked)
            .map_err(|e| GatewayError::ProtocolError(format!("native {verb}: {e}")))?;
        let client = self.pick().await?;
        let answer = client.call_ok(verb, asked, Vec::new()).await;
        let (answer, bulk) = answer.map_err(|e| why_not(verb, e))?;
        let answer = postcard::from_bytes(&answer).map_err(|_| unreadable(verb))?;
        Ok((answer, bulk))
    }

    pub(super) async fn pin_made(
        &self,
        tenant: OrgId,
        namespace_id: NamespaceId,
        ttl_ms: Option<u64>,
    ) -> Result<MadePin, GatewayError> {
        const VERB: &str = "make_read_pin";
        let asked = np::MakeReadPinRequest {
            control: Some(Self::ctrl(tenant)),
            namespace_id: namespace(namespace_id),
            ttl_ms,
        };
        let began = Instant::now();
        let (made, _): (np::MakeReadPinResponse, _) = self.about_pins(VERB, &asked).await?;
        let id = uuid::Uuid::from_slice(&made.pin_id).map_err(|_| unreadable(VERB))?;
        // The server counts from its answer, which may have been on its way for as long.
        let left = Duration::from_millis(made.left_ms).saturating_sub(began.elapsed());
        Ok(MadePin {
            id,
            left_ms: u64::try_from(left.as_millis()).unwrap_or(u64::MAX),
        })
    }

    pub(super) async fn pin_released(&self, tenant: OrgId, by: ByPin) -> Result<(), GatewayError> {
        let asked = np::ReleaseReadPinRequest {
            control: Some(Self::ctrl(tenant)),
            namespace_id: namespace(by.namespace),
            pin_id: by.pin.as_bytes().to_vec(),
        };
        let done = self.about_pins("release_read_pin", &asked).await;
        done.map(|(np::ReleaseReadPinResponse {}, _)| ())
    }

    pub(super) async fn got_by_pin(
        &self,
        tenant: OrgId,
        by: ByPin,
        which: ObjectRef<'_>,
        (offset, length): (u64, u64),
    ) -> Result<(CompositionId, ReadResponse), GatewayError> {
        const VERB: &str = "get_object_by_pin";
        // To ask for no bytes is, on the wire, to ask for all.
        let ask_for = length.max(1);
        let asked = np::GetObjectByPinRequest {
            control: Some(Self::ctrl(tenant)),
            namespace_id: namespace(by.namespace),
            pin_id: by.pin.as_bytes().to_vec(),
            object: object(which),
            range_start: offset,
            range_end: offset.saturating_add(ask_for),
        };
        let (said, mut data): (np::GetObjectResponse, _) = self.about_pins(VERB, &asked).await?;
        let eof = u64::try_from(data.len()).unwrap_or(u64::MAX) < ask_for;
        if length == 0 {
            data.clear();
        }
        let read = ReadResponse {
            data,
            eof,
            content_type: content_type(said.content_type),
            written_ms: None,
        };
        Ok((id_of(VERB, said.etag.as_ref())?, read))
    }

    pub(super) async fn told_by_pin(
        &self,
        tenant: OrgId,
        by: ByPin,
        which: ObjectRef<'_>,
    ) -> Result<(CompositionId, ObjectAttributes), GatewayError> {
        const VERB: &str = "head_object_by_pin";
        let asked = np::HeadObjectByPinRequest {
            control: Some(Self::ctrl(tenant)),
            namespace_id: namespace(by.namespace),
            pin_id: by.pin.as_bytes().to_vec(),
            object: object(which),
        };
        let (told, _): (np::HeadObjectResponse, _) = self.about_pins(VERB, &asked).await?;
        let written_ms = told.last_modified_millis_since_epoch;
        let attributes = ObjectAttributes {
            size: told.size,
            content_type: content_type(told.content_type),
            written_ms: (written_ms != 0).then_some(written_ms),
        };
        Ok((id_of(VERB, told.etag.as_ref())?, attributes))
    }

    pub(super) async fn listed_by_pin(
        &self,
        tenant: OrgId,
        by: ByPin,
        prefix: &str,
    ) -> Result<Vec<ListedObject>, GatewayError> {
        const VERB: &str = "list_objects_by_pin";
        let asked = np::ListObjectsByPinRequest {
            control: Some(Self::ctrl(tenant)),
            namespace_id: namespace(by.namespace),
            pin_id: by.pin.as_bytes().to_vec(),
            prefix: prefix.to_owned(),
            limit: 0,
        };
        let (names, _): (np::ListObjectsResponse, _) = self.about_pins(VERB, &asked).await?;
        let names = names.objects.iter().map(listed);
        names.collect::<Option<_>>().ok_or_else(|| unreadable(VERB))
    }
}
