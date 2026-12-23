//! NFS directory index — maps filenames to composition IDs within a namespace.
//!
//! Provides the lookup layer needed for NFS LOOKUP, READDIR, and CREATE
//! operations. Each namespace has its own directory tree (flat for MVP,
//! hierarchical later).

use std::collections::HashMap;
use std::sync::Mutex;

use kiseki_common::ids::{CompositionId, NamespaceId};

use super::nfs_ops::FileHandle;
use kiseki_common::locks::LockOrDie;

/// A directory entry mapping a name to a file handle and composition.
#[derive(Clone, Debug)]
pub struct DirEntry {
    /// Human-readable filename.
    pub name: String,
    /// NFS file handle (32 bytes).
    pub file_handle: FileHandle,
    /// Composition this file maps to.
    pub composition_id: CompositionId,
    /// File size in bytes.
    pub size: u64,
}

/// Per-namespace directory state. Holds the forward `name → entry`
/// map plus a `fh → name` reverse index so `name_for` is O(1)
/// instead of a linear scan over every file in the namespace.
#[derive(Default)]
struct NamespaceDir {
    by_name: HashMap<String, DirEntry>,
    by_handle: HashMap<FileHandle, String>,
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

    /// Insert a file into the namespace directory.
    pub fn insert(
        &self,
        ns: NamespaceId,
        name: String,
        file_handle: FileHandle,
        composition_id: CompositionId,
        size: u64,
    ) {
        let mut entries = self.entries.lock().lock_or_die("nfs_dir.unknown");
        let dir = entries.entry(ns).or_default();
        // If a previous entry with this name had a different fh,
        // drop the stale fh→name back-edge so the reverse index
        // doesn't keep pointing at a name that no longer exists.
        if let Some(prev) = dir.by_name.get(&name) {
            if prev.file_handle != file_handle {
                dir.by_handle.remove(&prev.file_handle);
            }
        }
        dir.by_handle.insert(file_handle, name.clone());
        dir.by_name.insert(
            name.clone(),
            DirEntry {
                name,
                file_handle,
                composition_id,
                size,
            },
        );
    }

    /// Reverse-lookup: find the name for a file handle in a namespace.
    /// O(1) via the `by_handle` reverse index.
    pub fn name_for(&self, ns: NamespaceId, fh: &FileHandle) -> Option<String> {
        let entries = self.entries.lock().lock_or_die("nfs_dir.unknown");
        entries
            .get(&ns)
            .and_then(|dir| dir.by_handle.get(fh).cloned())
    }

    /// Look up a file by name in a namespace.
    pub fn lookup(&self, ns: NamespaceId, name: &str) -> Option<DirEntry> {
        let entries = self.entries.lock().lock_or_die("nfs_dir.unknown");
        entries
            .get(&ns)
            .and_then(|dir| dir.by_name.get(name).cloned())
    }

    /// List all files in a namespace.
    pub fn list(&self, ns: NamespaceId) -> Vec<DirEntry> {
        let entries = self.entries.lock().lock_or_die("nfs_dir.unknown");
        entries
            .get(&ns)
            .map(|dir| dir.by_name.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Remove a file from the namespace directory.
    pub fn remove(&self, ns: NamespaceId, name: &str) -> bool {
        self.remove_where(ns, name, |_| true)
    }

    /// Remove a file only while its name still holds `composition_id`, so
    /// a file created or renamed onto the name meanwhile keeps its entry.
    pub fn remove_if_holds(
        &self,
        ns: NamespaceId,
        name: &str,
        composition_id: CompositionId,
    ) -> bool {
        self.remove_where(ns, name, |e| e.composition_id == composition_id)
    }

    fn remove_where(
        &self,
        ns: NamespaceId,
        name: &str,
        matches: impl FnOnce(&DirEntry) -> bool,
    ) -> bool {
        let mut entries = self.entries.lock().lock_or_die("nfs_dir.unknown");
        let Some(dir) = entries.get_mut(&ns) else {
            return false;
        };
        if !dir.by_name.get(name).is_some_and(matches) {
            return false;
        }
        let Some(entry) = dir.by_name.remove(name) else {
            return false;
        };
        dir.by_handle.remove(&entry.file_handle);
        true
    }

    /// Forget every name of a namespace; how many there were.
    pub fn clear(&self, ns: NamespaceId) -> usize {
        let mut entries = self.entries.lock().lock_or_die("nfs_dir.unknown");
        entries.remove(&ns).map_or(0, |dir| dir.by_name.len())
    }

    /// Rename a file within a namespace.
    pub fn rename(&self, ns: NamespaceId, old_name: &str, new_name: &str) -> bool {
        let mut entries = self.entries.lock().lock_or_die("nfs_dir.unknown");
        let Some(dir) = entries.get_mut(&ns) else {
            return false;
        };
        let Some(mut entry) = dir.by_name.remove(old_name) else {
            return false;
        };
        entry.name = new_name.to_owned();
        dir.by_handle.insert(entry.file_handle, new_name.to_owned());
        dir.by_name.insert(new_name.to_owned(), entry);
        true
    }

    /// Number of files in a namespace.
    pub fn count(&self, ns: NamespaceId) -> usize {
        let entries = self.entries.lock().lock_or_die("nfs_dir.unknown");
        entries.get(&ns).map_or(0, |dir| dir.by_name.len())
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

    /// REMOVE awaits the delete before it drops the entry; a file put on
    /// the name meanwhile must keep its own.
    #[test]
    fn remove_if_holds_leaves_a_newer_file_on_the_name() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "f".into(), [2; 32], comp(2), 1);
        assert!(!idx.remove_if_holds(ns1(), "f", comp(1)));
        assert_eq!(idx.lookup(ns1(), "f").unwrap().composition_id, comp(2));
        assert!(idx.remove_if_holds(ns1(), "f", comp(2)));
        assert!(idx.lookup(ns1(), "f").is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn insert_and_lookup() {
        let idx = DirectoryIndex::new();
        let fh = [0x42u8; 32];
        idx.insert(ns1(), "file.txt".into(), fh, comp(100), 1024);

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
        idx.insert(ns1(), "a.txt".into(), [1; 32], comp(1), 10);
        idx.insert(ns1(), "b.txt".into(), [2; 32], comp(2), 20);
        idx.insert(ns2(), "c.txt".into(), [3; 32], comp(3), 30);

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
        idx.insert(ns1(), "delete_me.txt".into(), [1; 32], comp(1), 10);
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
        idx.insert(ns1(), "old.txt".into(), [1; 32], comp(1), 10);

        assert!(idx.rename(ns1(), "old.txt", "new.txt"));
        assert!(idx.lookup(ns1(), "old.txt").is_none());
        let entry = idx.lookup(ns1(), "new.txt").unwrap();
        assert_eq!(entry.composition_id, comp(1));
        assert_eq!(entry.name, "new.txt");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rename_nonexistent() {
        let idx = DirectoryIndex::new();
        assert!(!idx.rename(ns1(), "nope", "also_nope"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn name_for_reverse_lookup() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "a.txt".into(), [1; 32], comp(1), 10);
        idx.insert(ns1(), "b.txt".into(), [2; 32], comp(2), 20);

        assert_eq!(idx.name_for(ns1(), &[1; 32]), Some("a.txt".into()));
        assert_eq!(idx.name_for(ns1(), &[2; 32]), Some("b.txt".into()));
        assert_eq!(idx.name_for(ns1(), &[3; 32]), None);
        // Reverse lookup respects namespace isolation.
        assert_eq!(idx.name_for(ns2(), &[1; 32]), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn name_for_after_remove() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "a.txt".into(), [1; 32], comp(1), 10);
        assert_eq!(idx.name_for(ns1(), &[1; 32]), Some("a.txt".into()));

        idx.remove(ns1(), "a.txt");
        assert_eq!(idx.name_for(ns1(), &[1; 32]), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn name_for_after_rename() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "old.txt".into(), [1; 32], comp(1), 10);
        idx.rename(ns1(), "old.txt", "new.txt");

        assert_eq!(idx.name_for(ns1(), &[1; 32]), Some("new.txt".into()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn insert_reuses_name_with_new_handle() {
        // Repointing a name at a fresh fh — e.g. flush_writes in
        // nfs_ops.rs creates a new composition and re-inserts the
        // same name with a different fh. The old fh's reverse
        // back-edge must not survive, otherwise name_for(old_fh)
        // would still return the name and confuse subsequent
        // flushes.
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "a.txt".into(), [1; 32], comp(1), 10);
        assert_eq!(idx.name_for(ns1(), &[1; 32]), Some("a.txt".into()));

        idx.insert(ns1(), "a.txt".into(), [2; 32], comp(2), 20);
        assert_eq!(idx.name_for(ns1(), &[2; 32]), Some("a.txt".into()));
        assert_eq!(idx.name_for(ns1(), &[1; 32]), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn namespace_isolation() {
        let idx = DirectoryIndex::new();
        idx.insert(ns1(), "shared_name.txt".into(), [1; 32], comp(1), 10);
        idx.insert(ns2(), "shared_name.txt".into(), [2; 32], comp(2), 20);

        let e1 = idx.lookup(ns1(), "shared_name.txt").unwrap();
        let e2 = idx.lookup(ns2(), "shared_name.txt").unwrap();
        assert_ne!(e1.composition_id, e2.composition_id);
    }
}
