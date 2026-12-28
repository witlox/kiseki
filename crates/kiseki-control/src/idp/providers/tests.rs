use super::super::kerberos::Naming;
use super::super::session::{Over, Session, DEFAULT_LIFE_S};
use super::super::tests::{token, Signer, ISSUER, NOW};
use super::*;

/// The provider of `issuer` with these keys.
fn provider(issuer: &str, keys: &[(&str, &Signer)]) -> Provider {
    let key = |(id, signer): &(&str, &Signer)| SigningKey {
        id: (*id).into(),
        public: signer.public(),
    };
    Provider {
        issuer: issuer.into(),
        audience: "kiseki".into(),
        groups_claim: "groups".into(),
        group_prefix: String::new(),
        conditions: Vec::new(),
        naming: Naming::default(),
        keys: keys.iter().map(key).collect(),
    }
}

fn having(keys: &[(&str, &Signer)]) -> Providers {
    let mut providers = Providers::default();
    enter(&mut providers, provider(ISSUER, keys));
    providers
}

fn enter(providers: &mut Providers, provider: Provider) {
    providers.enter(provider, false, false).unwrap();
}

/// Alice's token of a minute ago, signed by `signer` under the id `key`.
fn under(providers: &Providers, signer: &Signer, key: &str) -> Under {
    let (_, under) = providers
        .vouched(&token(signer, key, NOW - 60), NOW)
        .unwrap();
    assert!(providers.still_counts(&under));
    under
}

#[test]
fn a_key_that_is_taken_away_ends_what_it_vouched_for_and_nothing_else() {
    let (one, two) = (Signer::ec(), Signer::ec());
    let mut providers = having(&[("k1", &one), ("k2", &two)]);
    let (by_one, by_two) = (under(&providers, &one, "k1"), under(&providers, &two, "k2"));
    for _ in 0..2 {
        providers.take_away(ISSUER, "k1").unwrap();
        assert!(!providers.still_counts(&by_one));
        assert!(providers.still_counts(&by_two));
        assert_eq!(providers.taken_away(ISSUER).collect::<Vec<_>>(), ["k1"]);
    }
    let answer = providers.vouched(&token(&one, "k1", NOW - 60), NOW);
    assert_eq!(answer, Err(Refused::UnknownKey));
    let unknown = providers.take_away("https://b.org", "k1");
    assert_eq!(unknown, Err(BadProvider::Unknown));
    let no_id = providers.take_away(ISSUER, "");
    assert_eq!(no_id, Err(BadProvider::Claims));

    // The provider may go on publishing it, also under another id.
    let both = provider(ISSUER, &[("k1", &one), ("k2", &two)]);
    let renamed = provider(ISSUER, &[("k9", &one), ("k2", &two)]);
    for published in [&both, &renamed] {
        let keys = published.keys.clone();
        assert_eq!(providers.fetched(ISSUER, keys), Ok(false));
        let again = providers.enter(published.clone(), false, false);
        assert_eq!(again, Err(BadProvider::TakenAway));
    }
    assert!(!providers.still_counts(&by_one));

    // The admin may bring it back. That does not bring back what it vouched for.
    providers.enter(both, true, false).unwrap();
    assert!(!providers.still_counts(&by_one));
    assert!(providers.still_counts(&by_two));
    under(&providers, &one, "k1");
    assert_eq!(providers.taken_away(ISSUER).count(), 0);
}

#[test]
fn a_key_that_is_taken_away_does_not_come_back_with_its_provider() {
    let (one, two) = (Signer::ec(), Signer::ec());
    let mut providers = having(&[("k1", &one), ("k2", &two)]);
    providers.take_away(ISSUER, "k1").unwrap();
    providers.remove(ISSUER).unwrap();
    enter(&mut providers, provider(ISSUER, &[("k2", &two)]));
    let published = provider(ISSUER, &[("k1", &one), ("k2", &two)]).keys;
    assert_eq!(providers.fetched(ISSUER, published), Ok(false));
    let answer = providers.vouched(&token(&one, "k1", NOW - 60), NOW);
    assert_eq!(answer, Err(Refused::UnknownKey));
}

/// A stolen key can always be taken away, also the only one: nobody is let in then.
#[test]
fn the_last_key_is_taken_away() {
    let (one, two) = (Signer::ec(), Signer::ec());
    let mut providers = having(&[("k1", &one), ("k2", &two)]);
    let by_two = under(&providers, &two, "k2");
    providers.take_away(ISSUER, "k1").unwrap();
    // The provider no longer publishes the other one, so it ends as well.
    let published = provider(ISSUER, &[("k1", &one)]).keys;
    assert_eq!(providers.fetched(ISSUER, published), Ok(true));
    assert!(!providers.still_counts(&by_two));
    assert_eq!(providers.all()[0].provider.keys, Vec::new());

    let mut providers = having(&[("k1", &one)]);
    let by_one = under(&providers, &one, "k1");
    providers.take_away(ISSUER, "k1").unwrap();
    assert!(!providers.still_counts(&by_one));
    // The rest of it can still be changed.
    let mut other = provider(ISSUER, &[]);
    other.audience = "other".into();
    enter(&mut providers, other);
    enter(&mut providers, provider(ISSUER, &[("k2", &two)]));
    under(&providers, &two, "k2");
}

#[test]
fn a_provider_changes_its_keys_without_logging_anybody_out() {
    let (one, two, three) = (Signer::ec(), Signer::ec(), Signer::ec());
    let mut providers = having(&[("k1", &one), ("k2", &two)]);
    let by_two = under(&providers, &two, "k2");
    let by_one = under(&providers, &one, "k1");
    let next = provider(ISSUER, &[("k2", &two), ("k3", &three)]).keys;
    assert_eq!(providers.fetched(ISSUER, next.clone()), Ok(true));
    assert_eq!(providers.fetched(ISSUER, next), Ok(false));
    assert!(providers.still_counts(&by_two));
    assert!(!providers.still_counts(&by_one));
    under(&providers, &three, "k3");
    assert_eq!(
        providers.fetched(ISSUER, Vec::new()),
        Err(BadProvider::NoKey)
    );
    let other = providers.fetched("https://b.org", Vec::new());
    assert_eq!(other, Err(BadProvider::Unknown));
    assert!(providers.still_counts(&by_two));
}

#[test]
fn another_key_under_the_same_id_is_another_key() {
    let (one, two, three) = (Signer::ec(), Signer::ec(), Signer::ec());
    let first = [("k1", &one), ("k3", &three)];
    let later = provider(ISSUER, &[("k1", &two), ("k3", &three)]);
    let between = provider(ISSUER, &[("k3", &three)]);
    for (by_hand, gap) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut providers = having(&first);
        let before = under(&providers, &one, "k1");
        let by_three = under(&providers, &three, "k3");
        for next in [gap.then_some(&between), Some(&later)] {
            let Some(next) = next else { continue };
            if by_hand {
                enter(&mut providers, next.clone());
            } else {
                assert_eq!(providers.fetched(ISSUER, next.keys.clone()), Ok(true));
            }
            assert!(!providers.still_counts(&before), "{by_hand} {gap}");
            assert!(providers.still_counts(&by_three), "{by_hand} {gap}");
        }
        under(&providers, &two, "k1");
    }
}

#[test]
fn what_a_provider_has_to_say_is_changed() {
    let signer = Signer::ec();
    let same = provider(ISSUER, &[("k1", &signer)]);
    let mut providers = having(&[("k1", &signer)]);
    let before = under(&providers, &signer, "k1");
    let without_keys = Provider {
        keys: Vec::new(),
        ..same.clone()
    };
    for again in [&same, &without_keys] {
        enter(&mut providers, again.clone());
        assert!(providers.still_counts(&before));
    }

    let changes: [fn(&mut Provider); 4] = [
        |p| p.audience = "other".into(),
        |p| p.conditions = vec![("hd".into(), "example.org".into())],
        |p| p.groups_claim = "roles".into(),
        |p| p.group_prefix = "kiseki-".into(),
    ];
    for (n, change) in changes.into_iter().enumerate() {
        let mut providers = providers.clone();
        let mut provider = same.clone();
        change(&mut provider);
        enter(&mut providers, provider);
        assert!(!providers.still_counts(&before), "change {n}");
    }
}

/// What was issued before does not count, by the clock of a provider that is 5 s ahead.
const ENDED: u64 = NOW + 5;

#[test]
fn an_admin_ends_all_sessions() {
    let signer = Signer::ec();
    let mut providers = having(&[("k1", &signer)]);
    let other = "https://b.org";
    enter(&mut providers, provider(other, &[("k1", &signer)]));
    let before = under(&providers, &signer, "k1");
    let of_other = Under {
        issuer: other.into(),
        key: providers.all()[1].since[0],
        epoch: providers.all()[1].epoch,
    };
    assert!(providers.still_counts(&of_other));

    providers.end_sessions(Some(ISSUER), NOW).unwrap();
    assert!(!providers.still_counts(&before));
    assert!(providers.still_counts(&of_other));
    // A token that is used directly is held to the same.
    let old = providers.vouched(&token(&signer, "k1", ENDED - 1), ENDED);
    assert_eq!(old, Err(Refused::Ended));
    let undated = Signer::undated(&signer, "k1");
    assert_eq!(providers.vouched(&undated, NOW), Err(Refused::Ended));
    let new = providers.vouched(&token(&signer, "k1", ENDED), ENDED);
    assert!(new.is_ok());

    let unknown = providers.end_sessions(Some("https://c.org"), NOW);
    assert_eq!(unknown, Err(BadProvider::Unknown));
    // A clock that is behind does not take back what was ended.
    providers.end_sessions(None, NOW - 100).unwrap();
    assert!(!providers.still_counts(&of_other));
    assert_eq!(providers.all()[0].ended, Some(ENDED));
}

/// A tenant is not made into one that had a provider by ending what it never had: its
/// buckets without a list would close for good (ADR-059 D8).
#[test]
fn there_is_nothing_to_end_without_a_provider() {
    let mut providers = Providers::default();
    let answer = providers.end_sessions(None, NOW);
    assert_eq!(answer, Err(BadProvider::Unknown));
    assert_eq!(providers, Providers::default());
}

/// Whichever comes first, removing it or ending all sessions, and whether they are ended
/// for it alone or for the tenant.
#[test]
fn a_provider_that_is_entered_again_begins_anew() {
    let signer = Signer::ec();
    for (removed_first, of) in [(false, None), (false, Some(ISSUER)), (true, None)] {
        let mut providers = having(&[("k1", &signer)]);
        let before = under(&providers, &signer, "k1");
        if removed_first {
            providers.remove(ISSUER).unwrap();
            providers.end_sessions(None, NOW).unwrap();
        } else {
            providers.end_sessions(of, NOW).unwrap();
            providers.remove(ISSUER).unwrap();
        }
        assert!(providers.is_empty());
        assert!(!providers.still_counts(&before));
        assert_eq!(providers.remove(ISSUER), Err(BadProvider::Unknown));

        enter(&mut providers, provider(ISSUER, &[("k1", &signer)]));
        assert!(!providers.still_counts(&before));
        let old = providers.vouched(&token(&signer, "k1", NOW - 60), NOW);
        assert_eq!(old, Err(Refused::Ended), "removed first: {removed_first}");
        let new = providers.vouched(&token(&signer, "k1", ENDED), ENDED);
        assert!(new.is_ok());
    }
}

#[test]
fn there_is_an_end_to_what_is_kept() {
    let signer = Signer::ec();
    let mut providers = Providers::default();
    for n in 0..MAX_PROVIDERS {
        let issuer = format!("https://p{n}.org");
        enter(&mut providers, provider(&issuer, &[("k1", &signer)]));
    }
    let ninth = provider(ISSUER, &[("k1", &signer)]);
    assert_eq!(
        providers.enter(ninth, false, false),
        Err(BadProvider::TooMany)
    );
    // One that is there can still be changed, but not be longer than its share.
    let first = "https://p0.org";
    enter(&mut providers, provider(first, &[("k2", &signer)]));
    let ids: Vec<_> = (0..20).map(|n| format!("{n:0>200}")).collect();
    let many: Vec<_> = ids.iter().map(|id| (id.as_str(), &signer)).collect();
    let many = provider(first, &many);
    let before = providers.clone();
    let fetched = providers.fetched(first, many.keys.clone());
    assert_eq!(fetched, Err(BadProvider::TooLarge));
    assert_eq!(
        providers.enter(many, false, false),
        Err(BadProvider::TooLarge)
    );
    assert_eq!(providers, before);
}

/// How somebody is named is a part of what is kept.
#[test]
fn a_long_claim_leaves_less_room_for_keys() {
    let signer = Signer::ec();
    let longest = |claim: &str| {
        let fits = |length: &usize| {
            let mut ids: Vec<_> = (0..14).map(|n| format!("{n:0>210}")).collect();
            ids.push("k".repeat(*length));
            let keys: Vec<_> = ids.iter().map(|id| (id.as_str(), &signer)).collect();
            let mut provider = provider(ISSUER, &keys);
            provider.naming.claim = claim.into();
            Providers::default().enter(provider, false, false).is_ok()
        };
        (1..=255).rev().find(fits).unwrap()
    };
    let short = longest("sub");
    assert!(short < 255, "it is the room that ends it");
    assert_eq!(longest(&"c".repeat(53)), short - 50);
}

/// Taking away is never refused. When no more can be remembered, nothing is taken any
/// more from what the provider publishes, and the admin says of each new key that it may
/// come.
#[test]
fn a_key_is_taken_away_also_when_no_more_can_be_remembered() {
    let (one, two) = (Signer::ec(), Signer::ec());
    let short = |n: usize| format!("n{n}");
    let long = |n: usize| format!("{n:0>250}");
    let names: [&dyn Fn(usize) -> String; 2] = [&short, &long];
    for name in names {
        let mut providers = having(&[("k1", &one), ("k2", &two)]);
        for n in 0..MAX_REMOVED {
            providers.take_away(ISSUER, &name(n)).unwrap();
        }
        let remembered = providers.taken_away(ISSUER).count();
        let before = under(&providers, &one, "k1");
        providers.take_away(ISSUER, "k1").unwrap();
        assert!(!providers.still_counts(&before));
        assert_eq!(providers.taken_away(ISSUER).count(), remembered);

        let both = provider(ISSUER, &[("k1", &one), ("k2", &two)]);
        let fetched = providers.fetched(ISSUER, both.keys.clone());
        assert_eq!(fetched, Err(BadProvider::TooManyRemoved));
        let entered = providers.enter(both.clone(), false, false);
        assert_eq!(entered, Err(BadProvider::TakenAway));
        enter(&mut providers, provider(ISSUER, &[("k2", &two)]));
        providers.enter(both, true, false).unwrap();
        under(&providers, &one, "k1");
    }
}

#[test]
fn no_log_gets_a_tenants_provider() {
    let signer = Signer::ec();
    let mut providers = having(&[("k1", &signer)]);
    let by = under(&providers, &signer, "k1");
    providers.take_away(ISSUER, "k1").unwrap();
    let printed = format!("{providers:?} {by:?}");
    assert!(!printed.contains("example"), "{printed}");
}

/// A key made at `now`, and what the providers say of it.
fn session(providers: &Providers, signer: &Signer, asked: Option<u64>) -> Session {
    let vouched = providers.vouched(&token(signer, "k1", NOW - 60), NOW);
    Session::new("KT1".into(), vouched.unwrap(), NOW, asked)
}

#[test]
fn a_session_ends_with_its_token_or_before() {
    let one = Signer::ec();
    let providers = having(&[("k1", &one)]);
    let (who, _) = providers
        .vouched(&token(&one, "k1", NOW - 60), NOW)
        .unwrap();
    let left = who.expires - NOW;
    let life = |asked| session(&providers, &one, asked).expires - NOW;
    assert_eq!(life(None), DEFAULT_LIFE_S.min(left));
    assert_eq!(life(Some(1)), 1);
    assert_eq!(life(Some(left + 1)), left);
    let session = session(&providers, &one, Some(100));
    assert_eq!(session.counts(&providers, NOW + 99), Ok(()));
    assert_eq!(session.counts(&providers, NOW + 100), Err(Over::Expired));
}

#[test]
fn a_session_ends_with_what_it_rests_on() {
    let (one, two) = (Signer::ec(), Signer::ec());
    let before = having(&[("k1", &one), ("k2", &two)]);
    let session = session(&before, &one, None);
    let after = |change| {
        let mut now = before.clone();
        now.make(&mut Services::new(), change, NOW).unwrap();
        session.counts(&now, NOW)
    };
    let issuer = || ISSUER.to_owned();
    let take = |key: &str| Change::TakeAway {
        issuer: issuer(),
        key: key.into(),
    };
    assert_eq!(after(take("k1")), Err(Over::Ended));
    assert_eq!(after(take("k2")), Ok(()));
    assert_eq!(after(Change::End { issuer: None }), Err(Over::Ended));
    assert_eq!(after(Change::Remove { issuer: issuer() }), Err(Over::Ended));
}

/// A node that has not heard of the change that a session was made under cannot say that
/// it does not count.
#[test]
fn providers_know_whether_a_session_is_of_a_later_change() {
    let (one, two) = (Signer::ec(), Signer::ec());
    let old = having(&[("k1", &one)]);
    let mut new = old.clone();
    let both = provider(ISSUER, &[("k1", &one), ("k2", &two)]).keys;
    assert_eq!(new.fetched(ISSUER, both), Ok(true));
    let by_two = under(&new, &two, "k2");
    assert!(old.are_older_than(&by_two) && !new.are_older_than(&by_two));
    assert!(!old.are_older_than(&under(&new, &one, "k1")));
    new.end_sessions(None, NOW - 3600).unwrap();
    assert!(old.are_older_than(&under(&new, &one, "k1")));
}
