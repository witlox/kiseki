#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Mutex;

use kiseki_common::rights::Groups;

use super::*;

#[path = "../../tests/common/gss.rs"]
pub(super) mod client;
use client::{begins, begun, opaque, words, Begun, Client, Said, Toy};
use client::{HEADER, NFS, SEALED, SIGNED};

const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
const NOW: u64 = 1_800_000_000;
const NULL: [u32; 3] = [NFS, 4, 0];
const COMPOUND: [u32; 3] = [NFS, 4, 1];

impl Signs for Toy {
    fn sign(&self, text: &[u8]) -> Vec<u8> {
        self.sign(text)
    }
    fn is_signed(&self, text: &[u8], signature: &[u8]) -> bool {
        self.is_signed(text, signature)
    }
    fn seal(&self, text: &[u8]) -> Option<Vec<u8>> {
        Some(self.seal(text))
    }
    fn open(&self, sealed: &[u8]) -> Option<Vec<u8>> {
        self.open(sealed)
    }
}

pub(super) fn ticket(subject: &str, until: u64) -> Ticket {
    Ticket {
        who: Identity {
            issuer: "https://login.example".into(),
            subject: subject.into(),
            groups: Groups::Unknown,
        },
        key: 1,
        epoch: 0,
        until,
        digest: [0; 32],
    }
}

/// Takes `[key, which]` for a ticket of `alice` that has that key.
struct Alice {
    tickets: Result<(), NoPass>,
    judged: Mutex<Result<(), NoPass>>,
}

#[async_trait]
impl Tickets for Alice {
    async fn accept(&self, tenant: OrgId, token: &[u8], now: u64) -> Result<Shown, NoPass> {
        assert_eq!(tenant, TENANT);
        self.tickets?;
        let &[key, which] = token else {
            return Err(NoPass::Over);
        };
        Ok(Shown {
            ticket: ticket("alice", NOW + 3600),
            signs: Box::new(Toy { key, server: true }),
            answer: vec![which; 5],
            shown: [which; 32],
            shown_until: now + 300,
        })
    }

    async fn judge(&self, tenant: OrgId, ticket: &Ticket, _: u64) -> Result<Requester, NoPass> {
        (*self.judged.lock().unwrap())?;
        Ok(Requester::identified(tenant, ticket.who.clone()))
    }

    async fn has_realm(&self, _: OrgId) -> Result<bool, NoPass> {
        Ok(true)
    }
}

fn alice() -> Arc<Alice> {
    Arc::new(Alice {
        tickets: Ok(()),
        judged: Mutex::new(Ok(())),
    })
}

fn header(message: &[u8]) -> RpcCallHeader {
    RpcCallHeader::decode(&mut XdrReader::new(message)).unwrap()
}

/// The answer to a call that makes a context with `token`.
async fn made(gss: &Gss, token: &[u8]) -> Begun {
    let call = begins(9, token);
    begun(&gss.begin(&header(&call), &call, NOW).await.unwrap())
}

async fn context(gss: &Gss, key: u8, which: u8) -> Client {
    let made = made(gss, &[key, which]).await;
    assert_eq!((made.major, made.minor, made.window), (0, 0, WINDOW));
    assert_eq!(made.token, [which; 5]);
    let client = Client::new(key, made.handle);
    let window = WINDOW.to_be_bytes();
    assert!(client.toy.is_signed(&window, &made.signature));
    client
}

/// What `message` is, as the call that it is or the answer to it.
async fn asked<'m>(gss: &Gss, message: &'m [u8]) -> Result<Call<'m>, Vec<u8>> {
    match gss.asked(TENANT, &header(message), message, NOW).await {
        Asked::Call(call) => Ok(call),
        Asked::Answer(answer) => Err(answer),
        Asked::Again => Err(Vec::new()),
    }
}

async fn refused(gss: &Gss, message: &[u8]) -> u32 {
    let Err(answer) = asked(gss, message).await else {
        panic!("it is taken");
    };
    let mut r = client::Reads(&answer);
    let says = [r.word(), r.word(), r.word(), r.word()];
    assert_eq!(says[1..], [1, 1, 1], "a reply, denied, AUTH_ERROR");
    r.word()
}

#[tokio::test]
async fn a_call_in_a_context_is_read_and_answered_as_it_was_sent() {
    let gss = Gss::new(TENANT, alice());
    let mut client = context(&gss, 1, 1).await;
    let arguments = words(&[5, 6, 7]);
    for service in [HEADER, SIGNED, SEALED] {
        let message = client.call(service, COMPOUND, &arguments);
        let call = asked(&gss, &message).await.unwrap();
        let plain = call.plain.as_deref().unwrap();
        let mut r = XdrReader::new(plain);
        let of = RpcCallHeader::decode(&mut r).unwrap();
        assert_eq!([of.program, of.version, of.procedure], COMPOUND);
        assert_eq!(plain[plain.len() - r.remaining()..], arguments);
        assert!(call.is_of(&ticket("alice", 0).who) && !call.is_of(&ticket("bob", 0).who));
        assert!(gss.who(&call, NOW).await.unwrap().identity().is_some());
        assert!(!gss.end(&call));

        let mut w = XdrWriter::new();
        encode_reply_accepted(&mut w, of.xid, 0);
        let answer = [w.into_bytes(), words(&[8, 9])].concat();
        let answer = call.answer(&answer).unwrap();
        let said = client.read(service, &answer);
        assert_eq!(said, Said::Answer(0, words(&[8, 9])));
        // What could not be done has no results to protect.
        let answer = call.unreadable(of.xid).unwrap();
        let said = client.read(service, &answer);
        assert_eq!(said, Said::Answer(GARBAGE_ARGS, Vec::new()));
        // Neither has what is denied.
        let denied = auth_error(of.xid, 5);
        assert_eq!(call.answer(&denied), Some(denied));
    }
}

#[tokio::test]
async fn a_call_that_is_not_of_the_contexts_owner_is_refused() {
    let gss = Gss::new(TENANT, alice());
    let mut client = context(&gss, 1, 1).await;
    let mut other = context(&gss, 2, 2).await;
    let good = client.call(SIGNED, COMPOUND, &[]);
    let mut changed = good.clone();
    changed[23] = 7; // The procedure.
    assert_eq!(refused(&gss, &changed).await, CREDPROBLEM);
    let elsewhere = Gss::new(TENANT, alice());
    assert_eq!(refused(&elsewhere, &good).await, CREDPROBLEM);
    let of = header(&good);
    let there = gss.asked(OrgId(uuid::Uuid::nil()), &of, &good, NOW).await;
    assert!(matches!(there, Asked::Answer(_)), "of another tenant");
    let there = gss.asked(TENANT, &of, &good, NOW + 3600).await;
    assert!(matches!(there, Asked::Answer(_)), "its ticket is over");
    // None of them took its number.
    assert!(asked(&gss, &good).await.unwrap().plain.is_some());

    // With the keys of one, in the context of the other.
    other.handle.clone_from(&client.handle);
    let message = other.call(HEADER, COMPOUND, &[]);
    assert_eq!(refused(&gss, &message).await, CREDPROBLEM);
    // A name that is too long, or none.
    for handle in [[&client.handle[..], &[0]].concat(), Vec::new()] {
        let mut client = client.clone();
        client.handle = handle;
        let message = client.call(HEADER, COMPOUND, &[]);
        assert_eq!(refused(&gss, &message).await, CREDPROBLEM);
    }
    // An unsigned header.
    let message = client.call(HEADER, COMPOUND, &[]);
    let signed = message.len() - 20;
    let unsigned = [&message[..signed], &words(&[0, 0])].concat();
    assert_eq!(refused(&gss, &unsigned).await, CREDPROBLEM);
    // What signs it says that it is something else.
    let mut other = message.clone();
    assert_eq!(other[signed + 3], 6);
    other[signed + 3] = 1;
    assert_eq!(refused(&gss, &other).await, CREDPROBLEM);
    assert!(asked(&gss, &message).await.is_ok());
}

#[tokio::test]
async fn what_the_owner_did_not_protect_is_not_done() {
    let gss = Gss::new(TENANT, alice());
    let mut client = context(&gss, 1, 1).await;
    for service in [SIGNED, SEALED] {
        // The body of an earlier call, with a header of its own.
        let old = client.call(service, COMPOUND, &words(&[1]));
        let body = &old[old.len() - if service == SIGNED { 28 } else { 24 }..];
        client.number += 1;
        let message = client.with([0, client.number, service], COMPOUND, body);
        let call = asked(&gss, &message).await.unwrap();
        assert!(call.plain.is_none(), "{service}");

        let mut message = client.call(service, COMPOUND, &words(&[1]));
        let at = message.len() - 20;
        message[at] ^= 1;
        let call = asked(&gss, &message).await.unwrap();
        assert!(call.plain.is_none(), "{service}: it was changed");
        client.number += 1;
        let message = client.with([0, client.number, service], COMPOUND, &[]);
        let call = asked(&gss, &message).await.unwrap();
        assert!(call.plain.is_none(), "{service}: there is nothing");
    }
}

#[tokio::test]
async fn a_call_counts_once() {
    let gss = Gss::new(TENANT, alice());
    let mut client = context(&gss, 1, 1).await;
    let message = client.call(HEADER, COMPOUND, &[]);
    assert!(asked(&gss, &message).await.is_ok());
    let of = header(&message);
    let again = gss.asked(TENANT, &of, &message, NOW).await;
    assert!(matches!(again, Asked::Again));

    client.number = NUMBERS - 1;
    let last = client.again(HEADER, COMPOUND, &[]);
    assert!(asked(&gss, &last).await.is_ok());
    client.number = NUMBERS;
    let message = client.again(HEADER, COMPOUND, &[]);
    assert_eq!(refused(&gss, &message).await, CTXPROBLEM);
}

#[tokio::test]
async fn whoever_owns_a_context_can_end_it() {
    let gss = Gss::new(TENANT, alice());
    // A client says here how it protects its calls, and does not protect this one.
    for service in [HEADER, SIGNED, SEALED] {
        let which = u8::try_from(service).unwrap();
        let mut client = context(&gss, 1, which).await;
        let mut thief = Client::new(2, client.handle.clone());
        assert_eq!(refused(&gss, &thief.ends(service)).await, CREDPROBLEM);
        // It is a call of its own (RFC 2203 §5.4), and what comes with another is that one.
        client.number += 1;
        let message = client.with([3, client.number, service], COMPOUND, &[]);
        assert!(!gss.end(&asked(&gss, &message).await.unwrap()));
        let message = client.ends(service);
        let call = asked(&gss, &message).await.unwrap();
        assert!(gss.end(&call));
        let mut w = XdrWriter::new();
        encode_reply_accepted(&mut w, header(&message).xid, 0);
        let answer = call.answer(&w.into_bytes()).unwrap();
        assert_eq!(client.read(HEADER, &answer), Said::Answer(0, Vec::new()));
        let message = client.call(HEADER, COMPOUND, &[]);
        assert_eq!(refused(&gss, &message).await, CREDPROBLEM);
    }
}

#[tokio::test]
async fn a_ticket_that_does_not_count_any_more_takes_its_context_with_it() {
    let tickets = alice();
    let gss = Gss::new(TENANT, Arc::clone(&tickets) as _);
    let mut client = context(&gss, 1, 1).await;
    for (says, stays) in [(NoPass::Unavailable, true), (NoPass::Over, false)] {
        *tickets.judged.lock().unwrap() = Err(says);
        let message = client.call(HEADER, COMPOUND, &[]);
        let call = asked(&gss, &message).await.unwrap();
        assert_eq!(gss.who(&call, NOW).await.unwrap_err(), says);
        *tickets.judged.lock().unwrap() = Ok(());
        let message = client.call(HEADER, COMPOUND, &[]);
        assert_eq!(asked(&gss, &message).await.is_ok(), stays);
    }
}

#[tokio::test]
async fn a_refused_ticket_says_only_that_the_client_may_get_another() {
    let none = |minor| Begun {
        handle: Vec::new(),
        major: 0x000D_0000,
        minor,
        window: WINDOW,
        token: Vec::new(),
        signature: Vec::new(),
    };
    let gss = Gss::new(TENANT, alice());
    assert_eq!(made(&gss, b"bad").await, none(GET_ANOTHER));
    context(&gss, 1, 1).await;
    assert_eq!(made(&gss, &[1, 1]).await, none(GET_ANOTHER), "a copy");
    // The same bytes later are a copy too, until they would not be taken.
    let call = begins(9, &[1, 1]);
    let later = gss.begin(&header(&call), &call, NOW + 300).await;
    assert_eq!(begun(&later.unwrap()), none(GET_ANOTHER));

    let mut tickets = alice();
    Arc::get_mut(&mut tickets).unwrap().tickets = Err(NoPass::Unavailable);
    let gss = Gss::new(TENANT, tickets);
    assert_eq!(made(&gss, &[1, 1]).await, none(0));
}

#[tokio::test]
async fn in_the_clear_a_context_is_made_and_nothing_else_done() {
    let gss = Gss::new(TENANT, alice());
    let mut client = context(&gss, 1, 1).await;
    for message in [
        client.call(HEADER, NULL, &[]),
        client.ends(HEADER),
        client.with([1, 0, 1], COMPOUND, &opaque(&[1, 2])),
        client.with([1, 0, 1], [100_005, 3, 0], &opaque(&[1, 2])),
        client.with([2, 0, 1], NULL, &opaque(&[1, 2])),
    ] {
        assert!(gss.begin(&header(&message), &message, NOW).await.is_none());
    }
    let message = client.with([1, 0, 1], COMPOUND, &opaque(&[1, 2]));
    assert_eq!(refused(&gss, &message).await, CREDPROBLEM);
}

#[tokio::test]
async fn a_credential_that_is_not_known_is_refused() {
    let gss = Gss::new(TENANT, alice());
    let client = context(&gss, 1, 1).await;
    for (says, why) in [([2, 1, 1], CREDPROBLEM), ([0, 1, 4], CREDPROBLEM)] {
        let message = client.with(says, COMPOUND, &[]);
        assert_eq!(refused(&gss, &message).await, why);
    }
    let mut message = client.with([0, 1, 1], COMPOUND, &[]);
    message[35] = 2;
    assert_eq!(refused(&gss, &message).await, AUTH_REJECTEDCRED);
}
