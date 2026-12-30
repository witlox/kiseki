//! The system master keys a node holds (GH #358, I-K6).
//!
//! A rotation must not lose access to data sealed under earlier epochs
//! until an explicit cutover. So a node holds the keyserver's current
//! epoch, which seals everything new, plus every epoch the keyserver still
//! retains, which open what was sealed before. A ring is an immutable
//! snapshot: a change builds a new ring and swaps it into the
//! [`MasterKeySlot`] whole, so a reader never sees a half-updated set.

use std::collections::BTreeMap;
use std::sync::Arc;

use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;

/// Where a node's master keys live, shared by the gateway and the delta
/// codec's key source so both always see the same ring.
pub type MasterKeySlot = Arc<arc_swap::ArcSwapOption<MasterKeyRing>>;

/// The current master key plus every retained one, by epoch.
#[derive(Clone)]
pub struct MasterKeyRing {
    current: KeyEpoch,
    keys: BTreeMap<u64, Arc<SystemMasterKey>>,
}

impl MasterKeyRing {
    /// A ring of one key, which is current.
    #[must_use]
    pub fn single(key: SystemMasterKey) -> Self {
        let current = key.epoch;
        Self {
            current,
            keys: BTreeMap::from([(current.0, Arc::new(key))]),
        }
    }

    /// This ring plus `key`. A newer epoch than the current one becomes
    /// current; an older one is retained for opening only. A key for an
    /// epoch already held replaces it.
    #[must_use]
    pub fn with(mut self, key: SystemMasterKey) -> Self {
        let epoch = key.epoch;
        self.keys.insert(epoch.0, Arc::new(key));
        if epoch.0 > self.current.0 {
            self.current = epoch;
        }
        self
    }

    /// This ring with `current` as the sealing epoch. `None` when the ring
    /// does not hold it.
    #[must_use]
    pub fn promote(mut self, current: KeyEpoch) -> Option<Self> {
        self.keys.contains_key(&current.0).then(|| {
            self.current = current;
            self
        })
    }

    /// This ring without any epoch outside `keep` (an explicit cutover on
    /// the keyserver). The current epoch is always kept.
    #[must_use]
    pub fn retain(mut self, keep: &[KeyEpoch]) -> Self {
        let current = self.current.0;
        // Which epochs survive is the verified kernel's decision (I-K6).
        self.keys.retain(|e, _| {
            kiseki_crypto::key_epoch_dedup_kernel::master_epoch_kept(
                *e,
                current,
                keep.iter().any(|k| k.0 == *e),
            )
        });
        self
    }

    /// This ring plus the keys of `other`, for opening only.
    #[must_use]
    pub fn opening_also(mut self, other: &Self) -> Self {
        for (epoch, key) in &other.keys {
            self.keys.entry(*epoch).or_insert_with(|| Arc::clone(key));
        }
        self
    }

    /// The epoch new data is sealed under.
    #[must_use]
    pub fn current_epoch(&self) -> KeyEpoch {
        self.current
    }

    /// The key new data is sealed under.
    #[must_use]
    pub fn current(&self) -> Arc<SystemMasterKey> {
        Arc::clone(&self.keys[&self.current.0])
    }

    /// The key for `epoch`, if this node holds it.
    #[must_use]
    pub fn get(&self, epoch: KeyEpoch) -> Option<Arc<SystemMasterKey>> {
        self.keys.get(&epoch.0).map(Arc::clone)
    }

    /// Every epoch held, oldest first.
    #[must_use]
    pub fn epochs(&self) -> Vec<KeyEpoch> {
        self.keys.keys().map(|e| KeyEpoch(*e)).collect()
    }
}

impl std::fmt::Debug for MasterKeyRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MasterKeyRing")
            .field("current", &self.current)
            .field("epochs", &self.epochs())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(e: u64) -> SystemMasterKey {
        SystemMasterKey::new([u8::try_from(e).unwrap_or(0); 32], KeyEpoch(e))
    }

    #[test]
    fn a_newer_epoch_becomes_current_and_an_older_one_is_retained() {
        let r = MasterKeyRing::single(k(2)).with(k(3)).with(k(1));
        assert_eq!(r.current_epoch(), KeyEpoch(3));
        assert_eq!(r.epochs(), vec![KeyEpoch(1), KeyEpoch(2), KeyEpoch(3)]);
        assert_eq!(r.get(KeyEpoch(1)).map(|m| m.epoch), Some(KeyEpoch(1)));
        assert!(r.get(KeyEpoch(4)).is_none());
    }

    #[test]
    fn retain_drops_cut_over_epochs_but_never_the_current_one() {
        let r = MasterKeyRing::single(k(1)).with(k(2)).with(k(3));
        let r = r.retain(&[KeyEpoch(2)]);
        assert_eq!(r.epochs(), vec![KeyEpoch(2), KeyEpoch(3)]);
        let r = r.retain(&[]);
        assert_eq!(r.epochs(), vec![KeyEpoch(3)]);
    }

    /// I-K6 (Phase 25): which epochs survive is the verified kernel's
    /// decision: the current epoch, and every epoch the keyserver retains.
    #[test]
    fn epoch_retention_is_the_kernel_decision() {
        use kiseki_crypto::key_epoch_dedup_kernel::master_epoch_kept;
        assert!(master_epoch_kept(3, 3, false));
        assert!(master_epoch_kept(2, 3, true));
        assert!(!master_epoch_kept(2, 3, false));
    }

    #[test]
    fn promote_needs_a_held_epoch() {
        let r = MasterKeyRing::single(k(1)).with(k(2));
        assert_eq!(
            r.clone().promote(KeyEpoch(1)).map(|r| r.current_epoch()),
            Some(KeyEpoch(1))
        );
        assert!(r.promote(KeyEpoch(9)).is_none());
    }
}
