//! @lemma I-Acc7. What is made gets a rights list, and keeps it. ADR-059 D5.
#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;

#[path = "common/lists.rs"]
mod lists;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::rights::{
    granted, AppliesTo, Entry, NamespaceRights, Place, Requester, Right, Rights, Source, Who,
};
use kiseki_composition::node::{NameCondition, NodeCreate, NodeKind};
use kiseki_composition::rights::JudgedBy;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::{ControlReadIndex, StalenessTerms};
use kiseki_gateway::ops::{GatewayOps as _, WriteConditional, WriteRequest};
use lists::{
    entry, list_of, makes, mkdir, person, put, remove, rename, request, who, write, Cluster, Kept,
    ALL_OF_IT, BELOW, FILES, NS, SHARD, TENANT,
};

/// The entry of whoever made a file.
fn made_file(name: &str) -> Entry {
    let rights = [
        Right::Read,
        Right::Write,
        Right::Delete,
        Right::ChangeRights,
    ];
    Entry {
        who: who(name),
        allow: true,
        rights: Rights::of(&rights),
        applies_to: AppliesTo::ITSELF,
    }
}

fn made_directory(name: &str) -> Entry {
    Entry {
        rights: Rights::ALL,
        applies_to: ALL_OF_IT,
        ..made_file(name)
    }
}

fn everybody_reads() -> Entry {
    entry(Who::Every, Right::Read, FILES)
}

/// In every directory. No file gets it.
fn anybody_makes() -> Entry {
    Entry {
        rights: Rights::of(&[Right::Pass, Right::Add]),
        ..entry(
            Who::Anyone,
            Right::Add,
            AppliesTo {
                files: false,
                ..ALL_OF_IT
            },
        )
    }
}

#[tokio::test]
async fn what_is_made_has_its_maker_and_what_it_inherits() {
    let cluster = Cluster::new();
    let lets_through = Entry {
        rights: Rights::of(&[Right::Pass, Right::Add]),
        ..entry(Who::Every, Right::Pass, BELOW)
    };
    let [alices, bobs] = ["alice", "bob"].map(makes);
    let list = vec![
        everybody_reads(),
        lets_through.clone(),
        alices,
        bobs,
        anybody_makes(),
    ];
    let rights = Kept::stored(list);
    let gw = cluster.live(&rights);
    let [alice, bob] = ["alice", "bob"].map(person);
    let itself = |e: Entry| Entry {
        applies_to: AppliesTo::ITSELF,
        ..e
    };

    let directory = mkdir(&gw, &alice, "d").await.unwrap();
    let through = Entry {
        applies_to: ALL_OF_IT,
        ..lets_through.clone()
    };
    let inherits = vec![
        made_directory("alice"),
        everybody_reads(),
        through,
        anybody_makes(),
    ];
    assert_eq!(directory, inherits);

    // Bob's own entry, and what Alice's gives her here.
    let of_d = [made_file("alice"), itself(everybody_reads())];
    let bobs: Vec<Entry> = [made_file("bob")].into_iter().chain(of_d.clone()).collect();
    assert_eq!(put(&gw, &bob, "d/f").await.unwrap(), bobs);
    let id = write(&gw, &bob, "d/typed", Some("text/plain"))
        .await
        .unwrap();
    assert_eq!(list_of(&gw, "d/typed", Some(id)).await.unwrap(), bobs);

    let first = WriteRequest {
        conditional: Some(WriteConditional::IfNoneMatch),
        ..request(&bob, "d/first", None)
    };
    let id = gw.write(first).await.unwrap().composition_id;
    assert_eq!(list_of(&gw, "d/first", Some(id)).await.unwrap(), bobs);

    let upload = gw.start_multipart(&bob, NS, "d/parts").await.unwrap();
    gw.upload_part(&upload, 1, b"data").await.unwrap();
    let id = gw
        .complete_multipart(&upload, Some("d/parts"))
        .await
        .unwrap();
    assert_eq!(list_of(&gw, "d/parts", Some(id)).await.unwrap(), bobs);

    let node = NodeCreate {
        kind: NodeKind::Symlink("f".into()),
        ..NodeCreate::default()
    };
    gw.create_node(&bob, NS, "d/link", node).await.unwrap();
    assert_eq!(list_of(&gw, "d/link", None).await.unwrap(), bobs);

    // Nobody to give anything to.
    let nobody = Requester::unidentified(TENANT);
    assert_eq!(put(&gw, &nobody, "d/g").await.unwrap(), of_d);
    // Not below `d`, whatever the name looks like.
    let at_root = [made_file("bob"), itself(everybody_reads())];
    assert_eq!(put(&gw, &bob, "dd/f").await.unwrap(), at_root);
}

/// `I-Acc4`: an entry that denies somebody something counts for a request without an
/// identity too, since it could be theirs. The maker's own entry does not.
#[tokio::test]
async fn what_denies_the_maker_something_stays() {
    let cluster = Cluster::new();
    let not_bob = Entry {
        allow: false,
        ..entry(who("bob"), Right::Read, BELOW)
    };
    let anyone = entry(Who::Anyone, Right::Read, BELOW);
    let lists = entry(who("bob"), Right::List, BELOW);
    let list = vec![not_bob, anyone, lists, makes("bob")];
    let gw = cluster.live(&Kept::stored(list));
    let bob = person("bob");
    // Its length stays the same all the way down.
    for name in ["d", "d/d", "d/d/d"] {
        assert_eq!(mkdir(&gw, &bob, name).await.unwrap().len(), 3);
    }
    let list = put(&gw, &bob, "d/d/d/f").await.unwrap();
    let reads = |who: &Requester| list_step_by_step(who, &list);
    assert!(reads(&bob));
    assert!(!reads(&Requester::unidentified(TENANT)));
    assert!(reads(&person("alice")));
}

/// What `list` says about reading the file that has it.
fn list_step_by_step(who: &Requester, list: &[Entry]) -> bool {
    let everybody = [Right::Read, Right::Pass].map(|r| entry(Who::Anyone, r, ALL_OF_IT));
    let namespace = NamespaceRights {
        list: everybody.to_vec(),
        policy: None,
    };
    let place = Place::In {
        list,
        directories: &[],
    };
    granted(who, Right::Read, place, &namespace, "f")
}

/// Otherwise a list would be full after some sixty directories in each other.
#[tokio::test]
async fn who_makes_a_directory_in_their_own_has_one_entry() {
    let cluster = Cluster::new();
    let gw = cluster.live(&Kept::stored(vec![everybody_reads(), makes("alice")]));
    let alice = person("alice");
    let once = [made_directory("alice"), everybody_reads()];
    for name in ["a", "a/b", "a/b/c"] {
        assert_eq!(mkdir(&gw, &alice, name).await.unwrap(), once);
    }
    let file = put(&gw, &alice, "a/b/c/f").await.unwrap();
    assert_eq!((file.len(), &file[0]), (2, &made_file("alice")));
}

#[tokio::test]
async fn new_content_leaves_the_list_as_it_is() {
    let cluster = Cluster::new();
    let writes = entry(who("bob"), Right::Write, FILES);
    let rights = Kept::stored(vec![everybody_reads(), writes, anybody_makes()]);
    let gw = cluster.live(&rights);
    let [alice, bob] = ["alice", "bob"].map(person);
    let first = put(&gw, &alice, "f").await.unwrap();
    rights.set(Some((vec![anybody_makes()], Source::Stored)));
    assert_eq!(put(&gw, &bob, "f").await.unwrap(), first);
}

/// Bob was judged for writing to a file. If it is gone when the log has his write,
/// he has made one without being asked whether he may, and does not get it.
#[tokio::test]
async fn new_content_of_a_file_that_is_gone_makes_nobody_its_maker() {
    let cluster = Cluster::new();
    let writes = entry(who("bob"), Right::Write, FILES);
    let rights = Kept::stored(vec![writes.clone(), anybody_makes()]);
    let gw = Arc::new(cluster.live(&rights));
    let behind = cluster.node();
    behind.set_rights_source(Arc::clone(&rights) as _);
    let [alice, bob] = ["alice", "bob"].map(person);
    put(&gw, &alice, "f").await;
    cluster.catch_up(&behind).await;
    let there = Arc::clone(&gw);
    let removed = async move { remove(&there, &alice, "f").await };
    *rights.meanwhile.lock().unwrap() = Some(Box::pin(removed));

    let id = write(&behind, &bob, "f", None).await.unwrap();
    assert!(rights.meanwhile.lock().unwrap().is_none(), "it was asked");
    let inherited = Entry {
        applies_to: AppliesTo::ITSELF,
        ..writes
    };
    assert_eq!(list_of(&gw, "f", Some(id)).await.unwrap(), [inherited]);
}

/// A lock file. The log makes it only where nothing is, so whoever asked has made it,
/// also if the one before went away just after this node looked.
#[tokio::test]
async fn what_is_made_only_where_nothing_is_has_its_maker() {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![everybody_reads(), makes("alice"), makes("bob")]);
    let gw = Arc::new(cluster.live(&rights));
    let node = cluster.node();
    node.set_rights_source(Arc::clone(&rights) as _);
    let [alice, bob] = ["alice", "bob"].map(person);
    put(&gw, &alice, "lock").await;
    cluster.catch_up(&node).await;
    let there = Arc::clone(&gw);
    let removed = async move { remove(&there, &alice, "lock").await };
    *rights.meanwhile.lock().unwrap() = Some(Box::pin(removed));

    // As NFS does it.
    let only_new = NodeCreate {
        condition: NameCondition::Absent,
        ..NodeCreate::default()
    };
    let make = node.create_node(&bob, NS, "lock", only_new);
    let follow = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cluster.follow(&node);
    };
    let (id, ()) = tokio::join!(make, follow);
    assert!(rights.meanwhile.lock().unwrap().is_none(), "it was asked");
    let list = list_of(&gw, "lock", Some(id.unwrap())).await.unwrap();
    assert_eq!(list[0], made_file("bob"));
}

/// Somebody who may delete a file and not read it must not get to read it by
/// moving it to where they may.
#[tokio::test]
async fn a_file_from_before_lists_takes_what_it_had_along() {
    let cluster = Cluster::new();
    let gw = cluster.node();
    cluster.follow(&gw);
    let [alice, bob] = ["alice", "bob"].map(person);
    assert_eq!(
        put(&gw, &alice, "old").await,
        None,
        "nothing keeps lists yet"
    );
    let bob_takes = |applies_to| entry(who("bob"), Right::Delete, applies_to);
    let rights = Kept::stored(vec![
        entry(who("carol"), Right::Read, FILES),
        bob_takes(FILES),
        makes("bob"),
        makes("alice"),
    ]);
    gw.set_rights_source(Arc::clone(&rights) as _);
    mkdir(&gw, &bob, "bobs").await;
    rename(&gw, &bob, "old", "bobs/old").await;
    let carols = entry(who("carol"), Right::Read, AppliesTo::ITSELF);
    let has = list_of(&gw, "bobs/old", None).await.unwrap();
    assert_eq!(has, [carols, bob_takes(AppliesTo::ITSELF)]);

    // A directory takes along what is for the things below it, too.
    rights.set(None);
    let from_before = cluster.node();
    cluster.follow(&from_before);
    assert_eq!(mkdir(&from_before, &alice, "dir").await, None);
    rights.set(Some((
        vec![
            entry(who("carol"), Right::Read, BELOW),
            bob_takes(BELOW),
            makes("bob"),
            makes("alice"),
        ],
        Source::Stored,
    )));
    list_of(&gw, "dir", None).await;
    rename(&gw, &bob, "dir", "bobs/dir").await;
    let has = list_of(&gw, "bobs/dir", None).await.unwrap();
    let carols = entry(who("carol"), Right::Read, ALL_OF_IT);
    assert_eq!(has, [carols, bob_takes(ALL_OF_IT)]);

    // One that has a list keeps it.
    let made = put(&gw, &alice, "new").await.unwrap();
    rights.set(Some((vec![makes("bob")], Source::Stored)));
    rename(&gw, &bob, "new", "bobs/new").await;
    assert_eq!(list_of(&gw, "bobs/new", None).await.unwrap(), made);
}

/// D8: what is open because nobody can be identified is not written down. It would
/// stay open.
#[tokio::test]
async fn on_a_server_of_one_node_no_list_is_written() {
    let cluster = Cluster::new();
    let anyone = Entry {
        rights: Rights::ALL.without(Right::ChangeRights),
        ..entry(Who::Anyone, Right::Read, ALL_OF_IT)
    };
    let rights = Kept::stored(vec![]);
    rights.set(Some((vec![anyone.clone()], Source::OneNode)));
    let gw = cluster.live(&rights);
    let nobody = Requester::unidentified(TENANT);
    assert_eq!(mkdir(&gw, &nobody, "d").await, None);
    assert_eq!(put(&gw, &nobody, "f").await, None);
    rename(&gw, &nobody, "f", "d/f").await;
    assert_eq!(list_of(&gw, "d/f", None).await, None);
    // What is below a name does not get a list by a directory there either.
    assert_eq!(put(&gw, &nobody, "a/b").await, None);
    assert_eq!(mkdir(&gw, &nobody, "a").await, None);

    // The rights of a cluster for development are copied, as D8 says.
    rights.set(Some((vec![anyone.clone()], Source::Development)));
    let itself = Entry {
        applies_to: AppliesTo::ITSELF,
        rights: Rights::of(&[Right::Read, Right::Write, Right::Delete]),
        ..anyone
    };
    assert_eq!(put(&gw, &nobody, "g").await.unwrap(), [itself]);
    // Nobody has any rights: neither has anybody in what is made.
    rights.set(Some((Vec::new(), Source::Nothing)));
    let refused = write(&gw, &nobody, "h", None).await;
    assert!(matches!(refused, Err(GatewayError::AccessDenied)));
}

#[tokio::test]
async fn nothing_is_made_with_a_list_that_is_cut_short() {
    let cluster = Cluster::new();
    let of = |n: u32| entry(who(&format!("p{n}")), Right::Read, FILES);
    let list = (0..64).map(of).chain([anybody_makes()]).collect();
    let gw = cluster.live(&Kept::stored(list));
    let refused = write(&gw, &person("alice"), "f", None).await;
    assert!(
        matches!(refused, Err(GatewayError::RightsListFull)),
        "{refused:?}"
    );
    // They are in it already, or need no entry.
    for (who, name) in [(person("p7"), "f"), (Requester::unidentified(TENANT), "g")] {
        assert_eq!(put(&gw, &who, name).await.unwrap().len(), 64);
    }
}

#[tokio::test]
async fn nothing_is_made_when_the_rights_are_not_known() {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![everybody_reads(), makes("alice")]);
    let gw = cluster.live(&rights);
    let alice = person("alice");
    put(&gw, &alice, "old").await;
    let upload = gw.start_multipart(&alice, NS, "f").await.unwrap();
    gw.upload_part(&upload, 1, b"data").await.unwrap();
    rights.set(None);
    let late = |e: &GatewayError| matches!(e, GatewayError::ServiceUnavailable(_));
    assert!(late(&write(&gw, &alice, "f", None).await.unwrap_err()));
    let node = NodeCreate::default();
    assert!(late(
        &gw.create_node(&alice, NS, "f", node).await.unwrap_err()
    ));
    assert!(late(
        &gw.start_multipart(&alice, NS, "f").await.unwrap_err()
    ));
    assert!(late(
        &gw.upload_part(&upload, 2, b"data").await.unwrap_err()
    ));
    let completed = gw.complete_multipart(&upload, Some("f")).await;
    assert!(late(&completed.unwrap_err()));
    // The upload is still there.
    rights.set(Some((vec![makes("alice")], Source::Stored)));
    let id = gw.complete_multipart(&upload, Some("f")).await.unwrap();
    assert_eq!(
        list_of(&gw, "f", Some(id)).await.unwrap(),
        [made_file("alice")]
    );
}

/// D7: whoever set the namespace's rights had seen a directory that this node has
/// not heard of. A list that is made here would lack what comes from it.
#[tokio::test]
async fn a_node_that_is_behind_makes_nothing() {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![everybody_reads(), makes("alice"), anybody_makes()]);
    let gw = cluster.live(&rights);
    let [alice, bob] = ["alice", "bob"].map(person);
    let behind = cluster.node();
    behind.set_rights_source(Arc::clone(&rights) as _);
    mkdir(&gw, &alice, "d").await;
    let seen = gw.compositions_handle().applied(SHARD).unwrap();
    *rights.judged_by.lock().unwrap() = JudgedBy::of([(SHARD, seen)]);
    let refused = write(&behind, &bob, "d/f", None).await;
    let late = matches!(refused, Err(GatewayError::ServiceUnavailable(_)));
    assert!(late, "{refused:?}");
    cluster.follow(&behind);
    let list = put(&behind, &bob, "d/f").await.unwrap();
    assert_eq!(
        list.len(),
        3,
        "of Bob, of Alice's directory, and of everybody"
    );
}

/// The control plane of a node that is cut off from it: the node has an older copy of the
/// namespace's rights until it asks.
struct CutOff(Arc<Kept>, AtomicBool);

#[async_trait::async_trait]
impl ControlReadIndex for CutOff {
    async fn read_index(&self) -> Result<u64, String> {
        if self.1.load(Ordering::Relaxed) {
            return Err("no leader".into());
        }
        *self.0.before.lock().unwrap() = None;
        Ok(0)
    }
    fn applied_index(&self) -> u64 {
        0
    }
    async fn staleness_terms(&self, _: NamespaceId, _: OrgId) -> StalenessTerms {
        StalenessTerms::default()
    }
}

/// `I-Acc9`: a node may go by rights that are a minute old, but what is made meanwhile
/// must not keep them for good. An entry that was taken away is not handed down.
#[tokio::test]
async fn what_a_bucket_handed_down_before_is_not_written_into_what_is_new() {
    let old = vec![everybody_reads(), makes("alice")];
    let rights = Kept::stored(vec![makes("alice")]);
    let gw = Cluster::new().live(&rights);
    let control = Arc::new(CutOff(Arc::clone(&rights), AtomicBool::new(false)));
    gw.set_control_read_index(Arc::clone(&control) as _);
    let alice = person("alice");
    let own = [made_file("alice")];

    *rights.before.lock().unwrap() = Some(old.clone());
    let made = put(&gw, &alice, "put").await.unwrap();
    assert_eq!(made, own, "a PUT");

    let upload = gw.start_multipart(&alice, NS, "parts").await.unwrap();
    gw.upload_part(&upload, 1, b"data").await.unwrap();
    *rights.before.lock().unwrap() = Some(old);
    control.1.store(true, Ordering::Relaxed);
    let nobody_answers = [
        gw.complete_multipart(&upload, Some("parts")).await.err(),
        write(&gw, &alice, "late", None).await.err(),
    ];
    for refused in nobody_answers {
        let late = matches!(refused, Some(GatewayError::ServiceUnavailable(_)));
        assert!(late, "{refused:?}");
    }
    control.1.store(false, Ordering::Relaxed);
    let late = gw.lookup_object_by_name(&alice, NS, "late").await;
    assert_eq!(late.unwrap(), None, "nothing was made");
    let id = gw.complete_multipart(&upload, Some("parts")).await.unwrap();
    let made = list_of(&gw, "parts", Some(id)).await.unwrap();
    assert_eq!(made, own, "a multipart upload");
}
