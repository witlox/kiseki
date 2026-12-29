use std::collections::BTreeMap;

use kiseki_audit::operations::ledger::{Change, HeldBy, WINDOW_MS};
use kiseki_audit::operations::limits::DAY_MS;
use kiseki_audit::operations::ship::HandOver;
use kiseki_audit::raft::EVENT_REMOVALS;
use kiseki_audit::store::AuditQuery;
use kiseki_common::ids::{NamespaceId, SequenceNumber};
use kiseki_composition::namespace::ComplianceTag::{self, Gdpr, Hipaa};
use uuid::Uuid;

use super::super::removing::waits_since;
use super::super::tests::file;
use super::*;
use crate::cluster_control::commands::{ControlCommand, NamespaceFidelity};
use crate::cluster_control::OpenRaftControlStore;

const fn tenant(n: u128) -> OrgId {
    OrgId(Uuid::from_u128(n))
}

fn gauges() -> Gauges {
    let gauge = |name| prometheus::IntGauge::new(name, "x").unwrap();
    Gauges {
        marked: gauge("a"),
        overdue: gauge("b"),
    }
}

/// Somebody who knows to whom HIPAA applies.
fn says(tenants: &[OrgId]) -> impl Fn() -> std::future::Ready<Option<Vec<OrgId>>> + '_ {
    || std::future::ready(Some(tenants.to_vec()))
}

/// The group's leader, and two nodes that hand over files.
struct Group(OpenRaftAuditStore, u64);

impl Group {
    async fn new() -> Self {
        let nobody = BTreeMap::new();
        let group = OpenRaftAuditStore::new(1, &nobody, None).await.unwrap();
        Self(group, 0)
    }

    /// Both nodes have handed over what ended before `now_ms`.
    async fn be_at(&mut self, now_ms: u64) {
        self.1 += 1;
        for node in [3, 4] {
            let next = HandOver {
                complete_to_ms: now_ms,
                segments: Vec::new(),
                ..file(node, self.1)
            };
            let taken = self.0.change_operations(Change::HandOver(next)).await;
            assert_eq!(
                taken.unwrap(),
                kiseki_audit::operations::ledger::Answer::Done
            );
        }
    }

    async fn happens(&self, of: Option<OrgId>) {
        let id = of.map(|of| *of.0.as_bytes());
        let taken = self.0.append_event("KeyRotation", "a", id, "d").await;
        taken.unwrap();
    }

    fn there(&self, of: Option<OrgId>) -> (usize, u64) {
        let (events, before_ms) = self.0.query_told(&AuditQuery {
            tenant_id: of,
            from: SequenceNumber(0),
            limit: 9,
            event_type: None,
        });
        (events.len(), before_ms)
    }
}

const DAY: u64 = DAY_MS;
/// All nodes agree on it.
const THEN: u64 = 1000 * DAY;

/// From an event to when a reader is told that it has left.
#[tokio::test]
async fn old_events_leave_and_the_log_says_so() {
    let mut group = Group::new().await;
    let (one, two) = (Some(tenant(1)), Some(tenant(2)));
    for of in [one, two, None] {
        group.happens(of).await;
    }
    group.be_at(THEN).await;
    let hipaa = [tenant(1)];
    let due = round(&group.0, says(&hipaa), THEN).await.unwrap().unwrap();
    let mark = THEN + WINDOW_MS;
    assert_eq!((due.last_mark_ms, due.may_mark), (mark, false));
    let later = mark + 365 * DAY;
    group.be_at(later).await;
    // Without a word about HIPAA nobody may remove anything.
    let due = round(&group.0, || async { None }, later)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(due.removable.len(), 1);
    let overdue = due.overdue.map(|o| (o.of, o.since_ms, o.why));
    assert_eq!(overdue, Some((two, later, Stays::No)));
    assert_eq!(group.there(two), (1, 0));
    let due = round(&group.0, says(&hipaa), later).await.unwrap().unwrap();
    assert_eq!(due.overdue, None);
    assert_eq!(group.there(two), (0, mark));
    // HIPAA applies to the first, and the system's may be about it.
    assert_eq!((group.there(one), group.there(None)), ((1, 0), (1, 0)));
}

/// It is heard of in the same round in which the events would have left.
#[tokio::test]
async fn a_new_tag_comes_before_what_it_forbids() {
    let mut group = Group::new().await;
    let one = Some(tenant(1));
    group.happens(one).await;
    group.be_at(THEN).await;
    round(&group.0, says(&[]), THEN).await.unwrap();
    let later = THEN + 400 * DAY;
    group.be_at(later).await;
    let due = round(&group.0, says(&[tenant(1)]), later).await.unwrap();
    assert_eq!(due.unwrap().hipaa, []);
    assert_eq!(group.there(one), (1, 0));
    // Taking the tag away does not change what was promised.
    round(&group.0, says(&[]), later).await.unwrap();
    assert_eq!(group.there(one), (1, 0));
}

/// More than the group is asked for at a time do not wait for the next round. Whoever sets a hold
/// is told that they came too late for them.
#[tokio::test]
async fn a_round_removes_all_events_that_may_go() {
    let mut group = Group::new().await;
    let many = EVENT_REMOVALS as u128 + 3;
    for n in 0..many {
        group.happens(Some(tenant(n))).await;
    }
    group.be_at(THEN).await;
    round(&group.0, says(&[]), THEN).await.unwrap();
    let later = THEN + 400 * DAY;
    group.be_at(later).await;
    let first = Change::Hold {
        tenant: tenant(0),
        by: HeldBy::Tenant,
        since_ms: Some(0),
    };
    group.0.change_operations(first).await.unwrap();
    let due = round(&group.0, says(&[]), later).await.unwrap().unwrap();
    let overdue = due.overdue.map(|o| (o.why, o.by));
    assert_eq!(overdue, Some((Stays::Held, Some(tenant(0)))));
    let left = (0..many).filter(|n| group.there(Some(tenant(*n))).0 == 1);
    assert_eq!(left.collect::<Vec<_>>(), [0]);
    for (n, from_ms) in [(0, 0), (1, THEN + WINDOW_MS)] {
        use kiseki_audit::operations::group::{Ask, Reply};
        let Ok(Reply::Held(held)) = group.0.ask(Ask::Held(tenant(n))).await else {
            panic!("no answer");
        };
        assert_eq!(held.from_ms, from_ms);
    }
}

/// `I-A8`: a tenant's own tag, or that of one of its namespaces.
#[tokio::test]
async fn hipaa_applies_by_the_tag_of_a_tenant_or_a_namespace() {
    let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
    let alone = BTreeMap::from([(1, "127.0.0.1:1".to_owned())]);
    let registry = listener.registry();
    let hook = Arc::new(crate::cluster_control::NoopApplyHook);
    let store = OpenRaftControlStore::new(1, &alone, None, &registry, hook, true, None, None, None);
    let store = store.await.expect("control store").elected().await;
    let made = |n: u128, of, tag: ComplianceTag| ControlCommand::CreateNamespace {
        namespace_id: NamespaceId(Uuid::from_u128(n)).0.to_string(),
        tenant_id: tenant(of),
        shards: Vec::new(),
        fidelity: NamespaceFidelity {
            compliance_tags: vec![tag],
            ..NamespaceFidelity::default()
        },
    };
    let tags = |of, tag| ControlCommand::RecordTenantTags {
        tenant_id: tenant(of),
        tags: vec![tag],
    };
    for command in [
        tags(7, Hipaa),
        tags(8, Gdpr),
        made(1, 7, Gdpr),
        made(2, 9, Hipaa),
        made(3, 10, Gdpr),
    ] {
        store.submit(command).await.expect("carried out");
    }
    let state = store.state();
    assert_eq!(state.hipaa_tenants().await, [tenant(7), tenant(9)]);

    // The whole of what the leader does, with the gauges.
    let gauges = gauges();
    let mut ages = Ages::new(Current::watch(Arc::new(store)), Some(gauges.clone()));
    let mut group = Group::new().await;
    group.happens(None).await;
    let now = now_ms();
    group.be_at(now).await;
    ages.round(&group.0).await;
    let all = [tenant(7), tenant(8), tenant(9)];
    let due = group.0.events_due(now, &all);
    assert_eq!(due.await.unwrap().hipaa, [tenant(8)]);
    let marked = u64::try_from(gauges.marked.get()).unwrap();
    assert!(marked >= now / 1000, "{marked}");
    assert_eq!(gauges.overdue.get(), 0);
    // Whoever does not lead has nothing to say.
    ages.tell(None);
    assert_eq!(gauges.marked.get(), 0);
    assert_eq!(ages.told, None);
}

/// By no clock that somebody can set, and not because another node has led meanwhile.
#[test]
fn an_admin_hears_of_it_when_no_mark_is_set() {
    let began = Instant::now();
    let mut marks = Marks {
        last_ms: 0,
        since: began,
    };
    let hour = Duration::from_secs(3600);
    for (last_ms, after, is_late) in [
        (0, 48 * hour, false),
        (0, 49 * hour, true),
        (5, 50 * hour, false),
        (5, 98 * hour, false),
        (5, 99 * hour, true),
        // Also if it is of another time than the last.
        (4, 100 * hour, false),
    ] {
        assert_eq!(marks.is_late(last_ms, began + after), is_late);
    }
}

/// Two servers of which one is there: nobody leads, and what this one knows is of no use.
async fn cut_off() -> Arc<Current> {
    let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
    let both = [1, 2].map(|n| (n, format!("127.0.0.1:{n}")));
    let both = BTreeMap::from(both);
    let registry = listener.registry();
    let hook = Arc::new(crate::cluster_control::NoopApplyHook);
    let store = OpenRaftControlStore::new(1, &both, None, &registry, hook, true, None, None, None);
    Current::watch(Arc::new(store.await.expect("control store")))
}

/// Else those to whom HIPAA applies would lose their events after a year.
#[tokio::test]
async fn whoever_does_not_know_the_tags_removes_nothing() {
    let mut group = Group::new().await;
    let one = Some(tenant(1));
    group.happens(one).await;
    let (now, then) = (now_ms(), now_ms() - 400 * DAY);
    group.be_at(then).await;
    round(&group.0, says(&[]), then).await.unwrap();
    group.be_at(now).await;
    let gauges = gauges();
    let mut ages = Ages::new(cut_off().await, Some(gauges.clone()));
    ages.round(&group.0).await;
    assert_eq!(group.there(one), (1, 0));
    // What stays is told, once.
    let since = then + WINDOW_MS + 365 * DAY;
    assert_eq!(u64::try_from(gauges.overdue.get()).unwrap(), since / 1000);
    let told = ages.told.map(|o| (o.of, o.why, o.by));
    assert_eq!(told, Some((one, Stays::No, None)));
}

/// After a hold that lasted for months there are many marks in one stream.
#[tokio::test]
async fn a_round_goes_from_mark_to_mark() {
    let mut group = Group::new().await;
    let one = Some(tenant(1));
    for n in 0..5 {
        group.happens(one).await;
        group.be_at(THEN + n * DAY).await;
        let now = THEN + n * DAY;
        round(&group.0, says(&[]), now).await.unwrap();
    }
    let later = THEN + 400 * DAY;
    group.be_at(later).await;
    round(&group.0, says(&[]), later).await.unwrap();
    assert_eq!(group.there(one), (0, THEN + 4 * DAY + WINDOW_MS));
}

/// An operator sees by one gauge that a receiver does not come, whatever it is that waits.
#[tokio::test]
async fn events_that_wait_for_a_receiver_are_seen() {
    let mut group = Group::new().await;
    let one = tenant(1);
    let on = Change::Pipeline {
        tenant: one,
        on: true,
        after: 0,
    };
    group.0.change_operations(on).await.unwrap();
    group.be_at(THEN).await;
    let before = waits_since(&group.0).await;
    group.happens(Some(one)).await;
    round(&group.0, says(&[]), THEN).await.unwrap();
    let since = i64::try_from((THEN + WINDOW_MS) / 1000).unwrap();
    assert_eq!((before, waits_since(&group.0).await), (0, since));
}
