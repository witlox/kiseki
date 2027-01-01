//! The same against a real Vault, which `tests/vault/run.sh` starts.

use serde_json::{json, Value};

use super::with_vault::{authority, files, signed_uri};
use super::*;
use crate::idp_fetch::Hosts;

/// Vault's own administrator.
struct Admin {
    http: reqwest::Client,
    address: String,
}

impl Admin {
    async fn ask(&self, method: reqwest::Method, path: &str, body: Value) -> Value {
        let ask = self
            .http
            .request(method, format!("{}/v1/{path}", self.address));
        let ask = ask.header("X-Vault-Token", "root").body(body.to_string());
        let answer = ask.send().await.unwrap();
        let (status, text) = (answer.status(), answer.text().await.unwrap());
        assert!(status.is_success(), "{path}: {status} {text}");
        serde_json::from_str(&text).unwrap_or_default()
    }

    async fn set(&self, path: &str, body: Value) {
        self.ask(reqwest::Method::POST, path, body).await;
    }

    async fn delete(&self, path: &str) {
        self.ask(reqwest::Method::DELETE, path, json!({})).await;
    }

    async fn set_up(&self, cluster: &super::with_vault::Authority) {
        // As the guide says it.
        self.set("sys/auth/cert", json!({ "type": "cert" })).await;
        self.set("sys/mounts/transit", json!({ "type": "transit" }))
            .await;
        let rule = |what: &str| {
            format!("path \"transit/{what}/share*\" {{ capabilities = [\"update\"] }}")
        };
        let policy = format!("{}\n{}", rule("encrypt"), rule("decrypt"));
        self.set("sys/policies/acl/kiseki", json!({ "policy": policy }))
            .await;
        let nodes = json!({
            "certificate": cluster.pem(),
            "allowed_uri_sans": ["spiffe://cluster/fabric/*"],
            "token_policies": ["kiseki"],
            "token_ttl": 600,
        });
        self.set("auth/cert/certs/kiseki", nodes).await;
        self.set("transit/keys/share", json!({ "type": "aes256-gcm96" }))
            .await;
        self.set(
            "transit/keys/share-chacha",
            json!({ "type": "chacha20-poly1305" }),
        )
        .await;
        self.set("transit/keys/share-rsa", json!({ "type": "rsa-2048" }))
            .await;
    }
}

/// A list with the certificate `serial` on it.
fn without(serial: u64) -> rcgen::CertificateRevocationListParams {
    rcgen::CertificateRevocationListParams {
        this_update: rcgen::date_time_ymd(2026, 1, 1),
        next_update: rcgen::date_time_ymd(2099, 1, 1),
        crl_number: 1.into(),
        issuing_distribution_point: None,
        revoked_certs: vec![rcgen::RevokedCertParams {
            serial_number: serial.into(),
            revocation_time: rcgen::date_time_ymd(2026, 1, 1),
            reason_code: None,
            invalidity_date: None,
        }],
        key_identifier_method: rcgen::KeyIdMethod::Sha256,
    }
}

/// A node that the cluster has put out is not let in, and one that is in can be put out.
async fn revoked(
    admin: &Admin,
    cluster: &super::with_vault::Authority,
    client: impl Fn(&str, u64) -> Vault,
    share_key: &Config,
) {
    let evicted = || client("spiffe://cluster/fabric/node-4", 4);
    let is_in = evicted();
    is_in.wrap(TENANT, share_key, &SHARE).await.unwrap();
    let list = json!({ "crl": without(4).signed_by(cluster).unwrap().pem().unwrap() });
    admin.set("auth/cert/crls/kiseki", list).await;
    let refused = evicted().wrap(TENANT, share_key, &SHARE).await;
    eprintln!("a revoked node: {refused:?}");
    assert!(matches!(refused, Err(Failure::Status(400 | 403))));
    let other = client("spiffe://cluster/fabric/node-5", 5);
    other.wrap(TENANT, share_key, &SHARE).await.unwrap();
    // One that had logged in goes on with its token until that is over, or is taken back. The
    // guide says so, and how.
    is_in.wrap(TENANT, share_key, &SHARE).await.unwrap();
    admin
        .set("sys/leases/revoke-prefix/auth/cert/login", json!({}))
        .await;
    let refused = is_in.wrap(TENANT, share_key, &SHARE).await;
    eprintln!("a revoked node whose token was taken back: {refused:?}");
    assert!(matches!(refused, Err(Failure::Status(400 | 403))));
    other.wrap(TENANT, share_key, &SHARE).await.unwrap();
}

#[tokio::test]
#[ignore = "slow: needs a Vault, see tests/vault/run.sh"]
async fn a_real_vault_does_what_is_asked_of_it() {
    let Ok(address) = std::env::var("KISEKI_TEST_VAULT") else {
        eprintln!("KISEKI_TEST_VAULT names none: nothing was tested");
        return;
    };
    let its_ca = std::env::var("KISEKI_TEST_VAULT_CA").unwrap();
    let its_ca = std::fs::read_to_string(its_ca).unwrap();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let authority_of_it = reqwest::Certificate::from_pem(its_ca.as_bytes()).unwrap();
    let admin = Admin {
        http: reqwest::Client::builder()
            .add_root_certificate(authority_of_it)
            .build()
            .unwrap(),
        address: address.clone(),
    };

    let cluster = authority();
    admin.set_up(&cluster).await;

    let dir = tempfile::tempdir().unwrap();
    let hosts = || Hosts::parse(address.trim_start_matches("https://")).unwrap();
    let client = |uri: &str, serial: u64| {
        let (cert, key) = signed_uri(&cluster, uri, serial);
        let name = serial.to_string();
        Vault::new(hosts(), Some(files(&dir.path().join(name), &cert, &key)))
    };
    let node = client("spiffe://cluster/fabric/node-1", 1);
    let config = |key: &str| Config {
        address: address.clone(),
        login: "cert".into(),
        role: "kiseki".into(),
        mount: "transit".into(),
        key: key.into(),
        authority: its_ca.clone(),
        namespace: String::new(),
    };

    // A share goes there and comes back, for its tenant only.
    for key in ["share", "share-chacha"] {
        let config = config(key);
        let wrapped = node.wrap(TENANT, &config, &SHARE).await.unwrap();
        let check = check_of(TENANT, &SHARE).unwrap();
        let share = Share { wrapped, check };
        let opened = node.open(TENANT, &config, &share).await.unwrap();
        assert_eq!(opened.as_bytes(), &SHARE);
        node.is_bound(TENANT, &config, &share).await.unwrap();
        let other = node.open(OTHER, &config, &share).await;
        assert_eq!(other.err(), Some(Failure::Status(400)));
    }

    // A kind of key that heeds no associated data is not taken, whichever step refuses it.
    let rsa = config("share-rsa");
    match node.wrap(TENANT, &rsa, &SHARE).await {
        Err(why) => eprintln!("rsa-2048: wrap refused: {why}"),
        Ok(wrapped) => {
            let check = check_of(TENANT, &SHARE).unwrap();
            let bound = node.is_bound(TENANT, &rsa, &Share { wrapped, check }).await;
            eprintln!("rsa-2048: {bound:?}");
            bound.unwrap_err();
        }
    }

    // No key is made by a name that is not there.
    let made = node.wrap(TENANT, &config("share-none"), &SHARE).await;
    eprintln!("no such key: {made:?}");
    made.unwrap_err();

    // Nobody but a node logs in.
    for (serial, uri) in [
        (2, "spiffe://cluster/keyserver/ks-1"),
        (3, "spiffe://cluster/admin/a"),
    ] {
        let other = client(uri, serial)
            .wrap(TENANT, &config("share"), &SHARE)
            .await;
        eprintln!("{uri}: {other:?}");
        assert!(matches!(other, Err(Failure::Status(400 | 403))));
    }

    // Nor a node whose certificate was revoked.
    revoked(&admin, &cluster, client, &config("share")).await;

    // A new version of the key opens what the old one wrapped.
    let config = config("share");
    let wrapped = node.wrap(TENANT, &config, &SHARE).await.unwrap();
    let check = check_of(TENANT, &SHARE).unwrap();
    let share = Share { wrapped, check };
    admin.set("transit/keys/share/rotate", json!({})).await;
    node.open(TENANT, &config, &share).await.unwrap();
    let new = node.wrap(TENANT, &config, &SHARE).await.unwrap();
    assert!(new.starts_with(b"vault:v2:"));

    // The tenant destroys its key: nothing opens what it wrapped, in no version.
    admin
        .set(
            "transit/keys/share/config",
            json!({ "deletion_allowed": true }),
        )
        .await;
    admin.delete("transit/keys/share").await;
    let gone = node.open(TENANT, &config, &share).await;
    eprintln!("a destroyed key: {:?}", gone.as_ref().err());
    assert!(matches!(gone, Err(Failure::Status(400 | 403 | 404))));
}
