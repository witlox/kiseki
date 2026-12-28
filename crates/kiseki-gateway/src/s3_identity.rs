//! ADR-058 D3: whose an S3 request is. One place says it, from the head of the
//! request, before a byte of the body is read; the handlers are told.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use axum::http::{HeaderMap, Method, StatusCode, Uri};
use kiseki_common::ids::OrgId;
use kiseki_common::rights::{Identity, Requester};
use zeroize::Zeroizing;

pub use crate::mem_gateway::rights::NotGiven;
use crate::mem_gateway::same_tenant;
use crate::s3_auth::{AccessKeyStore, AuthError, SignedBody};

/// An access key: its secret, and whom it acts for.
pub type FoundKey = (Zeroizing<String>, Requester);

/// Why there is no such key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoKey {
    /// Nobody has it, or not any more.
    Unknown,
    /// The session token does not hold, is another key's, or was ended; or a key has one
    /// that needs none, or none and needs one.
    Token,
    /// The session is over.
    Expired,
    /// This node can't tell now.
    Unavailable,
}

/// A short-lived key. It has no `Debug`: the secret is in it.
pub struct GivenKey {
    /// Its id.
    pub id: String,
    /// Its secret, which is stored nowhere.
    pub secret: Zeroizing<String>,
    /// What goes with every request.
    pub session: String,
    /// It holds before this second (Unix time).
    pub expires: u64,
    /// Whom the provider vouched for.
    pub who: Identity,
}

/// That a node has the settings of all tenants as they were when it was asked to
/// [hear](AccessKeys::hear) them, or later ones.
pub struct Heard(());

impl Heard {
    /// To be made by nobody who has not.
    #[must_use]
    pub fn the_latest() -> Self {
        Self(())
    }
}

/// Where access keys are looked up.
#[async_trait::async_trait]
pub trait AccessKeys: Send + Sync {
    /// The key `id`, which came with the session token `session` if with one.
    ///
    /// # Errors
    /// See [`NoKey`].
    async fn find(&self, id: &str, session: Option<&str>) -> Result<FoundKey, NoKey>;

    /// Hears what the settings of the tenants are now. Many may wait for one answer.
    ///
    /// # Errors
    /// See [`NotGiven`].
    async fn hear(&self) -> Result<Heard, NotGiven>;

    /// A short-lived key for whom `token` names, of a provider of `tenant`, for `seconds`
    /// if they ask for a time (ADR-059 D4).
    ///
    /// # Errors
    /// See [`NotGiven`].
    async fn give(
        &self,
        heard: Heard,
        tenant: OrgId,
        token: &str,
        seconds: Option<u64>,
    ) -> Result<GivenKey, NotGiven>;
}

#[async_trait::async_trait]
impl AccessKeys for AccessKeyStore {
    async fn find(&self, id: &str, session: Option<&str>) -> Result<FoundKey, NoKey> {
        let (secret, tenant) = self.lookup(id).ok_or(NoKey::Unknown)?;
        if session.is_some() {
            return Err(NoKey::Token);
        }
        let secret = Zeroizing::new(secret.to_owned());
        // An access key says whose tenant it is, and not who uses it (ADR-059 D3).
        Ok((secret, Requester::unidentified(tenant)))
    }

    /// It knows no identity provider.
    async fn hear(&self) -> Result<Heard, NotGiven> {
        Ok(Heard::the_latest())
    }

    async fn give(
        &self,
        _: Heard,
        _: OrgId,
        _: &str,
        _: Option<u64>,
    ) -> Result<GivenKey, NotGiven> {
        Err(NotGiven::Refused)
    }
}

/// Who may use the S3 listener.
#[derive(Clone)]
pub enum S3Access {
    /// A plaintext listener: nobody can be told from anybody else, so every
    /// request is this tenant's, signed or not.
    Everybody(OrgId),
    /// A TLS listener: a request shows a signature, or its connection a
    /// tenant's certificate.
    Judged(Arc<dyn AccessKeys>),
}

/// What the certificate of a connection says: the tenant it names and until
/// when it is valid (milliseconds since 1970), if there is a certificate and
/// it names one. The TLS listener puts it in every request, and no other does.
#[derive(Clone, Copy, Debug)]
pub struct PeerTenant(pub Option<(OrgId, u64)>);

impl PeerTenant {
    /// What `cert_der` says, the client's certificate if it has one.
    #[must_use]
    pub fn of(cert_der: Option<&[u8]>) -> Self {
        use kiseki_transport::roles::{tenant_identity, valid_until_ms};
        Self(cert_der.and_then(|der| Some((tenant_identity(der)?, valid_until_ms(der)?))))
    }

    /// Whether the connection may ask for `tenant`: it shows no certificate of another.
    pub(crate) fn may_be(self, tenant: OrgId, now_ms: u64) -> bool {
        self.at(now_ms)
            .is_none_or(|named| same_tenant(named, tenant))
    }

    /// The tenant. A connection can outlive its certificate.
    fn at(self, now_ms: u64) -> Option<OrgId> {
        let Self(named) = self;
        named
            .filter(|(_, until_ms)| now_ms <= *until_ms)
            .map(|(tenant, _)| tenant)
    }

    /// Whose a request is by the certificate alone, which names a tenant and nobody in it
    /// (ADR-059 D3).
    pub(crate) fn caller(self, now_ms: u64) -> Option<Caller> {
        self.at(now_ms).map(|tenant| Caller {
            who: Requester::unidentified(tenant),
            signed: None,
            over_tls: true,
        })
    }
}

/// Whose a request is, and what its signature says of the body.
#[derive(Clone, Debug)]
pub struct Caller {
    /// Whom the handlers act for.
    pub who: Requester,
    signed: Option<Signed>,
    /// The request came over TLS.
    over_tls: bool,
}

/// What a signature says.
#[derive(Clone)]
struct Signed {
    key: String,
    session: Option<String>,
    body: SignedBody,
}

impl std::fmt::Debug for Signed {
    /// Without the session token, which is a part of the credential.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Signed")
    }
}

/// Why a request is not carried out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The signature that is there does not hold.
    Signature(AuthError),
    /// Neither a signature nor a tenant's certificate, or one of each that
    /// name two tenants.
    AccessDenied(&'static str),
    /// [`NoKey::Unavailable`].
    Unavailable,
}

impl From<AuthError> for Refusal {
    fn from(e: AuthError) -> Self {
        Self::Signature(e)
    }
}

impl From<NoKey> for Refusal {
    fn from(why: NoKey) -> Self {
        Self::Signature(match why {
            NoKey::Unknown => AuthError::UnknownAccessKey,
            NoKey::Token => AuthError::InvalidToken,
            NoKey::Expired => AuthError::ExpiredToken,
            NoKey::Unavailable => return Self::Unavailable,
        })
    }
}

impl Refusal {
    /// What the client is told: a status, the code of S3 and a text.
    #[must_use]
    pub fn answer(&self) -> (StatusCode, &'static str, &'static str) {
        match self {
            Self::Signature(e) => e.answer(),
            Self::AccessDenied(why) => (StatusCode::FORBIDDEN, "AccessDenied", why),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "ServiceUnavailable",
                "this node cannot check access keys now; try again",
            ),
        }
    }
}

impl S3Access {
    /// Whose the request with this head is. `peer` is what the listener says
    /// of its connection; without it the request has no certificate.
    ///
    /// # Errors
    /// It is nobody's: [`Refusal`].
    pub async fn caller(
        &self,
        (method, uri, headers): (&Method, &Uri, &HeaderMap),
        peer: Option<PeerTenant>,
        now_ms: u64,
    ) -> Result<Caller, Refusal> {
        let keys = match self {
            Self::Everybody(tenant) => {
                // Whoever sends one means to be somebody, and here nobody is.
                if crate::s3_auth::has_session_token(uri, headers) {
                    return Err(AuthError::InvalidToken.into());
                }
                return Ok(Caller {
                    who: Requester::unidentified(*tenant),
                    signed: None,
                    over_tls: peer.is_some(),
                });
            }
            Self::Judged(keys) => keys,
        };
        let over_tls = peer.is_some();
        let certified = peer.and_then(|peer| peer.at(now_ms));
        // A signature that is there is judged, whatever the certificate says.
        let Some(claim) = crate::s3_auth::claim(method, uri, headers, now_ms)? else {
            let by_certificate = peer.and_then(|peer| peer.caller(now_ms));
            return by_certificate.ok_or(Refusal::AccessDenied(
                "the request has no signature and no tenant's certificate",
            ));
        };
        let (key, session) = (claim.access_key(), claim.session());
        let (secret, who) = keys.find(key, session).await?;
        let body = claim.verify(&secret)?;
        if certified.is_some_and(|other| !same_tenant(other, who.tenant())) {
            return Err(Refusal::AccessDenied(
                "the access key is not of the certificate's tenant",
            ));
        }
        Ok(Caller {
            who,
            signed: Some(Signed {
                key: key.to_owned(),
                session: session.map(str::to_owned),
                body,
            }),
            over_tls,
        })
    }

    /// Where a token is exchanged for a key, if requests are told apart.
    pub(crate) fn keys(&self) -> Option<&Arc<dyn AccessKeys>> {
        match self {
            Self::Everybody(_) => None,
            Self::Judged(keys) => Some(keys),
        }
    }

    /// ADR-058 D5: whether `caller` still is who it was. Asked after the body
    /// was read, before anything is stored.
    ///
    /// # Errors
    /// Its key was revoked, its session is over, or that cannot be told.
    pub async fn still(&self, caller: &Caller) -> Result<(), Refusal> {
        let (Self::Judged(keys), Some(signed)) = (self, &caller.signed) else {
            return Ok(());
        };
        let found = keys.find(&signed.key, signed.session.as_deref()).await?;
        if found.1 != caller.who {
            return Err(AuthError::UnknownAccessKey.into());
        }
        Ok(())
    }
}

impl Caller {
    /// What the body has to be.
    pub fn body(&self) -> SignedBody {
        let signed = self.signed.as_ref();
        signed.map_or(SignedBody::Unsigned, |signed| signed.body.clone())
    }

    /// The tenant if the request showed whose it is, for a metric.
    #[must_use]
    pub fn known_as(&self) -> Option<OrgId> {
        (self.over_tls || self.signed.is_some()).then_some(self.who.tenant())
    }

    /// What the request shows, for its record (`I-NG7`): the id of a key, which is no
    /// secret, or the tenant of a certificate.
    pub(crate) fn principal(&self) -> Arc<str> {
        match (&self.signed, self.known_as()) {
            (Some(signed), _) => Arc::from(signed.key.as_str()),
            (None, Some(tenant)) => crate::recording::certificate_of(tenant),
            (None, None) => Arc::from("unauthenticated"),
        }
    }

    /// Whether the request came over TLS (ADR-058 D3): what this connection
    /// is, whatever a header says.
    #[must_use]
    pub fn over_tls(&self) -> bool {
        self.over_tls
    }

    /// Where the request can be sent instead: a signed one nowhere, since the
    /// name of the host is signed too (ADR-058 D4).
    pub(crate) fn redirects<'a>(
        &self,
        peers: &'a HashMap<u64, String>,
    ) -> &'a HashMap<u64, String> {
        static NOWHERE: LazyLock<HashMap<u64, String>> = LazyLock::new(HashMap::new);
        if self.signed.is_some() {
            &NOWHERE
        } else {
            peers
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::body::Body;
    use axum::http::Request;
    use axum::Router;
    use http_body_util::BodyExt;
    use kiseki_composition::composition::CompositionStore;
    use tower::ServiceExt;

    use super::*;
    use crate::mem_gateway::InMemoryGateway;
    use crate::s3::S3Gateway;
    use crate::s3_auth::{canonical_request, hex_encode, sha256, Signer};

    const A: OrgId = OrgId(uuid::Uuid::from_u128(0xA));
    const B: OrgId = OrgId(uuid::Uuid::from_u128(0xB));
    const DENIED: (StatusCode, &str) = (StatusCode::FORBIDDEN, "AccessDenied");

    /// Two tenants' keys, which a test can take away after so many lookups.
    struct Keys {
        store: AccessKeyStore,
        lookups_left: Mutex<u32>,
        then: Result<FoundKey, NoKey>,
    }

    /// Of tenant A.
    fn alice() -> Requester {
        let who = kiseki_common::rights::Identity {
            issuer: "https://idp.example".into(),
            subject: "alice".into(),
            groups: Vec::new().into(),
        };
        Requester::identified(A, who)
    }

    impl Keys {
        fn new(lookups: u32, then: Result<FoundKey, NoKey>) -> Self {
            let mut store = AccessKeyStore::new();
            store.insert("KEY-A".into(), "secret-a".into(), A);
            store.insert("KEY-B".into(), "secret-b".into(), B);
            Self {
                store,
                lookups_left: Mutex::new(lookups),
                then,
            }
        }
    }

    #[async_trait::async_trait]
    impl AccessKeys for Keys {
        async fn find(&self, id: &str, session: Option<&str>) -> Result<FoundKey, NoKey> {
            let left = self.lookups_left.lock().unwrap().checked_sub(1);
            let Some(left) = left else {
                return self.then.clone();
            };
            *self.lookups_left.lock().unwrap() = left;
            match (id, session) {
                ("KEY-T", Some("alices")) => Ok((Zeroizing::new("secret-t".into()), alice())),
                ("KEY-T", Some("old")) => Err(NoKey::Expired),
                ("KEY-T", _) => Err(NoKey::Token),
                _ => self.store.find(id, session).await,
            }
        }

        async fn hear(&self) -> Result<Heard, NotGiven> {
            Ok(Heard::the_latest())
        }

        async fn give(
            &self,
            _: Heard,
            _: OrgId,
            _: &str,
            _: Option<u64>,
        ) -> Result<GivenKey, NotGiven> {
            Err(NotGiven::Refused)
        }
    }

    fn judged() -> S3Access {
        S3Access::Judged(Arc::new(Keys::new(u32::MAX, Err(NoKey::Unknown))))
    }

    fn gateway() -> Arc<InMemoryGateway> {
        Arc::new(InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(kiseki_chunk::store::ChunkStore::new()),
            kiseki_crypto::keys::SystemMasterKey::new([0; 32], kiseki_common::tenancy::KeyEpoch(1)),
        ))
    }

    fn router(gateway: &Arc<InMemoryGateway>, access: S3Access) -> Router {
        let gateway = S3Gateway::new(Arc::clone(gateway));
        crate::s3_server::s3_router_with_peers(
            gateway,
            access,
            None,
            None,
            None,
            HashMap::new(),
            None,
        )
    }

    struct Answer {
        status: StatusCode,
        headers: HeaderMap,
        body: String,
    }

    impl Answer {
        /// The status, and the code of the S3 error if there is one.
        fn told(&self) -> (StatusCode, &str) {
            let code = self.body.split_once("<Code>").map(|(_, rest)| rest);
            let code = code.and_then(|rest| rest.split_once("</Code>"));
            (self.status, code.map_or("", |(code, _)| code))
        }
    }

    async fn send(app: &Router, request: Request<Body>) -> Answer {
        let answer = app.clone().oneshot(request).await.unwrap();
        let (status, headers) = (answer.status(), answer.headers().clone());
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        Answer {
            status,
            headers,
            body,
        }
    }

    /// A request over a connection whose certificate names `peer`.
    fn plain(peer: Option<OrgId>, method: &str, uri: &str, body: &str) -> Request<Body> {
        let request = Request::builder().method(method).uri(uri);
        let request = request.extension(PeerTenant(peer.map(|tenant| (tenant, u64::MAX))));
        request.body(Body::from(body.to_owned())).unwrap()
    }

    /// The same, signed with `key` for a body with the hash of `signed_body`.
    fn signed(
        key: (&str, &str),
        head: (Option<OrgId>, &str, &str),
        signed_body: &str,
        body: &str,
    ) -> Request<Body> {
        signed_in(None, key, head, signed_body, body)
    }

    /// The same with the session token `session`.
    fn signed_in(
        session: Option<&str>,
        key: (&str, &str),
        (peer, method, uri): (Option<OrgId>, &str, &str),
        signed_body: &str,
        body: &str,
    ) -> Request<Body> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let time = crate::s3_list::iso_time(now.unwrap().as_secs() * 1000);
        let time = time.replace(['-', ':'], "").replace(".000Z", "Z");
        let hash = hex_encode(sha256(signed_body.as_bytes()).as_ref());
        let mut request = plain(peer, method, uri, body);
        let headers = request.headers_mut();
        headers.insert("host", "s3.test".parse().unwrap());
        headers.insert("x-amz-date", time.parse().unwrap());
        headers.insert("x-amz-content-sha256", hash.parse().unwrap());
        let mut names = vec!["host", "x-amz-content-sha256", "x-amz-date"];
        if let Some(session) = session {
            headers.insert("x-amz-security-token", session.parse().unwrap());
            names.push("x-amz-security-token");
        }
        let canonical = canonical_request(
            request.method(),
            request.uri(),
            request.headers(),
            &names,
            &hash,
        );
        let signer = Signer::new(key.1, &time, "us-east-1", "s3");
        let signature = signer.sign(&signer.of_request(&canonical.unwrap()));
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{}/us-east-1/s3/aws4_request, SignedHeaders={}, \
             Signature={signature}",
            key.0,
            &time[..8],
            names.join(";"),
        );
        let headers = request.headers_mut();
        headers.insert("authorization", authorization.parse().unwrap());
        request
    }

    const KEY_A: (&str, &str) = ("KEY-A", "secret-a");
    const KEY_B: (&str, &str) = ("KEY-B", "secret-b");

    /// `I-NG7`: the record names the key, and never its secret.
    #[tokio::test]
    async fn a_record_names_the_key_that_signed() {
        let (parts, _) = signed(KEY_A, (None, "GET", "/bucket-b"), "", "").into_parts();
        let head = (&parts.method, &parts.uri, &parts.headers);
        let caller = judged()
            .caller(head, None, crate::s3_server::now_ms())
            .await;
        let caller = caller.map_err(|_| "refused").unwrap();
        assert_eq!(&*caller.principal(), "KEY-A");
    }

    /// D3's table. Whose a request is shows in whose the bucket is that it
    /// makes: only its owner can see it.
    #[tokio::test]
    async fn a_request_is_its_keys_or_its_certificates_tenants() {
        for (request, owner) in [
            (plain(Some(A), "PUT", "/bucket-b", ""), A),
            (plain(Some(B), "PUT", "/bucket-b", ""), B),
            (signed(KEY_A, (None, "PUT", "/bucket-b"), "", ""), A),
            (signed(KEY_B, (None, "PUT", "/bucket-b"), "", ""), B),
            (signed(KEY_B, (Some(B), "PUT", "/bucket-b"), "", ""), B),
        ] {
            let app = router(&gateway(), judged());
            assert_eq!(send(&app, request).await.status, StatusCode::OK);
            for tenant in [A, B] {
                let seen = send(&app, plain(Some(tenant), "HEAD", "/bucket-b", "")).await;
                assert_eq!(seen.status == StatusCode::OK, tenant == owner);
            }
        }
    }

    /// D3: neither shows nothing, whatever a header says; and a signature
    /// that fails does not fall back to the certificate beside it.
    #[tokio::test]
    async fn a_request_that_shows_nothing_or_too_much_is_refused() {
        let app = router(&gateway(), judged());
        let with = |name: &'static str, value: &'static str, mut request: Request<Body>| {
            request.headers_mut().insert(name, value.parse().unwrap());
            request
        };
        let put = |peer| plain(peer, "PUT", "/bucket-b", "");
        let mut unknown_peer = put(None);
        unknown_peer.extensions_mut().remove::<PeerTenant>();
        // The connection is older than the certificate's validity.
        let mut expired = put(None);
        expired.extensions_mut().insert(PeerTenant(Some((A, 1))));
        let forbidden = |code| (StatusCode::FORBIDDEN, code);
        for (request, told) in [
            (put(None), DENIED),
            (unknown_peer, DENIED),
            (expired, DENIED),
            (with("x-forwarded-proto", "http", put(None)), DENIED),
            (signed(KEY_B, (Some(A), "PUT", "/bucket-b"), "", ""), DENIED),
            (
                signed(("KEY-A", "wrong"), (Some(A), "PUT", "/bucket-b"), "", ""),
                forbidden("SignatureDoesNotMatch"),
            ),
            (
                signed(("KEY-C", "secret-a"), (Some(A), "PUT", "/bucket-b"), "", ""),
                forbidden("InvalidAccessKeyId"),
            ),
            (
                plain(Some(A), "PUT", "/bucket-b?X-Amz-Signature=00", ""),
                (StatusCode::BAD_REQUEST, "InvalidRequest"),
            ),
        ] {
            let asked = format!("{request:?}");
            assert_eq!(send(&app, request).await.told(), told, "{asked}");
        }
        let basic = with("authorization", "Basic YTpi", put(Some(A)));
        assert!(send(&app, basic).await.status.is_client_error());
        let left = send(&app, plain(Some(A), "GET", "/", "")).await;
        assert!(!left.body.contains("<Name>"), "{}", left.body);
    }

    /// D3: over plaintext nobody is judged, so that a client with any
    /// credentials can try the server out.
    #[tokio::test]
    async fn without_tls_everybody_is_the_one_tenant() {
        let app = router(&gateway(), S3Access::Everybody(A));
        let first = send(
            &app,
            signed(("NOBODY", "x"), (None, "PUT", "/bucket-b"), "", ""),
        )
        .await;
        assert_eq!(first.status, StatusCode::OK);
        for request in [
            plain(None, "HEAD", "/bucket-b", ""),
            plain(Some(B), "HEAD", "/bucket-b", ""),
            signed(KEY_B, (None, "HEAD", "/bucket-b"), "", ""),
        ] {
            assert_eq!(send(&app, request).await.status, StatusCode::OK);
        }
    }

    /// I-T1, D6: nothing tells one tenant that another's bucket or object is
    /// there, but for the bucket's name being taken.
    #[tokio::test]
    async fn another_tenants_things_are_as_if_they_were_not_there() {
        let gateway = gateway();
        let app = router(&gateway, judged());
        let as_a = |method, uri: &str, body| plain(Some(A), method, uri, body);
        let as_b = |method, uri: &str, body| plain(Some(B), method, uri, body);
        send(&app, as_a("PUT", "/bucket-a", "")).await;
        send(&app, as_b("PUT", "/bucket-b", "")).await;
        let put = send(&app, as_a("PUT", "/bucket-a/k", "content")).await;
        assert_eq!(put.status, StatusCode::OK);
        let id = put.headers["etag"].to_str().unwrap().trim_matches('"');
        let upload = send(&app, as_a("POST", "/bucket-a/big?uploads", ""))
            .await
            .body;
        let upload = upload.split_once("<UploadId>").unwrap().1;
        let upload = upload.split_once("</UploadId>").unwrap().0;

        // What B is told of A's, and of what is nowhere.
        let nowhere = uuid::Uuid::from_u128(0xF00).to_string();
        for (method, theirs, none, body) in [
            ("HEAD", "/bucket-a".into(), "/none".into(), ""),
            ("DELETE", "/bucket-a".into(), "/none".into(), ""),
            ("GET", "/bucket-a".into(), "/none".into(), ""),
            ("GET", "/bucket-a/k".into(), "/none/k".into(), ""),
            ("HEAD", "/bucket-a/k".into(), "/none/k".into(), ""),
            ("PUT", "/bucket-a/k".into(), "/none/k".into(), "x"),
            ("DELETE", "/bucket-a/k".into(), "/none/k".into(), ""),
            (
                "GET",
                format!("/bucket-b/{id}"),
                format!("/bucket-b/{nowhere}"),
                "",
            ),
            (
                "HEAD",
                format!("/bucket-b/{id}"),
                format!("/bucket-b/{nowhere}"),
                "",
            ),
            (
                "DELETE",
                format!("/bucket-b/{id}"),
                format!("/bucket-b/{nowhere}"),
                "",
            ),
            ("GET", format!("/bucket-a/{id}"), format!("/none/{id}"), ""),
            (
                "DELETE",
                format!("/bucket-a/{id}"),
                format!("/none/{id}"),
                "",
            ),
            (
                "PUT",
                format!("/bucket-a/big?partNumber=1&uploadId={upload}"),
                format!("/none/big?partNumber=1&uploadId={upload}"),
                "x",
            ),
            (
                "DELETE",
                format!("/bucket-a/big?uploadId={upload}"),
                format!("/none/big?uploadId={upload}"),
                "",
            ),
            (
                "POST",
                format!("/bucket-a/big?uploadId={upload}"),
                format!("/none/big?uploadId={upload}"),
                "",
            ),
        ] {
            let (theirs, none): (String, String) = (theirs, none);
            let told = send(&app, as_b(method, &theirs, body)).await;
            let same = send(&app, as_b(method, &none, body)).await;
            assert_eq!(told.told(), same.told(), "{method} {theirs}");
            // A listing repeats the name that was asked for.
            let same = same
                .body
                .replace("<Name>none</Name>", "<Name>bucket-a</Name>");
            assert_eq!(told.body, same, "{method} {theirs}");
        }
        let taken = send(&app, as_b("PUT", "/bucket-a", "")).await;
        assert_eq!(taken.told(), (StatusCode::CONFLICT, "BucketAlreadyExists"));
        let listed = send(&app, as_b("GET", "/", "")).await.body;
        assert!(
            listed.contains("<Name>bucket-b</Name>") && !listed.contains("<Name>bucket-a</Name>")
        );

        // And A still has all of it.
        let read = send(&app, as_a("GET", "/bucket-a/k", "")).await;
        assert_eq!(
            (read.status, read.body.as_str()),
            (StatusCode::OK, "content")
        );
        let part = format!("/bucket-a/big?partNumber=1&uploadId={upload}");
        assert_eq!(
            send(&app, as_a("PUT", &part, "x")).await.status,
            StatusCode::OK
        );
        let listed = send(&app, as_a("GET", "/", "")).await.body;
        assert!(
            listed.contains("<Name>bucket-a</Name>") && !listed.contains("<Name>bucket-b</Name>")
        );
    }

    /// The three requests with a body that something is made of.
    async fn with_bodies(app: &Router) -> [(&'static str, String, String); 3] {
        with_bodies_of(app, |method, uri, body| plain(Some(A), method, uri, body)).await
    }

    /// The same, of an upload that whoever `asks` has begun.
    async fn with_bodies_of(
        app: &Router,
        asks: impl Fn(&str, &str, &str) -> Request<Body>,
    ) -> [(&'static str, String, String); 3] {
        send(app, asks("PUT", "/bucket-b", "")).await;
        let begun = send(app, asks("POST", "/bucket-b/big?uploads", ""))
            .await
            .body;
        let id = begun.split_once("<UploadId>").unwrap().1;
        let id = id.split_once("</UploadId>").unwrap().0;
        let part = format!("/bucket-b/big?partNumber=1&uploadId={id}");
        let stored = send(app, asks("PUT", &part, "part")).await;
        let etag = stored.headers["etag"].to_str().unwrap();
        let list = format!(
            "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{etag}</ETag></Part>\
             </CompleteMultipartUpload>"
        );
        [
            ("PUT", "/bucket-b/k".into(), "content".into()),
            (
                "PUT",
                format!("/bucket-b/big?partNumber=2&uploadId={id}"),
                "two".into(),
            ),
            ("POST", format!("/bucket-b/big?uploadId={id}"), list),
        ]
    }

    async fn nothing_was_stored(app: &Router) {
        let listed = send(app, plain(Some(A), "GET", "/bucket-b", "")).await;
        assert_eq!(listed.status, StatusCode::OK);
        assert!(!listed.body.contains("<Key>"), "{}", listed.body);
    }

    /// D4: the body is what was signed, or nothing comes of it.
    #[tokio::test]
    async fn a_body_that_was_not_signed_is_not_taken() {
        let app = router(&gateway(), judged());
        let requests = with_bodies(&app).await;
        for (method, uri, body) in &requests {
            let forged = signed(KEY_A, (None, method, uri), "another", body);
            let told = send(&app, forged).await;
            let mismatch = (StatusCode::BAD_REQUEST, "XAmzContentSHA256Mismatch");
            assert_eq!(told.told(), mismatch, "{method} {uri}");
        }
        nothing_was_stored(&app).await;
        for (method, uri, body) in &requests {
            let honest = signed(KEY_A, (None, method, uri), body, body);
            let told = send(&app, honest).await;
            assert_eq!(told.status, StatusCode::OK, "{method} {uri}: {}", told.body);
        }
    }

    /// D5: a key that was revoked, or cannot be confirmed any more, while the
    /// body came in: nothing is stored.
    #[tokio::test]
    async fn a_key_has_to_hold_until_the_body_is_there() {
        let secret = || Zeroizing::new("secret-a".to_owned());
        for (then, told) in [
            (
                Err(NoKey::Unknown),
                (StatusCode::FORBIDDEN, "InvalidAccessKeyId"),
            ),
            (
                Err(NoKey::Expired),
                (StatusCode::BAD_REQUEST, "ExpiredToken"),
            ),
            (Err(NoKey::Token), (StatusCode::FORBIDDEN, "InvalidToken")),
            (
                Ok((secret(), Requester::unidentified(B))),
                (StatusCode::FORBIDDEN, "InvalidAccessKeyId"),
            ),
            // The same tenant, and somebody else in it.
            (
                Ok((secret(), alice())),
                (StatusCode::FORBIDDEN, "InvalidAccessKeyId"),
            ),
            (
                Err(NoKey::Unavailable),
                (StatusCode::SERVICE_UNAVAILABLE, "ServiceUnavailable"),
            ),
        ] {
            let gateway = gateway();
            let app = router(&gateway, judged());
            for (method, uri, body) in with_bodies(&app).await {
                let access = S3Access::Judged(Arc::new(Keys::new(1, then.clone())));
                let losing = router(&gateway, access);
                let request = signed(KEY_A, (None, method, &uri), &body, &body);
                let answer = send(&losing, request).await;
                assert_eq!(answer.told(), told, "{method} {uri}");
            }
            nothing_was_stored(&app).await;
        }
    }

    /// The second look at a key is with its session token too.
    #[tokio::test]
    async fn who_is_in_a_session_can_send_bodies() {
        let app = router(&gateway(), judged());
        let hers = |method: &str, uri: &str, body: &str| {
            signed_in(Some("alices"), KEY_T, (None, method, uri), body, body)
        };
        for (method, uri, body) in with_bodies_of(&app, hers).await {
            let request = hers(method, &uri, &body);
            let answer = send(&app, request).await;
            assert_eq!(answer.told(), (StatusCode::OK, ""), "{method} {uri}");
        }
    }

    /// D5: a node that cannot tell says so, and that it may pass.
    #[tokio::test]
    async fn a_node_that_cannot_check_keys_asks_to_try_again() {
        let access = S3Access::Judged(Arc::new(Keys::new(0, Err(NoKey::Unavailable))));
        let app = router(&gateway(), access);
        let answer = send(&app, signed(KEY_A, (Some(A), "PUT", "/bucket-b"), "", "")).await;
        let busy = (StatusCode::SERVICE_UNAVAILABLE, "ServiceUnavailable");
        assert_eq!(answer.told(), busy);
        assert!(answer.headers.contains_key("retry-after"));
        // It can still tell a certificate.
        let answer = send(&app, plain(Some(A), "PUT", "/bucket-b", "")).await;
        assert_eq!(answer.status, StatusCode::OK);
    }

    /// Whose a request is, or what its sender is told.
    async fn asked_by(
        access: &S3Access,
        request: Request<Body>,
    ) -> Result<Requester, (StatusCode, &'static str)> {
        let peer = request.extensions().get::<PeerTenant>().copied();
        let head = (request.method(), request.uri(), request.headers());
        let caller = access.caller(head, peer, crate::s3_server::now_ms()).await;
        caller.map(|caller| caller.who).map_err(|refusal| {
            let (status, code, _) = refusal.answer();
            (status, code)
        })
    }

    const KEY_T: (&str, &str) = ("KEY-T", "secret-t");

    /// ADR-059 D3, D4: a key with its session token acts for whom it was given to. A
    /// token that does not hold is not left out: the request is refused (`I-Acc1`).
    #[tokio::test]
    async fn a_request_in_a_session_is_its_identitys() {
        let get = |peer| (peer, "GET", "/bucket-a/k");
        let in_session = |session, key| signed_in(session, key, get(None), "", "");
        let no_token = (StatusCode::FORBIDDEN, "InvalidToken");
        let malformed = (StatusCode::BAD_REQUEST, "AuthorizationHeaderMalformed");
        let expired = (StatusCode::BAD_REQUEST, "ExpiredToken");
        let mismatch = (StatusCode::FORBIDDEN, "SignatureDoesNotMatch");
        let with_token = |mut request: Request<Body>| {
            let token = "alices".parse().unwrap();
            request.headers_mut().insert("x-amz-security-token", token);
            request
        };
        let mut two = in_session(Some("alices"), KEY_T);
        two.headers_mut()
            .append("x-amz-security-token", "alices".parse().unwrap());
        let mut elsewhere = signed(KEY_A, get(None), "", "");
        *elsewhere.uri_mut() = "/bucket-a/k?X-Amz-Security-Token=alices".parse().unwrap();
        for (request, told) in [
            (in_session(Some("alices"), KEY_T), Ok(alice())),
            (
                signed_in(Some("alices"), KEY_T, get(Some(A)), "", ""),
                Ok(alice()),
            ),
            (
                signed_in(Some("alices"), KEY_T, get(Some(B)), "", ""),
                Err(DENIED),
            ),
            (
                in_session(Some("alices"), ("KEY-T", "other")),
                Err(mismatch),
            ),
            (in_session(Some("old"), KEY_T), Err(expired)),
            (in_session(Some("bobs"), KEY_T), Err(no_token)),
            (in_session(None, KEY_T), Err(no_token)),
            (in_session(Some("alices"), KEY_A), Err(no_token)),
            // Not signed with the request, there twice, or in the other place.
            (with_token(signed(KEY_A, get(None), "", "")), Err(malformed)),
            (two, Err(malformed)),
            (elsewhere, Err((StatusCode::BAD_REQUEST, "InvalidRequest"))),
            // Beside a certificate, which would be asked otherwise.
            (
                with_token(plain(Some(A), "GET", "/bucket-a/k", "")),
                Err(no_token),
            ),
            (
                plain(
                    Some(A),
                    "GET",
                    "/bucket-a/k?x-amz-security-token=alices",
                    "",
                ),
                Err(no_token),
            ),
        ] {
            let what = format!("{} {:?}", request.uri(), request.headers());
            assert_eq!(asked_by(&judged(), request).await, told, "{what}");
        }
        // Where nobody is told from anybody else, nobody is somebody.
        let everybody = S3Access::Everybody(A);
        let request = in_session(Some("alices"), KEY_T);
        assert_eq!(asked_by(&everybody, request).await, Err(no_token));
        let request = signed(KEY_A, get(None), "", "");
        assert_eq!(
            asked_by(&everybody, request).await,
            Ok(Requester::unidentified(A))
        );
    }

    /// The same in a signed URL, where the token is signed with the rest of the query.
    #[tokio::test]
    async fn a_signed_url_can_be_of_a_session() {
        let url = |token: &str| {
            let now = std::time::Duration::from_millis(crate::s3_server::now_ms());
            let time = crate::s3_list::iso_time(now.as_secs() * 1000);
            let time = time.replace(['-', ':'], "").replace(".000Z", "Z");
            let uri = format!(
                "/bucket-a/k?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=KEY-T%2F{}\
                 %2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date={time}&X-Amz-Expires=60{token}\
                 &X-Amz-SignedHeaders=host",
                &time[..8]
            );
            let mut request = plain(None, "GET", &uri, "");
            let host = "s3.test".parse().unwrap();
            request.headers_mut().insert("host", host);
            let (method, headers) = (request.method(), request.headers());
            let canonical = canonical_request(
                method,
                request.uri(),
                headers,
                &["host"],
                "UNSIGNED-PAYLOAD",
            );
            let signer = Signer::new(KEY_T.1, &time, "us-east-1", "s3");
            let signature = signer.sign(&signer.of_request(&canonical.unwrap()));
            (request, format!("{uri}&X-Amz-Signature={signature}"))
        };
        let (mut request, signed) = url("&X-Amz-Security-Token=alices");
        *request.uri_mut() = signed.parse().unwrap();
        assert_eq!(asked_by(&judged(), request).await, Ok(alice()));
        let (mut request, signed) = url("");
        *request.uri_mut() = signed.parse().unwrap();
        let missing = Err((StatusCode::FORBIDDEN, "InvalidToken"));
        assert_eq!(asked_by(&judged(), request).await, missing);
        // Put in after it was signed.
        let (mut request, signed) = url("");
        *request.uri_mut() = format!("{signed}&X-Amz-Security-Token=alices")
            .parse()
            .unwrap();
        let forged = Err((StatusCode::FORBIDDEN, "SignatureDoesNotMatch"));
        assert_eq!(asked_by(&judged(), request).await, forged);
    }

    /// D3's order: who is refused costs no byte of the body, and no look at
    /// the other headers.
    #[tokio::test]
    async fn who_it_is_comes_first() {
        let app = router(&gateway(), judged());
        let body =
            futures::stream::poll_fn(|_| -> std::task::Poll<Option<Result<Vec<u8>, String>>> {
                panic!("the body was read")
            });
        let request = Request::builder()
            .method("PUT")
            .uri("/bucket-b/k?unknown=1");
        let request = request.header("x-kiseki-perspective", "not a token");
        let request = request.body(Body::from_stream(body)).unwrap();
        assert_eq!(send(&app, request).await.told(), DENIED);
    }
}
