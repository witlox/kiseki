//! `I-O3` as amended by D26c, the condition `I-T3` rests on: a node gateway
//! is inside the trust domain of the tenants it serves only while its
//! tenant key cache is locked in memory. Under the production profile a
//! cache whose keys could not be locked must not serve them.
//!
//! Its own test binary: it lowers `RLIMIT_MEMLOCK` to zero for the whole
//! process, which must not leak into other tests under `cargo test`.

#![allow(unsafe_code)] // one setrlimit call: this test must run unable to lock memory

use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_gateway::tenant_key_cache::{InProcessTenantKeys, TenantKeyCache};

#[tokio::test]
async fn unlocked_tenant_keys_are_refused_when_locking_is_required() {
    let zero = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: setrlimit reads a valid rlimit; this process locks nothing more.
    assert_eq!(
        unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, std::ptr::from_ref(&zero)) },
        0
    );
    assert!(
        !kiseki_crypto::keys::key_memory_lockable(),
        "mlock still succeeds: is the test running with CAP_IPC_LOCK?"
    );
    let tenant = OrgId(uuid::Uuid::from_u128(7));
    let fetcher = Arc::new(InProcessTenantKeys::default());

    let strict = TenantKeyCache::new(
        Arc::clone(&fetcher) as _,
        Arc::new(|| None),
        Duration::from_secs(60),
    )
    .with_locked_keys_required(true);
    assert!(matches!(
        strict.tenant(tenant).await,
        Err(DeltaCodecError::KeyUnavailable)
    ));
    assert!(!strict.is_resident(tenant), "unlocked keys were cached");
    assert!(matches!(
        strict.kek_until(tenant, None).await,
        Err(DeltaCodecError::KeyUnavailable)
    ));

    // Test and dev profiles: the same keys are served, with a warning.
    let lax = TenantKeyCache::new(fetcher as _, Arc::new(|| None), Duration::from_secs(60));
    assert!(lax.tenant(tenant).await.is_ok());
}
