use kiseki_audit::operations::recorder::Taken;
use kiseki_audit::operations::Record;
use kiseki_common::rights::{Groups, Identity};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;

use super::*;
use crate::test_keys::{cache, tenant, KeySwitch};

struct Fixed(Demand);

#[async_trait::async_trait]
impl Demands for Fixed {
    async fn of(&self, _: OrgId) -> Demand {
        self.0
    }

    async fn reads_in(&self, _: OrgId, namespace: NamespaceId) -> bool {
        namespace == THERE
    }
}

const HERE: NamespaceId = NamespaceId(uuid::Uuid::from_u128(5));
const THERE: NamespaceId = NamespaceId(uuid::Uuid::from_u128(6));
const OBJECT: CompositionId = CompositionId(uuid::Uuid::from_u128(9));

fn edge(demand: Demand) -> (Edge, Arc<KeySwitch>) {
    let master = SystemMasterKey::new([1; 32], KeyEpoch(1));
    let ring = Arc::new(crate::master_keys::MasterKeyRing::single(master));
    let (keys, switch) = cache(Arc::new(move || Some(Arc::clone(&ring))));
    let recorder = Recorder::new(100, 1, 0, || 5);
    let edge = Edge::new(Surface::S3, recorder, Arc::new(Fixed(demand)), keys);
    (edge, switch)
}

/// One operation of each kind, for every tenant, and then hardly any more.
struct One;

#[async_trait::async_trait]
impl crate::rates::RateSource for One {
    async fn limits(&self, _: OrgId) -> Option<crate::rates::Ops> {
        let (data, metadata) = (1, 1);
        Some(crate::rates::Ops { data, metadata })
    }
}

/// An edge where `tenant` has asked for so much that nothing is let in for the next seconds.
pub(crate) async fn edge_of_too_many(tenant: OrgId) -> Arc<Edge> {
    let rates = Rates::new(Arc::new(One));
    let (data, metadata) = (1_000_000, 1_000_000);
    let elsewhere = HashMap::from([(tenant, crate::rates::Ops { data, metadata })]);
    for operation in [Operation::Read, Operation::Look] {
        rates.let_in(tenant, operation, Counts::Yes).await;
    }
    rates.heard(HashMap::new(), 1, elsewhere);
    let (edge, _) = edge(Demand::default());
    Arc::new(edge.with_rates(Some(rates)))
}

fn identified(subject: &str) -> Requester {
    let identity = Identity {
        issuer: "https://idp".to_owned(),
        subject: subject.to_owned(),
        groups: Groups::Unknown,
    };
    Requester::identified(tenant(), identity)
}

fn asked(who: &Requester, operation: Operation) -> Asked<'_> {
    Asked {
        operation,
        who,
        principal: Arc::from("a key"),
        workflow: None,
        token: None,
        counts: Counts::Yes,
    }
}

fn records(edge: &Edge) -> Vec<Record> {
    let Taken { records, lost, .. } = edge.recorder.take();
    assert_eq!(lost, []);
    records
}

#[tokio::test]
async fn a_request_is_recorded_once_with_what_it_was_about() {
    let (edge, _) = edge(Demand::default());
    let who = identified("alice");
    let act = async {
        saw(HERE, None);
        moved(30);
        // The handler asks the gateway more than once.
        saw(HERE, Some(OBJECT));
        moved(12);
        saw(HERE, None);
        "stored"
    };
    let done = edge.run(asked(&who, Operation::Write), act, |_| Outcome::Done);
    assert_eq!(done.await, Ok("stored"));
    let records = records(&edge);
    let [record] = records.as_slice() else {
        panic!("{records:?}");
    };
    assert_eq!(
        (record.namespace, record.object),
        (Some(HERE), Some(OBJECT))
    );
    assert_eq!((record.bytes, record.outcome), (42, Outcome::Done));
    assert_eq!(&*record.who.principal, "a key");
    // Who it was is there for the tenant, and not to be read by others (`I-Acc8`).
    assert!(record.who.identity.is_some());
    assert!(!format!("{record:?}").contains("alice"));
}

#[tokio::test]
async fn reads_are_recorded_where_they_are_switched_on_and_refusals_always() {
    let who = Requester::unidentified(tenant());
    for (reads, here, there) in [(false, 0, 1), (true, 1, 1)] {
        let demand = Demand {
            first: false,
            reads,
        };
        let (edge, _) = edge(demand);
        for (ns, wanted) in [(HERE, here), (THERE, there)] {
            let act = async { saw(ns, None) };
            let run = edge.run(asked(&who, Operation::Read), act, |()| Outcome::Done);
            run.await.unwrap();
            assert_eq!(records(&edge).len(), wanted, "{demand:?} {ns:?}");
        }
        // The client is told that it is not there.
        let act = async {
            saw(HERE, None);
            refused();
        };
        let run = edge.run(asked(&who, Operation::Look), act, |()| Outcome::NotThere);
        run.await.unwrap();
        let outcomes: Vec<_> = records(&edge).iter().map(|r| r.outcome).collect();
        assert_eq!(outcomes, [Outcome::NotPermitted], "{demand:?}");
        // Nothing is waited for when the node stops, and all room is free again.
        assert!(edge.recorder.close(Duration::ZERO).await);
    }
}

/// Whatever the client was told.
#[tokio::test]
async fn a_change_that_took_effect_is_not_said_to_have_come_to_nothing() {
    let (edge, _) = edge(Demand {
        first: false,
        reads: true,
    });
    let who = Requester::unidentified(tenant());
    for (operation, told, wanted) in [
        (Operation::Write, Outcome::Done, Outcome::Done),
        (Operation::Write, Outcome::Unknown, Outcome::InPart),
        (Operation::Write, Outcome::NotThere, Outcome::InPart),
        // It stored what was written before.
        (Operation::Look, Outcome::Failed, Outcome::Failed),
    ] {
        let act = async { took_effect() };
        let run = edge.run(asked(&who, operation), act, |()| told);
        run.await.unwrap();
        assert_eq!(records(&edge)[0].outcome, wanted, "{told:?}");
    }
}

/// Nothing is done for a tenant in backpressure mode that the audit log has not heard of.
#[tokio::test]
async fn in_backpressure_mode_the_record_comes_first() {
    let demand = Demand {
        first: true,
        reads: false,
    };
    let (edge, _) = edge(demand);
    let edge = Arc::new(edge);
    for taken in [true, false] {
        let (it, did) = (Arc::clone(&edge), Cell::new(false));
        let who = Requester::unidentified(tenant());
        let act = async { did.set(true) };
        let run = it.run(asked(&who, Operation::Read), act, |()| Outcome::Done);
        let told = async {
            tokio::task::yield_now().await;
            let Taken { mut begun, .. } = edge.recorder.take();
            assert_eq!(begun.len(), 1);
            assert!(!did.get());
            if taken {
                begun.remove(0).recorded();
            }
        };
        let (done, ()) = tokio::join!(run, told);
        assert_eq!((done.is_ok(), did.get()), (taken, taken));
    }
}

/// The client went away: the record says that nobody knows how it ended.
#[tokio::test]
async fn a_request_that_is_dropped_leaves_a_record() {
    let (edge, _) = edge(Demand::default());
    let who = Requester::unidentified(tenant());
    let never = edge.run(
        asked(&who, Operation::Delete),
        std::future::pending::<()>(),
        |()| Outcome::Done,
    );
    let given_up = tokio::time::timeout(Duration::from_millis(20), never).await;
    assert!(given_up.is_err());
    assert_eq!(records(&edge)[0].outcome, Outcome::Unknown);
}

#[tokio::test]
async fn an_identity_is_sealed_once_and_only_under_the_tenants_key() {
    let (edge, switch) = edge(Demand::default());
    let away = kiseki_composition::sealing::DeltaCodecError::KeyUnavailable;
    let run = |who: Requester| {
        let edge = &edge;
        async move {
            let act = async {};
            let run = edge.run(asked(&who, Operation::Write), act, |()| Outcome::Done);
            run.await.unwrap();
            records(edge).remove(0).who.identity
        }
    };
    switch.set(Some(away));
    assert_eq!(run(identified("alice")).await.as_deref(), Some(NO_KEY));
    // It is there again.
    switch.set(None);
    let alice = run(identified("alice")).await;
    assert_ne!(alice.as_deref(), Some(NO_KEY));
    assert_eq!(run(identified("alice")).await, alice);
    assert_ne!(run(identified("bob")).await, alice);
    // The table of them has an end.
    run(identified("carol")).await;
    assert!(edge.sealed.lock().unwrap().len() <= IDENTITIES_MAX);
    // The key is destroyed. That there was somebody is said.
    switch.set(Some(away));
    assert_eq!(run(identified("dave")).await.as_deref(), Some(NO_KEY));
    assert_eq!(run(Requester::unidentified(tenant())).await, None);
}

#[test]
fn two_identities_are_never_sealed_as_the_same() {
    let text = |issuer: &str, subject: &str| {
        text_of(&Identity {
            issuer: issuer.to_owned(),
            subject: subject.to_owned(),
            groups: Groups::Unknown,
        })
    };
    assert_ne!(text("https://idp", "/ann"), text("https://idp/", "ann"));
}

/// A listing leaves out what they may not know of, and is a listing all the same.
#[tokio::test]
async fn what_was_done_is_not_said_to_have_been_refused() {
    let (edge, _) = edge(Demand::default());
    let who = identified("alice");
    let act = async { refused() };
    let run = edge.run(asked(&who, Operation::Write), act, |()| Outcome::Done);
    run.await.unwrap();
    assert_eq!(records(&edge)[0].outcome, Outcome::Done);
}

/// The cluster's own work is no request of a client.
#[tokio::test]
async fn the_clusters_own_leaves_no_record() {
    let (edge, _) = edge(Demand::default());
    let who = Requester::cluster();
    let run = edge.run(asked(&who, Operation::Write), async {}, |()| Outcome::Done);
    run.await.unwrap();
    assert_eq!(records(&edge), []);
}

/// `I-T2`, G63: whatever it was, and whatever the client was told.
#[tokio::test]
async fn what_a_quota_refuses_is_counted() {
    let (edge, _) = edge(Demand::default());
    let who = identified("alice");
    for (operation, told) in [
        (Operation::Write, Outcome::Failed),
        (Operation::Write, Outcome::Unknown),
        (Operation::Read, Outcome::Unavailable),
        // It was asked again, and then there was room.
        (Operation::Write, Outcome::Done),
    ] {
        let act = async {
            saw(HERE, None);
            over_quota();
        };
        edge.run(asked(&who, operation), act, |()| told)
            .await
            .unwrap();
    }
    let mut records: Vec<_> = records(&edge)
        .iter()
        .map(|r| (r.operation.name(), r.outcome, r.namespace, r.bytes))
        .collect();
    records.sort_by_key(|r| (r.0, r.3));
    let over = |of, n| (of, Outcome::OverQuota, Some(HERE), n);
    let done = ("write", Outcome::Done, Some(HERE), 0);
    assert_eq!(records, [over("read", 1), done, over("write", 2)]);
}
