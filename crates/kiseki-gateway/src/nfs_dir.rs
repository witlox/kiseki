//! NFS directory index — maps filenames to composition IDs within a namespace.
//!
//! Provides the lookup layer needed for NFS LOOKUP, READDIR, and CREATE
//! operations. A name is the path from the namespace root, `a/x`, as an S3
//! key is.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kiseki_common::ids::{CompositionId, NamespaceId};

use super::nfs_ops::FileHandle;
use kiseki_common::locks::LockOrDie;

/// A directory entry mapping a name to a file handle and composition.
#[derive(Clone, Debug)]
pub struct DirEntry {
    /// The path from the namespace root.
    pub name: String,
    /// NFS file handle (32 bytes).
    pub file_handle: FileHandle,
    /// Composition this file maps to.
    pub composition_id: CompositionId,
    /// File size in bytes.
    pub size: u64,
    /// The name is kept in this index only: a directory, a symlink,
    /// or a file nothing was stored of yet. Any other name is in the
    /// log, and the replicated name index says whether it still exists.
    pub local: bool,
}

/// A file of this index. It outlives a flush, which gives the file a new
/// object, and a rename.
type FileId = u64;

/// One lock per name in use. Whoever changes what a name leads to holds it
/// alone from before the log until `dir_index` follows, so on this node the
/// two change in the same order. It shares the lock of the directory, which is
/// then neither removed nor renamed meanwhile.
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

    pub(crate) async fn lock(&self, name: &str) -> NamesLocked<'_> {
        self.all(&[name]).await
    }

    /// Lock the name that `name_now` gives, which may change while this waits.
    /// `None` if there is no name.
    pub(crate) async fn lock_current(
        &self,
        name_now: impl Fn() -> Option<String>,
    ) -> Option<(String, NamesLocked<'_>)> {
        loop {
            let name = name_now()?;
            let guard = self.lock(&name).await;
            if name_now().as_ref() == Some(&name) {
                return Some((name, guard));
            }
        }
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

/// Per-namespace directory state. Handles lead to the file and not to its
/// name, so a rename costs the same however many handles a file has.
#[derive(Default)]
struct NamespaceDir {
    by_name: HashMap<String, FileId>,
    files: HashMap<FileId, Named>,
    by_handle: HashMap<FileHandle, FileId>,
    last: FileId,
}

/// A file and the handles it had before: a flush gives the file a new handle,
/// and a client that has it open keeps the one it opened.
struct Named {
    entry: DirEntry,
    earlier: Vec<FileHandle>,
}

impl Named {
    fn handles(&self) -> impl Iterator<Item = &FileHandle> {
        self.earlier.iter().chain([&self.entry.file_handle])
    }
}

impl NamespaceDir {
    fn at(&self, name: &str) -> Option<DirEntry> {
        Some(self.files.get(self.by_name.get(name)?)?.entry.clone())
    }

    /// The handles that lead to a file.
    fn handles(&self, id: FileId) -> Vec<FileHandle> {
        let leads_here = |fh: &&FileHandle| self.by_handle.get(*fh) == Some(&id);
        let file = self.files.get(&id);
        file.map_or_else(Vec::new, |n| {
            n.handles().filter(leads_here).copied().collect()
        })
    }

    /// Forget the file `name`: none of its handles has a name afterwards.
    fn forget(&mut self, name: &str) -> bool {
        let Some(id) = self.by_name.remove(name) else {
            return false;
        };
        for fh in self.handles(id) {
            self.by_handle.remove(&fh);
        }
        self.files.remove(&id);
        true
    }

    fn rename(&mut self, file: FileId, new_name: &str) {
        self.forget(new_name);
        if let Some(named) = self.files.get_mut(&file) {
            self.by_name.remove(&named.entry.name);
            new_name.clone_into(&mut named.entry.name);
            self.by_name.insert(new_name.to_owned(), file);
        }
    }

    /// Put a new file on `name`, in place of the one that has it.
    fn put(&mut self, name: &str, fh: FileHandle, object: CompositionId, size: u64, local: bool) {
        self.forget(name);
        self.last += 1;
        let entry = DirEntry {
            name: name.to_owned(),
            file_handle: fh,
            composition_id: object,
            size,
            local,
        };
        let earlier = Vec::new();
        self.by_name.insert(name.to_owned(), self.last);
        self.by_handle.insert(fh, self.last);
        self.files.insert(self.last, Named { entry, earlier });
    }

    /// Give a file the object that is stored of it now. It stays the same
    /// file, so its handles keep leading to it.
    fn restore(&mut self, id: FileId, fh: FileHandle, object: CompositionId, size: u64) {
        let Some(named) = self.files.get_mut(&id) else {
            return;
        };
        if named.entry.file_handle != fh {
            named.earlier.push(named.entry.file_handle);
            named.entry.file_handle = fh;
        }
        self.by_handle.insert(fh, id);
        named.entry.composition_id = object;
        named.entry.size = size;
        named.entry.local = false;
    }
}

/// Directory index — maps (namespace, filename) to directory entries.
///
/// Thread-safe via `Mutex`. Shared between NFS CREATE (writer) and
/// NFS LOOKUP / READDIR (readers).
pub struct DirectoryIndex {
    entries: Mutex<HashMap<NamespaceId, NamespaceDir>>,
}

impl DirectoryIndex {
    /// Create an empty directory index.
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn with<T>(&self, ns: NamespaceId, f: impl FnOnce(&mut NamespaceDir) -> T) -> T {
        let mut entries = self.entries.lock().lock_or_die("nfs_dir.unknown");
        f(entries.entry(ns).or_default())
    }

    /// Put a file on a name that is kept in this index only, see
    /// [`DirEntry::local`]. The handles of the file it replaces lose the name.
    pub fn insert(
        &self,
        ns: NamespaceId,
        name: &str,
        file_handle: FileHandle,
        composition_id: CompositionId,
        size: u64,
    ) {
        self.with(ns, |dir| {
            dir.put(name, file_handle, composition_id, size, true);
        });
    }

    /// Put a new file on a name that the log has.
    pub fn insert_stored(
        &self,
        ns: NamespaceId,
        name: &str,
        file_handle: FileHandle,
        composition_id: CompositionId,
        size: u64,
    ) {
        self.with(ns, |dir| {
            dir.put(name, file_handle, composition_id, size, false);
        });
    }

    /// The object of `name` is another one than this index knew: another node
    /// or another surface stored it. A handle that is open on the name keeps
    /// it, as when nobody had looked the name up in between.
    ///
    /// An object has one name in the log. If this index has it under another,
    /// another node renamed the file, and it moves here too.
    pub fn adopt(
        &self,
        ns: NamespaceId,
        name: &str,
        file_handle: FileHandle,
        composition_id: CompositionId,
        size: u64,
    ) {
        self.with(ns, |dir| {
            let there = dir.by_name.get(name).copied();
            let renamed = dir.by_handle.get(&file_handle).copied().filter(|id| {
                let entry = dir.files.get(id).map(|n| &n.entry);
                entry.is_some_and(|e| !e.local && e.composition_id == composition_id)
            });
            if let Some(file) = renamed.filter(|file| Some(*file) != there) {
                let open = there.map_or_else(Vec::new, |there| dir.handles(there));
                dir.rename(file, name);
                for fh in open {
                    dir.by_handle.insert(fh, file);
                    if let Some(named) = dir.files.get_mut(&file) {
                        named.earlier.push(fh);
                    }
                }
            }
            match dir.by_name.get(name).copied() {
                Some(file) => dir.restore(file, file_handle, composition_id, size),
                None => dir.put(name, file_handle, composition_id, size, false),
            }
        });
    }

    /// Give the file that `flushed` leads to the object a flush made of it.
    pub fn update(
        &self,
        ns: NamespaceId,
        flushed: &FileHandle,
        file_handle: FileHandle,
        composition_id: CompositionId,
        size: u64,
    ) {
        self.with(ns, |dir| {
            if let Some(file) = dir.by_handle.get(flushed).copied() {
                dir.restore(file, file_handle, composition_id, size);
            }
        });
    }

    /// Reverse-lookup: find the name for a file handle in a namespace.
    /// O(1) via the `by_handle` reverse index.
    pub fn name_for(&self, ns: NamespaceId, fh: &FileHandle) -> Option<String> {
        self.with(ns, |dir| {
            let file = dir.by_handle.get(fh)?;
            Some(dir.files.get(file)?.entry.name.clone())
        })
    }

    /// Look up a file by name in a namespace.
    pub fn lookup(&self, ns: NamespaceId, name: &str) -> Option<DirEntry> {
        self.with(ns, |dir| dir.at(name))
    }

    /// List all files in a namespace.
    pub fn list(&self, ns: NamespaceId) -> Vec<DirEntry> {
        self.with(ns, |dir| {
            dir.files.values().map(|n| n.entry.clone()).collect()
        })
    }

    /// Remove a file from the namespace directory.
    pub fn remove(&self, ns: NamespaceId, name: &str) -> bool {
        self.with(ns, |dir| dir.forget(name))
    }

    /// Forget every name of a namespace; how many there were.
    pub fn clear(&self, ns: NamespaceId) -> usize {
        let mut entries = self.entries.lock().lock_or_die("nfs_dir.unknown");
        entries.remove(&ns).map_or(0, |dir| dir.by_name.len())
    }

    /// Every handle that leads to the file `name`.
    pub fn handles(&self, ns: NamespaceId, name: &str) -> Vec<FileHandle> {
        self.with(ns, |dir| {
            let file = dir.by_name.get(name);
            file.map_or_else(Vec::new, |id| dir.handles(*id))
        })
    }

    /// Rename a file within a namespace. All its handles follow, and those of
    /// a file it replaces no longer have a name.
    pub fn rename(&self, ns: NamespaceId, old_name: &str, new_name: &str) {
        self.with(ns, |dir| {
            let file = dir.by_name.get(old_name).copied();
            if let Some(file) = file.filter(|_| old_name != new_name) {
                dir.rename(file, new_name);
            }
        });
    }

    /// Number of files in a namespace.
    pub fn count(&self, ns: NamespaceId) -> usize {
        self.with(ns, |dir| dir.by_name.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ns1() -> NamespaceId {
        NamespaceId(uuid::Uuid::from_u128(1))
    }

    fn ns2() -> NamespaceId {
        NamespaceId(uuid::Uuid::from_u128(2))
    }

    fn comp(n: u128) -> CompositionId {
        CompositionId(uuid::Uuid::from_u128(n))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn insert_and_lookup() {
        let idx = DirectoryIndex::new();
        let fh = [0x42u8; 32];
        idx.insert(ns1(), "file.txt", fh, comp(100), 1024);

        let entry = idx.lookup(ns1(), "file.txt").unwrap();
        assert_eq!(entry.name, "file.txt");
        assert_eq!(entry.file_handle, fh);
        assert_eq!(entry.composition_id, comp(100));
        assert_eq!(entry.size, 1024);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lookup_miss() {
        let idx = DirectoryIndex::new();
        assert!(idx.lookup(ns1(), "nope").is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_entries() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "a.txt", [1; 32], comp(1), 10);
        idx.insert(ns1(), "b.txt", [2; 32], comp(2), 20);
        idx.insert(ns2(), "c.txt", [3; 32], comp(3), 30);

        let ns1_files = idx.list(ns1());
        assert_eq!(ns1_files.len(), 2);

        let ns2_files = idx.list(ns2());
        assert_eq!(ns2_files.len(), 1);

        let empty = idx.list(NamespaceId(uuid::Uuid::from_u128(99)));
        assert!(empty.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remove_entry() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "delete_me.txt", [1; 32], comp(1), 10);
        assert_eq!(idx.count(ns1()), 1);

        assert!(idx.remove(ns1(), "delete_me.txt"));
        assert_eq!(idx.count(ns1()), 0);
        assert!(idx.lookup(ns1(), "delete_me.txt").is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remove_nonexistent() {
        let idx = DirectoryIndex::new();
        assert!(!idx.remove(ns1(), "nope"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rename_entry() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "old.txt", [1; 32], comp(1), 10);

        idx.rename(ns1(), "old.txt", "new.txt");
        assert!(idx.lookup(ns1(), "old.txt").is_none());
        let entry = idx.lookup(ns1(), "new.txt").unwrap();
        assert_eq!(entry.composition_id, comp(1));
        assert_eq!(entry.name, "new.txt");
    }

    /// Another node renamed a file that is open here. Its writer goes on
    /// under the new name, as does one that had the replaced file open.
    #[test]
    fn an_object_found_under_another_name_takes_its_file_there() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "tmp", [9; 32], comp(9), 0);
        idx.update(ns1(), &[9; 32], [1; 32], comp(1), 1);
        idx.insert_stored(ns1(), "final", [2; 32], comp(2), 2);
        idx.adopt(ns1(), "final", [1; 32], comp(1), 1);
        for fh in [[9; 32], [1; 32], [2; 32]] {
            assert_eq!(idx.name_for(ns1(), &fh), Some("final".into()));
        }
        assert!(idx.lookup(ns1(), "tmp").is_none());
        // And back.
        idx.adopt(ns1(), "tmp", [1; 32], comp(1), 1);
        assert_eq!(idx.name_for(ns1(), &[1; 32]), Some("tmp".into()));
        assert!(idx.lookup(ns1(), "final").is_none());
    }

    /// What another surface stored takes the place of the object, and a
    /// handle that is open on the name keeps it.
    #[test]
    fn an_adopted_object_keeps_the_handles_of_the_name() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "f", [9; 32], comp(9), 0);
        idx.update(ns1(), &[9; 32], [2; 32], comp(2), 2);
        idx.adopt(ns1(), "f", [3; 32], comp(3), 3);
        assert_eq!(idx.lookup(ns1(), "f").unwrap().composition_id, comp(3));
        for fh in [[9; 32], [2; 32], [3; 32]] {
            assert_eq!(idx.name_for(ns1(), &fh), Some("f".into()));
        }
    }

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

    #[tokio::test(flavor = "multi_thread")]
    async fn name_for_reverse_lookup() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "a.txt", [1; 32], comp(1), 10);
        idx.insert(ns1(), "b.txt", [2; 32], comp(2), 20);

        assert_eq!(idx.name_for(ns1(), &[1; 32]), Some("a.txt".into()));
        assert_eq!(idx.name_for(ns1(), &[2; 32]), Some("b.txt".into()));
        assert_eq!(idx.name_for(ns1(), &[3; 32]), None);
        // Reverse lookup respects namespace isolation.
        assert_eq!(idx.name_for(ns2(), &[1; 32]), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn name_for_after_remove() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "a.txt", [1; 32], comp(1), 10);
        assert_eq!(idx.name_for(ns1(), &[1; 32]), Some("a.txt".into()));

        idx.remove(ns1(), "a.txt");
        assert_eq!(idx.name_for(ns1(), &[1; 32]), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn name_for_after_rename() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "old.txt", [1; 32], comp(1), 10);
        idx.rename(ns1(), "old.txt", "new.txt");

        assert_eq!(idx.name_for(ns1(), &[1; 32]), Some("new.txt".into()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn insert_reuses_name_with_new_handle() {
        // Another file on the name: a handle of the one it replaces must not
        // lead to it, or that handle's next flush would overwrite it.
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "a.txt", [1; 32], comp(1), 10);
        assert_eq!(idx.name_for(ns1(), &[1; 32]), Some("a.txt".into()));

        idx.insert(ns1(), "a.txt", [2; 32], comp(2), 20);
        assert_eq!(idx.name_for(ns1(), &[2; 32]), Some("a.txt".into()));
        assert_eq!(idx.name_for(ns1(), &[1; 32]), None);
    }

    /// A flush is the same file: the handle its writer opened keeps the name,
    /// follows a rename, and loses it with the file.
    #[test]
    fn a_flushed_file_keeps_the_names_of_its_handles() {
        let idx = DirectoryIndex::new();
        let (opened, first, second) = ([1; 32], [2; 32], [3; 32]);
        idx.insert(ns1(), "a", opened, comp(1), 0);
        idx.update(ns1(), &opened, first, comp(2), 4);
        idx.update(ns1(), &opened, second, comp(3), 8);
        assert_eq!(idx.handles(ns1(), "a"), vec![opened, first, second]);
        idx.rename(ns1(), "a", "b");
        for fh in [opened, first, second] {
            assert_eq!(idx.name_for(ns1(), &fh), Some("b".into()));
        }
        assert!(idx.remove(ns1(), "b"));
        for fh in [opened, first, second] {
            assert_eq!(idx.name_for(ns1(), &fh), None);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn namespace_isolation() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "shared_name.txt", [1; 32], comp(1), 10);
        idx.insert(ns2(), "shared_name.txt", [2; 32], comp(2), 20);

        let e1 = idx.lookup(ns1(), "shared_name.txt").unwrap();
        let e2 = idx.lookup(ns2(), "shared_name.txt").unwrap();
        assert_ne!(e1.composition_id, e2.composition_id);
    }
}
