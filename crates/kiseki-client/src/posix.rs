//! The POSIX verbs of a server (ADR-042 §1.1), as a mount asks for them.

use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::native::tcp_framed::{dispatch_verb, TcpFramedPrincipal};
use kiseki_gateway::native::{ServerImpl, SigningKeys};
use kiseki_gateway::ops::{GatewayOps, TenantKeyState};
use kiseki_proto::native_contract::posix_errno::PosixErrno;
use kiseki_proto::native_contract::wire_tcp_framed::WireStatus;
use kiseki_proto::native_contract::ConnectionId;
use kiseki_proto::v1::native as np;
use serde::de::DeserializeOwned;
use serde::Serialize;
use zeroize::Zeroizing;

use crate::versions::Version;

/// The namespace of a bucket: the rule by which the S3 gateway names one.
#[must_use]
pub fn namespace_of(bucket: &str) -> NamespaceId {
    NamespaceId(uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_DNS,
        bucket.as_bytes(),
    ))
}

/// Why a verb has no answer to give.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The server said so.
    Refused(PosixErrno),
    /// The server does not believe who the client says it is, and did nothing. The
    /// file with the token may have a new one in a moment.
    NotBelieved,
    /// There was no answer. Whether the server did it is not known.
    NoAnswer,
    /// It did not go out, so the server did not do it.
    NotSent,
    /// The server is older than this verb.
    UnknownVerb,
}

impl CallError {
    /// What the reason of a refusal says. One that is no errno is `EIO`,
    /// except that a server which is not ready may be asked again.
    #[must_use]
    pub fn refused(status: WireStatus, reason: &str) -> Self {
        let other = match status {
            WireStatus::Unauthenticated => return Self::NotBelieved,
            WireStatus::Unavailable => PosixErrno::Again,
            WireStatus::UnknownVerb if PosixErrno::from_reason(reason).is_none() => {
                return Self::UnknownVerb;
            }
            // The verbs for objects give no errno.
            WireStatus::NotFound => PosixErrno::NoEntry,
            WireStatus::PermissionDenied => PosixErrno::AccessDenied,
            _ => PosixErrno::Io,
        };
        Self::Refused(PosixErrno::from_reason(reason).unwrap_or(other))
    }
}

/// What is wrong between this program and the server, in words: a program of its own has a log for
/// it, and one that uses a library has only the error.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trouble {
    /// Why there is no new connection.
    pub connection: Option<String>,
    /// Why the cluster does not take the token.
    pub token: Option<String>,
}

/// Who answers the verbs: a server, or one inside this process.
#[async_trait::async_trait]
pub trait PosixServer: Send + Sync + 'static {
    /// Send a request, encoded as on the wire, and get the answer.
    async fn call(
        &self,
        verb: &'static str,
        meta: Vec<u8>,
        bulk: Vec<u8>,
    ) -> Result<(Vec<u8>, Vec<u8>), CallError>;

    /// See [`GatewayOps::tenant_key_state`].
    async fn tenant_key_state(&self, tenant: OrgId) -> Result<TenantKeyState, GatewayError>;

    /// Close the connections, for what their buffers still hold: with TLS,
    /// the end of an answer that was read long ago. The next request opens
    /// new ones.
    fn let_go(&self) {}

    /// What is wrong now.
    fn trouble(&self) -> Trouble {
        Trouble::default()
    }
}

/// The native service over a gateway in this process: the code of a server,
/// the encoding included, without a connection.
pub struct Embedded {
    ops: Arc<dyn GatewayOps>,
    server: ServerImpl,
    by: TcpFramedPrincipal,
}

impl Embedded {
    /// Every request is the tenant's own.
    pub fn new(ops: Arc<dyn GatewayOps>, tenant: OrgId) -> Self {
        // Signs leases, and a mount takes none.
        let epoch = kiseki_common::tenancy::KeyEpoch(1);
        let key = kiseki_crypto::keys::SystemMasterKey::new([0; 32], epoch);
        let keys = Arc::new(SigningKeys::new(&key, 60_000));
        let san = format!("spiffe://kiseki/tenant/{}", tenant.0);
        Self {
            server: ServerImpl::new(Arc::clone(&ops), keys),
            ops,
            by: TcpFramedPrincipal::new(san, ConnectionId(0)),
        }
    }

    /// With rules of its own on what a client may keep.
    #[cfg(test)]
    #[cfg_attr(not(any(feature = "fuse", feature = "native")), allow(dead_code))]
    pub(crate) fn with_cache_rules(
        mut self,
        rules: Arc<dyn kiseki_gateway::cache_rules::CacheRules>,
    ) -> Self {
        self.server = self.server.with_cache_rules(rules);
        self
    }
}

#[async_trait::async_trait]
impl PosixServer for Embedded {
    async fn call(
        &self,
        verb: &'static str,
        meta: Vec<u8>,
        bulk: Vec<u8>,
    ) -> Result<(Vec<u8>, Vec<u8>), CallError> {
        match dispatch_verb(&self.server, &self.by, verb, &meta, &bulk).await {
            (WireStatus::Ok, meta, bulk) => Ok((meta, bulk)),
            (status, reason, _) => {
                let reason = String::from_utf8_lossy(&reason);
                Err(CallError::refused(status, &reason))
            }
        }
    }

    async fn tenant_key_state(&self, tenant: OrgId) -> Result<TenantKeyState, GatewayError> {
        self.ops
            .tenant_key_state(&kiseki_common::rights::Requester::unidentified(tenant))
            .await
    }
}

/// For how long a request is sent again that had no answer, or "not now".
const ASK_AGAIN_FOR: Duration = Duration::from_secs(30);

/// What a mount asks for when a program was already told that its write is done. If it
/// gave up here because a token ran out before the next one came, the data would be lost.
const STORES: [&str; 2] = ["write", "fsync"];

/// How a request is sent again.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asks {
    /// Not after one that had no answer.
    Once,
    Again,
    /// What a program was told is stored would be lost if this were given up.
    ToStore,
}

/// To send so much again costs about as much as to ask.
const SMALL: usize = 64 << 10;

/// How long one answer may take. A server waits up to 10 s for some.
const ANSWER_WITHIN: Duration = Duration::from_secs(60);

/// The same for a read, which a mount gives up after 30 s altogether: so that
/// another connection has its turn.
const READ_WITHIN: Duration = Duration::from_secs(12);

/// What a server says of the content of a file.
#[cfg_attr(not(feature = "fuse"), allow(dead_code))]
pub(crate) struct OfVersion {
    /// `None`: something of it is not stored.
    pub(crate) version: Option<Version>,
    pub(crate) may_keep: np::MayKeep,
    pub(crate) data: Zeroizing<Vec<u8>>,
    pub(crate) sha256: Vec<u8>,
}

/// Why it says nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "fuse"), allow(dead_code))]
pub(crate) enum NoVersion {
    Errno(i32),
    /// It is older than the question.
    OldServer,
}

/// One namespace on a server.
#[derive(Clone)]
pub(crate) struct Remote {
    pub(crate) server: Arc<dyn PosixServer>,
    pub(crate) tenant: OrgId,
    pub(crate) namespace: NamespaceId,
}

impl Remote {
    /// The control fields and the namespace of a new request.
    pub(crate) fn header(&self) -> (Option<np::ControlFields>, Option<ProtoNamespace>) {
        let control = np::ControlFields {
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: self.tenant.0.to_string(),
            }),
            idempotency_key: uuid::Uuid::new_v4().as_bytes().to_vec(),
            ..Default::default()
        };
        let value = self.namespace.0.to_string();
        (Some(control), Some(ProtoNamespace { value }))
    }

    /// Ask, for a bounded time also again, as an NFS client does. Only what
    /// can be done twice: a write puts the same bytes, a `mkdir`, a `symlink`
    /// and an exclusive `create` say which one they are.
    ///
    /// # Errors
    /// An errno.
    pub(crate) async fn ask<A: DeserializeOwned>(
        &self,
        verb: &'static str,
        request: &(impl Serialize + Sync),
        bulk: &[u8],
    ) -> Result<(A, Vec<u8>), i32> {
        let how = if STORES.contains(&verb) {
            Asks::ToStore
        } else {
            Asks::Again
        };
        let answer = self.ask_for(verb, request, bulk, how).await;
        answer.map_err(|(e, _)| errno(e))
    }

    /// Ask for what has to be known before something can be stored. It takes as long as that
    /// would.
    ///
    /// # Errors
    /// An errno.
    pub(crate) async fn ask_to_store<A: DeserializeOwned>(
        &self,
        verb: &'static str,
        request: &(impl Serialize + Sync),
    ) -> Result<A, i32> {
        let answer = self.ask_for(verb, request, &[], Asks::ToStore).await;
        answer.map(|(a, _)| a).map_err(|(e, _)| errno(e))
    }

    /// Ask for what must not be done twice: a name to be removed or changed, or
    /// a file to be cut. The server may have done it although there was no
    /// answer, and since then somebody may have made a new file of that name, or
    /// have written to this one. `None` if it is not known.
    ///
    /// # Errors
    /// An errno.
    pub(crate) async fn ask_once<A: DeserializeOwned>(
        &self,
        verb: &'static str,
        request: &(impl Serialize + Sync),
    ) -> Result<Option<A>, i32> {
        match self.ask_for(verb, request, &[], Asks::Once).await {
            Ok((answer, _)) => Ok(Some(answer)),
            Err((CallError::NoAnswer, _)) => Ok(None),
            Err((e, _)) => Err(errno(e)),
        }
    }

    /// Ask for a change of rights. The server knows a request that is sent again and answers
    /// that it was made, so this is asked again as [`Self::ask`] does. If somebody else has
    /// changed the rights in between, it is a new request to the server, and what it sets
    /// takes the place of theirs. `None` if it is not known at the end.
    ///
    /// # Errors
    /// An errno.
    pub(crate) async fn ask_until_known<A: DeserializeOwned>(
        &self,
        verb: &'static str,
        request: &(impl Serialize + Sync),
    ) -> Result<Option<A>, i32> {
        match self.ask_for(verb, request, &[], Asks::Again).await {
            Ok((answer, _)) => Ok(Some(answer)),
            // The last try says nothing of an earlier one that had no answer.
            Err(
                (
                    CallError::NoAnswer
                    | CallError::Refused(PosixErrno::Again | PosixErrno::TooMany),
                    _,
                )
                | (CallError::NotSent | CallError::NotBelieved, true),
            ) => Ok(None),
            Err((e, _)) => Err(errno(e)),
        }
    }

    /// What this mount may keep on a disk (ADR-031 §12 K4, K5). Once: it is asked for again soon.
    ///
    /// # Errors
    /// There is no answer.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) async fn cache_policy(&self) -> Result<np::GetCachePolicyResponse, CallError> {
        let (control, namespace_id) = self.header();
        let request = np::GetCachePolicyRequest {
            tenant_id: control.and_then(|control| control.tenant_id),
            namespace_id,
        };
        let broken = |_| CallError::Refused(PosixErrno::Io);
        let meta = postcard::to_allocvec(&request).map_err(broken)?;
        let answer = self.server.call("get_cache_policy", meta, Vec::new());
        postcard::from_bytes(&answer.await?.0).map_err(broken)
    }

    /// `length` bytes from `offset` of the file that `node` is, if it has this version, or the
    /// version that it has now. See `ReadVersionRequest`.
    ///
    /// # Errors
    /// [`NoVersion`]
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) async fn read_version(
        &self,
        node: np::Node,
        (offset, length): (u64, u64),
        version: Option<u64>,
        strict: bool,
    ) -> Result<OfVersion, NoVersion> {
        let (control, namespace_id) = self.header();
        let request = np::ReadVersionRequest {
            control,
            namespace_id,
            node: Some(node),
            offset,
            length,
            version,
            strict,
        };
        let answer = self.ask_for("read_version", &request, &[], Asks::Again);
        let (said, data): (np::ReadVersionResponse, _) = match answer.await {
            Ok(answer) => answer,
            Err((CallError::UnknownVerb, _)) => return Err(NoVersion::OldServer),
            Err((e, _)) => return Err(NoVersion::Errno(errno(e))),
        };
        let data = Zeroizing::new(data);
        if data.len() as u64 > length {
            return Err(NoVersion::Errno(libc::EIO));
        }
        let size = said.size;
        Ok(OfVersion {
            version: said.version.map(|number| Version { number, size }),
            may_keep: said.may_keep(),
            data,
            sha256: said.sha256,
        })
    }

    /// An error comes with whether there was no answer to one of the tries.
    async fn ask_for<A: DeserializeOwned>(
        &self,
        verb: &'static str,
        request: &(impl Serialize + Sync),
        bulk: &[u8],
        how: Asks,
    ) -> Result<(A, Vec<u8>), (CallError, bool)> {
        const BROKEN: (CallError, bool) = (CallError::Refused(PosixErrno::Io), false);
        let mut lost = false;
        let meta = postcard::to_allocvec(request).map_err(|_| BROKEN)?;
        let mut began = tokio::time::Instant::now();
        let mut pause = Duration::from_millis(50);
        let within = match verb {
            "read" | "read_version" => READ_WITHIN,
            _ => ANSWER_WITHIN,
        };
        loop {
            let call = self.server.call(verb, meta.clone(), bulk.to_vec());
            let answer = tokio::time::timeout(within, call).await;
            let e = match answer.unwrap_or(Err(CallError::NoAnswer)) {
                Ok((meta, bulk)) => {
                    let answer = postcard::from_bytes(&meta).map_err(|_| BROKEN)?;
                    return Ok((answer, bulk));
                }
                Err(e) => e,
            };
            lost |= e == CallError::NoAnswer;
            // "Not now" to a change that the server had begun: it knows it by
            // its key or by its name, and answers what became of it.
            let again = match e {
                CallError::NoAnswer => how != Asks::Once,
                CallError::NotSent
                | CallError::Refused(PosixErrno::Again | PosixErrno::TooMany) => true,
                CallError::NotBelieved => how == Asks::ToStore,
                CallError::Refused(_) | CallError::UnknownVerb => false,
            };
            // The tenant asks for more than its quota allows (I-T2). The server is there, and
            // what a program was told is stored would be lost if this were given up. Anything else
            // is, as a change of a name that came much later could be made twice.
            if e == CallError::Refused(PosixErrno::TooMany) && how == Asks::ToStore {
                began = tokio::time::Instant::now();
            }
            if !again || began.elapsed() + pause > ASK_AGAIN_FOR {
                tracing::debug!(verb, error = ?e, "a POSIX verb failed");
                return Err((e, lost));
            }
            // Not all of those who were told so at the same time.
            let spread = u32::from(uuid::Uuid::new_v4().as_bytes()[0]) + 256;
            tokio::time::sleep(pause * spread / 512).await;
            // Of a write that is turned away all the data has gone over the network.
            let too_many = e == CallError::Refused(PosixErrno::TooMany);
            let longest = if too_many && bulk.len() > SMALL { 5 } else { 1 };
            pause = (pause * 2).min(Duration::from_secs(longest));
        }
    }
}

pub(crate) type ProtoNamespace = kiseki_proto::v1::NamespaceId;

fn errno(e: CallError) -> i32 {
    use PosixErrno as P;
    let e = match e {
        CallError::Refused(e) => e,
        CallError::NotBelieved => return libc::EACCES,
        CallError::NoAnswer | CallError::NotSent | CallError::UnknownVerb => return libc::EIO,
    };
    match e {
        P::NoEntry => libc::ENOENT,
        P::Stale => libc::ESTALE,
        P::Exists => libc::EEXIST,
        P::NotDirectory => libc::ENOTDIR,
        P::IsDirectory => libc::EISDIR,
        P::NotEmpty => libc::ENOTEMPTY,
        P::CrossDevice => libc::EXDEV,
        P::NameTooLong => libc::ENAMETOOLONG,
        P::FileTooLarge => libc::EFBIG,
        P::NoSpace => libc::ENOSPC,
        P::Quota => libc::EDQUOT,
        P::AccessDenied => libc::EACCES,
        P::ReadOnly => libc::EROFS,
        P::Invalid => libc::EINVAL,
        P::NotSupported => libc::EOPNOTSUPP,
        // `EAGAIN` would mean a non-blocking file to a program.
        // A mount takes no leases.
        P::Again | P::TooMany | P::KeyDestroyed | P::Fenced | P::Changed | P::Io => libc::EIO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Refuses with a reason for so long.
    struct Refuses {
        why: PosixErrno,
        until: tokio::time::Instant,
        asked: std::sync::atomic::AtomicU32,
    }

    fn refuses(why: PosixErrno, seconds: u64) -> (Arc<Refuses>, Remote) {
        let server = Arc::new(Refuses {
            why,
            until: tokio::time::Instant::now() + Duration::from_secs(seconds),
            asked: 0.into(),
        });
        let remote = Remote {
            server: Arc::clone(&server) as _,
            tenant: OrgId(uuid::Uuid::from_u128(1)),
            namespace: NamespaceId(uuid::Uuid::from_u128(2)),
        };
        (server, remote)
    }

    #[async_trait::async_trait]
    impl PosixServer for Refuses {
        async fn call(
            &self,
            _: &'static str,
            _: Vec<u8>,
            _: Vec<u8>,
        ) -> Result<(Vec<u8>, Vec<u8>), CallError> {
            self.asked
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if tokio::time::Instant::now() < self.until {
                let why = self.why.as_str();
                return Err(CallError::refused(WireStatus::Unavailable, why));
            }
            Ok((postcard::to_allocvec(&()).unwrap(), Vec::new()))
        }

        async fn tenant_key_state(&self, _: OrgId) -> Result<TenantKeyState, GatewayError> {
            unreachable!()
        }
    }

    /// `I-T2`: what a program was told is stored is not lost because the tenant asks for much. What
    /// else is asked for ends: the server knows a change of a name for a minute only.
    #[tokio::test(start_paused = true)]
    async fn what_stores_is_asked_again_for_as_long_as_there_are_too_many() {
        for (why, verb, seconds, ends) in [
            (PosixErrno::TooMany, "write", 600, true),
            (PosixErrno::TooMany, "fsync", 600, true),
            // For the end of a file that is appended to.
            (PosixErrno::TooMany, "getattr", 600, true),
            (PosixErrno::TooMany, "unlink", 40, false),
            (PosixErrno::TooMany, "unlink", 20, true),
            (PosixErrno::Again, "write", 40, false),
            (PosixErrno::Again, "write", 20, true),
        ] {
            let (_, remote) = refuses(why, seconds);
            let ended = match verb {
                "unlink" => remote.ask_once::<()>(verb, &()).await.is_ok(),
                "getattr" => remote.ask_to_store::<()>(verb, &()).await.is_ok(),
                _ => remote.ask::<()>(verb, &(), &[]).await.is_ok(),
            };
            assert_eq!(ended, ends, "{why:?} {verb}");
        }
    }

    /// `I-T2`: each time that a write is turned away its data has crossed the network for nothing.
    #[tokio::test(start_paused = true)]
    async fn a_large_write_is_not_sent_every_second() {
        for (length, least, most) in [(8 << 20, 100, 250), (100, 500, 1300)] {
            let (server, remote) = refuses(PosixErrno::TooMany, 600);
            let data = vec![0; length];
            let asked = remote
                .ask_for::<()>("write", &(), &data, Asks::ToStore)
                .await;
            assert!(asked.is_ok());
            let times = server.asked.load(std::sync::atomic::Ordering::Relaxed);
            assert!((least..most).contains(&times), "{times} for {length}");
        }
    }

    /// Answers each question for a version with so many bytes.
    struct Sends(usize);

    #[async_trait::async_trait]
    impl PosixServer for Sends {
        async fn call(
            &self,
            _: &'static str,
            _: Vec<u8>,
            _: Vec<u8>,
        ) -> Result<(Vec<u8>, Vec<u8>), CallError> {
            let said = postcard::to_allocvec(&np::ReadVersionResponse::default()).unwrap();
            Ok((said, vec![0x41; self.0]))
        }

        async fn tenant_key_state(&self, _: OrgId) -> Result<TenantKeyState, GatewayError> {
            unreachable!()
        }
    }

    /// Whoever asked has room for no more.
    #[tokio::test]
    async fn a_version_with_more_than_was_asked_for_is_refused() {
        for (sent, had) in [
            (3, Ok(3)),
            (4, Ok(4)),
            (5, Err(NoVersion::Errno(libc::EIO))),
        ] {
            let (_, mut remote) = refuses(PosixErrno::Again, 0);
            remote.server = Arc::new(Sends(sent));
            let answer = remote.read_version(np::Node::default(), (0, 4), None, true);
            assert_eq!(answer.await.map(|answer| answer.data.len()), had, "{sent}");
        }
    }
}
