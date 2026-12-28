//! @lemma I-Acc4, I-Acc5, I-A7. The leader changes a policy for whom the rights let, and for
//! nobody else (ADR-059 D9, D10).

use std::sync::{Mutex, OnceLock};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use kiseki_common::ids::SequenceNumber;
use kiseki_common::rights::{AppliesTo, Entry, Right, Rights, Who};
use kiseki_composition::rights::{JudgedBy, SealedRecord};
use kiseki_control::control_audit::AuditPhase;
use kiseki_control::rights::RightsRegistry as _;
use kiseki_gateway::mem_gateway::rights::SeenNow;

use super::super::access_keys::tests::OTHER;
use super::super::bootstrap_namespace;
use super::super::rights::tests::{admin, TENANT};
use super::*;

const ISSUER: &str = "https://idp.example";

fn person(subject: &str) -> Requester {
    let identity = Identity {
        issuer: ISSUER.into(),
        subject: subject.into(),
        groups: vec!["staff".into()].into(),
    };
    Requester::identified(TENANT, identity)
}

/// Alice may change the rights.
fn hers() -> Vec<Entry> {
    vec![Entry {
        who: Who::Identity {
            issuer: ISSUER.into(),
            subject: "alice".into(),
        },
        allow: true,
        rights: Rights::of(&[Right::ChangeRights, Right::Read]),
        applies_to: AppliesTo::ITSELF,
    }]
}

/// What `principal` may do in "trials", over all of it.
fn text(principal: &str, action: &str) -> String {
    format!(
        r#"{{"Statement":{{"Effect":"Allow","Principal":{{"Kiseki":"{principal}"}},
        "Action":"{action}","Resource":["arn:aws:s3:::trials","arn:aws:s3:::trials/*"]}}}}"#
    )
}

#[derive(Default)]
struct Trail(Mutex<Vec<(String, ControlAuditAction, AuditPhase)>>);

#[tonic::async_trait]
impl ControlAuditRecorder for Trail {
    async fn commit(
        &self,
        actor: &str,
        action: &ControlAuditAction,
        phase: &AuditPhase,
    ) -> Result<(), Status> {
        let seen = (actor.to_owned(), action.clone(), phase.clone());
        self.0.lock().unwrap().push(seen);
        Ok(())
    }
}

struct Leader {
    admin: Arc<RightsAdmin>,
    changes: PolicyChanges,
    trail: Arc<Trail>,
}

const NS: fn() -> NamespaceId = bootstrap_namespace;

impl Leader {
    /// The bootstrap tenant's namespace has the list [`hers`].
    async fn start() -> Self {
        Self::of(admin(&Arc::default(), None).await).await
    }

    async fn of(admin: RightsAdmin) -> Self {
        let admin = Arc::new(admin);
        let set = admin.set_namespace(TENANT, NS(), hers(), None).await;
        set.expect("set");
        let trail = Arc::new(Trail::default());
        let changes = PolicyChanges::new(&admin, Arc::clone(&trail) as _);
        Self {
            admin,
            changes,
            trail,
        }
    }

    async fn set(&self, who: &Requester, text: Option<&str>) -> Result<(), GatewayError> {
        let bucket = "trials";
        let asked = AskedPolicy {
            bucket,
            text,
            may_lock_out: false,
        };
        self.changes.change(who, NS(), asked).await
    }

    async fn policy(&self) -> Option<kiseki_common::rights::Policy> {
        let set = self.admin.policy(TENANT, NS()).await.unwrap();
        set.unwrap().what
    }

    fn recorded(&self) -> Vec<(String, ControlAuditAction, AuditPhase)> {
        std::mem::take(&mut *self.trail.0.lock().unwrap())
    }
}

fn denied(answer: &Result<(), GatewayError>) {
    assert!(
        matches!(answer, Err(GatewayError::AccessDenied)),
        "{answer:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_the_list_lets_changes_the_policy_and_is_on_record() {
    let leader = Leader::start().await;
    let alice = person("alice");
    let open = text("every", "*");
    leader.set(&alice, Some(&open)).await.unwrap();
    let read = policy_text::read(&open, "trials").unwrap();
    assert_eq!(leader.policy().await, Some(read));
    let list = leader.admin.namespace(TENANT, NS()).await.unwrap().0;
    assert_eq!(list.unwrap().what, hers());

    let seen = leader.recorded();
    let phases: Vec<_> = seen.iter().map(|(_, _, phase)| phase.clone()).collect();
    assert_eq!(phases, [AuditPhase::Requested, AuditPhase::Applied]);
    let (actor, action, _) = seen[0].clone();
    assert_eq!(actor, "gateway of node 1");
    let ControlAuditAction::ChangePolicy {
        tenant,
        namespace,
        remove,
        by,
    } = action
    else {
        panic!("{action:?}");
    };
    assert_eq!((tenant, namespace, remove), (TENANT, NS(), false));
    // The operator reads the log too. The tenant can tell who it was.
    let by = by.expect("who it was");
    assert!(!by.contains("alice"), "{by}");
    let sealed = STANDARD.decode(by).unwrap();
    let sealed: SealedRecord = postcard::from_bytes(&sealed).unwrap();
    let key = leader.admin.name_key(TENANT).await.unwrap();
    let who = sealed.open_whoever(TENANT, key.as_ref()).unwrap();
    assert_eq!(who, (ISSUER.to_owned(), "alice".to_owned()));
    sealed.open_whoever(OTHER, key.as_ref()).unwrap_err();

    // Without one to remove there is nothing to do, and nothing to record.
    for records in [2, 0] {
        leader.set(&alice, None).await.unwrap();
        assert_eq!(leader.policy().await, None);
        assert_eq!(leader.recorded().len(), records);
    }
}

/// The policy in force is asked too: one that keeps Alice from changing rights keeps her
/// from lifting it.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_else_changes_a_policy() {
    let leader = Leader::start().await;
    let open = text("every", "*");
    let nobody = Requester::unidentified(TENANT);
    for who in [&person("bob"), &nobody] {
        denied(&leader.set(who, Some(&open)).await);
        denied(&leader.set(who, None).await);
    }
    assert_eq!(leader.policy().await, None);

    let reads = policy_text::read(&text("every", "s3:GetObject"), "trials").unwrap();
    let set = leader
        .admin
        .set_policy(TENANT, NS(), Some(reads.clone()), None);
    set.await.unwrap();
    for policy in [Some(open.as_str()), None] {
        denied(&leader.set(&person("alice"), policy).await);
    }
    assert_eq!(leader.policy().await, Some(reads));
    assert_eq!(leader.recorded(), Vec::new());
}

/// Takes Alice's rights away once, while a change of hers is being made.
#[derive(Default)]
struct TakenMeanwhile {
    admin: OnceLock<Weak<RightsAdmin>>,
    list: Mutex<Option<Vec<Entry>>>,
    /// The policy that the tenant's admin sets while she makes hers.
    policy: Mutex<Option<kiseki_common::rights::Policy>>,
}

#[tonic::async_trait]
impl SeenNow for TakenMeanwhile {
    async fn seen_now(&self, _: OrgId, _: NamespaceId) -> Result<JudgedBy, GatewayError> {
        let policy = self.policy.lock().unwrap().take();
        if policy.is_some() {
            let admin = self.admin.get().unwrap().upgrade().unwrap();
            let set = admin.set_policy(TENANT, NS(), policy, None).await;
            set.expect("set");
        }
        let list = self.list.lock().unwrap().take();
        if let Some(list) = list {
            let admin = self.admin.get().unwrap().upgrade().unwrap();
            let set = admin.set_namespace(TENANT, NS(), list, None).await;
            set.expect_err("without the change that it replaces");
            let change = admin.namespace(TENANT, NS()).await.unwrap().0;
            let change = change.unwrap();
            let (seen, kept) = (Some(change.change), change.what);
            assert_eq!(kept, hers());
            let set = admin.set_namespace(TENANT, NS(), Vec::new(), seen);
            set.await.expect("set");
        }
        Ok(JudgedBy::of([(
            kiseki_common::ids::ShardId(uuid::Uuid::from_u128(4)),
            SequenceNumber(9),
        )]))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_right_that_is_gone_when_the_change_is_made_does_not_count() {
    let taken = Arc::new(TakenMeanwhile::default());
    let mut admin = admin(&Arc::default(), None).await;
    admin.seen = Arc::clone(&taken) as _;
    let leader = Leader::of(admin).await;
    let _ = taken.admin.set(Arc::downgrade(&leader.admin));
    *taken.list.lock().unwrap() = Some(Vec::new());
    denied(
        &leader
            .set(&person("alice"), Some(&text("every", "*")))
            .await,
    );
    assert_eq!(leader.policy().await, None);
    let seen = leader.recorded();
    assert_eq!(seen.len(), 2);
    assert!(matches!(seen[1].2, AuditPhase::Refused(_)), "{seen:?}");
}

/// Nobody undoes what they did not know of.
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_that_came_meanwhile_stays() {
    let meanwhile = Arc::new(TakenMeanwhile::default());
    let mut admin = admin(&Arc::default(), None).await;
    admin.seen = Arc::clone(&meanwhile) as _;
    let leader = Leader::of(admin).await;
    let _ = meanwhile.admin.set(Arc::downgrade(&leader.admin));
    let alice = person("alice");
    leader.set(&alice, Some(&text("every", "*"))).await.unwrap();
    let theirs = r#"{"Id":"theirs","Statement":{"Effect":"Allow","Principal":"*","Action":"*",
        "Resource":["arn:aws:s3:::trials","arn:aws:s3:::trials/*"]}}"#;
    let theirs = policy_text::read(theirs, "trials").unwrap();
    *meanwhile.policy.lock().unwrap() = Some(theirs.clone());
    let told = leader.set(&alice, None).await.unwrap_err();
    assert!(
        matches!(told, GatewayError::ServiceUnavailable(_)),
        "{told:?}"
    );
    assert_eq!(leader.policy().await, Some(theirs));
}

/// The question as a node sends it for its client.
fn ask(who: Option<&str>, what: Option<What>) -> pb::ChangePolicyForRequest {
    pb::ChangePolicyForRequest {
        tenant_id: TENANT.0.to_string(),
        namespace_id: NS().0.to_string(),
        bucket: "trials".into(),
        what,
        asked_by: who.map(|subject| pb::AskingIdentity {
            issuer: ISSUER.into(),
            subject: subject.into(),
            groups: Vec::new(),
            groups_unknown: false,
        }),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn another_nodes_client_is_judged_the_same() {
    let leader = Leader::start().await;
    let open = || Some(What::Policy(text("every", "*")));
    for (who, outcome) in [
        (None, Outcome::NotAllowed),
        (Some("bob"), Outcome::NotAllowed),
        (Some("alice"), Outcome::Changed),
    ] {
        let told = leader
            .changes
            .asked(Some(3), ask(who, open()))
            .await
            .unwrap();
        assert_eq!(told, outcome, "{who:?}");
    }
    assert!(leader.policy().await.is_some());
    // It is that node's word that it was Alice.
    let seen = leader.recorded();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|(actor, ..)| actor == "gateway of node 3"));
    // The same again changes nothing, and takes no room in the log.
    let again = leader.changes.asked(Some(2), ask(Some("alice"), open()));
    assert_eq!(again.await.unwrap(), Outcome::Changed);
    assert_eq!(leader.recorded(), Vec::new());

    let whose = |tenant_id: &str| pb::ChangePolicyForRequest {
        tenant_id: tenant_id.into(),
        ..ask(Some("alice"), open())
    };
    for wrong in [
        ask(Some("alice"), None),
        ask(Some("alice"), Some(What::Remove(false))),
        ask(Some("alice"), Some(What::Policy("{}".into()))),
        whose("acme"),
    ] {
        let refused = leader.changes.asked(Some(3), wrong).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument, "{refused}");
    }
    let refused = leader
        .changes
        .asked(Some(3), whose(&OTHER.0.to_string()))
        .await;
    assert_eq!(refused.unwrap_err().code(), Code::NotFound);
    assert!(leader.policy().await.is_some());
}

/// A client is told "done" of nothing else.
#[test]
fn an_answer_that_says_nothing_is_not_yes() {
    answer(Ok(Outcome::Changed)).unwrap();
    denied(&answer(Ok(Outcome::NotAllowed)));
    // A node that the leader does not admit is no client without a right.
    for unsure in [
        Ok(Outcome::Unspecified),
        Err(Status::permission_denied("no voter")),
        Err(Status::unavailable("no leader")),
        Err(Status::failed_precondition("somebody else changed it")),
    ] {
        let told = answer(unsure).unwrap_err();
        assert!(
            matches!(told, GatewayError::ServiceUnavailable(_)),
            "{told:?}"
        );
    }
    let told = answer(Err(Status::invalid_argument("no policy"))).unwrap_err();
    assert!(matches!(told, GatewayError::InvalidArgument(_)));
}

#[test]
fn a_node_tells_the_leader_whether_the_groups_are_known() {
    for groups in [
        Groups::Unknown,
        Groups::Known(Vec::new()),
        Groups::Known(vec!["staff".into()]),
    ] {
        let who = Identity {
            issuer: "https://login.example".into(),
            subject: "alice".into(),
            groups,
        };
        assert_eq!(heard(said(&who)), who);
    }
}
