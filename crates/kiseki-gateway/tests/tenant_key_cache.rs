#![allow(clippy::unwrap_used, clippy::expect_used)]
//! GH #332 phase 5a: the tenant key cache holds a tenant's keys for at
//! most the I-K15 TTL. After that it fetches again, so a crypto-shred
//! takes effect within the TTL, and a fetch that fails is not covered by
//! the stale entry (fail closed). As the delta codec's key source it
//! seals and opens payloads.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kiseki_common::ids::OrgId;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::sealing::{DeltaCodecError, DeltaPayloadCodec};
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::delta_codec::Rev2DeltaCodec;
use kiseki_gateway::master_keys::MasterKeyRing;
use kiseki_gateway::tenant_key_cache::{
    clamp_ttl, TenantKeyCache, TenantKeyFetcher, TenantKeyMaterial,
};

const T: OrgId = OrgId(uuid::Uuid::from_u128(9));

#[derive(Default)]
struct Fetcher {
    calls: AtomicUsize,
    /// Newest KEK epoch the keyserver reports.
    epoch: AtomicU64,
    verdict: Mutex<Option<DeltaCodecError>>,
    /// How far the test's clock moves while an answer is on its way.
    slow: Mutex<Option<(Duration, Arc<Clock>)>>,
    /// The tenant has a key of its own, and its provider was asked so long before.
    own_key: Mutex<Option<Duration>>,
}

#[async_trait::async_trait]
impl TenantKeyFetcher for Fetcher {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        assert_eq!(tenant, T);
        self.calls.fetch_add(1, Ordering::SeqCst);
        let slow = self.slow.lock().unwrap().clone();
        if let Some((d, clock)) = slow {
            tokio::time::sleep(Duration::from_millis(20)).await;
            clock.advance(d);
        }
        if let Some(e) = *self.verdict.lock().unwrap() {
            return Err(e);
        }
        let newest = self.epoch.load(Ordering::SeqCst).max(1);
        let keks: BTreeMap<u64, [u8; 32]> = (1..=newest)
            .map(|e| (e, [u8::try_from(e).unwrap(); 32]))
            .collect();
        let all = TenantKeyMaterial::new(keks, [0x77; 32]).unwrap();
        Ok(match *self.own_key.lock().unwrap() {
            Some(before) => all.of_own_key(before),
            None => all,
        })
    }
}

struct Clock(Mutex<Instant>);
impl Clock {
    fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
}

fn cache(ttl: Duration) -> (Arc<Fetcher>, Arc<Clock>, Arc<TenantKeyCache>) {
    let fetcher = Arc::new(Fetcher::default());
    let clock = Arc::new(Clock(Mutex::new(Instant::now())));
    let c = Arc::clone(&clock);
    let master: Arc<dyn Fn() -> Option<Arc<MasterKeyRing>> + Send + Sync> = Arc::new(|| {
        Some(Arc::new(MasterKeyRing::single(SystemMasterKey::new(
            [3; 32],
            KeyEpoch(1),
        ))))
    });
    let cache = TenantKeyCache::new(
        Arc::clone(&fetcher) as Arc<dyn TenantKeyFetcher>,
        master,
        ttl,
    )
    .with_clock(Arc::new(move || *c.0.lock().unwrap()));
    (fetcher, clock, Arc::new(cache))
}

#[test]
fn the_ttl_is_clamped_to_the_i_k15_range() {
    assert_eq!(clamp_ttl(Duration::from_secs(1)), Duration::from_secs(5));
    assert_eq!(clamp_ttl(Duration::from_secs(60)), Duration::from_secs(60));
    assert_eq!(
        clamp_ttl(Duration::from_secs(3600)),
        Duration::from_secs(300)
    );
}

#[tokio::test]
async fn keys_are_held_for_the_ttl_and_no_longer() {
    let (fetcher, clock, cache) = cache(Duration::from_secs(60));
    cache.tenant(T).await.unwrap();
    clock.advance(Duration::from_secs(59));
    cache.tenant(T).await.unwrap();
    assert_eq!(
        fetcher.calls.load(Ordering::SeqCst),
        1,
        "fresh: served from cache"
    );

    clock.advance(Duration::from_secs(2));
    cache.tenant(T).await.unwrap();
    assert_eq!(
        fetcher.calls.load(Ordering::SeqCst),
        2,
        "expired: fetched again"
    );
}

#[tokio::test]
async fn a_shred_takes_effect_within_the_ttl() {
    let (fetcher, clock, cache) = cache(Duration::from_secs(30));
    let codec = Rev2DeltaCodec::new(Arc::clone(&cache) as _);
    let sealed = codec.seal(T, b"payload").await.unwrap();

    *fetcher.verdict.lock().unwrap() = Some(DeltaCodecError::TenantShredded);
    clock.advance(Duration::from_secs(31));
    assert_eq!(
        codec.open(T, &sealed).await,
        Err(DeltaCodecError::TenantShredded)
    );
    assert_eq!(
        codec.seal(T, b"x").await,
        Err(DeltaCodecError::TenantShredded)
    );
}

#[tokio::test]
async fn an_expired_entry_does_not_cover_an_unavailable_keyserver() {
    let (fetcher, clock, cache) = cache(Duration::from_secs(30));
    cache.tenant(T).await.unwrap();
    *fetcher.verdict.lock().unwrap() = Some(DeltaCodecError::KeyUnavailable);
    clock.advance(Duration::from_secs(31));
    assert_eq!(
        cache.tenant(T).await.err(),
        Some(DeltaCodecError::KeyUnavailable)
    );
}

#[tokio::test]
async fn an_unknown_kek_epoch_refetches_once() {
    let (fetcher, _clock, cache) = cache(Duration::from_secs(60));
    let codec = Rev2DeltaCodec::new(Arc::clone(&cache) as _);
    cache.tenant(T).await.unwrap();
    // The KEK rotates on the keyserver; another node seals under epoch 2.
    fetcher.epoch.store(2, Ordering::SeqCst);
    let (other, _, _) = self::cache(Duration::from_secs(60));
    other.epoch.store(2, Ordering::SeqCst);
    let other_cache = TenantKeyCache::new(
        Arc::clone(&other) as Arc<dyn TenantKeyFetcher>,
        Arc::new(|| {
            Some(Arc::new(MasterKeyRing::single(SystemMasterKey::new(
                [3; 32],
                KeyEpoch(1),
            ))))
        }),
        Duration::from_secs(60),
    );
    let sealed = Rev2DeltaCodec::new(Arc::new(other_cache))
        .seal(T, b"rotated")
        .await
        .unwrap();
    // This node's cached entry knows only epoch 1: it refetches, opens.
    assert_eq!(codec.open(T, &sealed).await.unwrap(), b"rotated");
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);
}

/// I-K15 (`bridge_I_K15`'s `hexp`): after the TTL no principal holds the
/// KEK. An entry must leave memory at its TTL even if the tenant is never
/// read again; expiring only on the next access leaves an idle tenant's
/// KEK resident after a shred.
#[tokio::test(start_paused = true)]
async fn an_idle_entry_leaves_memory_at_its_ttl() {
    let (_fetcher, _clock, cache) = cache(Duration::from_secs(5));
    cache.tenant(T).await.unwrap();
    assert!(cache.is_resident(T), "fetched: resident");
    tokio::time::sleep(Duration::from_millis(4_900)).await;
    assert!(cache.is_resident(T), "within the TTL: still resident");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !cache.is_resident(T),
        "past the TTL with no access: the KEK must not stay in memory"
    );
}

/// The configured TTL is admitted only when the verified
/// `cache_ttl_valid_secs` says so; otherwise it is clamped.
#[test]
fn the_configured_ttl_is_admitted_by_the_kernel() {
    use kiseki_gateway::tenant_key_cache::admitted_ttl;
    assert_eq!(
        admitted_ttl(Duration::from_secs(60)),
        Duration::from_secs(60)
    );
    assert_eq!(
        admitted_ttl(Duration::from_secs(3600)),
        Duration::from_secs(300)
    );
    assert_eq!(admitted_ttl(Duration::from_secs(1)), Duration::from_secs(5));
    assert_eq!(
        admitted_ttl(Duration::from_millis(300_500)),
        Duration::from_secs(300),
        "a fraction over 300 s is out of range"
    );
}

/// I-L7, D26e: a stored name still opens after the tenant's KEK rotates,
/// because its keys come from the root, and stops opening within the TTL
/// after a shred.
#[tokio::test]
async fn stored_names_outlive_a_kek_rotation_and_not_a_shred() {
    use kiseki_common::ids::NamespaceId;
    use kiseki_composition::naming::NameKeySource as _;

    let (fetcher, clock, cache) = cache(Duration::from_secs(30));
    let ns = NamespaceId(uuid::Uuid::from_u128(5));
    let before = cache.name_key(T).await.unwrap();
    let row = before.seal(ns, "scan.dcm").unwrap();

    fetcher.epoch.store(2, Ordering::SeqCst);
    clock.advance(Duration::from_secs(31));
    let after = cache.name_key(T).await.unwrap();
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2, "fetched again");
    assert_eq!(after.token(ns, "scan.dcm"), row.token);
    assert_eq!(after.open(&row).unwrap(), "scan.dcm");
    assert_eq!(after.check(), before.check());

    *fetcher.verdict.lock().unwrap() = Some(DeltaCodecError::TenantShredded);
    clock.advance(Duration::from_secs(31));
    assert_eq!(
        cache.name_key(T).await.err(),
        Some(DeltaCodecError::TenantShredded)
    );
}

/// I-CC12: never answered from the cached keys, which may outlive a shred.
#[tokio::test]
async fn the_key_state_is_asked_of_the_key_source() {
    let (fetcher, clock, cache) = cache(Duration::from_secs(300));
    cache.tenant(T).await.unwrap();
    *fetcher.verdict.lock().unwrap() = Some(DeltaCodecError::KeyUnavailable);
    assert_eq!(
        cache.key_age(T).await,
        Err(DeltaCodecError::KeyUnavailable),
        "answered from the cached keys"
    );
    assert!(
        cache.is_resident(T),
        "no answer says nothing about the keys"
    );
    *fetcher.verdict.lock().unwrap() = Some(DeltaCodecError::TenantShredded);
    clock.advance(Duration::from_secs(1));
    assert_eq!(cache.key_age(T).await, Err(DeltaCodecError::TenantShredded));
    assert!(!cache.is_resident(T), "a shredded tenant's keys stay");
}

/// A node's mounts share an answer for a second, and it says its age.
#[tokio::test]
async fn a_healthy_key_state_is_shared_for_a_second_with_its_age() {
    let (fetcher, clock, cache) = cache(Duration::from_secs(300));
    *fetcher.slow.lock().unwrap() = Some((Duration::from_millis(300), Arc::clone(&clock)));
    // At the same time: one question.
    let (a, b) = tokio::join!(cache.key_age(T), cache.key_age(T));
    assert_eq!((a, b), (Ok(Duration::from_millis(300)), a));
    clock.advance(Duration::from_millis(600));
    assert_eq!(cache.key_age(T).await, Ok(Duration::from_millis(900)));
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
    clock.advance(Duration::from_millis(100));
    assert_eq!(cache.key_age(T).await, Ok(Duration::from_millis(300)));
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);
}

/// I-K15: a shred may be committed while the answer is on its way, so the
/// TTL counts from the question.
#[tokio::test]
async fn the_ttl_counts_from_the_question() {
    let (fetcher, clock, cache) = cache(Duration::from_secs(60));
    *fetcher.slow.lock().unwrap() = Some((Duration::from_secs(10), Arc::clone(&clock)));
    let asked = *clock.0.lock().unwrap();
    let (_, until) = cache.tenant_until(T).await.unwrap();
    assert_eq!(until, asked + Duration::from_secs(60));
}

/// `I-K15`: an answer that took longer than it is good for opens nothing.
#[tokio::test]
async fn an_answer_that_comes_too_late_is_none() {
    let (fetcher, clock, cache) = cache(Duration::from_secs(60));
    *fetcher.slow.lock().unwrap() = Some((Duration::from_secs(60), Arc::clone(&clock)));
    let late = cache.tenant_until(T).await.err();
    assert_eq!(late, Some(DeltaCodecError::KeyUnavailable));
    assert!(!cache.is_resident(T));
}

/// ADR-028 P8: the provider's answer may be older than the key group's, and the tenant may have
/// destroyed its key since.
#[tokio::test]
async fn keys_from_a_provider_count_from_the_older_question() {
    let (fetcher, clock, cache) = cache(Duration::from_secs(60));
    *fetcher.own_key.lock().unwrap() = Some(Duration::from_secs(4));
    let asked = *clock.0.lock().unwrap();
    let (_, until) = cache.tenant_until(T).await.unwrap();
    assert_eq!(until, asked + Duration::from_secs(56));
    assert_eq!(cache.key_age(T).await, Ok(Duration::from_secs(4)));
}

/// At 5 s an answer that took as long would be over when it comes.
#[tokio::test(start_paused = true)]
async fn keys_from_a_provider_are_held_for_15_s_at_least() {
    for (set, held) in [(5, 15), (20, 20)] {
        let (fetcher, clock, cache) = cache(Duration::from_secs(set));
        *fetcher.own_key.lock().unwrap() = Some(Duration::ZERO);
        let asked = *clock.0.lock().unwrap();
        let (_, until) = cache.tenant_until(T).await.unwrap();
        assert_eq!(until, asked + Duration::from_secs(held));
        tokio::time::sleep(Duration::from_millis(held * 1000 - 100)).await;
        assert!(cache.is_resident(T));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!cache.is_resident(T));
    }
}

/// A delta under a newer epoch makes the node ask. If nobody answers, the keys that it has are
/// as good as before.
#[tokio::test]
async fn no_answer_takes_no_keys_before_their_time() {
    let (fetcher, clock, cache) = cache(Duration::from_secs(60));
    cache.tenant(T).await.unwrap();
    *fetcher.verdict.lock().unwrap() = Some(DeltaCodecError::KeyUnavailable);
    let newer = cache.kek_until(T, Some(KeyEpoch(2))).await;
    assert_eq!(newer.err(), Some(DeltaCodecError::KeyUnavailable));
    cache.tenant(T).await.expect("the keys are still good");
    clock.advance(Duration::from_secs(60));
    assert!(cache.tenant(T).await.is_err());
    assert!(!cache.is_resident(T));

    *fetcher.verdict.lock().unwrap() = None;
    cache.tenant(T).await.unwrap();
    *fetcher.verdict.lock().unwrap() = Some(DeltaCodecError::TenantShredded);
    let newer = cache.kek_until(T, Some(KeyEpoch(2))).await;
    assert_eq!(newer.err(), Some(DeltaCodecError::TenantShredded));
    assert!(!cache.is_resident(T), "a shred is an answer");
}

/// A mount asks every few seconds whether the keys are still there. That is the same question.
#[tokio::test]
async fn the_answer_for_a_mount_renews_the_keys_that_are_here() {
    let (fetcher, clock, cache) = cache(Duration::from_secs(60));
    cache.key_age(T).await.unwrap();
    assert!(!cache.is_resident(T), "nobody uses them");
    cache.tenant(T).await.unwrap();
    clock.advance(Duration::from_secs(50));
    cache.key_age(T).await.unwrap();
    let asked = fetcher.calls.load(Ordering::SeqCst);
    clock.advance(Duration::from_secs(50));
    cache.tenant(T).await.unwrap();
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), asked);
}

/// ADR-058 D1: the secret of an S3 access key comes from the root, so that
/// a new KEK leaves it as it is. The expected text is a separate script's.
#[test]
fn an_access_keys_secret_comes_from_the_root() {
    let secret = "M374sNhv9d1I0HceBI6om+SxZPgc/l9nAvfjPf9m";
    let tenant = OrgId(uuid::Uuid::from_u128(7));
    for keks in [vec![(1, [1; 32])], vec![(1, [1; 32]), (2, [3; 32])]] {
        let keys = TenantKeyMaterial::new(BTreeMap::from_iter(keks), [2; 32]).unwrap();
        let of_key = keys.access_key_secret(tenant, "KSAAAAAAAAAAAAAAAAAA");
        assert_eq!(*of_key.unwrap(), secret);
    }
}
