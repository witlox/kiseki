//! ADR-059 D3, step 9: whoever has a ticket of the realm is whom its provider names.

use kiseki_common::rights::Groups;
use kiseki_control::idp::kerberos::{Naming, Realm};
use kiseki_gateway::nfs_gss::{Shown, Ticket, Tickets as _};
use kiseki_gateway::nfs_pass::NoPass;
use kiseki_keymanager::kerberos::testing::{keytab, principal, service_key, Request};
use kiseki_keymanager::kerberos::{Etype, ServiceKey};

use super::*;

const REALM: &str = "EXAMPLE.ORG";

fn realm() -> Realm {
    Realm {
        name: REALM.into(),
        in_subject: false,
        ignores_case: false,
    }
}

fn key(service: &str, version: u32) -> ServiceKey {
    service_key(&principal(service, REALM), version, Etype::Aes256Sha384)
}

/// What a client sends that does not ask for proof of the server, as `gssd` does.
fn asks(subject: &str) -> Request {
    let mut asks = Request::new(&principal(subject, REALM), Etype::Aes256Sha384, NOW);
    asks.mutual(false);
    asks
}

fn action(what: &ControlAuditAction) -> &'static str {
    match what {
        ControlAuditAction::UseTicket { .. } => "ticket",
        _ => "other",
    }
}

impl There {
    /// The tenant's provider has a realm, and `keys` are entered.
    async fn with_realm(realm: Realm, keys: &[ServiceKey]) -> Self {
        let there = Self::new().await;
        there.has_realm(Some(realm)).await;
        there.adds(keys).await;
        there
    }

    async fn has_realm(&self, realm: Option<Realm>) {
        let mut provider = provider_of(ISSUER, vec![self.signer.published("k")]);
        provider.naming = Naming {
            realm,
            ..Naming::default()
        };
        let enter = Change::Enter {
            provider,
            bring_back: false,
            means_others: true,
        };
        self.change(TENANT, enter).await;
    }

    async fn adds(&self, keys: &[ServiceKey]) {
        let (keys, _) = self.admin.read_keytab(&keytab(keys)).unwrap();
        let issuer = ISSUER.into();
        self.change(TENANT, Change::AddServiceKeys { issuer, keys })
            .await;
    }

    async fn accepts(&self, asks: &Request, key: &ServiceKey) -> Result<Shown, NoPass> {
        self.s3.accept(TENANT, &asks.token(key), NOW).await
    }

    async fn takes(&self, asks: &Request, key: &ServiceKey) -> Ticket {
        let taken = self.accepts(asks, key).await;
        taken.unwrap_or_else(|why| panic!("{why:?}")).ticket
    }

    async fn judges(&self, ticket: &Ticket) -> Result<Requester, NoPass> {
        self.s3.judge(TENANT, ticket, NOW).await
    }

    fn recorded(&self) -> usize {
        let trail = self.trail.is.lock();
        trail
            .iter()
            .filter(|(is, _)| action(is) == "ticket")
            .count()
    }
}

/// `I-Acc1`, `I-Acc4`: the same person as with a token, and nobody knows their groups.
#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_acts_for_whom_the_provider_names_so() {
    let nfs = key("nfs/files", 1);
    let there = There::with_realm(realm(), &[key("nfs/other", 1), nfs.clone()]).await;
    let asks = asks("alice");
    let shown = there.accepts(&asks, &nfs).await.ok().unwrap();
    assert_eq!(there.recorded(), 0, "anybody can show one");

    // The context is with whoever has the ticket.
    let client = asks.unanswered();
    let (signs, text) = (&shown.signs, b"a call");
    assert!(client.verify(text, &signs.sign(text)));
    assert!(signs.is_signed(text, &client.sign(text)));
    assert!(!signs.is_signed(b"another", &client.sign(text)));
    assert_eq!(client.open(&signs.seal(text).unwrap()).unwrap(), text);
    assert_eq!(signs.open(&client.seal(text)).unwrap(), text);

    let alice = Identity {
        groups: Groups::Unknown,
        ..person("alice")
    };
    let is = there.judges(&shown.ticket).await;
    assert_eq!(is, Ok(Requester::identified(TENANT, alice)));
    // The clocks of the KDC and of this node may be apart by so much.
    assert_eq!(shown.ticket.until, NOW + 3600 + 5);

    // I-A7, and I-Acc8: what vouched, and not whom.
    let trail = there.trail.is.lock().clone();
    let [(what, AuditPhase::Applied)] = &trail[..] else {
        panic!("one use, and not {trail:?}");
    };
    let ControlAuditAction::UseTicket {
        tenant,
        id,
        provider,
        service_key,
    } = what
    else {
        panic!("{what:?}");
    };
    assert_eq!((*tenant, &provider[..], id.len()), (TENANT, ISSUER, 32));
    assert_eq!(*service_key, shown.ticket.key);
    assert!(!format!("{trail:?}").contains("alice"));
}

/// `gssd` makes contexts with one ticket again and again, and a mount asks many things at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_is_recorded_once() {
    let nfs = key("nfs/files", 1);
    let there = Arc::new(There::with_realm(realm(), std::slice::from_ref(&nfs)).await);
    let hers = asks("alice");
    let same = hers.ticket(&nfs);
    let shows = |token: Vec<u8>| {
        let there = Arc::clone(&there);
        async move { there.s3.accept(TENANT, &token, NOW).await.ok().unwrap() }
    };
    let ticket = shows(hers.with_ticket(&nfs, &same)).await.ticket;
    let all = (0..8).map(|_| {
        let (there, ticket) = (Arc::clone(&there), ticket.clone());
        tokio::spawn(async move { there.judges(&ticket).await.is_ok() })
    });
    for one in all.collect::<Vec<_>>() {
        assert!(one.await.unwrap());
    }
    // Each context that she makes with it shows it anew.
    let again = shows(hers.with_ticket(&nfs, &same)).await;
    assert!(there.judges(&again.ticket).await.is_ok());
    assert_eq!(there.recorded(), 1);
    // Another ticket of hers is another one.
    let next = there.takes(&hers, &nfs).await;
    assert!(there.judges(&next).await.is_ok());
    assert_eq!(there.recorded(), 2);

    let bobs = there.takes(&asks("bob"), &nfs).await;
    assert!(there.judges(&bobs).await.is_ok());
    assert_eq!(there.recorded(), 3);
}

/// I-A7: what cannot be recorded is not done, and the next call tries again.
#[tokio::test(flavor = "multi_thread")]
async fn who_cannot_be_recorded_is_told_to_ask_later() {
    let nfs = key("nfs/files", 1);
    let there = There::with_realm(realm(), std::slice::from_ref(&nfs)).await;
    let ticket = there.takes(&asks("alice"), &nfs).await;
    there.trail.fails.store(true, SeqCst);
    for _ in 0..2 {
        assert_eq!(there.judges(&ticket).await, Err(NoPass::Unavailable));
    }
    there.trail.fails.store(false, SeqCst);
    assert!(there.judges(&ticket).await.is_ok());
    assert_eq!(there.recorded(), 1);
    // It is known now, and nobody has to be asked.
    there.trail.fails.store(true, SeqCst);
    assert!(there.judges(&ticket).await.is_ok());
}

/// Three are remembered in a test. Those that are over go first.
#[tokio::test(flavor = "multi_thread")]
async fn so_many_tickets_are_remembered() {
    let nfs = key("nfs/files", 1);
    let there = There::with_realm(realm(), std::slice::from_ref(&nfs)).await;
    let mut tickets = Vec::new();
    for (n, ends) in [10, 3600, 3600, 3600, 3600].into_iter().enumerate() {
        let mut asks = asks(&format!("user{n}"));
        asks.ends = NOW + ends;
        tickets.push(there.takes(&asks, &nfs).await);
    }
    for ticket in &tickets[..3] {
        assert!(there.judges(ticket).await.is_ok());
    }
    let later = |n: usize| there.s3.judge(TENANT, &tickets[n], NOW + 60);
    // The first is over, so there is room for the fourth, and the others are known still.
    for n in [3, 1, 2, 3] {
        assert!(later(n).await.is_ok());
    }
    assert_eq!(there.recorded(), 4);
    // There is none for the fifth.
    assert!(later(4).await.is_ok() && later(1).await.is_ok());
    assert_eq!(there.recorded(), 6);
}

/// `I-Acc9`: it ends with what it rests on.
#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_ends_with_what_vouched_for_it() {
    let (old, new) = (key("nfs/files", 1), key("nfs/files", 2));
    let there = There::with_realm(realm(), &[old.clone(), new.clone()]).await;
    let issuer = || ISSUER.to_owned();
    let with_old = there.takes(&asks("alice"), &old).await;
    let with_new = there.takes(&asks("alice"), &new).await;
    assert_ne!(with_old.key, with_new.key);
    assert!(there.judges(&with_old).await.is_ok());
    let late = there.s3.judge(TENANT, &with_old, NOW + 3604).await;
    assert!(late.is_ok());
    let late = there.s3.judge(TENANT, &with_old, NOW + 3605).await;
    assert_eq!(late, Err(NoPass::Over));

    // The key is taken away.
    let gone = Change::TakeAwayServiceKeys {
        issuer: issuer(),
        service: "nfs/files".into(),
        version: Some(1),
    };
    there.change(TENANT, gone).await;
    assert_eq!(there.judges(&with_old).await, Err(NoPass::Over));
    let again = there.accepts(&asks("alice"), &old).await;
    assert_eq!(again.err(), Some(NoPass::Over));
    assert!(there.judges(&with_new).await.is_ok());
    // It comes back under another number, and what it vouched for before stays ended.
    there.adds(std::slice::from_ref(&old)).await;
    assert_eq!(there.judges(&with_old).await, Err(NoPass::Over));
    assert!(there.accepts(&asks("alice"), &old).await.is_ok());

    // Names mean others.
    let capitals = Realm {
        ignores_case: true,
        ..realm()
    };
    there.has_realm(Some(capitals)).await;
    assert_eq!(there.judges(&with_new).await, Err(NoPass::Over));
    let with_new = there.takes(&asks("alice"), &new).await;
    let capital = there.accepts(&asks("Alice"), &new).await;
    assert_eq!(capital.err(), Some(NoPass::Over));

    // The provider has the realm no more.
    there.has_realm(None).await;
    assert_eq!(there.judges(&with_new).await, Err(NoPass::Over));
    let none = there.accepts(&asks("alice"), &new).await;
    assert_eq!(none.err(), Some(NoPass::Over));
}

/// "End all sessions" ends what rests on a login before it, also in a context that is made later.
#[tokio::test(flavor = "multi_thread")]
async fn who_logged_in_before_the_end_logs_in_again() {
    let nfs = key("nfs/files", 1);
    let there = There::with_realm(realm(), std::slice::from_ref(&nfs)).await;
    let ticket = there.takes(&asks("alice"), &nfs).await;
    // By the clock of the test's machine, which is later than all that tests call now.
    there.change(TENANT, Change::End { issuer: None }).await;
    assert_eq!(there.judges(&ticket).await, Err(NoPass::Over));
    let again = there.accepts(&asks("alice"), &nfs).await;
    assert_eq!(again.err(), Some(NoPass::Over));

    let now = unix_seconds() + 3 * 3600;
    let mut asks = Request::new(&principal("alice", REALM), Etype::Aes256Sha384, now);
    asks.logged_in = now - 10;
    let anew = there.s3.accept(TENANT, &asks.token(&nfs), now).await;
    let anew = anew.ok().unwrap().ticket;
    assert!(there.s3.judge(TENANT, &anew, now).await.is_ok());
}

/// `I-K15`: with the tenant's keys all of it is gone, and is not waited for.
#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_ends_with_the_keys_of_the_tenant() {
    let nfs = key("nfs/files", 1);
    let there = There::with_realm(realm(), std::slice::from_ref(&nfs)).await;
    let ticket = there.takes(&asks("alice"), &nfs).await;
    there.keyserver.shredded.store(true, SeqCst);
    assert!(there.judges(&ticket).await.is_ok(), "for a minute");
    there.late.store(61, SeqCst);
    assert_eq!(there.admin.kept.remembered.opened(), 2);
    assert_eq!(there.judges(&ticket).await, Err(NoPass::Over));
    // The service's keys do not stay in memory either.
    assert_eq!(there.admin.kept.remembered.opened(), 0);
    let again = there.accepts(&asks("alice"), &nfs).await;
    assert_eq!(again.err(), Some(NoPass::Over));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_of_somebody_else_is_none() {
    let nfs = key("nfs/files", 1);
    let there = There::new().await;
    let alices = asks("alice");
    let refused = |shown: Result<Shown, NoPass>| shown.err() == Some(NoPass::Over);
    assert_eq!(there.s3.has_realm(TENANT).await, Ok(false));
    assert!(refused(there.accepts(&alices, &nfs).await), "no realm");
    there.has_realm(Some(realm())).await;
    assert_eq!(there.s3.has_realm(TENANT).await, Ok(true));
    assert!(refused(there.accepts(&alices, &nfs).await), "no key");
    there.adds(std::slice::from_ref(&nfs)).await;
    assert!(there.accepts(&alices, &nfs).await.is_ok());

    // A key of the same name that the KDC did not make, and one of another service.
    assert!(refused(there.accepts(&alices, &key("nfs/files", 1)).await));
    assert!(refused(there.accepts(&alices, &key("nfs/else", 1)).await));
    // Another tenant, which has a provider, but neither the realm nor the keys.
    there.enter(OTHER).await;
    let ticket = there.takes(&alices, &nfs).await;
    let token = alices.token(&nfs);
    assert!(refused(there.s3.accept(OTHER, &token, NOW).await));
    let other = there.s3.judge(OTHER, &ticket, NOW).await;
    assert_eq!(other, Err(NoPass::Over));
    assert_eq!(there.s3.has_realm(OTHER).await, Ok(false));
    let garbage = there.s3.accept(TENANT, b"no ticket", NOW).await;
    assert!(refused(garbage));
    assert_eq!(there.recorded(), 0);
}

/// With the realm in the subject a ticket names whom a token with that text names.
#[tokio::test(flavor = "multi_thread")]
async fn a_principal_is_written_as_the_provider_writes_it() {
    let nfs = key("nfs/files", 1);
    let long = Realm {
        in_subject: true,
        ..realm()
    };
    let there = There::with_realm(long, std::slice::from_ref(&nfs)).await;
    for (name, subject) in [
        ("alice", "alice@EXAMPLE.ORG"),
        ("host/node7", "host/node7@EXAMPLE.ORG"),
    ] {
        let ticket = there.takes(&asks(name), &nfs).await;
        assert_eq!(ticket.who.subject, subject);
    }
}
