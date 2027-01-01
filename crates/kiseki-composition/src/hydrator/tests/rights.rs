//! What the log does with rights lists (`I-Acc7`, ADR-059 D5).

use kiseki_common::ids::SequenceNumber;
use kiseki_common::rights::{AppliesTo, Entry, Right, Rights, Who};

use super::split::{at, cut, delta, hydrator, log_of, node, rows, stores, MID, N, NS, S};
use super::*;
use crate::look::Looked;
use crate::node::{NodeCreate, NodeKind};
use crate::persistent::{HydrationBatch, NameOp};
use crate::rights::{JudgedBy, RightsNote, SealedRights, StoredList};

fn id(n: u128) -> CompositionId {
    CompositionId(uuid::Uuid::from_u128(n))
}

/// A list that is told from others by whom it is for.
fn list(whose: &str) -> StoredList {
    let entry = Entry {
        who: Who::Identity {
            issuer: "https://idp.example".into(),
            subject: whose.into(),
        },
        allow: true,
        rights: Rights::of(&[Right::Read]),
        applies_to: AppliesTo::ITSELF,
    };
    StoredList::of(&[entry]).unwrap()
}

fn whose(list: &StoredList) -> String {
    match &list.entries().unwrap()[0].who {
        Who::Identity { subject, .. } => subject.clone(),
        other => panic!("{other:?}"),
    }
}

fn seen(shard: ShardId, seq: u64) -> JudgedBy {
    JudgedBy::of([(shard, SequenceNumber(seq))])
}

fn noted(mut payload: Vec<u8>, whose: Option<&str>, judged_by: JudgedBy) -> Vec<u8> {
    let list = whose.map(list);
    let note = RightsNote {
        list,
        replaces: None,
        judged_by,
        over: None,
        ..RightsNote::default()
    };
    note.append_to(&mut payload).unwrap();
    payload
}

type Change = (OperationType, Vec<u8>);

fn made(c: u128, name: &str, condition: NameCondition, whose: Option<&str>) -> Change {
    let payload = enc_file(id(c), name, condition);
    (
        OperationType::Create,
        noted(payload, whose, JudgedBy::default()),
    )
}

fn mkdir(c: u128, name: &str, whose: &str) -> Change {
    let payload = enc_node(id(c), name, NodeKind::Directory);
    (
        OperationType::Create,
        noted(payload, Some(whose), JudgedBy::default()),
    )
}

fn rename(f: u128, from: &str, to: &str, whose: Option<&str>) -> Change {
    let payload = enc_change(f, from, Some(to));
    (
        OperationType::Rename,
        noted(payload, whose, JudgedBy::default()),
    )
}

/// `replaces` is the entry that set the list which its maker saw.
fn set_rights(change: u128, f: u128, name: &str, replaces: u128, whose: &str) -> Change {
    let mut payload = enc_change_as(uuid::Uuid::from_u128(change), f, name, None);
    let note = RightsNote {
        list: Some(list(whose)),
        replaces: Some(uuid::Uuid::from_u128(replaces)),
        judged_by: JudgedBy::default(),
        over: None,
        ..RightsNote::default()
    };
    note.append_to(&mut payload).unwrap();
    (OperationType::SetAttribute, payload)
}

fn outcome(store: &CompositionStore, change: u128) -> Option<Outcome> {
    let change = Judged::Change(uuid::Uuid::from_u128(change));
    store.hydration().outcome(change)
}

/// What a store says about a name: its object, whose list that has, and what it
/// was judged by.
type Found = (u128, Option<String>, JudgedBy);

fn found(store: &CompositionStore, name: &str) -> Option<Found> {
    let object = store.lookup_by_name(NS, name, &key()).unwrap()?;
    let node = store.get(object).unwrap().node;
    let list = node.rights.map(|r| whose(&r.open(&key()).unwrap()));
    Some((object.0.as_u128(), list, node.judged_by))
}

fn mine(object: u128, whose: &str) -> Found {
    (object, Some(whose.into()), JudgedBy::default())
}

/// Four replicas that applied `changes`: with either store, all at once and one
/// by one. The directories go with the first.
async fn replicas(changes: Vec<Change>) -> ([tempfile::TempDir; 2], Vec<Arc<CompositionStore>>) {
    let deltas: Vec<Delta> = (1..)
        .zip(changes)
        .map(|(seq, (op, payload))| delta(seq, op, [0; 32], payload))
        .collect();
    let tip = deltas.len() as u64;
    let log = log_of(S, &[], deltas);
    let (dir, some) = stores();
    let (dir2, more) = stores();
    for (stores, window) in [(&some, 100), (&more, 1)] {
        for store in stores {
            let mut hydrator = hydrator(store, S).with_batch_window(window);
            for _ in 0..tip {
                hydrator.poll(&log).await;
            }
            assert_eq!(at(store, S), tip);
        }
    }
    ([dir, dir2], some.into_iter().chain(more).collect())
}

#[tokio::test]
async fn a_file_keeps_its_list_whoever_writes_it_next() {
    let first = || made(1, "n", NameCondition::Any, Some("alice"));
    for condition in [
        NameCondition::Any,
        NameCondition::Is(id(1)),
        continues(1, 1),
    ] {
        let next = made(2, "n", condition, Some("mallory"));
        let (_dir, stores) = replicas(vec![first(), next]).await;
        for store in stores {
            assert_eq!(found(&store, "n"), Some(mine(2, "alice")), "{condition:?}");
        }
    }
}

#[tokio::test]
async fn a_file_without_a_list_gets_none_from_a_write() {
    let first = (
        OperationType::Create,
        enc_file(id(1), "n", NameCondition::Any),
    );
    let next = made(2, "n", NameCondition::Any, Some("mallory"));
    let (_dir, stores) = replicas(vec![first, next]).await;
    for store in stores {
        assert_eq!(found(&store, "n"), Some((2, None, JudgedBy::default())));
    }
}

#[tokio::test]
async fn an_object_that_is_gone_is_made_anew_with_what_the_write_brings() {
    let (_dir, stores) = replicas(vec![
        made(1, "n", NameCondition::Any, Some("alice")),
        (OperationType::Delete, enc_change(1, "n", None)),
        made(2, "n", NameCondition::Any, Some("inherited")),
    ])
    .await;
    for store in stores {
        assert_eq!(found(&store, "n"), Some(mine(2, "inherited")));
    }
}

#[tokio::test]
async fn a_directory_keeps_its_name() {
    for condition in [NameCondition::Any, NameCondition::Is(id(1))] {
        let write = made(2, "d", condition, Some("mallory"));
        let (_dir, stores) = replicas(vec![mkdir(1, "d", "alice"), write]).await;
        for store in stores {
            assert_eq!(found(&store, "d"), Some(mine(1, "alice")), "{condition:?}");
            assert!(store.get(id(1)).unwrap().node.is_directory());
            // As of two PUTs of one name: the row stays, and nothing leads to it.
            if condition == NameCondition::Any {
                assert_eq!(store.get(id(2)).unwrap().node.rights, None);
            } else {
                assert!(store.get(id(2)).is_err());
                assert_eq!(outcome(&store, 2), Some(Outcome::Refused));
            }
        }
    }
}

#[tokio::test]
async fn a_change_of_rights_is_for_the_file_that_has_the_name() {
    let (_dir, stores) = replicas(vec![
        made(1, "n", NameCondition::Any, Some("alice")),
        set_rights(0xA, 1, "n", 1, "bob"),
        // It was judged when another file had the name.
        set_rights(0xB, 7, "n", 0xA, "mallory"),
        // The next version has the new list, and so has the file elsewhere.
        made(2, "n", continues(1, 1), Some("mallory")),
        rename(1, "n", "m", Some("mallory")),
        set_rights(0xC, 1, "n", 0xA, "mallory"),
    ])
    .await;
    for store in stores {
        assert_eq!(found(&store, "m"), Some(mine(2, "bob")));
        assert_eq!(found(&store, "n"), None);
        assert_eq!(outcome(&store, 0xA), Some(Outcome::Made));
        assert_eq!(outcome(&store, 0xB), Some(Outcome::Refused));
        assert_eq!(outcome(&store, 0xC), Some(Outcome::Refused));
    }
}

/// Somebody took mallory out, while another one worked on the list with him.
#[tokio::test]
async fn a_change_of_rights_does_not_undo_one_that_its_maker_did_not_see() {
    let without_him = || set_rights(0xA, 1, "n", 1, "alice alone");
    let (_dir, stores) = replicas(vec![
        made(1, "n", NameCondition::Any, Some("alice and mallory")),
        without_him(),
        set_rights(0xB, 1, "n", 1, "alice, bob and mallory"),
        // A write does not make it another list.
        made(2, "n", continues(1, 1), None),
        set_rights(0xC, 1, "n", 0xA, "alice and carol"),
        // The same entry a second time.
        without_him(),
    ])
    .await;
    for store in stores {
        assert_eq!(found(&store, "n"), Some(mine(2, "alice and carol")));
        assert_eq!(outcome(&store, 0xA), Some(Outcome::Made));
        assert_eq!(outcome(&store, 0xB), Some(Outcome::Outdated));
        assert_eq!(outcome(&store, 0xC), Some(Outcome::Made));
    }
}

#[tokio::test]
async fn the_first_list_of_a_file_is_set_once() {
    let old = enc_file(id(1), "n", NameCondition::Any);
    let first = |change, whose| {
        let payload = enc_change_as(uuid::Uuid::from_u128(change), 1, "n", None);
        let payload = noted(payload, Some(whose), JudgedBy::default());
        (OperationType::SetAttribute, payload)
    };
    let (_dir, stores) = replicas(vec![
        (OperationType::Create, old),
        first(0xA, "alice"),
        first(0xB, "bob"),
    ])
    .await;
    for store in stores {
        assert_eq!(found(&store, "n"), Some(mine(1, "alice")));
        assert_eq!(outcome(&store, 0xB), Some(Outcome::Outdated));
    }
}

/// Whatever brings the first Create into the log again, what replaced its object stays
/// (ADR-040 §D12), with the list of now.
#[tokio::test]
async fn an_object_that_was_replaced_does_not_come_back() {
    let first = || made(1, "n", NameCondition::Any, Some("alice and mallory"));
    let (_dir, stores) = replicas(vec![
        first(),
        made(2, "n", NameCondition::Any, None),
        set_rights(0xA, 1, "n", 1, "alice alone"),
        first(),
    ])
    .await;
    for store in stores {
        assert_eq!(outcome(&store, 0xA), Some(Outcome::Made));
        assert_eq!(found(&store, "n"), Some(mine(2, "alice alone")));
    }
}

#[tokio::test]
async fn a_file_that_replaces_another_keeps_its_own_list() {
    let nobody = enc_file(id(3), "x", NameCondition::Any);
    let (_dir, stores) = replicas(vec![
        made(1, "n", NameCondition::Any, Some("alice")),
        made(2, "m", NameCondition::Any, Some("bob")),
        rename(1, "n", "m", None),
        (OperationType::Create, nobody),
        made(4, "y", NameCondition::Any, Some("bob")),
        rename(3, "x", "y", None),
    ])
    .await;
    for store in stores {
        assert_eq!(found(&store, "m"), Some(mine(1, "alice")));
        assert_eq!(found(&store, "y"), Some((3, None, JudgedBy::default())));
    }
}

#[tokio::test]
async fn a_rename_writes_down_the_list_of_a_file_that_has_none() {
    let old = (
        OperationType::Create,
        enc_file(id(1), "n", NameCondition::Any),
    );
    let (_dir, stores) = replicas(vec![
        old,
        rename(1, "n", "m", Some("what it had there")),
        rename(1, "m", "o", Some("another")),
    ])
    .await;
    for store in stores {
        assert_eq!(found(&store, "o"), Some(mine(1, "what it had there")));
    }
}

/// Each entry says something of its own, which is still there at the end.
#[tokio::test]
async fn a_row_remembers_the_highest_position_of_each_shard() {
    let shard = |n: u64| ShardId(uuid::Uuid::from_u128(0x5000 + u128::from(n)));
    let judged = |own| {
        JudgedBy::of([
            (N, SequenceNumber(10 - own)),
            (shard(own), SequenceNumber(own)),
        ])
    };
    let noted = |payload, whose, own| noted(payload, whose, judged(own));
    let create = |c, name, condition, own| {
        let payload = enc_file(id(c), name, condition);
        (OperationType::Create, noted(payload, Some("alice"), own))
    };
    let mut change = enc_change_as(uuid::Uuid::from_u128(9), 1, "m", None);
    let note = RightsNote {
        list: Some(list("bob")),
        replaces: Some(uuid::Uuid::from_u128(1)),
        judged_by: judged(5),
        over: None,
        ..RightsNote::default()
    };
    note.append_to(&mut change).unwrap();
    let renamed = noted(enc_change(1, "n", Some("m")), None, 3);
    let (_dir, stores) = replicas(vec![
        create(1, "n", NameCondition::Any, 1),
        create(2, "n", continues(1, 1), 2),
        (OperationType::Rename, renamed),
        create(3, "m", NameCondition::Is(id(2)), 4),
        (OperationType::SetAttribute, change),
    ])
    .await;
    let own = (1..=5).map(|own| (shard(own), SequenceNumber(own)));
    let all = JudgedBy::of(own.chain([(N, SequenceNumber(9))]));
    for store in stores {
        let there = Some((3, Some("bob".into()), all.clone()));
        assert_eq!(found(&store, "m"), there);
    }
}

#[tokio::test]
async fn a_note_of_a_later_version_is_not_passed() {
    let file = made(1, "n", NameCondition::Any, Some("alice"));
    let newer = |(op, payload): Change, note_at: usize| {
        let mut payload = payload;
        payload[note_at] += 1;
        (op, payload)
    };
    let create = enc_file(id(2), "x", NameCondition::Any).len();
    let change = enc_change(1, "n", None).len();
    let moved = enc_change(1, "n", Some("m")).len();
    for later in [
        newer(made(2, "x", NameCondition::Any, Some("bob")), create),
        newer(set_rights(9, 1, "n", 1, "bob"), change),
        newer(rename(1, "n", "m", Some("bob")), moved),
    ] {
        let deltas = vec![
            delta(1, file.0, [0; 32], file.1.clone()),
            delta(2, later.0, [0; 32], later.1),
        ];
        let log = log_of(S, &[], deltas);
        let (_dir, stores) = stores();
        for store in &stores {
            let mut hydrator = hydrator(store, S);
            hydrator.poll(&log).await;
            hydrator.poll(&log).await;
            assert_eq!(at(store, S), 1);
            assert_eq!(found(store, "n"), Some(mine(1, "alice")));
        }
    }
}

/// `I-Acc8`: what is stored does not tell whom a list names.
#[tokio::test]
async fn a_list_is_sealed_in_the_row() {
    let file = made(1, "n", NameCondition::Any, Some("alice"));
    let (_dir, stores) = replicas(vec![file, set_rights(9, 1, "n", 1, "robert")]).await;
    for store in stores {
        let row = store.get(id(1)).unwrap();
        let bytes = crate::persistent::encoding::encode_composition(&row).unwrap();
        for clear in ["alice", "robert", "idp.example"] {
            let clear = clear.as_bytes();
            assert!(!bytes.windows(clear.len()).any(|w| w == clear));
        }
    }
}

#[tokio::test]
async fn a_list_goes_with_its_row_to_another_shard() {
    let names = (0..).map(|i| format!("n{i}"));
    let mut upper = names.filter(|name| key().token(NS, name).0 >= MID);
    let name = upper.next().unwrap();
    let payload = noted(
        enc_file(id(1), &name, NameCondition::Any),
        Some("alice"),
        seen(S, 3),
    );
    let file = delta(1, OperationType::Create, key().token(NS, &name).0, payload);
    let log = node(vec![log_of(S, &[], vec![file, cut(2, N, MID)])]);
    let (_dir, stores) = stores();
    for store in &stores {
        let mut hydrator = hydrator(store, S);
        hydrator.poll(&log).await;
        hydrator.poll(&log).await;
        assert_eq!(rows(store, N), [1]);
        let there = Some((1, Some("alice".into()), seen(S, 3)));
        assert_eq!(found(store, &name), there);
    }
}

#[tokio::test]
async fn a_change_of_rights_without_a_list_does_nothing() {
    let file = made(1, "n", NameCondition::Any, Some("alice"));
    let nothing = (OperationType::SetAttribute, enc_change(1, "n", None));
    let (_dir, stores) = replicas(vec![file, nothing]).await;
    for store in stores {
        assert_eq!(found(&store, "n"), Some(mine(1, "alice")));
    }
}

/// A Create that says what it makes and nothing of rights reads as before.
#[test]
fn a_payload_without_a_note_reads_as_before() {
    let node = NodeCreate {
        content_type: Some("text/plain".into()),
        ..NodeCreate::default()
    };
    let mut payload = enc_create(id(1), NS, 5);
    let before = payload.len() + postcard::to_stdvec(&node).unwrap().len();
    crate::describe_object(&mut payload, &node, &RightsNote::default()).unwrap();
    assert_eq!(payload.len(), before);
    let (create, rest) = decode_create(&payload).unwrap();
    assert_eq!(create.6, Some(node));
    assert_eq!(RightsNote::read(rest), Ok(RightsNote::default()));
}

/// A plain PUT says nothing of what it makes, unless it has a note.
#[test]
fn a_note_is_not_taken_for_what_a_create_makes() {
    let note = RightsNote {
        list: Some(list("alice")),
        ..RightsNote::default()
    };
    let mut payload = enc_create(id(1), NS, 5);
    crate::describe_object(&mut payload, &NodeCreate::default(), &note).unwrap();
    let (create, rest) = decode_create(&payload).unwrap();
    assert_eq!(create.6, Some(NodeCreate::default()));
    assert_eq!(RightsNote::read(rest), Ok(note));
}

fn looked(store: &CompositionStore, name: &str, seen: &JudgedBy) -> Looked {
    store.look(NS, name, seen, &[S, N], &key()).unwrap()
}

/// What is missing here for a look at `name`.
fn behind(store: &CompositionStore, name: &str, seen: &JudgedBy) -> JudgedBy {
    match looked(store, name, seen) {
        Looked::Behind(behind) => behind,
        Looked::All(_) => JudgedBy::default(),
    }
}

fn look(store: &CompositionStore, name: &str) -> crate::look::Look {
    match looked(store, name, &JudgedBy::default()) {
        Looked::All(look) => *look,
        Looked::Behind(behind) => panic!("{name}: {behind:?} is missing"),
    }
}

/// The same for all whose names begin with `prefix`.
fn below(store: &CompositionStore, prefix: &str, seen: &JudgedBy) -> Looked<crate::look::Below> {
    store.look_below(NS, prefix, seen, &[S, N], &key()).unwrap()
}

fn list_of(there: &crate::look::There) -> Option<String> {
    let list = there.list.as_ref()?;
    Some(whose(&StoredList::of(list).unwrap()))
}

#[tokio::test]
async fn a_look_has_the_lists_from_the_top_down() {
    let old = (
        OperationType::Create,
        enc_node(id(3), "d/old", NodeKind::Directory),
    );
    let (_dir, stores) = replicas(vec![
        mkdir(1, "d", "alice"),
        made(2, "d/file", NameCondition::Any, Some("bob")),
        old,
        made(4, "d/old/s3/n", NameCondition::Any, Some("carol")),
        // Over S3, below a file.
        made(5, "d/file/n", NameCondition::Any, None),
    ])
    .await;
    for store in stores {
        let above = |name| {
            let look = look(&store, name);
            assert_eq!(look.name, name);
            let above = look.directories.iter();
            let above = above.map(|(name, there)| (name.clone(), list_of(there)));
            let there = look.there.map(|t| (t.object.id.0.as_u128(), list_of(&t)));
            (above.collect::<Vec<_>>(), there)
        };
        let alices = ("d".to_owned(), Some("alice".to_owned()));
        let old = ("d/old".to_owned(), None);
        let is = |id, whose: Option<&str>| Some((id, whose.map(str::to_owned)));
        assert_eq!(above("d"), (vec![], is(1, Some("alice"))));
        let carols = is(4, Some("carol"));
        assert_eq!(above("d/old/s3/n"), (vec![alices.clone(), old], carols));
        assert_eq!(above("d/file/n"), (vec![alices.clone()], is(5, None)));
        assert_eq!(above("d/none"), (vec![alices], None));
        assert_eq!(above("none/none"), (vec![], None));
    }
}

#[tokio::test]
async fn a_look_below_has_the_things_and_what_is_above_them() {
    let (_dir, stores) = replicas(vec![
        made(5, "d/z", NameCondition::Any, Some("eve")),
        mkdir(1, "d", "alice"),
        mkdir(2, "d/e", "bob"),
        made(3, "d/e/f", NameCondition::Any, None),
        made(4, "dd", NameCondition::Any, Some("carol")),
        // Over S3, below a file.
        made(6, "dd/n", NameCondition::Any, None),
    ])
    .await;
    for store in stores {
        let all = |prefix| {
            let Looked::All(below) = below(&store, prefix, &JudgedBy::default()) else {
                panic!("{prefix}: something is missing");
            };
            assert_eq!(below.prefix, prefix);
            [below.directories, below.things].map(|rows| {
                let rows = rows.iter();
                let rows = rows.map(|(name, t)| {
                    let list = list_of(t).unwrap_or_default();
                    format!("{name} {} {list}", t.object.id.0.as_u128())
                });
                rows.collect::<Vec<_>>()
            })
        };
        let none: [String; 0] = [];
        let (d, e) = ("d 1 alice", "d/e 2 bob");
        // Of what is no directory the list does not count here.
        let (f, z) = ("d/e/f 3 ", "d/z 5 ");
        assert_eq!(all("d/"), [&[d][..], &[e, f, z]]);
        assert_eq!(all("d/e/"), [&[d, e][..], &[f]]);
        assert_eq!(all("d/e"), [&[d][..], &[e, f]]);
        assert_eq!(all("")[0], none);
        assert_eq!(all("")[1], [d, e, f, z, "dd 4 ", "dd/n 6 "]);
        // `dd` is no directory, and `none` is not there.
        assert_eq!(all("dd/"), [&[][..], &["dd/n 6 "]]);
        assert_eq!(all("none/"), [none.clone(), none]);
        let longest = "/".repeat(crate::look::LONGEST_NAME + 1);
        let longer = store.look_below(NS, &longest, &JudgedBy::default(), &[S], &key());
        assert!(matches!(longer, Err(crate::CompositionError::NameTooLong)));
    }
}

/// D7: whoever wrote the row, its directory or the namespace's rights had seen
/// something that is not here.
#[tokio::test]
async fn a_look_says_what_is_missing_here() {
    let judged = |c, name, judged_by| {
        let payload = enc_file(id(c), name, NameCondition::Any);
        (OperationType::Create, noted(payload, None, judged_by))
    };
    let payload = enc_node(id(1), "d", NodeKind::Directory);
    let (_dir, stores) = replicas(vec![
        (OperationType::Create, noted(payload, None, seen(N, 7))),
        judged(2, "d/f", seen(S, 2)),
        judged(3, "e", seen(S, 4)),
    ])
    .await;
    for store in stores {
        let behind = |name, by: &JudgedBy| behind(&store, name, by);
        let nothing = JudgedBy::default();
        assert_eq!(behind("d", &nothing), seen(N, 7));
        assert_eq!(behind("d/f", &nothing), seen(N, 7));
        assert_eq!(behind("e", &nothing), seen(S, 4), "3 are applied");
        assert_eq!(behind("none", &nothing), nothing);
        assert_eq!(behind("none", &seen(S, 3)), nothing);
        assert_eq!(behind("none", &seen(S, 4)), seen(S, 4));
        assert_eq!(behind("d/f", &seen(N, 9)), seen(N, 9));

        let behind = |prefix, by: &JudgedBy| match below(&store, prefix, by) {
            Looked::Behind(behind) => behind,
            Looked::All(_) => nothing.clone(),
        };
        // Of what it does not show it says nothing.
        assert_eq!(behind("d/", &nothing), seen(N, 7));
        assert_eq!(behind("e", &nothing), seen(S, 4));
        assert_eq!(behind("none", &nothing), nothing);
        assert_eq!(behind("none", &seen(S, 4)), seen(S, 4));
    }
}

/// D7, after a split: the rows of the new shard are here, and the old one is not
/// yet where it was cut. A directory can have been closed in between, and no row
/// says so.
#[tokio::test]
async fn a_look_waits_for_the_old_shard_to_reach_the_cut() {
    let (_dir, stores) = replicas(vec![made(1, "f", NameCondition::Any, None)]).await;
    for store in stores {
        let nothing = JudgedBy::default();
        store.with_storage_locked(|s| s.need_base(S, SequenceNumber(4)).unwrap());
        for name in ["f", "none"] {
            assert_eq!(behind(&store, name, &nothing), seen(S, 4), "{name}");
            assert_eq!(behind(&store, name, &seen(S, 6)), seen(S, 6), "{name}");
            // The shard of another namespace is none of its business.
            let other = store.look(NS, name, &nothing, &[N], &key()).unwrap();
            assert!(matches!(other, Looked::All(_)), "{name}");
            let below = below(&store, name, &nothing);
            assert!(
                matches!(below, Looked::Behind(b) if b == seen(S, 4)),
                "{name}"
            );
        }
        let batch = HydrationBatch::advance(S, SequenceNumber(4));
        store.with_storage_locked(|s| s.apply_hydration_batch(batch).unwrap());
        assert_eq!(look(&store, "f").name, "f");
        let all = below(&store, "", &nothing);
        assert!(matches!(all, Looked::All(_)));
    }
}

#[tokio::test]
async fn nothing_has_a_name_that_is_too_long() {
    use crate::look::LONGEST_NAME;
    let (_dir, stores) = replicas(vec![]).await;
    for store in stores {
        let longest = "/".repeat(LONGEST_NAME);
        assert!(look(&store, &longest).there.is_none());
        let longer = store.look(NS, &(longest + "/"), &JudgedBy::default(), &[S], &key());
        assert!(matches!(longer, Err(crate::CompositionError::NameTooLong)));
    }
}

/// A list of a later version can have an entry that denies.
#[tokio::test]
async fn a_look_at_a_list_that_cannot_be_read_is_an_error() {
    let later: StoredList =
        postcard::from_bytes(&postcard::to_stdvec(&vec![9_u8, 0]).unwrap()).unwrap();
    let mut payload = enc_node(id(1), "d", NodeKind::Directory);
    let note = RightsNote {
        list: Some(later),
        ..RightsNote::default()
    };
    note.append_to(&mut payload).unwrap();
    let (_dir, stores) = replicas(vec![
        (OperationType::Create, payload),
        made(2, "d/f", NameCondition::Any, Some("alice")),
    ])
    .await;
    for store in stores {
        for name in ["d", "d/f", "d/none"] {
            let look = store.look(NS, name, &JudgedBy::default(), &[S], &key());
            assert!(
                matches!(look, Err(crate::CompositionError::Storage(_))),
                "{name}"
            );
        }
        for prefix in ["", "d", "d/"] {
            let below = store.look_below(NS, prefix, &JudgedBy::default(), &[S], &key());
            assert!(
                matches!(below, Err(crate::CompositionError::Storage(_))),
                "{prefix}"
            );
        }
    }
}

/// It would be the same for everybody who lists the namespace.
#[tokio::test]
async fn a_list_of_a_file_that_cannot_be_read_spoils_no_listing() {
    let later: StoredList =
        postcard::from_bytes(&postcard::to_stdvec(&vec![9_u8, 0]).unwrap()).unwrap();
    let mut payload = enc_file(id(1), "f", NameCondition::Any);
    let note = RightsNote {
        list: Some(later),
        ..RightsNote::default()
    };
    note.append_to(&mut payload).unwrap();
    let (_dir, stores) = replicas(vec![(OperationType::Create, payload)]).await;
    for store in stores {
        let Looked::All(all) = below(&store, "", &JudgedBy::default()) else {
            panic!("something is missing");
        };
        assert_eq!(all.things.len(), 1);
        let look = store.look(NS, "f", &JudgedBy::default(), &[S], &key());
        assert!(look.is_err());
    }
}

/// While a file and its directory change together, no look sees the one without
/// the other, or says that it has a change that it does not show.
#[tokio::test]
async fn a_look_is_from_one_instant() {
    use std::sync::atomic::{AtomicU64, Ordering};
    const LAST: u64 = 250;
    let first = made(1, "first", NameCondition::Any, None);
    let (_dir, stores) = replicas(vec![first]).await;
    for store in stores {
        let any = store.get(id(1)).unwrap();
        let batch = |n: u64| {
            let mut batch = HydrationBatch::advance(S, SequenceNumber(n));
            for (at, name, kind) in [(11, "d", NodeKind::Directory), (12, "d/f", NodeKind::File)] {
                let mut row = any.clone();
                row.id = id(at);
                row.node.kind = kind;
                let list = SealedRights::seal(&list(&n.to_string()), row.id.0, &key());
                row.node.rights = Some(list.unwrap());
                row.node.judged_by = seen(S, n);
                batch.name_ops.push(NameOp::Bind {
                    ns: NS,
                    name: key().seal(NS, name).unwrap(),
                    id: row.id,
                    file: row.id,
                    seq: None,
                });
                batch.puts.push(row);
            }
            store.with_storage_locked(|s| s.apply_hydration_batch(batch).unwrap());
        };
        batch(2);
        let coming = AtomicU64::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 3..=LAST {
                    coming.store(n, Ordering::SeqCst);
                    batch(n);
                }
            });
            let mut at = 0;
            while at < LAST {
                let asked = coming.load(Ordering::SeqCst);
                for (asked, seen) in [(0, JudgedBy::default()), (asked, seen(S, asked))] {
                    let look = match looked(&store, "d/f", &seen) {
                        Looked::All(look) => look,
                        Looked::Behind(behind) => {
                            assert_eq!(behind, seen, "the rows name nothing else");
                            continue;
                        }
                    };
                    let above = list_of(&look.directories[0].1);
                    let its = list_of(&look.there.unwrap());
                    assert_eq!(above, its);
                    at = its.unwrap().parse().unwrap();
                    assert!(at >= asked, "{at} of {asked}");

                    let Looked::All(all) = below(&store, "d/", &seen) else {
                        continue;
                    };
                    let above = list_of(&all.directories[0].1).unwrap();
                    let its = &all.things[0].1.object.node.judged_by;
                    let above_is_of = SequenceNumber(above.parse().unwrap());
                    assert_eq!(*its, JudgedBy::of([(S, above_is_of)]));
                    assert!(above.parse::<u64>().unwrap() >= at);
                }
            }
        });
    }
}

/// ADR-059 D7: what the removal of a directory was judged by counts for all that its
/// shard says, since it no longer has a row. That of a file does not.
#[tokio::test]
async fn a_removed_directory_leaves_what_it_was_judged_by() {
    let third = ShardId(uuid::Uuid::from_u128(0x5003));
    let remove = |file, name, by| {
        let payload = noted(enc_change(file, name, None), None, by);
        (OperationType::Rename, payload)
    };
    let away = |file, from, to, by| {
        let payload = noted(enc_change(file, from, Some(to)), None, by);
        (OperationType::Rename, payload)
    };
    let (_dir, stores) = replicas(vec![
        mkdir(1, "d", "alice"),
        mkdir(2, "e", "alice"),
        made(3, "f", NameCondition::Any, None),
        remove(3, "f", seen(N, 9)),
    ])
    .await;
    let nothing = JudgedBy::default();
    for store in &stores {
        assert_eq!(behind(store, "none", &nothing), nothing);
    }
    let (_dir, stores) = replicas(vec![
        mkdir(1, "d", "alice"),
        mkdir(2, "e", "alice"),
        remove(1, "d", seen(N, 7)),
        away(2, "e", "g", seen(third, 5)),
    ])
    .await;
    let (_more, receivers) = self::stores();
    let base = stores[1].with_storage_locked(|s| s.export_shard_base(S).unwrap());
    let all = JudgedBy::of([(N, SequenceNumber(7)), (third, SequenceNumber(5))]);
    assert_eq!(base.gone, all);
    let fetched = super::in_process_fetch(Arc::clone(&stores[1]));
    let fetched = fetched(S, SequenceNumber(4)).await.unwrap();
    assert_eq!(fetched.gone, base.gone);
    for store in &receivers {
        store.with_storage_locked(|s| s.install_shard_base(fetched.clone(), &[]).unwrap());
    }
    for store in stores.iter().chain(&receivers) {
        // `g` has the positions of its rename in its own row, too.
        for name in ["none", "g/x"] {
            assert_eq!(behind(store, name, &nothing), all, "{name}");
        }
        // Nor does a look that has no business with the shard ask for it.
        let other = store.look(NS, "none", &nothing, &[N], &key()).unwrap();
        assert!(matches!(other, Looked::All(_)));
    }
}

/// Its list may have been changed after somebody else's removal of it was judged. So
/// what its row was judged by counts as well.
#[tokio::test]
async fn a_removed_directory_leaves_what_its_row_was_judged_by() {
    let directory = |file, name, at| {
        let node = NodeKind::Directory;
        let payload = noted(enc_node(id(file), name, node), None, seen(N, at));
        (OperationType::Create, payload)
    };
    let change = |file, from, to| {
        let payload = noted(enc_change(file, from, to), None, seen(N, 7));
        (OperationType::Rename, payload)
    };
    for (last, at) in [
        (change(1, "d", None), 9),
        (change(1, "d", Some("free")), 9),
        (change(1, "d", Some("e")), 11),
    ] {
        let made = vec![directory(1, "d", 9), directory(2, "e", 11), last];
        let (_dir, stores) = replicas(made).await;
        for store in &stores {
            let left = behind(store, "none", &JudgedBy::default());
            assert_eq!(left, seen(N, at));
        }
    }
}

/// A node can have applied a cut before it hears from the control plane that there is a
/// new shard. Whoever looks then names the old one only.
#[tokio::test]
async fn a_look_asks_a_new_shard_that_its_caller_has_not_heard_of() {
    let (op, make) = mkdir(1, "d", "alice");
    let log = vec![delta(1, op, [0; 32], make), cut(2, N, MID)];
    let log = node(vec![log_of(S, &[], log)]);
    let (_dir, stores) = stores();
    for store in &stores {
        let mut hydrator = hydrator(store, S);
        while hydrator.last_applied().0 < 2 {
            hydrator.poll(&log).await;
        }
        let looked = |store: &CompositionStore| {
            let look = store.look(NS, "none", &JudgedBy::default(), &[S], &key());
            look.unwrap()
        };
        let Looked::All(look) = looked(store) else {
            panic!("nothing is missing yet")
        };
        assert_eq!(look.seen.positions().len(), 2, "both are named");
        // The new shard removes a directory that was judged by a later position of the
        // old one.
        let base = store.with_storage_locked(|s| s.export_shard_base(N).unwrap());
        let gone = crate::persistent::ShardBase {
            gone: seen(S, 9),
            ..base
        };
        store.with_storage_locked(|s| s.install_shard_base(gone, &[]).unwrap());
        let Looked::Behind(behind) = looked(store) else {
            panic!("it does not ask the new shard")
        };
        assert_eq!(behind, seen(S, 9));
    }
}

/// The shard that takes rows over says of them what the old one did.
#[tokio::test]
async fn a_new_shard_remembers_the_directories_that_were_removed() {
    let third = ShardId(uuid::Uuid::from_u128(0x5003));
    let (op, make) = mkdir(1, "d", "alice");
    let gone = noted(enc_change(1, "d", None), None, seen(third, 7));
    let log = vec![
        delta(1, op, [0; 32], make),
        delta(2, OperationType::Rename, [0; 32], gone),
        cut(3, N, MID),
    ];
    let log = node(vec![log_of(S, &[], log)]);
    let (_dir, stores) = stores();
    for store in &stores {
        let mut hydrator = hydrator(store, S);
        while hydrator.last_applied().0 < 3 {
            hydrator.poll(&log).await;
        }
        for shard in [S, N] {
            let look = store.look(NS, "none", &JudgedBy::default(), &[shard], &key());
            let Looked::Behind(behind) = look.unwrap() else {
                panic!("{shard:?} says nothing")
            };
            assert_eq!(behind, seen(third, 7));
        }
    }
}
