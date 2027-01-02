#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for key-management.feature — scenarios with real assertions.

use crate::KisekiWorld;
use cucumber::{given, then, when};

// === Background ===

#[given("a Kiseki cluster with a system key manager")]
async fn given_km(_w: &mut KisekiWorld) {
    // MemKeyStore is already initialised in LegacyState::new().
}

// ADR-003 Rev 2: the system master key is one of the two secret inputs to
// a system DEK's derivation; there is no system KEK wrapping DEKs.
#[given(regex = r#"^system master key "(\S+)" in epoch (\d+)$"#)]
async fn given_kek(_w: &mut KisekiWorld, _k: String, _epoch: String) {
    // Pre-loaded via MemKeyStore: the epoch-1 master key exists.
}

#[given(regex = r#"^tenant "(\S+)" with tenant KMS at "(\S+)"$"#)]
async fn given_kms(w: &mut KisekiWorld, t: String, _addr: String) {
    w.ensure_tenant(&t);
}

#[given(regex = r#"^tenant KEK "(\S+)" in epoch (\d+)$"#)]
async fn given_tkek(_w: &mut KisekiWorld, _k: String, _e: u64) {
    // Tenant KEK is modelled as a TenantKek value — epoch is a precondition.
}

// === Scenario 2: KEK rotation ===

// "X performs crypto-shred" step is defined in chunk.rs to avoid ambiguity

// === Scenario: Epoch mismatch extra ===

// === I-K1: no plaintext reaches a device (Phase 24) ===
//
// Falsifies `I-K1` at the device, not at the API. A distinctive marker is
// written through the S3 gateway in an inline-size and a chunk-size
// object; after a graceful stop every byte under the server's data dir is
// scanned for it. The scan also requires that the large object reached
// disk at all, so an empty or redirected data dir cannot pass. Mutant:
// `verification/mutants/I-K1.patch` (the Rev 2 seal, `seal_object`, stores the plaintext).

/// 32 bytes no other code path writes.
const IK1_MARKER: &[u8; 32] = b"KISEKI-I-K1-PLAINTEXT-MARKER-v01";
/// The chunk-size object. Each 64-byte block is the marker plus a block
/// counter, so no two chunks are equal and dedup cannot shrink it.
const IK1_LARGE_LEN: usize = 4 * 1024 * 1024;

fn ik1_large_body() -> Vec<u8> {
    let mut body = Vec::with_capacity(IK1_LARGE_LEN);
    let mut block: u64 = 0;
    while body.len() < IK1_LARGE_LEN {
        body.extend_from_slice(IK1_MARKER);
        body.extend_from_slice(&block.to_be_bytes());
        body.extend_from_slice(&[0xA5; 24]);
        block += 1;
    }
    body.truncate(IK1_LARGE_LEN);
    body
}

#[when("a client S3 PUTs an inline-size and a chunk-size object carrying a plaintext marker")]
async fn when_put_marker_objects(w: &mut KisekiWorld) {
    w.ensure_server().await.expect("ensure_server");
    for (key, body) in [
        ("ik1-small.bin", IK1_MARKER.to_vec()),
        ("ik1-large.bin", ik1_large_body()),
    ] {
        let url = w.server().s3_url(&format!("default/{key}"));
        let resp = w
            .server()
            .http
            .put(&url)
            .body(body)
            .send()
            .await
            .expect("HTTP PUT failed");
        assert!(
            resp.status().is_success(),
            "S3 PUT {key} should succeed; got {}",
            resp.status()
        );
    }
}

/// The next range of `f` at or after `from` that holds data. A file-backed
/// device is a sparse file of several GiB, almost all of it holes; a hole
/// holds no byte to find.
fn next_data(f: &std::fs::File, from: u64) -> Option<(u64, u64)> {
    use std::os::fd::AsRawFd;
    let from = libc::off_t::try_from(from).expect("offset");
    // SAFETY: `lseek(2)` on a descriptor `f` keeps open; no memory is
    // touched. It returns -1 (ENXIO) when no data follows.
    let (start, end) = unsafe {
        let start = libc::lseek(f.as_raw_fd(), from, libc::SEEK_DATA);
        if start < 0 {
            return None;
        }
        (start, libc::lseek(f.as_raw_fd(), start, libc::SEEK_HOLE))
    };
    Some((u64::try_from(start).ok()?, u64::try_from(end).ok()?))
}

/// Bytes of data read and whether `marker` occurs, streaming so a large
/// file-backed device does not have to fit in memory.
fn ik1_scan_file(path: &std::path::Path, marker: &[u8]) -> (u64, bool) {
    use std::os::unix::fs::FileExt;
    let Ok(f) = std::fs::File::open(path) else {
        return (0, false);
    };
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    let mut at = 0u64;
    while let Some((start, end)) = next_data(&f, at) {
        at = start;
        let mut carry: Vec<u8> = Vec::new();
        while at < end {
            let want = usize::try_from(end - at).map_or(buf.len(), |n| n.min(buf.len()));
            let n = f.read_at(&mut buf[..want], at).expect("read data-dir file");
            if n == 0 {
                return (total, false);
            }
            at += n as u64;
            total += n as u64;
            carry.extend_from_slice(&buf[..n]);
            if carry.windows(marker.len()).any(|win| win == marker) {
                return (total, true);
            }
            let keep = marker.len() - 1;
            if carry.len() > keep {
                carry.drain(..carry.len() - keep);
            }
        }
    }
    (total, false)
}

#[then("after the server stops, no file under its data dir contains the marker")]
async fn then_no_marker_on_device(w: &mut KisekiWorld) {
    w.server_mut().stop();
    let mut stack = vec![w.server().data_dir().to_path_buf()];
    let mut total = 0u64;
    let mut hits = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read_dir") {
            let entry = entry.expect("dir entry");
            let kind = entry.file_type().expect("file type");
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                let (n, found) = ik1_scan_file(&entry.path(), IK1_MARKER);
                total += n;
                if found {
                    hits.push(entry.path());
                }
            }
        }
    }
    assert!(
        total >= IK1_LARGE_LEN as u64,
        "the data dir holds {total} bytes, less than the {IK1_LARGE_LEN}-byte object: it never \
         reached disk, so the scan shows nothing"
    );
    assert!(
        hits.is_empty(),
        "I-K1: plaintext reached a device — the marker is in {hits:?}"
    );
}

// === I-L7: delta payloads on a device are sealed (#340) ===

/// An object name no other byte on disk carries by chance. Delta payloads
/// hold object names, so a payload persisted unsealed carries it.
const IL7_NAME_MARKER: &str = "kiseki-il7-object-name-marker-5e0c1d7a";

/// The names that hold the marker once every write below has run.
fn il7_names() -> [String; 3] {
    ["s3", "multipart", "nfs"].map(|p| format!("{p}-{IL7_NAME_MARKER}"))
}

#[when("a client S3 PUTs an object whose name and content type carry a marker")]
async fn when_put_named_marker(w: &mut KisekiWorld) {
    if w.server.is_none() {
        w.ensure_server().await.expect("ensure_server");
    }
    let url = w.server().s3_url(&format!("default/{}", il7_names()[0]));
    let resp = w
        .server()
        .http
        .put(&url)
        .header("content-type", format!("application/x-{IL7_NAME_MARKER}"))
        .body(ik1_large_body())
        .send()
        .await
        .expect("HTTP PUT failed");
    assert!(resp.status().is_success(), "S3 PUT: {}", resp.status());
}

#[when("a client completes a multipart upload whose name carries the marker")]
async fn when_multipart_named_marker(w: &mut KisekiWorld) {
    let url = w.server().s3_url(&format!("default/{}", il7_names()[1]));
    let http = &w.server().http;
    let ok = |what: &str, r: reqwest::Result<reqwest::Response>| {
        r.and_then(reqwest::Response::error_for_status)
            .unwrap_or_else(|e| panic!("{what}: {e}"))
    };
    let created = http.post(format!("{url}?uploads")).send().await;
    let created = ok("CreateMultipartUpload", created).text().await;
    let upload = super::helpers::upload_id_in(&created.expect("a body"));
    let part = http.put(format!("{url}?partNumber=1&uploadId={upload}"));
    ok("UploadPart", part.body("part").send().await);
    let done = http.post(format!("{url}?uploadId={upload}")).send().await;
    ok("CompleteMultipartUpload", done);
}

/// An `NFSv3` call whose arguments are `names`, each in the root directory.
/// Returns the procedure's status.
fn il7_nfs3(w: &KisekiWorld, procedure: u32, names: &[&str]) -> u32 {
    use kiseki_gateway::nfs_xdr::{XdrReader, XdrWriter};
    // MOUNT gives the root's handle, as to a real client.
    let mut export = XdrWriter::new();
    export.write_string("/default");
    let mounted = w
        .server()
        .nfs_rpc_call(100_005, 3, 1, &export.into_bytes())
        .expect("MOUNT call");
    let mut mounted = XdrReader::new(&mounted);
    assert_eq!(mounted.read_u32().unwrap(), 0, "MOUNT");
    let root = mounted.read_opaque().unwrap();
    let mut args = XdrWriter::new();
    for name in names {
        args.write_opaque(&root);
        args.write_string(name);
    }
    let reply = w
        .server()
        .nfs_rpc_call(100_003, 3, procedure, &args.into_bytes())
        .expect("NFSv3 call");
    u32::from_be_bytes(reply[..4].try_into().unwrap())
}

#[when("an NFS client creates a file whose name carries the marker and renames another")]
async fn when_nfs_named_marker(w: &mut KisekiWorld) {
    let nfs = w.server().nfs4_client();
    let [_, _, kept] = il7_names();
    let renamed = format!("renamed-{IL7_NAME_MARKER}");
    for name in [&kept, &renamed] {
        nfs.write_named_at_offsets(name, &[(0, b"over nfs".to_vec())])
            .await
            .unwrap_or_else(|e| panic!("NFS create {name}: {e}"));
    }
    let status = il7_nfs3(w, 14, &[&renamed, &format!("{renamed}-after")]);
    assert_eq!(status, 0, "NFSv3 RENAME");
}

/// S3 `LIST` of the bucket: the status and the body.
async fn il7_list(w: &KisekiWorld) -> (u16, String) {
    let resp = w
        .server()
        .http
        .get(w.server().s3_url("default"))
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .expect("HTTP LIST failed");
    (resp.status().as_u16(), resp.text().await.expect("body"))
}

#[then(regex = r"^S3 lists the marked names written by (.+)$")]
async fn then_marked_names_listed(w: &mut KisekiWorld, writers: String) {
    let want: Vec<String> = writers
        .split(", ")
        .map(|p| format!("<Key>{p}-{IL7_NAME_MARKER}</Key>"))
        .collect();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let (status, body) = il7_list(w).await;
        if status == 200 && want.iter().all(|name| body.contains(name)) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "want {want:?}; LIST answered {status}: {body}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

#[then("once the tenant keys have expired every lookup by name asks for a retry")]
async fn then_names_ask_for_a_retry(w: &mut KisekiWorld) {
    // 5 s TTL from the last fetch, plus margin.
    tokio::time::sleep(std::time::Duration::from_secs(7)).await;
    let [stored, _, over_nfs] = il7_names();
    for name in [stored.as_str(), "never-written"] {
        let url = w.server().s3_url(&format!("default/{name}"));
        for method in [reqwest::Method::GET, reqwest::Method::HEAD] {
            let req = w.server().http.request(method.clone(), &url);
            let resp = req.send().await.expect("HTTP request failed");
            assert_eq!(resp.status().as_u16(), 503, "I-L7: S3 {method} {name}");
        }
    }
    assert_eq!(il7_list(w).await.0, 503, "I-L7: S3 LIST");
    // NFS3ERR_JUKEBOX: "try again later". The file is one this server also
    // keeps in its own directory index.
    for name in [over_nfs.as_str(), "never-written"] {
        for (what, procedure) in [("LOOKUP", 3), ("REMOVE", 12)] {
            let status = il7_nfs3(w, procedure, &[name]);
            assert_eq!(status, 10008, "I-L7: NFSv3 {what} {name}");
        }
    }
}

/// The files under `root` that hold one of `needles`, and the bytes read.
pub(crate) fn files_containing(
    root: &std::path::Path,
    needles: &[String],
) -> (u64, Vec<std::path::PathBuf>) {
    let mut stack = vec![root.to_path_buf()];
    let mut total = 0u64;
    let mut hits = Vec::new();
    while let Some(dir) = stack.pop() {
        // A running node may drop a file between the listing and the read.
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                for needle in needles {
                    let (n, found) = ik1_scan_file(&entry.path(), needle.as_bytes());
                    total += n;
                    if found {
                        hits.push(entry.path());
                        break;
                    }
                }
            }
        }
    }
    (total, hits)
}

#[then("after the server stops, no file under its data dir contains the object name")]
async fn then_no_name_on_device(w: &mut KisekiWorld) {
    w.server_mut().stop();
    let (total, hits) = files_containing(w.server().data_dir(), &[IL7_NAME_MARKER.to_owned()]);
    assert!(
        total >= IK1_LARGE_LEN as u64,
        "the data dir holds {total} bytes, less than the object: nothing reached disk"
    );
    assert!(
        hits.is_empty(),
        "I-L7: an object name reached a device unsealed, in {hits:?}"
    );
}

// === I-K4: the master key alone opens nothing (GH #332) ===

const IK4_KEY: &str = "default/ik4-object.bin";

#[given("a storage node that holds tenant keys for 5 seconds and caches no plaintext")]
async fn given_node_short_tenant_key_ttl(w: &mut KisekiWorld) {
    w.server = Some(
        crate::steps::harness::ServerHarness::start_with_env(&[
            ("KISEKI_TENANT_KEY_TTL_SECS", "5"),
            ("KISEKI_DECRYPT_CACHE_TTL_MS", "0"),
        ])
        .await
        .expect("start kiseki-server with a 5 s tenant key TTL"),
    );
}

#[when("a client S3 PUTs a chunk-size object and reads it back")]
async fn when_put_and_read_back(w: &mut KisekiWorld) {
    let body = ik1_large_body();
    let url = w.server().s3_url(IK4_KEY);
    let put = w
        .server()
        .http
        .put(&url)
        .body(body.clone())
        .send()
        .await
        .expect("HTTP PUT failed");
    assert!(put.status().is_success(), "PUT: {}", put.status());
    let get = w
        .server()
        .http
        .get(&url)
        .send()
        .await
        .expect("HTTP GET failed");
    assert!(
        get.status().is_success(),
        "GET before the keyserver stops: {}",
        get.status()
    );
    let got = get.bytes().await.expect("GET body");
    assert!(
        got.as_ref() == body.as_slice(),
        "read-back differs from what was written"
    );
}

#[when("the node's keyserver stops")]
async fn when_keyserver_stops(w: &mut KisekiWorld) {
    w.server().keyserver.stop_process();
}

#[then("the node's health endpoint still reports ready")]
async fn then_health_still_ready(w: &mut KisekiWorld) {
    assert_eq!(
        ks_health(w).await,
        200,
        "the node must keep its master key (and stay ready) when the keyserver goes"
    );
}

#[then("once the tenant keys have expired an S3 GET of the object is refused as unavailable")]
async fn then_get_refused_after_ttl(w: &mut KisekiWorld) {
    // 5 s TTL from the last fetch (the read-back above), plus margin.
    tokio::time::sleep(std::time::Duration::from_secs(7)).await;
    let url = w.server().s3_url(IK4_KEY);
    let resp = w
        .server()
        .http
        .get(&url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .expect("HTTP GET failed");
    assert_eq!(
        resp.status().as_u16(),
        503,
        "I-K4: the node opened a tenant's data with the master key alone (status {})",
        resp.status()
    );
}

// === I-K15: a shred takes effect within the tenant key TTL ===

#[when("the tenant's keys are shredded at the node's keyserver")]
async fn when_tenant_shredded(w: &mut KisekiWorld) {
    // S3 writes land under the bootstrap tenant, `OrgId(1)` (`runtime.rs`).
    let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1));
    w.server()
        .keyserver
        .shred_tenant_keys(tenant)
        .await
        .expect("ShredTenantKeys");
}

#[then(regex = r"^within (\d+) seconds an S3 GET of the object is refused$")]
async fn then_get_refused_within(w: &mut KisekiWorld, secs: u64) {
    let url = w.server().s3_url(IK4_KEY);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let resp = w
            .server()
            .http
            .get(&url)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .expect("HTTP GET failed");
        if !resp.status().is_success() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "I-K15: {secs} s after the shred the node still opens the tenant's data (status {})",
            resp.status()
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

// === I-K6: a rotation loses no access (GH #358) ===

/// The body written for object `name`: inline-size when the name says
/// so, else chunk-size. Distinct per name so dedup cannot merge objects.
fn ik6_body(name: &str) -> Vec<u8> {
    if name.starts_with("inline") {
        let mut b = name.as_bytes().to_vec();
        b.resize(64, 0x5A);
        return b;
    }
    let mut b = ik1_large_body();
    b[..name.len()].copy_from_slice(name.as_bytes());
    b
}

async fn ik6_read_intact(w: &KisekiWorld, name: &str) {
    let url = w.server().s3_url(&format!("default/ik6-{name}.bin"));
    let resp = w
        .server()
        .http
        .get(&url)
        .send()
        .await
        .expect("HTTP GET failed");
    assert!(
        resp.status().is_success(),
        "{name} is unreadable ({})",
        resp.status()
    );
    let got = resp.bytes().await.expect("GET body");
    let want = ik6_body(name);
    if got.as_ref() != want.as_slice() {
        let first_diff = got.iter().zip(&want).position(|(g, w)| g != w);
        panic!(
            "{name} read back changed: got {} bytes, want {}; first differing byte at {first_diff:?}",
            got.len(),
            want.len()
        );
    }
}

#[given("a storage node with its data on disk")]
async fn given_storage_node_on_disk(w: &mut KisekiWorld) {
    w.server = Some(
        crate::steps::harness::ServerHarness::start()
            .await
            .expect("start kiseki-server"),
    );
}

#[when("the storage node restarts")]
async fn when_storage_node_restarts(w: &mut KisekiWorld) {
    w.server_mut()
        .restart()
        .await
        .expect("restart kiseki-server");
}

#[then(regex = r#"^the objects "([^"]+)" and "([^"]+)" read back intact$"#)]
async fn then_objects_intact(w: &mut KisekiWorld, a: String, b: String) {
    ik6_read_intact(w, &a).await;
    ik6_read_intact(w, &b).await;
}

async fn put_in_bucket(w: &KisekiWorld, bucket: &str, name: &str) {
    let url = w.server().s3_url(&format!("{bucket}/{name}"));
    let put = w.server().http.put(&url).body(ik6_body(name));
    let resp = put.send().await.expect("HTTP PUT failed");
    assert!(
        resp.status().is_success(),
        "PUT {bucket}/{name}: {}",
        resp.status()
    );
}

async fn assert_intact_in_bucket(w: &KisekiWorld, bucket: &str, name: &str) {
    let url = w.server().s3_url(&format!("{bucket}/{name}"));
    let resp = w.server().http.get(&url).send().await.expect("HTTP GET");
    let status = resp.status();
    let body = resp.bytes().await.expect("body");
    assert!(status.is_success(), "GET {bucket}/{name}: {status}");
    assert!(body == ik6_body(name), "GET {bucket}/{name}: other bytes");
}

#[when(regex = r#"^a client creates the bucket "([^"]+)" and S3 PUTs "([^"]+)" into it$"#)]
async fn when_create_bucket_and_put(w: &mut KisekiWorld, bucket: String, name: String) {
    let url = w.server().s3_url(&bucket);
    let resp = w.server().http.put(&url).send().await.expect("PUT bucket");
    assert!(
        resp.status().is_success(),
        "PUT {bucket}: {}",
        resp.status()
    );
    put_in_bucket(w, &bucket, &name).await;
}

#[then(regex = r#"^the object "([^"]+)" in the bucket "([^"]+)" reads back intact$"#)]
async fn then_object_in_bucket_intact(w: &mut KisekiWorld, name: String, bucket: String) {
    assert_intact_in_bucket(w, &bucket, &name).await;
}

#[then(regex = r#"^the bucket "([^"]+)" takes the new object "([^"]+)"$"#)]
async fn then_bucket_takes_object(w: &mut KisekiWorld, bucket: String, name: String) {
    put_in_bucket(w, &bucket, &name).await;
    assert_intact_in_bucket(w, &bucket, &name).await;
}

async fn ik6_gauge(w: &KisekiWorld, name: &str) -> Option<i64> {
    let url = format!("http://127.0.0.1:{}/metrics", w.server().ports.metrics);
    let text = w
        .server()
        .http
        .get(&url)
        .send()
        .await
        .ok()?
        .text()
        .await
        .ok()?;
    text.lines()
        .find(|l| l.starts_with(name) && l[name.len()..].starts_with(' '))
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse::<f64>().ok())
        .map(|v| v as i64)
}

#[given("a storage node that checks its master key epochs every second")]
async fn given_node_fast_epoch_poll(w: &mut KisekiWorld) {
    w.server = Some(
        crate::steps::harness::ServerHarness::start_with_env(&[(
            "KISEKI_MASTER_KEY_POLL_SECS",
            "1",
        )])
        .await
        .expect("start kiseki-server with a 1 s epoch poll"),
    );
}

#[when(regex = r#"^a client S3 PUTs an object "([^"]+)"$"#)]
async fn when_put_named_object(w: &mut KisekiWorld, name: String) {
    let url = w.server().s3_url(&format!("default/ik6-{name}.bin"));
    let resp = w
        .server()
        .http
        .put(&url)
        .body(ik6_body(&name))
        .send()
        .await
        .expect("HTTP PUT failed");
    assert!(resp.status().is_success(), "PUT {name}: {}", resp.status());
}

#[when("the system master key is rotated on the keyserver")]
async fn when_rotate_system_key(w: &mut KisekiWorld) {
    let before = ik6_gauge(w, "kiseki_master_key_epoch").await;
    let new_epoch = w
        .server()
        .keyserver
        .rotate_system_key()
        .await
        .expect("RotateSystemKey");
    assert!(
        before.is_some_and(|b| u64::try_from(b).is_ok_and(|b| b < new_epoch)),
        "the rotation must move past the node's epoch ({before:?} -> {new_epoch})"
    );
    w.server_mut()
        .response_state
        .insert("ik6-new-epoch".into(), new_epoch.to_string());
}

#[then(regex = r"^within (\d+) seconds the node seals under the new epoch and holds (\d+) epochs$")]
async fn then_node_took_new_epoch(w: &mut KisekiWorld, secs: u64, held: i64) {
    let want: i64 = w
        .server()
        .response_state
        .get("ik6-new-epoch")
        .and_then(|s| s.parse().ok())
        .expect("the rotation step records the new epoch");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let got = (
            ik6_gauge(w, "kiseki_master_key_epoch").await,
            ik6_gauge(w, "kiseki_master_key_epochs_held").await,
        );
        if got == (Some(want), Some(held)) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "I-K6: after {secs} s the node reports (epoch, held) = {got:?}, want ({want}, {held})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

#[then("both objects read back intact")]
async fn then_both_objects_intact(w: &mut KisekiWorld) {
    for name in ["before-rotation", "after-rotation"] {
        ik6_read_intact(w, name).await;
    }
}

#[then(regex = r#"^the object "([^"]+)" reads back intact$"#)]
async fn then_one_object_intact(w: &mut KisekiWorld, name: String) {
    ik6_read_intact(w, &name).await;
}

#[when("the storage node restarts with its epoch checks turned off")]
async fn when_storage_node_restarts_without_epoch_checks(w: &mut KisekiWorld) {
    // As seldom as a node can be told to check, 300 s: what it holds after the
    // restart is what its boot fetch got (GH #358).
    w.server_mut()
        .restart_with_env(&[("KISEKI_MASTER_KEY_POLL_SECS", "300")])
        .await
        .expect("restart kiseki-server");
}

#[given("a backup of the keyserver's data")]
async fn given_keyserver_backup(w: &mut KisekiWorld) {
    let kept = w.server().keyserver.back_up("backup").await;
    kept.expect("back up the keyserver");
}

#[when("the keyserver is restored from the backup")]
async fn when_keyserver_restored(w: &mut KisekiWorld) {
    let restored = w.server().keyserver.restore("backup", "newest").await;
    restored.expect("run the keyserver on the backup");
}

/// The next number after the backup's is the one that the node knows already,
/// and the key under it is another.
#[when("the restored keyserver is rotated, which makes another key of the node's epoch")]
async fn when_restored_keyserver_rotated(w: &mut KisekiWorld) {
    let rotated = w.server().keyserver.rotate_system_key().await;
    let epoch = rotated.expect("RotateSystemKey").to_string();
    assert_eq!(epoch, w.server().response_state["ik6-new-epoch"]);
}

#[then(regex = r"^for (\d+) seconds the node's health endpoint still reports not ready$")]
async fn then_health_stays_not_ready(w: &mut KisekiWorld, secs: u64) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < until {
        let code = ks_health(w).await;
        assert_eq!(code, 503, "I-K6: the node took a key that is not its own");
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

#[when("the keyserver has its newest data again")]
async fn when_keyserver_newest(w: &mut KisekiWorld) {
    let restored = w.server().keyserver.restore("newest", "older").await;
    restored.expect("run the keyserver on its newest data");
}

#[then(regex = r"^for (\d+) seconds the node goes on sealing under the new epoch$")]
async fn then_node_does_not_go_back(w: &mut KisekiWorld, secs: u64) {
    let want: i64 = w.server().response_state["ik6-new-epoch"].parse().unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < until {
        let got = ik6_gauge(w, "kiseki_master_key_epoch").await;
        assert_eq!(got, Some(want), "I-K6: the node went back");
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

#[when("the storage node restarts and waits 3 seconds for its key")]
async fn when_storage_node_restarts_without_key(w: &mut KisekiWorld) {
    let env = [("KISEKI_MASTER_KEY_BOOT_WAIT_SECS", "3")];
    let started = w.server_mut().restart_unready(&env).await;
    started.expect("restart kiseki-server");
}

// --- I-K6 across nodes (GH #358) ---
//
// A dedicated 3-node cluster (its keyserver is rotated, which no shared
// cluster's scenarios expect). The node that accepted each PUT sealed it;
// every other node must open it. State rides in
// `w.cluster.name_index_state`: `ik6x-writer` is the writing node's id.

fn ik6x_guard(w: &KisekiWorld) -> &crate::steps::cluster_harness::ClusterHarness {
    w.cluster
        .cluster_guard
        .as_ref()
        .expect("no cluster: the Given must run first")
}

async fn ik6x_gauge(node: &crate::steps::cluster_harness::NodeHandle, name: &str) -> Option<i64> {
    let text = node
        .http
        .get(node.admin_url("metrics"))
        .send()
        .await
        .ok()?
        .text()
        .await
        .ok()?;
    text.lines()
        .find(|l| l.starts_with(name) && l[name.len()..].starts_with(' '))
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse::<f64>().ok())
        .map(|v| v as i64)
}

#[given("a 3-node kiseki cluster whose nodes check their master key epochs every second")]
async fn given_epoch_watch_cluster(w: &mut KisekiWorld) {
    let arc = crate::steps::cluster_harness::acquire_cluster_3_epoch_watch()
        .await
        .expect("failed to start the 3-node epoch-watch cluster");
    let guard = arc.lock_owned().await;
    assert!(
        guard.leader_id().await.is_some(),
        "the epoch-watch cluster has no elected leader"
    );
    w.cluster.cluster_guard = Some(guard);
}

#[when(regex = r#"^the shard leader stores the object "([^"]+)"$"#)]
async fn when_leader_stores_object(w: &mut KisekiWorld, name: String) {
    let guard = ik6x_guard(w);
    let body = ik6_body(&name);
    // Leader-aware: a follower may answer "leader unavailable" rather
    // than forward; retry on the leader it names.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut node_id = guard.leader_id().await.unwrap_or(1);
    loop {
        let node = guard.node(node_id);
        let url = format!("{}/default/ik6-{name}.bin", node.s3_base);
        let resp = node.http.put(&url).body(body.clone()).send().await;
        if matches!(&resp, Ok(r) if r.status().is_success()) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "S3 PUT {name} did not succeed within 30s: {resp:?}"
        );
        node_id = guard.leader_id().await.unwrap_or(1);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let writer = node_id.to_string();
    if let Some(prev) = w.cluster.name_index_state.get("ik6x-writer") {
        assert_eq!(
            prev, &writer,
            "leadership moved between PUTs; the scenario needs one writer"
        );
    }
    w.cluster
        .name_index_state
        .insert("ik6x-writer".into(), writer);
}

#[when("the system master key is rotated on the cluster's keyserver")]
async fn when_rotate_cluster_system_key(w: &mut KisekiWorld) {
    let new_epoch = ik6x_guard(w)
        .keyserver()
        .rotate_system_key()
        .await
        .expect("RotateSystemKey");
    w.cluster
        .name_index_state
        .insert("ik6x-epoch".into(), new_epoch.to_string());
}

#[then(
    regex = r"^within (\d+) seconds every node seals under the new epoch and holds (\d+) epochs$"
)]
async fn then_every_node_takes_epoch(w: &mut KisekiWorld, secs: u64, held: i64) {
    let want: i64 = w
        .cluster
        .name_index_state
        .get("ik6x-epoch")
        .expect("no rotation recorded")
        .parse()
        .expect("epoch");
    let guard = ik6x_guard(w);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    for node in guard.nodes() {
        loop {
            let epoch = ik6x_gauge(node, "kiseki_master_key_epoch").await;
            let n = ik6x_gauge(node, "kiseki_master_key_epochs_held").await;
            if epoch == Some(want) && n == Some(held) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "I-K6: node-{} has (epoch, held) = ({epoch:?}, {n:?}), want ({want}, {held})",
                node.node_id
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
}

/// #367: an operator can see that a rotation has arrived. Until 2026-12-26
/// the command showed a store of the node's own that seals no data.
#[then("kiseki-admin shows the new epoch as current on every node, and the old one as held")]
async fn then_keys_status_shows_rotation(w: &mut KisekiWorld) {
    let new: u64 = w.cluster.name_index_state["ik6x-epoch"]
        .parse()
        .expect("epoch");
    let admin = crate::steps::keyserver_fixture::find_admin_binary().expect("kiseki-admin");
    for node in ik6x_guard(w).nodes() {
        let out = std::process::Command::new(&admin)
            .env_clear()
            .args(["--endpoint", node.admin_url("").trim_end_matches('/')])
            .args(["--json", "keys", "status"])
            .output()
            .expect("run kiseki-admin");
        let said: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("node-{}: {e}: {out:?}", node.node_id));
        assert_eq!(said["current_epoch"], new, "node-{}: {said}", node.node_id);
        assert_eq!(
            said["epochs"],
            serde_json::json!([
                {"epoch": new - 1, "is_current": false},
                {"epoch": new, "is_current": true},
            ]),
            "node-{}",
            node.node_id
        );
    }
}

#[then(regex = r"^within (\d+) seconds every other node reads all three objects intact$")]
async fn then_other_nodes_read_objects(w: &mut KisekiWorld, secs: u64) {
    let writer: u64 = w
        .cluster
        .name_index_state
        .get("ik6x-writer")
        .expect("no PUT recorded")
        .parse()
        .expect("node id");
    let guard = ik6x_guard(w);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let mut readers = 0;
    for node in guard.nodes().filter(|n| n.node_id != writer) {
        readers += 1;
        for name in ["cross-before", "cross-after", "inline-cross-after"] {
            let url = format!("{}/default/ik6-{name}.bin", node.s3_base);
            let want = ik6_body(name);
            // The name arrives through this node's hydrator; give it time,
            // bounded. A wrong body is never retried.
            loop {
                let resp = node.http.get(&url).send().await;
                match resp {
                    Ok(r) if r.status().is_success() => {
                        let got = r.bytes().await.expect("GET body");
                        assert!(
                            got.as_ref() == want.as_slice(),
                            "I-K6: node-{} read {name} back changed ({} bytes, want {})",
                            node.node_id,
                            got.len(),
                            want.len()
                        );
                        break;
                    }
                    other => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "I-K6: node-{} cannot read {name} sealed by node-{writer}: {:?}",
                            node.node_id,
                            other.map(|r| r.status())
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                }
            }
        }
    }
    assert!(readers >= 2, "a 3-node cluster has two non-writing nodes");
}

// === I-K2: no plaintext crosses a component boundary (Phase 24) ===
//
// A dedicated 3-node cluster whose Raft and fabric hops all pass through a
// recording forwarder. The same marker objects are written to node-1; no
// byte that crossed between nodes may contain the marker. The step also
// requires that at least the large object's size crossed, so a tap that
// saw no replication cannot pass. In-process hops (gateway to log, gateway
// to chunk on one node) have no wire and are not observed here. Mutant:
// `verification/mutants/I-K2.patch` (the Rev 2 seal, `seal_object`, stores the plaintext).

#[given("a 3-node kiseki cluster whose inter-node traffic is recorded")]
async fn given_tapped_cluster(w: &mut KisekiWorld) {
    let arc = crate::steps::cluster_harness::acquire_cluster_3_tapped(IK1_MARKER)
        .await
        .expect("failed to start the wire-tapped 3-node cluster");
    let guard = arc.lock_owned().await;
    assert!(
        guard.leader_id().await.is_some(),
        "the wire-tapped cluster has no elected leader"
    );
    w.cluster.cluster_guard = Some(guard);
}

#[when("a client S3 PUTs the plaintext-marker objects to node-1")]
async fn when_put_marker_objects_node1(w: &mut KisekiWorld) {
    let guard = w
        .cluster
        .cluster_guard
        .as_ref()
        .expect("no cluster: the Given must run first");
    for (key, body) in [
        ("ik2-small.bin", IK1_MARKER.to_vec()),
        ("ik2-large.bin", ik1_large_body()),
    ] {
        // Leader-aware: a follower may answer "leader unavailable"
        // rather than forward; retry on the leader it names.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut node_id = 1;
        loop {
            let node = guard.node(node_id);
            let url = format!("{}/default/{key}", node.s3_base);
            let resp = node.http.put(&url).body(body.clone()).send().await;
            if matches!(&resp, Ok(r) if r.status().is_success()) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "S3 PUT {key} did not succeed within 30s: {resp:?}"
            );
            node_id = guard.leader_id().await.unwrap_or(1);
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
}

#[then("no byte that crossed between nodes contains the marker")]
async fn then_no_marker_on_wire(w: &mut KisekiWorld) {
    let guard = w
        .cluster
        .cluster_guard
        .as_ref()
        .expect("no cluster: the Given must run first");
    let tap = guard
        .wire_tap()
        .expect("this cluster was not started with a wire tap");
    // Replication-3 sends the chunk to peers before the PUT is acked; give
    // the remaining replica a moment, bounded.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while tap.bytes() < IK1_LARGE_LEN as u64 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        tap.bytes() >= IK1_LARGE_LEN as u64,
        "only {} bytes crossed between nodes, less than the {IK1_LARGE_LEN}-byte object: \
         replication did not pass the tap, so the scan shows nothing",
        tap.bytes()
    );
    assert!(
        !tap.marker_seen(),
        "I-K2: plaintext crossed between Kiseki components — the marker was on the wire"
    );
}

// --- GH #109: fail closed without the system master key ---

async fn ks_health(w: &KisekiWorld) -> u16 {
    let url = format!("http://127.0.0.1:{}/health", w.server().ports.metrics);
    w.server()
        .http
        .get(&url)
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
        .map_or(0, |r| r.status().as_u16())
}

async fn ks_put(w: &KisekiWorld, key: &str) -> u16 {
    let url = w.server().s3_url(&format!("default/{key}"));
    w.server()
        .http
        .put(&url)
        .body(b"gh109".to_vec())
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
        .map_or(0, |r| r.status().as_u16())
}

#[given("a storage node whose keyserver is down at boot")]
async fn given_node_keyserver_down(w: &mut KisekiWorld) {
    w.server = Some(
        crate::steps::harness::ServerHarness::start_with_keyserver_down()
            .await
            .expect("start kiseki-server with its keyserver down"),
    );
    // The node binds its listeners after the (1 s) boot wait.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while ks_health(w).await == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "metrics port never answered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

#[then("the node's health endpoint reports not ready")]
async fn then_health_not_ready(w: &mut KisekiWorld) {
    assert_eq!(
        ks_health(w).await,
        503,
        "/health must be 503 without the master key"
    );
}

#[then("an S3 PUT to the node is refused as unavailable")]
async fn then_put_refused(w: &mut KisekiWorld) {
    assert_eq!(
        ks_put(w, "gh109-before.bin").await,
        503,
        "a PUT must be refused (503) without the master key"
    );
}

#[when("the node's keyserver starts")]
async fn when_keyserver_starts(w: &mut KisekiWorld) {
    w.server()
        .keyserver
        .start_process()
        .await
        .expect("start kiseki-keyserver");
}

#[then("the node's health endpoint reports ready within 30 seconds")]
async fn then_health_ready(w: &mut KisekiWorld) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let code = ks_health(w).await;
        if code == 200 {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "/health still {code} 30 s after the keyserver started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

#[then("an S3 PUT to the node succeeds")]
async fn then_put_succeeds(w: &mut KisekiWorld) {
    // The S3 bootstrap may lag readiness slightly; retry briefly.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let code = ks_put(w, "gh109-after.bin").await;
        if (200..300).contains(&code) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "PUT still {code} after the node became ready"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}
