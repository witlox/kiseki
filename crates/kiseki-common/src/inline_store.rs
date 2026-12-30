//! Inline object store trait (ADR-030, I-SF5).
//!
//! Abstracts small-file inline content storage. Implemented by
//! `SmallObjectStore` in `kiseki-chunk`. Used by both the Raft state
//! machine and the in-memory store in `kiseki-log` to offload inline
//! payloads on apply. The canonical key derivation
//! ([`derive_inline_key`]) lives here so both backends agree.

use crate::ids::ShardId;
use std::io;

/// What the bytes are kept by. The two kinds lie in tables of their own, because they leave in
/// different ways (I-SF6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InlineKey {
    /// A small object's, by the id of its content. Several objects can have the same.
    Object([u8; 32]),
    /// The payload of one entry of a shard's log ([`derive_inline_key`]). It leaves with the entry.
    Delta([u8; 32]),
}

/// Trait for inline small-file content storage.
///
/// The state machine calls `put` on apply to offload inline payloads
/// from memory to persistent storage. `get` is used during snapshot
/// building. `delete` is used during GC (I-SF6).
pub trait InlineStore: Send + Sync {
    /// Store inline content. Returns `true` if new, `false`
    /// if dedup hit.
    fn put(&self, key: &InlineKey, data: &[u8]) -> io::Result<bool>;

    /// Batched variant of [`InlineStore::put`] — the Raft state
    /// machine submits every inline payload of one applied entry in
    /// a single call so a durable backend amortises one commit
    /// across the batch instead of N independent puts (#212).
    /// Returns the number of newly-stored entries (dedup hits are
    /// skipped, mirroring `put`'s `false`).
    fn put_many(&self, items: &[(InlineKey, &[u8])]) -> io::Result<u64> {
        let mut new_count = 0;
        for (key, data) in items {
            if self.put(key, data)? {
                new_count += 1;
            }
        }
        Ok(new_count)
    }

    /// Retrieve inline content. Returns `None` if not found.
    fn get(&self, key: &InlineKey) -> io::Result<Option<Vec<u8>>>;

    /// Delete inline content. Returns `true` if entry existed.
    fn delete(&self, key: &InlineKey) -> io::Result<bool>;

    /// Batched variant of [`InlineStore::delete`] — the Raft state
    /// machine prunes EVERY inline offload entry below the GC
    /// boundary in one watermark-advance apply (#226 100k attempt:
    /// at 23k PUT/s that was ~100k+ entries per advance, each
    /// previously paying its own backend commit INSIDE the apply
    /// lock on every replica). Returns the number of entries that
    /// existed and were removed.
    fn delete_many(&self, keys: &[InlineKey]) -> io::Result<u64> {
        let mut removed = 0;
        for key in keys {
            if self.delete(key)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Durability barrier: force buffered writes to stable storage.
    /// The Raft state machine calls this in `build_snapshot` so no
    /// log entry can be purged (snapshot-gated) while an inline put
    /// it produced is still un-fsynced (#212). No-op for in-memory
    /// backends.
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

/// The key of the payload of one entry of a shard's log (I-SF5).
///
/// Several entries can have the same `hashed_key`, so the entry's sequence is
/// in it. So is the shard: once a shard has taken over the range of another
/// one (ADR-034 §2a), its log can have the same key at the same sequence. All
/// that write and delete payloads must ask here.
#[must_use]
pub fn derive_inline_key(shard: ShardId, hashed_key: &[u8; 32], sequence: u64) -> InlineKey {
    let mut key = *hashed_key;
    let entry = shard.0.as_bytes().iter().copied();
    let entry = entry.chain(sequence.to_le_bytes());
    for (byte, mark) in key[8..].iter_mut().zip(entry) {
        *byte ^= mark;
    }
    InlineKey::Delta(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_of_every_shard_has_its_own_key() {
        let key = |shard, sequence| {
            let shard = ShardId(uuid::Uuid::from_u128(shard));
            derive_inline_key(shard, &[0xAB; 32], sequence)
        };
        assert_eq!(key(1, 1), key(1, 1));
        assert_ne!(key(1, 1), key(1, 2));
        assert_ne!(key(1, 1), key(2, 1));
        assert_ne!(key(1, 1 << 63), key(1 << 127, 1));
    }
}
