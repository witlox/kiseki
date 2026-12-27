//! @lemma I-Acc3, I-Acc5. Nobody removes, renames, makes or changes what they have no
//! right to, and no refusal tells of what they may not know. ADR-059 D6, D7.
#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::{AppliesTo, Entry, Requester, Right, Rights, Source, Who};
use kiseki_composition::node::{NameCondition, NamedChange, NodeCreate, NodeKind};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::rights::{MayMake, NamespaceNow, RightsSource, RightsUnavailable};
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs_ops::{CreateHow, FileHandle, NfsContext};
use kiseki_gateway::ops::{FileRef, GatewayOps as _, ReadSurface, Sends, Tells};
use lists::{
    entry, list_of, makes, mkdir, person, put, who, write, Cluster, Kept, ALL_OF_IT, BELOW, FILES,
    NS, TENANT,
};

type Nfs = NfsContext<Arc<InMemoryGateway>>;

fn lets(whom: Who, rights: &[Right], applies_to: AppliesTo) -> Entry {
    Entry {
        rights: Rights::of(rights),
        ..entry(whom, Right::Read, applies_to)
    }
}

fn through() -> Entry {
    lets(Who::Anyone, &[Right::Pass], ALL_OF_IT)
}

struct Files {
    cluster: Cluster,
    gw: Arc<InMemoryGateway>,
    rights: Arc<Kept>,
    alice: Nfs,
}

/// A namespace with this list, where Alice may make things.
fn files(mut list: Vec<Entry>) -> Files {
    list.push(makes("alice"));
    let cluster = Cluster::new();
    let rights = Kept::stored(list);
    let gw = Arc::new(cluster.live(&rights));
    let alice = NfsContext::new(NfsGateway::new(Arc::clone(&gw)), person("alice"), NS);
    Files {
        cluster,
        gw,
        rights,
        alice,
    }
}

impl Files {
    fn by(&self, name: &str) -> Nfs {
        self.alice.asked_by(person(name))
    }

    async fn file(&self, name: &str) -> FileHandle {
        put(&self.gw, &person("alice"), name).await;
        self.handle(name).await
    }

    async fn directory(&self, name: &str) -> FileHandle {
        mkdir(&self.gw, &person("alice"), name).await;
        self.handle(name).await
    }

    async fn handle(&self, name: &str) -> FileHandle {
        self.alice.lookup_by_name(name).await.unwrap().unwrap().0
    }

    async fn is_there(&self, name: &str) -> bool {
        self.id(name).await.is_some()
    }

    async fn id(&self, name: &str) -> Option<CompositionId> {
        let (which, own) = (FileRef::Name(name), Tells::Nothing);
        let alice = person("alice");
        let now = self.gw.file_now(&alice, NS, which, ReadSurface::Posix, own);
        now.await.unwrap().map(|now| now.file)
    }

    async fn content(&self, fh: &FileHandle) -> Vec<u8> {
        self.alice.read(fh, 0, 99).await.unwrap().data
    }
}

#[allow(clippy::needless_pass_by_value)] // It is what the call answers
fn missing<T>(answer: Result<T, GatewayError>) {
    let why = answer.err().expect("an answer to somebody without a right");
    assert!(matches!(why, GatewayError::NotFound(_)), "{why:?}");
}

#[allow(clippy::needless_pass_by_value)] // As above
fn denied<T>(answer: Result<T, GatewayError>) {
    let why = answer.err().expect("an answer to somebody without a right");
    assert!(matches!(why, GatewayError::AccessDenied), "{why:?}");
}

#[allow(clippy::needless_pass_by_value)] // As above
fn taken<T>(answer: Result<T, GatewayError>) {
    let why = answer.err().expect("something has the name");
    assert!(matches!(why, GatewayError::AlreadyExists(_)), "{why:?}");
}

/// By the object's id, and by its name as over S3: who may see it is refused, and
/// everybody else is answered as for a name that nothing has.
#[tokio::test]
async fn a_delete_needs_the_right_to_delete() {
    let there = files(vec![
        through(),
        lets(who("bob"), &[Right::List], AppliesTo::ITSELF),
        lets(who("dave"), &[Right::Delete], FILES),
    ]);
    let alice = person("alice");
    let gw = &there.gw;
    let id = write(gw, &alice, "f", None).await.unwrap();
    list_of(gw, "f", Some(id)).await;
    for whom in [person("carol"), Requester::unidentified(TENANT)] {
        missing(gw.delete(&whom, NS, id).await);
        assert!(!gw.delete_by_name(&whom, NS, "f").await.unwrap());
    }
    denied(gw.delete(&person("bob"), NS, id).await);
    denied(gw.delete_by_name(&person("bob"), NS, "f").await);
    assert!(!gw.delete_by_name(&person("bob"), NS, "none").await.unwrap());
    assert!(there.is_there("f").await);

    // Dave may do nothing else with it.
    let floor = ReadSurface::Posix;
    let name = gw.current_name(&person("dave"), NS, id, floor).await;
    assert!(name.unwrap().is_some(), "which the native API asks first");
    gw.delete(&person("dave"), NS, id).await.unwrap();
    assert!(!there.is_there("f").await);
    put(gw, &alice, "g").await;
    assert!(gw.delete_by_name(&person("dave"), NS, "g").await.unwrap());
    assert!(!there.is_there("g").await);
}

/// The gateway asks by itself, whoever calls it.
#[tokio::test]
async fn a_change_of_a_name_is_judged_where_it_is_made() {
    let there = files(vec![
        through(),
        lets(who("bob"), &[Right::Delete], FILES),
        makes("carol"),
    ]);
    there.file("f").await;
    let file = there.id("f").await.unwrap();
    let change = |to: Option<&str>| NamedChange {
        id: uuid::Uuid::new_v4(),
        namespace_id: NS,
        file,
        name: "f".into(),
        to: to.map(str::to_owned),
    };
    let gw = &there.gw;
    let made = |whom: &str, to: Option<&'static str>| {
        let (whom, change) = (person(whom), change(to));
        async move { gw.change_name(&whom, change, &Sends::default()).await }
    };
    // Carol may give a name and not take one away, and Bob the other way round.
    missing(made("carol", None).await);
    missing(made("carol", Some("new")).await);
    denied(made("bob", Some("new")).await);
    let node = |kind| NodeCreate {
        kind,
        condition: NameCondition::Absent,
        ..NodeCreate::default()
    };
    for kind in [
        NodeKind::File,
        NodeKind::Directory,
        NodeKind::Symlink("f".into()),
    ] {
        denied(gw.create_node(&person("bob"), NS, "x", node(kind)).await);
    }
    // In place of a file that is Alice's.
    there.rights.set(Some((
        vec![
            through(),
            lets(who("bob"), &[Right::Add], AppliesTo::ITSELF),
            makes("alice"),
        ],
        Source::Stored,
    )));
    there.file("h").await;
    denied(made("bob", Some("h")).await);
    assert!(there.is_there("f").await);
    made("bob", None).await.unwrap();
    assert!(!there.is_there("f").await);
}

/// Over NFS and in a mount: nothing is said of a thing that is hidden, not that it is
/// a directory, nor that something is in it.
#[tokio::test]
async fn a_refusal_does_not_say_what_is_there() {
    let there = files(vec![lets(Who::Anyone, &[Right::Pass], AppliesTo::ITSELF)]);
    there.file("f").await;
    there.directory("d").await;
    there.file("d/x").await;
    let bob = there.by("bob");
    for name in ["f", "d", "none"] {
        missing(bob.remove_file(name).await);
        missing(bob.rmdir(name).await);
        missing(bob.rename_file(name, "to").await);
    }
    // Whoever may not make things is not told either that a name is taken.
    for name in ["f", "d", "none"] {
        denied(bob.mkdir(name).await);
        denied(bob.symlink(name, "to").await);
        denied(bob.open_or_create(name, CreateHow::Guarded).await);
        let any = CreateHow::Unchecked { size: None };
        denied(bob.open_or_create(name, any).await);
        let cut = CreateHow::Unchecked { size: Some(0) };
        denied(bob.open_or_create(name, cut).await);
    }
    // Who may, learns it.
    let adds = lets(Who::Anyone, &[Right::Pass, Right::Add], AppliesTo::ITSELF);
    there.rights.set(Some((vec![adds], Source::Stored)));
    taken(bob.mkdir("f").await);
    // Something is below the name, and that decides before anything is said of it.
    denied(bob.mkdir("d").await);
    for name in ["f", "d"] {
        taken(bob.symlink(name, "to").await);
        taken(bob.open_or_create(name, CreateHow::Guarded).await);
    }
    // `mine` cannot take the place of what is not Bob's.
    bob.open_or_create("mine", CreateHow::Guarded)
        .await
        .unwrap();
    for name in ["f", "d"] {
        denied(bob.rename_file("mine", name).await);
    }
    assert_eq!(there.content(&there.handle("f").await).await, b"data");
}

/// Whoever sees a file is told that it is there, whether or not they may make one. A
/// program that opens it with `O_CREAT` then opens it as any other.
#[tokio::test]
async fn who_sees_a_file_opens_it_without_the_right_to_make_one() {
    let there = files(vec![
        through(),
        lets(who("bob"), &[Right::Read], FILES),
        lets(who("dave"), &[Right::Write], FILES),
    ]);
    let f = there.file("f").await;
    let bob = there.by("bob");
    taken(bob.open_or_create("f", CreateHow::Guarded).await);
    let any = CreateHow::Unchecked { size: None };
    assert_eq!(bob.open_or_create("f", any).await.unwrap(), f);
    let cut = CreateHow::Unchecked { size: Some(0) };
    denied(bob.open_or_create("f", cut).await);
    assert_eq!(there.content(&f).await, b"data");
    let dave = there.by("dave");
    assert_eq!(dave.open_or_create("f", cut).await.unwrap(), f);
    assert_eq!(there.alice.getattr(&f).await.unwrap().size, 0);
}

/// D6: a WRITE is refused when it arrives, whatever the client asks for, and so are a
/// size, a time and a lock.
#[tokio::test]
async fn a_write_is_judged_when_it_arrives() {
    let there = files(vec![
        through(),
        lets(who("bob"), &[Right::Read], FILES),
        lets(who("dave"), &[Right::Write], FILES),
    ]);
    let f = there.file("f").await;
    let bob = there.by("bob");
    for stable in [0, 2] {
        denied(bob.write_at(&f, 0, b"X", stable).await);
        missing(there.by("carol").write_at(&f, 0, b"X", stable).await);
    }
    denied(bob.set_size(&f, 1).await);
    denied(bob.setattr(&f, None, Some(1)).await);
    denied(bob.setattr(&f, None, None).await);
    // What Alice has not committed yet is as it was, and Bob's is not in it.
    there.alice.write_at(&f, 0, b"D", 0).await.unwrap();
    let verifier = there.alice.write_verifier();
    denied(bob.write_at(&f, 1, b"X", 0).await);
    denied(bob.write_at(&f, 1, b"X", 2).await);
    there.alice.commit_writes(&f).await.unwrap();
    assert_eq!(there.alice.write_verifier(), verifier, "nothing was lost");
    assert_eq!(there.content(&f).await, b"Data");

    let dave = there.by("dave");
    dave.write_at(&f, 1, b"A", 0).await.unwrap();
    dave.commit_writes(&f).await.unwrap();
    dave.setattr(&f, None, None).await.unwrap();
    assert_eq!(there.content(&f).await, b"DAta");
}

/// D6: it is judged again when it is stored, and what is refused then is not lost in
/// silence.
#[tokio::test]
async fn a_right_that_ended_before_the_commit_stores_nothing() {
    let daves = lets(who("dave"), &[Right::Write], ALL_OF_IT);
    let there = files(vec![through(), daves]);
    // From before there were lists, so the namespace's counts for it.
    let old = there.cluster.node();
    there.cluster.follow(&old);
    write(&old, &person("alice"), "f", None).await.unwrap();
    list_of(&there.gw, "f", None).await;
    let dave = there.by("dave");
    let id = there.id("f").await.unwrap();
    let f = kiseki_gateway::nfs_ops::file_handle(id);
    dave.write_at(&f, 0, b"X", 0).await.unwrap();
    let verifier = dave.write_verifier();
    let reads = lets(who("alice"), &[Right::Read], BELOW);
    there
        .rights
        .set(Some((vec![through(), reads], Source::Stored)));
    missing(dave.commit_writes(&f).await);
    assert_ne!(dave.write_verifier(), verifier);
    assert_eq!(there.content(&f).await, b"data");
}

/// D6: over names that are there, a new directory decides who gets to them, so it
/// needs the right to change rights.
#[tokio::test]
async fn a_directory_over_names_needs_the_right_to_change_rights() {
    let there = files(vec![through(), makes("bob")]);
    // As S3 makes it: nobody has made the directory `d`.
    there.file("d/x").await;
    let bob = there.by("bob");
    denied(bob.mkdir("d").await);
    bob.mkdir("free").await.unwrap();
    denied(bob.rename_file("free", "d").await);
    let owns = lets(
        who("bob"),
        &[Right::Pass, Right::Add, Right::ChangeRights],
        AppliesTo::ITSELF,
    );
    there
        .rights
        .set(Some((vec![through(), owns], Source::Stored)));
    bob.mkdir("d").await.unwrap();
}

/// A list that leaves no room for the entry of whoever makes something below is
/// refused when the directory is made, not when somebody needs it.
#[tokio::test]
async fn a_new_directory_leaves_room_for_a_maker() {
    let many = |n: u32| (0..n).map(|i| entry(who(&format!("p{i}")), Right::Read, FILES));
    let there = files(many(62).collect());
    // 62 and Alice's own.
    mkdir(&there.gw, &person("alice"), "d").await.unwrap();
    let there = files(many(63).collect());
    let made = there.alice.mkdir("d").await;
    assert!(
        matches!(made, Err(GatewayError::RightsListFull)),
        "{:?}",
        made.err()
    );
}

/// I-Acc9: a node that does not know the rights changes nothing.
#[tokio::test]
async fn nothing_changes_when_the_rights_are_not_known() {
    let there = files(vec![through()]);
    let f = there.file("f").await;
    there.rights.set(None);
    let unsure = |why: GatewayError| {
        let late = matches!(why, GatewayError::ServiceUnavailable(_));
        assert!(late, "{why:?}");
    };
    let alice = &there.alice;
    let whom = person("alice");
    unsure(there.gw.delete_by_name(&whom, NS, "f").await.err().unwrap());
    unsure(alice.remove_file("f").await.err().unwrap());
    unsure(alice.rename_file("f", "g").await.err().unwrap());
    unsure(alice.mkdir("d").await.err().unwrap());
    unsure(alice.write_at(&f, 0, b"X", 0).await.err().unwrap());
    unsure(alice.set_size(&f, 0).await.err().unwrap());
    there.rights.set(Some((vec![through()], Source::Stored)));
    assert_eq!(there.content(&f).await, b"data");
}

/// Dave may not know of the file any more. That is his answer, and nobody else's.
#[tokio::test]
async fn a_reader_is_not_told_what_a_writer_is() {
    let daves = lets(who("dave"), &[Right::Write], ALL_OF_IT);
    let there = files(vec![through(), daves]);
    // From before there were lists, so the namespace's counts for it.
    let old = there.cluster.node();
    there.cluster.follow(&old);
    write(&old, &person("alice"), "f", None).await.unwrap();
    list_of(&there.gw, "f", None).await;
    let id = there.id("f").await.unwrap();
    let f = kiseki_gateway::nfs_ops::file_handle(id);
    there.by("dave").write_at(&f, 0, b"X", 0).await.unwrap();
    let reads = lets(who("alice"), &[Right::Read], BELOW);
    let now = vec![through(), reads];
    there.rights.set(Some((now, Source::Stored)));
    assert_eq!(there.content(&f).await, b"data");
}

/// The bytes by which a client knows its own request again are no secret, and say
/// nothing to who may not know what has the name.
#[tokio::test]
async fn a_request_that_is_sent_again_is_answered_to_its_maker() {
    let there = files(vec![through(), makes("bob")]);
    let bob = there.by("bob");
    let how = CreateHow::Exclusive([7; 8]);
    let f = there.alice.open_or_create("f", how).await.unwrap();
    assert_eq!(there.alice.open_or_create("f", how).await.unwrap(), f);
    denied(there.by("carol").open_or_create("f", how).await);
    // He may make things here, so he learns that the name is taken.
    taken(bob.open_or_create("f", how).await);
}

/// The rights, and what happens elsewhere when they are asked for the last of `left`
/// times.
struct Then {
    kept: Arc<Kept>,
    left: AtomicUsize,
    elsewhere: Mutex<Option<lists::Elsewhere>>,
}

#[async_trait::async_trait]
impl RightsSource for Then {
    async fn namespace(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        within: Duration,
    ) -> Result<NamespaceNow, RightsUnavailable> {
        if self.left.fetch_sub(1, Ordering::SeqCst) == 1 {
            let elsewhere = self.elsewhere.lock().unwrap().take();
            elsewhere.expect("the last time").await;
        }
        self.kept.namespace(tenant, namespace, within).await
    }

    async fn new_namespace(&self, who: &Requester) -> Result<MayMake, RightsUnavailable> {
        self.kept.new_namespace(who).await
    }
}

/// The same by another node, whose try gets into the log at any moment of this one.
#[tokio::test]
async fn a_request_that_is_sent_again_to_another_node_is_answered_to_its_maker() {
    let how = CreateHow::Exclusive([7; 8]);
    for name in ["alice", "bob"] {
        let mut moments = 0;
        loop {
            let there = files(vec![through(), makes("bob")]);
            let here = Arc::new(there.cluster.live(&there.rights));
            let first = there.alice.asked_by(person("alice"));
            let then = Arc::new(Then {
                kept: Arc::clone(&there.rights),
                left: AtomicUsize::new(moments + 1),
                elsewhere: Mutex::new(Some(Box::pin(async move {
                    first.open_or_create("f", how).await.unwrap();
                }))),
            });
            here.set_rights_source(Arc::clone(&then) as _);
            let ctx = NfsContext::new(NfsGateway::new(here), person(name), NS);
            let answer = ctx.open_or_create("f", how).await;
            if then.elsewhere.lock().unwrap().is_some() {
                break;
            }
            if name == "alice" {
                assert_eq!(answer.unwrap(), there.handle("f").await, "{moments}");
            } else {
                taken(answer);
            }
            moments += 1;
        }
        assert!(moments > 0);
    }
}

/// What takes the place of a file changes that file.
#[tokio::test]
async fn a_file_is_not_replaced_by_who_may_only_make_one() {
    let there = files(vec![through(), makes("bob")]);
    there.file("f").await;
    let id = there.id("f").await;
    let make = |name: &'static str| async {
        let whom = person(name);
        let node = NodeCreate {
            condition: NameCondition::Any,
            ..NodeCreate::default()
        };
        there.gw.create_node(&whom, NS, "f", node).await
    };
    denied(make("bob").await);
    assert_eq!(there.id("f").await, id);
    make("alice").await.unwrap();
}
