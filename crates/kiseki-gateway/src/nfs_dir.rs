//! Locks for the names that an NFS request changes. A name is the path from
//! the namespace root, `a/x`, as an S3 key is.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kiseki_common::locks::LockOrDie;

/// One lock per name in use. Whoever changes what a name leads to holds it
/// alone from its look at the name until this node has applied the change, so
/// the requests of this node see each other's. It shares the lock of the
/// directory, which is then neither removed nor renamed meanwhile.
#[derive(Default)]
pub(crate) struct NameLocks {
    held: Mutex<HashMap<String, Arc<tokio::sync::RwLock<()>>>>,
}

/// A locked name; dropping it unlocks.
struct NameGuard<'a> {
    locks: &'a NameLocks,
    name: String,
    lock: Option<Arc<tokio::sync::RwLock<()>>>,
    guard: Option<Held>,
}

#[allow(dead_code)] // held, not read
enum Held {
    Alone(tokio::sync::OwnedRwLockWriteGuard<()>),
    Shared(tokio::sync::OwnedRwLockReadGuard<()>),
}

/// Locked names and their directories.
pub(crate) struct NamesLocked<'a>(#[allow(dead_code)] Vec<NameGuard<'a>>);

/// The directory a path is in; `None` for the namespace root.
pub(crate) fn parent_of(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(dir, _)| dir)
}

impl NameLocks {
    async fn one(&self, name: &str, alone: bool) -> NameGuard<'_> {
        let lock = {
            let mut held = self.held.lock().lock_or_die("nfs_dir.names");
            Arc::clone(held.entry(name.to_owned()).or_default())
        };
        // Made first, so that a caller that stops waiting cleans up too.
        let mut guard = NameGuard {
            locks: self,
            name: name.to_owned(),
            lock: Some(Arc::clone(&lock)),
            guard: None,
        };
        guard.guard = Some(if alone {
            Held::Alone(lock.write_owned().await)
        } else {
            Held::Shared(lock.read_owned().await)
        });
        guard
    }

    /// Lock names. Everybody takes them in the same order.
    async fn all(&self, names: &[&str]) -> NamesLocked<'_> {
        let mut wanted = std::collections::BTreeMap::new();
        for dir in names.iter().filter_map(|name| parent_of(name)) {
            wanted.insert(dir, false);
        }
        wanted.extend(names.iter().map(|name| (*name, true)));
        let mut locked = Vec::with_capacity(wanted.len());
        for (name, alone) in wanted {
            locked.push(self.one(name, alone).await);
        }
        NamesLocked(locked)
    }

    /// Whether anybody has the name locked, or waits for it.
    pub(crate) fn is_held(&self, name: &str) -> bool {
        let held = self.held.lock().lock_or_die("nfs_dir.names");
        held.contains_key(name)
    }

    pub(crate) async fn lock(&self, name: &str) -> NamesLocked<'_> {
        self.all(&[name]).await
    }

    /// Lock two names.
    pub(crate) async fn lock_both(&self, a: &str, b: &str) -> NamesLocked<'_> {
        self.all(&[a, b]).await
    }
}

impl Drop for NameGuard<'_> {
    fn drop(&mut self) {
        let mut held = self.locks.held.lock().lock_or_die("nfs_dir.names");
        self.guard = None;
        self.lock = None;
        // Nobody else holds it or waits for it.
        if held
            .get(&self.name)
            .is_some_and(|l| Arc::strong_count(l) == 1)
        {
            held.remove(&self.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two names are locked in one order whichever way they are given, and a
    /// lock nobody has or waits for leaves nothing behind.
    #[tokio::test]
    async fn names_are_locked_one_at_a_time() {
        let locks = Arc::new(NameLocks::default());
        let both = locks.lock_both("b", "a").await;
        let (other, order) = (Arc::clone(&locks), Arc::new(Mutex::new(Vec::new())));
        let seen = Arc::clone(&order);
        let waiter = tokio::spawn(async move {
            let _both = other.lock_both("a", "b").await;
            seen.lock().unwrap().push("second");
        });
        let gives_up = tokio::time::timeout(std::time::Duration::from_millis(20), locks.lock("a"));
        assert!(gives_up.await.is_err());
        order.lock().unwrap().push("first");
        drop(both);
        waiter.await.unwrap();
        assert_eq!(*order.lock().unwrap(), ["first", "second"]);
        assert_eq!(locks.lock_both("a", "a").await.0.len(), 1);
        assert_eq!(locks.held.lock().unwrap().len(), 0);
    }

    /// Files are made in a directory side by side, but not while it goes.
    #[tokio::test]
    async fn a_directory_is_locked_while_a_name_in_it_is() {
        let locks = NameLocks::default();
        let soon = std::time::Duration::from_millis(20);
        let file = locks.lock("d/x").await;
        let sibling = tokio::time::timeout(soon, locks.lock("d/y")).await;
        assert!(sibling.is_ok());
        drop(sibling);
        for (from, to) in [("d", "d"), ("d", "e"), ("e", "d")] {
            let moved = tokio::time::timeout(soon, locks.lock_both(from, to));
            assert!(moved.await.is_err(), "{from} {to}");
        }
        drop(file);
        locks.lock("d").await;
        assert_eq!(locks.held.lock().unwrap().len(), 0);
    }
}
