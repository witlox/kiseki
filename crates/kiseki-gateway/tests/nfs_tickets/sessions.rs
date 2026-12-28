//! ADR-059 D3, step 9, point 8: a machine makes the session of `NFSv4`, and its users use it
//! by their own tickets.

use super::gss::Reads;
use super::*;

const COMPOUND: [u32; 3] = [NFS, 4, 1];

const PUTFH: u32 = 22;
const PUTROOTFH: u32 = 24;
const READ: u32 = 25;
const SECINFO: u32 = 33;
const BIND_CONN_TO_SESSION: u32 = 41;
const EXCHANGE_ID: u32 = 42;
const CREATE_SESSION: u32 = 43;
const SECINFO_NO_NAME: u32 = 52;
const SEQUENCE: u32 = 53;

const NOENT: u32 = 2;
const BADSESSION: u32 = 10_052;
const NOT_BOUND: u32 = 10_055;

type Session = [u8; 16];

/// The arguments of a COMPOUND: no tag, and minor version 1.
fn compound(ops: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut all = words(&[0, 1, u32::try_from(ops.len()).unwrap()]);
    for (op, arguments) in ops {
        all.extend(op.to_be_bytes());
        all.extend(arguments);
    }
    all
}

/// Its status, and what follows the number of results.
fn of_all(results: &[u8]) -> (u32, &[u8]) {
    let mut r = Reads(results);
    let status = r.word();
    r.opaque();
    r.word();
    (status, r.0)
}

/// What a COMPOUND answers to `client`, or without a ticket.
async fn does(
    stream: &mut Stream,
    client: Option<&mut Client>,
    ops: &[(u32, Vec<u8>)],
) -> (u32, Vec<u8>) {
    let ops = compound(ops);
    let results = match client {
        Some(client) => {
            let said = asks_in(stream, client, SIGNED, COMPOUND, &ops).await;
            said.results()
        }
        None => asks(stream, &call(AUTH_SYS, NFS, 4, 1, &ops)).await[20..].to_vec(),
    };
    let (status, rest) = of_all(&results);
    (status, rest.to_vec())
}

fn exchange(name: &[u8]) -> Vec<u8> {
    [words(&[1, 1]), opaque(name), words(&[0; 3])].concat()
}

/// `EXCHANGE_ID` by `name`: the client's number.
async fn named(stream: &mut Stream, client: Option<&mut Client>, name: &[u8]) -> [u8; 8] {
    let (status, got) = does(stream, client, &[(EXCHANGE_ID, exchange(name))]).await;
    assert_eq!(status, OK);
    got[8..16].try_into().unwrap()
}

async fn session(stream: &mut Stream, mut client: Option<&mut Client>) -> Session {
    let id = named(stream, client.as_deref_mut(), b"machine").await;
    let make = [&id[..], &words(&[1]), &words(&[0; 17])].concat();
    let (status, got) = does(stream, client, &[(CREATE_SESSION, make)]).await;
    assert_eq!(status, OK);
    got[8..24].try_into().unwrap()
}

/// The call `number` in a slot of its own.
fn in_slot(session: &Session, slot: u32, number: u32) -> (u32, Vec<u8>) {
    let arguments = [&session[..], &words(&[number, slot, 0, 1])].concat();
    (SEQUENCE, arguments)
}

fn binds(session: &Session) -> [(u32, Vec<u8>); 1] {
    // Both directions, and no RDMA.
    let arguments = [&session[..], &words(&[3, 0])].concat();
    [(BIND_CONN_TO_SESSION, arguments)]
}

fn reads(there: &There) -> [(u32, Vec<u8>); 2] {
    let handle = kiseki_gateway::nfs_ops::file_handle(there.file);
    let from = [&[0; 16][..], &words(&[0, 0, 4096])].concat();
    [(PUTFH, opaque(&handle)), (READ, from)]
}

/// `I-Acc1`: in the session that the machine made each of its users is themselves, on the
/// connections where the machine was.
#[tokio::test(flavor = "multi_thread")]
async fn users_ask_in_the_session_of_their_machine() {
    let (there, _) = there().await;
    let machine = there.authority.signed(&of_the_tenant());
    let mut stream = connect(there.nfs, machine.clone()).await;
    let mut host = context(&there, 1, "host").await;
    let mut alice = context(&there, 2, "alice").await;
    let mut carol = context(&there, 3, "carol").await;
    let session = session(&mut stream, Some(&mut host)).await;
    let read = |slot, number| {
        let [file, read] = reads(&there);
        [in_slot(&session, slot, number), file, read]
    };
    for (slot, client, want) in [(0, &mut alice, OK), (1, &mut carol, ACCES)] {
        let got = does(&mut stream, Some(client), &read(slot, 1)).await;
        assert_eq!(got.0, want);
    }
    assert_eq!(does(&mut stream, None, &read(2, 1)).await.0, ACCES);
    // The machine makes another connection. Until it says so it is not of the session, except
    // for the answer to what was asked before.
    let mut other = connect(there.nfs, machine).await;
    let got = does(&mut other, Some(&mut alice), &read(0, 2)).await.0;
    assert_eq!(got, NOT_BOUND);
    let got = does(&mut other, Some(&mut alice), &read(0, 1)).await.0;
    assert_eq!(got, OK);
    let got = does(&mut other, Some(&mut alice), &binds(&session)).await.0;
    assert_eq!(got, BADSESSION);
    let got = does(&mut other, Some(&mut host), &binds(&session)).await.0;
    assert_eq!(got, OK);
    let got = does(&mut other, Some(&mut alice), &read(0, 2)).await.0;
    assert_eq!(got, OK);
    // Whoever comes with a certificate of their own has a session of their own.
    let mut own = connect(there.nfs, there.pass_of("alice")).await;
    let got = does(&mut own, Some(&mut alice), &read(0, 3)).await.0;
    assert_eq!(got, BADSESSION);
}

/// `I-Acc1`: an answer that is kept is of whoever asked.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_hears_the_answer_to_somebody_else() {
    const FALSE_RETRY: u32 = 10_076;
    let (there, _) = there().await;
    let machine = there.authority.signed(&of_the_tenant());
    let mut stream = connect(there.nfs, machine).await;
    let mut host = context(&there, 1, "host").await;
    let mut alice = context(&there, 2, "alice").await;
    let mut carol = context(&there, 3, "carol").await;
    let session = session(&mut stream, Some(&mut host)).await;
    let [file, read] = reads(&there);
    let ops = [in_slot(&session, 0, 1), file.clone(), read];
    let hers = does(&mut stream, Some(&mut alice), &ops).await;
    assert_eq!(hers.0, OK);
    assert_eq!(does(&mut stream, Some(&mut alice), &ops).await, hers);
    // It is the same call if meanwhile the client uses more slots.
    let highest = [&session[..], &words(&[1, 0, 7, 1])].concat();
    let again = [(SEQUENCE, highest), ops[1].clone(), ops[2].clone()];
    assert_eq!(does(&mut stream, Some(&mut alice), &again).await, hers);
    let got = does(&mut stream, Some(&mut carol), &ops).await;
    assert_eq!(got.0, FALSE_RETRY);
    // Nor has another call under the same number that answer.
    let elsewhere = (READ, [&[0; 16][..], &words(&[0, 1, 4096])].concat());
    let got = [ops[0].clone(), file, elsewhere];
    let got = does(&mut stream, Some(&mut alice), &got).await;
    assert_eq!(got.0, FALSE_RETRY);
}

/// A machine has its own client and session at the data server, and its users use them.
#[tokio::test(flavor = "multi_thread")]
async fn users_ask_in_the_session_at_the_data_server() {
    let (there, _) = there().await;
    let machine = there.authority.signed(&of_the_tenant());
    let mut stream = connect(there.data, machine).await;
    let mut host = context(&there, 1, "host").await;
    let session = session(&mut stream, Some(&mut host)).await;
    // As [`read_call`] has it, after its tag, minor version and number of operations.
    let read = read_call(&there)[40 + 12..].to_vec();
    for (slot, name, want) in [(0, "alice", OK), (1, "carol", ACCES)] {
        let mut client = context(&there, 10 + u8::try_from(slot).unwrap(), name).await;
        let (sequence, arguments) = in_slot(&session, slot, 1);
        let ops = [words(&[0, 1, 3, sequence]), arguments, read.clone()];
        let got = asks_in(&mut stream, &mut client, SEALED, COMPOUND, &ops.concat()).await;
        assert_eq!(of_all(&got.results()).0, want, "{name}");
    }
    // `I-PN7`: on another connection too, once the machine has said that it is one of its own.
    let mut other = connect(there.data, there.authority.signed(&of_the_tenant())).await;
    let mut alice = context(&there, 20, "alice").await;
    let ops = [in_slot(&session, 0, 2)];
    let got = does(&mut other, Some(&mut alice), &ops).await.0;
    assert_eq!(got, NOT_BOUND);
    let got = does(&mut other, Some(&mut alice), &binds(&session)).await.0;
    assert_eq!(got, BADSESSION);
    let got = does(&mut other, Some(&mut host), &binds(&session)).await.0;
    assert_eq!(got, OK);
    assert_eq!(does(&mut other, Some(&mut alice), &ops).await.0, OK);
}

/// Two machines that have the same name are two, unless they have the same certificate.
#[tokio::test(flavor = "multi_thread")]
async fn machines_are_told_apart_by_their_certificates() {
    let (there, _) = there().await;
    let one = there.authority.signed(&of_the_tenant());
    let other = there.authority.signed(&of_the_tenant());
    let mut ids = Vec::new();
    for machine in [&one, &one, &other] {
        let mut stream = connect(there.nfs, machine.clone()).await;
        ids.push(named(&mut stream, None, b"localhost").await);
    }
    assert_eq!(ids[0], ids[1]);
    assert_ne!(ids[0], ids[2]);
    // Whom a ticket names is the same one everywhere.
    let mut ids = Vec::new();
    for (key, machine) in [(1, &one), (2, &other)] {
        let mut stream = connect(there.nfs, machine.clone()).await;
        let mut host = context(&there, key, "host").await;
        ids.push(named(&mut stream, Some(&mut host), b"localhost").await);
    }
    assert_eq!(ids[0], ids[1]);
}

/// `secinfo4`: its flavor, and with a ticket the kind of protection.
fn flavors(mut results: Reads<'_>) -> Vec<(u32, u32)> {
    let flavors = (0..results.word()).map(|_| match results.word() {
        6 => {
            let kerberos = [0x2A, 0x86, 0x48, 0x86, 0xF7, 0x12, 1, 2, 2];
            assert_eq!(results.opaque(), kerberos);
            assert_eq!(results.word(), 0);
            (6, results.word())
        }
        flavor => (flavor, 0),
    });
    let flavors = flavors.collect();
    assert_eq!(results.0, [0_u8; 0]);
    flavors
}

/// Where a tenant has a realm, a client hears that it may show tickets, after that it may
/// do without: that is what a mount takes to which nobody said how.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_hears_that_it_may_show_tickets() {
    let (with, _) = there().await;
    let without = There::new().await;
    let kerberos = vec![(1, 0), (6, 1), (6, 2), (6, 3)];
    let by_mount = [1, 390_003, 390_004, 390_005];
    for (there, want, by_mount) in [
        (&with, kerberos, &by_mount[..]),
        (&without, vec![(1, 0)], &by_mount[..1]),
    ] {
        let mut stream = connect(there.nfs, there.pass_of("alice")).await;
        let session = session(&mut stream, None).await;
        let root = || (PUTROOTFH, Vec::new());
        // The exported directory, and a file in it.
        let mut calls = 0;
        let mut asks_for = |ops: Vec<(u32, Vec<u8>)>| {
            calls += 1;
            [vec![in_slot(&session, 0, calls), root()], ops].concat()
        };
        let export = (SECINFO, opaque(b"default"));
        let lookup = (15, opaque(b"default"));
        for ops in [
            asks_for(vec![(SECINFO_NO_NAME, words(&[0]))]),
            asks_for(vec![export]),
            asks_for(vec![lookup.clone(), (SECINFO, opaque(b"there"))]),
        ] {
            let (status, got) = does(&mut stream, None, &ops).await;
            assert_eq!(status, OK, "{ops:?}");
            // What is before it: 44 bytes of SEQUENCE and 8 of each of the others.
            let of_others = 44 + 8 * (ops.len() - 2) + 8;
            assert_eq!(flavors(Reads(&got[of_others..])), want);
        }
        // It takes the handle with it.
        let ops = asks_for(vec![(SECINFO_NO_NAME, words(&[0])), (10, Vec::new())]);
        assert_eq!(does(&mut stream, None, &ops).await.0, 10_020);
        let ops = asks_for(vec![lookup.clone(), (SECINFO, opaque(b"not"))]);
        assert_eq!(does(&mut stream, None, &ops).await.0, NOENT);
        // MOUNT says it in the clear, too.
        let mut plain = TcpStream::connect(there.nfs).await.unwrap();
        let mount = call(AUTH_SYS, MOUNT, 3, 1, &opaque(b"/default"));
        send(&mut plain, &mount).await;
        let in_the_clear = answer(&mut plain).await.unwrap();
        for got in [in_the_clear, asks(&mut stream, &mount).await] {
            let mut r = Reads(&got[20..]);
            assert_eq!(r.word(), OK);
            r.opaque();
            let flavors: Vec<_> = (0..r.word()).map(|_| r.word()).collect();
            assert_eq!(flavors, by_mount);
        }
    }
    // Whoever may not know that something is there does not hear it here.
    let mut stream = connect(with.nfs, with.pass_of("carol")).await;
    let session = session(&mut stream, None).await;
    for (number, name) in [(1, "there"), (2, "not")] {
        let ops = [
            in_slot(&session, 0, number),
            (PUTROOTFH, Vec::new()),
            (15, opaque(b"default")),
            (SECINFO, opaque(name.as_bytes())),
        ];
        let got = does(&mut stream, None, &ops).await.0;
        assert_eq!(got, ACCES, "{name}");
    }
}

/// A mount with `sec=krb5` that does not find it in the list fails for good, so a node that
/// cannot tell whether the tenant has a realm does not say that it has none.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_cannot_tell_does_not_say_that_there_is_no_realm() {
    let (there, realm) = there().await;
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    let session = session(&mut stream, None).await;
    for (number, now, want) in [
        (1, Err(NoPass::Unavailable), DELAY),
        (2, Err(NoPass::Over), OK),
        (3, Ok(()), OK),
    ] {
        realm.says(now);
        let ops = [
            in_slot(&session, 0, number),
            (PUTROOTFH, Vec::new()),
            (SECINFO_NO_NAME, words(&[0])),
        ];
        assert_eq!(does(&mut stream, None, &ops).await.0, want);
    }
    realm.says(Err(NoPass::Unavailable));
    let mount = call(AUTH_SYS, MOUNT, 3, 1, &opaque(b"/default"));
    let mut clear = TcpStream::connect(there.nfs).await.unwrap();
    send(&mut clear, &mount).await;
    let in_the_clear = answer(&mut clear).await.unwrap();
    for got in [in_the_clear, asks(&mut stream, &mount).await] {
        let mut r = Reads(&got[20..]);
        assert_eq!(r.word(), OK);
        r.opaque();
        assert_eq!(r.word(), 4, "a list with tickets in it");
    }
}
