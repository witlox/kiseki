//! @lemma I-Acc4. A bucket's policy over S3: whoever may change the bucket's rights reads
//! and sets it, and nobody else (ADR-059 D9). I-Acc3: what is stored is judged when it is there.
#![cfg(feature = "s3")]
#![allow(clippy::unwrap_used)]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt as _;
use kiseki_common::ids::NamespaceId;
use kiseki_common::rights::{Entry, Requester, Right, Source, Who};
use kiseki_composition::namespace::{Namespace, NamespaceSizeBandPools};
use kiseki_control::policy_text;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::rights::{AskedPolicy, ChangesPolicies};
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::ops::GatewayOps as _;
use kiseki_gateway::s3::S3Gateway;
use kiseki_gateway::s3_server::s3_router;
use lists::{entry, person, who, Cluster, Kept, ALL_OF_IT, SHARD, TENANT};
use tower::ServiceExt as _;

/// By whom, for which namespace, what they call it, and the policy.
type Asked = (Requester, NamespaceId, String, Option<String>);

/// What was asked of the control plane's leader, and what it answers.
#[derive(Default)]
struct Leader {
    asked: Mutex<Vec<Asked>>,
    says: Mutex<Option<GatewayError>>,
}

#[async_trait::async_trait]
impl ChangesPolicies for Leader {
    async fn change(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        policy: AskedPolicy<'_>,
    ) -> Result<(), GatewayError> {
        let text = policy.text.map(str::to_owned);
        let asked = (who.clone(), namespace, policy.bucket.to_owned(), text);
        self.asked.lock().unwrap().push(asked);
        self.says.lock().unwrap().take().map_or(Ok(()), Err)
    }
}

/// A bucket called "trials", on a node whose client shows no identity.
struct There {
    gw: Arc<InMemoryGateway>,
    rights: Arc<Kept>,
    leader: Arc<Leader>,
    s3: Router,
    id: NamespaceId,
}

fn changes(whom: Who) -> Vec<Entry> {
    vec![entry(whom, Right::ChangeRights, ALL_OF_IT)]
}

fn there(list: Vec<Entry>) -> There {
    let cluster = Cluster::new();
    let rights = Kept::stored(list);
    rights.keeps.store(true, Ordering::Relaxed);
    let gw = Arc::new(cluster.live(&rights));
    let id = NamespaceId(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"trials"));
    gw.compositions_handle().add_namespace(Namespace {
        id,
        tenant_id: TENANT,
        shard_id: SHARD,
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let leader = Arc::new(Leader::default());
    gw.set_changes_policies(Arc::clone(&leader) as _);
    let s3 = s3_router(S3Gateway::new(Arc::clone(&gw)), TENANT);
    There {
        gw,
        rights,
        leader,
        s3,
        id,
    }
}

impl There {
    /// The status, the note, the body.
    async fn send(&self, method: &str, uri: &str, body: &str) -> (StatusCode, String, String) {
        self.send_as(method, uri, body, "false").await
    }

    /// `confirmed` is whether it is meant to keep its author out.
    async fn send_as(
        &self,
        method: &str,
        uri: &str,
        body: &str,
        confirmed: &str,
    ) -> (StatusCode, String, String) {
        let request = Request::builder().method(method).uri(uri);
        let request = request.header("x-amz-confirm-remove-self-bucket-access", confirmed);
        let request = request.body(Body::from(body.to_owned())).unwrap();
        let answer = self.s3.clone().oneshot(request).await.unwrap();
        let note = answer.headers().get("x-kiseki-note");
        let note = note.map_or("", |note| note.to_str().unwrap()).to_owned();
        let status = answer.status();
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        (status, note, String::from_utf8(body.to_vec()).unwrap())
    }

    /// The status, and the error's code.
    async fn told(&self, method: &str, body: &str) -> (u16, String) {
        let (status, _, body) = self.send(method, "/trials?policy", body).await;
        let code = body.split_once("<Code>").map(|(_, rest)| rest);
        let code = code.and_then(|rest| rest.split_once("</Code>"));
        (status.as_u16(), code.map_or("", |(code, _)| code).into())
    }
}

/// Lets `principal` do everything in "trials".
fn policy(principal: &str) -> String {
    format!(
        r#"{{"Version":"2012-10-17","Statement":{{"Effect":"Allow","Principal":{principal},
        "Action":"*","Resource":["arn:aws:s3:::trials","arn:aws:s3:::trials/*"]}}}}"#
    )
}

#[tokio::test]
async fn whoever_may_change_the_rights_sets_reads_and_removes_the_policy() {
    let there = there(changes(Who::Anyone));
    let (status, _, body) = there.send("GET", "/trials?policy", "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("NoSuchBucketPolicy"), "{body}");

    let open = policy(r#""*""#);
    let set = there.send("PUT", "/trials?policy", &open).await;
    assert_eq!(set, (StatusCode::NO_CONTENT, String::new(), String::new()));
    // The leader reads what the client wrote, and is told by whom and for which bucket.
    let nobody = Requester::unidentified(TENANT);
    let asked = (nobody, there.id, "trials".to_owned(), Some(open.clone()));
    assert_eq!(*there.leader.asked.lock().unwrap(), [asked]);

    *there.rights.policy.lock().unwrap() = Some(policy_text::read(&open, "trials").unwrap());
    let (status, _, shown) = there.send("GET", "/trials?policy", "").await;
    assert_eq!(status, StatusCode::OK);
    let shown = policy_text::read(&shown, "trials");
    assert_eq!(shown, policy_text::read(&open, "trials"));

    // Whoever is shut out by it is named in the answer.
    // Themselves, here: so they have to say that they mean it.
    let every = policy(r#"{"Kiseki":"every"}"#);
    let (status, _, why) = there.send("PUT", "/trials?policy", &every).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(why.contains("change it again"), "{why}");
    assert_eq!(there.leader.asked.lock().unwrap().len(), 1);
    let (status, note, _) = there.send_as("PUT", "/trials?policy", &every, "true").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(note.contains("without an identity"), "{note}");

    assert_eq!(there.told("DELETE", "").await, (204, String::new()));
    let last = there.leader.asked.lock().unwrap().pop().unwrap();
    assert_eq!(last.3, None);
    // Nothing else was asked for: no bucket, and not that there be none.
    assert_eq!(there.leader.asked.lock().unwrap().len(), 2);
}

/// They may do anything else, and hear nothing of what it says.
#[tokio::test]
async fn nobody_else_sees_or_sets_the_policy() {
    let mut list = changes(who("alice"));
    list.push(Entry {
        rights: kiseki_common::rights::Rights::ALL.without(Right::ChangeRights),
        ..entry(Who::Anyone, Right::Read, ALL_OF_IT)
    });
    let there = there(list);
    let secret = policy(r#"{"Kiseki":["every","group/https://idp.example#layoffs"]}"#);
    *there.rights.policy.lock().unwrap() = Some(policy_text::read(&secret, "trials").unwrap());
    let (_, _, told) = there.send("GET", "/trials?policy", "").await;
    assert!(!told.contains("layoffs"), "{told}");
    let denied = (403, "AccessDenied".to_owned());
    for (method, body) in [("GET", ""), ("PUT", "{}"), ("DELETE", "")] {
        assert_eq!(there.told(method, body).await, denied, "{method}");
    }
    assert_eq!(*there.leader.asked.lock().unwrap(), []);
    let open = policy(r#""*""#);
    let asked = AskedPolicy {
        bucket: "trials",
        text: Some(&open),
        may_lock_out: false,
    };
    let set = |whom| {
        let gw = Arc::clone(&there.gw);
        async move { gw.change_namespace_policy(&whom, there.id, asked).await }
    };
    set(person("alice")).await.unwrap();
    let refused = set(person("bob")).await;
    assert!(matches!(refused, Err(GatewayError::AccessDenied)));
    let asked = there.leader.asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, person("alice"));
}

/// The admin has just let them, and this node has not heard of it.
#[tokio::test]
async fn an_old_copy_does_not_say_no() {
    let there = there(changes(Who::Anyone));
    *there.rights.before.lock().unwrap() = Some(Vec::new());
    let done = (204, String::new());
    assert_eq!(there.told("PUT", &policy(r#""*""#)).await, done);
    assert_eq!(there.told("DELETE", "").await, done);
}

/// The leader's refusal is the client's, and what is not certain is not "done".
#[tokio::test]
async fn what_the_leader_says_counts() {
    let there = there(changes(Who::Anyone));
    let open = policy(r#""*""#);
    for (says, told) in [
        (GatewayError::AccessDenied, (403, "AccessDenied")),
        (
            GatewayError::InvalidArgument("no".into()),
            (400, "MalformedPolicy"),
        ),
        (
            GatewayError::ServiceUnavailable("unsure".into()),
            (503, "ServiceUnavailable"),
        ),
    ] {
        *there.leader.says.lock().unwrap() = Some(says);
        let (status, code) = there.told("PUT", &open).await;
        assert_eq!((status, code.as_str()), told);
    }
}

#[tokio::test]
async fn what_is_no_policy_goes_no_further() {
    let there = there(changes(Who::Anyone));
    let open = policy(r#""*""#);
    let long = format!("{open}{}", " ".repeat(3 * policy_text::MAX_TEXT));
    let conditional = open.replacen("{\"Effect\"", "{\"Condition\":{},\"Effect\"", 1);
    assert_ne!(conditional, open);
    for text in ["", "{}", &long, &conditional, &open.replace("trials", "b")] {
        let malformed = (400, "MalformedPolicy".to_owned());
        assert_eq!(there.told("PUT", text).await, malformed);
    }
    // A policy narrows a list, and nobody set one.
    there
        .rights
        .set(Some((changes(Who::Anyone), Source::Development)));
    let (status, _, why) = there.send("PUT", "/trials?policy", &open).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(why.contains("sets its list first"), "{why}");
    // A server without a control plane would forget it.
    there.rights.keeps.store(false, Ordering::Relaxed);
    assert_eq!(there.told("PUT", &open).await.0, 501);
    assert_eq!(*there.leader.asked.lock().unwrap(), []);
}

/// @lemma I-Acc3. A client that sends an object slowly is judged when all of it is there, not
/// by what it might do when it began.
#[tokio::test]
async fn an_object_is_judged_when_all_of_it_is_there() {
    let everybody = |rights: &[Right]| {
        let rights = rights.iter();
        rights
            .map(|right| entry(Who::Anyone, *right, ALL_OF_IT))
            .collect::<Vec<_>>()
    };
    let may = everybody(&[Right::Pass, Right::List, Right::Read, Right::Add]);
    let there = there(may);
    for (name, stays, told) in [
        ("a", true, StatusCode::OK),
        ("b", false, StatusCode::FORBIDDEN),
    ] {
        let (send, pieces) = tokio::sync::mpsc::channel::<std::io::Result<&str>>(1);
        let body = futures::stream::unfold(pieces, async |mut pieces| {
            pieces.recv().await.map(|piece| (piece, pieces))
        });
        let path = format!("/trials/{name}");
        let request = Request::builder().method("PUT").uri(&path);
        let request = request.body(Body::from_stream(Box::pin(body))).unwrap();
        let answer = tokio::spawn(there.s3.clone().oneshot(request));
        send.send(Ok("half")).await.unwrap();
        // There is a place again when the server has taken it.
        let rest = send.reserve().await.unwrap();
        if !stays {
            let less = everybody(&[Right::Pass, Right::List, Right::Read]);
            there.rights.set(Some((less, Source::Stored)));
        }
        rest.send(Ok(" and half"));
        drop(send);
        assert_eq!(answer.await.unwrap().unwrap().status(), told, "{name}");
    }
    assert_eq!(there.send("GET", "/trials/a", "").await.2, "half and half");
    let absent = there.send("GET", "/trials/b", "").await.0;
    assert_eq!(absent, StatusCode::NOT_FOUND);
}
