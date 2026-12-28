use kiseki_control::control_audit::AuditPhase;
use kiseki_control::idp::providers::Change;
use kiseki_gateway::mem_gateway::rights::NoIdentity;

use super::super::access_keys::tests::OTHER;
use super::super::identities::tests::{provider_of, refused, who, Signer, NOW};
use super::super::rights::tests::{admin, TENANT};
use super::*;
use crate::idp_fetch::tests::{ok, Idp};

/// What the audit log would have, in order.
#[derive(Default)]
struct Trail(Mutex<Vec<(String, ProviderChange, AuditPhase)>>);

#[tonic::async_trait]
impl ControlAuditRecorder for Trail {
    async fn commit(
        &self,
        actor: &str,
        action: &ControlAuditAction,
        phase: &AuditPhase,
    ) -> Result<(), Status> {
        let ControlAuditAction::ChangeProviders { tenant, what } = action else {
            panic!("{action:?}");
        };
        assert_eq!(*tenant, TENANT);
        let entry = (actor.to_owned(), *what, phase.clone());
        self.0.lock().push(entry);
        Ok(())
    }
}

struct There {
    idp: Idp,
    keys: Arc<ProviderKeys>,
    trail: Arc<Trail>,
    age: IntGaugeVec,
}

impl There {
    /// A tenant whose provider was entered with a key that it uses no more. This node leads.
    async fn new() -> Self {
        let idp = Idp::start().await;
        let trail = Arc::<Trail>::default();
        let name = prometheus::Opts::new("age", "age");
        let age = IntGaugeVec::new(name, &["tenant"]).unwrap();
        let admin = Arc::new(admin(&Arc::default(), None).await);
        let recorder = Arc::clone(&trail) as _;
        let failures = IntCounter::new("failures", "failures").unwrap();
        let told = (age.clone(), failures);
        let keys = ProviderKeys::new(idp.fetcher(), admin, recorder, 7, told);
        let there = Self {
            idp,
            keys,
            trail,
            age,
        };
        there.enter(TENANT, &there.idp.issuer).await;
        there
    }

    fn admin(&self) -> &Arc<RightsAdmin> {
        &self.keys.admin
    }

    async fn enter(&self, tenant: OrgId, issuer: &str) {
        let provider = provider_of(issuer, vec![Signer::new().published("old")]);
        let enter = Change::Enter {
            provider,
            bring_back: false,
            means_others: false,
        };
        self.change(tenant, enter).await;
    }

    async fn change(&self, tenant: OrgId, change: Change) {
        let seen = self.admin().providers(tenant).await.unwrap();
        let seen = seen.map(|set| set.change);
        let changed = self.admin().change_providers(tenant, change, seen).await;
        changed.unwrap();
    }

    /// The ids of the keys that the control plane has.
    async fn has(&self) -> Vec<String> {
        let set = self.admin().providers(TENANT).await.unwrap().unwrap();
        let keys = set.what.all().iter().flat_map(|kept| &kept.provider.keys);
        keys.map(|key| key.id.clone()).collect()
    }

    async fn shows(&self, signer: &Signer, id: &str) -> Result<String, NoIdentity> {
        let token = signer.token_of(&self.idp.issuer, id, "alice");
        who(self.admin(), &token, NOW).await
    }

    /// As if the last fetch had begun that much earlier.
    async fn a_while_ago(&self, tenant: OrgId, ago: Duration) {
        let last = self.keys.of(tenant);
        let mut last = last.lock().await;
        let earlier = |at: Instant| at.checked_sub(ago).unwrap();
        last.fetch = last.fetch.map(|(began, good)| (earlier(began), good));
        last.good = last.good.map(earlier);
    }

    fn times_asked(&self) -> usize {
        let asked = self.idp.asked.lock().unwrap();
        asked.iter().filter(|path| *path == "/keys").count()
    }

    fn ages(&self) -> usize {
        use prometheus::core::Collector as _;
        self.age.collect()[0].get_metric().len()
    }
}

/// ADR-059 D2: what the cluster fetches is in the control plane as what an admin enters is,
/// and in the audit log.
#[tokio::test(flavor = "multi_thread")]
async fn the_leader_puts_what_a_provider_publishes_in_the_control_plane() {
    let there = There::new().await;
    let signer = Signer::new();
    there.idp.publishes(&[("one", signer.public())]);
    assert!(refused(&there.shows(&signer, "one").await));
    there.keys.refresh(TENANT).await.unwrap();
    assert_eq!(there.shows(&signer, "one").await, Ok("alice".into()));
    let of = |phase| ("node 7".to_owned(), ProviderChange::Keys, phase);
    let once = [of(AuditPhase::Requested), of(AuditPhase::Applied)];
    assert_eq!(*there.trail.0.lock(), once);

    // Not twice in a minute, whoever asks. It cannot say then that it has them all.
    let again = there.keys.refresh(TENANT).await.unwrap_err();
    assert_eq!(again.code(), tonic::Code::Unavailable);
    assert_eq!(there.times_asked(), 1);
    // The same keys are no change.
    there.a_while_ago(TENANT, PAUSE).await;
    there.keys.refresh(TENANT).await.unwrap();
    assert_eq!(there.times_asked(), 2);
    assert_eq!(*there.trail.0.lock(), once);

    // One that is not published any more ends.
    let next = Signer::new();
    there.idp.publishes(&[("two", next.public())]);
    there.a_while_ago(TENANT, PAUSE).await;
    there.keys.refresh(TENANT).await.unwrap();
    assert!(there.shows(&signer, "one").await.is_err());
    assert_eq!(there.shows(&next, "two").await, Ok("alice".into()));
}

/// F-Acc1: the last good set counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_that_is_away_takes_no_key_with_it() {
    let there = There::new().await;
    let signer = Signer::new();
    there.idp.publishes(&[("one", signer.public())]);
    there.keys.refresh(TENANT).await.unwrap();
    let nothing = [
        "HTTP/1.1 503 Away\r\ncontent-length: 0\r\n\r\n".to_owned(),
        ok(r#"{"keys": []}"#),
    ];
    for answer in nothing {
        there.idp.answers("/keys", answer);
        there.a_while_ago(TENANT, PAUSE).await;
        let failed = there.keys.refresh(TENANT).await.unwrap_err();
        assert_eq!(failed.code(), tonic::Code::Unavailable);
        assert!(!failed.message().contains("localhost"), "{failed}");
        assert_eq!(there.shows(&signer, "one").await, Ok("alice".into()));
    }
    assert_eq!(there.keys.failures.get(), 2);
    let last = there.keys.of(TENANT);
    let good = last.lock().await.good.unwrap();
    assert!(
        good.elapsed() >= 2 * PAUSE,
        "its age is that of the good one"
    );
}

/// The admin said that a key is not to be trusted. The provider may not know that yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_was_taken_away_is_not_fetched_back() {
    let there = There::new().await;
    let (stolen, next) = (Signer::new(), Signer::new());
    there.idp.publishes(&[("one", stolen.public())]);
    there.keys.refresh(TENANT).await.unwrap();
    let (issuer, key) = (there.idp.issuer.clone(), "one".to_owned());
    there.change(TENANT, Change::TakeAway { issuer, key }).await;
    let both = [("one", stolen.public()), ("two", next.public())];
    there.idp.publishes(&both);
    there.a_while_ago(TENANT, PAUSE).await;
    there.keys.refresh(TENANT).await.unwrap();
    assert_eq!(there.has().await, ["two"]);
}

/// What an admin does while the provider is asked stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_an_admin_made_meanwhile_stays() {
    let there = There::new().await;
    let signer = Signer::new();
    there.idp.publishes(&[("one", signer.public())]);
    let keys = there.idp.fetcher().keys(&there.idp.issuer).await.unwrap();
    let (_, mut seen) = there.keys.to_fetch(TENANT).await.unwrap();
    there.change(TENANT, Change::End { issuer: None }).await;
    let issuer = there.idp.issuer.clone();
    let put = there.keys.put(TENANT, issuer, keys, &mut seen).await;
    assert!(put.is_err());
    assert_eq!(there.has().await, ["old"]);
}

/// D2: a token whose key this node does not know has the leader look, and somebody who
/// makes up keys has the provider asked once a minute at most.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_nobody_knows_is_asked_for() {
    let there = There::new().await;
    there.keys.serve_this_node();
    let (signer, stranger) = (Signer::new(), Signer::new());
    there.idp.publishes(&[("one", signer.public())]);
    assert_eq!(there.shows(&signer, "one").await, Ok("alice".into()));
    assert_eq!(there.times_asked(), 1);
    // This node cannot tell, since it may not ask again now.
    let unknown = there.shows(&stranger, "made up").await;
    assert_eq!(unknown, Err(NoIdentity::Unavailable));
    assert_eq!(there.times_asked(), 1);
    // Whose signature is wrong is told so, and nobody is asked.
    assert!(refused(&there.shows(&stranger, "one").await));
}

/// It asked after the token came, so there is no such key.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_the_provider_does_not_have_is_refused() {
    let there = There::new().await;
    there.keys.serve_this_node();
    let signer = Signer::new();
    there.idp.publishes(&[("one", signer.public())]);
    assert!(refused(&there.shows(&Signer::new(), "made up").await));
    assert_eq!(there.has().await, ["one"]);
}

/// The operator permits hosts. Of another one nothing is asked, and its keys are the
/// admin's to enter, as they were.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_on_another_host_is_left_to_the_admin() {
    let there = There::new().await;
    there.keys.serve_this_node();
    let other = Idp::start().await;
    there.enter(OTHER, &other.issuer).await;
    there.keys.refresh(OTHER).await.unwrap();
    assert_eq!(*other.asked.lock().unwrap(), Vec::<String>::new());
    let token = Signer::new().token_of(&other.issuer, "x", "bob");
    let bob = there.admin().kept.who_shows(OTHER, &token, || NOW).await;
    assert!(matches!(bob, Err(NoIdentity::Refused(_))), "{bob:?}");
}

/// Every hour, after a failure every five minutes; and the age is told until the tenant has
/// no provider any more.
#[tokio::test(flavor = "multi_thread")]
async fn the_leader_looks_by_itself() {
    let there = There::new().await;
    let round = async |ago| {
        there.a_while_ago(TENANT, ago).await;
        there.keys.round().await;
        there.times_asked()
    };
    // Nothing is published yet.
    assert_eq!(round(Duration::ZERO).await, 1);
    assert_eq!(round(AGAIN / 2).await, 1);
    let signer = Signer::new();
    there.idp.publishes(&[("one", signer.public())]);
    assert_eq!(round(AGAIN / 2).await, 2);
    assert_eq!(there.has().await, ["one"]);
    assert_eq!(round(EVERY / 2).await, 2);
    let tenant = TENANT.0.to_string();
    let age = there.age.with_label_values(&[tenant.as_str()]).get();
    assert!((1800..1900).contains(&age), "{age}");
    assert_eq!(round(EVERY / 2).await, 3);

    let issuer = there.idp.issuer.clone();
    there.change(TENANT, Change::Remove { issuer }).await;
    assert_eq!(round(Duration::ZERO).await, 3);
    let last = there.keys.of(TENANT);
    let last = last.lock().await;
    let (change, something) = last.looked.unwrap();
    assert!(!something && last.may_rest(change) && !last.may_rest(Uuid::new_v4()));
    assert_eq!(there.ages(), 0);
}

/// Once no more removals can be remembered a removed key could come back with a fetch, so there
/// is none, and nobody is told to wait for one.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_fetched_once_removals_would_be_forgotten() {
    let there = There::new().await;
    there.keys.serve_this_node();
    let signer = Signer::new();
    there.idp.publishes(&[("one", signer.public())]);
    let issuer = || there.idp.issuer.clone();
    for n in 0..30 {
        if there.keys.to_fetch(TENANT).await.unwrap().0.is_empty() {
            break;
        }
        let key = format!("{n:0200}");
        let keys = vec![signer.published(&key)];
        let fetched = Change::Fetched {
            issuer: issuer(),
            keys,
        };
        there.change(TENANT, fetched).await;
        let issuer = issuer();
        there.change(TENANT, Change::TakeAway { issuer, key }).await;
    }
    there.keys.refresh(TENANT).await.unwrap();
    assert_eq!(there.times_asked(), 0);
    assert!(refused(&there.shows(&signer, "one").await));
}
