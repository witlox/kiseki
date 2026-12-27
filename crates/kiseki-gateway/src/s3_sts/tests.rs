use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use axum::http::Request;
use axum::Router;
use http_body_util::BodyExt as _;
use kiseki_common::rights::Identity;
use kiseki_composition::composition::CompositionStore;
use tokio::sync::Notify;
use tower::ServiceExt as _;
use zeroize::Zeroizing;

use super::*;
use crate::s3::S3Gateway;
use crate::s3_identity::{FoundKey, Heard, NoKey, S3Access};

const A: OrgId = OrgId(uuid::Uuid::from_u128(0xA));
const B: OrgId = OrgId(uuid::Uuid::from_u128(0xB));
const ROLE_A: &str = "arn:kiseki:iam::00000000-0000-0000-0000-00000000000a:role/identity";
const FROM: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));

/// Knows the tokens `alice`, `slow`, `many` and `later`, of tenant A.
#[derive(Default)]
struct Keys {
    asked: Mutex<Vec<(OrgId, String, Option<u64>)>>,
    at_once: AtomicUsize,
    go_on: Notify,
    /// How many are to wait for the settings for ever.
    deaf: AtomicUsize,
}

#[async_trait::async_trait]
impl AccessKeys for Keys {
    async fn find(&self, _: &str, _: Option<&str>) -> Result<FoundKey, NoKey> {
        Err(NoKey::Unknown)
    }

    async fn hear(&self) -> Result<Heard, NotGiven> {
        let left = self.deaf.load(SeqCst);
        if left > 0 {
            self.deaf.store(left - 1, SeqCst);
            std::future::pending::<()>().await;
        }
        Ok(Heard::the_latest())
    }

    async fn give(
        &self,
        _: Heard,
        tenant: OrgId,
        token: &str,
        seconds: Option<u64>,
    ) -> Result<GivenKey, NotGiven> {
        let asked = (tenant, token.to_owned(), seconds);
        self.asked.lock().unwrap().push(asked);
        match token {
            "slow" => {
                self.at_once.fetch_add(1, SeqCst);
                self.go_on.notified().await;
            }
            "alice" => {}
            "many" => return Err(NotGiven::TooLong),
            "later" => return Err(NotGiven::Unavailable),
            _ => return Err(NotGiven::Refused),
        }
        Ok(GivenKey {
            id: "KT1".into(),
            secret: Zeroizing::new("the/secret+".into()),
            session: "the-session".into(),
            expires: 1_700_000_000,
            who: Identity {
                issuer: "https://idp.example".into(),
                subject: "a<l>ice".into(),
                groups: Vec::new(),
            },
        })
    }
}

fn router(access: S3Access) -> Router {
    let gateway = crate::mem_gateway::InMemoryGateway::new(
        CompositionStore::new(),
        kiseki_chunk::arc_async(kiseki_chunk::store::ChunkStore::new()),
        kiseki_crypto::keys::SystemMasterKey::new([7; 32], kiseki_common::tenancy::KeyEpoch(1)),
    );
    let gateway = S3Gateway::new(gateway);
    crate::s3_server::s3_router_with_peers(gateway, access, None, None, HashMap::new(), None)
}

fn there() -> (Arc<Keys>, Router) {
    let keys = Arc::<Keys>::default();
    let access = S3Access::Judged(Arc::clone(&keys) as _);
    (keys, router(access))
}

/// A request over TLS from `from`, whose certificate is of `certified`.
fn request(from: IpAddr, certified: Option<OrgId>, body: impl Into<Body>) -> Request<Body> {
    let mut request = Request::post("/").body(body.into()).unwrap();
    let peer = PeerTenant(certified.map(|tenant| (tenant, u64::MAX)));
    request.extensions_mut().insert(peer);
    request.extensions_mut().insert(Source::of(from));
    request
}

fn form(token: &str, more: &str) -> String {
    let role = ROLE_A.replace(':', "%3A").replace('/', "%2F");
    format!(
        "Action=AssumeRoleWithWebIdentity&Version=2011-06-15&RoleSessionName=job+1\
         &RoleArn={role}&WebIdentityToken={token}{more}"
    )
}

async fn sent(app: &Router, request: Request<Body>) -> (StatusCode, String) {
    let answer = app.clone().oneshot(request).await.unwrap();
    let status = answer.status();
    let body = answer.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

/// The status and the code of an error.
async fn told(app: &Router, request: Request<Body>) -> (u16, String) {
    let (status, body) = sent(app, request).await;
    let code = body.split_once("<Code>").map_or("", |(_, rest)| rest);
    let code = code.split_once("</Code>").map_or("", |(code, _)| code);
    (status.as_u16(), code.to_owned())
}

#[tokio::test]
async fn a_token_is_exchanged_for_a_key() {
    let (keys, app) = there();
    for (certified, more, seconds) in [
        (None, "", None),
        (Some(A), "&DurationSeconds=900", Some(900)),
        (None, "&DurationSeconds=43200", Some(43200)),
    ] {
        let (status, body) = sent(&app, request(FROM, certified, form("alice", more))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for part in [
            "<AccessKeyId>KT1</AccessKeyId>",
            "<SecretAccessKey>the/secret+</SecretAccessKey>",
            "<SessionToken>the-session</SessionToken>",
            "<Expiration>2023-11-14T22:13:20.000Z</Expiration>",
            "<SubjectFromWebIdentityToken>a&lt;l&gt;ice</SubjectFromWebIdentityToken>",
        ] {
            assert!(body.contains(part), "{part}: {body}");
        }
        let asked = keys.asked.lock().unwrap().pop();
        assert_eq!(asked, Some((A, "alice".into(), seconds)));
    }
    let answer = app.oneshot(request(FROM, None, form("alice", "")));
    assert_eq!(answer.await.unwrap().headers()["cache-control"], "no-store");
}

#[tokio::test]
async fn who_shows_no_good_token_is_told_so() {
    let (_, app) = there();
    for (token, status, code) in [
        ("mallory", 400, "InvalidIdentityToken"),
        ("many", 400, "PackedPolicyTooLarge"),
        ("later", 503, "ServiceUnavailable"),
    ] {
        let answer = told(&app, request(FROM, None, form(token, ""))).await;
        assert_eq!(answer, (status, code.to_owned()), "{token}");
    }
    let answer = app.oneshot(request(FROM, None, form("later", "")));
    assert!(answer.await.unwrap().headers().contains_key("retry-after"));
}

/// What is not understood is refused, not left out: a policy above all.
#[tokio::test]
async fn what_is_not_understood_is_refused() {
    let (keys, app) = there();
    let good = form("alice", "");
    let of = |text: &str| good.replace("00000000000a", text);
    for (body, status, code) in [
        (form("alice", "&Policy=%7B%7D"), 501, "NotImplemented"),
        (
            form("alice", "&PolicyArns.member.1.arn=x"),
            501,
            "NotImplemented",
        ),
        (form("alice", "&ProviderId=x"), 501, "NotImplemented"),
        (
            form("alice", "&DurationSeconds=899"),
            400,
            "ValidationError",
        ),
        (
            form("alice", "&DurationSeconds=43201"),
            400,
            "ValidationError",
        ),
        (form("alice", "&DurationSeconds=x"), 400, "ValidationError"),
        (
            form("alice", "&WebIdentityToken=bob"),
            400,
            "ValidationError",
        ),
        (
            good.replace("WebIdentityToken", "Token"),
            400,
            "ValidationError",
        ),
        (
            good.replace("2011-06-15", "2012-06-15"),
            400,
            "ValidationError",
        ),
        (
            good.replace("AssumeRoleWith", "Assume"),
            400,
            "InvalidAction",
        ),
        (of("00000000000A"), 400, "ValidationError"),
        (of("a"), 400, "ValidationError"),
        (good.replace("identity", "admin"), 400, "ValidationError"),
        (good.replace("kiseki", "aws"), 400, "ValidationError"),
        (String::new(), 400, "InvalidAction"),
        (form(&"x".repeat(MAX_BODY), ""), 400, "ValidationError"),
    ] {
        let what = body.clone();
        let answer = told(&app, request(FROM, None, body)).await;
        assert_eq!(answer, (status, code.to_owned()), "{what:.300}");
    }
    let mut in_url = request(FROM, None, good.clone());
    *in_url.uri_mut() = format!("/?{good}").parse().unwrap();
    assert_eq!(told(&app, in_url).await.0, 400);
    assert_eq!(keys.asked.lock().unwrap().len(), 0);
}

/// Only over TLS, and not for another tenant than the certificate's.
#[tokio::test]
async fn a_token_goes_over_tls_and_to_its_own_tenant() {
    let (keys, app) = there();
    let denied = (403, "AccessDenied".to_owned());
    let plain = Request::post("/").body(form("alice", "").into()).unwrap();
    assert_eq!(told(&app, plain).await, denied);
    let everybody = router(S3Access::Everybody(A));
    let answer = told(&everybody, request(FROM, None, form("alice", "")));
    assert_eq!(answer.await, denied);
    let answer = told(&app, request(FROM, Some(B), form("alice", "")));
    assert_eq!(answer.await, denied);
    assert_eq!(keys.asked.lock().unwrap().len(), 0);
}

/// Nobody waits for ever for a body that does not come, and until it is there it takes no
/// place.
#[tokio::test(start_paused = true)]
async fn a_body_has_so_long_to_arrive() {
    let (keys, app) = there();
    let never = || {
        let stream = futures::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
        Body::from_stream(stream)
    };
    let began = tokio::time::Instant::now();
    let mut slow = tokio::task::JoinSet::new();
    for _ in 0..=OF_A_TENANT {
        let (app, request) = (app.clone(), request(FROM, None, never()));
        slow.spawn(async move { told(&app, request).await });
    }
    tokio::task::yield_now().await;
    let (status, _) = sent(&app, request(FROM, None, form("alice", ""))).await;
    assert_eq!(status, StatusCode::OK);
    while let Some(answer) = slow.join_next().await {
        assert_eq!(answer.unwrap(), (408, "RequestTimeout".to_owned()));
    }
    // The clock stands still but for what is waited for.
    assert!(began.elapsed() < std::time::Duration::from_secs(6));
    assert_eq!(keys.asked.lock().unwrap().len(), 1);
}

/// Whoever waits for the settings of the tenants keeps nobody out meanwhile.
#[tokio::test(start_paused = true)]
async fn who_waits_for_the_settings_has_no_place() {
    let (keys, app) = there();
    keys.deaf.store(OF_A_TENANT, SeqCst);
    let mut waiting = tokio::task::JoinSet::new();
    for n in 0..OF_A_TENANT {
        let from = IpAddr::from([10, 1, u8::try_from(n / 200).unwrap(), 1]);
        let (app, request) = (app.clone(), request(from, None, form("bob", "")));
        waiting.spawn(async move { told(&app, request).await });
    }
    let all_wait = async {
        while keys.deaf.load(SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let all_wait = tokio::time::timeout(Duration::from_secs(60), all_wait).await;
    assert!(all_wait.is_ok(), "somebody waits for a place");
    let (status, _) = sent(&app, request(FROM, None, form("alice", ""))).await;
    assert_eq!(status, StatusCode::OK);
}

/// An address holds its own places and nobody else's; who finds none waits, and is then told
/// to try again.
#[tokio::test(start_paused = true)]
async fn one_address_does_not_keep_the_others_out() {
    let (keys, app) = there();
    let mut slow = tokio::task::JoinSet::new();
    let ask = |from: IpAddr| {
        let (app, request) = (app.clone(), request(from, None, form("slow", "")));
        async move { told(&app, request).await.0 }
    };
    for _ in 0..=OF_AN_ADDRESS {
        slow.spawn(ask(FROM));
    }
    let refused = slow.join_next().await.unwrap().unwrap();
    assert_eq!((refused, keys.at_once.load(SeqCst)), (503, OF_AN_ADDRESS));
    let other = [10, 0, 0, 2].into();
    let (status, _) = sent(&app, request(other, None, form("alice", ""))).await;
    assert_eq!(status, StatusCode::OK);
    // One that is done makes room for one that waits.
    slow.spawn(ask(FROM));
    tokio::task::yield_now().await;
    keys.go_on.notify_one();
    assert_eq!(slow.join_next().await.unwrap().unwrap(), 200);
    while keys.at_once.load(SeqCst) <= OF_AN_ADDRESS {
        tokio::task::yield_now().await;
    }
}

/// The same for a tenant, whatever the addresses are.
#[tokio::test(start_paused = true)]
async fn a_tenant_has_so_many_places() {
    let (keys, app) = there();
    let mut slow = tokio::task::JoinSet::new();
    let from = |n: usize| IpAddr::from([10, 0, 1, u8::try_from(n % 200).unwrap()]);
    for n in 0..=OF_A_TENANT {
        let (app, request) = (app.clone(), request(from(n), None, form("slow", "")));
        slow.spawn(async move { told(&app, request).await.0 });
    }
    assert_eq!(slow.join_next().await.unwrap().unwrap(), 503);
    assert_eq!(keys.at_once.load(SeqCst), OF_A_TENANT);
}

#[tokio::test]
async fn places_that_nobody_holds_are_forgotten() {
    let places = Places::new(1);
    let held = places.take(0).await.unwrap();
    for n in 1..5000 {
        assert!(places.take(n).await.is_some());
        assert!(places.of.lock().unwrap().len() <= MAX_IDLE);
    }
    let kept = Arc::clone(&places.of.lock().unwrap()[&0]);
    assert_eq!(kept.available_permits(), 0);
    drop(held);
}

#[test]
fn a_network_is_one_address() {
    let of = |text: &str| Source::of(text.parse().unwrap());
    assert_eq!(of("2001:db8::1"), of("2001:db8::ffff:0:1"));
    assert_ne!(of("2001:db8::1"), of("2001:db8:0:1::1"));
    assert_ne!(of("10.0.0.1"), of("10.0.0.2"));
    assert_eq!(of("::ffff:10.0.0.1"), of("10.0.0.1"));
    assert_ne!(of("::ffff:10.0.0.1"), of("::ffff:10.0.0.2"));
}
