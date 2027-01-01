//! Against a server that speaks TLS and answers as Vault does.

use super::super::fake_vault::FakeVault;
use super::*;
use crate::config::TlsFiles;
use crate::idp_fetch::Hosts;

pub(super) struct There {
    pub(super) vault: FakeVault,
    pub(super) client: Arc<Vault>,
    pub(super) config: Config,
    _dir: tempfile::TempDir,
}

pub(super) type Authority = rcgen::CertifiedIssuer<'static, rcgen::KeyPair>;

fn signed(ca: &Authority, name: &str) -> (String, String) {
    let asks = rcgen::CertificateParams::new(vec![name.to_owned()]).unwrap();
    sign(ca, &asks)
}

/// With `serial` in it.
pub(super) fn signed_uri(ca: &Authority, uri: &str, serial: u64) -> (String, String) {
    let mut asks = rcgen::CertificateParams::new(Vec::new()).unwrap();
    asks.serial_number = Some(serial.into());
    let uri = rcgen::SanType::URI(uri.try_into().unwrap());
    asks.subject_alt_names.push(uri);
    asks.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
    sign(ca, &asks)
}

fn sign(ca: &Authority, asks: &rcgen::CertificateParams) -> (String, String) {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = asks.signed_by(&key, ca).unwrap();
    (cert.pem(), key.serialize_pem())
}

pub(super) fn files(at: &std::path::Path, cert: &str, key: &str) -> TlsFiles {
    std::fs::create_dir_all(at).unwrap();
    let me = TlsFiles {
        ca_path: at.join("ca"),
        cert_path: at.join("cert"),
        key_path: at.join("key"),
        crl_path: None,
    };
    std::fs::write(&me.cert_path, cert).unwrap();
    std::fs::write(&me.key_path, key).unwrap();
    me
}

pub(super) fn authority() -> Authority {
    let mut asks = rcgen::CertificateParams::new(Vec::new()).unwrap();
    asks.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    rcgen::CertifiedIssuer::self_signed(asks, rcgen::KeyPair::generate().unwrap()).unwrap()
}

pub(super) async fn there() -> There {
    there_with(rustls::DEFAULT_VERSIONS).await
}

/// Of a provider that speaks these versions of TLS only.
async fn there_with(versions: &[&'static rustls::SupportedProtocolVersion]) -> There {
    let (cluster, tenants) = (authority(), authority());
    let (cert, key) = signed(&tenants, "localhost");
    let vault = FakeVault::start(&cert, &key, &cluster.pem(), versions).await;
    vault.state().roles.insert("kiseki".into());
    vault.state().keys.insert("share".into(), true);
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = signed(&cluster, "node-1");
    let me = files(dir.path(), &cert, &key);
    let hosts = Hosts::parse(&vault.host()).unwrap();
    let config = Config {
        address: vault.address.clone(),
        namespace: "team".into(),
        login: "cert".into(),
        role: "kiseki".into(),
        mount: "transit".into(),
        key: "share".into(),
        authority: tenants.pem(),
    };
    config.check().unwrap();
    There {
        vault,
        client: Arc::new(Vault::new(hosts, Some(me))),
        config,
        _dir: dir,
    }
}

impl There {
    pub(super) async fn wrapped(&self) -> Share {
        let wrapped = self.client.wrap(TENANT, &self.config, &SHARE).await;
        Share {
            wrapped: wrapped.unwrap(),
            check: check_of(TENANT, &SHARE).unwrap(),
        }
    }

    async fn opened(&self, share: &Share) -> Result<[u8; 32], Failure> {
        let opened = self.client.open(TENANT, &self.config, share).await;
        opened.map(|share| *share.as_bytes())
    }
}

#[tokio::test]
async fn a_share_goes_to_the_provider_and_comes_back() {
    let there = there().await;
    let share = there.wrapped().await;
    assert_eq!(there.opened(&share).await, Ok(SHARE));
    there
        .client
        .is_bound(TENANT, &there.config, &share)
        .await
        .unwrap();
    assert!(there.vault.state().namespaces.contains("team"));
    assert_eq!(there.vault.asked("login"), 1, "one login serves them all");
}

/// `I-K17`: what was wrapped for one tenant opens for no other.
#[tokio::test]
async fn a_share_opens_for_its_tenant_only() {
    let there = there().await;
    let share = there.wrapped().await;
    let other = there.client.open(OTHER, &there.config, &share).await;
    assert_eq!(other.err(), Some(Failure::Status(400)));
    // A kind of key that does not heed what the share is bound to is not taken.
    there.vault.state().keys.insert("share".into(), false);
    assert_eq!(there.opened(&share).await, Ok(SHARE));
    let bound = there.client.is_bound(TENANT, &there.config, &share).await;
    assert_eq!(bound, Err(Failure::NotBound));
    // Nor is one of which it cannot be told.
    there.vault.state().answers = Some((500, String::new()));
    let bound = there.client.is_bound(TENANT, &there.config, &share).await;
    assert_eq!(bound, Err(Failure::Status(500)));
}

#[tokio::test]
async fn another_share_than_the_one_that_was_adopted_is_refused() {
    let there = there().await;
    let mut share = there.wrapped().await;
    share.check = [0; 32];
    assert_eq!(there.opened(&share).await, Err(Failure::NotTheShare));
    for (length, share_is) in [(31, false), (32, true), (33, false)] {
        let text =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, vec![9; length]);
        let body = serde_json::json!({ "data": { "plaintext": text } });
        there.vault.state().answers = Some((200, body.to_string()));
        share.check = check_of(TENANT, &SHARE).unwrap();
        assert_eq!(there.opened(&share).await.is_ok(), share_is, "{length}");
    }
}

/// The tenant deletes its key, or takes the role away: nothing opens any more.
#[tokio::test]
async fn a_key_or_a_role_that_is_gone_opens_nothing() {
    let there = there().await;
    let share = there.wrapped().await;
    there.vault.state().roles.clear();
    assert_eq!(there.opened(&share).await, Ok(SHARE), "the token is good");
    there.vault.withdraw_tokens();
    assert_eq!(there.opened(&share).await, Err(Failure::Status(400)));
    there.vault.state().roles.insert("kiseki".into());
    assert_eq!(there.opened(&share).await, Ok(SHARE));
    there.vault.state().keys.clear();
    assert_eq!(there.opened(&share).await, Err(Failure::Status(400)));
}

/// A withdrawn token is replaced within the same question, a short-lived one before it ends.
#[tokio::test]
async fn a_node_logs_in_again_when_it_has_to() {
    let there = there().await;
    let share = there.wrapped().await;
    there.vault.withdraw_tokens();
    there.vault.asked("");
    assert_eq!(there.opened(&share).await, Ok(SHARE));
    assert_eq!(there.vault.asked("login"), 1);
    assert_eq!(there.opened(&share).await, Ok(SHARE));
    assert_eq!(there.vault.asked("login"), 0);
    there.vault.withdraw_tokens();
    there.vault.state().lease_s = 0;
    for _ in 0..2 {
        assert_eq!(there.opened(&share).await, Ok(SHARE));
        assert_eq!(there.vault.asked("login"), 1, "half of no time is over");
    }
}

#[tokio::test]
async fn a_node_goes_nowhere_else() {
    let mut there = there().await;
    let share = there.wrapped().await;
    // Where the provider sends it.
    for status in [301, 302, 307, 308] {
        there.vault.state().answers = Some((status, String::new()));
        assert_eq!(there.opened(&share).await, Err(Failure::Redirect));
    }
    // To a host that the operator did not permit.
    there.vault.asked("");
    there.config.address = there.config.address.replace("localhost", "127.0.0.1");
    assert!(!there.client.permits(&there.config));
    assert_eq!(there.opened(&share).await, Err(Failure::NotPermitted));
    assert_eq!(there.vault.asked(""), 0);
}

/// Before TLS 1.3 a node's certificate goes over the wire in clear.
#[tokio::test]
async fn a_provider_has_to_speak_tls_1_3() {
    for (version, is_taken) in [
        (&rustls::version::TLS13, true),
        (&rustls::version::TLS12, false),
    ] {
        let there = there_with(&[version]).await;
        let wrapped = there.client.wrap(TENANT, &there.config, &SHARE).await;
        assert_eq!(wrapped.is_ok(), is_taken, "{version:?}: {wrapped:?}");
        assert_eq!(there.vault.asked("") > 0, is_taken, "{version:?}");
    }
}

/// Only the tenant's own authority vouches for its provider.
#[tokio::test]
async fn a_provider_that_the_tenants_authority_does_not_know_gets_nothing() {
    let mut there = there().await;
    let share = there.wrapped().await;
    there.vault.asked("");
    there.config.authority = authority().pem();
    let refused = Err(Failure::NoAnswer("no trusted connection"));
    assert_eq!(there.opened(&share).await, refused);
    there.config.authority = String::new();
    assert_eq!(there.opened(&share).await, refused, "nor the public ones");
    there.config.authority = "no certificate".into();
    assert_eq!(there.opened(&share).await, Err(Failure::Authority));
    assert_eq!(there.vault.asked(""), 0);
}

#[tokio::test]
async fn what_a_provider_says_wrongly_is_a_failure() {
    let there = there().await;
    let share = there.wrapped().await;
    for (answer, why) in [
        ((200, "{}".to_owned()), Failure::Unreadable),
        ((200, "x".repeat(65 * 1024)), Failure::TooLong),
        ((503, String::new()), Failure::Status(503)),
        ((204, String::new()), Failure::Status(204)),
    ] {
        there.vault.state().answers = Some(answer);
        assert_eq!(there.opened(&share).await, Err(why));
    }
}

/// The token of a tenant whose keys are destroyed does not stay, nor one that is too old.
#[tokio::test]
async fn a_node_drops_what_it_asks_with() {
    let there = there().await;
    let share = there.wrapped().await;
    let logins = || there.vault.asked("login");
    there.opened(&share).await.unwrap();
    assert_eq!(logins(), 1);
    there.client.forget(OTHER);
    there.opened(&share).await.unwrap();
    assert_eq!(logins(), 0, "another tenant's went");
    there.client.forget(TENANT);
    there.opened(&share).await.unwrap();
    assert_eq!(logins(), 1);
}
