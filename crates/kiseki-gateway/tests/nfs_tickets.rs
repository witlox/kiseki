//! ADR-059 D3, step 9: over NFS somebody is whom their Kerberos ticket names, beside a
//! certificate that says which tenant this is.
#![cfg(feature = "native")]
#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "common/gss.rs"]
mod gss;
#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;
#[path = "common/nfs_door.rs"]
mod nfs_door;
#[path = "nfs_tickets/sessions.rs"]
mod sessions;
#[path = "common/tls.rs"]
mod tls_client;

use async_trait::async_trait;
use gss::{begins, begun, opaque, Client, Said, Toy, HEADER, SEALED, SIGNED};
use kiseki_common::ids::OrgId;
use kiseki_common::rights::{Groups, Identity, Requester};
use kiseki_gateway::nfs_gss::{Gss, Shown, Signs, Ticket, Tickets};
use kiseki_gateway::nfs_pass::NoPass;
use lists::person;
use nfs_door::*;
use tls_client::{answer, call, of_the_tenant, send, words, AUTH_SYS, NFS, TENANT};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

const TOOWEAK: u32 = 5;
const CREDPROBLEM: u32 = 13;
const MNT: [u32; 3] = [MOUNT, 3, 1];
const CREATE: [u32; 3] = [NFS, 3, 8];

struct Ours(Toy);

impl Signs for Ours {
    fn sign(&self, text: &[u8]) -> Vec<u8> {
        self.0.sign(text)
    }
    fn is_signed(&self, text: &[u8], signature: &[u8]) -> bool {
        self.0.is_signed(text, signature)
    }
    fn seal(&self, text: &[u8]) -> Option<Vec<u8>> {
        Some(self.0.seal(text))
    }
    fn open(&self, sealed: &[u8]) -> Option<Vec<u8>> {
        self.0.open(sealed)
    }
}

/// A ticket is a key and a name, and zeros behind it.
struct Realm(Mutex<Result<(), NoPass>>);

impl Realm {
    fn says(&self, now: Result<(), NoPass>) {
        *self.0.lock().unwrap() = now;
    }
}

#[async_trait]
impl Tickets for Realm {
    async fn accept(&self, _: OrgId, token: &[u8], now: u64) -> Result<Shown, NoPass> {
        let (key, name) = token.split_first().ok_or(NoPass::Over)?;
        let name = String::from_utf8(name.to_vec()).unwrap();
        if name == "slow" {
            std::future::pending::<()>().await;
        }
        let who = Identity {
            groups: Groups::Unknown,
            ..person(name.trim_end_matches('\0'))
                .identity()
                .unwrap()
                .clone()
        };
        let (key, server) = (*key, true);
        Ok(Shown {
            ticket: Ticket {
                who,
                key: 1,
                epoch: 0,
                until: now + 3600,
                digest: [0; 32],
            },
            signs: Box::new(Ours(Toy { key, server })),
            answer: Vec::new(),
            shown: [key; 32],
            shown_until: now + 300,
        })
    }

    async fn judge(&self, tenant: OrgId, ticket: &Ticket, _: u64) -> Result<Requester, NoPass> {
        (*self.0.lock().unwrap())?;
        Ok(Requester::identified(tenant, ticket.who.clone()))
    }

    async fn has_realm(&self, _: OrgId) -> Result<bool, NoPass> {
        let now = *self.0.lock().unwrap();
        now.map(|()| true)
    }
}

async fn there() -> (There, Arc<Realm>) {
    let realm = Arc::new(Realm(Mutex::new(Ok(()))));
    let gss = Gss::new(TENANT, Arc::clone(&realm) as _);
    (There::with(Some(Arc::new(gss))).await, realm)
}

/// As the helper of a Linux client makes it: over a connection of its own, in the clear.
async fn context(there: &There, key: u8, name: &str) -> Client {
    let mut stream = TcpStream::connect(there.nfs).await.unwrap();
    let token = [&[key], name.as_bytes()].concat();
    send(&mut stream, &begins(9, &token)).await;
    let answer = answer(&mut stream).await.unwrap();
    let made = begun(&[&words(&[9])[..], &answer].concat());
    assert_eq!(made.major, 0);
    Client::new(key, made.handle)
}

/// What comes back for the last call of `client`; `None` if the connection ends instead.
async fn said(stream: &mut Stream, client: &Client, service: u32) -> Option<Said> {
    let head = stream.read_u32().await.ok()?;
    let mut answer = vec![0; (head & 0x7FFF_FFFF) as usize];
    stream.read_exact(&mut answer).await.unwrap();
    Some(client.read(service, &answer))
}

async fn asks_in(
    stream: &mut Stream,
    client: &mut Client,
    service: u32,
    of: [u32; 3],
    arguments: &[u8],
) -> Said {
    let message = client.call(service, of, arguments);
    send(stream, &message).await;
    said(stream, client, service).await.unwrap()
}

/// What `CREATE` of `name` in the namespace's root answers in a context.
async fn creates_in(stream: &mut Stream, client: &mut Client, service: u32, name: &str) -> Said {
    let root = asks_in(stream, client, service, MNT, &opaque(b"/default")).await;
    let root = gss::Reads(&root.results()[4..]).opaque().to_vec();
    let arguments = [opaque(&root), opaque(name.as_bytes()), words(&[0; 7])].concat();
    match asks_in(stream, client, service, CREATE, &arguments).await {
        // How NFS says that it went.
        Said::Answer(0, results) => Said::Answer(0, results[..4].to_vec()),
        other => other,
    }
}

fn nfs_says(status: u32) -> Said {
    Said::Answer(0, words(&[status]))
}

/// `I-Acc1`: a call in a context is by whom its ticket names. Beside it, on the same
/// connection, a call without one is by nobody.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_is_whom_its_ticket_names() {
    let (there, _) = there().await;
    let machine = there.authority.signed(&of_the_tenant());
    let mut stream = connect(there.nfs, machine).await;
    for (key, service) in [(1, HEADER), (2, SIGNED), (3, SEALED)] {
        let mut alice = context(&there, key, "alice").await;
        let mut carol = context(&there, key + 10, "carol").await;
        let name = format!("by-{service}");
        let got = creates_in(&mut stream, &mut carol, service, &name).await;
        assert_eq!(got, nfs_says(ACCES));
        let got = creates_in(&mut stream, &mut alice, service, &name).await;
        assert_eq!(got, nfs_says(OK));
        assert!(there.is_there(&name).await);
        assert_eq!(create(&mut stream, "nobodys").await, ACCES);
    }
}

/// Over `NFSv3` a call in a context says no number of its user, and one that another user of
/// the machine said is not theirs.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_shows_a_ticket_has_no_number() {
    const NOBODY: u32 = 65534;
    let (there, _) = there().await;
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    let handle = opaque(&kiseki_gateway::nfs_ops::file_handle(there.file));
    let got = asks(&mut stream, &by_user(1000, 1, &handle)).await;
    assert_eq!(got[36..40], words(&[1000]));
    let mut alice = context(&there, 1, "alice").await;
    let got = asks_in(&mut stream, &mut alice, HEADER, [NFS, 3, 1], &handle).await;
    assert_eq!(got.results()[16..20], words(&[NOBODY]));
}

/// A pass and a ticket name one identity, or the call is not done.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_and_a_ticket_have_to_name_the_same() {
    let (there, _) = there().await;
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    let mut alice = context(&there, 1, "alice").await;
    let mut bob = context(&there, 2, "bob").await;
    let got = creates_in(&mut stream, &mut bob, HEADER, "bobs").await;
    assert_eq!(got, Said::Refused(TOOWEAK));
    // The connection goes on.
    let got = creates_in(&mut stream, &mut alice, HEADER, "hers").await;
    assert_eq!(got, nfs_says(OK));
    assert_eq!(create(&mut stream, "by-pass").await, OK);
    // The pass alone counts for whether anybody is served.
    there.counts(Err(NoPass::Over));
    let message = alice.call(HEADER, CREATE, &[]);
    send(&mut stream, &message).await;
    assert!(ends(&mut stream).await > SOON);
}

/// `I-Acc4`: a pass says which groups somebody is in, and a ticket does not. Who shows both is
/// in those that the pass says.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_says_the_groups_that_a_ticket_does_not() {
    let (there, _) = there().await;
    let machine = there.authority.signed(&of_the_tenant());
    let mut member = context(&there, 1, MEMBER).await;
    let mut stream = connect(there.nfs, machine).await;
    let got = creates_in(&mut stream, &mut member, HEADER, "by-ticket").await;
    assert_eq!(got, nfs_says(ACCES));
    let mut stream = connect(there.nfs, there.pass_of(MEMBER)).await;
    let got = creates_in(&mut stream, &mut member, HEADER, "by-both").await;
    assert_eq!(got, nfs_says(OK));
}

/// On a node that cannot judge a pass, a call with a ticket waits, and is not done.
#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_does_not_help_a_pass_that_nobody_can_judge() {
    let (there, _) = there().await;
    let mut alice = context(&there, 1, "alice").await;
    there.counts(Err(NoPass::Unavailable));
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    let message = alice.call(HEADER, CREATE, &[0; 5000]);
    send(&mut stream, &message).await;
    assert!(ends(&mut stream).await > SOON);
}

/// `I-Acc9`: at each call it is asked anew whether the ticket counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_that_does_not_count_any_more_does_nothing_more() {
    let (there, realm) = there().await;
    let machine = there.authority.signed(&of_the_tenant());
    for (key, certificate, without) in [(1, machine, ACCES), (2, there.pass_of("alice"), OK)] {
        realm.says(Ok(()));
        let mut stream = connect(there.nfs, certificate).await;
        let mut alice = context(&there, key, "alice").await;
        realm.says(Err(NoPass::Unavailable));
        let got = creates_in(&mut stream, &mut alice, SEALED, "later").await;
        assert_eq!(got, nfs_says(JUKEBOX));
        realm.says(Err(NoPass::Over));
        let got = creates_in(&mut stream, &mut alice, SEALED, "over").await;
        assert_eq!(got, Said::Refused(CREDPROBLEM));
        assert!(!there.is_there("later").await && !there.is_there("over").await);
        // It is not served as the machine or by the pass instead, and those are as before.
        assert_eq!(create(&mut stream, "without").await, without);
    }
}

/// Who sends again what somebody sent gets no answer, and the connection ends in order, so that
/// the client sends anew what it still waits for.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_comes_twice_is_done_once() {
    let (there, _) = there().await;
    let machine = there.authority.signed(&of_the_tenant());
    let mut stream = connect(there.nfs, machine.clone()).await;
    let mut alice = context(&there, 1, "alice").await;
    let message = alice.call(HEADER, [NFS, 3, 0], &[]);
    send(&mut stream, &message).await;
    let got = said(&mut stream, &alice, HEADER).await;
    assert_eq!(got, Some(Said::Answer(0, Vec::new())));
    let mut other = connect(there.nfs, machine).await;
    for stream in [&mut stream, &mut other] {
        send(stream, &message).await;
        assert!(ends(stream).await < Duration::from_secs(1));
    }
}

/// What is in the clear can only make a context: the ticket is what protects that.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_done_in_a_context_in_the_clear() {
    let (there, _) = there().await;
    let mut alice = context(&there, 1, "alice").await;
    let mut stream = TcpStream::connect(there.nfs).await.unwrap();
    for message in [
        alice.call(HEADER, CREATE, &[]),
        alice.call(HEADER, [NFS, 3, 0], &[]),
        alice.ends(HEADER),
    ] {
        send(&mut stream, &message).await;
        let mut got = vec![0; 24];
        stream.read_exact(&mut got).await.unwrap();
        assert_eq!(got[8..], words(&[1, 1, 1, TOOWEAK]));
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        stream = TcpStream::connect(there.nfs).await.unwrap();
    }
    // It was not ended.
    let machine = there.authority.signed(&of_the_tenant());
    let mut stream = connect(there.nfs, machine).await;
    let got = asks_in(&mut stream, &mut alice, HEADER, [NFS, 3, 0], &[]).await;
    assert_eq!(got, Said::Answer(0, Vec::new()));
}

/// A ticket can be long, and nothing else that comes in the clear.
#[tokio::test(flavor = "multi_thread")]
async fn only_what_makes_a_context_may_be_long() {
    let (there, _) = there().await;
    let long = |bytes: usize| [&[1], &b"alice"[..], &vec![0; bytes]].concat();
    let mut stream = TcpStream::connect(there.nfs).await.unwrap();
    send(&mut stream, &begins(9, &long(60_000))).await;
    assert!(answer(&mut stream).await.is_some());
    for (message, all) in [
        (call(AUTH_SYS, NFS, 3, 0, &[0; 2000]), 1024),
        (call(6, NFS, 3, 1, &[0; 2000]), 1024),
        (begins(9, &long(70_000)), 0),
    ] {
        let mut stream = TcpStream::connect(there.nfs).await.unwrap();
        let head = 0x8000_0000 | u32::try_from(message.len()).unwrap();
        stream.write_all(&head.to_be_bytes()).await.unwrap();
        // No more of it is waited for.
        stream.write_all(&message[..all]).await.unwrap();
        let read = tokio::time::timeout(SOON, stream.read(&mut [0])).await;
        assert!(matches!(read.unwrap(), Ok(0) | Err(_)));
    }
}

/// Before there is TLS nobody keeps a connection for longer, whatever it is that takes long.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "slow: waits for the ten seconds that a client has"]
async fn who_makes_a_context_has_ten_seconds() {
    let (there, _) = there().await;
    let slow = [&[1], &b"slow"[..]].concat();
    for message in [&begins(9, &slow)[..], &[]] {
        let mut stream = TcpStream::connect(there.nfs).await.unwrap();
        let begin = std::time::Instant::now();
        if !message.is_empty() {
            send(&mut stream, message).await;
        }
        let mut byte = [0];
        let read = stream.read(&mut byte);
        let read = tokio::time::timeout(Duration::from_secs(20), read).await;
        assert!(matches!(read.unwrap(), Ok(0) | Err(_)));
        let took = begin.elapsed().as_secs();
        assert!((9..13).contains(&took), "{took}");
    }
}

/// Whoever ends a context is told so, and it is over.
#[tokio::test(flavor = "multi_thread")]
async fn a_context_can_be_ended() {
    let (there, _) = there().await;
    let machine = there.authority.signed(&of_the_tenant());
    let mut stream = connect(there.nfs, machine).await;
    let mut alice = context(&there, 1, "alice").await;
    let message = alice.ends(SEALED);
    send(&mut stream, &message).await;
    let got = said(&mut stream, &alice, HEADER).await;
    assert_eq!(got, Some(Said::Answer(0, Vec::new())));
    let got = asks_in(&mut stream, &mut alice, HEADER, [NFS, 3, 0], &[]).await;
    assert_eq!(got, Said::Refused(CREDPROBLEM));
}

/// Without tickets, or without TLS, nobody is anybody by one.
#[tokio::test(flavor = "multi_thread")]
async fn a_listener_that_takes_no_tickets_says_so() {
    let there = There::new().await;
    let machine = there.authority.signed(&of_the_tenant());
    let mut stream = connect(there.nfs, machine).await;
    let mut alice = Client::new(1, vec![0; 16]);
    let got = asks_in(&mut stream, &mut alice, HEADER, CREATE, &[]).await;
    assert_eq!(got, Said::Refused(TOOWEAK));
    let mut stream = TcpStream::connect(there.nfs).await.unwrap();
    send(&mut stream, &begins(9, &[1, 2])).await;
    let got = answer(&mut stream).await.unwrap();
    assert_eq!(got, words(&[1, 1, 1, TOOWEAK]));
}

/// The data server knows the contexts too that were made at the other listener.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_listeners_know_the_same_contexts() {
    let (there, _) = there().await;
    let machine = there.authority.signed(&of_the_tenant());
    let mut stream = connect(there.data, machine).await;
    for (key, name, want) in [(1, "alice", OK), (2, "carol", ACCES)] {
        let mut client = context(&there, key, name).await;
        let read = read_call(&there);
        let got = asks_in(&mut stream, &mut client, SEALED, [NFS, 4, 1], &read[40..]).await;
        assert_eq!(got.results()[..4], words(&[want]), "{name}");
    }
}
