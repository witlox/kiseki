//! Talks to the Transit engine of a tenant's Vault (ADR-028, "As built", P5 to P7).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use kiseki_common::ids::OrgId;
use kiseki_common::locks::LockOrDie as _;
use kiseki_crypto::keys::LockedSecret32;
use kiseki_keymanager::own_key::{Config, Share};
use reqwest::{redirect::Policy, tls::Version, Certificate, Client, Identity, StatusCode, Url};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::Failure;
use crate::config::TlsFiles;
use crate::idp_fetch::Hosts;

/// How much of an answer is read.
const MAX_ANSWER: usize = 64 * 1024;
/// For the connection alone.
const CONNECT: Duration = Duration::from_secs(2);
/// A connection is made anew after this time, and with it this node's certificate is read again.
const SESSION: Duration = Duration::from_secs(600);
/// What the provider binds a share to, before the tenant's id. Another tenant's share, or anything
/// else that the key wrapped, does not open with it (`I-K17`).
const BOUND_TO: &str = "kiseki-own-key-share-v1/";

/// A text in locked memory.
struct LockedText {
    parts: Vec<LockedSecret32>,
    len: usize,
}

impl LockedText {
    fn new(text: &str) -> Self {
        let parts = text.as_bytes().chunks(32).map(|part| {
            let mut block = Zeroizing::new([0; 32]);
            block[..part.len()].copy_from_slice(part);
            LockedSecret32::new(*block)
        });
        Self {
            parts: parts.collect(),
            len: text.len(),
        }
    }

    fn read(&self) -> Zeroizing<String> {
        let mut all = Zeroizing::new(Vec::with_capacity(self.parts.len() * 32));
        for part in &self.parts {
            all.extend_from_slice(part.as_bytes());
        }
        all.truncate(self.len);
        // It came from a text.
        Zeroizing::new(String::from_utf8_lossy(&all).into_owned())
    }
}

struct Token {
    text: LockedText,
    until: Instant,
}

/// What a node has with one provider, for one tenant: nothing that tenants share is held while
/// one is asked.
struct Session {
    http: Client,
    made: Instant,
    token: tokio::sync::Mutex<Option<Token>>,
}

/// A tenant, and the digest of a configuration.
type Of = (OrgId, [u8; 32]);

/// The client.
pub struct Vault {
    hosts: Hosts,
    /// This node's certificate, with which it logs in.
    me: Option<TlsFiles>,
    sessions: Mutex<HashMap<Of, Arc<Session>>>,
}

/// What is asked. Nothing copies a share on its way into the request.
#[derive(Default, Serialize)]
struct Question<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plaintext: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ciphertext: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    associated_data: Option<&'a str>,
}

impl Question<'_> {
    /// Overwritten when it has been sent. It has its full size from the start: a buffer that grows
    /// leaves copies.
    fn body(&self) -> Result<Zeroizing<Vec<u8>>, Failure> {
        let parts = [
            self.name,
            self.plaintext,
            self.ciphertext,
            self.associated_data,
        ];
        // No text in it takes more than six bytes for one.
        let len: usize = parts.iter().flatten().map(|part| part.len() * 6).sum();
        let mut body = Zeroizing::new(Vec::with_capacity(len + 128));
        serde_json::to_writer(&mut *body, self).map_err(|_| Failure::Unreadable)?;
        Ok(body)
    }
}

#[derive(Deserialize)]
struct LoggedIn {
    auth: Auth,
}

#[derive(Deserialize)]
struct Auth {
    client_token: String,
    #[serde(default)]
    lease_duration: u64,
}

#[derive(Deserialize)]
struct Answer<T> {
    data: T,
}

#[derive(Deserialize)]
struct Wrapped {
    ciphertext: String,
}

#[derive(Deserialize)]
struct Opened {
    plaintext: String,
}

/// A reason that names no address: what a tenant's provider is is its own affair.
#[allow(clippy::needless_pass_by_value)] // for `map_err`
fn no_answer(e: reqwest::Error) -> Failure {
    Failure::NoAnswer(if e.is_timeout() {
        "it took too long"
    } else if e.is_connect() {
        "no trusted connection"
    } else {
        "the connection failed"
    })
}

fn read<T: for<'a> Deserialize<'a>>(answer: &[u8]) -> Result<T, Failure> {
    serde_json::from_slice(answer).map_err(|_| Failure::Unreadable)
}

fn bound_to(tenant: OrgId) -> String {
    STANDARD.encode(format!("{BOUND_TO}{}", tenant.0))
}

impl Vault {
    /// A node may ask what `hosts` permits, and shows `me` there.
    #[must_use]
    pub fn new(hosts: Hosts, me: Option<TlsFiles>) -> Self {
        // Does nothing if the program has chosen already.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        Self {
            hosts,
            me,
            sessions: Mutex::default(),
        }
    }

    fn connect(&self, config: &Config) -> Result<Session, Failure> {
        let me = self.me.as_ref().ok_or(Failure::NoCertificate)?;
        let read = |path| std::fs::read(path).map_err(|_| Failure::NoCertificate);
        let mut pem = Zeroizing::new(read(&me.cert_path)?);
        pem.push(b'\n');
        pem.extend_from_slice(&Zeroizing::new(read(&me.key_path)?));
        let me = Identity::from_pem(&pem).map_err(|_| Failure::NoCertificate)?;
        let mut http = Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .connect_timeout(CONNECT)
            // The certificate of who logs in is encrypted only from there on.
            .min_tls_version(Version::TLS_1_3)
            .identity(me)
            .user_agent("kiseki");
        if !config.authority.is_empty() {
            let authorities = Certificate::from_pem_bundle(config.authority.as_bytes());
            let authorities = authorities.map_err(|_| Failure::Authority)?;
            if authorities.is_empty() {
                return Err(Failure::Authority);
            }
            // Only that one.
            http = http.tls_built_in_root_certs(false);
            for authority in authorities {
                http = http.add_root_certificate(authority);
            }
        }
        Ok(Session {
            http: http.build().map_err(|_| Failure::Authority)?,
            made: Instant::now(),
            token: tokio::sync::Mutex::default(),
        })
    }

    fn session(&self, tenant: OrgId, config: &Config) -> Result<Arc<Session>, Failure> {
        let of = (tenant, config.digest());
        self.tidy();
        let all = || self.sessions.lock().lock_or_die("own_keys.sessions");
        if let Some(session) = all().get(&of) {
            return Ok(Arc::clone(session));
        }
        // This reads files, and all tenants share the lock.
        let session = Arc::new(self.connect(config)?);
        Ok(Arc::clone(all().entry(of).or_insert(session)))
    }

    /// Drop the sessions that are too old, each with its token.
    pub fn tidy(&self) {
        let mut all = self.sessions.lock().lock_or_die("own_keys.sessions");
        all.retain(|_, session| session.made.elapsed() < SESSION);
    }

    /// Drop the sessions of `tenant`, each with its token.
    pub fn forget(&self, tenant: OrgId) {
        let mut all = self.sessions.lock().lock_or_die("own_keys.sessions");
        all.retain(|(of, _), _| *of != tenant);
    }

    /// One question, with its answer if that is 200.
    async fn ask(
        &self,
        session: &Session,
        config: &Config,
        path: &str,
        token: Option<&str>,
        question: &Question<'_>,
    ) -> Result<Zeroizing<Vec<u8>>, Failure> {
        let url = Url::parse(&format!("{}/v1/{path}", config.address));
        let url = url.map_err(|_| Failure::NotPermitted)?;
        if !self.hosts.permits(&url) {
            return Err(Failure::NotPermitted);
        }
        let body = axum::body::Bytes::from_owner(question.body()?);
        let mut ask = session.http.post(url).body(body);
        if !config.namespace.is_empty() {
            ask = ask.header("X-Vault-Namespace", &config.namespace);
        }
        if let Some(token) = token {
            let mut token =
                reqwest::header::HeaderValue::from_str(token).map_err(|_| Failure::Unreadable)?;
            token.set_sensitive(true);
            ask = ask.header("X-Vault-Token", token);
        }
        let mut answer = ask.send().await.map_err(no_answer)?;
        let status = answer.status();
        if status.is_redirection() {
            return Err(Failure::Redirect);
        }
        if status != StatusCode::OK {
            return Err(Failure::Status(status.as_u16()));
        }
        // Of its full size from the start: a buffer that grows leaves copies.
        let mut all = Zeroizing::new(Vec::with_capacity(MAX_ANSWER));
        while let Some(part) = answer.chunk().await.map_err(no_answer)? {
            if all.len() + part.len() > MAX_ANSWER {
                return Err(Failure::TooLong);
            }
            all.extend_from_slice(&part);
        }
        Ok(all)
    }

    async fn log_in(&self, session: &Session, config: &Config) -> Result<Token, Failure> {
        let asked = Instant::now();
        let path = format!("auth/{}/login", config.login);
        let role = Question {
            name: Some(&config.role),
            ..Question::default()
        };
        let answer = self.ask(session, config, &path, None, &role).await?;
        let auth = read::<LoggedIn>(&answer)?.auth;
        let text = Zeroizing::new(auth.client_token);
        if text.is_empty() {
            return Err(Failure::Unreadable);
        }
        Ok(Token {
            text: LockedText::new(&text),
            until: asked + Duration::from_secs(auth.lease_duration.min(86_400) / 2),
        })
    }

    /// Ask `what` (`encrypt` or `decrypt`) of the tenant's key.
    async fn key(
        &self,
        tenant: OrgId,
        config: &Config,
        what: &str,
        body: &Question<'_>,
    ) -> Result<Zeroizing<Vec<u8>>, Failure> {
        let session = self.session(tenant, config)?;
        let path = format!("{}/{what}/{}", config.mount, config.key);
        let mut token = session.token.lock().await;
        if let Some(has) = token.as_ref().filter(|has| has.until > Instant::now()) {
            let has = has.text.read();
            let answer = self.ask(&session, config, &path, Some(&has), body).await;
            // It may have been withdrawn.
            if !matches!(answer, Err(Failure::Status(403))) {
                return answer;
            }
        }
        *token = None;
        let new = self.log_in(&session, config).await?;
        let text = new.text.read();
        *token = Some(new);
        self.ask(&session, config, &path, Some(&text), body).await
    }

    /// The provider wraps `share` for `tenant`.
    ///
    /// # Errors
    /// Why not.
    pub async fn wrap(
        &self,
        tenant: OrgId,
        config: &Config,
        share: &[u8; 32],
    ) -> Result<Vec<u8>, Failure> {
        let text = Zeroizing::new(STANDARD.encode(share));
        let body = Question {
            plaintext: Some(&text),
            associated_data: Some(&bound_to(tenant)),
            ..Question::default()
        };
        let answer = self.key(tenant, config, "encrypt", &body).await?;
        Ok(read::<Answer<Wrapped>>(&answer)?
            .data
            .ciphertext
            .into_bytes())
    }

    /// The share that `wrapped` was for `tenant`, as far as the provider says.
    async fn unwrap(
        &self,
        tenant: OrgId,
        config: &Config,
        wrapped: &[u8],
    ) -> Result<LockedSecret32, Failure> {
        let wrapped = std::str::from_utf8(wrapped).map_err(|_| Failure::NotTheShare)?;
        let body = Question {
            ciphertext: Some(wrapped),
            associated_data: Some(&bound_to(tenant)),
            ..Question::default()
        };
        let answer = self.key(tenant, config, "decrypt", &body).await?;
        let text = Zeroizing::new(read::<Answer<Opened>>(&answer)?.data.plaintext);
        let share = STANDARD.decode(text.as_bytes()).map(Zeroizing::new);
        let share = share.map_err(|_| Failure::Unreadable)?;
        // One that is filled up or cut would give keys that no other node has.
        let share = <[u8; 32]>::try_from(share.as_slice()).map(Zeroizing::new);
        Ok(LockedSecret32::new(
            *share.map_err(|_| Failure::NotTheShare)?,
        ))
    }

    /// Open `share`, and see that it is the one.
    ///
    /// # Errors
    /// Why there is none.
    pub async fn open(
        &self,
        tenant: OrgId,
        config: &Config,
        share: &Share,
    ) -> Result<LockedSecret32, Failure> {
        let opened = self.unwrap(tenant, config, &share.wrapped).await?;
        if super::check_of(tenant, opened.as_bytes())? != share.check {
            return Err(Failure::NotTheShare);
        }
        Ok(opened)
    }

    /// Whether the key takes heed of what a share is bound to: with other associated data the
    /// provider has to refuse, and with the right ones still open it. Some kinds of key do not.
    ///
    /// # Errors
    /// `NotBound`, or why it cannot be told.
    pub async fn is_bound(
        &self,
        tenant: OrgId,
        config: &Config,
        share: &Share,
    ) -> Result<(), Failure> {
        let other = OrgId(uuid::Uuid::from_u128(!tenant.0.as_u128()));
        let body = Question {
            ciphertext: Some(&String::from_utf8_lossy(&share.wrapped)),
            associated_data: Some(&bound_to(other)),
            ..Question::default()
        };
        match self.key(tenant, config, "decrypt", &body).await {
            Err(Failure::Status(400)) => self.open(tenant, config, share).await.map(drop),
            Ok(_) => Err(Failure::NotBound),
            Err(why) => Err(why),
        }
    }

    /// Whether `config` may be asked at all.
    #[must_use]
    pub fn permits(&self, config: &Config) -> bool {
        Url::parse(&config.address).is_ok_and(|url| self.hosts.permits(&url))
    }
}
