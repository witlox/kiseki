use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use kiseki_common::rights::Groups;
use kiseki_control::idp::kerberos::Naming;
use kiseki_control::idp::providers::Change;
use kiseki_control::idp::{Provider, PublicKey, SigningKey};
use kiseki_control::rights::RightsRegistry;
use kiseki_gateway::tenant_key_cache::TenantKeyCache;
use serde_json::json;

use super::super::access_keys::tests::{Roots, OTHER};
use super::super::current::Current;
use super::super::rights::tests::{admin, TENANT};
use super::super::rights::RightsAdmin;
use super::*;

/// In the past for the clock by which sessions are ended.
pub(in crate::cluster_control) const NOW: u64 = 1_700_000_000;
const ISSUER: &str = "https://login.example.org";

pub(in crate::cluster_control) struct Signer(EcdsaKeyPair);

impl Signer {
    pub(in crate::cluster_control) fn new() -> Self {
        Self(EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap())
    }

    /// As a point on the curve.
    pub(in crate::cluster_control) fn public(&self) -> &[u8] {
        self.0.public_key().as_ref()
    }

    /// The key as the provider publishes it under `id`.
    pub(in crate::cluster_control) fn published(&self, id: &str) -> SigningKey {
        let point = self.public().to_vec();
        SigningKey {
            id: id.into(),
            public: PublicKey::P256 { point },
        }
    }

    /// A token for `subject`, good for an hour from [`NOW`].
    fn token(&self, id: &str, subject: &str) -> String {
        self.token_of(ISSUER, id, subject)
    }

    pub(in crate::cluster_control) fn token_of(
        &self,
        issuer: &str,
        id: &str,
        subject: &str,
    ) -> String {
        self.token_in(issuer, id, subject, &["readers"])
    }

    pub(in crate::cluster_control) fn token_in(
        &self,
        issuer: &str,
        id: &str,
        subject: &str,
        groups: &[&str],
    ) -> String {
        let part = |what: serde_json::Value| URL_SAFE_NO_PAD.encode(what.to_string());
        let header = part(json!({"alg": "ES256", "kid": id}));
        let claims = part(json!({
            "iss": issuer, "aud": "kiseki", "sub": subject, "groups": groups,
            "iat": NOW, "exp": NOW + 3600,
        }));
        let message = format!("{header}.{claims}");
        let signed = self.0.sign(&SystemRandom::new(), message.as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(signed.unwrap().as_ref());
        format!("{message}.{signature}")
    }
}

fn provider(keys: Vec<SigningKey>) -> Provider {
    provider_of(ISSUER, keys)
}

pub(in crate::cluster_control) fn provider_of(issuer: &str, keys: Vec<SigningKey>) -> Provider {
    Provider {
        issuer: issuer.into(),
        audience: "kiseki".into(),
        groups_claim: "groups".into(),
        group_prefix: String::new(),
        conditions: Vec::new(),
        naming: Naming::default(),
        keys,
    }
}

async fn enter(admin: &RightsAdmin, tenant: OrgId, keys: Vec<SigningKey>) {
    let enter = Change::Enter {
        provider: provider(keys),
        bring_back: true,
        means_others: false,
    };
    let seen = admin.providers(tenant).await.unwrap().map(|set| set.change);
    admin.change_providers(tenant, enter, seen).await.unwrap();
}

pub(in crate::cluster_control) async fn who(
    admin: &RightsAdmin,
    token: &str,
    now: u64,
) -> Result<String, NoIdentity> {
    let who = admin.kept.who_shows(TENANT, token, || now).await;
    who.map(|who| who.subject)
}

pub(in crate::cluster_control) fn refused(what: &Result<String, NoIdentity>) -> bool {
    matches!(what, Err(NoIdentity::Refused(_)))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_shows_who_somebody_of_its_tenant_is() {
    let admin = admin(&Arc::default(), None).await;
    let (ours, theirs) = (Signer::new(), Signer::new());
    let token = ours.token("k", "alice");
    assert!(refused(&who(&admin, &token, NOW).await), "no provider");

    enter(&admin, TENANT, vec![ours.published("k")]).await;
    enter(&admin, OTHER, vec![theirs.published("k")]).await;
    // The second time from memory.
    for _ in 0..2 {
        let alice = admin.kept.who_shows(TENANT, &token, || NOW).await.unwrap();
        assert_eq!((&*alice.issuer, &*alice.subject), (ISSUER, "alice"));
        assert_eq!(alice.groups.said().unwrap(), ["readers"]);
        // It is remembered for this tenant only.
        let there = admin.kept.who_shows(OTHER, &token, || NOW).await;
        assert!(matches!(there, Err(NoIdentity::Refused(_))), "{there:?}");
    }
    assert!(refused(
        &who(&admin, &theirs.token("k", "alice"), NOW).await
    ));
    assert_eq!(who(&admin, &token, NOW + 3599).await, Ok("alice".into()));
    assert!(refused(&who(&admin, &token, NOW + 3600).await), "expired");
}

/// What is remembered of a token does not outlive its key, its sessions or its provider.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_that_was_remembered_ends_with_what_it_was_vouched_by() {
    let admin = admin(&Arc::default(), None).await;
    let (one, two) = (Signer::new(), Signer::new());
    enter(&admin, TENANT, vec![one.published("1"), two.published("2")]).await;
    let (alice, bob) = (one.token("1", "alice"), two.token("2", "bob"));
    let both = async |a: bool, b: bool| {
        assert_eq!(who(&admin, &alice, NOW).await.is_ok(), a, "alice");
        assert_eq!(who(&admin, &bob, NOW).await.is_ok(), b, "bob");
    };
    both(true, true).await;

    let change = async |change| admin.change_providers(TENANT, change, None).await.unwrap();
    let (issuer, key) = (ISSUER.to_owned(), "1".to_owned());
    change(Change::TakeAway { issuer, key }).await;
    both(false, true).await;

    let issuer = ISSUER.to_owned();
    change(Change::Remove { issuer }).await;
    both(false, false).await;

    enter(&admin, TENANT, vec![one.published("1"), two.published("2")]).await;
    both(true, true).await;
    change(Change::End { issuer: None }).await;
    both(false, false).await;
}

/// D4: a key that the provider has only just begun to use is asked about, and one that
/// somebody made up costs a question in 5 s.
#[tokio::test(flavor = "multi_thread")]
async fn a_signing_key_that_is_not_known_is_asked_about_now_and_then() {
    let admin = admin(&Arc::default(), None).await;
    let signer = Signer::new();
    enter(&admin, TENANT, vec![signer.published("1")]).await;
    let asked = || {
        let asked = admin.kept.remembered.asked.lock();
        let asked = asked.get(&TENANT).map(Arc::clone);
        async move { *asked?.lock().await }
    };
    assert!(who(&admin, &signer.token("1", "alice"), NOW).await.is_ok());
    assert_eq!(asked().await, None, "it was known");
    assert!(refused(
        &who(&admin, &signer.token("2", "alice"), NOW).await
    ));
    let first = asked().await;
    assert!(first.is_some());
    // The admin may have entered it since: this node does not know, and says so.
    let third = who(&admin, &signer.token("3", "alice"), NOW).await;
    assert_eq!(third, Err(NoIdentity::Unavailable));
    assert_eq!(asked().await, first, "not again at once");
}

/// What the question is for: this node hears of the key only by asking. So it is for the
/// first provider of a tenant.
#[tokio::test(flavor = "multi_thread")]
async fn a_signing_key_that_comes_with_the_answer_counts() {
    let admin = admin(&Arc::default(), None).await;
    let signer = Signer::new();
    let token = signer.token("1", "alice");
    // Nothing says that the copy is out of date, so the look before the question is
    // made to miss: the key is entered while somebody else's question is under way.
    let asked = Arc::clone(
        admin
            .kept
            .remembered
            .asked
            .lock()
            .entry(TENANT)
            .or_default(),
    );
    let first = asked.lock().await;
    let kept = Arc::clone(&admin.kept);
    let waits = tokio::spawn(async move { kept.who_shows(TENANT, &token, || NOW).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waits.is_finished(), "it does not wait for the answer");
    enter(&admin, TENANT, vec![signer.published("1")]).await;
    drop(first);
    assert_eq!(waits.await.unwrap().unwrap().subject, "alice");
}

/// The time is looked at after the waits.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_that_runs_out_during_a_wait_is_over() {
    let admin = admin(&Arc::default(), None).await;
    let signer = Signer::new();
    enter(&admin, TENANT, vec![signer.published("1")]).await;
    let token = signer.token("1", "alice");
    let clock = Arc::new(AtomicU64::new(NOW));
    let asked = Arc::clone(
        admin
            .kept
            .remembered
            .asked
            .lock()
            .entry(TENANT)
            .or_default(),
    );
    let first = asked.lock().await;
    let unknown = signer.token("2", "alice");
    let (kept, late) = (Arc::clone(&admin.kept), Arc::clone(&clock));
    let waits =
        tokio::spawn(async move { kept.who_shows(TENANT, &unknown, || late.load(SeqCst)).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    clock.store(NOW + 3600, SeqCst);
    enter(&admin, TENANT, vec![signer.published("2")]).await;
    drop(first);
    let expired = Err(NoIdentity::Refused(Refused::Expired.to_string()));
    assert_eq!(waits.await.unwrap(), expired);
    assert!(
        who(&admin, &token, NOW).await.is_err(),
        "key 1 was replaced"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_whose_keys_were_destroyed_has_no_identities() {
    let roots = Arc::<Roots>::default();
    let admin = admin(&roots, None).await;
    let signer = Signer::new();
    enter(&admin, TENANT, vec![signer.published("1")]).await;
    let late = Arc::new(AtomicU64::new(0));
    let (ttl, clock) = (Duration::from_secs(60), Arc::clone(&late));
    let clock = move || {
        let late = Duration::from_secs(clock.load(SeqCst));
        std::time::Instant::now() + late
    };
    let cache = TenantKeyCache::new(Arc::clone(&roots) as _, Arc::new(|| None), ttl);
    let cache = Arc::new(cache.with_clock(Arc::new(clock)));
    let kept = KeptRights::new(Current::watch(Arc::clone(&admin.store)), cache, None);
    let token = signer.token("1", "alice");
    assert!(kept.who_shows(TENANT, &token, || NOW).await.is_ok());
    roots.shredded.store(true, SeqCst);
    late.store(60, SeqCst);
    let gone = kept.who_shows(TENANT, &token, || NOW).await;
    assert_eq!(
        gone,
        Err(NoIdentity::Unavailable),
        "though it was remembered"
    );
    assert!(kept.remembered.tokens.lock().is_empty());
    assert!(kept.remembered.providers.lock().is_empty());
}

/// `subject` with so many groups, vouched for until [`NOW`].
fn held(subject: &str, groups: usize) -> Arc<Held> {
    let identity = Identity {
        issuer: ISSUER.into(),
        subject: subject.into(),
        groups: Groups::Known((0..groups).map(|n| format!("{n:02}")).collect()),
    };
    let (key, issuer) = ("1".into(), ISSUER.into());
    let under = Under {
        issuer,
        key: 1,
        epoch: 1,
    };
    Arc::new(Held {
        who: Vouched {
            identity,
            expires: NOW,
            issued: None,
            key,
        },
        under,
    })
}

/// Whoever signs tokens for a tenant can make as many as they like, each as large as one
/// may be.
#[test]
fn a_tenant_fills_its_own_memory_and_nobody_elses() {
    let remembered = Remembered::default();
    remembered.keep(OTHER, hash("alice"), held("alice", 2));
    let weight = || remembered.tokens.lock()[&TENANT].weight;
    let len = |tenant| remembered.tokens.lock()[&tenant].held.len();
    for n in 0..200 {
        remembered.keep(TENANT, hash(&n.to_string()), held("mallory", 1200));
        assert!(weight() <= MAX_REMEMBERED);
        assert!(len(TENANT) <= 100, "a token takes 40 KiB and more");
    }
    assert_eq!(len(OTHER), 1);
    let before = (len(TENANT), weight());
    remembered.keep(TENANT, hash("199"), held("mallory", 1200));
    assert_eq!((len(TENANT), weight()), before, "the same one again");
    for n in 0..5000 {
        remembered.keep(OTHER, hash(&n.to_string()), held("bob", 2));
    }
    assert_eq!(len(OTHER), 5001, "of the usual size there is room for many");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_that_is_over_is_not_kept() {
    let admin = admin(&Arc::default(), None).await;
    let signer = Signer::new();
    enter(&admin, TENANT, vec![signer.published("1")]).await;
    let token = signer.token("1", "alice");
    assert!(who(&admin, &token, NOW).await.is_ok());
    let len = || admin.kept.remembered.tokens.lock()[&TENANT].held.len();
    assert_eq!(len(), 1);
    assert!(refused(&who(&admin, &token, NOW + 3600).await));
    assert_eq!(len(), 0);
}

/// A key that nobody could be asked about may be a good one: that is not said to be a
/// wrong token, also not to whoever comes before it is asked about again.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_cut_off_calls_no_key_unknown() {
    let admin = admin(&Arc::default(), None).await;
    let signer = Signer::new();
    enter(&admin, TENANT, vec![signer.published("1")]).await;
    let known = signer.token("1", "alice");
    assert!(who(&admin, &known, NOW).await.is_ok());
    admin.store.raft().shutdown().await.unwrap();
    for new in ["2", "3"] {
        let told = who(&admin, &signer.token(new, "alice"), NOW).await;
        assert_eq!(told, Err(NoIdentity::Unavailable), "{new}");
    }
    let still = who(&admin, &signer.token("1", "bob"), NOW).await;
    assert_eq!(still, Ok("bob".into()), "by the copy, for a minute");
}

/// Many wait while one question takes long. Its answer is theirs: they do not put it again
/// one after the other.
#[tokio::test(start_paused = true)]
async fn a_slow_question_is_put_once() {
    let questions = Questions::default();
    let put = std::sync::atomic::AtomicUsize::new(0);
    let one = || {
        let question = async {
            put.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(2 * ASK_EVERY).await;
            true
        };
        ask(&questions, TENANT, Instant::now(), question)
    };
    let sure = futures::future::join_all((0..5).map(|_| one())).await;
    assert_eq!(sure, [true; 5]);
    assert_eq!(put.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Not for somebody who comes later.
    tokio::time::sleep(ASK_EVERY).await;
    assert!(one().await);
    assert_eq!(put.load(std::sync::atomic::Ordering::SeqCst), 2);
}
