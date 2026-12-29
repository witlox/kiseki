//! ADR-059 D3: over NFS a client is whom the pass in its certificate names. It is asked at each
//! call, and a connection whose certificate is over ends in order.
#![cfg(feature = "native")]
#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;
#[path = "common/nfs_door.rs"]
mod nfs_door;
#[path = "common/tls.rs"]
mod tls_client;

use kiseki_common::ids::{CompositionId, OrgId};
use kiseki_gateway::nfs_pass::{NfsTls, NoPass, NoPasses, Passes};
use kiseki_gateway::nfs_xdr::XdrWriter;
use kiseki_transport::nfs_pass::NFS_PASS;
use lists::person;
use nfs_door::*;
use rustls::pki_types::ServerName;
use tls_client::{answer, call, certificate, done, of_the_tenant, send, words};
use tls_client::{AUTH_SYS, NFS, TENANT};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

/// `I-Acc1`: what is asked with a pass is asked by whom it names, by the metadata server and
/// by the data server. The certificate of a machine of the tenant names nobody.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_is_whom_its_pass_names() {
    let there = There::new().await;
    let machine = there.authority.signed(&of_the_tenant());
    let clients = [
        ("alice", there.pass_of("alice"), OK),
        ("carol", there.pass_of("carol"), ACCES),
        ("machine", machine, ACCES),
    ];
    for (name, client, want) in clients {
        let mut stream = connect(there.nfs, client.clone()).await;
        assert_eq!(create(&mut stream, name).await, want, "{name}");
        assert_eq!(there.is_there(name).await, want == OK, "{name}");
        let mut stream = connect(there.data, client).await;
        assert_eq!(read(&there, &mut stream).await, want, "{name}");
    }
}

/// `I-Acc7`: over `NFSv3` a client's own files are shown to it as its own, by the number of
/// the first user who is not root, and what is another identity's never is.
#[tokio::test(flavor = "multi_thread")]
async fn a_clients_own_files_have_its_users_number() {
    const NOBODY: u32 = 65534;
    const PERM: u32 = 1;
    let there = There::new().await;
    let handle = |file: CompositionId| {
        let mut w = XdrWriter::new();
        w.write_opaque(&kiseki_gateway::nfs_ops::file_handle(file));
        w.into_bytes()
    };
    let bobs = lists::write(&there.gw, &person("bob"), "bobs", None).await;
    let (own, bobs) = (handle(there.file), handle(bobs.unwrap()));
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    let users = [
        (0, &own, 0),
        (1000, &own, 1000),
        (1000, &bobs, NOBODY),
        (0, &own, 1000),
        (2000, &own, 1000),
        (0, &bobs, NOBODY),
    ];
    for (uid, file, shown) in users {
        let got = asks(&mut stream, &by_user(uid, 1, file)).await;
        // After the status: type, mode, nlink, uid.
        assert_eq!(got[20..24], words(&[OK]), "{uid}");
        assert_eq!(got[36..40], words(&[shown]), "{uid}");
    }
    // To "give" it to whom it is shown as changes nothing, so it is no error.
    for (uid, want) in [(1000, OK), (0, PERM), (NOBODY, PERM)] {
        let owner = words(&[0, 1, uid, 0, 0, 0, 0, 0]);
        let asked = by_user(1000, 2, &[own.clone(), owner].concat());
        assert_eq!(asks(&mut stream, &asked).await[20..24], words(&[want]));
    }
}

/// `I-Acc9`: a pass that does not count any more does nothing more. The client has the time
/// not to come again at once, and hears an end, and no error.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_that_is_over_does_nothing_more() {
    let there = There::new().await;
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "before").await, OK);
    there.counts(Err(NoPass::Over));
    let root = [0; 32];
    send(&mut stream, &creates(&root, "after")).await;
    // One that comes with it is over at once, and is not asked anything.
    let mut new = connect(there.data, there.pass_of("alice")).await;
    let (old, new) = tokio::join!(ends(&mut stream), ends(&mut new));
    for took in [old, new] {
        assert!((SOON..Duration::from_secs(8)).contains(&took), "{took:?}");
    }
    assert!(there.is_there("before").await && !there.is_there("after").await);
}

/// Without word from the control plane or the keyserver a call waits, and the connection is
/// not to blame.
#[tokio::test(flavor = "multi_thread")]
async fn who_cannot_be_judged_now_asks_later() {
    let there = There::new().await;
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "before").await, OK);
    there.counts(Err(NoPass::Unavailable));
    assert_eq!(create(&mut stream, "during").await, JUKEBOX);
    // An operation has its place in the answer.
    let rootfh = words(&[0, 1, 1, 24]);
    let got = asks(&mut stream, &call(AUTH_SYS, NFS, 4, 1, &rootfh)).await;
    assert_eq!(got[20..], words(&[DELAY, 0, 1, 24, DELAY]));
    assert!(!there.is_there("during").await);
    let mut data = connect(there.data, there.pass_of("alice")).await;
    assert_eq!(read(&there, &mut data).await, DELAY);
    assert_eq!(asks(&mut stream, &call(0, NFS, 4, 0, &[])).await, done());
    there.counts(Ok(seconds() + 3600));
    assert_eq!(create(&mut stream, "after").await, OK);
    assert_eq!(read(&there, &mut data).await, OK);
}

/// In the last minute of a pass the connection ends while nothing is asked, so that the next
/// one shows the one that came after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_ends_before_its_pass() {
    let there = There::new().await;
    there.counts(Ok(seconds() + 62));
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "before").await, OK);
    assert!(ends(&mut stream).await < SOON);
    // One that comes in that minute has it.
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "after").await, OK);
    let quiet = tokio::time::timeout(Duration::from_secs(2), answer(&mut stream));
    assert!(quiet.await.is_err());
    assert_eq!(create(&mut stream, "still").await, OK);
}

/// Whatever is asked, or nothing: a connection is not there any more after its pass.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_goes_on_after_a_pass() {
    let there = There::new().await;
    let null = call(0, NFS, 3, 0, &[]);
    for asks_on in [false, true] {
        there.counts(Ok(seconds() + 3));
        let mut stream = connect(there.nfs, there.pass_of("alice")).await;
        assert_eq!(asks(&mut stream, &null).await, done());
        let begin = Instant::now();
        while asks_on && begin.elapsed() < Duration::from_secs(9) {
            send(&mut stream, &null).await;
            if answer(&mut stream).await.is_none() {
                break;
            }
        }
        let mut rest = Vec::new();
        let rest = stream.read_to_end(&mut rest);
        let rest = tokio::time::timeout(Duration::from_secs(9), rest).await;
        assert_eq!(rest.unwrap().unwrap(), 0);
        let took = begin.elapsed().as_secs();
        assert!((1..9).contains(&took), "{asks_on}: {took}");
    }
}

/// Anybody can come as far as to be judged: so many of an address are looked at together, and
/// so many refused ones wait. Others of the address are served all the same.
#[tokio::test(flavor = "multi_thread")]
async fn strangers_hold_so_many_connections_and_no_more() {
    const PLACES: usize = 64;
    let there = There::new().await;
    let stranger = there.pass_of("stranger");
    let mut waits = Vec::new();
    for _ in 0..PLACES {
        waits.push(connect(there.nfs, stranger.clone()).await);
    }
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "alice").await, OK);
    // Further strangers do not wait.
    for _ in 0..4 {
        let mut stream = connect(there.nfs, stranger.clone()).await;
        assert!(ends(&mut stream).await < Duration::from_secs(1));
    }
    for stream in &mut waits {
        assert!(ends(stream).await < SOON * 2);
    }

    // Nobody can be judged. What is open already is told so.
    there.counts(Err(NoPass::Unavailable));
    let mut unjudged = Vec::new();
    for _ in 0..PLACES {
        unjudged.push(connect(there.nfs, there.pass_of("alice")).await);
    }
    assert_eq!(create(&mut stream, "alice").await, JUKEBOX);
    let further = TcpStream::connect(there.nfs).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(there.pass_of("alice")));
    let further = tokio::time::timeout(Duration::from_secs(9), tls.connect(name, further)).await;
    assert!(further.unwrap().is_err(), "it has found a place");
    // They have one until they are judged.
    there.counts(Ok(seconds() + 3600));
    for (n, stream) in unjudged.iter_mut().enumerate() {
        assert_eq!(create(stream, &format!("later-{n}")).await, OK);
    }
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "last").await, OK);
}

/// What still arrives after the end was said does not break the connection off: an answer
/// could be lost to that.
#[tokio::test(flavor = "multi_thread")]
async fn what_arrives_after_the_end_is_read() {
    let there = There::new().await;
    there.counts(Ok(seconds() + 62));
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "before").await, OK);
    ends(&mut stream).await;
    for _ in 0..4 {
        send(&mut stream, &creates(&[0; 32], "after")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A certificate is of no use to whoever has read it, without its key.
#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_without_its_key_is_nobodys() {
    let there = There::new().await;
    let certificate = certificate(&[&format!("{NFS_PASS}alice")]);
    let (own, stolen) = (rcgen::KeyPair::generate(), rcgen::KeyPair::generate());
    let (own, stolen) = (own.unwrap(), stolen.unwrap());
    let certificate = certificate.self_signed(&own).unwrap();
    for (key, want) in [(&own, Some(OK)), (&stolen, None)] {
        let key = rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap();
        let key = rustls::crypto::aws_lc_rs::sign::any_supported_type(&key).unwrap();
        // The client's own library does not look whether they belong together.
        let shown = rustls::sign::CertifiedKey::new(vec![certificate.der().clone()], key);
        let mut client = there.pass_of("alice");
        client.client_auth_cert_resolver = Arc::new(rustls::sign::SingleCertAndKey::from(shown));
        let mut stream = connect(there.nfs, client).await;
        // The server may have hung up before the call is out.
        let mut message = 0x8000_0028_u32.to_be_bytes().to_vec();
        message.extend(call(0, NFS, 3, 0, &[]));
        let sent = stream.write_all(&message).await;
        assert!(sent.is_ok() || want.is_none(), "{sent:?}");
        assert_eq!(answer(&mut stream).await.is_some(), want.is_some());
    }
}

/// The certificate of a machine counts no longer than it says.
#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_is_over_when_it_says() {
    let there = There::new().await;
    let mut certificate = of_the_tenant();
    let until = SystemTime::now() + Duration::from_secs(2);
    certificate.not_after = until.into();
    let mut stream = connect(there.nfs, there.authority.signed(&certificate)).await;
    assert_eq!(create(&mut stream, "machine").await, ACCES);
    assert!(ends(&mut stream).await < SOON);
    // One that is over is refused in the handshake.
    let mut stream = connect(there.nfs, there.authority.signed(&certificate)).await;
    assert!(stream.read_u8().await.is_err());
}

/// A pass that is not one, or of another tenant, or on a node that knows no providers, is
/// never served as somebody without a name.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_that_does_not_count_is_not_overlooked() {
    let there = There::new().await;
    let pass = format!("{NFS_PASS}alice");
    let tenant = format!("spiffe://kiseki/tenant/{}", TENANT.0);
    // The handshake refuses these. With TLS 1.3 a client hears of it when it reads.
    let own = |uris: &[&str]| there.authority.own(&certificate(uris));
    for client in [
        there.authority.signed(&certificate(&[&pass, &tenant])),
        own(&[&pass, &pass]),
        own(&["kiseki:nfs:v2:alice"]),
        own(&[&tenant]),
        own(&[]),
    ] {
        for address in [there.nfs, there.data] {
            let mut stream = connect(address, client.clone()).await;
            assert!(stream.read_u8().await.is_err());
        }
    }
    let config = Arc::clone(&there.authority.server);
    let other = OrgId(uuid::Uuid::from_u128(8));
    let elsewhere = Names {
        now: Mutex::new(Ok(seconds() + 3600)),
        tenant: other,
    };
    let judges: [Arc<dyn Passes>; 2] = [Arc::new(NoPasses), Arc::new(elsewhere)];
    for passes in judges {
        let config = Arc::clone(&config);
        let (nfs, _) = serve(
            &there.gw,
            NfsTls {
                config,
                passes,
                gss: None,
            },
        );
        let mut stream = connect(nfs, there.pass_of("alice")).await;
        send(&mut stream, &creates(&[0; 32], "alice")).await;
        assert!(ends(&mut stream).await > SOON);
    }
}
