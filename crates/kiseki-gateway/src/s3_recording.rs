//! `I-NG7` at the edge of S3: each request that is about a tenant's data leaves its record,
//! in a layer inside the one that says whose the request is and around all others.

use std::sync::Arc;

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::Response;
use kiseki_audit::operations::{Operation, Outcome};

use crate::ops::GatewayOps;
use crate::rates::Counts;
use crate::recording::{Asked, Edge, Stopped};
use crate::s3_identity::Caller;
use crate::s3_policy;
use crate::s3_server::{gateway_error_fallback, not_implemented, s3_error_response, S3State};

/// The workflow that a client says a request belongs to (ADR-021).
pub(crate) const WORKFLOW_HEADER: &str = "x-kiseki-workflow-ref";

pub(crate) fn workflow(headers: &HeaderMap) -> Option<uuid::Uuid> {
    let said = headers.get(WORKFLOW_HEADER)?.to_str().ok()?;
    uuid::Uuid::parse_str(said.trim()).ok()
}

/// What the request asks for, as the handlers read it. `None`: no handler takes it, and
/// [`recording_layer`] lets none have it.
fn operation(method: &Method, uri: &Uri) -> Option<Operation> {
    let path = uri.path().strip_prefix('/').unwrap_or_default();
    let (bucket, key) = path.split_once('/').unwrap_or((path, ""));
    if bucket.is_empty() && !path.is_empty() {
        return None;
    }
    let query = Query::<Vec<(String, String)>>::try_from_uri(uri);
    let query = query.map(|Query(query)| query).unwrap_or_default();
    let has = |name| query.iter().any(|(n, _)| n == name);
    let (of_a_part, of_the_policy) = (has("uploadId"), has(s3_policy::QUERY));
    let operation = match (method.as_str(), bucket.is_empty(), key.is_empty()) {
        ("GET" | "HEAD", true, _) => Operation::List,
        (_, true, _) => return None,
        ("GET", _, true) if of_the_policy || has("location") || has("versioning") => {
            Operation::Look
        }
        ("GET", _, true) => Operation::List,
        ("HEAD", ..) => Operation::Look,
        ("PUT" | "DELETE", _, true) if of_the_policy => Operation::ChangeRights,
        ("PUT", _, true) => Operation::Create,
        ("GET", _, false) => Operation::Read,
        ("PUT", _, false) if of_a_part => Operation::UploadPart,
        ("PUT", _, false) => Operation::Write,
        ("DELETE", _, false) if of_a_part => Operation::AbortUpload,
        ("DELETE", ..) => Operation::Delete,
        ("POST", _, false) if has("uploads") => Operation::StartUpload,
        ("POST", _, false) if of_a_part => Operation::CompleteUpload,
        _ => return None,
    };
    Some(operation)
}

/// What an answer says of how it ended.
fn outcome(operation: Operation, status: StatusCode) -> Outcome {
    match status.as_u16() {
        200..=299 | 304 => Outcome::Done,
        // To the node that can.
        307 => Outcome::Unavailable,
        401 | 403 => Outcome::NotPermitted,
        404 | 410 => Outcome::NotThere,
        409 | 412 => Outcome::Conflict,
        400..=499 | 501 => Outcome::Invalid,
        // No room: nothing was stored.
        507 => Outcome::Failed,
        // A change that the node gave up waiting for can still take effect.
        _ if !operation.is_read() => Outcome::Unknown,
        503 => Outcome::Unavailable,
        _ => Outcome::Failed,
    }
}

/// The answer to a request that was not carried out because there can be no record of it.
/// It is the same whatever the rights are.
fn no_record() -> Response {
    let why = "the audit log cannot take a record of this request now; try again";
    gateway_error_fallback(crate::error::GatewayError::ServiceUnavailable(why.into()))
}

/// The tenant has asked for as much as it may in this second. As S3 itself says it: the clients
/// know that they should ask again.
fn too_many() -> Response {
    let why = "the tenant asks for more in a second than its quota allows; try again";
    let mut answer = s3_error_response(StatusCode::SERVICE_UNAVAILABLE, "SlowDown", why);
    let soon = axum::http::HeaderValue::from_static("1");
    answer.headers_mut().insert(header::RETRY_AFTER, soon);
    answer
}

/// See the module.
pub(crate) async fn recording_layer<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    req: Request,
    next: Next,
) -> Response {
    let caller = req.extensions().get::<Caller>().cloned();
    let Some(operation) = operation(req.method(), req.uri()) else {
        // Also if a handler would take it after all: it would leave no record.
        return not_implemented("this server does not have that operation");
    };
    let (Some(edge), Some(caller)) = (&state.recording, caller) else {
        return next.run(req).await;
    };
    let asked = Asked {
        operation,
        who: &caller.who,
        principal: caller.principal(),
        workflow: workflow(req.headers()),
        token: None,
        counts: Counts::Yes,
    };
    let ended = |answer: &Response| outcome(operation, answer.status());
    let done = edge.run(asked, next.run(req), ended).await;
    done.unwrap_or_else(|why| match why {
        Stopped::NoRecord => no_record(),
        Stopped::TooMany => too_many(),
    })
}

/// Record a request with a signature that does not hold, or is another tenant's, for
/// `caller`, whose certificate came with it. One without a certificate is nobody's.
pub(crate) async fn turned_away(
    edge: &Edge,
    caller: &Caller,
    (method, uri, headers): (&Method, &Uri, &HeaderMap),
) {
    let Some(operation) = operation(method, uri) else {
        return;
    };
    let asked = Asked {
        operation,
        who: &caller.who,
        principal: caller.principal(),
        workflow: workflow(headers),
        token: None,
        counts: Counts::Not,
    };
    let nothing = std::future::ready(());
    // It is refused either way.
    let _ = edge.run(asked, nothing, |()| Outcome::NotPermitted).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_request_is_the_operation_that_its_handler_carries_out() {
        for (method, uri, wanted) in [
            ("GET", "/", Some(Operation::List)),
            ("HEAD", "/", Some(Operation::List)),
            ("GET", "/b?versioning", Some(Operation::Look)),
            ("GET", "/b", Some(Operation::List)),
            ("GET", "/b/?prefix=policy", Some(Operation::List)),
            ("GET", "/b?policy", Some(Operation::Look)),
            ("GET", "/b?location", Some(Operation::Look)),
            ("HEAD", "/b", Some(Operation::Look)),
            ("PUT", "/b", Some(Operation::Create)),
            ("PUT", "/b?policy", Some(Operation::ChangeRights)),
            ("PUT", "/b?%70olicy", Some(Operation::ChangeRights)),
            ("DELETE", "/b?policy", Some(Operation::ChangeRights)),
            ("DELETE", "/b", Some(Operation::Delete)),
            ("GET", "/b/a/k", Some(Operation::Read)),
            ("HEAD", "/b/k", Some(Operation::Look)),
            ("PUT", "/b/k", Some(Operation::Write)),
            (
                "PUT",
                "/b/k?uploadId=1&partNumber=1",
                Some(Operation::UploadPart),
            ),
            ("POST", "/b/k?uploads", Some(Operation::StartUpload)),
            ("POST", "/b/k?uploadId=1", Some(Operation::CompleteUpload)),
            ("DELETE", "/b/k?uploadId=1", Some(Operation::AbortUpload)),
            ("DELETE", "/b/k", Some(Operation::Delete)),
            ("GET", "//k", None),
            ("PUT", "//k", None),
            ("PATCH", "/b/k", None),
            ("POST", "/b?delete", None),
        ] {
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            let asked = operation(&method, &uri.parse().unwrap());
            assert_eq!(asked, wanted, "{method} {uri}");
        }
    }

    /// `Unavailable` says that nothing was done, which a node cannot say of a write that
    /// it gave up waiting for.
    #[test]
    fn a_change_that_may_have_been_made_is_not_said_to_have_failed() {
        for status in [
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert_eq!(outcome(Operation::Write, status), Outcome::Unknown);
        }
        let away = outcome(Operation::Read, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(away, Outcome::Unavailable);
    }

    #[test]
    fn each_status_says_how_it_ended() {
        for (status, wanted) in [
            (200, Outcome::Done),
            (206, Outcome::Done),
            // The client has it already.
            (304, Outcome::Done),
            (307, Outcome::Unavailable),
            (400, Outcome::Invalid),
            (401, Outcome::NotPermitted),
            (403, Outcome::NotPermitted),
            (404, Outcome::NotThere),
            (409, Outcome::Conflict),
            (412, Outcome::Conflict),
            (416, Outcome::Invalid),
            (501, Outcome::Invalid),
            (507, Outcome::Failed),
        ] {
            let status = StatusCode::from_u16(status).unwrap();
            assert_eq!(outcome(Operation::Write, status), wanted, "{status}");
        }
    }
}
