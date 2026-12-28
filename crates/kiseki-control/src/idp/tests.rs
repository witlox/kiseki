use super::*;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeyPair as RsaKeyPair, KeySize};
use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::json;

pub(super) const NOW: u64 = 1_800_000_000;
pub(super) const ISSUER: &str = "https://login.example.org/tenant";

/// Something that signs tokens, as a provider or somebody who plays one.
pub(crate) enum Signer {
    Ec(EcdsaKeyPair),
    Rsa(RsaKeyPair),
}

impl Signer {
    pub(crate) fn ec() -> Self {
        Self::Ec(EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap())
    }

    pub(super) fn public(&self) -> PublicKey {
        match self {
            Self::Ec(pair) => PublicKey::P256 {
                point: pair.public_key().as_ref().to_vec(),
            },
            Self::Rsa(pair) => PublicKey::Rsa {
                modulus: pair
                    .public_key()
                    .modulus()
                    .big_endian_without_leading_zero()
                    .to_vec(),
                exponent: pair
                    .public_key()
                    .exponent()
                    .big_endian_without_leading_zero()
                    .to_vec(),
            },
        }
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        let rng = SystemRandom::new();
        match self {
            Self::Ec(pair) => pair.sign(&rng, message).unwrap().as_ref().to_vec(),
            Self::Rsa(pair) => {
                let mut made = vec![0; pair.public_modulus_len()];
                let how = &signature::RSA_PKCS1_SHA256;
                pair.sign(how, &rng, message, &mut made).unwrap();
                made
            }
        }
    }

    /// Alice's, which does not say when it was issued.
    pub(super) fn undated(&self, key: &str) -> String {
        let header = json!({"alg": self.public().algorithm(), "kid": key});
        self.token(&header, &alice(&json!({"iat": null})))
    }

    fn token(&self, header: &Value, claims: &Value) -> String {
        let part = |json: &Value| URL_SAFE_NO_PAD.encode(json.to_string());
        let message = format!("{}.{}", part(header), part(claims));
        let signature = URL_SAFE_NO_PAD.encode(self.sign(message.as_bytes()));
        format!("{message}.{signature}")
    }
}

/// The key set of a provider that signs with these.
pub(crate) fn published(keys: &[(&str, &Signer)]) -> String {
    let keys = keys.iter().map(|(id, signer)| {
        let PublicKey::P256 { point } = signer.public() else {
            unreachable!("an EC signer")
        };
        let [x, y] = [&point[1..33], &point[33..]].map(|part| URL_SAFE_NO_PAD.encode(part));
        json!({"kty": "EC", "crv": "P-256", "kid": id, "x": x, "y": y})
    });
    json!({ "keys": keys.collect::<Vec<_>>() }).to_string()
}

/// Alice's token, issued at `issued`.
pub(super) fn token(signer: &Signer, key: &str, issued: u64) -> String {
    let header = json!({"alg": signer.public().algorithm(), "kid": key});
    signer.token(&header, &alice(&json!({ "iat": issued })))
}

/// A provider with one key, and what signs with it.
struct There {
    signer: Signer,
    provider: Provider,
}

fn there(signer: Signer) -> There {
    let keys = vec![SigningKey {
        id: "k1".into(),
        public: signer.public(),
    }];
    let provider = Provider {
        issuer: ISSUER.into(),
        audience: "kiseki".into(),
        groups_claim: "groups".into(),
        group_prefix: String::new(),
        conditions: Vec::new(),
        naming: Naming::default(),
        keys,
    };
    assert_eq!(provider.check(), Ok(()));
    assert_eq!(check_keys(&provider.keys), Ok(()));
    There { signer, provider }
}

impl There {
    fn header(&self) -> Value {
        json!({"alg": self.signer.public().algorithm(), "kid": "k1", "typ": "JWT"})
    }

    fn asked(&self, header: &Value, claims: &Value) -> Result<Vouched, Refused> {
        let token = self.signer.token(header, claims);
        vouched(&token, std::slice::from_ref(&self.provider), NOW)
    }

    /// Alice's claims with `change` made to them; `null` takes one away.
    fn with(&self, change: &Value) -> Result<Vouched, Refused> {
        self.asked(&self.header(), &alice(change))
    }
}

fn alice(change: &Value) -> Value {
    let mut claims = json!({
        "iss": ISSUER, "aud": "kiseki", "sub": "alice",
        "iat": NOW - 60, "exp": NOW + 600, "groups": ["staff", "physics"],
    });
    for (claim, value) in change.as_object().unwrap() {
        claims[claim] = value.clone();
        if value.is_null() {
            claims.as_object_mut().unwrap().remove(claim);
        }
    }
    claims
}

fn groups(answer: Result<Vouched, Refused>) -> Result<Vec<String>, Refused> {
    answer.map(|vouched| vouched.identity.groups.said().unwrap().to_vec())
}

#[test]
fn a_token_that_holds_says_who_shows_it() {
    let rsa = Signer::Rsa(RsaKeyPair::generate(KeySize::Rsa2048).unwrap());
    for there in [there(Signer::ec()), there(rsa)] {
        let says = Vouched {
            identity: Identity {
                issuer: ISSUER.into(),
                subject: "alice".into(),
                groups: vec!["physics".into(), "staff".into()].into(),
            },
            expires: NOW + 600,
            issued: Some(NOW - 60),
            key: "k1".into(),
        };
        assert_eq!(there.with(&json!({})), Ok(says));
    }
}

#[test]
fn only_the_providers_key_signs() {
    let there = there(Signer::ec());
    let providers = std::slice::from_ref(&there.provider);
    let forged = Signer::ec().token(&there.header(), &alice(&json!({})));
    assert_eq!(vouched(&forged, providers, NOW), Err(Refused::Signature));

    // What was signed was changed afterwards.
    let token = there.signer.token(&there.header(), &alice(&json!({})));
    let parts: Vec<_> = token.split('.').collect();
    let root = URL_SAFE_NO_PAD.encode(alice(&json!({"sub": "root"})).to_string());
    let changed = format!("{}.{root}.{}", parts[0], parts[2]);
    assert_eq!(vouched(&changed, providers, NOW), Err(Refused::Signature));
    let unsigned = format!("{}.{}.", parts[0], parts[1]);
    assert_eq!(vouched(&unsigned, providers, NOW), Err(Refused::Signature));
}

#[test]
fn a_header_does_not_choose_how_it_is_checked() {
    let there = there(Signer::ec());
    let with = |header: Value| there.asked(&header, &alice(&json!({})));
    for algorithm in ["none", "HS256", "PS256", "es256", ""] {
        let header = json!({"alg": algorithm, "kid": "k1"});
        assert_eq!(with(header), Err(Refused::NotAToken), "{algorithm}");
    }
    let as_rsa = json!({"alg": "RS256", "kid": "k1"});
    assert_eq!(with(as_rsa), Err(Refused::Signature));
    let critical = json!({"alg": "ES256", "kid": "k1", "crit": ["b64"], "b64": false});
    assert_eq!(with(critical), Err(Refused::NotAToken));
    assert_eq!(with(json!({"alg": "ES256"})), Err(Refused::NotAToken));
    let another = json!({"alg": "ES256", "kid": "k2"});
    assert_eq!(with(another), Err(Refused::UnknownKey));
}

/// The provider signs more with its keys than what somebody may show here.
#[test]
fn a_token_is_one_for_access() {
    let there = there(Signer::ec());
    let of = |kind: Value| {
        let header = json!({"alg": "ES256", "kid": "k1", "typ": kind});
        there.asked(&header, &alice(&json!({}))).map(|_| ())
    };
    for kind in ["JWT", "jwt", "at+jwt", "application/at+JWT"] {
        assert_eq!(of(json!(kind)), Ok(()), "{kind}");
    }
    for kind in [json!("logout+jwt"), json!("dpop+jwt"), json!(""), json!(7)] {
        assert_eq!(of(kind.clone()), Err(Refused::NotAToken), "{kind}");
    }
    let untyped = json!({"alg": "ES256", "kid": "k1"});
    assert!(there.asked(&untyped, &alice(&json!({}))).is_ok());
    let logout = json!({"events": {"http://schemas.openid.net/event/backchannel-logout": {}}});
    assert_eq!(there.with(&logout), Err(Refused::NotAToken));
    // Whoever stole one that is bound to a certificate must not be able to use it here.
    let bound = json!({"cnf": {"x5t#S256": "abc"}});
    assert_eq!(there.with(&bound), Err(Refused::Claim));
}

#[test]
fn a_provider_speaks_for_itself_only() {
    let there = there(Signer::ec());
    let other = "https://login.example.org/other";
    assert_eq!(
        there.with(&json!({"iss": other})),
        Err(Refused::UnknownIssuer)
    );
    let slash = format!("{ISSUER}/");
    assert_eq!(
        there.with(&json!({"iss": slash})),
        Err(Refused::UnknownIssuer)
    );
    assert_eq!(there.with(&json!({"iss": null})), Err(Refused::Claim));

    // With two providers, the key of one does not sign for the other.
    let second = Provider {
        issuer: other.into(),
        keys: vec![SigningKey {
            id: "k1".into(),
            public: Signer::ec().public(),
        }],
        ..there.provider.clone()
    };
    let token = there
        .signer
        .token(&there.header(), &alice(&json!({"iss": other})));
    let both = [there.provider.clone(), second];
    assert_eq!(vouched(&token, &both, NOW), Err(Refused::Signature));
    assert_eq!(vouched(&token, &[], NOW), Err(Refused::UnknownIssuer));
}

#[test]
fn a_token_for_somebody_else_does_not_count() {
    let there = there(Signer::ec());
    let to = |audience: Value| there.with(&json!({ "aud": audience })).map(|_| ());
    assert_eq!(to(json!(["wiki", "kiseki"])), Ok(()));
    for not_us in [
        json!("wiki"),
        json!(["wiki"]),
        json!([]),
        json!(null),
        json!(["kiseki2"]),
    ] {
        assert_eq!(to(not_us.clone()), Err(Refused::Audience), "{not_us}");
    }
}

#[test]
fn a_token_counts_in_its_time() {
    let there = there(Signer::ec());
    let with = |change: Value| there.with(&change).map(|_| ());
    assert_eq!(with(json!({"exp": NOW + 1})), Ok(()));
    assert_eq!(with(json!({"exp": NOW})), Err(Refused::Expired));
    assert_eq!(with(json!({"exp": NOW - 1})), Err(Refused::Expired));
    assert_eq!(with(json!({"exp": null})), Err(Refused::Claim));
    assert_eq!(with(json!({"exp": "2099"})), Err(Refused::Claim));
    // Clocks may differ by 5 s.
    for claim in ["nbf", "iat"] {
        assert_eq!(with(json!({ claim: NOW + 5 })), Ok(()), "{claim}");
        assert_eq!(
            with(json!({ claim: NOW + 6 })),
            Err(Refused::NotYet),
            "{claim}"
        );
        assert_eq!(with(json!({ claim: -1 })), Err(Refused::Claim), "{claim}");
        assert_eq!(
            with(json!({ claim: 1.9e16 })),
            Err(Refused::Claim),
            "{claim}"
        );
    }
    let whole = there.with(&json!({"iat": 1_799_999_990.75})).unwrap();
    assert_eq!(whole.issued, Some(1_799_999_990));
    assert_eq!(there.with(&json!({"iat": null})).unwrap().issued, None);
}

#[test]
fn conditions_have_to_be_met() {
    let mut there = there(Signer::ec());
    there.provider.conditions = vec![
        ("hd".into(), "example.org".into()),
        ("email_verified".into(), "true".into()),
    ];
    let with = |change: Value| there.with(&change).map(|_| ());
    let both = json!({"hd": "example.org", "email_verified": true});
    assert_eq!(with(both), Ok(()));
    for lacking in [
        json!({}),
        json!({"hd": "example.org"}),
        json!({"hd": "example.org", "email_verified": false}),
        json!({"hd": "example.com", "email_verified": true}),
        json!({"hd": ["example.org"], "email_verified": true}),
    ] {
        assert_eq!(with(lacking.clone()), Err(Refused::Claim), "{lacking}");
    }
}

#[test]
fn a_subject_is_a_name() {
    let there = there(Signer::ec());
    for subject in [
        json!(null),
        json!(""),
        json!(7),
        json!("a\nb"),
        json!("a".repeat(256)),
    ] {
        let answer = there.with(&json!({ "sub": subject }));
        assert_eq!(answer, Err(Refused::Claim), "{subject}");
    }
}

#[test]
fn groups_are_known_or_the_token_is_refused() {
    let mut there = there(Signer::ec());
    let with = |there: &There, change: Value| groups(there.with(&change));
    assert_eq!(with(&there, json!({"groups": null})), Ok(vec![]));
    assert_eq!(
        with(&there, json!({"groups": "one"})),
        Ok(vec!["one".into()])
    );
    let twice = json!({"groups": ["b", "a", "b"]});
    assert_eq!(with(&there, twice), Ok(vec!["a".into(), "b".into()]));
    // A denial for a group must not be passed by because nobody could read the groups.
    for unread in [
        json!({"groups": 7}),
        json!({"groups": ["a", 7]}),
        json!({"groups": [""]}),
        json!({"groups": {"a": true}}),
        json!({"groups": null, "_claim_names": {"groups": "src1"}}),
        json!({"groups": null, "hasgroups": true}),
    ] {
        assert_eq!(
            with(&there, unread.clone()),
            Err(Refused::Claim),
            "{unread}"
        );
    }
    let of_others = json!({"groups": ["a"], "_claim_names": {"photo": "src1"}, "hasgroups": false});
    assert_eq!(with(&there, of_others), Ok(vec!["a".into()]));

    there.provider.group_prefix = "kiseki-".into();
    there.provider.groups_claim = "roles".into();
    let some = json!({"roles": ["kiseki-a", "wiki", "b-kiseki-"]});
    assert_eq!(with(&there, some), Ok(vec!["kiseki-a".into()]));
}

#[test]
fn what_is_no_token_is_refused() {
    let there = there(Signer::ec());
    let providers = std::slice::from_ref(&there.provider);
    let good = there.signer.token(&there.header(), &alice(&json!({})));
    let long = there.with(&json!({"more": "x".repeat(MAX_TOKEN_BYTES)}));
    assert_eq!(long, Err(Refused::NotAToken));
    let list = there.signer.token(&json!([]), &json!([]));
    let four = format!("{good}.{good}");
    for bad in [
        "",
        ".",
        "..",
        "a.b",
        "a.b.c",
        "é.é.é",
        &list,
        &four,
        &format!("{good}="),
    ] {
        assert_eq!(
            vouched(bad, providers, NOW),
            Err(Refused::NotAToken),
            "{bad}"
        );
    }
}

#[test]
fn a_provider_is_checked_when_it_is_entered() {
    let good = there(Signer::ec()).provider;
    let with = |change: &dyn Fn(&mut Provider)| {
        let mut provider = good.clone();
        change(&mut provider);
        provider.check()
    };
    for issuer in [
        "http://a.org",
        "https://",
        "https://a.org#b",
        "certificate",
        "",
    ] {
        let answer = with(&|p| p.issuer = issuer.into());
        assert_eq!(answer, Err(BadProvider::Issuer), "{issuer}");
    }
    assert_eq!(with(&|p| p.audience.clear()), Err(BadProvider::Audience));
    assert_eq!(with(&|p| p.groups_claim.clear()), Err(BadProvider::Claims));
    let many = vec![("a".to_owned(), "b".to_owned()); MAX_CONDITIONS + 1];
    assert_eq!(
        with(&|p| p.conditions.clone_from(&many)),
        Err(BadProvider::Claims)
    );
    let empty = vec![("a".to_owned(), String::new())];
    assert_eq!(
        with(&|p| p.conditions.clone_from(&empty)),
        Err(BadProvider::Claims)
    );
    let prefix = with(&|p| p.group_prefix = "a\nb".into());
    assert_eq!(prefix, Err(BadProvider::Claims));
    assert_eq!(check_keys(&[]), Err(BadProvider::NoKey));
    let twice = [&good.keys[..], &good.keys[..]].concat();
    assert_eq!(check_keys(&twice), Err(BadProvider::Keys));
}

#[test]
fn the_signing_keys_of_a_published_set() {
    let There { signer, provider } = there(Signer::ec());
    let point = signer.public();
    let PublicKey::P256 { point } = &point else {
        unreachable!("an EC signer")
    };
    let (x, y) = (&point[1..33], &point[33..]);
    let (x, y) = (URL_SAFE_NO_PAD.encode(x), URL_SAFE_NO_PAD.encode(y));
    let ec = json!({"kty": "EC", "crv": "P-256", "kid": "k1", "use": "sig", "x": x, "y": y});
    let n = URL_SAFE_NO_PAD.encode([&[0][..], &[0xc5; 256]].concat());
    let rsa = json!({"kty": "RSA", "kid": "k2", "alg": "RS256", "n": n, "e": "AQAB"});
    let with = |key: &Value, field: &str, value: Value| {
        let mut key = key.clone();
        key[field] = value;
        key
    };
    let read = |keys: Value| signing_keys(&json!({ "keys": keys }).to_string());

    let others = json!([
        ec,
        rsa,
        with(&rsa, "use", json!("enc")),
        with(&rsa, "alg", json!("PS256")),
        with(&rsa, "kid", json!(null)),
        with(&rsa, "n", json!("AQAB")),
        with(&ec, "crv", json!("P-384")),
        json!({"kty": "oct", "kid": "k3", "k": "c2VjcmV0"}),
    ]);
    let keys = read(others).unwrap();
    assert_eq!(keys[0], provider.keys[0]);
    let modulus = vec![0xc5; 256];
    let exponent = vec![1, 0, 1];
    assert_eq!(keys[1].public, PublicKey::Rsa { modulus, exponent });
    assert_eq!(keys.len(), 2);

    // None of these ever checks a signature. They must not take the place of a good one.
    let b64 = |bytes: &[u8]| json!(URL_SAFE_NO_PAD.encode(bytes));
    let (long, short) = ([&point[1..33], &[7]].concat(), &point[34..]);
    let off_by_one = with(&with(&ec, "x", b64(&long)), "y", b64(short));
    for useless in [
        off_by_one,
        with(&ec, "y", b64(&[5; 32])),
        with(&rsa, "e", b64(&[1])),
        with(&rsa, "e", b64(&[1, 0, 0])),
        with(&rsa, "n", b64(&[0xc4; 256])),
        with(&rsa, "n", b64(&[&[0x45][..], &[0xc5; 255]].concat())),
    ] {
        let answer = read(json!([useless]));
        assert_eq!(answer, Err(BadProvider::NoKey), "{useless}");
    }

    assert_eq!(read(json!([])), Err(BadProvider::NoKey));
    assert_eq!(read(json!([ec, ec])), Err(BadProvider::Keys));
    for page in ["", "<html>", "{}", r#"{"keys":{}}"#] {
        assert_eq!(signing_keys(page), Err(BadProvider::NotAKeySet), "{page}");
    }
}
