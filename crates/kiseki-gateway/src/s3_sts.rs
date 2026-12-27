//! ADR-059 D4: `AssumeRoleWithWebIdentity` on the S3 address. It trades a token of the
//! tenant's own identity provider for a short-lived S3 key. The AWS SDKs and command line
//! make this call by themselves when they are given a token file.
//!
//! It asks for no signature, so anybody can call it: what they send is limited in size and
//! time, and how many are looked at together, for each address and for each tenant.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use kiseki_common::ids::OrgId;
use kiseki_control::idp::session::LIFE_S;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::s3_auth::parameters;
use crate::s3_identity::{AccessKeys, GivenKey, NotGiven, PeerTenant};
use crate::s3_list::iso_time;
use crate::s3_server::xml_text;

/// The most that a request may be, and how long it may take to arrive.
const MAX_BODY: usize = 16 * 1024;
const BODY_WAIT: Duration = Duration::from_secs(5);

/// How many requests of one address, and for one tenant, are looked at together. Many jobs
/// of a tenant may start at once behind one address: the others wait.
const OF_AN_ADDRESS: usize = 64;
const OF_A_TENANT: usize = 256;
const PLACE_WAIT: Duration = Duration::from_secs(5);

/// How many addresses or tenants without a request may be remembered.
const MAX_IDLE: usize = 1024;

/// Where a connection is from. The TLS listener puts it in every request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Source(IpAddr);

impl Source {
    pub(crate) fn of(address: IpAddr) -> Self {
        Self(match address.to_canonical() {
            // Whoever has one address of such a network has them all.
            IpAddr::V6(v6) => {
                let network = u128::from(v6) & (u128::MAX << 64);
                Ipv6Addr::from(network).into()
            }
            v4 @ IpAddr::V4(_) => v4,
        })
    }
}

/// Places for requests, so many for each `K`.
struct Places<K> {
    each: usize,
    of: Mutex<HashMap<K, Arc<Semaphore>>>,
}

impl<K: Eq + Hash> Places<K> {
    fn new(each: usize) -> Self {
        let of = Mutex::default();
        Self { each, of }
    }

    /// A place of `whose`, for as long as the answer is kept; `None` if none becomes free.
    async fn take(&self, whose: K) -> Option<OwnedSemaphorePermit> {
        let places = {
            let mut of = self.of.lock().unwrap_or_else(PoisonError::into_inner);
            if of.len() >= MAX_IDLE {
                // A place that is taken or waited for holds on to them.
                of.retain(|_, places| Arc::strong_count(places) > 1);
            }
            let places = of.entry(whose);
            Arc::clone(places.or_insert_with(|| Arc::new(Semaphore::new(self.each))))
        };
        let place = tokio::time::timeout(PLACE_WAIT, places.acquire_owned()).await;
        place.ok()?.ok()
    }
}

/// The exchange of one listener.
pub(crate) struct Exchange {
    addresses: Places<Source>,
    tenants: Places<OrgId>,
}

impl Default for Exchange {
    fn default() -> Self {
        Self {
            addresses: Places::new(OF_AN_ADDRESS),
            tenants: Places::new(OF_A_TENANT),
        }
    }
}

/// What the client is told: a status, the code of STS and a text.
type Wrong = (StatusCode, &'static str, &'static str);

fn invalid(why: &'static str) -> Wrong {
    (StatusCode::BAD_REQUEST, "ValidationError", why)
}

const BUSY: Wrong = (
    StatusCode::SERVICE_UNAVAILABLE,
    "ServiceUnavailable",
    "this node cannot give a key now; try again",
);

/// What was asked for. It has no `Debug`: the token is in it.
struct Asked {
    role: String,
    tenant: OrgId,
    token: String,
    seconds: Option<u64>,
}

impl Asked {
    /// `body` is a form.
    fn read(body: &[u8]) -> Result<Self, Wrong> {
        let body = std::str::from_utf8(body).map_err(|_| invalid("the request is no text"))?;
        let mut fields = HashMap::new();
        for (name, value) in parameters(&body.replace('+', "%20")) {
            let field = String::from_utf8(name)
                .ok()
                .zip(String::from_utf8(value).ok());
            let (name, value) = field.ok_or(invalid("the request is no text"))?;
            if fields.insert(name, value).is_some() {
                return Err(invalid("a parameter is there twice"));
            }
        }
        let mut take = |name: &str| fields.remove(name);
        if take("Action").as_deref() != Some("AssumeRoleWithWebIdentity") {
            let why = "the only action here is AssumeRoleWithWebIdentity";
            return Err((StatusCode::BAD_REQUEST, "InvalidAction", why));
        }
        if take("Version").is_some_and(|version| version != "2011-06-15") {
            return Err(invalid("Version is not 2011-06-15"));
        }
        // What the client calls its session. The record has the id of the key.
        take("RoleSessionName");
        let role = take("RoleArn").unwrap_or_default();
        let tenant = tenant_of(&role).ok_or(invalid(
            "RoleArn is not arn:kiseki:iam::<tenant id>:role/identity",
        ))?;
        let token = take("WebIdentityToken").ok_or(invalid("WebIdentityToken is missing"))?;
        let seconds = match take("DurationSeconds") {
            None => None,
            Some(text) => {
                let seconds = text.parse().ok().filter(|seconds| LIFE_S.contains(seconds));
                Some(seconds.ok_or(invalid("DurationSeconds is not from 900 to 43200"))?)
            }
        };
        // A policy above all: who sends one expects the key to be able to do less.
        if !fields.is_empty() {
            let why = "a parameter is not supported: a policy, or one that is not known";
            return Err((StatusCode::NOT_IMPLEMENTED, "NotImplemented", why));
        }
        Ok(Self {
            role,
            tenant,
            token,
            seconds,
        })
    }
}

/// The tenant that `role` names.
fn tenant_of(role: &str) -> Option<OrgId> {
    let id = role.strip_prefix("arn:kiseki:iam::")?;
    let id = id.strip_suffix(":role/identity")?;
    let tenant = uuid::Uuid::try_parse(id).ok()?;
    // Not one of the other ways to write it.
    (tenant.to_string() == id).then_some(OrgId(tenant))
}

impl Exchange {
    /// Answers `request`, a `POST /`, by `keys`. `now_ms` is the time.
    pub(crate) async fn answer(
        &self,
        keys: Option<&Arc<dyn AccessKeys>>,
        request: axum::extract::Request,
        now_ms: u64,
    ) -> Response {
        match self.exchange(keys, request, now_ms).await {
            Ok((asked, key)) => given(&asked, &key),
            Err(wrong) => {
                tracing::warn!(code = wrong.1, "S3: a token was not exchanged");
                refused(wrong)
            }
        }
    }

    async fn exchange(
        &self,
        keys: Option<&Arc<dyn AccessKeys>>,
        request: axum::extract::Request,
        now_ms: u64,
    ) -> Result<(Asked, GivenKey), Wrong> {
        let denied = |why| (StatusCode::FORBIDDEN, "AccessDenied", why);
        let extensions = request.extensions();
        let peer = extensions.get::<PeerTenant>().copied();
        let source = extensions.get::<Source>().copied();
        // The token, and the key, would be anybody's on the way.
        let (Some(keys), Some(peer), Some(source)) = (keys, peer, source) else {
            return Err(denied("a token is exchanged over TLS only"));
        };
        if request.uri().query().is_some() {
            return Err(invalid("the parameters belong in the body of the request"));
        }
        let body = axum::body::to_bytes(request.into_body(), MAX_BODY);
        let body = tokio::time::timeout(BODY_WAIT, body).await;
        let body = body.map_err(|_| {
            let why = "the request did not arrive in time";
            (StatusCode::REQUEST_TIMEOUT, "RequestTimeout", why)
        })?;
        let asked = Asked::read(&body.map_err(|_| invalid("the request is too long"))?)?;
        if !peer.may_be(asked.tenant, now_ms) {
            return Err(denied("the certificate is of another tenant"));
        }
        // Before a place is taken: whoever waits here with a token of nobody's would keep
        // others out for that time.
        let heard = keys.hear().await.map_err(|_| BUSY)?;
        // An address first, so that it holds no more of a tenant's places than it has.
        let _of_address = self.addresses.take(source).await.ok_or(BUSY)?;
        let _of_tenant = self.tenants.take(asked.tenant).await.ok_or(BUSY)?;
        let given = keys
            .give(heard, asked.tenant, &asked.token, asked.seconds)
            .await;
        let key = given.map_err(|why| match why {
            NotGiven::Refused => (
                StatusCode::BAD_REQUEST,
                "InvalidIdentityToken",
                "the token does not hold for this tenant",
            ),
            NotGiven::TooLong => (
                StatusCode::BAD_REQUEST,
                "PackedPolicyTooLarge",
                "the token names too many groups; the tenant's admin can set which of them count",
            ),
            NotGiven::Unavailable => BUSY,
        })?;
        Ok((asked, key))
    }
}

const NAMESPACE: &str = "https://sts.amazonaws.com/doc/2011-06-15/";

fn given(asked: &Asked, key: &GivenKey) -> Response {
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <AssumeRoleWithWebIdentityResponse xmlns=\"{NAMESPACE}\">\
         <AssumeRoleWithWebIdentityResult>\
         <SubjectFromWebIdentityToken>{}</SubjectFromWebIdentityToken>\
         <AssumedRoleUser><Arn>{}</Arn><AssumedRoleId>{}</AssumedRoleId></AssumedRoleUser>\
         <Credentials><AccessKeyId>{}</AccessKeyId><SecretAccessKey>{}</SecretAccessKey>\
         <SessionToken>{}</SessionToken><Expiration>{}</Expiration></Credentials>\
         <Provider>{}</Provider>\
         </AssumeRoleWithWebIdentityResult>\
         <ResponseMetadata><RequestId>{}</RequestId></ResponseMetadata>\
         </AssumeRoleWithWebIdentityResponse>",
        xml_text(&key.who.subject),
        asked.role,
        key.id,
        key.id,
        *key.secret,
        key.session,
        iso_time(key.expires.saturating_mul(1000)),
        xml_text(&key.who.issuer),
        uuid::Uuid::new_v4(),
    );
    answered(StatusCode::OK, xml)
}

fn refused((status, code, why): Wrong) -> Response {
    let whose = if status.is_server_error() {
        "Receiver"
    } else {
        "Sender"
    };
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <ErrorResponse xmlns=\"{NAMESPACE}\">\
         <Error><Type>{whose}</Type><Code>{code}</Code><Message>{}</Message></Error>\
         <RequestId>{}</RequestId></ErrorResponse>",
        xml_text(why),
        uuid::Uuid::new_v4(),
    );
    let mut answer = answered(status, xml);
    if status == StatusCode::SERVICE_UNAVAILABLE {
        let soon = HeaderValue::from_static("5");
        answer.headers_mut().insert(header::RETRY_AFTER, soon);
    }
    answer
}

fn answered(status: StatusCode, xml: String) -> Response {
    let head = [
        (header::CONTENT_TYPE, "text/xml"),
        // Nobody on the way keeps a secret.
        (header::CACHE_CONTROL, "no-store"),
    ];
    (status, head, Body::from(xml)).into_response()
}

#[cfg(test)]
mod tests;
