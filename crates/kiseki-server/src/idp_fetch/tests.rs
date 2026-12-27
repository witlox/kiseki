use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::*;

/// An identity provider on this machine, which answers what a test has it answer.
pub(crate) struct Idp {
    /// `https://localhost:<port>`.
    pub issuer: String,
    /// The certificate authority that vouches for it.
    pub ca: String,
    /// The whole answer for each path. What is not in it is not found.
    pub answers: Arc<Mutex<HashMap<String, String>>>,
    /// What it was asked for.
    pub asked: Arc<Mutex<Vec<String>>>,
}

const ABOUT: &str = "/.well-known/openid-configuration";

pub(crate) fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
}

impl Idp {
    pub(crate) async fn start() -> Self {
        use tokio_rustls::rustls::{pki_types::PrivateKeyDer, ServerConfig};
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
        let key = PrivateKeyDer::try_from(made.signing_key.serialize_der()).unwrap();
        let config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![made.cert.der().clone()], key)
            .unwrap();
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("localhost:0").await.unwrap();
        let issuer = format!(
            "https://localhost:{}",
            listener.local_addr().unwrap().port()
        );
        let idp = Self {
            issuer,
            ca: made.cert.pem(),
            answers: Arc::default(),
            asked: Arc::default(),
        };
        let (answers, asked) = (Arc::clone(&idp.answers), Arc::clone(&idp.asked));
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let (tls, answers, asked) = (tls.clone(), Arc::clone(&answers), Arc::clone(&asked));
                tokio::spawn(async move {
                    // Whoever does not trust the certificate leaves here.
                    let Ok(mut conn) = tls.accept(tcp).await else {
                        return;
                    };
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        match conn.read_u8().await {
                            Ok(byte) => request.push(byte),
                            Err(_) => return,
                        }
                    }
                    let request = String::from_utf8(request).unwrap();
                    let path = request.split(' ').nth(1).unwrap().to_owned();
                    let answer = answers.lock().unwrap().get(&path).cloned();
                    asked.lock().unwrap().push(path);
                    let none = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n";
                    let answer = answer.as_deref().unwrap_or(none);
                    let _ = conn.write_all(answer.as_bytes()).await;
                    // It answers one request on a connection and does not say so: another
                    // one that comes on it is lost.
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let _ = conn.shutdown().await;
                });
            }
        });
        idp.describes(&idp.issuer, &format!("{}/keys", idp.issuer));
        idp
    }

    fn describes(&self, issuer: &str, keys: &str) {
        let about = serde_json::json!({"issuer": issuer, "jwks_uri": keys});
        self.answers(ABOUT, ok(&about.to_string()));
    }

    pub(crate) fn answers(&self, path: &str, answer: String) {
        self.answers.lock().unwrap().insert(path.into(), answer);
    }

    /// Has it publish `keys`, each an id and a point on P-256.
    pub(crate) fn publishes(&self, keys: &[(&str, &[u8])]) {
        use base64::prelude::{Engine as _, BASE64_URL_SAFE_NO_PAD as TEXT};
        let keys = keys.iter().map(|(id, point)| {
            let (x, y) = (TEXT.encode(&point[1..33]), TEXT.encode(&point[33..]));
            serde_json::json!({"kid": id, "kty": "EC", "crv": "P-256", "x": x, "y": y})
        });
        let set = serde_json::json!({"keys": keys.collect::<Vec<_>>()});
        self.answers("/keys", ok(&set.to_string()));
    }

    pub(crate) fn host(&self) -> &str {
        self.issuer.strip_prefix("https://").unwrap()
    }

    /// Fetches from it and from nowhere else.
    pub(crate) fn fetcher(&self) -> Fetcher {
        let hosts = Hosts::parse(self.host()).unwrap();
        Fetcher::new(hosts, Some(self.ca.as_bytes())).unwrap()
    }
}

fn point() -> Vec<u8> {
    use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair as _, ECDSA_P256_SHA256_FIXED_SIGNING};
    let key = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap();
    key.public_key().as_ref().to_vec()
}

#[tokio::test]
async fn the_keys_that_a_provider_publishes_are_fetched() {
    let idp = Idp::start().await;
    let point = point();
    idp.publishes(&[("one", &point)]);
    let keys = idp.fetcher().keys(&idp.issuer).await.unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].id, "one");
    assert_eq!(*idp.asked.lock().unwrap(), [ABOUT, "/keys"]);
    // On an admin's machine nothing has to be permitted.
    let any = Fetcher::new(Hosts::Any, Some(idp.ca.as_bytes())).unwrap();
    assert_eq!(any.keys(&idp.issuer).await.unwrap(), keys);
}

/// A tenant names the address, so the operator says which ones the cluster's network
/// may be asked for, and neither the provider nor a redirect leads anywhere else.
#[tokio::test]
async fn nothing_is_fetched_from_a_host_that_is_not_permitted() {
    let (idp, other) = (Idp::start().await, Idp::start().await);
    let point = point();
    idp.publishes(&[("one", &point)]);
    other.publishes(&[("one", &point)]);
    let both = idp.ca.clone() + &other.ca;
    let fetcher = Fetcher::new(Hosts::parse(idp.host()).unwrap(), Some(both.as_bytes())).unwrap();
    let not = Err(NotFetched::NotPermitted);
    assert_eq!(fetcher.keys(&other.issuer).await, not);
    // The same name with another port is another host.
    assert_eq!(fetcher.keys("https://localhost").await, not);
    idp.describes(&idp.issuer, &format!("{}/keys", other.issuer));
    assert_eq!(fetcher.keys(&idp.issuer).await, not);
    let plain = format!("http://{}/keys", idp.host());
    idp.describes(&idp.issuer, &plain);
    assert_eq!(fetcher.keys(&idp.issuer).await, Err(NotFetched::Address));
    let moved = format!(
        "HTTP/1.1 302 Found\r\nlocation: {}/keys\r\ncontent-length: 0\r\n\r\n",
        other.issuer
    );
    idp.answers(ABOUT, moved);
    assert_eq!(
        fetcher.keys(&idp.issuer).await,
        Err(NotFetched::Status(302))
    );
    assert_eq!(*other.asked.lock().unwrap(), Vec::<String>::new());
    let none = Fetcher::new(Hosts::parse(" , ").unwrap(), None).unwrap();
    assert!(!none.permits("https://localhost"));
    assert!(fetcher.permits(&idp.issuer) && !fetcher.permits(&other.issuer));
    assert_eq!(none.keys("https://localhost").await, not);
}

#[tokio::test]
async fn an_answer_that_is_not_the_providers_own_is_none() {
    let idp = Idp::start().await;
    let fetcher = idp.fetcher();
    // Nobody knows who that is.
    let stranger = Fetcher::new(Hosts::parse(idp.host()).unwrap(), None).unwrap();
    let why = stranger.keys(&idp.issuer).await.unwrap_err();
    assert!(matches!(why, NotFetched::NoAnswer(_)), "{why}");
    assert!(!why.to_string().contains("localhost"), "{why}");
    assert_eq!(
        fetcher.keys(&idp.issuer).await,
        Err(NotFetched::Status(404))
    );
    for none in [
        "",
        "<html>",
        r#"{"keys": []}"#,
        r#"{"keys": [{"kty": "oct"}]}"#,
    ] {
        idp.answers("/keys", ok(none));
        let got = fetcher.keys(&idp.issuer).await;
        assert!(matches!(got, Err(NotFetched::Keys(_))), "{none}: {got:?}");
    }
    idp.answers("/keys", ok(&" ".repeat(MAX_ANSWER + 1)));
    assert_eq!(fetcher.keys(&idp.issuer).await, Err(NotFetched::TooLong));
    let other = format!("{}/other", idp.issuer);
    idp.describes(&other, &format!("{}/keys", idp.issuer));
    assert_eq!(
        fetcher.keys(&idp.issuer).await,
        Err(NotFetched::OtherIssuer)
    );
    idp.answers(ABOUT, ok("{}"));
    assert_eq!(
        fetcher.keys(&idp.issuer).await,
        Err(NotFetched::Description)
    );
}

/// What an operator wrote and nobody can read is no reason to fetch from anywhere, or from
/// nowhere without a word.
#[tokio::test]
async fn a_server_says_what_is_wrong_with_its_settings() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ca.pem");
    let read = |hosts: &str| Fetcher::from_config(hosts, Some(&file)).map(|f| f.is_some());
    assert_eq!(
        read(""),
        Ok(false),
        "nothing is fetched, so nothing is read"
    );
    assert!(read("https://idp")
        .unwrap_err()
        .contains("KISEKI_IDP_FETCH_HOSTS"));
    assert!(read("idp").unwrap_err().contains("KISEKI_IDP_FETCH_CA"));
    std::fs::write(&file, "no certificate").unwrap();
    assert!(read("idp").unwrap_err().contains("KISEKI_IDP_FETCH_CA"));
    std::fs::write(&file, Idp::start().await.ca).unwrap();
    assert_eq!(read("idp"), Ok(true));
}

#[test]
fn a_list_of_hosts_names_hosts_only() {
    let some = Hosts::parse("idp.example, LOGIN.example:8443,[::1]").unwrap();
    let hosts = [
        ("idp.example", 443),
        ("login.example", 8443),
        ("[::1]", 443),
    ];
    let hosts = hosts.map(|(name, port)| (name.to_owned(), port));
    assert_eq!(some, Hosts::These(hosts.to_vec()));
    for wrong in [
        "https://idp.example",
        "a/b",
        "a/",
        "u@a",
        "a?b",
        "a b",
        "*.example",
        "a:0x",
    ] {
        assert_eq!(Hosts::parse(wrong), Err(wrong.to_owned()));
    }
}

/// A host that takes questions and answers none has so many at a time. Others do not wait
/// for it.
#[tokio::test]
async fn a_host_that_does_not_answer_holds_up_nobody_else() {
    let silent = tokio::net::TcpListener::bind("localhost:0").await.unwrap();
    let host = format!("localhost:{}", silent.local_addr().unwrap().port());
    let idp = Idp::start().await;
    idp.answers("/keys", ok("a key set"));
    let hosts = Hosts::parse(&format!("{host},{}", idp.host())).unwrap();
    let fetcher = Arc::new(Fetcher::new(hosts, Some(idp.ca.as_bytes())).unwrap());
    let issuer = format!("https://{host}");
    let waiting: Vec<_> = (0..3 * AT_A_HOST)
        .map(|_| {
            let (fetcher, issuer) = (Arc::clone(&fetcher), issuer.clone());
            tokio::spawn(async move { fetcher.key_set(&issuer).await })
        })
        .collect();
    let mut open = Vec::new();
    let soon = std::time::Duration::from_secs(1);
    while let Ok(conn) = tokio::time::timeout(soon, silent.accept()).await {
        open.push(conn.unwrap());
    }
    assert_eq!(open.len(), AT_A_HOST);
    let other = tokio::time::timeout(soon, fetcher.key_set(&idp.issuer)).await;
    assert_eq!(other.unwrap().unwrap(), "a key set");
    waiting.iter().for_each(tokio::task::JoinHandle::abort);
}
