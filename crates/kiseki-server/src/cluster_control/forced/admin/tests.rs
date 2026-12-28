//! @lemma I-N3, I-A7. ADR-047 R3-13. The leader takes a request and its answer, and tells
//! whether it holds.

use std::sync::Mutex;

use kiseki_control::control_audit::AuditPhase;
use tonic::Code;

use super::super::super::rights::tests::admin;
use super::*;
use kiseki_log::error::LogError;

const DEAD: u64 = 3;

fn shard(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn lacking(unsure: &[u64], silent: &[u64]) -> Shown {
    Shown {
        unsure: unsure.iter().copied().collect(),
        silent: silent.iter().copied().collect(),
    }
}

/// `n`, led in `term`.
fn led(n: u128, term: u64, lacks: Option<Shown>) -> Led {
    Led {
        shard: shard(n),
        term,
        lacks,
        goes_on: true,
    }
}

/// R3-13: what a request shows, from what the nodes say.
#[test]
fn a_request_shows_the_shards_that_need_it() {
    let no_majority = Led {
        goes_on: false,
        ..led(4, 1, Some(lacking(&[], &[1, 2])))
    };
    let said = [
        // An old leader that is cut off misses everybody.
        led(1, 5, Some(lacking(&[], &[1, 2]))),
        led(1, 6, Some(lacking(&[2], &[]))),
        led(1, 4, None),
        // It can go without a loss.
        led(2, 1, Some(lacking(&[], &[]))),
        // It has gone, and this node does not know yet.
        led(3, 1, None),
        no_majority,
        // This node did not know that it votes there.
        led(6, 1, Some(lacking(&[], &[2]))),
    ];
    let listed = (1..=5).map(shard).collect();
    let want = Found {
        shards: [
            (shard(1), lacking(&[2], &[])),
            (shard(6), lacking(&[], &[2])),
        ]
        .into(),
        beyond_help: [shard(4), shard(5)].into(),
    };
    assert_eq!(found(listed, said), want);
}

/// What the cluster lacks, as a test sets it.
struct Cluster(Mutex<Vec<Led>>);

#[tonic::async_trait]
impl Shards for Cluster {
    fn listing(&self, _: u64) -> BTreeSet<Uuid> {
        [shard(1), shard(9)].into()
    }
    async fn lacking(&self, node: u64) -> Vec<Led> {
        assert_eq!(node, DEAD);
        self.0.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct Trail {
    seen: Mutex<Vec<(String, ControlAuditAction, AuditPhase)>>,
    down: AtomicBool,
}

#[tonic::async_trait]
impl ControlAuditRecorder for Trail {
    async fn commit(
        &self,
        actor: &str,
        action: &ControlAuditAction,
        phase: &AuditPhase,
    ) -> Result<(), Status> {
        if self.down.load(Ordering::SeqCst) {
            return Err(Status::unavailable("the audit log is down"));
        }
        let seen = (actor.to_owned(), action.clone(), phase.clone());
        self.seen.lock().unwrap().push(seen);
        Ok(())
    }
}

struct There {
    admin: ForcedAdmin,
    cluster: Arc<Cluster>,
    trail: Arc<Trail>,
}

impl There {
    /// One node that leads the control plane. [`DEAD`] drains.
    async fn start() -> Self {
        let of = admin(&Arc::default(), None).await;
        let lacks = led(1, 1, Some(lacking(&[2], &[])));
        let cluster = Arc::new(Cluster(Mutex::new(vec![lacks])));
        let trail = Arc::new(Trail::default());
        let there = Self {
            admin: ForcedAdmin {
                registry: Arc::clone(&of.registry),
                control: Arc::clone(&of.store),
                shards: Arc::clone(&cluster) as _,
                recorder: Arc::clone(&trail) as _,
            },
            cluster,
            trail,
        };
        there.drains(true).await;
        there
    }

    async fn drains(&self, draining: bool) {
        let cmd = ControlCommand::SetNodeDraining {
            node_id: NodeId(DEAD),
            draining,
        };
        self.admin.control.submit(cmd).await.unwrap();
    }

    async fn propose(&self, who: &str) -> Result<pb::ForcedRemovalInfo, Status> {
        let ask = pb::ProposeForcedRemovalRequest {
            node_id: DEAD,
            reason: "its board is burnt".into(),
        };
        self.admin.propose(who.into(), ask).await
    }

    async fn answer(&self, who: &str, number: u64, approve: bool) -> Result<(), Code> {
        let ask = pb::AnswerForcedRemovalRequest { number, approve };
        let answered = self.admin.answer(who.into(), ask).await;
        answered.map_err(|e| e.code())
    }

    fn records(&self) -> usize {
        self.trail.seen.lock().unwrap().len()
    }
}

/// R3-13: one admin asks, another one approves, and both are in the audit log before
/// anything changes.
#[tokio::test]
async fn two_admins_force_a_node_out() {
    let there = There::start().await;
    let made = there.propose("CN=ada").await.unwrap();
    assert_eq!(made.shards, [lack(shard(1), &lacking(&[2], &[]))]);
    assert_eq!(made.beyond_help, [shard(9).to_string()], "shown as well");
    assert_eq!((made.proposed_by.as_str(), made.node_id), ("CN=ada", DEAD));
    assert!(!there.admin.holds(made.number).await.unwrap());
    assert_eq!(
        there.admin.list().await.unwrap(),
        std::slice::from_ref(&made)
    );

    let mine = there.answer("CN=ada", made.number, true).await;
    assert_eq!(mine, Err(Code::FailedPrecondition));
    assert!(!there.admin.holds(made.number).await.unwrap());
    there.answer("CN=bob", made.number, true).await.unwrap();
    assert!(there.admin.holds(made.number).await.unwrap());
    assert!(!there.admin.holds(made.number + 1).await.unwrap());
    let approved = &there.admin.list().await.unwrap()[0];
    assert_eq!(approved.approved_by, "CN=bob");

    let trail = there.trail.seen.lock().unwrap().clone();
    let actors: Vec<_> = trail
        .iter()
        .map(|(who, _, phase)| (who.as_str(), phase))
        .collect();
    assert_eq!(
        actors[..2],
        [
            ("CN=ada", &AuditPhase::Requested),
            ("CN=ada", &AuditPhase::Applied)
        ]
    );
    assert_eq!(
        actors[2],
        ("CN=ada", &AuditPhase::Requested),
        "the refused one"
    );
    assert_eq!(
        actors[4..],
        [
            ("CN=bob", &AuditPhase::Requested),
            ("CN=bob", &AuditPhase::Applied)
        ]
    );
    let asked = ControlAuditAction::ProposeForcedRemoval {
        node: NodeId(DEAD),
        reason: "its board is burnt".into(),
        shards: 1,
    };
    assert_eq!(trail[0].1, asked);

    // The drain ends, and the word with it.
    there.drains(false).await;
    assert!(!there.admin.holds(made.number).await.unwrap());
    assert_eq!(there.admin.list().await.unwrap(), []);
}

/// R3-13: who approves has to know what is lost. A shard that lacks more by now, or that
/// was not shown at all, needs a new request; one that lacks less does not.
#[tokio::test]
async fn an_approval_is_for_what_was_shown() {
    let there = There::start().await;
    let made = there.propose("CN=ada").await.unwrap();
    let records = there.records();
    let another = led(7, 1, Some(lacking(&[], &[4])));
    for more in [
        vec![led(1, 1, Some(lacking(&[2, 4], &[])))],
        vec![led(1, 1, Some(lacking(&[], &[2])))],
        vec![led(1, 1, Some(lacking(&[2], &[]))), another],
    ] {
        *there.cluster.0.lock().unwrap() = more.clone();
        let refused = there.answer("CN=bob", made.number, true).await;
        assert_eq!(refused, Err(Code::FailedPrecondition), "{more:?}");
    }
    assert_eq!(there.records(), records, "nothing was attempted");
    // To say no does not ask what is missing.
    *there.cluster.0.lock().unwrap() = Vec::new();
    there.answer("CN=bob", made.number, true).await.unwrap();
    there.answer("CN=cleo", made.number, false).await.unwrap();
    assert!(!there.admin.holds(made.number).await.unwrap());
}

/// R3-13: what is not asked for in earnest.
#[tokio::test]
async fn a_request_needs_a_drain_a_reason_and_a_shard() {
    let there = There::start().await;
    let ask = |reason: &str| {
        let ask = pb::ProposeForcedRemovalRequest {
            node_id: DEAD,
            reason: reason.into(),
        };
        there.admin.propose("CN=ada".into(), ask)
    };
    for reason in ["", "  ", "a\nb", "\u{1b}[2J", &"x".repeat(MAX_REASON + 1)] {
        let refused = ask(reason).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument, "{reason:?}");
    }
    there.trail.down.store(true, Ordering::SeqCst);
    assert_eq!(ask("it burnt").await.unwrap_err().code(), Code::Unavailable);
    there.trail.down.store(false, Ordering::SeqCst);
    *there.cluster.0.lock().unwrap() = vec![led(1, 1, Some(lacking(&[], &[])))];
    assert_eq!(
        ask("it burnt").await.unwrap_err().code(),
        Code::FailedPrecondition
    );
    there.drains(false).await;
    assert_eq!(
        ask("it burnt").await.unwrap_err().code(),
        Code::FailedPrecondition
    );
    assert_eq!(there.admin.list().await.unwrap(), []);
    assert_eq!(there.records(), 0);
}

/// A node that gets the control plane's state by snapshot knows the requests too.
#[tokio::test]
async fn a_request_is_in_the_snapshot() {
    use crate::cluster_control::state_machine::ControlStateMachine;
    use openraft::storage::{RaftSnapshotBuilder as _, RaftStateMachine as _};

    let mut leader = ControlStateMachine::new();
    let node = NodeId(DEAD);
    let request = ForcedRequest {
        node,
        reason: "its board is burnt".into(),
        proposer: "CN=ada".into(),
        at_ms: 1,
        shards: [(shard(1), lacking(&[2], &[]))].into(),
        beyond_help: BTreeSet::new(),
    };
    for cmd in [
        ControlCommand::SetNodeDraining {
            node_id: node,
            draining: true,
        },
        ControlCommand::ProposeForcedRemoval { request },
    ] {
        leader.apply_for_tests(&cmd).await;
    }
    let asked = leader.forced_removals().await;
    assert_eq!(asked.len(), 1);
    let snap = leader.build_snapshot().await.unwrap();
    let mut other = ControlStateMachine::new();
    let installed = other.install_snapshot(&snap.meta, snap.snapshot);
    installed.await.unwrap();
    assert_eq!(other.forced_removals().await, asked);
}

/// I-A7: a shard's removal begins only when the shard's audit log has it, with both admins,
/// and only while the request holds.
#[tokio::test]
async fn a_shard_records_its_removal_before_it() {
    let there = There::start().await;
    let made = there.propose("CN=ada").await.unwrap();
    let audit = Arc::new(kiseki_audit::store::AuditLog::new());
    let admin = Arc::new(there.admin);
    let word = |removal: ForcedRemoval| {
        let (registry, audit) = (Arc::clone(&admin.registry), Arc::clone(&audit) as _);
        let tenant = Some(OrgId(Uuid::from_u128(5)));
        let shard = ShardId(shard(1));
        Word::new(
            registry,
            Arc::clone(&admin),
            audit,
            1,
            removal,
            shard,
            tenant,
        )
    };
    let current = async || admin.control.state().forced_removals().await[0].clone();
    let of = |tenant| {
        let all = audit.query(&kiseki_audit::AuditQuery {
            tenant_id: tenant,
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 100,
            event_type: None,
        });
        let texts = all.into_iter().map(|e| e.description.to_string());
        texts.collect::<Vec<_>>()
    };
    let texts = || of(None);
    let tenants = || of(Some(OrgId(Uuid::from_u128(5))));

    let lost = missing(&lacking(&[2], &[]));
    let early = word(current().await);
    assert_eq!(early.shown(), Some(lost.clone()));
    assert!(!early.begins(&lost).await, "nobody has approved it");
    early.ended(&Ok(())).await;
    let [out] = &texts()[..] else {
        panic!("{:?}", texts())
    };
    assert!(out.ends_with("applied, without a loss"), "{out}");
    let refused = Err(NotForced::NotApproved);
    early.ended(&refused).await;
    assert_eq!(texts().len(), 1, "nothing had begun");

    let yes = pb::AnswerForcedRemovalRequest {
        number: made.number,
        approve: true,
    };
    admin.answer("CN=bob".into(), yes).await.unwrap();
    let approved = word(current().await);
    assert!(approved.begins(&lost).await);
    let begun = &texts()[1];
    for part in [
        "voter 3",
        "CN=ada",
        "CN=bob",
        "its board is burnt",
        "requested",
        "{2}",
    ] {
        assert!(begun.contains(part), "{part}: {begun}");
    }
    approved.ended(&refused).await;
    assert!(texts()[2].contains("nothing was given up"), "{:?}", texts());
    let half = Err(NotForced::HalfDone(LogError::Unavailable));
    approved.ended(&half).await;
    assert!(texts()[3].contains("writes may be lost"), "{:?}", texts());
    approved.ended(&Ok(())).await;
    assert!(texts()[4].ends_with("applied"), "{:?}", texts());

    // The tenant learns what happens to its shard, and not who said what about it.
    let told = tenants();
    assert_eq!(told.len(), 5);
    assert!(told[3].ends_with("writes may be lost"), "{told:?}");
    for part in ["ada", "bob", "burnt", "voter 3"] {
        assert!(
            told.iter().all(|text| !text.contains(part)),
            "{part}: {told:?}"
        );
    }
    assert!(approved.holds().await);
    let no = pb::AnswerForcedRemovalRequest {
        number: made.number,
        approve: false,
    };
    admin.answer("CN=cleo".into(), no).await.unwrap();
    assert!(!approved.holds().await, "it was taken back");
}
