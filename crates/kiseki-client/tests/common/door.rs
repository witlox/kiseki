//! A node with TLS and the native protocol, for programs that use the libraries.
#![allow(dead_code)] // Each test file uses a part of it

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::prelude::{Engine as _, BASE64_URL_SAFE_NO_PAD};
use kiseki_client::posix::namespace_of;
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::rights::{Identity, Requester, Right, Who};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_control::cache_policy::{InForce, Modes};
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::cache_rules::{CacheRules, CannotTell};
use kiseki_gateway::mem_gateway::rights::{
    MayMake, NamespaceNow, NoIdentity, RightsSource, RightsUnavailable,
};
use kiseki_gateway::native::tcp_framed::TcpFramedListener;
use kiseki_gateway::native::{ServerImpl, SigningKeys};
use kiseki_transport::config::TlsConfig;
use rcgen::{CertificateParams, Issuer, KeyPair, SanType};

use super::lists::{entry, makes, Cluster, Kept, ALL_OF_IT, SHARD, TENANT};

/// A JWT that says nothing but who it is.
fn token(name: &str) -> String {
    let says = format!(r#"{{"iss":"https://login.example","sub":"{name}"}}"#);
    format!("e30.{}.c2ln", BASE64_URL_SAFE_NO_PAD.encode(says))
}

/// [`Kept`], for such a token.
struct Tokens(Arc<Kept>);

#[async_trait::async_trait]
impl RightsSource for Tokens {
    async fn namespace(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        within: Duration,
    ) -> Result<NamespaceNow, RightsUnavailable> {
        self.0.namespace(tenant, namespace, within).await
    }

    async fn names_nobody(&self, tenant: OrgId, who: &Who) -> Result<bool, RightsUnavailable> {
        self.0.names_nobody(tenant, who).await
    }

    fn keeps_names(&self) -> bool {
        self.0.keeps_names()
    }

    async fn identity(&self, tenant: OrgId, shown: &str) -> Result<Identity, NoIdentity> {
        for name in ["alice", "bob"] {
            if shown == token(name) {
                return self.0.identity(tenant, &format!("person:{name}")).await;
            }
        }
        Err(NoIdentity::Refused("nobody".into()))
    }

    async fn new_namespace(&self, who: &Requester) -> Result<MayMake, RightsUnavailable> {
        self.0.new_namespace(who).await
    }
}

/// Everything is allowed.
struct Rules;

#[async_trait::async_trait]
impl CacheRules for Rules {
    async fn policy(&self, _: OrgId) -> Result<InForce, CannotTell> {
        Ok(InForce {
            staging: true,
            modes: Modes {
                pinned: true,
                organic: true,
                bypass: true,
            },
            ..InForce::default()
        })
    }
    async fn may_keep(&self, _: OrgId, _: NamespaceId) -> Result<bool, CannotTell> {
        Ok(true)
    }
}

/// The node, and a directory with what its clients need: `ca`, `cert` and `key` of the tenant,
/// `other-cert` and `other-key` of another one, `wrong-cert` and `wrong-key` that another CA
/// signed, and the tokens `alice`, `bob` and `nobody`.
pub struct Door {
    pub dir: tempfile::TempDir,
    pub address: String,
    node: Option<tokio::runtime::Runtime>,
    _cluster: Cluster,
}

fn authority() -> (String, Issuer<'static, KeyPair>) {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let key = KeyPair::generate().unwrap();
    let pem = params.clone().self_signed(&key).unwrap().pem();
    (pem, Issuer::new(params, key))
}

fn signed(by: &Issuer<'static, KeyPair>, san: &str) -> (String, String) {
    let mut params = CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
    let san = SanType::URI(san.try_into().unwrap());
    params.subject_alt_names.push(san);
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, by).unwrap();
    (cert.pem(), key.serialize_pem())
}

impl Door {
    /// Alice and Bob may make things in the bucket `data`, and look at what there is. What they
    /// make is theirs alone.
    pub fn new() -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let (ca, issuer) = authority();
        let put = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        put("ca", &ca);
        for (name, by, tenant) in [
            ("", &issuer, TENANT),
            ("other-", &issuer, OrgId(uuid::Uuid::from_u128(8))),
            ("wrong-", &authority().1, TENANT),
        ] {
            let (cert, key) = signed(by, &format!("spiffe://kiseki/tenant/{}", tenant.0));
            put(&format!("{name}cert"), &cert);
            put(&format!("{name}key"), &key);
        }
        for name in ["alice", "bob", "nobody"] {
            put(name, &token(name));
        }

        let list = vec![
            makes("alice"),
            makes("bob"),
            entry(Who::Every, Right::Pass, ALL_OF_IT),
            entry(Who::Every, Right::List, ALL_OF_IT),
        ];
        let (cert, key) = signed(&issuer, "spiffe://cluster/fabric/node-1");
        let tls = TlsConfig::server_config(ca.as_bytes(), cert.as_bytes(), key.as_bytes());
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = port.local_addr().unwrap().to_string();
        drop(port);

        let node = tokio::runtime::Runtime::new().unwrap();
        let cluster = Cluster::new();
        let at = address.clone();
        node.block_on(async {
            let gateway = cluster.node();
            cluster.follow(&gateway);
            gateway.set_rights_source(Arc::new(Tokens(Kept::stored(list))));
            let space = kiseki_composition::namespace::Namespace {
                id: namespace_of("data"),
                tenant_id: TENANT,
                shard_id: SHARD,
                read_only: false,
                versioning_enabled: false,
                compliance_tags: Vec::new(),
                tier_policy: Vec::new(),
                size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
                read_staleness_pref_ms: None,
            };
            gateway.compositions_handle().add_namespace(space);
            let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
            let keys = Arc::new(SigningKeys::new(&key, 60_000));
            let server = ServerImpl::new(Arc::new(gateway) as _, keys);
            let server = Arc::new(server.with_cache_rules(Arc::new(Rules)));
            let listener = TcpFramedListener::new(at, server, Some(Arc::new(tls.unwrap())), false);
            tokio::spawn(listener.run());
        });
        let began = Instant::now();
        while std::net::TcpStream::connect(&address).is_err() {
            assert!(began.elapsed() < Duration::from_secs(10), "no listener");
            std::thread::sleep(Duration::from_millis(5));
        }
        Self {
            dir,
            address,
            node: Some(node),
            _cluster: cluster,
        }
    }

    /// Runs `program` with the address and the directory. When it says `cut` the node goes away,
    /// with every connection, and the program gets a line. The rest that it said is returned.
    pub fn run(&mut self, program: &mut Command) -> String {
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("KISEKI_") {
                program.env_remove(name);
            }
        }
        program.arg(&self.address).arg(self.dir.path());
        let mut child = program
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut told = child.stdin.take().unwrap();
        let mut said = String::new();
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line.unwrap();
            if line == "cut" {
                let node = self.node.take().unwrap();
                node.shutdown_timeout(Duration::from_secs(5));
                told.write_all(b"gone\n").unwrap();
            } else {
                said.push_str(&line);
                said.push('\n');
            }
        }
        let ended = child.wait().unwrap();
        assert!(ended.success(), "{ended}\n{said}");
        said
    }
}
