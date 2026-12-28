//! @lemma I-Acc7, I-Acc5, I-A7. Owner, group and mode are a view of a file's rights list,
//! and whoever may change that list changes it by an entry of the log. ADR-059 D5, D7, D10.
#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use kiseki_common::ids::CompositionId;
use kiseki_common::rights::{view, AppliesTo, Entry, Requester, Right, Rights, Source, Who};
use kiseki_composition::naming::NameKeySource as _;
use kiseki_composition::node::{NameCondition, NodeCreate, NodeKind};
use kiseki_composition::rights::SealedRecord;
use kiseki_control::control_audit::{
    AuditPhase, ControlAuditAction, ControlAuditRecorder, FileRightsChange,
};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs_ops::{NfsAttrs, NfsContext};
use kiseki_gateway::ops::{FileList, FileRef, GatewayOps as _, NewRights, RightsChange};
use lists::{
    anybody_does_everything, entry, makes, mkdir, person, put, who, Cluster, Kept, ALL_OF_IT,
    BELOW, FILES, NS, TENANT,
};

type Phase = (ControlAuditAction, AuditPhase);

/// The audit log.
#[derive(Default)]
struct Trail {
    seen: Mutex<Vec<Phase>>,
    /// It takes nothing.
    closed: AtomicBool,
    /// It takes this long for each.
    slow: Mutex<Duration>,
}

#[async_trait::async_trait]
impl ControlAuditRecorder for Trail {
    async fn commit(
        &self,
        _: &str,
        action: &ControlAuditAction,
        phase: &AuditPhase,
    ) -> Result<(), tonic::Status> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(tonic::Status::unavailable("no quorum"));
        }
        let slow = *self.slow.lock().unwrap();
        if !slow.is_zero() {
            tokio::time::sleep(slow).await;
        }
        let record = (action.clone(), phase.clone());
        self.seen.lock().unwrap().push(record);
        Ok(())
    }
}

impl Trail {
    fn phases(&self) -> Vec<AuditPhase> {
        let seen = std::mem::take(&mut *self.seen.lock().unwrap());
        seen.into_iter().map(|(_, phase)| phase).collect()
    }
}

struct Files {
    cluster: Cluster,
    gw: Arc<InMemoryGateway>,
    rights: Arc<Kept>,
    trail: Arc<Trail>,
}

fn lets(whom: Who, rights: &[Right], applies_to: AppliesTo) -> Entry {
    Entry {
        rights: Rights::of(rights),
        ..entry(whom, Right::Read, applies_to)
    }
}

/// A namespace with this list, where Alice may make things and everybody comes through.
fn files(mut list: Vec<Entry>) -> Files {
    list.push(makes("alice"));
    list.push(lets(Who::Anyone, &[Right::Pass], ALL_OF_IT));
    let cluster = Cluster::new();
    let rights = Kept::stored(list);
    let trail = Arc::new(Trail::default());
    let gw = Arc::new(cluster.live(&rights));
    gw.set_rights_records(Arc::clone(&trail) as _);
    Files {
        cluster,
        gw,
        rights,
        trail,
    }
}

impl Files {
    async fn set(&self, by: &Requester, name: &str, new: NewRights) -> Result<(), GatewayError> {
        let which = FileRef::Name(name);
        let made = self.gw.change_file_rights(by, NS, which, new, None);
        assert_eq!(made.await?, RightsChange::Made);
        Ok(())
    }

    async fn chmod(&self, by: &str, name: &str, mode: u32) -> Result<(), GatewayError> {
        self.set(&person(by), name, NewRights::Mode(mode)).await
    }

    async fn list(&self, by: &str, name: &str) -> Result<Option<FileList>, GatewayError> {
        let which = FileRef::Name(name);
        self.gw.file_list(&person(by), NS, which).await
    }

    /// What `stat` shows.
    async fn stat(&self, by: &str, name: &str) -> NfsAttrs {
        // As a request of a client does first.
        self.gw.posix_read_floor(NS).await.unwrap();
        let gateway = NfsGateway::new(Arc::clone(&self.gw));
        let there = NfsContext::new(gateway, person(by), NS);
        there.lookup_by_name(name).await.unwrap().unwrap().1
    }

    async fn reads(&self, by: &str, name: &str) -> bool {
        self.gw.posix_read_floor(NS).await.unwrap();
        let gateway = NfsGateway::new(Arc::clone(&self.gw));
        let there = NfsContext::new(gateway, person(by), NS);
        let Ok(Some((fh, _))) = there.lookup_by_name(name).await else {
            return false;
        };
        there.read(&fh, 0, 99).await.is_ok()
    }
}

#[allow(clippy::needless_pass_by_value)] // It is what the call answers
fn denied<T>(answer: Result<T, GatewayError>) {
    let why = answer.err().expect("an answer to somebody without a right");
    assert!(matches!(why, GatewayError::AccessDenied), "{why:?}");
}

#[allow(clippy::needless_pass_by_value)] // As above
fn unsupported<T>(answer: Result<T, GatewayError>) {
    let why = answer.err().expect("something that this server cannot do");
    assert!(
        matches!(why, GatewayError::OperationNotSupported(_)),
        "{why:?}"
    );
}

fn everybody_reads() -> Entry {
    lets(Who::Every, &[Right::Read, Right::List], BELOW)
}

#[tokio::test]
async fn a_mode_decides_who_reads() {
    let there = files(vec![everybody_reads()]);
    put(&there.gw, &person("alice"), "f").await;
    let before = there.stat("bob", "f").await;
    assert_eq!(before.mode, 0o644);
    assert_eq!(before.view.unwrap().owner, Some(who("alice")));
    assert!(there.reads("bob", "f").await);

    there.chmod("alice", "f", 0o600).await.unwrap();
    assert!(!there.reads("bob", "f").await);
    assert!(there.reads("alice", "f").await);
    let after = there.stat("alice", "f").await;
    assert_eq!(after.mode, 0o600);
    assert_eq!(after.version, before.version, "its content is the same");
    assert_ne!(after.change, before.change, "an NFS client looks again");

    there.chmod("alice", "f", 0o644).await.unwrap();
    assert!(there.reads("bob", "f").await);
}

/// Another node, which has not seen the change, does not go by the old list.
#[tokio::test]
async fn another_node_goes_by_it_at_once() {
    let there = files(vec![everybody_reads()]);
    put(&there.gw, &person("alice"), "f").await;
    there.chmod("alice", "f", 0o600).await.unwrap();
    let other = there.cluster.live(&there.rights);
    let alice = person("alice");
    let list = other.file_list(&alice, NS, FileRef::Name("f"));
    let list = list.await.unwrap().unwrap().list;
    let gives = |e: &Entry| e.allow && e.who != who("alice");
    assert!(!list.iter().any(gives), "{list:?}");
}

#[tokio::test]
async fn only_whoever_has_the_right_changes_it() {
    let there = files(vec![
        everybody_reads(),
        lets(who("bob"), &[Right::Write, Right::Delete], FILES),
        lets(who("carol"), &[Right::ChangeRights], FILES),
    ]);
    put(&there.gw, &person("alice"), "f").await;
    let list = there.list("alice", "f").await.unwrap().unwrap();
    let nobody = Requester::unidentified(TENANT);
    let new = || {
        let open = NewRights::List {
            list: vec![anybody_does_everything()],
            seen: list.change,
        };
        let bob = person("bob").identity().unwrap().clone();
        let (issuer, name) = ("https://login.example".into(), "bobs".into());
        let group = NewRights::Group { issuer, name };
        [open, NewRights::Mode(0o777), NewRights::Owner(bob), group]
    };
    for whom in [person("bob"), nobody] {
        for new in new() {
            let answer = there.set(&whom, "f", new).await;
            assert!(matches!(
                answer,
                Err(GatewayError::AccessDenied | GatewayError::NotFound(_))
            ));
        }
    }
    assert_eq!(there.trail.phases(), Vec::new(), "nothing was changed");
    assert_eq!(there.list("alice", "f").await.unwrap().unwrap(), list);
    // Whom the list gives the right, and the tenant's admin, who has it by office.
    there.chmod("carol", "f", 0o640).await.unwrap();
    // Whoever may read a file sees its list, and nobody else.
    assert!(!matches!(there.list("bob", "f").await, Ok(Some(_))));
    let admin = person("root").identity().unwrap().clone();
    let admin = Requester::tenant_admin(TENANT, admin);
    let mode = NewRights::Mode(0o600);
    there.set(&admin, "f", mode).await.unwrap();
    let gone = there.chmod("carol", "f", 0o644).await;
    assert!(matches!(gone, Err(GatewayError::NotFound(_))), "{gone:?}");
}

/// `chown`: the owner before has nothing more to say.
#[tokio::test]
async fn a_file_is_given_away() {
    let there = files(vec![everybody_reads()]);
    put(&there.gw, &person("alice"), "f").await;
    let bob = NewRights::Owner(person("bob").identity().unwrap().clone());
    there.set(&person("alice"), "f", bob).await.unwrap();
    let view = there.stat("bob", "f").await.view.unwrap();
    assert_eq!(view.owner, Some(who("bob")));
    denied(there.chmod("alice", "f", 0o600).await);
    there.chmod("bob", "f", 0o600).await.unwrap();
    assert!(!there.reads("alice", "f").await);
    let (issuer, name) = ("https://login.example".to_owned(), "team".to_owned());
    let team = Who::Group {
        issuer: issuer.clone(),
        name: name.clone(),
    };
    let new = NewRights::Group { issuer, name };
    there.set(&person("bob"), "f", new).await.unwrap();
    assert_eq!(there.stat("bob", "f").await.view.unwrap().group, Some(team));
}

/// Whoever sets a list has seen the one it replaces.
#[tokio::test]
async fn a_list_replaces_the_one_that_was_seen() {
    let there = files(vec![everybody_reads()]);
    put(&there.gw, &person("alice"), "f").await;
    let seen = there.list("alice", "f").await.unwrap().unwrap();
    assert!(seen.change.is_some() && !seen.directory);
    there.chmod("alice", "f", 0o600).await.unwrap();
    there.trail.phases();
    let list = |seen: &FileList| NewRights::List {
        list: seen.list.clone(),
        seen: seen.change,
    };
    let answer = there.set(&person("alice"), "f", list(&seen)).await;
    assert!(matches!(answer, Err(GatewayError::RightsChanged)));
    let phases = there.trail.phases();
    assert!(
        matches!(phases[..], [AuditPhase::Requested, AuditPhase::Refused(_)]),
        "{phases:?}"
    );
    assert!(!there.reads("bob", "f").await);
    let now = there.list("alice", "f").await.unwrap().unwrap();
    let back = NewRights::List {
        list: seen.list.clone(),
        seen: now.change,
    };
    there.set(&person("alice"), "f", back).await.unwrap();
    assert!(there.reads("bob", "f").await);
    let nameless = vec![entry(who(""), Right::Read, AppliesTo::ITSELF)];
    let now = there.list("alice", "f").await.unwrap().unwrap().change;
    let new = NewRights::List {
        list: nameless,
        seen: now,
    };
    let answer = there.set(&person("alice"), "f", new).await;
    assert!(matches!(answer, Err(GatewayError::InvalidArgument(_))));
}

/// Two that change it at the same time: each works on what the other left.
#[tokio::test]
async fn no_change_is_lost() {
    let there = files(vec![everybody_reads()]);
    put(&there.gw, &person("alice"), "f").await;
    let other = there.cluster.live(&there.rights);
    other.set_rights_records(Arc::clone(&there.trail) as _);
    let alice = person("alice");
    let (issuer, name) = ("https://login.example".to_owned(), "team".to_owned());
    for round in 0..10 {
        let mode = if round % 2 == 0 { 0o600 } else { 0o640 };
        let name = format!("{name}{round}");
        let group = NewRights::Group {
            issuer: issuer.clone(),
            name: name.clone(),
        };
        let which = FileRef::Name("f");
        let (a, b) = tokio::join!(
            there.gw.change_file_rights(&alice, NS, which, group, None),
            other.change_file_rights(&alice, NS, which, NewRights::Mode(mode), None),
        );
        a.unwrap();
        b.unwrap();
        let now = there.stat("alice", "f").await;
        assert_eq!(now.mode, mode, "round {round}");
        let named =
            matches!(now.view.unwrap().group, Some(Who::Group { name: n, .. }) if n == name);
        assert!(named, "round {round}");
    }
}

/// It is on record before it is made, with who did it, which only the tenant can read. If
/// it cannot be recorded, it is not made.
#[tokio::test]
async fn it_is_on_record_first() {
    let there = files(vec![everybody_reads()]);
    let alice = person("alice");
    let id = there.gw.create_node(
        &alice,
        NS,
        "f",
        NodeCreate {
            condition: NameCondition::Absent,
            ..NodeCreate::default()
        },
    );
    let id: CompositionId = id.await.unwrap();
    there.trail.closed.store(true, Ordering::Relaxed);
    let answer = there.chmod("alice", "f", 0o600).await;
    assert!(matches!(answer, Err(GatewayError::ServiceUnavailable(_))));
    assert_eq!(there.stat("alice", "f").await.mode, 0o644);

    there.trail.closed.store(false, Ordering::Relaxed);
    there.chmod("alice", "f", 0o600).await.unwrap();
    let seen = std::mem::take(&mut *there.trail.seen.lock().unwrap());
    let [(action, AuditPhase::Requested), (done, AuditPhase::Applied)] = &seen[..] else {
        panic!("{seen:?}");
    };
    assert_eq!(action, done);
    let ControlAuditAction::ChangeFileRights {
        tenant,
        namespace,
        file,
        what,
        by,
    } = action
    else {
        panic!("{action:?}");
    };
    let of = (*tenant, *namespace, *file, *what);
    assert_eq!(of, (TENANT, NS, id, FileRightsChange::Mode));
    let sealed = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, by).unwrap();
    let sealed: SealedRecord = postcard::from_bytes(&sealed).unwrap();
    let key = hydrate::tenant_keys().name_key(TENANT).await.unwrap();
    let who = sealed.open_whoever(TENANT, key.as_ref()).unwrap();
    assert_eq!(who.1, "alice");

    // The same mode again changes nothing.
    there.chmod("alice", "f", 0o600).await.unwrap();
    assert_eq!(there.trail.phases(), Vec::new());

    // A gateway without an audit log makes no change.
    let other = there.cluster.live(&there.rights);
    let new = NewRights::Mode(0o644);
    let answer = other.change_file_rights(&alice, NS, FileRef::Name("f"), new, None);
    assert!(matches!(
        answer.await,
        Err(GatewayError::ServiceUnavailable(_))
    ));
}

/// A client that goes away leaves no change without an outcome.
#[tokio::test]
async fn one_given_up_has_an_outcome_on_record() {
    let there = files(vec![everybody_reads()]);
    put(&there.gw, &person("alice"), "f").await;
    // The log takes it, and the node does not get to see that.
    let behind = there.cluster.node();
    there.cluster.catch_up(&behind).await;
    behind.set_rights_source(Arc::clone(&there.rights) as _);
    behind.set_rights_records(Arc::clone(&there.trail) as _);
    let alice = person("alice");
    let mode = NewRights::Mode(0o600);
    let change = behind.change_file_rights(&alice, NS, FileRef::Name("f"), mode, None);
    let given_up = tokio::time::timeout(Duration::from_millis(300), change).await;
    assert!(given_up.is_err());
    for _ in 0..500 {
        let seen = there.trail.seen.lock().unwrap().clone();
        if let [(_, AuditPhase::Requested), (_, AuditPhase::Refused(why))] = &seen[..] {
            assert!(why.contains("may still take effect"), "{why}");
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{:?}", there.trail.seen.lock().unwrap());
}

/// Also if it goes away while the log is still taking that it asked.
#[tokio::test]
async fn one_given_up_while_it_is_recorded_has_an_outcome_too() {
    let there = files(vec![everybody_reads()]);
    put(&there.gw, &person("alice"), "f").await;
    *there.trail.slow.lock().unwrap() = Duration::from_millis(200);
    let change = there.chmod("alice", "f", 0o600);
    let given_up = tokio::time::timeout(Duration::from_millis(50), change).await;
    assert!(given_up.is_err());
    for _ in 0..500 {
        let seen = there.trail.seen.lock().unwrap().len();
        if seen == 2 {
            let phases = there.trail.phases();
            assert!(
                matches!(phases[..], [AuditPhase::Requested, AuditPhase::Refused(_)]),
                "{phases:?}"
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{:?}", there.trail.seen.lock().unwrap());
}

/// A request that had no answer is sent again. What it did is its answer, also where whoever
/// asked has no right left. To anybody else, and for another request, it is not.
#[tokio::test]
async fn a_request_sent_again_is_told_what_it_did() {
    let there = files(vec![]);
    put(&there.gw, &person("alice"), "f").await;
    let to_bob = || NewRights::Owner(person("bob").identity().unwrap().clone());
    let ask = |request: u8| {
        let (gw, new) = (Arc::clone(&there.gw), to_bob());
        async move {
            let which = FileRef::Name("f");
            gw.change_file_rights(&person("alice"), NS, which, new, Some([request; 8]))
                .await
        }
    };
    assert_eq!(ask(1).await.unwrap(), RightsChange::Made);
    assert_eq!(
        there.trail.phases(),
        [AuditPhase::Requested, AuditPhase::Applied]
    );
    assert_eq!(ask(1).await.unwrap(), RightsChange::MadeBefore);
    // She is not told that it is there.
    let gone = |answer| matches!(answer, Err(GatewayError::NotFound(_)));
    assert!(gone(ask(2).await));
    assert_eq!(there.trail.phases(), Vec::new(), "it is made once");
    // Somebody else has changed it since: what became of the first is not known any more.
    there.chmod("bob", "f", 0o644).await.unwrap();
    denied(ask(1).await);
}

/// Whom the list denies something does not become its owner or its group, and is not made one
/// by a mode: the file would be nobody's, or the next mode would let them in.
#[tokio::test]
async fn whom_the_list_denies_it_is_not_given_to() {
    let no = |who, right| Entry {
        allow: false,
        ..lets(who, &[right], FILES)
    };
    let bob = Who::Identity {
        issuer: "https://login.example".into(),
        subject: "bob".into(),
    };
    let team = Who::Group {
        issuer: "https://login.example".into(),
        name: "team".into(),
    };
    let there = files(vec![everybody_reads()]);
    put(&there.gw, &person("alice"), "f").await;
    let list = there.list("alice", "f").await.unwrap().unwrap();
    let mut shut = vec![no(bob, Right::ChangeRights), no(team, Right::Read)];
    for entry in &mut shut {
        entry.applies_to = AppliesTo::ITSELF;
    }
    shut.extend(list.list);
    let new = NewRights::List {
        list: shut,
        seen: list.change,
    };
    there.set(&person("alice"), "f", new).await.unwrap();
    let owner = NewRights::Owner(person("bob").identity().unwrap().clone());
    let group = NewRights::Group {
        issuer: "https://login.example".into(),
        name: "team".into(),
    };
    for new in [owner, group] {
        let answer = there.set(&person("alice"), "f", new).await;
        assert!(matches!(answer, Err(GatewayError::InvalidArgument(_))));
    }
}

/// Their provider writes everybody in lower case. Whoever enters `Bob` means `bob`, and
/// nobody would ever be asked about that. What was there before stays.
#[tokio::test]
async fn nobody_is_named_otherwise_than_by_their_provider() {
    let there = files(vec![
        everybody_reads(),
        lets(who("Carol"), &[Right::Write], ALL_OF_IT),
    ]);
    put(&there.gw, &person("alice"), "f").await;
    let seen = there.list("alice", "f").await.unwrap().unwrap();
    assert!(seen.list.iter().any(|entry| entry.who == who("Carol")));
    let with = |name: &str| NewRights::List {
        list: [
            &seen.list[..],
            &[entry(who(name), Right::Write, AppliesTo::ITSELF)],
        ]
        .concat(),
        seen: seen.change,
    };
    let owner = NewRights::Owner(person("Bob").identity().unwrap().clone());
    // Who denies Carol something now means `carol`, whatever is there for Carol.
    let mut denies = with("Carol");
    if let NewRights::List { list, .. } = &mut denies {
        list.last_mut().unwrap().allow = false;
    }
    for new in [with("Bob"), denies, owner] {
        let answer = there.set(&person("alice"), "f", new).await;
        let refused = matches!(answer, Err(GatewayError::InvalidArgument(_)));
        assert!(refused, "{answer:?}");
    }
    let answer = there.set(&person("alice"), "f", with("later")).await;
    let later = matches!(answer, Err(GatewayError::ServiceUnavailable(_)));
    assert!(later, "{answer:?}");
    there.set(&person("alice"), "f", with("bob")).await.unwrap();
    let (issuer, name) = ("https://login.example".to_owned(), "Team".to_owned());
    let group = NewRights::Group { issuer, name };
    there.set(&person("alice"), "f", group).await.unwrap();
    there.chmod("alice", "f", 0o640).await.unwrap();
}

/// `I-Acc10`. The tenant's admin sets rights by office. A mode needs an owner, and they do
/// not become that: it would let them read.
#[tokio::test]
async fn the_admin_does_not_become_the_owner() {
    let there = files(vec![everybody_reads()]);
    let admin = person("root").identity().unwrap().clone();
    let admin = Requester::tenant_admin(TENANT, admin);
    let nobody = Requester::unidentified(TENANT);
    let open = vec![anybody_does_everything()];
    there.rights.set(Some((open, Source::Development)));
    put(&there.gw, &nobody, "f").await;
    unsupported(there.set(&admin, "f", NewRights::Mode(0o600)).await);
    let shown = there.stat("bob", "f").await.mode;
    there
        .set(&admin, "f", NewRights::Mode(shown))
        .await
        .unwrap();
    assert_eq!(there.trail.phases(), Vec::new());
}

/// A bucket's own list is set elsewhere, and programs set the mode that it shows.
#[tokio::test]
async fn the_mode_that_a_bucket_shows_can_be_set() {
    let all = Entry {
        rights: Rights::ALL,
        ..entry(who("alice"), Right::Read, ALL_OF_IT)
    };
    let there = files(vec![all]);
    let alice = person("alice");
    let list = there.gw.file_list(&alice, NS, FileRef::Name("")).await;
    let shown = view::mode(&list.unwrap().unwrap().list, true);
    there.set(&alice, "", NewRights::Mode(shown)).await.unwrap();
    unsupported(there.set(&alice, "", NewRights::Mode(shown ^ 0o7)).await);
}

/// A server of one node keeps no lists, and a bucket's is set elsewhere. What is there
/// already can be set: programs do.
#[tokio::test]
async fn what_has_no_list_of_its_own_is_not_changed() {
    let there = files(vec![everybody_reads()]);
    let admin = person("root").identity().unwrap().clone();
    let admin = Requester::tenant_admin(TENANT, admin);
    let root = there.set(&admin, "", NewRights::Mode(0o700)).await;
    unsupported(root);
    // In a development cluster everybody does everything, and nobody is anybody.
    let open = vec![anybody_does_everything()];
    for source in [Source::Development, Source::OneNode] {
        there.rights.set(Some((open.clone(), source)));
        let nobody = Requester::unidentified(TENANT);
        let name = format!("{source:?}");
        put(&there.gw, &nobody, &name).await;
        let shown = there.stat("bob", &name).await.mode;
        assert_eq!(shown, 0o666);
        let same = NewRights::Mode(0o666);
        there.set(&nobody, &name, same).await.unwrap();
        let other = there.set(&nobody, &name, NewRights::Mode(0o600));
        unsupported(other.await);
    }
    assert_eq!(there.trail.phases(), Vec::new());
    // Somebody who may change it becomes the owner that a mode needs.
    there.rights.set(Some((open, Source::Development)));
    there.chmod("bob", "Development", 0o600).await.unwrap();
    assert!(there.reads("bob", "Development").await);
    assert!(!there.reads("carol", "Development").await);
}

/// What is made with a mode that opens it to nobody else is its maker's alone. Any other
/// leaves what the directory hands down.
#[tokio::test]
async fn a_mode_at_its_creation_closes_and_does_not_open() {
    let there = files(vec![lets(who("bob"), &[Right::Read, Right::Pass], BELOW)]);
    let make = |name: &'static str, kind, mode| {
        let node = NodeCreate {
            kind,
            condition: NameCondition::Absent,
            mode,
            ..NodeCreate::default()
        };
        let gw = Arc::clone(&there.gw);
        async move { gw.create_node(&person("alice"), NS, name, node).await }
    };
    for (name, mode, bobs) in [
        ("none", None, true),
        ("usual", Some(0o644), true),
        ("open", Some(0o666), true),
        ("closed", Some(0o600), false),
        ("shut", Some(0), false),
    ] {
        make(name, NodeKind::File, mode).await.unwrap();
        assert_eq!(there.reads("bob", name).await, bobs, "{name}");
        assert!(!there.reads("carol", name).await, "{name}");
        there.chmod("alice", name, 0o600).await.unwrap();
    }
    // Bob is named there. Everybody else is not.
    let named = lets(who("bob"), &[Right::Read, Right::Pass], BELOW);
    let list = vec![
        everybody_reads(),
        named,
        makes("alice"),
        lets(Who::Anyone, &[Right::Pass], ALL_OF_IT),
    ];
    there.rights.set(Some((list, Source::Stored)));
    make("all", NodeKind::File, Some(0o644)).await.unwrap();
    make("some", NodeKind::File, Some(0o640)).await.unwrap();
    assert!(there.reads("carol", "all").await);
    assert!(!there.reads("carol", "some").await);
    assert!(there.reads("bob", "some").await);
    make("d", NodeKind::Directory, Some(0o700)).await.unwrap();
    put(&there.gw, &person("alice"), "d/f").await;
    assert!(!there.reads("bob", "d/f").await);
    mkdir(&there.gw, &person("alice"), "open-dir").await;
    assert_eq!(there.stat("alice", "open-dir").await.mode & 0o700, 0o700);
}
