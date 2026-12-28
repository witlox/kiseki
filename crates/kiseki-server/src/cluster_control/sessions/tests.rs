use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::prelude::{Engine as _, BASE64_URL_SAFE_NO_PAD as URL_SAFE_NO_PAD};
use kiseki_common::rights::Identity;
use kiseki_control::control_audit::ControlAuditRecorder;
use kiseki_control::idp::providers::Change;
use kiseki_control::rights::RightsRegistry as _;
use kiseki_gateway::s3_identity::AccessKeys as _;
use kiseki_gateway::tenant_key_cache::{TenantKeyCache, TenantKeyFetcher, TenantKeyMaterial};
use parking_lot::Mutex;
use tonic::Status;

mod passes;
mod tickets;

use super::super::access_keys::tests::OTHER;
use super::super::identities::tests::{provider_of, Signer, NOW};
use super::super::rights::tests::{admin, TENANT};
use super::super::rights::RightsAdmin;
use super::*;

const ISSUER: &str = "https://login.example.org";

/// Where the two tenants differ, as the last byte of what a session token says its tenant is.
const OTHERS: u8 = TENANT.0.as_bytes()[15] ^ OTHER.0.as_bytes()[15];

/// Every tenant has the same root, so that only what is sealed tells them apart.
#[derive(Default)]
struct Keyserver {
    asked: Mutex<Vec<OrgId>>,
    shredded: AtomicBool,
}

#[tonic::async_trait]
impl TenantKeyFetcher for Keyserver {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        self.asked.lock().push(tenant);
        if self.shredded.load(SeqCst) {
            return Err(DeltaCodecError::TenantShredded);
        }
        TenantKeyMaterial::new(BTreeMap::from([(1, [1; 32])]), [2; 32])
    }
}

/// What the audit log would have.
#[derive(Default)]
struct Trail {
    is: Mutex<Vec<(ControlAuditAction, AuditPhase)>>,
    fails: AtomicBool,
}

#[tonic::async_trait]
impl ControlAuditRecorder for Trail {
    async fn commit(
        &self,
        _: &str,
        action: &ControlAuditAction,
        phase: &AuditPhase,
    ) -> Result<(), Status> {
        if self.fails.load(SeqCst) {
            return Err(Status::unavailable("no leader"));
        }
        self.is.lock().push((action.clone(), phase.clone()));
        Ok(())
    }
}

struct There {
    admin: RightsAdmin,
    s3: S3Keys,
    keyserver: Arc<Keyserver>,
    trail: Arc<Trail>,
    signer: Signer,
    /// How many seconds went by for the keys in memory.
    late: Arc<AtomicU64>,
}

impl There {
    /// A tenant with a provider, on the only node of a cluster.
    async fn new() -> Self {
        let admin = admin(&Arc::default(), None).await;
        let (keyserver, trail) = (Arc::<Keyserver>::default(), Arc::<Trail>::default());
        let late = Arc::<AtomicU64>::default();
        let clock = Arc::clone(&late);
        let clock = move || Instant::now() + Duration::from_secs(clock.load(SeqCst));
        let ttl = Duration::from_secs(60);
        let cache = TenantKeyCache::new(Arc::clone(&keyserver) as _, Arc::new(|| None), ttl);
        let cache = Arc::new(cache.with_clock(Arc::new(clock)));
        let copy = super::super::current::Current::watch(Arc::clone(&admin.store));
        let s3 = S3Keys::new(
            copy,
            cache,
            Arc::clone(&admin.kept),
            Arc::clone(&trail) as _,
        );
        let there = Self {
            admin,
            s3,
            keyserver,
            trail,
            signer: Signer::new(),
            late,
        };
        there.enter(TENANT).await;
        there
    }

    async fn enter(&self, tenant: OrgId) {
        let provider = provider_of(ISSUER, vec![self.signer.published("k")]);
        let bring_back = true;
        self.change(
            tenant,
            Change::Enter {
                provider,
                bring_back,
                means_others: false,
            },
        )
        .await;
    }

    async fn change(&self, tenant: OrgId, change: Change) {
        let seen = self.admin.providers(tenant).await.unwrap();
        let seen = seen.map(|set| set.change);
        let changed = self.admin.change_providers(tenant, change, seen).await;
        changed.expect("changed");
    }

    async fn gives(
        &self,
        tenant: OrgId,
        subject: &str,
        seconds: Option<u64>,
    ) -> Result<GivenKey, NotGiven> {
        let token = self.signer.token_of(ISSUER, "k", subject);
        self.s3.hear().await?;
        self.s3.give_session(tenant, &token, seconds, || NOW).await
    }

    async fn finds(&self, key: &GivenKey, now: u64) -> Result<FoundKey, NoKey> {
        self.s3.in_session(&key.id, &key.session, || now).await
    }

    /// Whom requests with `key` are of, or why it is none.
    async fn acts(&self, key: &GivenKey, now: u64) -> Result<Requester, NoKey> {
        self.finds(key, now).await.map(|(_, who)| who)
    }
}

fn person(subject: &str) -> Identity {
    Identity {
        issuer: ISSUER.into(),
        subject: subject.into(),
        groups: vec!["readers".into()].into(),
    }
}

/// ADR-059 D4, `I-Acc1`: a key is its holder's, whom the provider vouched for.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_acts_for_whom_the_provider_vouched_for() {
    let there = There::new().await;
    let alices = there.gives(TENANT, "alice", None).await.ok().unwrap();
    let bobs = there.gives(TENANT, "bob", None).await.ok().unwrap();
    assert_eq!(
        (&alices.who, alices.expires),
        (&person("alice"), NOW + 3600)
    );
    assert_eq!(alices.secret.len(), 40);
    assert!(alices.id.starts_with("KT") && alices.id != bobs.id);

    let (secret, who) = there.finds(&alices, NOW).await.unwrap();
    assert_eq!(*secret, *alices.secret);
    assert_eq!(who, Requester::identified(TENANT, person("alice")));
    let bob = there.acts(&bobs, NOW).await.unwrap();
    assert_eq!(bob, Requester::identified(TENANT, person("bob")));
    assert_ne!(*alices.secret, *bobs.secret);

    // What was recorded names what vouched, and not whom (I-Acc8, I-Acc10).
    let given = |key: &GivenKey| {
        let action = ControlAuditAction::GiveSessionKey {
            tenant: TENANT,
            id: key.id.clone(),
            provider: ISSUER.into(),
            signing_key: "k".into(),
        };
        (action, AuditPhase::Applied)
    };
    assert_eq!(*there.trail.is.lock(), [given(&alices), given(&bobs)]);
}

/// A session token is as it was made and goes with its own key.
#[tokio::test(flavor = "multi_thread")]
async fn another_session_token_is_none() {
    let there = There::new().await;
    there.enter(OTHER).await;
    let alices = there.gives(TENANT, "alice", None).await.ok().unwrap();
    let bobs = there.gives(TENANT, "bob", None).await.ok().unwrap();
    let find = async |id: &str, session: Option<&str>| {
        let found = there.s3.find(id, session).await;
        found.map(|(_, who)| who).unwrap_err()
    };
    assert_eq!(find(&alices.id, Some(&bobs.session)).await, NoKey::Token);
    assert_eq!(find(&alices.id, None).await, NoKey::Token);
    assert_eq!(find("KT", None).await, NoKey::Unknown);
    // Another tenant with the same root: the tenant is sealed too. It is in bytes 1 to 16.
    let (token, _) = read_session(&alices.session).unwrap();
    let text = |token: &[u8]| URL_SAFE_NO_PAD.encode(token);
    for (at, bit) in [(16, OTHERS), (0, 1), (20, 1), (token.len() - 1, 1)] {
        let mut token = token.clone();
        token[at] ^= bit;
        let changed = text(&token);
        assert_eq!(find(&alices.id, Some(&changed)).await, NoKey::Token, "{at}");
    }
    for nonsense in [
        "",
        "!",
        "AAAA",
        &text(&token[..16]),
        &"A".repeat(MAX_TOKEN + 1),
    ] {
        assert_eq!(find(&alices.id, Some(nonsense)).await, NoKey::Token);
    }
    // One that this cluster made and that would count, but for its length.
    let keys = there.s3.tenant_keys.tenant(TENANT).await.unwrap();
    let (what, _) = keys.open_session(&token).unwrap();
    let mut session: Session = postcard::from_bytes(&what).unwrap();
    session.who.groups = vec!["g".repeat(MAX_TOKEN)].into();
    let what = postcard::to_allocvec(&session).unwrap();
    let long = keys.seal_session(TENANT, &what).unwrap();
    assert_eq!(find(&alices.id, Some(&long)).await, NoKey::Token);
}

/// It lives an hour or as long as was asked for, and never longer than the token.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_does_not_outlive_its_token() {
    let there = There::new().await;
    // The token is good for an hour.
    for (asked, lives) in [(None, 3600), (Some(900), 900), (Some(7200), 3600)] {
        let key = there.gives(TENANT, "alice", asked).await.ok().unwrap();
        assert_eq!(key.expires, NOW + lives, "{asked:?}");
        assert!(there.acts(&key, NOW + lives - 1).await.is_ok(), "{asked:?}");
        let late = there.acts(&key, NOW + lives).await;
        assert_eq!(late, Err(NoKey::Expired), "{asked:?}");
    }
    let token = there.signer.token_of(ISSUER, "k", "alice");
    let late = there.s3.give_session(TENANT, &token, None, || NOW + 3600);
    assert_eq!(late.await.err(), Some(NotGiven::Refused));
}

/// `I-Acc9`: what the tenant's admin takes away ends the sessions that rest on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_ends_with_what_it_rests_on() {
    let there = There::new().await;
    let end = || Change::End { issuer: None };
    let take_away = || Change::TakeAway {
        issuer: ISSUER.into(),
        key: "k".into(),
    };
    let remove = || Change::Remove {
        issuer: ISSUER.into(),
    };
    for (what, change) in [
        ("key taken away", take_away()),
        ("provider removed", remove()),
        // The last one: no token from before it counts any more.
        ("sessions ended", end()),
    ] {
        there.enter(TENANT).await;
        let key = there.gives(TENANT, "alice", None).await.ok().unwrap();
        assert!(there.acts(&key, NOW).await.is_ok(), "{what}");
        there.change(TENANT, change).await;
        assert_eq!(there.acts(&key, NOW).await, Err(NoKey::Token), "{what}");
        let again = there.gives(TENANT, "alice", None).await;
        assert_eq!(again.err(), Some(NotGiven::Refused), "{what}");
        // Nor does it come back with the provider.
        there.enter(TENANT).await;
        assert_eq!(there.acts(&key, NOW).await, Err(NoKey::Token), "{what}");
    }
}

/// `I-K15`: nothing opens a shredded tenant's sessions, and none is made.
#[tokio::test(flavor = "multi_thread")]
async fn a_shredded_tenant_has_no_session() {
    let there = There::new().await;
    let key = there.gives(TENANT, "alice", None).await.ok().unwrap();
    // Past the time for which one answer of the keyserver is used again.
    there.late.store(2, SeqCst);
    there.keyserver.shredded.store(true, SeqCst);
    let given = there.gives(TENANT, "alice", None).await;
    assert_eq!(given.err(), Some(NotGiven::Refused));
    there.late.store(60, SeqCst);
    assert_eq!(there.acts(&key, NOW).await, Err(NoKey::Token));
}

/// Everybody can write a tenant's id: the keyserver, which makes a tenant's first key when
/// it is asked for one, is asked for no tenant without a provider. Nothing is remembered
/// of such a one either, and it is answered as an unknown issuer is, each time.
#[tokio::test(flavor = "multi_thread")]
async fn nobodys_tenant_reaches_the_keyserver() {
    let there = There::new().await;
    let key = there.gives(TENANT, "alice", None).await.ok().unwrap();
    let strange = there.signer.token_of("https://b.org", "k", "alice");
    for _ in 0..2 {
        let given = there.gives(OTHER, "alice", None).await;
        assert_eq!(given.err(), Some(NotGiven::Refused));
        there.s3.hear().await.ok().unwrap();
        let given = there.s3.give_session(TENANT, &strange, None, || NOW).await;
        assert_eq!(given.err(), Some(NotGiven::Refused));
    }
    assert_eq!(there.admin.kept.remembered.asked_about(), 0);
    let (mut token, _) = read_session(&key.session).unwrap();
    token[16] ^= OTHERS;
    let session = URL_SAFE_NO_PAD.encode(token);
    assert_eq!(read_session(&session).unwrap().1, OTHER);
    let found = there.s3.find(&key.id, Some(&session)).await;
    assert_eq!(found.err(), Some(NoKey::Token));
    let asked = there.keyserver.asked.lock();
    assert!(asked.contains(&TENANT) && !asked.contains(&OTHER));
}

/// `I-A7`: no key without its record. And one with too much in it says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_cannot_be_used_or_recorded_is_not_given() {
    let there = There::new().await;
    let groups: Vec<String> = (0..60).map(|n| format!("{n:0>60}")).collect();
    let groups: Vec<&str> = groups.iter().map(String::as_str).collect();
    let token = there.signer.token_in(ISSUER, "k", "alice", &groups);
    let given = there.s3.give_session(TENANT, &token, None, || NOW).await;
    assert_eq!(given.err(), Some(NotGiven::TooLong));

    there.trail.fails.store(true, SeqCst);
    let given = there.gives(TENANT, "alice", None).await;
    assert_eq!(given.err(), Some(NotGiven::Unavailable));
    assert_eq!(*there.trail.is.lock(), []);
}

/// F-Acc1: a node that is cut off makes no session. Those there are count for as long as its
/// copy may be used.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_cut_off_makes_no_session() {
    let there = There::new().await;
    let key = there.gives(TENANT, "alice", None).await.ok().unwrap();
    assert!(there.acts(&key, NOW).await.is_ok());
    // Of the same tenant, made under a change that this node has not heard of.
    let ahead = There::new().await;
    let key_is_gone = Change::TakeAway {
        issuer: ISSUER.into(),
        key: "k".into(),
    };
    ahead.change(TENANT, key_is_gone).await;
    ahead.enter(TENANT).await;
    let newer = ahead.gives(TENANT, "alice", None).await.ok().unwrap();
    assert_eq!(there.acts(&newer, NOW).await, Err(NoKey::Token));
    there
        .admin
        .store
        .raft()
        .shutdown()
        .await
        .expect("shut down");
    assert!(there.acts(&key, NOW).await.is_ok());
    assert_eq!(there.acts(&newer, NOW).await, Err(NoKey::Unavailable));
    let given = there.gives(TENANT, "alice", None).await;
    assert_eq!(given.err(), Some(NotGiven::Unavailable));
}
