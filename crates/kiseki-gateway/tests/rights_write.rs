//! @lemma I-Acc3, I-Acc5. Storing an object asks for rights: a PUT, one with a
//! condition, and an upload in parts. ADR-059 D6, D7.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;

#[path = "common/lists.rs"]
mod lists;

use kiseki_common::ids::CompositionId;
use kiseki_common::rights::{AppliesTo, Entry, Identity, Requester, Right, Who};
use kiseki_composition::composition::CompositionOps as _;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::ops::{GatewayOps, Upload, WriteConditional, WriteRequest};
use lists::{
    entry, list_of, makes, mkdir, person, put, request, who, Cluster, Kept, FILES, NS, TENANT,
};

/// Whoever is refused is told so, and nothing else (`I-Acc5`: a PUT's 403).
fn denied<T>(answer: Result<T, GatewayError>) {
    match answer {
        Err(GatewayError::AccessDenied) => {}
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("it was let through"),
    }
}

fn taken<T>(answer: Result<T, GatewayError>) {
    match answer {
        Err(GatewayError::PreconditionFailed(_)) => {}
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("it was let through"),
    }
}

fn no_upload<T>(answer: Result<T, GatewayError>) {
    match answer {
        Err(GatewayError::NotFound(_)) => {}
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("it was let through"),
    }
}

fn through() -> Entry {
    entry(Who::Anyone, Right::Pass, AppliesTo::ITSELF)
}

/// Alice makes things. Bob writes into what is there, Carol makes files and has no
/// right to those of others.
fn everybodys() -> Vec<Entry> {
    vec![
        through(),
        makes("alice"),
        makes("carol"),
        entry(who("bob"), Right::Write, FILES),
    ]
}

fn with(who: &Requester, name: &str, condition: WriteConditional) -> WriteRequest {
    WriteRequest {
        conditional: Some(condition),
        ..request(who, name, None)
    }
}

async fn stored(gw: &InMemoryGateway, who: &Requester, name: &str) -> CompositionId {
    let id = lists::write(gw, who, name, None).await.unwrap();
    list_of(gw, name, Some(id)).await;
    id
}

/// What has `name`, for somebody who may see everything of Alice's.
async fn now_at(gw: &InMemoryGateway, name: &str) -> Option<CompositionId> {
    gw.lookup_object_by_name(&person("alice"), NS, name)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_put_needs_the_right_to_add_or_to_write() {
    let gw = Cluster::new().live(&Kept::stored(everybodys()));
    let [alice, bob, carol, dave] = ["alice", "bob", "carol", "dave"].map(person);
    let first = stored(&gw, &alice, "f").await;

    // Nothing has the name: that is making something.
    denied(gw.write(request(&bob, "new", None)).await);
    denied(gw.write(request(&dave, "new", None)).await);
    assert_eq!(now_at(&gw, "new").await, None);
    // Alice's file: that is writing into it, and she is still its maker.
    denied(gw.write(request(&carol, "f", None)).await);
    denied(gw.write(request(&dave, "f", None)).await);
    assert_eq!(now_at(&gw, "f").await, Some(first));
    let before = list_of(&gw, "f", Some(first)).await;
    let second = lists::write(&gw, &bob, "f", None).await.unwrap();
    assert_eq!(list_of(&gw, "f", Some(second)).await, before);
    stored(&gw, &carol, "carols").await;
}

#[tokio::test]
async fn a_condition_is_told_to_whoever_may_store_there() {
    let gw = Cluster::new().live(&Kept::stored(everybodys()));
    let [alice, bob, carol, dave] = ["alice", "bob", "carol", "dave"].map(person);
    let id = stored(&gw, &alice, "f").await;

    let absent = |who: &Requester, name| gw.write(with(who, name, WriteConditional::IfNoneMatch));
    taken(absent(&carol, "f").await);
    // It makes something or does nothing, so the right to write does not help.
    denied(absent(&bob, "f").await);
    // The same answer whether something is there or not.
    denied(absent(&dave, "f").await);
    denied(absent(&dave, "new").await);
    absent(&carol, "new").await.unwrap();

    let is = |who: &Requester, id| gw.write(with(who, "f", WriteConditional::IfMatch(id)));
    let other = CompositionId(uuid::Uuid::from_u128(99));
    denied(is(&carol, id).await);
    denied(is(&carol, other).await);
    taken(is(&bob, other).await);
    is(&bob, id).await.unwrap();
}

/// A `PUT` over a directory is refused as before, but not to everybody.
#[tokio::test]
async fn that_a_directory_has_the_name_is_not_told_to_everybody() {
    let gw = Cluster::new().live(&Kept::stored(everybodys()));
    let [alice, dave] = ["alice", "dave"].map(person);
    mkdir(&gw, &alice, "d").await;
    denied(gw.write(request(&dave, "d", None)).await);
    let answer = gw.write(request(&alice, "d", None)).await;
    assert!(
        matches!(answer, Err(GatewayError::AlreadyExists(_))),
        "{answer:?}"
    );
}

/// The chunk of a refused write that was there already has the references that it had.
#[tokio::test]
async fn a_refused_write_keeps_no_reference() {
    let cluster = Cluster::new();
    let gw = cluster.live(&Kept::stored(everybodys()));
    let [alice, bob, dave] = ["alice", "bob", "dave"].map(person);
    let id = stored(&gw, &alice, "f").await;
    let chunk = gw.compositions_handle().get(id).unwrap().chunks[0].chunk_id;
    let had = cluster.chunks.refcount(&chunk).await.unwrap();

    denied(gw.write(request(&dave, "new", None)).await);
    assert_eq!(cluster.chunks.refcount(&chunk).await.unwrap(), had);
    let other = CompositionId(uuid::Uuid::from_u128(99));
    taken(
        gw.write(with(&bob, "f", WriteConditional::IfMatch(other)))
            .await,
    );
    assert_eq!(cluster.chunks.refcount(&chunk).await.unwrap(), had);

    // One that is stored keeps its own.
    stored(&gw, &alice, "g").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(cluster.chunks.refcount(&chunk).await.unwrap(), had + 1);
}

/// The same content was stored by somebody else while this write waited for the answer.
/// It was not there when the pieces were sealed, so this write has no reference on it.
#[tokio::test]
async fn a_refused_write_leaves_the_references_of_others() {
    let cluster = Cluster::new();
    let rights = Kept::stored(everybodys());
    let first = cluster.live(&rights);
    let behind = Arc::new(cluster.node());
    behind.set_rights_source(Arc::clone(&rights) as _);
    let [alice, carol] = ["alice", "carol"].map(person);
    let same = |who: &Requester, name| WriteRequest {
        data: b"the same content".to_vec(),
        ..request(who, name, None)
    };

    stored(&first, &alice, "f").await;
    let late = tokio::spawn({
        let (gw, late) = (Arc::clone(&behind), same(&carol, "f"));
        async move { gw.write(late).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let id = first.write(same(&alice, "g")).await.unwrap().composition_id;
    list_of(&first, "g", Some(id)).await;
    let chunk = first.compositions_handle().get(id).unwrap().chunks[0].chunk_id;
    let had = cluster.chunks.refcount(&chunk).await.unwrap();

    // Neither does one that is given up while it waits for the answer.
    let given_up = tokio::spawn({
        let (gw, write) = (Arc::clone(&behind), same(&alice, "h"));
        async move { gw.write(write).await }
    });
    let count = |wanted: u64| {
        let chunks = Arc::clone(&cluster.chunks);
        async move {
            while chunks.refcount(&chunk).await.unwrap() != wanted {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
    };
    let soon = std::time::Duration::from_millis(500);
    let took = tokio::time::timeout(soon, count(had + 1)).await;
    took.expect("it relies on what is there");
    given_up.abort();
    let released = tokio::time::timeout(soon, count(had)).await;
    released.expect("nobody gives it back");

    assert!(!late.is_finished(), "it was refused before it could matter");
    cluster.catch_up(&behind).await;
    denied(late.await.unwrap());
    assert_eq!(cluster.chunks.refcount(&chunk).await.unwrap(), had);
}

/// `I-Acc3`: a PUT that was acknowledged before this one began, and that this node has
/// not applied. Without the barrier it would be judged as making something.
#[tokio::test]
async fn a_put_is_judged_by_what_was_acknowledged_before_it() {
    let cluster = Cluster::new();
    let rights = Kept::stored(everybodys());
    let first = cluster.live(&rights);
    let behind = Arc::new(cluster.node());
    behind.set_rights_source(Arc::clone(&rights) as _);
    let [alice, carol] = ["alice", "carol"].map(person);

    let id = lists::write(&first, &alice, "f", None).await.unwrap();
    list_of(&first, "f", Some(id)).await;
    let late = tokio::spawn({
        let (gw, carol) = (Arc::clone(&behind), carol.clone());
        async move { gw.write(request(&carol, "f", None)).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !late.is_finished(),
        "it did not wait for what it is judged by"
    );
    cluster.catch_up(&behind).await;
    denied(late.await.unwrap());

    // The same for whoever starts an upload.
    let id = lists::write(&first, &alice, "g", None).await.unwrap();
    list_of(&first, "g", Some(id)).await;
    let late = tokio::spawn({
        let gw = Arc::clone(&behind);
        async move { gw.start_multipart(&carol, NS, "g").await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !late.is_finished(),
        "it did not wait for what it is judged by"
    );
    cluster.catch_up(&behind).await;
    denied(late.await.unwrap());
}

fn as_asked_by(upload: &Upload, who: &Requester) -> Upload {
    Upload {
        who: who.clone(),
        ..upload.clone()
    }
}

#[tokio::test]
async fn an_upload_is_whose_who_started_it() {
    let gw = Cluster::new().live(&Kept::stored(everybodys()));
    let [alice, carol, dave] = ["alice", "carol", "dave"].map(person);
    denied(gw.start_multipart(&dave, NS, "parts").await);
    let upload = gw.start_multipart(&alice, NS, "parts").await.unwrap();
    gw.upload_part(&upload, 1, b"one").await.unwrap();

    // Carol may make files here, but this is not her upload.
    for somebody in [&carol, &Requester::unidentified(TENANT)] {
        let theirs = as_asked_by(&upload, somebody);
        no_upload(gw.upload_part(&theirs, 2, b"two").await);
        no_upload(gw.complete_multipart(&theirs, Some("parts")).await);
        no_upload(gw.abort_multipart(&theirs).await);
    }
    // The provider may name other groups by now. It is still Alice.
    let regrouped = Identity {
        groups: vec!["night shift".into()].into(),
        ..alice.identity().unwrap().clone()
    };
    let alice_later = as_asked_by(&upload, &Requester::identified(TENANT, regrouped));
    gw.upload_part(&alice_later, 2, b"two").await.unwrap();
    let done = gw.complete_multipart(&alice_later, Some("parts"));
    list_of(&gw, "parts", Some(done.await.unwrap())).await;
}

#[tokio::test]
async fn an_upload_is_judged_again_when_it_is_completed() {
    let rights = Kept::stored(everybodys());
    let cluster = Cluster::new();
    let gw = cluster.live(&rights);
    let alice = person("alice");
    let upload = gw.start_multipart(&alice, NS, "parts").await.unwrap();
    gw.upload_part(&upload, 1, b"one").await.unwrap();

    let kept = kiseki_common::rights::Source::Stored;
    rights.set(Some((vec![through()], kept)));
    denied(gw.upload_part(&upload, 2, b"two").await);
    denied(gw.complete_multipart(&upload, Some("parts")).await);
    assert_eq!(now_at(&gw, "parts").await, None);

    // And the upload is still there.
    rights.set(Some((everybodys(), kept)));
    let done = gw.complete_multipart(&upload, Some("parts"));
    list_of(&gw, "parts", Some(done.await.unwrap())).await;

    // Whoever started one may take it away again, whatever became of the rights.
    let upload = gw.start_multipart(&alice, NS, "more").await.unwrap();
    gw.upload_part(&upload, 1, b"one").await.unwrap();
    rights.set(Some((vec![through()], kept)));
    gw.abort_multipart(&upload).await.unwrap();
    no_upload(gw.abort_multipart(&upload).await);
}

/// Somebody else's file got the name in the meantime.
#[tokio::test]
async fn an_upload_does_not_replace_what_its_owner_may_not_write() {
    let gw = Cluster::new().live(&Kept::stored(everybodys()));
    let [alice, carol] = ["alice", "carol"].map(person);
    let upload = gw.start_multipart(&carol, NS, "parts").await.unwrap();
    gw.upload_part(&upload, 1, b"one").await.unwrap();
    let id = stored(&gw, &alice, "parts").await;
    denied(gw.complete_multipart(&upload, Some("parts")).await);
    assert_eq!(now_at(&gw, "parts").await, Some(id));
}

/// Nobody can tell what counts: nothing is stored, and nobody is refused for good.
#[tokio::test]
async fn nothing_is_stored_when_the_rights_are_not_known() {
    let rights = Kept::stored(everybodys());
    let gw = Cluster::new().live(&rights);
    let alice = person("alice");
    put(&gw, &alice, "f").await;
    rights.set(None);
    let later =
        |e: GatewayError| assert!(matches!(e, GatewayError::ServiceUnavailable(_)), "{e:?}");
    later(gw.write(request(&alice, "g", None)).await.unwrap_err());
    later(gw.start_multipart(&alice, NS, "g").await.unwrap_err());
}
