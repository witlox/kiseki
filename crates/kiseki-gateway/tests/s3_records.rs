//! @lemma I-NG7. What a client asks over S3 leaves one record for each request, which says
//! what it was about and how it ended, and never a name.
#![cfg(feature = "s3")]
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

#[path = "common/edge.rs"]
mod edge;
#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/limit.rs"]
mod limit;
#[path = "common/lists.rs"]
mod lists;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use edge::Records;
use http_body_util::BodyExt as _;
use kiseki_audit::operations::{Operation, Outcome, Record, Surface};
use kiseki_common::ids::{CompositionId, NamespaceId};
use kiseki_common::rights::{Right, Source, Who};
use kiseki_composition::namespace::{Namespace, NamespaceSizeBandPools};
use kiseki_gateway::s3::S3Gateway;
use kiseki_gateway::s3_auth::AccessKeyStore;
use kiseki_gateway::s3_identity::{PeerTenant, S3Access};
use kiseki_gateway::s3_server::s3_router_with_peers;
use limit::Limit;
use lists::{entry, Cluster, Kept, ALL_OF_IT, SHARD, TENANT};
use tower::ServiceExt as _;

struct There {
    rights: Arc<Kept>,
    records: Records,
    s3: Router,
    /// The bytes that the tenant may have. 0: no limit.
    limit: Arc<Limit>,
}

/// The id of a bucket called "trials".
fn trials() -> NamespaceId {
    NamespaceId(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"trials"))
}

fn there(access: S3Access) -> There {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![lists::anybody_does_everything()]);
    let gw = Arc::new(cluster.live(&rights));
    gw.compositions_handle().add_namespace(Namespace {
        id: trials(),
        tenant_id: TENANT,
        shard_id: SHARD,
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let limit = Arc::new(Limit::on(trials()));
    gw.set_control_read_index(Arc::clone(&limit) as _);
    let records = Records::new();
    let gateway = S3Gateway::new(gw);
    let edge = Some(records.edge(Surface::S3));
    let peers = std::collections::HashMap::new();
    let s3 = s3_router_with_peers(gateway, access, edge, None, None, peers, None);
    There {
        rights,
        records,
        s3,
        limit,
    }
}

impl There {
    /// The status, the `ETag` or else the id of an upload, and the records.
    async fn send(&self, mut request: Request<Body>) -> (StatusCode, String, Vec<Record>) {
        let peer = PeerTenant(Some((TENANT, u64::MAX)));
        request.extensions_mut().insert(peer);
        let answer = self.s3.clone().oneshot(request).await.unwrap();
        let status = answer.status();
        let etag = answer.headers().get("etag").cloned();
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&body).into_owned();
        let upload = body.split("UploadId>").nth(1).map(|b| b.replace("</", ""));
        let said = etag.map(|e| e.to_str().unwrap().replace('"', ""));
        let said = said.or(upload).unwrap_or_default();
        (status, said, self.records.take())
    }

    async fn ask(&self, method: &str, uri: &str, body: &str) -> (StatusCode, String, Vec<Record>) {
        let request = Request::builder().method(method).uri(uri);
        self.send(request.body(Body::from(body.to_owned())).unwrap())
            .await
    }

    /// The one record that it leaves.
    async fn one(&self, method: &str, uri: &str, body: &str) -> (StatusCode, String, Record) {
        let (status, said, mut records) = self.ask(method, uri, body).await;
        assert_eq!(records.len(), 1, "{method} {uri}: {status} {records:?}");
        (status, said, records.remove(0))
    }
}

fn open() -> There {
    there(S3Access::Everybody(TENANT))
}

fn object(id: &str) -> CompositionId {
    CompositionId(id.parse().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn each_request_says_what_it_was_about_and_how_it_ended() {
    let there = open();
    there.records.reads(true);
    let (status, etag, put) = there.one("PUT", "/trials/a/secret-name", "12345").await;
    assert_eq!(status, StatusCode::OK);
    let is = |r: &Record| (r.operation, r.outcome, r.object, r.bytes);
    assert_eq!(
        is(&put),
        (Operation::Write, Outcome::Done, Some(object(&etag)), 5)
    );
    assert_eq!((put.tenant, put.namespace), (TENANT, Some(trials())));
    assert_eq!(&*put.who.principal, format!("tenant:{}", TENANT.0));
    assert!(!format!("{put:?}").contains("secret"));

    let (status, _, made) = there.one("PUT", "/made", "").await;
    let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"made");
    assert_eq!(
        (status, made.operation, made.namespace),
        (StatusCode::OK, Operation::Create, Some(NamespaceId(id)))
    );

    let (_, _, get) = there.one("GET", "/trials/a/secret-name", "").await;
    assert_eq!(
        is(&get),
        (Operation::Read, Outcome::Done, Some(object(&etag)), 5)
    );
    let (_, _, head) = there.one("HEAD", "/trials/a/secret-name", "").await;
    assert_eq!(
        is(&head),
        (Operation::Look, Outcome::Done, Some(object(&etag)), 0)
    );
    for (method, uri, operation, outcome) in [
        ("GET", "/trials?prefix=a/", Operation::List, Outcome::Done),
        ("GET", "/trials?location", Operation::Look, Outcome::Done),
        ("GET", "/trials/none", Operation::Read, Outcome::NotThere),
        (
            "DELETE",
            "/trials/none",
            Operation::Delete,
            Outcome::NotThere,
        ),
        (
            "PUT",
            "/trials/k?tagging",
            Operation::Write,
            Outcome::Invalid,
        ),
        ("DELETE", "/trials", Operation::Delete, Outcome::Invalid),
    ] {
        let (_, _, record) = there.one(method, uri, "").await;
        assert_eq!(is(&record), (operation, outcome, None, 0), "{method} {uri}");
    }
    // Of a bucket that is not there, or another tenant's, there is nothing to say.
    let (_, _, nowhere) = there.one("GET", "/other/k", "").await;
    assert_eq!(
        (nowhere.outcome, nowhere.namespace),
        (Outcome::NotThere, None)
    );

    let (_, _, gone) = there.one("DELETE", "/trials/a/secret-name", "").await;
    assert_eq!(
        is(&gone),
        (Operation::Delete, Outcome::Done, Some(object(&etag)), 0)
    );
}

/// What the records have no word for does not reach a handler.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_would_leave_no_record_is_not_carried_out() {
    let there = open();
    for (method, uri) in [
        ("PUT", "//k"),
        ("PUT", "//"),
        ("DELETE", "//k"),
        ("GET", "//k"),
        ("POST", "/trials?delete"),
        ("POST", "/trials/k"),
        ("PATCH", "/trials/k"),
    ] {
        let (status, _, records) = there.ask(method, uri, "content").await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{method} {uri}");
        assert_eq!(records, [], "{method} {uri}");
    }
}

/// Only what was asked for went out.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_of_an_object_counts_as_that() {
    let there = open();
    there.records.reads(true);
    there.one("PUT", "/trials/k", "12345").await;
    let request = Request::get("/trials/k").header("range", "bytes=1-3");
    let (status, _, records) = there.send(request.body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(records[0].bytes, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_in_parts_leaves_a_record_for_each_request() {
    let there = open();
    let (_, upload, start) = there.one("POST", "/trials/big?uploads", "").await;
    assert_eq!(start.operation, Operation::StartUpload);
    let part = format!("/trials/big?uploadId={upload}&partNumber=1");
    let (status, etag, sent) = there.one("PUT", &part, "part").await;
    assert_eq!((status, sent.bytes), (StatusCode::OK, 4));
    assert_eq!(sent.operation, Operation::UploadPart);
    let list = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{etag}</ETag></Part>\
         </CompleteMultipartUpload>"
    );
    let whole = format!("/trials/big?uploadId={upload}");
    let (status, etag, done) = there.one("POST", &whole, &list).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(done.operation, Operation::CompleteUpload);
    assert_eq!(
        (done.outcome, done.object),
        (Outcome::Done, Some(object(&etag)))
    );
    let (_, upload, _) = there.one("POST", "/trials/big?uploads", "").await;
    let other = format!("/trials/big?uploadId={upload}");
    let (_, _, given_up) = there.one("DELETE", &other, "").await;
    assert_eq!(given_up.operation, Operation::AbortUpload);
    for record in [start, sent, given_up] {
        assert_eq!(record.namespace, Some(trials()), "{:?}", record.operation);
    }
}

/// Reads are switched off. Whoever may not know that a thing is there is told that it is not,
/// and the tenant's records say how it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_is_recorded_also_if_the_client_is_told_something_else() {
    let there = open();
    there.one("PUT", "/trials/k", "12345").await;
    assert_eq!(there.ask("GET", "/trials/k", "").await.2, []);
    assert_eq!(there.ask("GET", "/trials/none", "").await.2, []);
    // Who may list may know that it is there.
    for (name, rights, status) in [
        ("/trials/shown", vec![Right::List], StatusCode::FORBIDDEN),
        ("/trials/hidden", vec![], StatusCode::NOT_FOUND),
    ] {
        let rights = [vec![Right::Pass, Right::Add], rights].concat();
        let list = rights
            .iter()
            .map(|right| entry(Who::Anyone, *right, ALL_OF_IT));
        there.rights.set(Some((list.collect(), Source::Stored)));
        let (made, etag, _) = there.one("PUT", name, "12345").await;
        assert_eq!(made, StatusCode::OK);
        for (method, told) in [("GET", status), ("DELETE", status)] {
            let (told_now, _, record) = there.one(method, name, "").await;
            // To remove what is not there succeeds.
            if method == "GET" || status == StatusCode::FORBIDDEN {
                assert_eq!(told_now, told, "{method} {name}");
            }
            assert_eq!(record.outcome, Outcome::NotPermitted, "{method} {name}");
            assert_eq!(record.object, Some(object(&etag)), "{method} {name}");
        }
    }
    // Nothing is there: that is no refusal.
    assert_eq!(there.ask("GET", "/trials/none", "").await.2, []);
}

/// It has no record, so it has no effect, whatever the rights are.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_must_be_recorded_first_and_cannot_be_is_not_carried_out() {
    let there = open();
    there.one("PUT", "/trials/k", "old").await;
    there.records.first(true);
    let asked = there.ask("PUT", "/trials/k", "new");
    let ((status, _, records), ()) = tokio::join!(asked, there.records.nobody_records());
    // The log may have heard of it after all: this says that nothing came of it.
    let outcomes: Vec<_> = records.iter().map(|r| r.outcome).collect();
    assert_eq!(
        (status, outcomes),
        (StatusCode::SERVICE_UNAVAILABLE, vec![Outcome::Unavailable])
    );
    there.records.first(false);
    let request = Request::get("/trials/k").body(Body::empty()).unwrap();
    let answer = there.s3.clone().oneshot(request).await.unwrap();
    let body = answer.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"old");
}

/// The certificate says whose request it is, and the signature is nobody's.
#[tokio::test(flavor = "multi_thread")]
async fn a_signature_that_does_not_hold_is_recorded_for_the_certificates_tenant() {
    let there = there(S3Access::Judged(Arc::new(AccessKeyStore::new())));
    let request = Request::get("/trials/k").header("authorization", "AWS4-HMAC-SHA256 no");
    let (status, _, records) = there.send(request.body(Body::empty()).unwrap()).await;
    assert!(status.is_client_error(), "{status}");
    let [record] = records.as_slice() else {
        panic!("{records:?}");
    };
    assert_eq!(
        (record.tenant, record.outcome),
        (TENANT, Outcome::NotPermitted)
    );
    assert_eq!(record.operation, Operation::Read);
}

/// `I-T2`: they have shown nothing of the tenant's, so what they send takes nothing from it.
#[tokio::test(flavor = "multi_thread")]
async fn signatures_that_do_not_hold_take_nothing_from_the_tenants_rate() {
    let there = there(S3Access::Judged(Arc::new(AccessKeyStore::new())));
    there.records.few(1, 1);
    for _ in 0..20 {
        let request = Request::get("/trials/k").header("authorization", "AWS4-HMAC-SHA256 no");
        let (status, _, _) = there.send(request.body(Body::empty()).unwrap()).await;
        assert!(status.is_client_error(), "{status}");
    }
    let (status, _, _) = there.ask("GET", "/trials/k", "").await;
    assert_ne!(status, StatusCode::SERVICE_UNAVAILABLE);
    // That one counted.
    let (status, _, _) = there.ask("GET", "/trials/k", "").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

/// `I-T2`. Who may not write at all is told that, also when there is no room, and it is on record.
#[tokio::test(flavor = "multi_thread")]
async fn what_the_quota_refuses_is_counted_and_what_the_rights_refuse_is_not() {
    let there = open();
    let (_, upload, _) = there.one("POST", "/trials/big?uploads", "").await;
    let part = format!("/trials/big?uploadId={upload}&partNumber=1");
    there.limit.set(4);
    let writes = ("/trials/k", Operation::Write);
    for (uri, operation) in [writes, (&part, Operation::UploadPart)] {
        let (status, _, over) = there.one("PUT", uri, "12345").await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        let told = (over.operation, over.outcome, over.bytes);
        assert_eq!(told, (operation, Outcome::OverQuota, 1), "one of them");
    }
    there.rights.set(Some((vec![], Source::Stored)));
    let (status, _, denied) = there.one("PUT", "/trials/k", "12345").await;
    assert_eq!(
        (status, denied.outcome),
        (StatusCode::FORBIDDEN, Outcome::NotPermitted)
    );
}

/// `I-T2`: what is too much for this second is not carried out, and the client is told as S3
/// itself says it.
#[tokio::test(flavor = "multi_thread")]
async fn too_many_in_a_second_are_told_to_slow_down() {
    let there = open();
    there.records.few(1, 0);
    let (status, _, put) = there.one("PUT", "/trials/a", "1").await;
    assert_eq!((status, put.outcome), (StatusCode::OK, Outcome::Done));
    let put = Request::builder().method("PUT").uri("/trials/b");
    let mut put = put.body(Body::from("2")).unwrap();
    let peer = PeerTenant(Some((TENANT, u64::MAX)));
    put.extensions_mut().insert(peer);
    let answer = there.s3.clone().oneshot(put).await.unwrap();
    assert_eq!(answer.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.headers()["retry-after"], "1");
    let body = answer.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body).into_owned();
    assert!(body.contains("<Code>SlowDown</Code>"), "{body}");
    let records = there.records.take();
    let is = |r: &Record| (r.operation, r.outcome, r.bytes);
    let is: Vec<_> = records.iter().map(is).collect();
    assert_eq!(is, [(Operation::Write, Outcome::OverQuota, 1)]);
    // The other kind has no limit, and says that nothing was stored.
    let (status, _, _) = there.ask("HEAD", "/trials/b", "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
