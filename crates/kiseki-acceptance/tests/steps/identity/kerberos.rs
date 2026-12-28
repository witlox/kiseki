//! ADR-059 D3, step 9: several users of one machine, each with a Kerberos ticket. The KDC and
//! the client's end of `RPCSEC_GSS` are made here, as RFC 4120, RFC 4121 and RFC 2203 have it;
//! what NFS asks comes from our own client, through a port of this machine that adds the ticket.

use kiseki_keymanager::kerberos::testing::{keytab, principal, service_key, Client, Request};
use kiseki_keymanager::kerberos::{Etype, ServiceKey};

use super::nfs::{answers, machine, refused, Asks, MAY_ADD};
use super::*;
use crate::steps::client_mount::OWNER;
use crate::steps::s3_keys::S3Keys;

const REALM: &str = "EXAMPLE.ORG";
/// `rpc_gss_svc_privacy`: the arguments and results are sealed.
const SEALED: u32 = 3;
const RPCSEC_GSS: u32 = 6;

/// The KDC of the tenant's realm, with the key of the cluster's NFS service.
pub(super) struct Kdc(ServiceKey);

impl Kdc {
    fn new() -> Self {
        let service = principal("nfs/files.example.org", REALM);
        Self(service_key(&service, 1, Etype::Aes256Sha384))
    }

    /// What `who` gets who logs in now.
    fn login(&self, who: &str) -> Login {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.expect("a time").as_secs();
        let mut request = Request::new(&principal(who, REALM), Etype::Aes256Sha384, now);
        request.logged_in = now;
        request.begins = Some(now);
        Login {
            ticket: request.ticket(&self.0),
            service: self.0.clone(),
            request,
        }
    }
}

/// Somebody who is logged in, and their ticket for NFS.
#[derive(Clone)]
pub(super) struct Login {
    request: Request,
    service: ServiceKey,
    ticket: Vec<u8>,
}

/// A context with a node.
pub(super) struct Context {
    with: Client,
    handle: Vec<u8>,
    number: u32,
}

fn words(all: &[u32]) -> Vec<u8> {
    all.iter().flat_map(|word| word.to_be_bytes()).collect()
}

fn opaque(bytes: &[u8]) -> Vec<u8> {
    let length = u32::try_from(bytes.len()).expect("short");
    let padding = vec![0; (4 - bytes.len() % 4) % 4];
    [&length.to_be_bytes()[..], bytes, &padding].concat()
}

/// Reads what RPC says.
struct Reads<'a>(&'a [u8]);

impl<'a> Reads<'a> {
    fn take(&mut self, length: usize) -> &'a [u8] {
        let (taken, rest) = self.0.split_at(length);
        self.0 = rest;
        taken
    }

    fn word(&mut self) -> u32 {
        u32::from_be_bytes(self.take(4).try_into().expect("four bytes"))
    }

    fn opaque(&mut self) -> &'a [u8] {
        let length = self.word() as usize;
        let bytes = self.take(length);
        self.take((4 - length % 4) % 4);
        bytes
    }
}

/// The next message of `stream`.
pub(super) async fn message<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
) -> std::io::Result<Vec<u8>> {
    let mut all = Vec::new();
    loop {
        let head = stream.read_u32().await?;
        let from = all.len();
        all.resize(from + (head & 0x7fff_ffff) as usize, 0);
        stream.read_exact(&mut all[from..]).await?;
        if head & 0x8000_0000 != 0 {
            return Ok(all);
        }
    }
}

pub(super) async fn send<S: tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
    message: &[u8],
) -> std::io::Result<()> {
    let head = 0x8000_0000 | u32::try_from(message.len()).expect("short");
    stream
        .write_all(&[&head.to_be_bytes()[..], message].concat())
        .await
}

fn credential([what, number, service]: [u32; 3], handle: &[u8]) -> Vec<u8> {
    let body = [words(&[1, what, number, service]), opaque(handle)].concat();
    [words(&[RPCSEC_GSS]), opaque(&body)].concat()
}

impl Login {
    /// A context at `port` of this machine, made in the clear as `rpc.gssd` does it.
    pub(super) async fn context(&self, port: u16) -> std::io::Result<Context> {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        // Each context has a request of its own, with the same ticket.
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let mut request = self.request.clone();
        request.at = now.expect("a time").as_secs();
        request.mutual(false);
        let token = request.with_ticket(&self.service, &self.ticket);
        let init = [
            words(&[1, 0, 2, 100_003, 4, 0]),
            credential([1, 0, SEALED], &[]),
            words(&[0, 0]),
            opaque(&token),
        ];
        send(&mut stream, &init.concat()).await?;
        let answer = message(&mut stream).await?;
        let mut r = Reads(&answer);
        let no = |why: String| std::io::Error::other(format!("no context: {why}"));
        let accepted = [r.word(), r.word(), r.word()];
        if accepted != [1, 1, 0] {
            return Err(no(format!("{accepted:?}")));
        }
        let (_flavor, signature) = (r.word(), r.opaque());
        assert_eq!(r.word(), 0, "SUCCESS");
        let handle = r.opaque().to_vec();
        let (major, minor, window) = (r.word(), r.word(), r.word());
        if major != 0 {
            return Err(no(format!("{major:#x}, {minor:#x}")));
        }
        let with = request.unanswered();
        assert!(with.verify(&window.to_be_bytes(), signature));
        Ok(Context {
            with,
            handle,
            number: 0,
        })
    }
}

impl Context {
    /// `call` as it is in the context, with its arguments sealed.
    pub(super) fn wrapped(&mut self, call: &[u8]) -> Vec<u8> {
        let mut r = Reads(call);
        // The xid, CALL, RPC 2, the program, its version, and the procedure.
        let header = r.take(24);
        for _ in ["credential", "verifier"] {
            r.word();
            r.opaque();
        }
        self.number += 1;
        let says = credential([0, self.number, SEALED], &self.handle);
        let header = [header, &says].concat();
        let body = [&self.number.to_be_bytes(), r.0].concat();
        let signature = opaque(&self.with.sign(&header));
        let sealed = opaque(&self.with.seal(&body));
        [header, words(&[RPCSEC_GSS]), signature, sealed].concat()
    }

    /// `answer` as somebody hears it who knows nothing of the context.
    pub(super) fn plain(&self, answer: &[u8]) -> Vec<u8> {
        let mut r = Reads(answer);
        let xid = r.word();
        if [r.word(), r.word()] != [1, 0] {
            return answer.to_vec();
        }
        assert_eq!(r.word(), RPCSEC_GSS);
        let number = self.number.to_be_bytes();
        assert!(self.with.verify(&number, r.opaque()), "the node signs it");
        let how = r.word();
        let results = if how == 0 {
            let results = self.with.open(r.opaque()).expect("sealed by the node");
            assert_eq!(results[..4], number);
            results[4..].to_vec()
        } else {
            r.0.to_vec()
        };
        [words(&[xid, 1, 0, 0, 0, how]), results].concat()
    }
}

#[when(
    "the identity provider of the tenant that NFS serves has a Kerberos realm, and people may add files"
)]
async fn when_there_is_a_realm(w: &mut KisekiWorld) {
    w.s3_keys = S3Keys::about(&OWNER.to_string(), "default");
    let (signer, kdc) = (Signer::new(), Kdc::new());
    let file = rights_file(&signer.key_set());
    let keys = file.path().to_str().expect("a path");
    let set = ["set", PROVIDER, "--audience", "kiseki", "--keys", keys];
    identity_provider(w, &[&set[..], &["--realm", REALM]].concat());
    let file = tempfile::NamedTempFile::new().expect("a file");
    std::fs::write(file.path(), keytab(std::slice::from_ref(&kdc.0))).expect("written");
    let path = file.path().to_str().expect("a path");
    identity_provider(w, &["keytab", PROVIDER, path]);
    set_rights(w, MAY_ADD);
    w.people.provider = Some(signer);
    w.people.kdc = Some(kdc);
}

#[then("within 60 seconds Alice and Bob each make a file over NFS from one machine, with a ticket")]
async fn then_two_files_with_tickets(w: &mut KisekiWorld) {
    let until = Instant::now() + COUNTS;
    let machine = machine(w);
    let mut logins = Vec::new();
    for (who, node) in HERS_AND_HIS {
        let login = w.people.kdc.as_ref().expect("a KDC").login(who);
        let asks = Asks::with(w, machine.path(), &login);
        while let Err(why) = asks.writes(node, who).await {
            assert!(Instant::now() < until, "{who}: {why}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        logins.push(login);
    }
    w.people.logins = logins;
    w.people.nfs = vec![machine];
}

#[then("each reads their own with it at every node, and is refused the other's")]
async fn then_each_reads_their_own(w: &mut KisekiWorld) {
    let machine = w.people.nfs[0].path();
    let [hers, his] = &w.people.logins[..] else {
        panic!("two logins")
    };
    for node in NODES {
        for (login, own, other) in [(hers, "alice", "bob"), (his, "bob", "alice")] {
            let asks = Asks::with(w, machine, login);
            let got = asks.reads(node, own).await;
            assert_eq!(got.as_deref(), Ok(own), "I-Acc1: node {node}");
            let got = asks.reads(node, other).await;
            assert!(
                refused(&got),
                "I-Acc2: node {node}: {own} reads {other}: {got:?}"
            );
        }
    }
}

#[then("with a certificate from a token Alice is the same person")]
async fn then_she_is_the_same(w: &mut KisekiWorld) {
    let token = w
        .people
        .provider
        .as_ref()
        .expect("a provider")
        .token("alice");
    let hers = super::nfs::certificate_from(w, &token).await.expect("made");
    let asks = Asks::of(w, hers.path());
    assert_eq!(asks.reads(2, "alice").await.as_deref(), Ok("alice"));
    assert!(refused(&asks.reads(2, "bob").await), "I-Acc2");
}

#[then("every node's data server takes her ticket too")]
async fn then_data_servers_take_it(w: &mut KisekiWorld) {
    for node in NODES {
        let port = cluster(w).node(node).ports.ds_tcp;
        let ticket = Some(&w.people.logins[0]);
        let taken = answers(w, port, w.people.nfs[0].path(), ticket).await;
        assert!(taken, "I-PN7: node {node}");
    }
}

#[then("within 60 seconds no NFS server takes her ticket, and all take one from a new login")]
async fn then_the_old_login_is_over(w: &mut KisekiWorld) {
    // What was issued up to 5 s after the end is ended with it.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let until = Instant::now() + COUNTS;
    let new = w.people.kdc.as_ref().expect("a KDC").login("alice");
    let (machine, old) = (w.people.nfs[0].path(), &w.people.logins[0]);
    for node in NODES {
        let ports = &cluster(w).node(node).ports;
        for port in [ports.nfs_tcp, ports.ds_tcp] {
            while answers(w, port, machine, Some(old)).await {
                assert!(Instant::now() < until, "I-Acc9: node {node} at {port}");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let taken = answers(w, port, machine, Some(&new)).await;
            assert!(taken, "node {node} at {port}");
        }
        let got = Asks::with(w, machine, &new).reads(node, "alice").await;
        assert_eq!(got.as_deref(), Ok("alice"), "node {node}");
        assert!(Asks::with(w, machine, old)
            .reads(node, "alice")
            .await
            .is_err());
    }
}
