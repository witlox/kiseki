//! ADR-058: a tenant's admin makes an S3 access key with `kiseki-admin`, and
//! a client that has only the key uses S3 on every node of a TLS cluster.
//!
//! The client is `curl --aws-sigv4`, so that the signature is not our own.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use cucumber::{then, when};

use super::client_mount;
use super::cluster_harness::ClusterHarness;
use crate::KisekiWorld;

/// An access key, and the tenant whose it is.
#[derive(Clone, Debug, Default)]
pub struct Key {
    pub(super) tenant: String,
    id: String,
    secret: String,
}

/// What a scenario has made.
#[derive(Debug, Default)]
pub struct S3Keys {
    pub(super) keys: Vec<Key>,
    pub(super) bucket: String,
    /// The object's id that was replaced.
    replaced: String,
}

impl S3Keys {
    /// For a scenario about a bucket that is there, and about no key.
    pub(super) fn about(tenant: &str, bucket: &str) -> Self {
        let key = Key {
            tenant: tenant.to_owned(),
            ..Key::default()
        };
        Self {
            keys: vec![key],
            bucket: bucket.to_owned(),
            replaced: String::new(),
        }
    }
}

pub(super) const CONTENT: &str = "what the key's tenant stored";

pub(super) fn cluster(w: &KisekiWorld) -> &ClusterHarness {
    let guard = w.cluster.cluster_guard.as_ref();
    guard.expect("a 3-node mTLS cluster")
}

/// `kiseki-admin <args>` as the admin of `tenant`, asking the nodes from
/// `first` on: what it prints, or why it failed.
pub(super) fn admin(
    w: &KisekiWorld,
    tenant: &str,
    first: usize,
    args: &[&str],
) -> Result<serde_json::Value, String> {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    admin_with(w, &certs.mint_tenant_admin_cert(tenant), first, args)
}

/// As [`admin`], with this certificate.
pub(super) fn admin_with(
    w: &KisekiWorld,
    admin: &super::mtls_certs::TenantClientCert,
    first: usize,
    args: &[&str],
) -> Result<serde_json::Value, String> {
    let told = admin_says(w, admin, first, args)?;
    Ok(serde_json::from_str(told.trim()).expect("JSON"))
}

/// What the command prints, as it is.
pub(super) fn admin_says(
    w: &KisekiWorld,
    admin: &super::mtls_certs::TenantClientCert,
    first: usize,
    args: &[&str],
) -> Result<String, String> {
    let (said, ended) = admin_ends(w, admin, first, args);
    ended.map(|()| said)
}

/// What the command prints, also if it ends with an error. All other scenarios wait for it.
pub(super) fn admin_ends(
    w: &KisekiWorld,
    admin: &super::mtls_certs::TenantClientCert,
    first: usize,
    args: &[&str],
) -> (String, Result<(), String>) {
    Asked::new(w, admin, first, args).run()
}

/// As [`admin_with`], for a command that takes long: meanwhile the other scenarios go on.
pub(super) async fn admin_beside(
    w: &KisekiWorld,
    admin: &super::mtls_certs::TenantClientCert,
    first: usize,
    args: &[&str],
) -> Result<serde_json::Value, String> {
    let asked = Asked::new(w, admin, first, args);
    let ran = tokio::task::spawn_blocking(move || asked.run()).await;
    let (said, ended) = ran.expect("run kiseki-admin");
    ended.map(|()| serde_json::from_str(said.trim()).expect("JSON"))
}

/// A command that is ready to run, with the files that it reads.
struct Asked {
    command: Command,
    _files: tempfile::TempDir,
}

impl Asked {
    fn run(mut self) -> (String, Result<(), String>) {
        let out = self.command.output().expect("run kiseki-admin");
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let ended = out.status.success().then_some(());
        (text(&out.stdout), ended.ok_or_else(|| text(&out.stderr)))
    }

    fn new(
        w: &KisekiWorld,
        admin: &super::mtls_certs::TenantClientCert,
        first: usize,
        args: &[&str],
    ) -> Self {
        let cluster = cluster(w);
        let certs = cluster.mtls_certs().expect("an mTLS cluster");
        let dir = tempfile::tempdir().expect("a directory");
        let write = |name: &str, pem: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, pem).expect("written");
            path
        };
        let nodes = cluster.running_nodes().map(|n| n.ports.grpc_data);
        let mut nodes: Vec<_> = nodes.map(|port| format!("localhost:{port}")).collect();
        nodes.rotate_left(first);
        let bin = crate::steps::keyserver_fixture::find_admin_binary().expect("kiseki-admin");
        let trusted = w.people.trusted();
        let mut command = Command::new(bin);
        command
            .env_clear()
            .envs(trusted.map(|ca| ("KISEKI_IDP_FETCH_CA", ca)))
            .arg("--json")
            .args(args)
            .args(if args.contains(&"--control") {
                Vec::new()
            } else {
                vec!["--control".to_owned(), nodes.join(",")]
            })
            .arg("--ca")
            .arg(certs.ca_path())
            .arg("--cert")
            .arg(write("cert.pem", &admin.cert_pem))
            .arg("--key")
            .arg(write("key.pem", &admin.key_pem));
        Self {
            command,
            _files: dir,
        }
    }
}

/// `kiseki-admin access-key <args>`, as [`admin`].
fn access_key(w: &KisekiWorld, tenant: &str, first: usize, args: &[&str]) -> serde_json::Value {
    let args = [&["access-key"], args].concat();
    admin(w, tenant, first, &args).expect("access-key")
}

/// A file for `kiseki-admin rights set`.
pub(super) fn rights_file(text: &str) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().expect("a file");
    std::io::Write::write_all(&mut file, text.as_bytes()).expect("written");
    file
}

/// What a new bucket gets for scenarios that are not about rights.
pub(crate) const OPEN: &str = "allow anyone read,write,delete,list,add,pass this,files,directories";

/// The tenant's admin lets anyone in it make buckets. A new one has `new` beside its
/// maker's entry, which a request without an identity does not get: `nobody` shuts it.
/// The tenant had no settings before.
pub(crate) fn anyone_makes_buckets(w: &KisekiWorld, tenant: &str, new: &str) {
    let text = format!("who-makes-buckets:\nallow anyone add this\nnew-bucket:\n{new}\n");
    let file = rights_file(&text);
    let path = file.path().to_str().expect("a path");
    admin(w, tenant, 1, &["rights", "set", "--tenant", path]).expect("rights set");
}

fn new_key(w: &KisekiWorld, tenant: &str, first: usize) -> Key {
    let made = access_key(w, tenant, first, &["create"]);
    let field = |name: &str| made[name].as_str().expect(name).to_owned();
    Key {
        tenant: tenant.to_owned(),
        id: field("access_key_id"),
        secret: field("secret_access_key"),
    }
}

pub(super) const PROVIDER: &str = "https://login.example.org";

/// The example key of RFC 7517, appendix A.1.
const KEY_SET: &str = r#"{"keys":[{"kty":"EC","crv":"P-256","kid":"1","use":"sig",
    "x":"MKBCTNIcKUSDii11ySs3526iDZ8AiTo7Tu6KPAqv7D4",
    "y":"4Etl6SRW2YiLUrN5vfvVHuhp7x8PxltmWWlbbM4IFyM"}]}"#;

pub(super) fn identity_provider(w: &KisekiWorld, args: &[&str]) -> serde_json::Value {
    let args = [&["identity-provider"], args].concat();
    admin(w, &w.s3_keys.keys[0].tenant, 1, &args).expect("identity-provider")
}

#[when("the tenant's admin enters an identity provider")]
async fn when_provider_entered(w: &mut KisekiWorld) {
    let file = rights_file(KEY_SET);
    let keys = file.path().to_str().expect("a path");
    let set = ["set", PROVIDER, "--audience", "kiseki", "--keys", keys];
    identity_provider(w, &set);
    let listed = identity_provider(w, &["list"]);
    let there = &listed["providers"][0];
    assert_eq!(there["issuer"], PROVIDER, "{listed}");
    assert_eq!(there["keys"], serde_json::json!(["1"]), "{listed}");
}

#[when("the tenant's admin removes the identity provider")]
async fn when_provider_removed(w: &mut KisekiWorld) {
    identity_provider(w, &["remove", PROVIDER]);
    let listed = identity_provider(w, &["list"]);
    assert_eq!(listed["providers"], serde_json::json!([]), "{listed}");
}

/// A request to node `node` without a certificate: its status and its body.
/// `CREATE` is a PUT that is to succeed only if nothing is there.
fn curl(
    w: &KisekiWorld,
    node: u64,
    key: Option<(&str, &str)>,
    request: (&str, &str, Option<&str>),
) -> (u16, String) {
    curl_in(w, node, key, None, request)
}

/// The same with a session token, which is signed with the rest.
pub(super) fn curl_in(
    w: &KisekiWorld,
    node: u64,
    key: Option<(&str, &str)>,
    session: Option<&str>,
    (method, path, body): (&str, &str, Option<&str>),
) -> (u16, String) {
    let cluster = cluster(w);
    let certs = cluster.mtls_certs().expect("an mTLS cluster");
    let port = cluster.node(node).ports.s3_http;
    let mut curl = Command::new("curl");
    curl.env_clear()
        .args(["--silent", "--show-error", "--max-time", "30"])
        .args(["--write-out", "\n%{http_code}"])
        .args(["--resolve", &format!("localhost:{port}:127.0.0.1")])
        .arg("--cacert")
        .arg(certs.ca_path());
    match method {
        "HEAD" => curl.arg("--head"),
        "CREATE" => curl.args(["--request", "PUT", "--header", "If-None-Match: *"]),
        method => curl.args(["--request", method]),
    };
    if let Some((id, secret)) = key {
        curl.args(["--aws-sigv4", "aws:amz:us-east-1:s3"])
            .args(["--user", &format!("{id}:{secret}")]);
    }
    if let Some(session) = session {
        curl.args(["--header", &format!("x-amz-security-token: {session}")]);
    }
    if let Some(body) = body {
        curl.args(["--data-binary", body]);
    }
    let out: Output = curl
        .arg(format!("https://localhost:{port}{path}"))
        .output()
        .expect("run curl");
    let told = String::from_utf8_lossy(&out.stdout).into_owned();
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "curl {method} {path}: {why}");
    let (body, status) = told.rsplit_once('\n').expect("a status");
    (status.parse().expect("a number"), body.to_owned())
}

/// As [`curl`], until it answers `wanted` or `within` is over. A cluster that
/// has just started, or a node that lags behind, may ask to try again.
async fn curl_until(
    w: &KisekiWorld,
    node: u64,
    key: Option<(&str, &str)>,
    request: (&str, &str, Option<&str>),
    (wanted, within): (u16, Duration),
) -> String {
    let until = Instant::now() + within;
    loop {
        let (status, body) = curl(w, node, key, request);
        if status == wanted {
            return body;
        }
        let (method, path, _) = request;
        assert!(
            Instant::now() < until,
            "node {node}: {method} {path} answers {status} and not {wanted}: {body}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

pub(super) const NODES: [u64; 3] = [1, 2, 3];
const SOON: Duration = Duration::from_secs(20);

fn parts(key: &Key) -> (&str, &str) {
    (&key.id, &key.secret)
}

/// One key of each, asked for from another node first: at most one of them
/// leads the control plane, so the command has to find it.
#[when("the admins of two tenants make S3 access keys with kiseki-admin")]
async fn when_keys_are_made(w: &mut KisekiWorld) {
    let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let keys = [(a, 0), (b, 1), (a, 2)];
    let keys = keys.map(|(tenant, first)| new_key(w, &tenant.to_string(), first));
    let listed = access_key(w, &keys[0].tenant, 0, &["list"]).to_string();
    assert!(listed.contains(&keys[0].id) && listed.contains(&keys[2].id));
    assert!(!listed.contains(&keys[1].id), "another tenant's key");
    for key in &keys {
        assert!(!listed.contains(&key.secret), "a list has no secrets");
    }
    w.s3_keys.keys = keys.to_vec();
    w.s3_keys.bucket = format!("keys-{}", uuid::Uuid::new_v4().simple());
}

#[then(
    "a client that has only the first tenant's key stores an object and reads it from every node"
)]
async fn then_the_key_works(w: &mut KisekiWorld) {
    let key = &w.s3_keys.keys[0];
    let bucket = format!("/{}", w.s3_keys.bucket);
    let object = format!("{bucket}/k");
    anyone_makes_buckets(w, &key.tenant, OPEN);
    curl_until(w, 1, Some(parts(key)), ("PUT", &bucket, None), (200, SOON)).await;
    let put = ("PUT", object.as_str(), Some(CONTENT));
    curl_until(w, 1, Some(parts(key)), put, (200, SOON)).await;
    // The tenant's other key is as good.
    for (node, key) in NODES.into_iter().zip([0, 2, 0]) {
        let key = parts(&w.s3_keys.keys[key]);
        let read = curl_until(w, node, Some(key), ("GET", &object, None), (200, SOON)).await;
        assert_eq!(read, CONTENT, "from node {node}");
    }
}

/// Conditional writes and deletes wait for the shard's leader. One node leads
/// it, so the others have to forward them.
#[then("every node takes a conditional write and a delete with that key")]
async fn then_every_node_changes(w: &mut KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    for node in NODES {
        let object = format!("/{}/from-{node}", w.s3_keys.bucket);
        let create = ("CREATE", object.as_str(), Some(CONTENT));
        curl_until(w, node, key, create, (200, SOON)).await;
        let (again, body) = curl(w, node, key, create);
        assert_eq!(again, 412, "node {node}: {body}");
        let get = ("GET", object.as_str(), None);
        let read = curl_until(w, node, key, get, (200, SOON)).await;
        assert_eq!(read, CONTENT, "from node {node}");
        let delete = ("DELETE", object.as_str(), None);
        curl_until(w, node, key, delete, (204, SOON)).await;
        curl_until(w, node, key, get, (404, SOON)).await;
    }
}

#[then("no node serves it without a key, with another secret, or to the other tenant's key")]
async fn then_nobody_else(w: &mut KisekiWorld) {
    let object = format!("/{}/k", w.s3_keys.bucket);
    let get = ("GET", object.as_str(), None);
    let [own, other, _] = &w.s3_keys.keys[..] else {
        panic!("three keys");
    };
    for node in NODES {
        for (key, status, code) in [
            (None, 403, "AccessDenied"),
            (
                Some((own.id.as_str(), other.secret.as_str())),
                403,
                "SignatureDoesNotMatch",
            ),
            (Some(parts(other)), 404, ""),
        ] {
            let (told, body) = curl(w, node, key, get);
            assert_eq!(told, status, "node {node}: {body}");
            assert!(body.contains(code), "node {node}: {body}");
            assert!(!body.contains(CONTENT), "node {node}");
        }
    }
}

#[when("the first tenant's admin revokes that key with kiseki-admin")]
async fn when_revoked(w: &mut KisekiWorld) {
    let key = &w.s3_keys.keys[0];
    access_key(w, &key.tenant, 1, &["revoke", &key.id]);
}

/// ADR-058 D5: within 60 s; at once on a node that hears the leader.
#[then("every node refuses the key within 60 seconds, and still takes the tenant's other one")]
async fn then_refused(w: &mut KisekiWorld) {
    let object = format!("/{}/k", w.s3_keys.bucket);
    let get = ("GET", object.as_str(), None);
    let [revoked, _, other] = &w.s3_keys.keys[..] else {
        panic!("three keys");
    };
    let limit = Duration::from_secs(60);
    for node in NODES {
        let told = curl_until(w, node, Some(parts(revoked)), get, (403, limit)).await;
        assert!(told.contains("InvalidAccessKeyId"), "node {node}: {told}");
        let read = curl_until(w, node, Some(parts(other)), get, (200, SOON)).await;
        assert_eq!(read, CONTENT, "from node {node}");
    }
}

/// The ids of the bucket's objects that no name leads to.
fn unnamed(w: &KisekiWorld, first: usize) -> Vec<String> {
    let (tenant, bucket) = (&w.s3_keys.keys[0].tenant, &w.s3_keys.bucket);
    let listed = admin(w, tenant, first, &["unnamed", "list", bucket]).expect("unnamed list");
    let listed = listed.as_array().expect("a list");
    let id = |object: &serde_json::Value| {
        assert_eq!(object["replaced"], true, "{object}");
        object["id"].as_str().expect("an id").to_owned()
    };
    listed.iter().map(id).collect()
}

#[when("a tenant replaces an S3 object with another one")]
async fn when_replaced(w: &mut KisekiWorld) {
    let tenants = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()];
    let keys = tenants.map(|tenant| new_key(w, &tenant.to_string(), 0));
    w.s3_keys.keys = keys.to_vec();
    w.s3_keys.bucket = format!("names-{}", uuid::Uuid::new_v4().simple());
    let bucket = format!("/{}", w.s3_keys.bucket);
    let object = format!("{bucket}/k");
    let key = Some(parts(&w.s3_keys.keys[0]));
    anyone_makes_buckets(w, &w.s3_keys.keys[0].tenant, OPEN);
    curl_until(w, 1, key, ("PUT", &bucket, None), (200, SOON)).await;
    for content in ["the first", "the second"] {
        let put = ("PUT", object.as_str(), Some(content));
        curl_until(w, 1, key, put, (200, SOON)).await;
    }
    let [replaced] = &unnamed(w, 1)[..] else {
        panic!("one object without a name: {:?}", unnamed(w, 1));
    };
    w.s3_keys.replaced = replaced.clone();
}

#[then("no node serves the replaced version by its ETag, or removes anything by it")]
async fn then_no_way_in(w: &mut KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    let bucket = format!("/{}", w.s3_keys.bucket);
    let by_id = format!("{bucket}/{}", w.s3_keys.replaced);
    let by_name = format!("{bucket}/k");
    for node in NODES {
        let read = ("GET", by_name.as_str(), None);
        assert_eq!(
            curl_until(w, node, key, read, (200, SOON)).await,
            "the second"
        );
        let (status, body) = curl(w, node, key, ("GET", &by_id, None));
        assert_eq!(status, 404, "node {node}: {body}");
        let (status, body) = curl(w, node, key, ("DELETE", &by_id, None));
        assert_eq!(status, 204, "node {node}: {body}");
    }
    assert_eq!(unnamed(w, 2), [w.s3_keys.replaced.as_str()]);
}

#[then("the admin of another tenant can neither list it, name it nor remove it")]
async fn then_not_another_admin(w: &mut KisekiWorld) {
    let (stranger, bucket) = (&w.s3_keys.keys[1].tenant, &w.s3_keys.bucket);
    let id = &w.s3_keys.replaced;
    for args in [
        &["unnamed", "list", bucket][..],
        &["unnamed", "name", bucket, id, "mine"],
        &["unnamed", "remove", bucket, id],
    ] {
        let told = admin(w, stranger, 0, args);
        let why = told.expect_err("another tenant's admin");
        assert!(why.contains("namespace"), "{args:?}: {why}");
    }
    assert_eq!(unnamed(w, 0), [w.s3_keys.replaced.as_str()]);
}

#[when("the tenant's admin gives the replaced version a name with kiseki-admin")]
async fn when_named(w: &mut KisekiWorld) {
    let (tenant, bucket) = (&w.s3_keys.keys[0].tenant, &w.s3_keys.bucket);
    let id = &w.s3_keys.replaced;
    let taken = admin(w, tenant, 1, &["unnamed", "name", bucket, id, "k"]);
    assert!(taken.is_err(), "the name of another object: {taken:?}");
    let named = admin(w, tenant, 1, &["unnamed", "name", bucket, id, "back"]);
    let named = named.expect("unnamed name");
    assert_eq!(named["old_removed"], true, "{named}");
}

#[then("every node serves both versions by their names, and no object is without one")]
async fn then_both(w: &mut KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    for node in NODES {
        for (name, content) in [("k", "the second"), ("back", "the first")] {
            let path = format!("/{}/{name}", w.s3_keys.bucket);
            let read = curl_until(w, node, key, ("GET", &path, None), (200, SOON)).await;
            assert_eq!(read, content, "{name} from node {node}");
        }
    }
    assert!(unnamed(w, 2).is_empty());
}

/// How long a change of a bucket's rights may take to count everywhere (I-Acc9).
const RIGHTS_COUNT: Duration = Duration::from_secs(60);

/// `kiseki-admin rights set` with these entries in the place of what is there.
pub(super) fn set_rights(w: &KisekiWorld, entries: &str) {
    let (tenant, bucket) = (&w.s3_keys.keys[0].tenant, &w.s3_keys.bucket);
    let there = admin(w, tenant, 1, &["rights", "show", bucket]).expect("rights show");
    let text = match there["change"].as_str().filter(|change| !change.is_empty()) {
        Some(change) => format!("change {change}\n{entries}"),
        None => entries.to_owned(),
    };
    let file = rights_file(&text);
    let path = file.path().to_str().expect("a path");
    admin(w, tenant, 1, &["rights", "set", bucket, path]).expect("rights set");
}

/// The bucket's own list.
pub(super) fn rights(w: &KisekiWorld) -> serde_json::Value {
    let (tenant, bucket) = (&w.s3_keys.keys[0].tenant, &w.s3_keys.bucket);
    let there = admin(w, tenant, 1, &["rights", "show", bucket]).expect("rights show");
    there["list"].clone()
}

/// `kiseki-admin rights policy` for the bucket, by the tenant's admin.
pub(super) fn policy(
    w: &KisekiWorld,
    step: &str,
    file: Option<&str>,
) -> Result<serde_json::Value, String> {
    let (tenant, bucket) = (&w.s3_keys.keys[0].tenant, &*w.s3_keys.bucket);
    let mut args = vec!["rights", "policy", step, bucket];
    args.extend(file);
    admin(w, tenant, 1, &args)
}

/// An operator makes a bucket for a tenant whose admin has set nothing: nobody has any
/// right there.
async fn bucket_without_a_list(w: &KisekiWorld, tenant: &str, bucket: &str) {
    let create = serde_json::json!({
        "namespace_id": bucket, "tenant_id": tenant, "shards": 1,
    });
    let deadline = std::time::Instant::now() + SOON;
    loop {
        let mut last = String::new();
        // Only the leader of the control plane makes it.
        for node in NODES {
            let node = cluster(w).node(node);
            let url = node.admin_url("admin/topology/namespaces");
            let answer = node.http.post(url).json(&create).send().await;
            let answer = answer.expect("an answer");
            if answer.status().is_success() {
                return;
            }
            last = answer.text().await.unwrap_or_default();
        }
        assert!(std::time::Instant::now() < deadline, "no bucket: {last}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[when("a tenant stores an S3 object that every node serves")]
async fn when_stored(w: &mut KisekiWorld) {
    let tenant = uuid::Uuid::new_v4().to_string();
    w.s3_keys.keys = vec![new_key(w, &tenant, 0)];
    w.s3_keys.bucket = format!("rights-{}", uuid::Uuid::new_v4().simple());
    bucket_without_a_list(w, &tenant, &w.s3_keys.bucket).await;
    // What is made there has a list of its own from then on: anyone may read it.
    let read = "allow anyone read files\n";
    set_rights(w, &format!("allow anyone pass,list,add this\n{read}"));
    let object = format!("/{}/k", w.s3_keys.bucket);
    let key = Some(parts(&w.s3_keys.keys[0]));
    let put = ("PUT", object.as_str(), Some(CONTENT));
    curl_until(w, 1, key, put, (200, SOON)).await;
    for node in NODES {
        let read = curl_until(w, node, key, ("GET", &object, None), (200, SOON)).await;
        assert_eq!(read, CONTENT, "from node {node}");
    }
}

/// Whether a node lists the bucket tells which of two lists it goes by.
async fn node_lists(w: &KisekiWorld, node: u64, wanted: u16) {
    let bucket = format!("/{}", w.s3_keys.bucket);
    let key = Some(parts(&w.s3_keys.keys[0]));
    let list = ("GET", bucket.as_str(), None);
    curl_until(w, node, key, list, (wanted, RIGHTS_COUNT)).await;
}

#[when("the tenant stores another one there, which only an identity may read")]
async fn when_stored_shut(w: &mut KisekiWorld) {
    let entries = "allow anyone pass,add this\nallow every read files\n";
    set_rights(w, entries);
    node_lists(w, 1, 403).await;
    let object = format!("/{}/{SHUT}", w.s3_keys.bucket);
    let key = Some(parts(&w.s3_keys.keys[0]));
    let put = ("PUT", object.as_str(), Some(CONTENT));
    curl_until(w, 1, key, put, (200, SOON)).await;
}

#[when("the tenant's admin lets anyone list that bucket too")]
async fn when_listed(w: &mut KisekiWorld) {
    set_rights(w, "allow anyone pass,list this\n");
}

#[when("the tenant's admin lets only identities into that bucket")]
async fn when_shut(w: &mut KisekiWorld) {
    set_rights(w, "allow every pass,list this\n");
}

#[when("a client mounts that bucket from each node")]
async fn when_mounted(w: &mut KisekiWorld) {
    let tenant = w.s3_keys.keys[0].tenant.parse().expect("a tenant");
    for node in NODES {
        let mount = client_mount::mount_bucket(w, node, tenant, &w.s3_keys.bucket).await;
        w.client_mounts.push(mount);
    }
    let read = |dir: PathBuf| std::fs::read_to_string(dir.join("k")).map_err(|e| e.kind());
    on_each_mount(w, SOON, Ok(CONTENT.to_owned()), read).await;
}

/// What a program finds on each mount, once that is `wanted`.
async fn on_each_mount<T>(w: &KisekiWorld, within: Duration, wanted: T, look: fn(PathBuf) -> T)
where
    T: PartialEq + std::fmt::Debug + Send + 'static,
{
    for (mount, node) in w.client_mounts.iter().zip(NODES) {
        let until = Instant::now() + within;
        loop {
            let dir = mount.path();
            let found = client_mount::on_mount(move || look(dir)).await;
            if found == wanted {
                break;
            }
            assert!(
                Instant::now() < until,
                "on the mount from node {node}: {found:?}, and not {wanted:?}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

type Found<T> = Result<T, ErrorKind>;

/// What only an identity may read.
const SHUT: &str = "shut";

/// The names that a listing shows, and of the file that anyone may read, the one that
/// nobody may and one that nobody made: the size, and what is in it.
type OnTheMount = (Found<Vec<String>>, [Found<(u64, Found<String>)>; 3]);

fn on_the_mount(dir: PathBuf) -> OnTheMount {
    let names = std::fs::read_dir(&dir).and_then(|names| {
        let name = |entry: std::fs::DirEntry| entry.file_name().to_string_lossy().into_owned();
        names.map(|entry| entry.map(name)).collect()
    });
    let mut names: Found<Vec<String>> = names.map_err(|e| e.kind());
    if let Ok(names) = &mut names {
        names.sort();
    }
    let files = ["k", SHUT, "nothing"].map(|name| {
        let file = dir.join(name);
        let there = std::fs::metadata(&file).map_err(|e| e.kind())?;
        let content = std::fs::read_to_string(&file);
        Ok((there.len(), content.map_err(|e| e.kind())))
    });
    (names, files)
}

/// The size and the content of the file that anyone may read.
fn its_content() -> Found<(u64, Found<String>)> {
    Ok((CONTENT.len() as u64, Ok(CONTENT.to_owned())))
}

#[then("within 60 seconds every mount reads the first, hides the other, and refuses a listing")]
async fn then_no_file(w: &mut KisekiWorld) {
    let absent = Err(ErrorKind::NotFound);
    let denied = Err(ErrorKind::PermissionDenied);
    let wanted = (denied, [its_content(), absent.clone(), absent]);
    on_each_mount(w, RIGHTS_COUNT, wanted, on_the_mount).await;
}

#[then(
    "within 60 seconds every mount lists both with their size, and refuses what is in the other"
)]
async fn then_only_its_size(w: &mut KisekiWorld) {
    let names = Ok(vec!["k".to_owned(), SHUT.to_owned()]);
    let shut = Ok((CONTENT.len() as u64, Err(ErrorKind::PermissionDenied)));
    let wanted = (names, [its_content(), shut, Err(ErrorKind::NotFound)]);
    on_each_mount(w, RIGHTS_COUNT, wanted, on_the_mount).await;
}

#[then("within 60 seconds no mount tells anything of what is there")]
async fn then_nothing(w: &mut KisekiWorld) {
    let denied = ErrorKind::PermissionDenied;
    let wanted = (Err(denied), [Err(denied), Err(denied), Err(denied)]);
    on_each_mount(w, RIGHTS_COUNT, wanted, on_the_mount).await;
}

#[when("the tenant's admin lets anyone read what is in that bucket, and no more")]
async fn when_nothing_changes(w: &mut KisekiWorld) {
    set_rights(w, "allow anyone pass this\nallow anyone read files\n");
}

#[when("the tenant's admin lets anyone make and remove files there, and list them")]
async fn when_all_changes(w: &mut KisekiWorld) {
    let entries = "allow anyone pass,list,add,delete this\n\
                   allow anyone read,write,delete files\n";
    set_rights(w, entries);
}

/// Whether the mount lists the bucket, which tells which list its node goes by.
fn lists(dir: PathBuf) -> Found<()> {
    // The directory opens all the same: a refusal comes with the first entry.
    let mut names = std::fs::read_dir(dir).map_err(|e| e.kind())?;
    names
        .next()
        .map_or(Ok(()), |name| name.map(|_| ()).map_err(|e| e.kind()))
}

/// What a program may not do with the file that it may only read.
fn changes_to_it(dir: &std::path::Path) -> Vec<(&'static str, Found<()>)> {
    let [k, new] = ["k", "new"].map(|name| dir.join(name));
    let open = |cut: bool| {
        let mut file = std::fs::OpenOptions::new();
        file.write(true).truncate(cut).open(&k).map(|_| ())
    };
    let done = [
        ("open", open(false)),
        ("truncate", open(true)),
        ("remove", std::fs::remove_file(&k)),
        ("rename", std::fs::rename(&k, &new)),
    ];
    let done = done.map(|(what, done)| (what, done.map_err(|e| e.kind())));
    done.to_vec()
}

#[then("within 60 seconds every mount refuses every change, and nothing has changed")]
async fn then_no_change(w: &mut KisekiWorld) {
    // A node that refuses this has the new list, and goes by it from then on.
    let denied = ErrorKind::PermissionDenied;
    on_each_mount(w, RIGHTS_COUNT, Err(denied), lists).await;
    for (mount, node) in w.client_mounts.iter().zip(NODES) {
        let dir = mount.path();
        let changes = client_mount::on_mount(move || {
            let new = dir.join("new");
            let made = [
                ("make a file", std::fs::File::create_new(&new).map(|_| ())),
                ("make a directory", std::fs::create_dir(&new)),
                ("make a link", std::os::unix::fs::symlink("k", &new)),
            ];
            let made = made.map(|(what, done)| (what, done.map_err(|e| e.kind())));
            [changes_to_it(&dir), made.to_vec()].concat()
        });
        for (what, done) in changes.await {
            assert_eq!(done, Err(denied), "{what} on the mount from node {node}");
        }
    }
    let read = |dir: PathBuf| std::fs::read_to_string(dir.join("k")).map_err(|e| e.kind());
    on_each_mount(w, SOON, Ok(CONTENT.to_owned()), read).await;
}

/// A line for the file that all of them write, and a file of its own that a program
/// makes, renames, reads and removes.
fn at_work(dir: &std::path::Path) -> std::io::Result<String> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join("log"))?;
    file.write_all(b"+")?;
    file.sync_all()?;
    let draft = dir.join("draft");
    std::fs::write(&draft, "its own")?;
    // A name that is in another shard is refused, and `mv` copies the file.
    let mut names = (0..100).map(|n| dir.join(format!("done-{n}")));
    let done = loop {
        let name = names.next().expect("a name in the same shard");
        match std::fs::rename(&draft, &name) {
            Err(e) if e.kind() == ErrorKind::CrossesDevices => {}
            renamed => break renamed.map(|()| name)?,
        }
    };
    let read = std::fs::read_to_string(&done)?;
    std::fs::remove_file(&done)?;
    Ok(read)
}

#[then("within 60 seconds programs on every mount write one file, and have files of their own")]
async fn then_all_changes(w: &mut KisekiWorld) {
    on_each_mount(w, RIGHTS_COUNT, Ok(()), lists).await;
    for (mount, node) in w.client_mounts.iter().zip(NODES) {
        let dir = mount.path();
        let done = client_mount::on_mount(move || at_work(&dir)).await;
        assert_eq!(done.expect("may do all of it"), "its own", "node {node}");
    }
    let found = |dir: PathBuf| {
        let names = on_the_mount(dir.clone()).0;
        (names, std::fs::read_to_string(dir.join("log")).ok())
    };
    let now = (
        Ok(vec!["k".to_owned(), "log".to_owned()]),
        Some("+".repeat(NODES.len())),
    );
    on_each_mount(w, SOON, now, found).await;
}

#[then("no program changes the file that was there, which keeps the list it was made with")]
async fn then_k_is_kept(w: &mut KisekiWorld) {
    for (mount, node) in w.client_mounts.iter().zip(NODES) {
        let dir = mount.path();
        for (what, done) in client_mount::on_mount(move || changes_to_it(&dir)).await {
            let denied = Err(ErrorKind::PermissionDenied);
            assert_eq!(done, denied, "{what} on the mount from node {node}");
        }
    }
}

#[when("the tenant's admin lets anyone read that bucket and add to it, and no more")]
async fn when_added(w: &mut KisekiWorld) {
    set_rights(w, "allow anyone pass,add this\nallow anyone read files\n");
}

#[when("the tenant's admin lets anyone write what is made there from now on")]
async fn when_written(w: &mut KisekiWorld) {
    let entries = "allow anyone pass,add,list this\nallow anyone read,write files\n";
    set_rights(w, entries);
}

#[when("the tenant's admin no longer lets anyone add to that bucket")]
async fn when_no_more(w: &mut KisekiWorld) {
    set_rights(w, "allow anyone pass this\nallow anyone read,write files\n");
}

/// A node refuses this.
fn refuses(w: &KisekiWorld, node: u64, request: (&str, &str, Option<&str>)) {
    let (status, told) = curl(w, node, Some(parts(&w.s3_keys.keys[0])), request);
    let (method, path, _) = request;
    assert_eq!(status, 403, "node {node}: {method} {path}: {told}");
    assert!(told.contains("AccessDenied"), "node {node}: {told}");
}

#[then("within 60 seconds every node takes new objects, and refuses to replace or remove one")]
async fn then_only_added(w: &mut KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    let bucket = format!("/{}", w.s3_keys.bucket);
    let object = format!("{bucket}/k");
    for node in NODES {
        node_lists(w, node, 403).await;
        refuses(w, node, ("PUT", &object, Some("another")));
        refuses(w, node, ("DELETE", &object, None));
        // Who may add may know that the name is taken.
        let (status, told) = curl(w, node, key, ("CREATE", &object, Some("another")));
        assert_eq!(status, 412, "node {node}: {told}");
        refuses(w, node, ("POST", &format!("{object}?uploads"), None));
        let new = format!("{bucket}/new-{node}");
        curl_until(w, node, key, ("PUT", &new, Some("new")), (200, SOON)).await;
        let upload = format!("{bucket}/upload-{node}?uploads");
        curl_until(w, node, key, ("POST", &upload, None), (200, SOON)).await;
    }
    let read = curl_until(w, 1, key, ("GET", &object, None), (200, SOON)).await;
    assert_eq!(read, CONTENT);
}

#[then("within 60 seconds what every node takes can be replaced through every node")]
async fn then_replaced(w: &mut KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    let bucket = format!("/{}", w.s3_keys.bucket);
    for node in NODES {
        node_lists(w, node, 200).await;
        let object = format!("{bucket}/open-{node}");
        curl_until(w, node, key, ("PUT", &object, Some("new")), (200, SOON)).await;
    }
    replaces_all(w).await;
}

/// Every node replaces what each of them has taken.
async fn replaces_all(w: &KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    for (node, of) in NODES.iter().flat_map(|node| NODES.map(|of| (*node, of))) {
        let object = format!("/{}/open-{of}", w.s3_keys.bucket);
        let content = format!("from node {node}");
        let replace = ("PUT", object.as_str(), Some(content.as_str()));
        curl_until(w, node, key, replace, (200, SOON)).await;
    }
}

#[then("within 60 seconds every node replaces those, takes no new one, and leaves the others")]
async fn then_only_written(w: &mut KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    let bucket = format!("/{}", w.s3_keys.bucket);
    for node in NODES {
        node_lists(w, node, 403).await;
        let new = format!("{bucket}/late-{node}");
        refuses(w, node, ("PUT", &new, Some("new")));
        refuses(w, node, ("CREATE", &new, Some("new")));
        refuses(w, node, ("POST", &format!("{new}?uploads"), None));
        curl_until(w, node, key, ("GET", &new, None), (404, SOON)).await;
        // Each was made with the list of its time, and goes on by that one.
        for made in ["k".to_owned(), format!("new-{node}")] {
            let made = format!("{bucket}/{made}");
            refuses(w, node, ("PUT", &made, Some("another")));
        }
        // It may write this one, but whoever asks to make it needs the right to add.
        let there = format!("{bucket}/open-{node}");
        refuses(w, node, ("CREATE", &there, Some("another")));
    }
    replaces_all(w).await;
}

#[then("within 60 seconds every node serves the first, hides the other, and refuses a listing")]
async fn then_hidden(w: &mut KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    let bucket = format!("/{}", w.s3_keys.bucket);
    let [shut, nothing] = [SHUT, "nothing"].map(|name| format!("{bucket}/{name}"));
    for node in NODES {
        node_lists(w, node, 403).await;
        refuses(w, node, ("GET", &bucket, None));
        let hidden = curl_until(w, node, key, ("GET", &shut, None), (404, SOON)).await;
        let absent = curl(w, node, key, ("GET", &nothing, None));
        assert_eq!((404, hidden), absent, "node {node}");
        let looked = [&shut, &nothing].map(|path| curl(w, node, key, ("HEAD", path, None)).0);
        assert_eq!(looked, [404, 404], "node {node}");
    }
    serves_it(w).await;
}

#[then("within 60 seconds every node lists both, and refuses what is in the other")]
async fn then_only_listed(w: &mut KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    let bucket = format!("/{}", w.s3_keys.bucket);
    let shut = format!("{bucket}/{SHUT}");
    let size = format!("content-length: {}", CONTENT.len());
    for node in NODES {
        let list = ("GET", bucket.as_str(), None);
        let listed = curl_until(w, node, key, list, (200, RIGHTS_COUNT)).await;
        for name in ["k", SHUT] {
            let name = format!("<Key>{name}</Key>");
            assert!(listed.contains(&name), "node {node}: {listed}");
        }
        let looked = curl_until(w, node, key, ("HEAD", &shut, None), (200, SOON)).await;
        assert!(looked.contains(&size), "node {node}: {looked}");
        refuses(w, node, ("GET", &shut, None));
    }
    serves_it(w).await;
}

/// Every node serves the object that anyone may read.
async fn serves_it(w: &KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    let object = format!("/{}/k", w.s3_keys.bucket);
    for node in NODES {
        let get = ("GET", object.as_str(), None);
        let read = curl_until(w, node, key, get, (200, SOON)).await;
        assert_eq!(read, CONTENT, "from node {node}");
    }
}

#[then("within 60 seconds no node tells the tenant's key anything of what is there")]
async fn then_shut(w: &mut KisekiWorld) {
    tells_nothing(w, RIGHTS_COUNT).await;
}

/// Not what is there, nor what is not.
async fn tells_nothing(w: &KisekiWorld, within: Duration) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    let bucket = format!("/{}", w.s3_keys.bucket);
    for node in NODES {
        // A node that refuses this goes by the new list.
        curl_until(w, node, key, ("GET", &bucket, None), (403, within)).await;
        for name in ["k", SHUT, "nothing"] {
            let object = format!("{bucket}/{name}");
            refuses(w, node, ("GET", &object, None));
            refuses(w, node, ("PUT", &object, Some("another")));
            refuses(w, node, ("CREATE", &object, Some("another")));
            refuses(w, node, ("DELETE", &object, None));
            refuses(w, node, ("POST", &format!("{object}?uploads"), None));
            let looked = curl(w, node, key, ("HEAD", &object, None));
            assert_eq!(looked.0, 403, "node {node}: HEAD {object}");
        }
    }
}

#[when("an operator makes a bucket for a tenant whose admin has said nothing")]
async fn when_made_without_a_list(w: &mut KisekiWorld) {
    let tenant = uuid::Uuid::new_v4().to_string();
    w.s3_keys.keys = vec![new_key(w, &tenant, 0)];
    w.s3_keys.bucket = format!("rights-{}", uuid::Uuid::new_v4().simple());
    bucket_without_a_list(w, &tenant, &w.s3_keys.bucket).await;
}

#[then("no node lets the tenant's key do anything there")]
async fn then_shut_from_the_start(w: &mut KisekiWorld) {
    // A node hears of a change within a second or so: a few are enough to see whether it
    // opens the bucket after all.
    for _ in 0..4 {
        // Until a node knows the bucket and the key it says something else.
        tells_nothing(w, SOON).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[when("the tenant's admin lets anyone read, list and add to that bucket")]
async fn when_let_in(w: &mut KisekiWorld) {
    set_rights(
        w,
        "allow anyone pass,list,add this\nallow anyone read files\n",
    );
}

#[then("within 60 seconds every node takes an object there, and serves it")]
async fn then_let_in(w: &mut KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    for node in NODES {
        let object = format!("/{}/of-{node}", w.s3_keys.bucket);
        let put = ("PUT", object.as_str(), Some(CONTENT));
        curl_until(w, node, key, put, (200, RIGHTS_COUNT)).await;
        let read = curl_until(w, node, key, ("GET", &object, None), (200, SOON)).await;
        assert_eq!(read, CONTENT, "from node {node}");
    }
}

#[when("a tenant whose admin has said nothing asks each node for a bucket")]
async fn when_asked_for_buckets(w: &mut KisekiWorld) {
    let tenants = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()];
    let keys = tenants.map(|tenant| new_key(w, &tenant.to_string(), 0));
    w.s3_keys.keys = keys.to_vec();
    w.s3_keys.bucket = format!("made-{}", uuid::Uuid::new_v4().simple());
}

/// The names in `GET /`.
fn buckets(w: &KisekiWorld, node: u64, key: Option<(&str, &str)>) -> Vec<String> {
    let (status, listed) = curl(w, node, key, ("GET", "/", None));
    assert_eq!(status, 200, "node {node}: {listed}");
    let names = listed.split("<Name>").skip(1);
    let names = names.filter_map(|rest| rest.split_once("</Name>"));
    names.map(|(name, _)| name.to_owned()).collect()
}

#[then("every node refuses it, and shows no bucket")]
async fn then_no_bucket(w: &mut KisekiWorld) {
    let bucket = format!("/{}", w.s3_keys.bucket);
    let key = Some(parts(&w.s3_keys.keys[0]));
    for node in NODES {
        // A node that has just started may not have the key yet.
        curl_until(w, node, key, ("HEAD", &bucket, None), (404, SOON)).await;
        refuses(w, node, ("PUT", &bucket, None));
        curl_until(w, node, key, ("HEAD", &bucket, None), (404, SOON)).await;
        assert!(buckets(w, node, key).is_empty(), "node {node}");
    }
}

#[when("the tenant's admin lets anyone make buckets, in which anyone may list and no more")]
async fn when_let_make(w: &mut KisekiWorld) {
    let new = "allow anyone list,pass this";
    anyone_makes_buckets(w, &w.s3_keys.keys[0].tenant, new);
}

/// The bucket has the list that the tenant's settings give, on every node and from its
/// first moment: whoever asks has not to wait for anything but the bucket.
#[then("a bucket made through one node is on every node, lets nobody store, and is made once")]
async fn then_made(w: &mut KisekiWorld) {
    let bucket = format!("/{}", w.s3_keys.bucket);
    let object = format!("{bucket}/k");
    let [own, other] = &w.s3_keys.keys[..] else {
        panic!("two keys");
    };
    let (key, other) = (Some(parts(own)), Some(parts(other)));
    curl_until(w, 2, key, ("PUT", &bucket, None), (200, SOON)).await;
    for node in NODES {
        curl_until(w, node, key, ("HEAD", &bucket, None), (200, SOON)).await;
        assert_eq!(buckets(w, node, key), [w.s3_keys.bucket.as_str()]);
        curl_until(w, node, key, ("GET", &bucket, None), (200, SOON)).await;
        refuses(w, node, ("PUT", &object, Some(CONTENT)));
        let (again, told) = curl(w, node, key, ("PUT", &bucket, None));
        assert_eq!(again, 409, "node {node}: {told}");

        let looked = curl(w, node, other, ("HEAD", &bucket, None)).0;
        assert_eq!(looked, 404, "node {node}");
        assert!(buckets(w, node, other).is_empty(), "node {node}");
    }
}

#[then("nobody removes that bucket without the right to, and whoever has it is told that it is not built")]
async fn then_not_removed(w: &mut KisekiWorld) {
    let bucket = format!("/{}", w.s3_keys.bucket);
    let delete = ("DELETE", bucket.as_str(), None);
    for node in NODES {
        refuses(w, node, delete);
    }
    set_rights(w, "allow anyone list,pass,delete this\n");
    let key = Some(parts(&w.s3_keys.keys[0]));
    for node in NODES {
        curl_until(w, node, key, delete, (501, RIGHTS_COUNT)).await;
        curl_until(w, node, key, ("HEAD", &bucket, None), (200, SOON)).await;
    }
}
