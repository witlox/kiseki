//! `I-NG7` at the edge of the native API: each request about a tenant's data leaves its
//! record, whichever binding it came by. A FUSE mount uses the same verbs.
//!
//! Not recorded here: a request that cannot be read or names no tenant, since it is
//! nobody's; one whose certificate is another tenant's, which is a security failure and is
//! recorded as that; and leases, which have records of their own (`I-NG23`).

use std::future::Future;
use std::sync::Arc;

use kiseki_audit::operations::{Operation, Outcome};
use kiseki_common::rights::Requester;
use kiseki_proto::native_contract::posix_errno::{Fenced, PosixErrno};
use kiseki_proto::native_contract::RequestPrincipal;
use kiseki_proto::v1::native as np;
use tonic::{Code, Status};

use super::server::{validate_idempotency_key, ServerImpl};
use crate::rates::Counts;
use crate::recording::{Asked, Stopped};

/// Who asks for what.
pub(super) struct Asking<'a> {
    pub principal: &'a dyn RequestPrincipal,
    pub control: &'a np::ControlFields,
    pub who: Requester,
    pub operation: Operation,
    /// The leases that it says it is made under.
    pub under: &'a [np::LeaseProof],
}

impl<'a> Asking<'a> {
    /// The same, made under these leases.
    pub fn under(self, under: &'a [np::LeaseProof]) -> Self {
        Self { under, ..self }
    }

    fn asked(&self, counts: Counts) -> Asked<'_> {
        let shown = match self.principal.cert_san_canonical() {
            // A plaintext listener, outside of production.
            "" => "unauthenticated",
            shown => shown,
        };
        Asked {
            operation: self.operation,
            who: &self.who,
            principal: Arc::from(shown),
            // One that is none is refused, and the record says that it was.
            workflow: uuid::Uuid::parse_str(&self.control.workflow_ref).ok(),
            // The first is of the request's file.
            token: self.under.first().map(|proof| proof.fencing_token),
            counts,
        }
    }
}

/// What a refusal says of how it ended.
fn refusal(operation: Operation, status: &Status) -> Outcome {
    if let Some(fenced) = Fenced::read(status.message()) {
        // I-NG12. It can have been made when it was sent before.
        return match fenced.taken {
            Some(false) => Outcome::Failed,
            Some(true) | None => Outcome::Unknown,
        };
    }
    match status.code() {
        Code::Ok => Outcome::Done,
        Code::PermissionDenied | Code::Unauthenticated => Outcome::NotPermitted,
        Code::NotFound => Outcome::NotThere,
        Code::AlreadyExists | Code::FailedPrecondition | Code::Aborted => Outcome::Conflict,
        Code::InvalidArgument | Code::OutOfRange | Code::Unimplemented => Outcome::Invalid,
        // No room: nothing was stored.
        Code::ResourceExhausted => Outcome::Failed,
        // A change that the node gave up waiting for can still take effect.
        _ if !operation.is_read() => Outcome::Unknown,
        Code::Unavailable => Outcome::Unavailable,
        _ => Outcome::Failed,
    }
}

impl ServerImpl {
    /// Carry `act` out for whoever asks, and record it. A request without an idempotency key
    /// is refused, and that is recorded.
    ///
    /// # Errors
    /// What `act` says, or that there can be no record of it, or that the tenant asks for more in
    /// a second than it may: nothing was done then, and the answer is the same whatever the
    /// rights are.
    pub(super) async fn recorded<T>(
        &self,
        by: &Asking<'_>,
        act: impl Future<Output = Result<T, Status>>,
    ) -> Result<T, Status> {
        let act = async {
            validate_idempotency_key(&by.control.idempotency_key)?;
            act.await
        };
        let Some(edge) = &self.recording else {
            return act.await;
        };
        let ended = |done: &Result<T, Status>| match done {
            Ok(_) => Outcome::Done,
            Err(status) => refusal(by.operation, status),
        };
        let done = edge.run(by.asked(Counts::Yes), act, ended).await;
        done.unwrap_or_else(|why| {
            Err(Status::unavailable(match why {
                Stopped::NoRecord => {
                    "the audit log cannot take a record of this request now; try again"
                }
                Stopped::TooMany => PosixErrno::TooMany.as_str(),
            }))
        })
    }

    /// Record a request that got no further than who asks: a token that does not hold, or
    /// that cannot be judged now.
    pub(super) async fn turned_away(&self, by: &Asking<'_>, why: &Status) {
        if let Some(edge) = &self.recording {
            // Nothing was done, so there is nothing that is not known.
            let ended = refusal(Operation::Look, why);
            let nothing = std::future::ready(());
            // It is refused either way.
            let _ = edge.run(by.asked(Counts::Not), nothing, |()| ended).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_that_may_have_been_made_is_not_said_to_have_failed() {
        for of in [Status::unavailable(""), Status::internal("")] {
            assert_eq!(refusal(Operation::Write, &of), Outcome::Unknown);
        }
        let away = refusal(Operation::Read, &Status::unavailable(""));
        assert_eq!(away, Outcome::Unavailable);
        let full = refusal(Operation::Write, &Status::resource_exhausted(""));
        assert_eq!(full, Outcome::Failed);
        for (taken, wanted) in [
            (Some(false), Outcome::Failed),
            (Some(true), Outcome::Unknown),
            (None, Outcome::Unknown),
        ] {
            let status = Status::aborted(Fenced { current: 1, taken }.reason());
            assert_eq!(refusal(Operation::Write, &status), wanted);
        }
    }

    #[test]
    fn each_code_says_how_it_ended() {
        for (code, wanted) in [
            (Code::PermissionDenied, Outcome::NotPermitted),
            (Code::Unauthenticated, Outcome::NotPermitted),
            (Code::NotFound, Outcome::NotThere),
            (Code::AlreadyExists, Outcome::Conflict),
            (Code::FailedPrecondition, Outcome::Conflict),
            (Code::Aborted, Outcome::Conflict),
            (Code::InvalidArgument, Outcome::Invalid),
            (Code::OutOfRange, Outcome::Invalid),
            (Code::Unimplemented, Outcome::Invalid),
        ] {
            let told = refusal(Operation::Write, &Status::new(code, ""));
            assert_eq!(told, wanted, "{code:?}");
        }
    }
}
