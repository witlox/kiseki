//! `GetBucketPolicy`, `PutBucketPolicy`, `DeleteBucketPolicy` (ADR-059 D9). Whoever has the
//! right to change a bucket's rights may read and set what narrows them.

use axum::body::Body;
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use kiseki_common::ids::NamespaceId;
use kiseki_control::policy_text;

use crate::error::GatewayError;
use crate::mem_gateway::rights::AskedPolicy;
use crate::ops::GatewayOps;
use crate::s3_body::object_bytes;
use crate::s3_identity::Caller;
use crate::s3_server::{gateway_error_fallback, refused, s3_error_response, S3State};

/// What makes another request of one for a bucket.
pub(crate) const QUERY: &str = "policy";

/// Frames and their signatures around a policy of the greatest length.
const MAX_BODY: usize = 2 * policy_text::MAX_TEXT;

/// What whoever sets a policy should know of it, as the control API answers.
const NOTE: &str = "x-kiseki-note";

/// Whoever sends it knows that the policy may keep them from changing it again. AWS has it
/// for the same.
const CONFIRM: &str = "x-amz-confirm-remove-self-bucket-access";

/// Whether the request is about the bucket's policy.
pub(crate) fn is_asked(uri: &Uri) -> bool {
    // Read as `question_layer` reads it, which has let the request in for it.
    let query = Query::<Vec<(String, String)>>::try_from_uri(uri);
    query.is_ok_and(|Query(query)| query.iter().any(|(name, _)| name == QUERY))
}

fn told(e: GatewayError) -> Response {
    match e {
        GatewayError::InvalidArgument(why) => malformed(&why),
        e => gateway_error_fallback(e),
    }
}

fn malformed(why: &str) -> Response {
    s3_error_response(StatusCode::BAD_REQUEST, "MalformedPolicy", why)
}

pub(crate) async fn get<G: GatewayOps + Send + Sync + 'static>(
    state: &S3State<G>,
    caller: &Caller,
    (bucket, namespace): (&str, NamespaceId),
) -> Response {
    match state.gateway.namespace_policy(&caller.who, namespace).await {
        Ok(Some(policy)) => {
            let text = policy_text::write(&policy, bucket);
            ([("content-type", "application/json")], text).into_response()
        }
        Ok(None) => s3_error_response(
            StatusCode::NOT_FOUND,
            "NoSuchBucketPolicy",
            "The bucket policy does not exist",
        ),
        Err(e) => told(e),
    }
}

/// `body` is the policy. `None`: the bucket is to have none.
pub(crate) async fn change<G: GatewayOps + Send + Sync + 'static>(
    state: &S3State<G>,
    caller: &Caller,
    (bucket, namespace): (&str, NamespaceId),
    body: Option<(&HeaderMap, Body)>,
) -> Response {
    let mut text = None;
    let mut may_lock_out = false;
    if let Some((headers, body)) = body {
        may_lock_out = headers.get(CONFIRM).is_some_and(|v| v == "true");
        let body = match axum::body::to_bytes(body, MAX_BODY).await {
            Ok(body) => object_bytes(headers, body, caller.body()),
            Err(_) => return malformed("the policy is too long, or did not come whole"),
        };
        let body = match body {
            Ok(body) => body,
            Err((status, code, why)) => return s3_error_response(status, code, &why),
        };
        match String::from_utf8(body.to_vec()) {
            Ok(body) => text = Some(body),
            Err(_) => return malformed("the policy is not UTF-8"),
        }
        if let Err(refusal) = state.access.still(caller).await {
            return refused(&refusal);
        }
    }
    let text = text.as_deref();
    let asked = AskedPolicy {
        bucket,
        text,
        may_lock_out,
    };
    let gateway = &state.gateway;
    let changed = gateway.change_namespace_policy(&caller.who, namespace, asked);
    match changed.await {
        Ok(note) if note.is_empty() => StatusCode::NO_CONTENT.into_response(),
        Ok(note) => (StatusCode::NO_CONTENT, [(NOTE, note)]).into_response(),
        Err(e) => told(e),
    }
}
