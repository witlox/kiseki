//! `kiseki-admin access-key` asks the storage nodes in turn for the one that
//! leads the control plane, and hands the secret to nobody else (ADR-058 D2).

use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use kiseki_common::ids::OrgId;
use kiseki_control::access_keys::{
    access_key_id, AccessKey, AccessKeyRegistry, NewAccessKey, NOT_LEADER,
};
use kiseki_control::control_audit::{AuditPhase, ControlAuditAction, ControlAuditRecorder};
use kiseki_control::grpc::authz::{AuthenticatedRole, CallerRole};
use kiseki_control::grpc::ControlGrpc;
use kiseki_control::tenant::TenantStore;
use kiseki_proto::v1::control_service_server::ControlServiceServer;
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic::{Request, Status};

mod common;
use common::Ca;

/// What a node does when it is asked for a key.
#[derive(Clone, Copy, PartialEq)]
enum Node {
    Leads,
    Follows,
    /// It leads, and can't tell whether the key was recorded.
    Unsure,
}

struct Keys {
    node: Node,
    kept: Mutex<Vec<String>>,
}

#[tonic::async_trait]
impl AccessKeyRegistry for Keys {
    async fn ready(&self) -> Result<(), Status> {
        if self.node == Node::Follows {
            return Err(Status::failed_precondition(NOT_LEADER));
        }
        Ok(())
    }
    async fn prepare(&self, _: OrgId) -> Result<NewAccessKey, Status> {
        Ok(NewAccessKey {
            id: access_key_id([0; 18]),
            secret: "the/secret+".to_owned().into(),
        })
    }
    async fn record(&self, _: OrgId, id: &str) -> Result<u64, Status> {
        self.kept.lock().expect("lock").push(id.to_owned());
        if self.node == Node::Unsure {
            return Err(Status::unavailable("not confirmed"));
        }
        Ok(5)
    }
    async fn list(&self, _: OrgId) -> Result<Vec<AccessKey>, Status> {
        let kept = self.kept.lock().expect("lock").clone();
        let keys = kept.into_iter().map(|id| AccessKey { id, issued_ms: 5 });
        Ok(keys.collect())
    }
    async fn revoke(&self, _: OrgId, id: &str) -> Result<(), Status> {
        self.kept.lock().expect("lock").retain(|key| key != id);
        Ok(())
    }
}

struct NoAudit;

#[tonic::async_trait]
impl ControlAuditRecorder for NoAudit {
    async fn commit(&self, _: &str, _: &ControlAuditAction, _: &AuditPhase) -> Result<(), Status> {
        Ok(())
    }
}

/// Some storage nodes, and what the command needs to reach them.
struct Cluster {
    dir: tempfile::TempDir,
    addrs: String,
    keys: Vec<Arc<Keys>>,
}

impl Cluster {
    /// One node for each of `nodes`, with certificates that name `role`.
    async fn start(role: Option<&str>, nodes: &[Node]) -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let ca = Ca::new();
        let (mut addrs, mut all) = (Vec::new(), Vec::new());
        for node in nodes {
            let keys = Arc::new(Keys {
                node: *node,
                kept: Mutex::default(),
            });
            all.push(Arc::clone(&keys));
            let service = ControlGrpc::new(Arc::new(TenantStore::new()))
                .with_audit_recorder(Arc::new(NoAudit))
                .with_access_keys(keys);
            // The server reads the role from the certificate; that has its
            // own tests (`storage_admin.rs::control_role_for`).
            let as_tenant_admin = |mut request: Request<()>| {
                let role = CallerRole::Tenant(OrgId(uuid::Uuid::from_u128(7)));
                request.extensions_mut().insert(AuthenticatedRole(role));
                Ok(request)
            };
            let service = ControlServiceServer::with_interceptor(service, as_tenant_admin);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
            let listener = listener.expect("a port");
            let port = listener.local_addr().expect("an address").port();
            addrs.push(format!("localhost:{port}"));
            let (cert, key) = ca.sign(role);
            let tls = ServerTlsConfig::new()
                .identity(Identity::from_pem(cert, key))
                .client_ca_root(Certificate::from_pem(&ca.pem));
            let mut router = Server::builder().tls_config(tls).expect("tls");
            let router = router
                .add_service(service)
                .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener));
            tokio::spawn(router);
        }
        let dir = tempfile::tempdir().expect("a directory");
        let (cert, key) = ca.sign(None);
        for (name, text) in [("ca", &ca.pem), ("cert", &cert), ("key", &key)] {
            std::fs::write(dir.path().join(name), text).expect("write");
        }
        Self {
            dir,
            addrs: addrs.join(","),
            keys: all,
        }
    }

    async fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kiseki-admin"));
        command.env_clear().args(args);
        command.args(["--control", &self.addrs]);
        for name in ["ca", "cert", "key"] {
            command
                .arg(format!("--{name}"))
                .arg(self.dir.path().join(name));
        }
        let output = tokio::task::spawn_blocking(move || command.output());
        output.await.expect("join").expect("run kiseki-admin")
    }

    fn kept(&self, node: usize) -> usize {
        self.keys[node].kept.lock().expect("lock").len()
    }
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_access_key_is_made_listed_and_revoked_at_the_leader() {
    let cluster = Cluster::start(Some("fabric"), &[Node::Follows, Node::Leads]).await;
    let id = access_key_id([0; 18]);
    let made = cluster.run(&["--json", "access-key", "create"]).await;
    assert!(made.status.success(), "{made:?}");
    let expected = format!(r#"{{"access_key_id":"{id}","secret_access_key":"the/secret+"}}"#);
    assert_eq!(text(&made), expected);
    let listed = cluster.run(&["--json", "access-key", "list"]).await;
    let expected = format!(r#"[{{"access_key_id":"{id}","issued_ms":5}}]"#);
    assert_eq!(text(&listed), expected);
    let listed = cluster.run(&["access-key", "list"]).await;
    assert!(text(&listed).contains(&id), "{listed:?}");
    let revoked = cluster.run(&["access-key", "revoke", &id]).await;
    assert!(revoked.status.success(), "{revoked:?}");
    assert_eq!((cluster.kept(0), cluster.kept(1)), (0, 0));
    let made = cluster.run(&["access-key", "create"]).await;
    assert!(text(&made).contains("the/secret+"), "{made:?}");
}

/// The key may be there: another node must not make a second one.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_may_be_recorded_ends_the_command() {
    let cluster = Cluster::start(Some("fabric"), &[Node::Unsure, Node::Leads]).await;
    let made = cluster.run(&["access-key", "create"]).await;
    assert!(!made.status.success(), "{made:?}");
    assert_eq!((cluster.kept(0), cluster.kept(1)), (1, 0));
    let said = String::from_utf8_lossy(&made.stderr);
    assert!(
        said.contains("whose secret nobody has, revoke it"),
        "{said}"
    );
}

/// Tenants and keyservers have certificates of the same authority. None of
/// them can stand in for a storage node and get the admin's request.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_is_no_storage_node_is_not_asked() {
    for role in [None, Some("keyserver")] {
        let cluster = Cluster::start(role, &[Node::Leads]).await;
        let made = cluster.run(&["access-key", "create"]).await;
        assert!(!made.status.success(), "{made:?}");
        assert_eq!(cluster.kept(0), 0);
    }
}
