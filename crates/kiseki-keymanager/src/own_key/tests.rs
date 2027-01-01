use super::*;

const HOUR: u64 = PROPOSED_FOR_MS;
const SECRET: [u8; 32] = [5; 32];

fn config(key: &str) -> Config {
    let text = str::to_owned;
    Config {
        address: text("https://vault.example.org:8200"),
        namespace: String::new(),
        login: text("cert"),
        role: text("kiseki"),
        mount: text("transit"),
        key: text(key),
        authority: String::new(),
    }
}

/// The share `of`, as the key `key` wraps it.
fn share(of: u8, key: &str) -> Share {
    Share {
        wrapped: [key.as_bytes(), &[of]].concat(),
        check: [of; 32],
    }
}

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// A tenant as the group has it.
#[derive(Default)]
struct There {
    own: Option<OwnKey>,
    has_keys: bool,
}

impl There {
    fn marked() -> Self {
        let mut there = Self::default();
        there.take(&Step::Mark { at_ms: 0 }).unwrap();
        there
    }

    fn take(&mut self, step: &Step) -> Result<(), String> {
        self.own = Some(after(self.own.as_ref(), step, self.has_keys)?);
        Ok(())
    }

    fn propose(&mut self, n: u128, key: &str, at_ms: u64) -> Result<(), String> {
        self.take(&Step::Propose {
            id: id(n),
            config: config(key),
            secret_hash: digest_of(&SECRET),
            at_ms,
        })
    }

    fn fill(&mut self, n: u128, share: Share, at_ms: u64) -> Result<(), String> {
        self.take(&Step::Fill {
            id: id(n),
            secret: SECRET,
            share,
            by: "node-1".into(),
            at_ms,
        })
    }

    fn adopt(&mut self, n: u128, key: &str, at_ms: u64) -> Result<(), String> {
        self.take(&Step::Adopt {
            id: id(n),
            digest: config(key).digest(),
            at_ms,
        })
    }

    /// All three steps.
    fn change(&mut self, n: u128, key: &str, of: u8, at_ms: u64) -> Result<(), String> {
        self.propose(n, key, at_ms)?;
        self.fill(n, share(of, key), at_ms)?;
        self.adopt(n, key, at_ms)
    }

    fn in_force(&self) -> Option<u128> {
        let now = self.own.as_ref().and_then(OwnKey::in_force);
        now.map(|now| now.id.as_u128())
    }

    fn kept(&self) -> Vec<u128> {
        let own = self.own.as_ref().unwrap();
        own.adopted.iter().map(|a| a.id.as_u128()).collect()
    }
}

#[test]
fn a_configuration_is_in_force_when_it_was_asked_for_filled_and_adopted() {
    let mut there = There::marked();
    assert!(there.adopt(1, "a", 0).is_err(), "nobody asked for it");
    there.propose(1, "a", 0).unwrap();
    assert!(there.adopt(1, "a", 0).is_err(), "no node filled it");
    there.fill(1, share(1, "a"), 0).unwrap();
    assert_eq!(there.in_force(), None);
    assert!(there.adopt(1, "b", 0).is_err(), "it is another one");
    assert!(there.adopt(2, "a", 0).is_err(), "it has another id");
    there.adopt(1, "a", 7).unwrap();
    let now = there.own.as_ref().unwrap().in_force().unwrap().clone();
    let wanted = Adopted {
        id: id(1),
        config: config("a"),
        share: share(1, "a"),
        since_ms: 7,
    };
    assert_eq!(now, wanted);
    // The answer was lost.
    there.adopt(1, "a", 9).unwrap();
    assert!(there.adopt(1, "b", 9).is_err());
    assert_eq!(there.own.unwrap().adopted, [wanted]);
}

/// Nothing of it is possible for a tenant that did not say so first, and none that has keys can.
#[test]
fn the_mark_comes_before_the_keys() {
    let mut there = There::default();
    assert!(there.propose(1, "a", 0).is_err());
    there.take(&Step::Unmark).unwrap();
    there.has_keys = true;
    assert!(there.take(&Step::Mark { at_ms: 0 }).is_err());
    assert!(!there.own.as_ref().unwrap().is_marked);

    let mut there = There::marked();
    there.propose(1, "a", 0).unwrap();
    there.take(&Step::Mark { at_ms: 0 }).unwrap();
    assert!(there.own.as_ref().unwrap().proposal.is_some(), "said twice");
    there.take(&Step::Unmark).unwrap();
    let own = there.own.as_ref().unwrap();
    assert!(!own.is_marked && own.proposal.is_none());
    assert!(there.propose(2, "a", 0).is_err());

    // The storage nodes know the share from when one of them has wrapped it.
    let mut there = There::marked();
    there.propose(1, "a", 0).unwrap();
    there.fill(1, share(1, "a"), 0).unwrap();
    assert!(there.take(&Step::Unmark).is_err());

    let mut there = There::marked();
    there.change(1, "a", 1, 0).unwrap();
    there.has_keys = true;
    there.take(&Step::Mark { at_ms: 0 }).unwrap();
    assert!(there.take(&Step::Unmark).is_err());
    assert_eq!(there.in_force(), Some(1));
}

/// Whoever runs another node does not decide what the share is.
#[test]
fn only_the_node_that_was_asked_fills_it_and_only_once() {
    let mut there = There::marked();
    there.propose(1, "a", 0).unwrap();
    let other = Step::Fill {
        id: id(1),
        secret: [6; 32],
        share: share(1, "a"),
        by: "node-2".into(),
        at_ms: 0,
    };
    assert!(there.take(&other).is_err());
    assert!(there.fill(2, share(1, "a"), 0).is_err(), "another proposal");
    let too_long = Share {
        wrapped: vec![0; LONGEST_SHARE + 1],
        check: [1; 32],
    };
    assert!(there.fill(1, too_long, 0).is_err());
    let fill = |share| Step::Fill {
        id: id(1),
        secret: [7; 32],
        share,
        by: "node-1".into(),
        at_ms: 0,
    };
    let gone = Share {
        wrapped: Vec::new(),
        check: [1; 32],
    };
    assert!(!fill(gone).is_whole() && fill(share(1, "a")).is_whole());
    there.fill(1, share(1, "a"), 0).unwrap();
    there.fill(1, share(1, "a"), 0).unwrap();
    assert!(there.fill(1, share(2, "a"), 0).is_err());
}

#[test]
fn a_proposal_ends_after_an_hour_and_with_the_next_one() {
    let mut there = There::marked();
    there.propose(1, "a", 10).unwrap();
    assert!(there.fill(1, share(1, "a"), 11 + HOUR).is_err());
    there.fill(1, share(1, "a"), 10 + HOUR).unwrap();
    assert!(there.adopt(1, "a", 11 + HOUR).is_err());
    there.propose(2, "b", 11).unwrap();
    assert!(there.adopt(1, "a", 12).is_err());
    assert!(there.adopt(2, "b", 12).is_err(), "filled was the other one");
}

/// What is stored is under keys from the share in force. Another one would open nothing of it.
#[test]
fn a_tenant_with_keys_keeps_its_share() {
    let mut there = There::marked();
    there.change(1, "a", 1, 0).unwrap();
    // No keys were made yet: a first configuration that was bad is no dead end.
    there.change(2, "b", 2, 0).unwrap();
    assert_eq!(there.kept(), [2], "nothing is under the other share");
    there.propose(3, "c", 0).unwrap();
    there.fill(3, share(3, "c"), 0).unwrap();
    there.has_keys = true;
    assert!(there.adopt(3, "c", 0).is_err(), "it got its keys meanwhile");
    there.propose(4, "d", 0).unwrap();
    assert!(there.fill(4, share(4, "d"), 0).is_err());
    there.fill(4, share(2, "d"), 0).unwrap();
    there.adopt(4, "d", 0).unwrap();
    assert_eq!(there.kept(), [2, 4]);
}

/// If two bad ones came after each other, the good one is still there.
#[test]
fn every_configuration_is_kept_until_its_admin_drops_it() {
    let mut there = There::marked();
    there.change(1, "a", 1, 0).unwrap();
    there.has_keys = true;
    for n in 2..=8 {
        there.change(n, "b", 1, 0).unwrap();
    }
    assert_eq!(there.kept(), [1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(there.change(9, "c", 1, 0).is_err(), "one has to go first");
    assert!(there.take(&Step::Drop { id: id(8) }).is_err(), "in force");
    assert!(there.take(&Step::Drop { id: id(70) }).is_err());
    there.take(&Step::Drop { id: id(3) }).unwrap();
    there.adopt(9, "c", 0).unwrap();
    assert_eq!(there.kept(), [1, 2, 4, 5, 6, 7, 8, 9]);
}

/// The log of the group only grows, and to take the mark back does not begin the count anew.
#[test]
fn a_tenant_is_marked_or_proposes_so_often_in_a_day() {
    let mut there = There::marked();
    for n in 1..24 {
        there.propose(n.into(), "a", n).unwrap();
    }
    assert!(there.propose(30, "a", DAY_MS - 1).is_err());
    let mark = |at_ms| Step::Mark { at_ms };
    there.take(&mark(DAY_MS - 1)).unwrap();
    there.take(&Step::Unmark).unwrap();
    assert!(there.take(&mark(DAY_MS - 1)).is_err());
    there.take(&mark(DAY_MS)).unwrap();
    assert!(there.propose(31, "a", DAY_MS).is_err());
    there.propose(31, "a", DAY_MS + 1).unwrap();
}

#[test]
fn what_goes_into_an_address_or_a_header_is_checked() {
    type Set = fn(&mut Config, String);
    let set: [(&str, Set); 7] = [
        ("address", |c, t| c.address = t),
        ("namespace", |c, t| c.namespace = t),
        ("login", |c, t| c.login = t),
        ("role", |c, t| c.role = t),
        ("mount", |c, t| c.mount = t),
        ("key", |c, t| c.key = t),
        ("authority", |c, t| c.authority = t),
    ];
    let long = "a".repeat(257);
    let bad: [(&str, &[&str]); 6] = [
        (
            "address",
            &[
                "",
                "http://a",
                "https://",
                "https://a/",
                "https://a/b",
                "https://u@a",
                "https://a:0",
                "https://a:65536",
                "https://a:",
                "https://a:+1",
                "https://a?b",
                "https://a b",
                "https://a\r\nb",
                "https://[::1]",
            ],
        ),
        (
            "namespace",
            &["/", "a/", "/a", "a//b", "..", "a/../b", "a b"],
        ),
        ("login", &["", "a/b", "..", "a\n"]),
        ("role", &["", "a\"b", "ä"]),
        ("mount", &["", "../sys", "a%2fb", "."]),
        ("key", &["", "a/b", "a?b", "a#b"]),
    ];
    let check = |what: &str, text: String| {
        let mut config = config("a");
        let (_, set) = set.iter().find(|(name, _)| *name == what).unwrap();
        set(&mut config, text);
        config.check()
    };
    for (what, texts) in bad {
        for text in texts.iter().copied().chain([long.as_str()]) {
            let why = check(what, text.to_owned()).expect_err(text);
            assert!(why.starts_with(what), "{what} {text:?}: {why}");
        }
    }
    check("authority", "a".repeat(64 * 1024)).unwrap();
    check("authority", "a".repeat(64 * 1024 + 1)).unwrap_err();
    for (what, text) in [
        ("address", "https://vault"),
        ("address", "https://10.0.0.1:8200"),
        ("namespace", ""),
        ("namespace", "a/b-c/d.e"),
        ("key", "tenant_7.main-key"),
    ] {
        check(what, text.to_owned()).expect(text);
    }
    let mut there = There::marked();
    assert!(there.propose(1, "a/b", 0).is_err());
}

/// Two that differ anywhere have another digest, also if the texts run together alike.
#[test]
fn a_digest_stands_for_every_part() {
    let one = config("a");
    let mut all = vec![one.digest()];
    for change in [
        (|c| c.address.push('1')) as fn(&mut Config),
        |c| c.namespace.push('n'),
        |c| c.login.push('n'),
        |c| c.role.push('n'),
        |c| c.mount.push('n'),
        |c| c.key.push('n'),
        |c| c.authority.push('n'),
        |c| {
            c.role.push('t');
            c.mount.remove(0);
        },
    ] {
        let mut other = one.clone();
        change(&mut other);
        assert!(!all.contains(&other.digest()), "{other:?}");
        all.push(other.digest());
    }
}
