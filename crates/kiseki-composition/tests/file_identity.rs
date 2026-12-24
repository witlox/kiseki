//! I-V2: the store says which file has a name, and where a file is now. Both
//! stores, however the changes are cut into batches, agree with a table that
//! keeps one row per name.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::HashMap;

use common::name_key::sealed;
use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::time::HybridLogicalClock;
use kiseki_composition::composition::Composition;
use kiseki_composition::persistent::{
    CompositionStorage, FileRule, FjallStorage, HydrationBatch, MemoryStorage, NameOp,
};
use kiseki_log::intent::PerspectiveSeq;
use proptest::prelude::*;

const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(0x5afe));
const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));
const NAMES: u8 = 4;
/// The first id that names no object, only files.
const MADE_UP: usize = 1000;

fn id(n: usize) -> CompositionId {
    CompositionId(uuid::Uuid::from_u128(n as u128 + 1))
}

fn name(n: u8) -> String {
    format!("n{n}")
}

fn seq(at: Option<u8>) -> Option<PerspectiveSeq> {
    at.map(|at| {
        PerspectiveSeq(HybridLogicalClock {
            physical_ms: u64::from(at),
            logical: 0,
            node_id: NodeId(1),
        })
    })
}

fn row(id: CompositionId) -> Composition {
    Composition {
        id,
        tenant_id: OrgId(uuid::Uuid::from_u128(7)),
        namespace_id: NS,
        shard_id: SHARD,
        chunks: Vec::new(),
        version: 1,
        size: 0,
        has_inline_data: false,
        content_type: None,
        chunk_plaintext_lens: Vec::new(),
        chunk_locations: Vec::new(),
        node: kiseki_composition::node::Node::default(),
    }
}

/// One change. Objects are counted by the order they were made in.
#[derive(Clone, Debug)]
enum Change {
    /// A new object takes a name.
    Create(u8, Option<u8>, bool),
    /// An object that was made before takes a name: a rename, or a Create
    /// that is applied once more.
    Bind(prop::sample::Index, u8, Option<u8>),
    Unbind(prop::sample::Index),
    /// The batch so far is applied.
    Cut,
    /// The same as a new object's, by the calls that take no batch.
    PutWithName(u8),
    Remove(prop::sample::Index),
    NameRemove(u8),
    /// The shard's rows go to a store that has none, which goes on.
    Move,
}

fn change() -> impl Strategy<Value = Change> {
    use prop::option::weighted;
    let any_index = any::<prop::sample::Index>;
    prop_oneof![
        6 => (0..NAMES, weighted(0.3, 0..5u8), prop::bool::weighted(0.2))
            .prop_map(|(n, s, own)| Change::Create(n, s, own)),
        6 => (any_index(), 0..NAMES, weighted(0.1, 0..5u8))
            .prop_map(|(i, n, s)| Change::Bind(i, n, s)),
        2 => any_index().prop_map(Change::Unbind),
        3 => Just(Change::Cut),
        1 => (0..NAMES).prop_map(Change::PutWithName),
        1 => any_index().prop_map(Change::Remove),
        1 => (0..NAMES).prop_map(Change::NameRemove),
        1 => Just(Change::Move),
    ]
}

/// What the stores must say: per name its object, its file and its stamp.
#[derive(Default)]
struct Table(HashMap<u8, (CompositionId, CompositionId, Option<u8>)>);

impl Table {
    fn bind(&mut self, id: CompositionId, name: u8, rule: FileRule, seq: Option<u8>) {
        let there = self.0.get(&name).copied();
        if seq.is_some() && there.is_some_and(|(_, _, stored)| stored > seq) {
            return;
        }
        let before = self.0.iter().find(|(_, row)| row.0 == id).map(|(n, _)| *n);
        let file = match (before, there) {
            // It goes with its object.
            (Some(before), _) => self.0.remove(&before).unwrap().1,
            (None, there) => match rule {
                // It goes to the object that takes its name.
                FileRule::GoesOn(own) => there.map_or(own, |(_, file, _)| file),
                FileRule::Starts(own) => own,
            },
        };
        self.0.insert(name, (id, file, seq));
    }

    fn unbind(&mut self, id: CompositionId) {
        self.0.retain(|_, row| row.0 != id);
    }

    fn assert_is(&self, store: &dyn CompositionStorage, made: usize) {
        for n in 0..NAMES {
            let key = sealed(NS, &name(n)).token;
            let row = self.0.get(&n);
            assert_eq!(store.name_lookup(NS, &key).unwrap(), row.map(|r| r.0));
            let named = store.file_named(NS, &key).unwrap();
            assert_eq!(named, row.map(|r| (r.0, r.1)));
            assert_eq!(
                store.name_seq_lookup(NS, &key).unwrap(),
                row.and_then(|r| seq(r.2))
            );
        }
        for file in (0..made).chain(MADE_UP..MADE_UP + 40).map(id) {
            let now = store.file_lookup(file).unwrap();
            let now = now.map(|f| (f.ns, f.name.token, f.object.id));
            let row = self.0.iter().find(|(_, row)| row.1 == file);
            let row = row.map(|(n, row)| (NS, sealed(NS, &name(*n)).token, row.0));
            assert_eq!(now, row, "file {file:?}");
        }
    }
}

fn run(changes: &[Change], fresh: impl Fn() -> Box<dyn CompositionStorage>) {
    let mut store = fresh();
    let mut table = Table::default();
    let mut made = 0;
    let mut applied = 0;
    let mut gone = std::collections::HashSet::new();
    let batch = |at: &mut u64| {
        *at += 1;
        HydrationBatch::advance(SHARD, SequenceNumber(*at))
    };
    let mut next = batch(&mut applied);
    for (at, change) in changes.iter().enumerate() {
        let bind = |id, n: u8, file, s| NameOp::Bind {
            ns: NS,
            name: sealed(NS, &name(n)),
            id,
            file,
            seq: seq(s),
        };
        match change {
            Change::Create(n, s, own) => {
                let file = if *own {
                    FileRule::Starts(id(made))
                } else {
                    FileRule::GoesOn(id(made))
                };
                next.puts.push(row(id(made)));
                next.name_ops.push(bind(id(made), *n, file, *s));
                table.bind(id(made), *n, file, *s);
                made += 1;
                continue;
            }
            Change::Bind(i, n, s) if made > 0 => {
                let old = id(i.index(made));
                if !gone.contains(&old) {
                    // As the log names it: by the position of the change.
                    let file = FileRule::GoesOn(id(MADE_UP + at));
                    next.name_ops.push(bind(old, *n, file, *s));
                    table.bind(old, *n, file, *s);
                }
                continue;
            }
            Change::Unbind(i) if made > 0 => {
                let old = id(i.index(made));
                next.name_ops.push(NameOp::Unbind(old));
                table.unbind(old);
                continue;
            }
            _ => {}
        }
        // The rest is not part of a batch.
        let ready = std::mem::replace(&mut next, batch(&mut applied));
        store.apply_hydration_batch(ready).unwrap();
        table.assert_is(&*store, made);
        match change {
            Change::PutWithName(n) => {
                store
                    .put_with_name(row(id(made)), NS, sealed(NS, &name(*n)))
                    .unwrap();
                table.bind(id(made), *n, FileRule::GoesOn(id(made)), None);
                next.owned.push(id(made));
                made += 1;
            }
            Change::Remove(i) if made > 0 => {
                let old = id(i.index(made));
                store.remove(old).unwrap();
                gone.insert(old);
                table.unbind(old);
            }
            Change::NameRemove(n) => {
                let key = sealed(NS, &name(*n)).token;
                store.name_remove(NS, &key).unwrap();
                table.0.remove(n);
            }
            Change::Move => {
                let base = store.export_shard_base(SHARD).unwrap();
                // Over the rows it came from, and into a store without any.
                store.install_shard_base(base.clone()).unwrap();
                table.assert_is(&*store, made);
                store = fresh();
                store.install_shard_base(base).unwrap();
            }
            _ => {}
        }
        table.assert_is(&*store, made);
    }
    store.apply_hydration_batch(next).unwrap();
    table.assert_is(&*store, made);
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]
    #[test]
    fn a_file_is_where_its_name_is_in_memory(
        changes in prop::collection::vec(change(), 1..40),
    ) {
        run(&changes, || Box::new(MemoryStorage::new()));
    }
}

proptest! {
    // Every case makes stores on the disk.
    #![proptest_config(ProptestConfig { cases: 12, ..ProptestConfig::default() })]
    #[test]
    fn a_file_is_where_its_name_is_on_disk(
        changes in prop::collection::vec(change(), 1..40),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let stores = std::cell::Cell::new(0);
        run(&changes, || {
            stores.set(stores.get() + 1);
            let store = FjallStorage::open(&dir.path().join(stores.get().to_string())).unwrap();
            Box::new(store.with_eventual_durability(true))
        });
    }
}
