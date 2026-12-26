//! What the log does with rights lists (`I-Acc7`, ADR-059 D5).

use kiseki_common::ids::SequenceNumber;
use kiseki_common::rights::{AppliesTo, Entry, Right, Rights, Who};

use super::split::{at, cut, delta, hydrator, log_of, node, rows, stores, MID, N, NS, S};
use super::*;
use crate::node::{NodeCreate, NodeKind};
use crate::rights::{JudgedBy, RightsNote, StoredList};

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

/// Whatever brings the first Create into the log again.
#[tokio::test]
async fn an_object_that_gets_its_name_again_has_the_list_of_now() {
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
        assert_eq!(found(&store, "n"), Some(mine(1, "alice alone")));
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
