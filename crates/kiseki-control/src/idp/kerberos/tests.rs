use kiseki_common::rights::Who;
use serde_json::json;

use super::super::providers::{Change, Providers};
use super::super::tests::{Signer, ISSUER, NOW};
use super::super::{Provider, SigningKey};
use super::*;

const REALM: &str = "EXAMPLE.ORG";

fn realm(in_subject: bool, ignores_case: bool) -> Realm {
    Realm {
        name: REALM.into(),
        in_subject,
        ignores_case,
    }
}

fn naming(realm: Realm) -> Naming {
    Naming {
        claim: SUBJECT.into(),
        realm: Some(realm),
    }
}

/// Two texts for one person would let them out of what is denied to one of them.
#[test]
fn a_ticket_and_a_token_name_the_same_person() {
    let of = |in_subject, ignores_case| naming(realm(in_subject, ignores_case));
    let token = |naming: &Naming, subject: &str| naming.of_token(&json!({ "sub": subject })).ok();
    for (naming, ticket, text) in [
        (of(false, false), "alice", Some("alice")),
        (of(false, false), "Alice", Some("Alice")),
        (of(false, true), "alice", Some("alice")),
        (of(false, true), "Alice", None),
        (of(false, true), "élise", None),
        (of(true, false), "alice", Some("alice@EXAMPLE.ORG")),
        (of(true, true), "alice", Some("alice@EXAMPLE.ORG")),
        (of(true, true), "Alice", None),
        (of(true, false), "nfs/a", Some("nfs/a@EXAMPLE.ORG")),
        (Naming::default(), "alice", None),
    ] {
        assert_eq!(naming.of_ticket(ticket).as_deref(), text, "{ticket}");
        if let Some(text) = text {
            assert_eq!(token(&naming, text).as_deref(), Some(text));
        }
    }
    // Tokens whose text no ticket could have.
    for (naming, subject, counts) in [
        (of(false, true), "Alice", false),
        (of(false, false), "Alice", true),
        (of(true, true), "alice@example.org", false),
        (of(true, true), "alice", false),
        (of(true, true), "@EXAMPLE.ORG", false),
        (of(true, true), "aliceEXAMPLE.ORG", false),
        (Naming::default(), "Alice", true),
        (Naming::default(), "", false),
    ] {
        assert_eq!(token(&naming, subject).is_some(), counts, "{subject}");
    }
}

#[test]
fn another_claim_can_name_somebody() {
    let naming = Naming {
        claim: "login".into(),
        realm: None,
    };
    let claims = json!({ "sub": "0815", "login": "alice" });
    assert_eq!(naming.of_token(&claims).unwrap(), "alice");
    for claims in [json!({ "sub": "0815" }), json!({ "login": 7 })] {
        assert_eq!(naming.of_token(&claims), Err(Refused::Claim));
    }
}

fn provider(issuer: &str, naming: Naming) -> Provider {
    Provider {
        issuer: issuer.into(),
        audience: "kiseki".into(),
        groups_claim: "groups".into(),
        group_prefix: String::new(),
        conditions: Vec::new(),
        naming,
        keys: vec![SigningKey {
            id: "k1".into(),
            public: Signer::ec().public(),
        }],
    }
}

/// A tenant's providers and services, and what is done to them.
#[derive(Default)]
struct Has {
    providers: Providers,
    services: Services,
}

impl Has {
    fn one() -> Self {
        let mut has = Self::default();
        has.enter(provider(ISSUER, naming(realm(false, false))), false)
            .unwrap();
        has
    }

    fn does(&mut self, change: Change) -> Result<(), BadProvider> {
        let (mut providers, mut services) = (self.providers.clone(), self.services.clone());
        providers.make(&mut services, change, NOW)?;
        *self = Self {
            providers,
            services,
        };
        Ok(())
    }

    fn enter(&mut self, provider: Provider, means_others: bool) -> Result<(), BadProvider> {
        self.does(Change::Enter {
            provider,
            bring_back: false,
            means_others,
        })
    }

    fn add(&mut self, keys: Vec<NewKey>) -> Result<(), BadProvider> {
        self.does(Change::AddServiceKeys {
            issuer: ISSUER.into(),
            keys,
        })
    }

    fn take(&mut self, service: &str, version: Option<u32>) -> Result<(), BadProvider> {
        self.does(Change::TakeAwayServiceKeys {
            issuer: ISSUER.into(),
            service: service.into(),
            version,
        })
    }

    /// Version, first byte and number of each key of `service`.
    fn keys(&self, service: &str) -> Vec<(u32, u8, u64)> {
        let of = self.services.values().filter(|of| of.name == service);
        let keys = of.flat_map(|of| &of.keys);
        keys.map(|k| (k.version, k.secret.0[0], k.number)).collect()
    }
}

const A: &str = "nfs/a.example.org";

fn key(service: &str, version: u32, secret: u8) -> NewKey {
    NewKey {
        service: service.into(),
        realm: REALM.into(),
        version,
        kind: 20,
        secret: Secret(vec![secret; 32].into()),
    }
}

/// The names in stored lists stay, and would mean somebody else.
#[test]
fn whom_names_mean_changes_only_if_the_admin_says_so() {
    let mut has = Has::one();
    let epoch = |has: &Has| has.providers.of(ISSUER).unwrap().epoch;
    let same = has.providers.of(ISSUER).unwrap().provider.clone();
    has.enter(same, false).unwrap();
    let before = epoch(&has);
    let mut other_claim = naming(realm(false, false));
    other_claim.claim = "login".into();
    let mut other_name = naming(realm(false, false));
    other_name.realm.as_mut().unwrap().name = "B.ORG".into();
    for (n, other) in [
        other_claim,
        naming(realm(true, false)),
        naming(realm(false, true)),
        other_name,
        Naming::default(),
        naming(realm(false, false)),
    ]
    .into_iter()
    .enumerate()
    {
        let mut to = has.providers.of(ISSUER).unwrap().provider.clone();
        to.naming = other;
        let refused = has.enter(to.clone(), false);
        assert_eq!(refused, Err(BadProvider::MeansOthers), "{n}");
        has.enter(to, true).unwrap();
        assert!(epoch(&has) > before, "what was vouched for before ends");
    }
}

#[test]
fn a_provider_does_not_name_whom_it_would_write_otherwise() {
    let mut has = Has::default();
    let lower = naming(realm(false, true));
    has.enter(provider(ISSUER, lower), false).unwrap();
    let nobody = |issuer: &str, subject: &str| {
        let (issuer, subject) = (issuer.into(), subject.into());
        has.providers
            .names_nobody(&Who::Identity { issuer, subject })
    };
    assert!(nobody(ISSUER, "Alice"));
    assert!(!nobody(ISSUER, "alice"));
    // Of a provider that is not here nothing is known.
    assert!(!nobody("https://b.org", "Alice"));
    let (issuer, name) = (ISSUER.into(), "Team".into());
    assert!(!has.providers.names_nobody(&Who::Group { issuer, name }));
}

/// To take a provider out and enter it anew changes whom the lists mean as well.
#[test]
fn a_provider_that_returns_does_not_mean_others_unasked() {
    let mut has = Has::one();
    let remove = |has: &mut Has, issuer: &str| {
        let issuer = issuer.into();
        has.does(Change::Remove { issuer }).unwrap();
    };
    let with = |naming| provider(ISSUER, naming);
    let mut other_claim = naming(realm(false, false));
    other_claim.claim = "login".into();
    let mut other_name = naming(realm(false, false));
    other_name.realm.as_mut().unwrap().name = "B.ORG".into();
    for other in [
        other_claim,
        naming(realm(true, false)),
        naming(realm(false, true)),
        other_name,
        Naming::default(),
    ] {
        remove(&mut has, ISSUER);
        let refused = has.enter(with(other.clone()), false);
        assert_eq!(refused, Err(BadProvider::MeansOthers), "{other:?}");
        has.enter(with(other), true).unwrap();
        // It is the last one that counts.
        remove(&mut has, ISSUER);
        let refused = has.enter(with(naming(realm(false, false))), false);
        assert_eq!(refused, Err(BadProvider::MeansOthers));
        has.enter(with(naming(realm(false, false))), true).unwrap();
    }
    remove(&mut has, ISSUER);
    has.enter(with(naming(realm(false, false))), false).unwrap();
    // Also another claim whose name is as long.
    remove(&mut has, ISSUER);
    let mut as_long = naming(realm(false, false));
    as_long.claim = "upn".into();
    assert_eq!(as_long.claim.len(), SUBJECT.len());
    let refused = has.enter(with(as_long), false);
    assert_eq!(refused, Err(BadProvider::MeansOthers));
    has.enter(with(naming(realm(false, false))), false).unwrap();
    // Nobody can tell any more of so many. One that was never here has to say it then, too.
    for n in 0..40 {
        let issuer = format!("https://{n}.org");
        let entered = provider(&issuer, Naming::default());
        let asked = has.enter(entered.clone(), false);
        assert_eq!(asked.is_err(), n >= 32, "{n}");
        has.enter(entered, true).unwrap();
        remove(&mut has, &issuer);
    }
}

/// Whoever has a key of one realm's service makes tickets for everybody of that realm.
#[test]
fn services_of_two_realms_are_two() {
    let mut has = Has::one();
    let mut theirs = naming(realm(false, false));
    theirs.realm.as_mut().unwrap().name = "B.ORG".into();
    let issuer = "https://b.org";
    has.enter(provider(issuer, theirs), false).unwrap();
    let of_b = NewKey {
        realm: "B.ORG".into(),
        ..key(A, 1, 2)
    };
    has.add(vec![key(A, 1, 1)]).unwrap();
    has.does(Change::AddServiceKeys {
        issuer: issuer.into(),
        keys: vec![of_b],
    })
    .unwrap();
    let there = |has: &Has| -> Vec<_> {
        let of = has.services.values();
        let of = of.map(|of| (of.realm.clone(), of.keys[0].secret.0[0], of.keys.len()));
        let mut of: Vec<_> = of.collect();
        of.sort();
        of
    };
    let (b, ours) = (("B.ORG".into(), 2, 1), (REALM.into(), 1, 1));
    assert_eq!(there(&has), [b.clone(), ours]);
    has.take(A, None).unwrap();
    assert_eq!(there(&has), [b]);
    assert_eq!(has.take(A, None), Err(BadProvider::NoServiceKey));
}

#[test]
fn a_realm_is_of_one_provider() {
    let mut has = Has::one();
    let second = || provider("https://b.org", naming(realm(true, false)));
    assert_eq!(has.enter(second(), true), Err(BadProvider::RealmTaken));
    assert!(has.providers.of_realm("B.ORG").is_none());
    let of = has.providers.of_realm(REALM).unwrap();
    assert_eq!(of.provider.issuer, ISSUER);
    let issuer = ISSUER.into();
    has.does(Change::Remove { issuer }).unwrap();
    has.enter(second(), false).unwrap();
}

#[test]
fn what_cannot_be_a_realm_is_refused() {
    let mut with_conditions = provider(ISSUER, naming(realm(false, false)));
    with_conditions.conditions = vec![("hd".into(), "example.org".into())];
    let refused = Has::default().enter(with_conditions, false);
    assert_eq!(refused, Err(BadProvider::RealmWithConditions));
    for name in ["", "A/B", "A@B", "A\\B", "A B", "É.ORG", &"A".repeat(256)] {
        let mut bad = realm(false, false);
        bad.name = name.into();
        let refused = Has::default().enter(provider(ISSUER, naming(bad)), false);
        assert_eq!(refused, Err(BadProvider::Realm), "{name}");
    }
    let mut no_claim = Naming::default();
    no_claim.claim.clear();
    let refused = Has::default().enter(provider(ISSUER, no_claim), false);
    assert_eq!(refused, Err(BadProvider::Claims));
}

/// A new keytab comes while tickets of the old one are still shown.
#[test]
fn keys_of_a_service_come_beside_the_others_and_go_for_good() {
    let mut has = Has::one();
    let b = "nfs/b.example.org";
    has.add(vec![key(A, 1, 1), key(b, 1, 2)]).unwrap();
    let first = has.keys(A);
    // One that is there stays as it is. One that a KDC made anew under the old number comes too.
    has.add(vec![key(A, 1, 1), key(A, 2, 3), key(A, 1, 4)])
        .unwrap();
    let now = has.keys(A);
    assert_eq!(now[0], first[0]);
    let seen: Vec<_> = now
        .iter()
        .map(|(version, secret, _)| (*version, *secret))
        .collect();
    assert_eq!(seen, [(1, 1), (2, 3), (1, 4)]);
    let mut numbers: Vec<_> = now.iter().chain(&has.keys(b)).map(|k| k.2).collect();
    numbers.sort_unstable();
    numbers.dedup();
    assert_eq!(numbers.len(), 4, "each has its own");

    has.take(A, Some(1)).unwrap();
    assert_eq!(has.keys(A).len(), 1);
    assert_eq!(has.take(A, Some(1)), Err(BadProvider::NoServiceKey));
    has.add(vec![key(A, 1, 1)]).unwrap();
    let back = has.keys(A)[1];
    assert!(numbers.iter().all(|n| *n < back.2), "it is another one now");
    has.take(A, None).unwrap();
    assert_eq!(has.keys(A), []);
    assert_eq!(has.keys(b).len(), 1);
    assert_eq!(has.services.len(), 1);
    assert_eq!(has.take(A, None), Err(BadProvider::NoServiceKey));
}

#[test]
fn keys_go_with_the_realm() {
    let without = |has: &mut Has| {
        let mut to = has.providers.of(ISSUER).unwrap().provider.clone();
        to.naming.realm = None;
        has.enter(to, true)
    };
    let remove = |has: &mut Has| {
        let issuer = ISSUER.into();
        has.does(Change::Remove { issuer })
    };
    for change in [without, remove] {
        let mut has = Has::one();
        has.add(vec![key(A, 1, 1)]).unwrap();
        change(&mut has).unwrap();
        assert!(has.services.is_empty());
        let refused = has.add(vec![key(A, 1, 1)]).unwrap_err();
        assert!(matches!(
            refused,
            BadProvider::NoRealm | BadProvider::Unknown
        ));
    }
}

#[test]
fn a_keytab_that_does_not_fit_changes_nothing() {
    let mut has = Has::one();
    let mut elsewhere = key(A, 1, 1);
    elsewhere.realm = "B.ORG".into();
    let many = |n: usize| -> Vec<_> {
        let name = |n| key(&format!("nfs/{n}"), 1, 1);
        (0..n).map(name).collect()
    };
    let versions = |n| -> Vec<_> { (0..n).map(|version| key(A, version, 1)).collect() };
    for (keys, why) in [
        (vec![], BadProvider::NoServiceKey),
        (vec![key(A, 1, 1), elsewhere], BadProvider::NotOfTheRealm),
        (vec![key("host/a", 1, 1)], BadProvider::NotNfs),
        (vec![key("nfs", 1, 1)], BadProvider::NotNfs),
        (vec![key("nfs/", 1, 1)], BadProvider::NotNfs),
        (vec![key("nfs/a/b", 1, 1)], BadProvider::NotNfs),
        (many(MAX_SERVICES + 1), BadProvider::TooManyServiceKeys),
        (versions(9), BadProvider::TooManyServiceKeys),
    ] {
        assert_eq!(has.add(keys), Err(why));
        assert!(has.services.is_empty());
    }
    has.add(versions(8)).unwrap();
    has.add(versions(8)).unwrap();
    has.take(A, None).unwrap();
    has.add(many(MAX_SERVICES)).unwrap();
}

#[test]
fn no_log_gets_a_key_or_whose_it_is() {
    let mut has = Has::one();
    has.add(vec![key(A, 1, 171)]).unwrap();
    let naming = has.providers.of(ISSUER).unwrap().provider.naming.clone();
    let shown = format!("{:?} {:?} {naming:?}", has.services, key(A, 1, 171));
    // Not "171" alone: the id of the tenant is shown too, and can have that in it.
    for secret in ["171, 171", "example", "EXAMPLE"] {
        assert!(!shown.contains(secret), "{shown}");
    }
}
