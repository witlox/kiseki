use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use kiseki_audit::store::{AuditLog, AuditOps};
use kiseki_control::grpc::ControlGrpc;
use kiseki_gateway::tenant_key_cache::TenantKeyCache;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tower::ServiceExt as _;

use super::listener::{by_certificate, Shown};
use super::*;
use crate::cluster_control::access_keys::tests::Roots;
use crate::cluster_control::organizations::OrganizationsAdmin;
use crate::storage_admin::drains::tests::cluster;
use crate::web::aggregator::MetricsAggregator;
use crate::web::api::NodeInfo;
use crate::web::auth::AuthConfig;
use kiseki_common::cluster_nodes::{ClusterNodes, NodeAddresses};

/// What somebody types who wants a script in the page of an admin.
pub(super) const BAD: &str = "<script>alert(1)</script><img src=x onerror='a'>\"";

/// The certificate authority of a cluster, and what signs for it.
struct Ca(String, rcgen::Issuer<'static, rcgen::KeyPair>);

/// Somebody's certificate and key.
struct Id {
    pem: String,
    key: String,
    der: Vec<u8>,
}

impl Ca {
    fn new() -> Self {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        let key = rcgen::KeyPair::generate().unwrap();
        let pem = params.self_signed(&key).unwrap().pem();
        Self(pem, rcgen::Issuer::new(params, key))
    }

    /// `san` is what a node or a tenant has in its certificate.
    fn sign(&self, unit: &str, san: &str, serial: u64, until: i32) -> Id {
        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        if !san.is_empty() {
            let san = rcgen::SanType::URI(san.try_into().unwrap());
            params.subject_alt_names.push(san);
        }
        let named = &mut params.distinguished_name;
        named.push(rcgen::DnType::CommonName, "somebody");
        if !unit.is_empty() {
            named.push(rcgen::DnType::OrganizationalUnitName, unit);
        }
        params.serial_number = Some(serial.into());
        params.not_after = rcgen::date_time_ymd(until, 1, 1);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.1).unwrap();
        Id {
            pem: cert.pem(),
            key: key.serialize_pem(),
            der: cert.der().to_vec(),
        }
    }

    fn of(&self, unit: &str) -> Id {
        self.sign(unit, "", 7, 2099)
    }

    /// Who is not admitted, although the cluster gave each of them a certificate.
    fn strangers(&self) -> [(&'static str, Id); 6] {
        use kiseki_transport::roles;
        let tenant = "spiffe://kiseki/tenant/00000000-0000-0000-0000-000000000007";
        let node = "spiffe://cluster/fabric/node-2";
        let keys = "spiffe://cluster/keyserver/keys-1";
        let all = [
            ("a tenant", self.sign("", tenant, 7, 2099)),
            ("its admin", self.sign("tenant-admin", tenant, 7, 2099)),
            ("its receiver", self.sign("audit-receiver", tenant, 7, 2099)),
            ("a node", self.sign("fabric", node, 7, 2099)),
            ("a keyserver", self.sign("keyserver", keys, 7, 2099)),
            ("nobody", self.of("")),
        ];
        // Each is what it is called, for the rest of the cluster.
        let [tenant, admin, receiver, node, keys, _] = &all;
        assert!(roles::tenant_identity(&tenant.1.der).is_some());
        assert!(roles::tenant_admin_identity(&admin.1.der).is_some());
        assert!(roles::audit_receiver_identity(&receiver.1.der).is_some());
        assert!(roles::unique_cluster_role_id(&node.1.der, roles::ROLE_FABRIC).is_some());
        assert!(roles::unique_cluster_role_id(&keys.1.der, roles::ROLE_KEYSERVER).is_some());
        all
    }

    /// What a node listens with. The certificate 66 is revoked.
    fn tls(&self) -> Arc<rustls::ServerConfig> {
        let revoked = rcgen::RevokedCertParams {
            serial_number: 66.into(),
            revocation_time: rcgen::date_time_ymd(2026, 1, 1),
            reason_code: None,
            invalidity_date: None,
        };
        let list = rcgen::CertificateRevocationListParams {
            this_update: rcgen::date_time_ymd(2026, 1, 1),
            next_update: rcgen::date_time_ymd(2099, 1, 1),
            crl_number: 1.into(),
            issuing_distribution_point: None,
            revoked_certs: vec![revoked],
            key_identifier_method: rcgen::KeyIdMethod::Sha256,
        };
        let list = list.signed_by(&self.1).unwrap().pem().unwrap();
        let node = self.sign("fabric", "spiffe://cluster/fabric/node-1", 1, 2099);
        let tls = kiseki_transport::TlsConfig::server_config_with_crl(
            self.0.as_bytes(),
            node.pem.as_bytes(),
            node.key.as_bytes(),
            Some(list.as_bytes()),
        );
        Arc::new(tls.unwrap())
    }

    /// The listener of a node, as the runtime makes it.
    async fn serve(&self, ui: Ui) -> SocketAddr {
        let any = Some("127.0.0.1:0".parse().unwrap());
        let place = Place::take(Some(self.tls()), any).await;
        let place = place.unwrap();
        let Place::Own(listener, _) = &place else {
            panic!("no listener")
        };
        let addr = listener.local_addr().unwrap();
        let _ = place.page(ui, AuthConfig::default());
        addr
    }

    /// What `GET path` is answered with, to somebody with this certificate. `None`: nothing, for
    /// the handshake fails.
    async fn get(&self, addr: SocketAddr, id: Option<&Id>, path: &str) -> Option<String> {
        let stream = self.connect(addr, "127.0.0.1", id).await?;
        said(stream, path, "Connection: close\r\n").await
    }

    /// A connection of somebody at the address `from`.
    async fn connect(&self, addr: SocketAddr, from: &str, id: Option<&Id>) -> Option<Connection> {
        use rustls::pki_types::pem::PemObject as _;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        let mut roots = rustls::RootCertStore::empty();
        let ca = CertificateDer::from_pem_slice(self.0.as_bytes()).unwrap();
        roots.add(ca).unwrap();
        let tls = rustls::ClientConfig::builder().with_root_certificates(roots);
        let tls = match id {
            None => tls.with_no_client_auth(),
            Some(id) => {
                let cert = CertificateDer::from_pem_slice(id.pem.as_bytes()).unwrap();
                let key = PrivateKeyDer::from_pem_slice(id.key.as_bytes()).unwrap();
                tls.with_client_auth_cert(vec![cert], key).unwrap()
            }
        };
        let tcp = tokio::net::TcpSocket::new_v4().unwrap();
        tcp.bind(format!("{from}:0").parse().unwrap()).unwrap();
        let tcp = tcp.connect(addr).await.unwrap();
        let tls = tokio_rustls::TlsConnector::from(Arc::new(tls));
        let name = "localhost".try_into().unwrap();
        tls.connect(name, tcp).await.ok()
    }
}

type Connection = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

/// What `GET path` is answered with, until the other side ends the connection.
async fn said(mut stream: Connection, path: &str, more: &str) -> Option<String> {
    let ask = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{more}\r\n");
    stream.write_all(ask.as_bytes()).await.ok()?;
    let mut said = Vec::new();
    let read = stream.read_to_end(&mut said).await;
    let said = String::from_utf8_lossy(&said).into_owned();
    // In TLS 1.3 a client hears only now that its certificate was refused.
    (read.is_ok() || !said.is_empty()).then_some(said)
}

fn with_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// A node of a cluster of five, whose control plane is that node alone.
pub(super) async fn ui(tls: bool) -> Ui {
    let log = Arc::new(AuditLog::new());
    let storage = cluster(5, Arc::clone(&log) as _).await;
    let store = Arc::clone(&storage.maintenance.as_ref().unwrap().store);
    let nodes = |id| {
        let at = NodeAddresses {
            raft: format!("host-{id}:9300"),
            metrics: Some(format!("host-{id}:9090")),
            ..NodeAddresses::default()
        };
        (id, at)
    };
    let nodes = ClusterNodes::new((1..=5).map(nodes).collect());
    let services = Arc::new(OnceLock::new());
    let ttl = std::time::Duration::from_secs(60);
    let keys = TenantKeyCache::new(Arc::new(Roots::default()), Arc::new(|| None), ttl);
    let organizations = OrganizationsAdmin {
        registry: Arc::clone(&storage.maintenance.as_ref().unwrap().registry),
        store: Arc::clone(&store),
        keys: Arc::new(keys),
    };
    let handlers = Services {
        storage: Arc::new(storage),
        control: Arc::new(ControlGrpc::new().with_organizations(Arc::new(organizations))),
    };
    assert!(services.set(handlers).is_ok());
    let node = UiState {
        aggregator: Arc::new(
            MetricsAggregator::new("host-1:9090".into(), 10).with_nodes(1, nodes.clone()),
        ),
        metrics_encode: Arc::new(String::new),
        diagnostics: crate::web::events::new_shared(),
        log_store: None,
        node_info: NodeInfo {
            node_id: 1,
            s3_addr: String::new(),
            nfs_addr: String::new(),
            metrics_addr: String::new(),
            nodes,
        },
        compositions: None,
        local_chunk_store: None,
        small_objects: None,
        cluster_control: Some(Arc::new(store.state())),
        cluster_control_store: Some(store),
        rights: None,
        audit: Some(log as Arc<dyn AuditOps + Send + Sync>),
        master_keys: Arc::default(),
        key_status: Arc::default(),
        access_requests: None,
        drain: None,
        auth: AuthConfig::default(),
    };
    Ui {
        node,
        services,
        port: 9443,
        tls,
    }
}

/// A record of the system, or of a tenant.
pub(super) fn event(number: u64, tenant: Option<u128>) -> kiseki_audit::AuditEvent {
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
    let whose = if tenant.is_some() { "tenant" } else { "system" };
    kiseki_audit::AuditEvent {
        sequence: kiseki_common::ids::SequenceNumber(0),
        timestamp: DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 1,
                logical: 0,
                node_id: kiseki_common::ids::NodeId(1),
            },
            wall: WallTime {
                millis_since_epoch: 1,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        },
        event_type: kiseki_audit::AuditEventType::AdminAction,
        tenant_id: tenant.map(|id| kiseki_common::ids::OrgId(uuid::Uuid::from_u128(id))),
        actor: kiseki_audit::AuditText::of_record(BAD.into()),
        description: kiseki_audit::AuditText::of_record(format!("{whose} {number}.")),
        origin_node: None,
    }
}

pub(super) fn open() -> AuthConfig {
    AuthConfig {
        admin_auth_disabled: true,
        ..AuthConfig::default()
    }
}

pub(super) async fn answer(page: Router, path: &str) -> (Response, String) {
    let ask = Request::get(path).body(Body::empty()).unwrap();
    let (head, body) = page.oneshot(ask).await.unwrap().into_parts();
    let body = axum::body::to_bytes(body, 1 << 24).await.unwrap();
    let text = String::from_utf8_lossy(&body).into_owned();
    (Response::from_parts(head, Body::empty()), text)
}

/// The page, as it is given to whoever has this certificate.
async fn as_shown(ui: Ui, id: &Id, path: &str) -> (StatusCode, String) {
    let shown = Shown(id.der.as_slice().into());
    let page = with_tls(ui).layer(Extension(shown));
    let (head, body) = answer(page, path).await;
    (head.status(), body)
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_certificate_of_the_cluster_there_is_no_handshake() {
    with_provider();
    let ca = Ca::new();
    let addr = ca.serve(ui(true).await).await;
    let admin = ca.of("admin");
    let said = ca.get(addr, Some(&admin), "/ui").await.expect("an answer");
    assert!(said.starts_with("HTTP/1.1 200 "), "{said}");

    assert_eq!(ca.get(addr, None, "/ui").await, None, "without one");
    let other = Ca::new().of("admin");
    assert_eq!(ca.get(addr, Some(&other), "/ui").await, None, "another CA");
    let revoked = ca.sign("admin", "", 66, 2099);
    assert_eq!(ca.get(addr, Some(&revoked), "/ui").await, None, "revoked");
    let old = ca.sign("admin", "", 7, 2026);
    assert_eq!(ca.get(addr, Some(&old), "/ui").await, None, "expired");

    // And nothing at all over plain HTTP.
    let mut plain = tokio::net::TcpStream::connect(addr).await.unwrap();
    plain
        .write_all(b"GET /ui HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut said = Vec::new();
    let _ = plain.read_to_end(&mut said).await;
    assert!(!said.starts_with(b"HTTP"), "{said:?}");
}

const PATHS: &[&str] = &[
    "/ui",
    "/ui/",
    "/ui/ui.js",
    "/ui/ui.css",
    "/ui/logo.png",
    "/ui/history",
    "/ui/panel/health",
    "/ui/panel/nothing",
    "/ui/nothing",
];

#[tokio::test(flavor = "multi_thread")]
async fn only_admins_and_sres_are_let_in() {
    with_provider();
    let ca = Ca::new();
    let ui = ui(true).await;
    let addr = ca.serve(ui.clone()).await;
    for (who, id) in ca.strangers() {
        let said = ca.get(addr, Some(&id), "/ui").await;
        let said = said.unwrap_or_else(|| panic!("{who}: the cluster knows it"));
        assert!(said.starts_with("HTTP/1.1 403 "), "{who}: {said}");
        for path in PATHS {
            let (status, said) = as_shown(ui.clone(), &id, path).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{who} {path}");
            assert!(!said.contains('<'), "{who} {path}: {said}");
        }
    }
    for unit in ["admin", "sre-on-call", "sre-incident-response"] {
        let said = ca.get(addr, Some(&ca.of(unit)), "/ui").await.unwrap();
        assert!(said.starts_with("HTTP/1.1 200 "), "{unit}: {said}");
    }
}

/// Somebody whom the cluster knows, and who has no role here, cannot keep an admin out.
#[tokio::test(flavor = "multi_thread")]
async fn who_is_not_let_in_holds_few_connections_and_not_for_long() {
    with_provider();
    let ca = Ca::new();
    let addr = ca.serve(ui(true).await).await;
    let [(_, tenant), ..] = ca.strangers();
    let mut held = Vec::new();
    for _ in 0..40 {
        held.extend(ca.connect(addr, "127.0.0.1", Some(&tenant)).await);
    }
    assert!(held.len() <= 16, "{} connections", held.len());
    // The refusal ends the connection, although nobody has asked for that.
    let refused = held.pop().expect("a connection");
    let refused = tokio::time::timeout(Duration::from_secs(5), said(refused, "/ui", ""));
    let refused = refused.await.expect("the connection stays").unwrap();
    assert!(refused.starts_with("HTTP/1.1 403 "), "{refused}");
    let admin = ca.connect(addr, "127.0.0.2", Some(&ca.of("admin"))).await;
    let admin = said(admin.unwrap(), "/ui", "Connection: close\r\n").await;
    assert!(admin.unwrap().starts_with("HTTP/1.1 200 "));
}

#[tokio::test(flavor = "multi_thread")]
async fn there_are_only_so_many_connections() {
    with_provider();
    let ca = Ca::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let page = with_tls(ui(true).await);
    tokio::spawn(listener::serve(listener, ca.tls(), page, 1));
    let admin = ca.of("admin");
    let mut first = ca.connect(addr, "127.0.0.1", Some(&admin)).await.unwrap();
    first
        .write_all(b"GET /ui HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    assert!(first.read(&mut [0; 64]).await.unwrap() > 0);
    let second = ca.get(addr, Some(&admin), "/ui").await.unwrap_or_default();
    assert_eq!(second, "", "a second one");
    drop(first);
    let begun = std::time::Instant::now();
    while !ca
        .get(addr, Some(&admin), "/ui")
        .await
        .is_some_and(|said| said.contains("200 OK"))
    {
        assert!(
            begun.elapsed() < Duration::from_secs(5),
            "its place stays taken"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A connection stays open for longer than the certificate is good.
#[tokio::test]
async fn a_certificate_counts_only_as_long_as_it_is_valid() {
    let ca = Ca::new();
    let asked = |until| {
        let id = ca.sign("admin", "", 7, until);
        let page = Router::new()
            .route("/ui", get(|| async { "shown" }))
            .layer(from_fn(by_certificate))
            .layer(Extension(Shown(id.der.as_slice().into())));
        async { answer(page, "/ui").await.0.status() }
    };
    assert_eq!(asked(2099).await, StatusCode::OK);
    assert_eq!(asked(2026).await, StatusCode::FORBIDDEN);
    // Nothing that a client can send takes the place of one.
    let bare = Router::new()
        .route("/ui", get(|| async { "shown" }))
        .layer(from_fn(by_certificate));
    assert_eq!(answer(bare, "/ui").await.0.status(), StatusCode::FORBIDDEN);
}

/// An SRE gets what `role_may_call` and `ControlService` give that role, and nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn each_role_sees_what_it_may_ask_for() {
    let ca = Ca::new();
    let ui = ui(true).await;
    let for_sres = ["health", "nodes", "devices", "shards"];
    for (unit, sees_all) in [
        ("admin", true),
        ("sre-on-call", false),
        ("sre-incident-response", false),
    ] {
        let id = ca.of(unit);
        let (status, page) = as_shown(ui.clone(), &id, "/ui").await;
        assert_eq!(status, StatusCode::OK);
        for panel in PANELS {
            let sees = sees_all || for_sres.contains(&panel.id);
            let tab = format!("href=\"#{}\"", panel.id);
            assert_eq!(page.contains(&tab), sees, "{unit}: {}", panel.id);
            let path = format!("/ui/panel/{}", panel.id);
            let (status, said) = as_shown(ui.clone(), &id, &path).await;
            let wanted = if sees {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            };
            assert_eq!(status, wanted, "{unit}: {}: {said}", panel.id);
            assert_eq!(said.contains("Read from node 1 at 20"), sees, "{said}");
        }
    }
}

/// The page shows, and changes nothing. That holds by the names of the calls, and the services
/// have a call of each name.
#[test]
fn no_panel_changes_anything() {
    let storage =
        include_str!("../../../../../specs/architecture/proto/kiseki/v1/storage_admin.proto");
    let control = include_str!("../../../../../specs/architecture/proto/kiseki/v1/control.proto");
    for panel in PANELS {
        for rpc in panel.reads {
            let (name, service) = match rpc {
                Rpc::Storage(name) => (name, storage),
                Rpc::Control(name) => (name, control),
            };
            assert!(
                name.starts_with("Get") || name.starts_with("List"),
                "{name}"
            );
            assert!(service.contains(&format!("rpc {name}(")), "{name}");
        }
        assert!(panel.is_for(AdminRole::ClusterAdmin), "{}", panel.id);
    }
}

/// A panel that asks for more than the table says gets nothing, and neither does a role that may
/// not call it.
#[tokio::test(flavor = "multi_thread")]
async fn a_panel_asks_only_for_what_the_table_says() {
    let ui = ui(true).await;
    let services = ui.services.get().unwrap();
    let leaf = |unit| Caller::Certificate {
        leaf: Ca::new().of(unit).der.as_slice().into(),
        role: match unit {
            "admin" => AdminRole::ClusterAdmin,
            _ => AdminRole::SreOnCall,
        },
    };
    let find = |id| PANELS.iter().find(|panel| panel.id == id).unwrap();
    let asks = |caller: &Caller, panel, rpc| {
        let look = Look {
            ui: &ui,
            services,
            caller,
            panel,
        };
        look.request(rpc, ()).map_err(|why| why.code())
    };
    let (admin, sre) = (leaf("admin"), leaf("sre-on-call"));
    let drain = Rpc::Storage("DrainNode");
    let refused = asks(&admin, find("nodes"), drain).unwrap_err();
    assert_eq!(refused, tonic::Code::Internal);
    let holds = Rpc::Control("ListRetentionHolds");
    let refused = asks(&sre, find("holds"), holds).unwrap_err();
    assert_eq!(refused, tonic::Code::PermissionDenied);

    let asked = asks(&admin, find("holds"), holds).unwrap();
    let who = asked.extensions().get::<AuthenticatedIdentity>().unwrap();
    assert_eq!(who.0, "CN=somebody");
    let shards = Rpc::Storage("ListShards");
    let asked = asks(&sre, find("shards"), shards).unwrap();
    let who = asked.extensions().get::<AdminIdentity>().unwrap();
    assert_eq!(who.0, "CN=somebody (sre-on-call)");
}

fn is_guarded(head: &Response, path: &str) {
    let of = |name: &str| head.headers()[name].to_str().unwrap().to_owned();
    let policy = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
                  connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
    assert_eq!(of("content-security-policy"), policy, "{path}");
    assert_eq!(of("x-content-type-options"), "nosniff", "{path}");
    assert_eq!(of("referrer-policy"), "no-referrer", "{path}");
    assert_eq!(of("cache-control"), "no-store", "{path}");
}

/// Also on what is refused.
#[tokio::test(flavor = "multi_thread")]
async fn every_answer_tells_the_browser_to_trust_nothing_else() {
    let ui = ui(false).await;
    let id = Ca::new().of("admin");
    let shown = Extension(Shown(id.der.as_slice().into()));
    let all = [
        without_tls(ui.clone(), open()),
        without_tls(ui.clone(), AuthConfig::default()),
        with_tls(ui.clone()),
        with_tls(ui.clone()).layer(shown),
        elsewhere(),
    ];
    for page in all {
        for path in PATHS {
            is_guarded(&answer(page.clone(), path).await.0, path);
            let ask = Request::post(*path).body(Body::empty()).unwrap();
            let posted = page.clone().oneshot(ask).await.unwrap();
            assert!(!posted.status().is_success(), "{path}");
            is_guarded(&posted, path);
        }
    }
}

/// On a cluster with TLS, the port of the metrics has no page, and says where to look.
#[tokio::test(flavor = "multi_thread")]
async fn with_tls_the_metrics_port_has_no_page() {
    with_provider();
    let ca = Ca::new();
    let node = ca.of("fabric");
    let tls = kiseki_transport::TlsConfig::server_config(
        ca.0.as_bytes(),
        node.pem.as_bytes(),
        node.key.as_bytes(),
    );
    let tls = Some(Arc::new(tls.unwrap()));
    let any = Some("127.0.0.1:0".parse().unwrap());
    for addr in [None, any] {
        let place = Place::take(tls.clone(), addr).await.unwrap();
        let page = place.page(ui(true).await, open());
        for path in PATHS {
            let (head, said) = answer(page.clone(), path).await;
            assert_eq!(head.status(), StatusCode::NOT_FOUND, "{path}");
            assert!(said.contains("KISEKI_UI_ADDR"), "{said}");
        }
    }
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let taken = Some(other.local_addr().unwrap());
    assert!(Place::take(tls, taken).await.is_err());
}

/// Without TLS the page is on the metrics port, for whoever may read `/admin`, and says so.
#[tokio::test(flavor = "multi_thread")]
async fn without_tls_the_page_says_that_there_are_no_certificates() {
    let any = Some("127.0.0.1:0".parse().unwrap());
    let place = Place::take(None, any).await.unwrap();
    let page = place.page(ui(false).await, open());
    let (head, said) = answer(page, "/ui").await;
    assert_eq!(head.status(), StatusCode::OK);
    assert!(said.contains("This cluster has no certificates."), "{said}");

    let with_token = AuthConfig {
        admin_token: Some(Arc::new("secret".into())),
        ..AuthConfig::default()
    };
    let page = without_tls(ui(false).await, with_token);
    for path in PATHS {
        let (head, _) = answer(page.clone(), path).await;
        assert_eq!(head.status(), StatusCode::UNAUTHORIZED, "{path}");
    }

    let ca = Ca::new();
    let (_, said) = as_shown(ui(true).await, &ca.of("admin"), "/ui").await;
    assert!(!said.contains("no certificates"), "{said}");
}

/// The browser asks nobody but this server for anything, and nothing is inside the page that the
/// policy would have to allow.
#[tokio::test(flavor = "multi_thread")]
async fn everything_comes_from_this_server() {
    let page = without_tls(ui(false).await, open());
    for path in ["/ui", "/ui/ui.js", "/ui/ui.css"] {
        let (_, said) = answer(page.clone(), path).await;
        // The name of a format. Nobody fetches it.
        let said = said.replace("\"http://www.w3.org/2000/svg\"", "");
        for other in ["http:", "https:", "\"//", "'//", "url(", "@import"] {
            assert!(!said.contains(other), "{path} has {other}");
        }
    }
    for path in PATHS.iter().chain(&["/ui/panel/nodes", "/ui/panel/shards"]) {
        let (head, said) = answer(page.clone(), path).await;
        let kind = head.headers()["content-type"].to_str().unwrap().to_owned();
        if !kind.starts_with("text/html") {
            continue;
        }
        for inside in [
            "<style",
            "style=",
            "<script>",
            " onclick",
            " onload",
            "javascript:",
        ] {
            assert!(!said.contains(inside), "{path} has {inside}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_still_starts_says_so() {
    let mut ui = ui(false).await;
    ui.services = Arc::default();
    let page = without_tls(ui, open());
    let (head, said) = answer(page, "/ui/panel/health").await;
    assert_eq!(head.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(said.contains("still starting"), "{said}");
}
