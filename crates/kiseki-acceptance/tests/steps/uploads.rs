//! GH #716: an upload in parts is in the memory of the node that began it, and its client may go
//! on with it through any node.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use cucumber::{then, when};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::v1::upload_service_client::UploadServiceClient;
use kiseki_proto::v1::{self as pb, native as np};
use np::gateway_data_service_client::GatewayDataServiceClient;
use np::put_part_chunk::Kind;
use tonic::transport::Channel;
use tonic::{Code, Status};

use super::client_keys::{parts, NODES};
use super::helpers::{part_list, upload_id_in};
use super::multi_node::cluster;
use super::native_gateway::{ctrl, dial_node, ns_id, tenant_https};
use super::quotas::{answer, client, url};
use crate::KisekiWorld;

/// A node that was killed is back, or an election is over.
const PATIENCE: Duration = Duration::from_secs(60);

const SEEN: &str = "x-kiseki-perspective";

/// What the client knows of its upload.
#[derive(Debug, Default)]
pub struct Begun {
    id: String,
    /// By the number of the part.
    etags: BTreeMap<usize, String>,
}

struct Said {
    status: u16,
    etag: String,
    /// `x-kiseki-perspective`: who shows it finds what was written, at every node.
    seen: String,
    text: String,
}

/// The answer, asked again only if the node says that it cannot do it now.
async fn said(ask: impl Fn() -> reqwest::RequestBuilder) -> Said {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let said = at_once(ask()).await;
        if said.status != 503 || Instant::now() > deadline {
            return said;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn at_once(ask: reqwest::RequestBuilder) -> Said {
    let got = ask.send().await.expect("an answer");
    let status = got.status().as_u16();
    let header = |name: &str| {
        let value = got.headers().get(name).map(|value| value.to_str().unwrap());
        value.unwrap_or_default().to_owned()
    };
    let (etag, seen) = (header("etag"), header(SEEN));
    let text = got.text().await.unwrap_or_default();
    Said {
        status,
        etag,
        seen,
        text,
    }
}

fn assert_no_such_upload(said: &Said, what: &str) {
    assert_eq!(said.status, 404, "{what}: {}", said.text);
    assert!(said.text.contains("NoSuchUpload"), "{what}: {}", said.text);
}

/// Until every node has heard of the bucket and of its rights.
async fn every_node_knows_the_bucket(w: &KisekiWorld) {
    for node in NODES {
        let to = url(w, node, &format!("known-{node}"));
        let (status, text) = answer(|| client(w).put(&to).body("here")).await;
        assert_eq!(status, 200, "node-{node}: {text}");
    }
}

async fn begin(w: &KisekiWorld, node: u64, name: &str) -> String {
    let begun = said(|| client(w).post(format!("{}?uploads", url(w, node, name)))).await;
    assert_eq!(begun.status, 200, "begin at node-{node}: {}", begun.text);
    upload_id_in(&begun.text)
}

/// Part `number` of the upload of `name`, as it is at `node`.
fn part_at(w: &KisekiWorld, node: u64, name: &str, upload: &str, number: usize) -> String {
    let to = url(w, node, name);
    format!("{to}?partNumber={number}&uploadId={upload}")
}

fn upload_at(w: &KisekiWorld, node: u64, name: &str, upload: &str) -> String {
    format!("{}?uploadId={upload}", url(w, node, name))
}

#[when("a client begins an upload at node-1 and sends its parts through all nodes at once")]
async fn when_through_all(w: &mut KisekiWorld) {
    every_node_knows_the_bucket(w).await;
    let id = begin(w, 1, "whole").await;
    let (all, http) = (parts(), client(w));
    let at: &KisekiWorld = w;
    let send = |number: usize, content: &[u8]| {
        // Not node-1 for the first one: the parts go to the nodes 2, 3 and 1.
        let node = NODES[number % NODES.len()];
        let to = part_at(at, node, "whole", &id, number);
        let (http, content) = (http.clone(), content.to_vec());
        async move {
            let sent = said(|| http.put(&to).body(content.clone())).await;
            assert_eq!(sent.status, 200, "{number} at node-{node}: {}", sent.text);
            (number, sent.etag)
        }
    };
    // What was sent first for a number counts no more, whichever node took it.
    send(3, b"taken back").await;
    let sent = (1..)
        .zip(&all)
        .map(|(number, content)| send(number, content));
    let etags = futures::future::join_all(sent).await;
    let etags = etags.into_iter().collect();
    w.begun = Begun { id, etags };
}

#[then("another tenant that knows the upload's id finds no such upload at any node")]
async fn then_not_for_others(w: &mut KisekiWorld) {
    let other = tenant_https(cluster(w), OrgId(uuid::Uuid::new_v4())).expect("a client");
    let id = &w.begun.id;
    for node in NODES {
        let part = other.put(part_at(w, node, "whole", id, 1)).body("theirs");
        assert_no_such_upload(&at_once(part).await, &format!("a part at node-{node}"));
        let to = upload_at(w, node, "whole", id);
        let list = part_list(&w.begun.etags);
        let done = at_once(other.post(&to).body(list)).await;
        assert_no_such_upload(&done, &format!("the end at node-{node}"));
        let given_up = at_once(other.delete(&to)).await;
        assert_no_such_upload(&given_up, &format!("giving up at node-{node}"));
    }
    // What the nodes ask each other is not for a tenant, also not for the upload's own.
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let cert = certs.mint_kiseki_tenant_cert(&w.bounded.tenant.to_string());
    let there = dial_node(cluster(w), 1, &cert.cert_pem, &cert.key_pem).await;
    let look = pb::LookAtUploadRequest {
        upload: Some(pb::OpenUpload {
            upload_id: id.clone(),
            tenant_id: Some(pb::OrgId {
                value: w.bounded.tenant.to_string(),
            }),
            namespace_id: Some(ns_id(bucket(w))),
        }),
        part_number: 1,
    };
    let mut nodes_only = UploadServiceClient::new(there.expect("the data port"));
    let refused = nodes_only.look_at_upload(look).await;
    let refused = refused.expect_err("a tenant asks as if it were a node");
    assert_eq!(refused.code(), Code::PermissionDenied, "{refused}");
}

fn bucket(w: &KisekiWorld) -> NamespaceId {
    let name = w.bounded.bucket.as_bytes();
    NamespaceId(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, name))
}

#[then("node-3 completes the upload, and every node reads all of it")]
async fn then_completed(w: &mut KisekiWorld) {
    let (id, list) = (&w.begun.id, part_list(&w.begun.etags));
    // A list that does not fit changes nothing.
    let mut wrong = w.begun.etags.clone();
    wrong.insert(3, format!("\"{}\"", "0".repeat(64)));
    let to = upload_at(w, 3, "whole", id);
    let refused = said(|| client(w).post(&to).body(part_list(&wrong))).await;
    assert_eq!(refused.status, 400, "{}", refused.text);
    assert!(refused.text.contains("InvalidPart"), "{}", refused.text);

    let done = said(|| client(w).post(&to).body(list.clone())).await;
    assert_eq!(done.status, 200, "{}", done.text);
    assert!(!done.etag.is_empty(), "{}", done.text);
    let whole = parts().concat();
    // The node that said so has the object at once.
    for node in [3, 1, 2] {
        let mut ask = client(w).get(url(w, node, "whole"));
        if node != 3 {
            ask = ask.header(SEEN, &done.seen);
        }
        let got = ask.send().await.expect("an answer");
        assert_eq!(got.status(), 200, "node-{node}");
        assert_eq!(got.headers()["etag"].to_str().unwrap(), done.etag);
        let got = got.bytes().await.expect("the object");
        assert!(got == whole, "node-{node} gives {} bytes", got.len());
        let again = at_once(client(w).post(upload_at(w, node, "whole", id))).await;
        assert_no_such_upload(&again, &format!("completed again at node-{node}"));
    }
}

/// The native client of `tenant` at `node`.
async fn native(
    w: &KisekiWorld,
    node: u64,
    tenant: uuid::Uuid,
) -> GatewayDataServiceClient<Channel> {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let cert = certs.mint_kiseki_tenant_cert(&tenant.to_string());
    let there = dial_node(cluster(w), node, &cert.cert_pem, &cert.key_pem).await;
    GatewayDataServiceClient::new(there.expect("the native port"))
}

async fn native_part(
    mut to: GatewayDataServiceClient<Channel>,
    tenant: uuid::Uuid,
    (upload, number): (&str, u32),
    content: &[u8],
) -> Result<np::Etag, Status> {
    let header = np::PutPartHeader {
        control: Some(ctrl(OrgId(tenant), None, "")),
        upload_id: upload.to_owned(),
        part_number: number,
    };
    let header = Kind::Header(header);
    let pieces = content.chunks(1 << 20).map(|c| Kind::Data(c.to_vec()));
    let all = std::iter::once(header).chain(pieces);
    let all: Vec<_> = all
        .map(|kind| np::PutPartChunk { kind: Some(kind) })
        .collect();
    let told = to.put_part(tokio_stream::iter(all)).await?;
    Ok(told.into_inner().etag.expect("an ETag"))
}

#[then("the same goes for a client of the native API")]
async fn then_native(w: &mut KisekiWorld) {
    let tenant = w.bounded.tenant;
    let control = || Some(ctrl(OrgId(tenant), None, ""));
    let begin = np::InitMultipartRequest {
        control: control(),
        namespace_id: Some(ns_id(bucket(w))),
        name: "native".into(),
    };
    let begun = native(w, 1, tenant).await.init_multipart(begin).await;
    let upload = begun.expect("InitMultipart").into_inner().upload_id;
    let mut listed = Vec::new();
    for (number, content) in (1u32..).zip(parts()) {
        let node = NODES[number as usize % NODES.len()];
        let there = native(w, node, tenant).await;
        let etag = native_part(there, tenant, (&upload, number), &content).await;
        listed.push(np::PartEtag {
            part_number: number,
            etag: Some(etag.unwrap_or_else(|why| panic!("{number} at node-{node}: {why}"))),
        });
    }
    let other = uuid::Uuid::new_v4();
    let theirs = native_part(native(w, 2, other).await, other, (&upload, 1), b"theirs").await;
    let refused = theirs.expect_err("another tenant's part");
    assert_eq!(refused.code(), Code::PermissionDenied, "{refused}");
    let end = np::CompleteMultipartRequest {
        control: control(),
        upload_id: upload,
        parts: listed,
    };
    let done = native(w, 3, tenant).await.complete_multipart(end).await;
    done.expect("CompleteMultipart");
    for node in [3, 1, 2] {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let got = client(w).get(url(w, node, "native")).send().await;
            let got = got.expect("an answer").bytes().await.expect("the object");
            if got == parts().concat() {
                break;
            }
            let late = node != 3 && Instant::now() < deadline;
            assert!(late, "node-{node}: {} bytes", got.len());
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[then("an upload that is ended through another node is gone at every node")]
async fn then_ended(w: &mut KisekiWorld) {
    let id = begin(w, 1, "ended").await;
    let sent = said(|| client(w).put(part_at(w, 2, "ended", &id, 1)).body("a part")).await;
    assert_eq!(sent.status, 200, "{}", sent.text);
    let ended = said(|| client(w).delete(upload_at(w, 3, "ended", &id))).await;
    assert_eq!(ended.status, 204, "{}", ended.text);
    for node in NODES {
        let late = client(w)
            .put(part_at(w, node, "ended", &id, 2))
            .body("late");
        assert_no_such_upload(&at_once(late).await, &format!("node-{node}"));
    }
}

#[when("node-1 is killed while it has an upload")]
async fn when_killed(w: &mut KisekiWorld) {
    let id = begin(w, 1, "away").await;
    let sent = said(|| client(w).put(part_at(w, 2, "away", &id, 1)).body("a part")).await;
    assert_eq!(sent.status, 200, "{}", sent.text);
    w.begun = Begun {
        id,
        etags: BTreeMap::from([(1, sent.etag)]),
    };
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    guard.kill_node(1).await.expect("killed");
}

#[then("the other nodes answer for that upload that it is not available now")]
async fn then_not_now(w: &mut KisekiWorld) {
    let id = &w.begun.id;
    for node in [2, 3] {
        let part = client(w).put(part_at(w, node, "away", id, 2)).body("more");
        let end = client(w).post(upload_at(w, node, "away", id));
        let give_up = client(w).delete(upload_at(w, node, "away", id));
        for ask in [part, end, give_up] {
            let said = at_once(ask).await;
            assert_eq!(said.status, 503, "node-{node}: {}", said.text);
            assert!(said.text.contains("has this upload"), "{}", said.text);
        }
    }
}

#[then("when node-1 is back without it, no node has such an upload")]
async fn then_gone(w: &mut KisekiWorld) {
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    guard.restart_node(1).await.expect("started");
    for node in NODES {
        let to = part_at(w, node, "away", &w.begun.id, 2);
        let said = said(|| client(w).put(&to).body("more")).await;
        assert_no_such_upload(&said, &format!("node-{node}"));
    }
}
