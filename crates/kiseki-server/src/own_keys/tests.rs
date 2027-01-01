use std::collections::VecDeque;

use kiseki_keymanager::internal_provider::InternalProvider;
use kiseki_keymanager::own_key::Adopted;
use kiseki_keymanager::provider::TenantKmsProvider as _;
use kiseki_keymanager::tenant_keys::root_aad;

use super::*;

const TENANT: OrgId = OrgId(Uuid::from_u128(77));
const OTHER: OrgId = OrgId(Uuid::from_u128(78));
const SHARE: [u8; 32] = [9; 32];

/// A provider that answers as it is told, and takes its time.
#[derive(Default)]
struct Told {
    /// Nothing more: it opens the share.
    fails: Mutex<VecDeque<Failure>>,
    always: Mutex<Option<Failure>>,
    takes: Mutex<Duration>,
    asked: AtomicUsize,
    /// Tenants whose tokens it was to drop.
    forgot: Mutex<Vec<OrgId>>,
}

#[async_trait::async_trait]
impl Opens for Told {
    async fn open(
        &self,
        _tenant: OrgId,
        _config: &Config,
        _share: &Share,
    ) -> Result<LockedSecret32, Failure> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let takes = *self.takes.lock().unwrap();
        tokio::time::sleep(takes).await;
        let why = self.fails.lock().unwrap().pop_front();
        match why.or(*self.always.lock().unwrap()) {
            Some(why) => Err(why),
            None => Ok(LockedSecret32::new(SHARE)),
        }
    }

    fn forget(&self, tenant: OrgId) {
        self.forgot.lock().unwrap().push(tenant);
    }
}

impl Told {
    fn asked(&self) -> usize {
        self.asked.swap(0, Ordering::SeqCst)
    }

    fn says(&self, always: Option<Failure>) {
        *self.always.lock().unwrap() = always;
    }

    fn takes(&self, secs: u64) {
        *self.takes.lock().unwrap() = Duration::from_secs(secs);
    }
}

const DOWN: Failure = Failure::NoAnswer("down");

fn adopted(id: u128) -> Adopted {
    Adopted {
        id: Uuid::from_u128(id),
        config: Config::default(),
        share: Share {
            wrapped: b"vault:v1:x".to_vec(),
            check: own_key::check(&SHARE, TENANT.0.as_bytes()).unwrap(),
        },
        since_ms: 1,
    }
}

pub(crate) fn halves(tenant: OrgId, config: u128) -> TenantKeys {
    let half = [5; 32];
    let root = InternalProvider::new(half.to_vec()).wrap(&[6; 32], &root_aad(tenant));
    let keks = [(1, vec![4; 32]), (2, half.to_vec())];
    TenantKeys::from_parts(tenant, keks, root.unwrap(), Some(adopted(config))).unwrap()
}

fn with_a_provider() -> (Arc<Told>, Arc<OwnKeys>) {
    let told = Arc::new(Told::default());
    let gauges = Gauges::register(&prometheus::Registry::new()).unwrap();
    let keys = Arc::new(OwnKeys::new(Arc::clone(&told) as _, gauges));
    (told, keys)
}

/// For a node whose tenants have none.
pub(crate) fn without_a_provider() -> Arc<OwnKeys> {
    with_a_provider().1
}

async fn for_secs(secs: f64) {
    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
}

#[tokio::test]
async fn the_keys_come_from_both_halves() {
    let (_, own) = with_a_provider();
    let keys = own.whole(&halves(TENANT, 1)).await.unwrap();
    let id = TENANT.0.as_bytes();
    assert_eq!(
        keys.root(),
        &*own_key::root(&[6; 32], &SHARE, id).unwrap(),
        "the half alone would be [6; 32]"
    );
    for (epoch, half) in [(1, [4; 32]), (2, [5; 32])] {
        let kek = keys.kek(kiseki_common::tenancy::KeyEpoch(epoch)).unwrap();
        let of_both = own_key::kek(&half, &SHARE, id, epoch).unwrap();
        assert_eq!(kek.material(), &*of_both);
    }
}

/// `I-K16`: five failures, and then one question in 30 s, whoever asks and however often.
#[tokio::test(start_paused = true)]
async fn a_dead_provider_is_left_alone() {
    let (told, own) = with_a_provider();
    told.says(Some(DOWN));
    let keys = halves(TENANT, 1);
    for _ in 0..200 {
        assert!(own.whole(&keys).await.is_err());
        for_secs(0.1).await;
    }
    assert_eq!(told.asked(), 5);
    // The fifth was about 4 s after the first: 20 s are over, and now come 100 s more.
    for _ in 0..1000 {
        assert!(own.whole(&keys).await.is_err());
        for_secs(0.1).await;
    }
    let asked = told.asked();
    assert!((3..=4).contains(&asked), "{asked} in 100 s");
    assert!(own.longest_without() > Duration::from_secs(115));
    // Service comes back by itself.
    told.says(None);
    for_secs(32.0).await;
    own.whole(&keys).await.expect("it answers again");
    assert_eq!(own.longest_without(), Duration::ZERO);
    assert_eq!(told.asked(), 1);
    // And with it the count begins anew.
    for_secs(3.0).await;
    told.says(Some(DOWN));
    for _ in 0..200 {
        assert!(own.whole(&keys).await.is_err());
        for_secs(0.1).await;
    }
    assert_eq!(told.asked(), 5);
}

/// The gauge is for who has to do something: not for a tenant that nobody serves any more, nor for
/// one whose keys are destroyed.
#[tokio::test(start_paused = true)]
async fn only_a_provider_that_is_needed_is_missed() {
    let (told, own) = with_a_provider();
    told.says(Some(DOWN));
    let keys = halves(TENANT, 1);
    for _ in 0..40 {
        assert!(own.whole(&keys).await.is_err());
        for_secs(10.0).await;
    }
    assert!(own.longest_without() >= Duration::from_secs(390));
    for_secs(300.0).await;
    assert_eq!(own.longest_without(), Duration::ZERO);
    assert!(own.whole(&keys).await.is_err());
    assert!(
        own.longest_without() > Duration::from_secs(600),
        "it never answered"
    );
    own.forget(TENANT);
    assert_eq!(own.longest_without(), Duration::ZERO);
    assert_eq!(*told.forgot.lock().unwrap(), [TENANT]);
    let counted = |outcome| own.gauges.asked.with_label_values(&[outcome]).get();
    assert!(counted("no_answer") > 5);
    assert_eq!(counted("opened"), 0);
}

/// One tenant's provider says nothing about that of another.
#[tokio::test(start_paused = true)]
async fn only_the_tenant_whose_provider_is_dead_is_without_keys() {
    let (told, own) = with_a_provider();
    told.fails.lock().unwrap().extend([DOWN; 5]);
    for _ in 0..5 {
        assert!(own.whole(&halves(TENANT, 1)).await.is_err());
        for_secs(1.1).await;
    }
    assert_eq!(own.last(TENANT).unwrap().how, Err(DOWN));
    assert!(own.whole(&halves(TENANT, 1)).await.is_err());
    own.whole(&halves(OTHER, 1)).await.expect("its own breaker");
    // And a new configuration of the same tenant is another provider.
    let new = own.whole(&halves(TENANT, 2)).await;
    new.expect("the admin has adopted another one");
    assert_eq!(own.last(TENANT).unwrap().config, Uuid::from_u128(2));
}

/// However many ask, the provider is asked once at a time, and who waited shares its answer.
#[tokio::test(start_paused = true)]
async fn who_waits_shares_the_answer() {
    let (told, own) = with_a_provider();
    told.takes(4);
    let ask = || async { own.whole(&halves(TENANT, 1)).await.map(drop) };
    let all = futures::future::join_all(std::iter::repeat_with(ask).take(100)).await;
    assert!(all.iter().all(Result::is_ok));
    assert_eq!(told.asked(), 1, "a good answer");

    for_secs(10.0).await;
    told.says(Some(DOWN));
    let all = futures::future::join_all(std::iter::repeat_with(ask).take(100)).await;
    assert!(all.iter().all(Result::is_err));
    assert_eq!(told.asked(), 1, "and a failure");
}

#[tokio::test(start_paused = true)]
async fn only_so_many_wait_for_one_provider() {
    let (told, own) = with_a_provider();
    told.takes(4);
    let one = |tenant| {
        let own = Arc::clone(&own);
        async move { own.share(&halves(tenant, 1)).await.map(drop) }
    };
    let all = std::iter::repeat_with(|| one(TENANT)).take(MAY_WAIT + 10);
    let (all, other) = tokio::join!(futures::future::join_all(all), one(OTHER));
    let refused = all.iter().filter(|a| **a == Err(Failure::TooMany)).count();
    assert_eq!(refused, 10);
    other.expect("others have their own places");
    for_secs(5.0).await;
    one(TENANT).await.expect("the places are free again");
}

/// An answer serves for two seconds. Then the share is asked for anew, and is not in memory.
#[tokio::test(start_paused = true)]
async fn a_share_is_kept_for_two_seconds() {
    let (told, own) = with_a_provider();
    let has = || {
        let of = own.of(TENANT);
        let asked = of.asked.try_lock().unwrap();
        asked.as_ref().is_some_and(|asked| asked.last.is_some())
    };
    own.whole(&halves(TENANT, 1)).await.unwrap();
    for_secs(1.9).await;
    own.whole(&halves(TENANT, 1)).await.unwrap();
    assert_eq!(told.asked(), 1);
    assert!(has());
    for_secs(0.2).await;
    assert!(!has(), "it stays in memory");
    own.whole(&halves(TENANT, 1)).await.unwrap();
    assert_eq!(told.asked(), 1);
}

/// What a tenant's keys are good for counts from the question to the provider, also for who got a
/// share that another one had asked for.
#[tokio::test(start_paused = true)]
async fn a_shared_answer_is_as_old_as_its_question() {
    let (told, own) = with_a_provider();
    told.takes(1);
    let keys = halves(TENANT, 1);
    let (_, asked) = own.share(&keys).await.unwrap();
    for_secs(0.5).await;
    let (_, again) = own.share(&keys).await.unwrap();
    assert_eq!(again, asked);
    assert_eq!(asked.elapsed(), Duration::from_millis(1500));
    // One that took longer than an answer serves is for those who waited for it.
    told.takes(3);
    for_secs(2.0).await;
    let _ = (told.asked(), own.share(&keys).await.unwrap());
    for_secs(0.1).await;
    own.share(&keys).await.unwrap();
    assert_eq!(told.asked(), 2);
}

/// Who asked may go away. The answer, and above all a failure, is still noted.
#[tokio::test(start_paused = true)]
async fn a_question_is_finished_without_who_asked() {
    let (told, own) = with_a_provider();
    told.takes(3);
    told.says(Some(DOWN));
    let keys = halves(TENANT, 1);
    for _ in 0..20 {
        let asks = own.whole(&keys);
        let gone = tokio::time::timeout(Duration::from_secs(1), asks).await;
        assert!(gone.is_err() || gone.unwrap().is_err());
        for_secs(3.5).await;
    }
    let asked = told.asked();
    assert!(
        (5..=8).contains(&asked),
        "{asked}: the breaker never opened"
    );
}

#[tokio::test(start_paused = true)]
async fn a_question_takes_five_seconds_at_most() {
    let (told, own) = with_a_provider();
    told.takes(3600);
    let began = Instant::now();
    assert!(own.whole(&halves(TENANT, 1)).await.is_err());
    assert_eq!(began.elapsed(), IN_ALL);
}

/// A node that starts opens many tenants' data one after another. Dead providers must not keep it
/// from starting.
#[tokio::test(start_paused = true)]
async fn all_providers_together_hold_up_a_start_for_30_s() {
    let (told, own) = with_a_provider();
    told.takes(3600);
    own.starts();
    let began = Instant::now();
    for tenant in 100..150 {
        let tenant = OrgId(Uuid::from_u128(tenant));
        assert!(own.whole(&halves(tenant, 1)).await.is_err());
    }
    assert_eq!(began.elapsed(), AT_START);
    told.takes(0);
    let late = OrgId(Uuid::from_u128(200));
    assert!(own.whole(&halves(late, 1)).await.is_err());
    own.has_started();
    own.whole(&halves(late, 1)).await.expect("it serves now");
}

/// One that was asked in vain while the node starts gets no more of the time that is for all.
#[tokio::test(start_paused = true)]
async fn a_start_does_not_ask_twice_in_vain() {
    let (told, own) = with_a_provider();
    told.says(Some(DOWN));
    own.starts();
    for _ in 0..3 {
        assert!(own.whole(&halves(TENANT, 1)).await.is_err());
        for_secs(2.0).await;
    }
    assert_eq!(told.asked(), 1);
    // A new configuration is another matter, and so is another tenant.
    assert!(own.whole(&halves(TENANT, 2)).await.is_err());
    assert!(own.whole(&halves(OTHER, 1)).await.is_err());
    assert_eq!(told.asked(), 2);
    for_secs(2.0).await;
    own.has_started();
    assert!(own.whole(&halves(TENANT, 2)).await.is_err());
    assert_eq!(told.asked(), 1);
}

/// The keyservers are there for all tenants. While the keys of one cannot be used, they are asked
/// for it once a second, whoever needs them, and a shred is still heard.
#[tokio::test(start_paused = true)]
async fn the_key_group_is_not_asked_for_keys_that_cannot_be_used() {
    let (_, own) = with_a_provider();
    let asks = |n: usize| (0..n).filter(|_| own.asks(TENANT)).count();
    assert_eq!(asks(5), 5);
    own.can_use(TENANT, false);
    let mut asked = 0;
    for _ in 0..100 {
        asked += asks(5);
        assert!(own.asks(OTHER));
        for_secs(0.1).await;
    }
    assert!((9..=10).contains(&asked), "{asked} in 10 s");
    own.can_use(TENANT, true);
    assert_eq!(asks(5), 5);
}

#[test]
fn a_server_says_which_hosts_it_does_not_understand() {
    assert!(permitted("").unwrap().is_none());
    assert!(permitted("vault.example:8200").unwrap().is_some());
    let wrong = permitted("https://vault.example").err().unwrap();
    assert!(wrong.contains("KISEKI_KMS_HOSTS"), "{wrong}");
}

mod fill;
mod real_vault;
mod with_vault;
