//! Key material types with zeroize + mlock protection (I-K8).
//!
//! All key material is wrapped in `Zeroizing<T>` so it is wiped from
//! memory on drop. Pages holding key material are `mlock`'d to prevent
//! swapping and marked `MADV_DONTDUMP` to exclude from core dumps.
//! `Debug` impls never print key bytes.

use kiseki_common::tenancy::KeyEpoch;
use zeroize::{Zeroize, Zeroizing};

use crate::mem_protect;

/// 32 bytes of key material on the heap, `mlock`ed and marked
/// `MADV_DONTDUMP` where it lives (I-K8, I-O3 as amended by D26c).
///
/// The bytes are boxed so their address never changes: the lock and the
/// dump exclusion apply to the memory that actually holds the key, however
/// often the owner moves. (Before 2026-12-19 `SystemMasterKey` and
/// `TenantKek` locked their inline field, then returned the struct by
/// value, so the locked page was a stale stack slot and the key itself was
/// neither locked nor excluded from dumps.)
///
/// Locking is best-effort (`RLIMIT_MEMLOCK`, `CAP_IPC_LOCK`);
/// [`Self::mlocked`] says whether it took. `mlock` works on whole pages, so
/// `mem_protect` counts the secrets on each page and unlocks it only when
/// the last one is released. The page is also marked `MADV_DONTDUMP`.
pub struct LockedSecret32 {
    material: Box<Zeroizing<[u8; 32]>>,
    mlocked: bool,
}

impl LockedSecret32 {
    /// Box, lock and dump-exclude `material`.
    #[must_use]
    pub fn new(material: [u8; 32]) -> Self {
        let material = Box::new(Zeroizing::new(material));
        // SAFETY: the box holds 32 valid bytes at a stable address until
        // Drop, which unlocks the same range.
        let mlocked = unsafe { mem_protect::mlock(material.as_ptr(), 32) };
        if !mlocked {
            warn_mlock_failed();
        }
        Self { material, mlocked }
    }

    /// A new key from the CSPRNG, which is nowhere else first.
    ///
    /// # Errors
    /// The CSPRNG failed.
    pub fn random() -> Result<Self, crate::CryptoError> {
        let mut secret = Self::new([0; 32]);
        aws_lc_rs::rand::fill(&mut **secret.material)
            .map_err(|_| crate::CryptoError::NonceGenerationFailed)?;
        Ok(secret)
    }

    /// The key bytes. Caller must not log, persist, or transmit them (I-K8).
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.material
    }

    /// The key where it is locked, for an AEAD call that takes a
    /// `Zeroizing` key, without an unlocked copy (I-O3).
    #[must_use]
    pub fn as_zeroizing(&self) -> &Zeroizing<[u8; 32]> {
        &self.material
    }

    /// Whether `mlock` succeeded for the page holding the bytes.
    #[must_use]
    pub fn mlocked(&self) -> bool {
        self.mlocked
    }
}

impl Drop for LockedSecret32 {
    fn drop(&mut self) {
        // Zero while still locked, then unlock.
        self.material.zeroize();
        if self.mlocked {
            // SAFETY: same pointer and length as the mlock call in new().
            unsafe { mem_protect::munlock(self.material.as_ptr(), 32) };
        }
    }
}

impl core::fmt::Debug for LockedSecret32 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("LockedSecret32([REDACTED])")
    }
}

/// Whether this process can lock key material in memory: a throwaway
/// [`LockedSecret32`] reports whether its `mlock` succeeded (D26c-i).
#[must_use]
pub fn key_memory_lockable() -> bool {
    LockedSecret32::new([0u8; 32]).mlocked()
}

/// The kernel writes no core file of this process from now on, whose memory has keys in it.
///
/// # Errors
/// The kernel refuses, or the platform has no such call.
pub fn disable_core_dumps() -> std::io::Result<()> {
    crate::mem_protect::disable_core_dumps()
}

/// Warn once per process that key material could not be locked: the D26c
/// condition (the gateway's key cache locked in memory) then does not hold
/// until the operator raises `RLIMIT_MEMLOCK` or grants `CAP_IPC_LOCK`.
fn warn_mlock_failed() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "mlock of key material failed: keys may be swapped to disk. Raise \
             RLIMIT_MEMLOCK or grant CAP_IPC_LOCK (I-O3, D26c)"
        );
    });
}

/// System master key — one per epoch. Cached locally on storage nodes
/// for HKDF derivation (ADR-003). The key manager distributes these;
/// the storage node never sends chunk IDs back.
pub struct SystemMasterKey {
    /// Key material — 32 bytes for AES-256, locked where it lives.
    material: LockedSecret32,
    /// Epoch this key belongs to.
    pub epoch: KeyEpoch,
}

impl SystemMasterKey {
    /// Create a new master key from raw material.
    ///
    /// Attempts to `mlock` the key material page. Failure is
    /// non-fatal (`RLIMIT_MEMLOCK` may be insufficient).
    #[must_use]
    pub fn new(material: [u8; 32], epoch: KeyEpoch) -> Self {
        Self {
            material: LockedSecret32::new(material),
            epoch,
        }
    }

    /// Access the raw key bytes. Caller must not log, persist, or
    /// transmit this value (I-K8).
    #[must_use]
    pub fn material(&self) -> &[u8; 32] {
        self.material.as_bytes()
    }
}

// I-K8: Debug must never print key material or mlocked flag.
impl core::fmt::Debug for SystemMasterKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SystemMasterKey")
            .field("epoch", &self.epoch)
            .field("material", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

/// Tenant KEK material — obtained from the tenant KMS, cached with
/// bounded TTL per ADR-011. Destruction = crypto-shred (I-K5).
pub struct TenantKek {
    /// Wrapping key material — 32 bytes, locked where it lives.
    material: LockedSecret32,
    /// Epoch of this tenant KEK.
    pub epoch: KeyEpoch,
}

impl TenantKek {
    /// Create from raw material obtained from tenant KMS.
    #[must_use]
    pub fn new(material: [u8; 32], epoch: KeyEpoch) -> Self {
        Self {
            material: LockedSecret32::new(material),
            epoch,
        }
    }

    /// Access the raw key bytes. Caller must not log, persist, or
    /// transmit this value (I-K8).
    #[must_use]
    pub fn material(&self) -> &[u8; 32] {
        self.material.as_bytes()
    }

    /// The key where it is locked, for the AEAD (no unlocked copy, I-O3).
    #[must_use]
    pub fn locked_key(&self) -> &Zeroizing<[u8; 32]> {
        self.material.as_zeroizing()
    }

    /// Whether the key is locked in memory (`I-O3`, D26c).
    #[must_use]
    pub fn mlocked(&self) -> bool {
        self.material.mlocked()
    }
}

impl core::fmt::Debug for TenantKek {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TenantKek")
            .field("epoch", &self.epoch)
            .field("material", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

/// Local cache for master keys — one per active epoch.
/// Storage nodes hold this to derive per-chunk DEKs locally (ADR-003).
pub struct MasterKeyCache {
    keys: Vec<SystemMasterKey>,
}

impl MasterKeyCache {
    /// Create an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self { keys: Vec::new() }
    }

    /// Insert or replace a master key for the given epoch.
    pub fn insert(&mut self, key: SystemMasterKey) {
        // Replace if epoch already present.
        if let Some(existing) = self.keys.iter_mut().find(|k| k.epoch == key.epoch) {
            *existing = key;
        } else {
            self.keys.push(key);
        }
    }

    /// Look up the master key for a given epoch.
    pub(crate) fn get(&self, epoch: KeyEpoch) -> Option<&SystemMasterKey> {
        self.keys.iter().find(|k| k.epoch == epoch)
    }

    /// Return the current (highest) epoch key.
    #[must_use]
    pub fn current(&self) -> Option<&SystemMasterKey> {
        self.keys.iter().max_by_key(|k| k.epoch)
    }
}

impl Default for MasterKeyCache {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for MasterKeyCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MasterKeyCache")
            .field("epoch_count", &self.keys.len())
            .finish()
    }
}

#[cfg(test)]
mod locked_secret_tests {
    use super::*;

    /// The locked range is the one holding the key, however often the
    /// owner moves. Before D26c the struct locked its inline field and was
    /// then returned by value, so the lock covered a dead stack slot.
    #[test]
    fn the_key_stays_where_it_was_locked_when_its_owner_moves() {
        let key = SystemMasterKey::new([7u8; 32], KeyEpoch(1));
        let at = key.material().as_ptr();
        let moved = vec![key];
        let boxed = Box::new(moved);
        assert_eq!(boxed[0].material().as_ptr(), at);
        assert_eq!(boxed[0].material(), &[7u8; 32]);
    }

    /// Where the kernel reports locked memory, a successful lock shows up
    /// in it (Linux `VmLck`), so `mlocked()` is not a flag set regardless.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_reported_lock_is_visible_to_the_kernel() {
        fn vm_lck_kb() -> Option<u64> {
            std::fs::read_to_string("/proc/self/status")
                .ok()?
                .lines()
                .find(|l| l.starts_with("VmLck:"))?
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()
        }
        let secret = LockedSecret32::random().unwrap();
        assert_ne!(secret.as_bytes(), &[0; 32]);
        assert_ne!(
            secret.as_bytes(),
            LockedSecret32::random().unwrap().as_bytes()
        );
        let secret = LockedSecret32::new([1u8; 32]);
        if secret.mlocked() {
            assert!(
                vm_lck_kb().is_some_and(|kb| kb > 0),
                "mlock reported but VmLck is 0"
            );
        }
        assert_eq!(format!("{secret:?}"), "LockedSecret32([REDACTED])");
    }
}
