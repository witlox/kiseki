//! Answers as the Transit engine of a Vault does, for tests: here, and in `kiseki-acceptance`,
//! which reads this file too. It only remembers what it wrapped.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio_rustls::rustls;

/// What a test sets and sees.
#[derive(Default)]
pub struct State {
    /// Keys by name, each with whether it heeds associated data.
    pub keys: HashMap<String, bool>,
    /// Roles that a node may log in as.
    pub roles: HashSet<String>,
    /// Takes questions and answers none.
    pub is_silent: bool,
    /// Answers this to everything.
    pub answers: Option<(u16, String)>,
    /// For how long a token is good.
    pub lease_s: u64,
    /// Each question, as `encrypt/<key>`, `decrypt/<key>` or `login/<role>`.
    pub asked: Vec<String>,
    /// The namespaces that were named.
    pub namespaces: HashSet<String>,
    tokens: HashSet<String>,
    wrapped: HashMap<String, (String, String, String)>,
}

/// One on this machine.
pub struct FakeVault {
    /// `https://localhost:<port>`.
    pub address: String,
    state: Arc<Mutex<State>>,
}

fn read_http(head: &str, name: &str) -> String {
    let line = head.lines().filter_map(|line| line.split_once(':'));
    let mut line = line.filter(|(n, _)| n.eq_ignore_ascii_case(name));
    line.next()
        .map_or_else(String::new, |(_, value)| value.trim().to_owned())
}

impl State {
    fn answer(&mut self, head: &str, body: &[u8]) -> (u16, String) {
        let path = head.split(' ').nth(1).unwrap_or_default();
        let body: Value = serde_json::from_slice(body).unwrap_or_default();
        let said = |name: &str| body[name].as_str().unwrap_or_default().to_owned();
        self.namespaces.insert(read_http(head, "x-vault-namespace"));
        let parts: Vec<_> = path.trim_start_matches("/v1/").split('/').collect();
        let what = match parts.as_slice() {
            ["auth", _, "login"] => format!("login/{}", said("name")),
            [_, what, key] => format!("{what}/{key}"),
            _ => path.to_owned(),
        };
        self.asked.push(what.clone());
        if let Some(answer) = self.answers.clone() {
            return answer;
        }
        let refused = |status, why: &str| (status, json!({ "errors": [why] }).to_string());
        let (what, of) = what.split_once('/').unwrap_or_default();
        if what == "login" {
            if !self.roles.contains(of) {
                return refused(400, "invalid certificate or no client certificate supplied");
            }
            let token = format!("hvs.{}", self.asked.len());
            self.tokens.insert(token.clone());
            let auth = json!({ "client_token": token, "lease_duration": self.lease_s });
            return (200, json!({ "auth": auth }).to_string());
        }
        if !self.tokens.contains(&read_http(head, "x-vault-token")) {
            return refused(403, "permission denied");
        }
        let Some(&heeds) = self.keys.get(of) else {
            return refused(400, "encryption key not found");
        };
        let with = said("associated_data");
        if what == "encrypt" {
            let id = format!("vault:v1:{}", STANDARD.encode(self.asked.len().to_string()));
            let row = (of.to_owned(), with, said("plaintext"));
            self.wrapped.insert(id.clone(), row);
            return (200, json!({ "data": { "ciphertext": id } }).to_string());
        }
        match self.wrapped.get(&said("ciphertext")) {
            Some((key, bound, text)) if key == of && (!heeds || *bound == with) => {
                (200, json!({ "data": { "plaintext": text } }).to_string())
            }
            _ => refused(400, "cipher: message authentication failed"),
        }
    }
}

async fn serve(mut conn: impl AsyncRead + AsyncWrite + Unpin, state: Arc<Mutex<State>>) {
    loop {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            match conn.read_u8().await {
                Ok(byte) => head.push(byte),
                Err(_) => return,
            }
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let length = read_http(&head, "content-length").parse().unwrap_or(0);
        let mut body = vec![0; length];
        if conn.read_exact(&mut body).await.is_err() {
            return;
        }
        let (is_silent, (status, text)) = {
            let mut state = state.lock().unwrap();
            let answer = state.answer(&head, &body);
            (state.is_silent, answer)
        };
        if is_silent {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        let answer = format!(
            "HTTP/1.1 {status} Said\r\nlocation: https://elsewhere.example/\r\ncontent-length: {}\r\n\r\n{text}",
            text.len()
        );
        if conn.write_all(answer.as_bytes()).await.is_err() {
            return;
        }
    }
}

impl FakeVault {
    /// With a certificate for `localhost`, for clients that `authority` vouches for. All in PEM.
    /// It speaks these versions of TLS only.
    pub async fn start(
        certificate: &str,
        key: &str,
        authority: &str,
        versions: &[&'static rustls::SupportedProtocolVersion],
    ) -> Self {
        use rustls::pki_types::{pem::PemObject as _, CertificateDer, PrivateKeyDer};
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut trusts = rustls::RootCertStore::empty();
        trusts
            .add(CertificateDer::from_pem_slice(authority.as_bytes()).unwrap())
            .unwrap();
        let clients = rustls::server::WebPkiClientVerifier::builder(Arc::new(trusts));
        let chain = CertificateDer::pem_slice_iter(certificate.as_bytes());
        let config = rustls::ServerConfig::builder_with_protocol_versions(versions)
            .with_client_cert_verifier(clients.build().unwrap())
            .with_single_cert(
                chain.map(Result::unwrap).collect(),
                PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap(),
            )
            .unwrap();
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("localhost:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = State {
            lease_s: 3600,
            ..State::default()
        };
        let vault = Self {
            address: format!("https://localhost:{port}"),
            state: Arc::new(Mutex::new(state)),
        };
        let state = Arc::clone(&vault.state);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (tls, state) = (tls.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    if let Ok(conn) = tls.accept(tcp).await {
                        serve(conn, state).await;
                    }
                });
            }
        });
        vault
    }

    /// `host:port`, as an operator permits it.
    pub fn host(&self) -> String {
        self.address.trim_start_matches("https://").to_owned()
    }

    /// Look, or change.
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// How often it was asked for `what`, since the last time that this was asked.
    pub fn asked(&self, what: &str) -> usize {
        let asked = std::mem::take(&mut self.state().asked);
        asked.iter().filter(|a| a.starts_with(what)).count()
    }

    /// No token is good any more.
    pub fn withdraw_tokens(&self) {
        self.state().tokens.clear();
    }
}
