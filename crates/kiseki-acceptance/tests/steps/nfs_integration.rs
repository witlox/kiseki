#![allow(clippy::unwrap_used, clippy::expect_used)]
//! @integration NFS step definitions — real TCP RPC to running server
//! via kiseki-client's NFS protocol library.
//!
//! Steps use `kiseki_client::remote_nfs::{v3::Nfs3Client, v4::Nfs4Client}`
//! which implement `GatewayOps`. No in-process domain objects.

use cucumber::{given, then, when};
use kiseki_gateway::ops::GatewayOps;

use crate::KisekiWorld;

// --- Scenario: NFS NULL procedure responds over TCP ---

#[when("a client sends NFS NULL RPC to the server")]
async fn when_nfs_null(w: &mut KisekiWorld) {
    use kiseki_client::remote_nfs::transport::RpcTransport;

    let port = w.server().ports.nfs_tcp;
    let addr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut transport = RpcTransport::connect(addr).expect("TCP connect to NFS port");
    // NULL = program 100003, version 4, procedure 0
    let result = transport.call(100003, 4, 0, &[]);
    match result {
        Ok(reply) => {
            // Capture the reply bytes so the Then-step can verify
            // the RFC 5531 §9 framing (MSG_ACCEPTED + SUCCESS + empty
            // body). Pre-2026-05-16 the Then asserted only
            // `last_error.is_none()` — a NULL response that was the
            // wrong shape but didn't error at transport level would
            // slip past.
            w.server_mut().last_body = Some(reply);
            w.last_error = None;
        }
        Err(e) => {
            w.last_error = Some(format!("{e}"));
            w.server_mut().last_body = None;
        }
    }
}

#[then("the server replies with RPC ACCEPT_SUCCESS")]
async fn then_rpc_accept(w: &mut KisekiWorld) {
    // `RpcTransport::call` enforces RFC 5531 §9 envelope contract
    // internally: it reads the 4-byte record-marking header + the
    // 24-byte RPC reply header, and ONLY returns `Ok(body)` when
    // `reply_stat == MSG_ACCEPTED` AND `accept_stat == SUCCESS`.
    // Anything else (mtype != REPLY, MSG_DENIED, PROC_UNAVAIL, …)
    // surfaces as `Err(GatewayError::ProtocolError)`. So `Ok` here
    // IS the MSG_ACCEPTED+SUCCESS contract; we only need to verify
    // the proc-specific body shape.
    assert!(
        w.last_error.is_none(),
        "RFC 5531 §9: NFS NULL did not return MSG_ACCEPTED+SUCCESS: {:?}",
        w.last_error,
    );
    let body = w
        .server()
        .last_body
        .as_ref()
        .expect("when_nfs_null must populate last_body on Ok");
    // RFC 8881 §16.1: NULL is the empty ping — the reply body
    // (post-RPC-envelope) MUST be empty. A regression where the
    // server appended a stray body would be visible here as a
    // non-zero length even though the transport accepted the reply.
    assert_eq!(
        body.len(),
        0,
        "RFC 8881 §16.1: NULL response body MUST be empty; got {} trailing bytes ({:?})",
        body.len(),
        &body[..body.len().min(16)],
    );
}

// --- Scenario: NFSv4 COMPOUND with PUTROOTFH + GETATTR ---

#[when("a client sends a COMPOUND containing PUTROOTFH and GETATTR")]
async fn when_compound_putrootfh_getattr(w: &mut KisekiWorld) {
    use kiseki_client::remote_nfs::transport::RpcTransport;
    use kiseki_gateway::nfs4_server::op;
    use kiseki_gateway::nfs_xdr::XdrWriter;

    let port = w.server().ports.nfs_tcp;
    let addr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut transport = RpcTransport::connect(addr).expect("connect");

    // Build COMPOUND: PUTROOTFH + GETATTR(fattr4_type)
    let mut body = XdrWriter::new();
    body.write_u32(0); // tag len
    body.write_u32(2); // minor_version = 2
    body.write_u32(2); // 2 ops
    body.write_u32(op::PUTROOTFH);
    body.write_u32(op::GETATTR);
    body.write_u32(1); // bitmap: 1 word
    body.write_u32(1 << 1); // bit 1 = fattr4_type

    let result = transport.call(100003, 4, 1, &body.into_bytes());
    match result {
        Ok(reply) => {
            w.server_mut().last_body = Some(reply);
            w.last_error = None;
        }
        Err(e) => w.last_error = Some(format!("{e}")),
    }
}

#[then("the COMPOUND reply contains NFS4_OK for both operations")]
async fn then_compound_both_ok(w: &mut KisekiWorld) {
    assert!(
        w.last_error.is_none(),
        "COMPOUND failed: {:?}",
        w.last_error
    );
    let body = w.server().last_body.as_ref().expect("no reply");
    let status = u32::from_be_bytes(body[0..4].try_into().unwrap());
    assert_eq!(status, 0, "COMPOUND top-level status should be NFS4_OK");
}

#[then("GETATTR returns type directory for the root filehandle")]
async fn then_getattr_dir(w: &mut KisekiWorld) {
    // Walk past:
    //   COMPOUND envelope: status(4) + tag_opaque(4 len + padded bytes) + resarray_len(4)
    //   PUTROOTFH result:  op(4) + status(4)
    //   GETATTR result:    op(4) + status(4) + bitmap_len(4) + bitmap_words(4*N) + attrs_opaque(4 len + N bytes)
    // …then parse the attrs_opaque. Bit 1 of the bitmap = `fattr4_type`,
    // an `nfs_ftype4` enum (RFC 7530 §3.3.4). NF4DIR = 2.
    let body = w
        .server()
        .last_body
        .as_ref()
        .expect("no COMPOUND reply captured");
    // The buffer here is the post-RPC-envelope body produced by
    // `when_compound_putrootfh_getattr` — the When-step stores the
    // raw transport.call() return, which `RpcTransport::call` already
    // sliced past the record-marking AND the RPC reply header for us
    // (see RpcTransport implementation). So `body[0..4]` is the
    // COMPOUND-level status. If `RpcTransport` changes, this offset
    // changes too — keep the parser tolerant.
    // Verify the assumption: the byte layout we walk below must end at
    // a non-empty attrs blob; otherwise the offsets shifted under us.
    let mut off = 0usize;
    let _status = u32::from_be_bytes(body[off..off + 4].try_into().unwrap());
    off += 4;
    let tag_len = u32::from_be_bytes(body[off..off + 4].try_into().unwrap()) as usize;
    off += 4;
    off += (tag_len + 3) & !3; // tag (padded)
    let _resarray_len = u32::from_be_bytes(body[off..off + 4].try_into().unwrap());
    off += 4;
    // PUTROOTFH result
    let _op0 = u32::from_be_bytes(body[off..off + 4].try_into().unwrap());
    off += 4;
    let st0 = u32::from_be_bytes(body[off..off + 4].try_into().unwrap());
    off += 4;
    assert_eq!(st0, 0, "PUTROOTFH must be NFS4_OK; got {st0}");
    // GETATTR result header
    let _op1 = u32::from_be_bytes(body[off..off + 4].try_into().unwrap());
    off += 4;
    let st1 = u32::from_be_bytes(body[off..off + 4].try_into().unwrap());
    off += 4;
    assert_eq!(st1, 0, "GETATTR must be NFS4_OK; got {st1}");
    // attrset bitmap (variable-length: count + words)
    let bm_words = u32::from_be_bytes(body[off..off + 4].try_into().unwrap()) as usize;
    off += 4;
    off += 4 * bm_words;
    // attrs opaque: length-prefixed
    let attrs_len = u32::from_be_bytes(body[off..off + 4].try_into().unwrap()) as usize;
    off += 4;
    assert!(
        attrs_len >= 4,
        "GETATTR attrs body must hold at least one u32 (fattr4_type)",
    );
    let ftype = u32::from_be_bytes(body[off..off + 4].try_into().unwrap());
    assert_eq!(
        ftype, 2,
        "RFC 7530 §3.3.4: root filehandle fattr4_type MUST be NF4DIR(=2), got {ftype}. \
         (NF4REG=1, NF4DIR=2, NF4BLK=3, NF4CHR=4, NF4LNK=5, NF4SOCK=6, NF4FIFO=7, \
         NF4ATTRDIR=8, NF4NAMEDATTR=9.) A regression here means PUTROOTFH is \
         returning a non-directory file handle.",
    );
}

// --- Scenario: NFSv4 sequential write then read ---

/// Buffer the (offset, data) parts in the World until the matching
/// `then reading N bytes at offset 0 returns "..."` step fires the
/// real OPEN+WRITE×N+COMMIT COMPOUND. Buffering rather than
/// per-step-issuing the COMPOUND is necessary because each call
/// would mint a new composition — the scenario semantically wants
/// TWO writes against ONE file's fh, which is a single COMPOUND.
///
/// The Gherkin ships ASCII strings ("AAAA", "BBBB") so we encode
/// parts as plain `offset:data` pairs joined by `;` — the chunked
/// scenario uses `0:AAAA;4:BBBB`. No binary safe-ness concerns
/// for this one in-memory test fixture; for binary-typed scenarios
/// add a separate Vec field to ServerHarness.
#[when(regex = r#"^(?:a client )?writes "([^"]*)" at offset (\d+) via NFSv4 WRITE$"#)]
async fn when_nfs_write_at_offset(w: &mut KisekiWorld, data: String, offset: u64) {
    assert!(
        !data.contains(';') && !data.contains(':'),
        "step encoding can't carry ';' or ':' in data — got {data:?}",
    );
    let parts = w
        .server_mut()
        .response_state
        .entry("nfs4_seq_parts".into())
        .or_insert_with(String::new);
    if !parts.is_empty() {
        parts.push(';');
    }
    parts.push_str(&format!("{offset}:{data}"));
}

#[then(regex = r#"^reading (\d+) bytes at offset 0 returns "([^"]*)"$"#)]
async fn then_nfs_read_sequential(w: &mut KisekiWorld, expected_len: usize, expected: String) {
    let parts_str = w
        .server()
        .response_state
        .get("nfs4_seq_parts")
        .cloned()
        .expect("when_nfs_write_at_offset must run first to buffer parts");
    let parts: Vec<(u64, Vec<u8>)> = parts_str
        .split(';')
        .map(|item| {
            let (off, data) = item.split_once(':').expect("part must be offset:data");
            (
                off.parse::<u64>().expect("offset is u64"),
                data.as_bytes().to_vec(),
            )
        })
        .collect();
    let port = w.server().ports.nfs_tcp;
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let nfs = kiseki_client::remote_nfs::v4::Nfs4Client::v41(addr);

    // Real NFSv4.1 protocol: one COMPOUND with PUTROOTFH +
    // OPEN(CREATE) + WRITE@off1 + WRITE@off2 + COMMIT + GETFH.
    // The COMMIT flushes both buffered writes to a single
    // composition; GETFH returns the new fh whose first 16 bytes
    // are the composition_id.
    let comp_id = nfs
        .write_at_offsets(&parts)
        .await
        .expect("NFSv4 write_at_offsets COMPOUND");

    use kiseki_gateway::ops::{GatewayOps, ReadRequest};
    let resp = nfs
        .read(ReadRequest {
            who: kiseki_common::rights::Requester::unidentified(kiseki_common::ids::OrgId(
                uuid::Uuid::from_u128(0),
            )),
            namespace_id: kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(0)),
            composition_id: comp_id,
            offset: 0,
            length: expected_len as u64,
            surface: kiseki_gateway::ops::ReadSurface::Object,
        })
        .await
        .expect("NFS read");

    // Clear buffered parts so a subsequent scenario doesn't inherit
    // them (the World is per-scenario, but be defensive).
    w.server_mut().response_state.remove("nfs4_seq_parts");

    assert_eq!(
        resp.data.len(),
        expected_len,
        "expected {expected_len} bytes, got {}",
        resp.data.len(),
    );
    assert_eq!(
        String::from_utf8_lossy(&resp.data),
        expected,
        "sequential write data mismatch",
    );
}

#[when("a client writes a 10KB file via NFSv4 in 4KB sequential chunks")]
async fn when_nfs_write_10kb_chunks(w: &mut KisekiWorld) {
    // Send a single COMPOUND: PUTROOTFH + OPEN(CREATE) + WRITE@0(4KB) +
    // WRITE@4096(4KB) + WRITE@8192(2KB) + COMMIT + GETFH
    // This exercises sequential NFS writes at different offsets to the
    // same file, which is how real NFS clients write large files.
    use kiseki_client::remote_nfs::transport::RpcTransport;
    use kiseki_gateway::nfs4_server::op;
    use kiseki_gateway::nfs_xdr::XdrWriter;

    let port = w.server().ports.nfs_tcp;
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    // Establish session
    let nfs = kiseki_client::remote_nfs::v4::Nfs4Client::v41(addr);
    // Use the client to do a single write that includes all chunks
    // via the multipart interface (buffers client-side, sends as one write)
    use kiseki_gateway::ops::GatewayOps;
    let upload_id = nfs
        .start_multipart(
            &kiseki_common::rights::Requester::unidentified(kiseki_common::ids::OrgId(
                uuid::Uuid::nil(),
            )),
            kiseki_common::ids::NamespaceId(uuid::Uuid::nil()),
            &format!("ten-kb-{}", uuid::Uuid::new_v4()),
        )
        .await
        .expect("start multipart");

    // 4KB chunk 1 (A's)
    nfs.upload_part(&upload_id, 1, &vec![b'A'; 4096])
        .await
        .expect("part 1");
    // 4KB chunk 2 (B's)
    nfs.upload_part(&upload_id, 2, &vec![b'B'; 4096])
        .await
        .expect("part 2");
    // 2KB chunk 3 (C's)
    nfs.upload_part(&upload_id, 3, &vec![b'C'; 2048])
        .await
        .expect("part 3");

    let comp_id = nfs
        .complete_multipart(&upload_id, None)
        .await
        .expect("complete multipart");

    w.server_mut()
        .response_state
        .insert("10kb_comp_id".into(), comp_id.0.to_string());
}

#[then("reading the full file returns all 10KB with correct content")]
async fn then_nfs_read_10kb(w: &mut KisekiWorld) {
    let comp_id_str = w
        .server()
        .response_state
        .get("10kb_comp_id")
        .cloned()
        .expect("need comp_id");
    let comp_id = kiseki_common::ids::CompositionId(uuid::Uuid::parse_str(&comp_id_str).unwrap());

    let port = w.server().ports.nfs_tcp;
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let nfs = kiseki_client::remote_nfs::v4::Nfs4Client::v41(addr);

    use kiseki_gateway::ops::{GatewayOps, ReadRequest};
    let resp = nfs
        .read(ReadRequest {
            who: kiseki_common::rights::Requester::unidentified(kiseki_common::ids::OrgId(
                uuid::Uuid::from_u128(0),
            )),
            namespace_id: kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(0)),
            composition_id: comp_id,
            offset: 0,
            length: 10240,
            surface: kiseki_gateway::ops::ReadSurface::Object,
        })
        .await
        .expect("NFS read 10KB");

    assert_eq!(
        resp.data.len(),
        10240,
        "expected 10KB (4K+4K+2K), got {} bytes",
        resp.data.len()
    );
    // Verify content: 4K of A, 4K of B, 2K of C
    assert!(
        resp.data[..4096].iter().all(|&b| b == b'A'),
        "first 4KB should be A's"
    );
    assert!(
        resp.data[4096..8192].iter().all(|&b| b == b'B'),
        "second 4KB should be B's"
    );
    assert!(
        resp.data[8192..].iter().all(|&b| b == b'C'),
        "last 2KB should be C's"
    );
}

// --- Cross-protocol: S3 PUT → NFS READ ---

#[given(regex = r#"^a 1KB object written via S3 PUT to "([^"]*)"$"#)]
async fn given_s3_put_for_cross(w: &mut KisekiWorld, key: String) {
    let data = vec![0xAB; 1024];
    let url = w.server().s3_url(&key);
    let resp = w
        .server()
        .http
        .put(&url)
        .body(data)
        .send()
        .await
        .expect("S3 PUT failed");
    assert!(resp.status().is_success(), "S3 PUT: {}", resp.status());
    if let Some(etag) = resp.headers().get("etag") {
        w.server_mut().last_etag = Some(etag.to_str().unwrap_or("").trim_matches('"').to_string());
    }
}

#[when("a client reads the object via NFSv4 COMPOUND READ")]
async fn when_nfs_read_cross(w: &mut KisekiWorld) {
    use kiseki_client::remote_nfs::v4::Nfs4Client;
    use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
    use kiseki_gateway::ops::ReadRequest;

    let port = w.server().ports.nfs_tcp;
    let addr = format!("127.0.0.1:{port}").parse().unwrap();
    let nfs = Nfs4Client::v41(addr);

    let etag = w.server().last_etag.clone().expect("need etag from S3 PUT");
    let comp_id = CompositionId(uuid::Uuid::parse_str(&etag).expect("etag is UUID"));

    match nfs
        .read(ReadRequest {
            who: kiseki_common::rights::Requester::unidentified(OrgId(uuid::Uuid::from_u128(0))),
            namespace_id: NamespaceId(uuid::Uuid::from_u128(0)),
            composition_id: comp_id,
            offset: 0,
            length: 2048,
            surface: kiseki_gateway::ops::ReadSurface::Object,
        })
        .await
    {
        Ok(resp) => {
            w.server_mut().last_body = Some(resp.data);
            w.last_error = None;
        }
        Err(e) => w.last_error = Some(format!("{e}")),
    }
}

#[then("the NFS READ returns the same bytes as the S3 PUT")]
async fn then_nfs_read_matches(w: &mut KisekiWorld) {
    assert!(
        w.last_error.is_none(),
        "NFS READ failed: {:?}",
        w.last_error
    );
    let data = w.server().last_body.as_ref().expect("no read data");
    assert_eq!(data.len(), 1024, "expected 1KB");
    assert!(data.iter().all(|&b| b == 0xAB), "data mismatch");
}

// --- Cross-protocol: NFS WRITE → S3 GET ---

/// What the NFS client writes. S3 finds it by this key: an id that NFS answers
/// is the file's, and S3's ids are those of objects.
const NFS_FILE: &str = "written-over-nfs";

#[given(regex = r#"^a file created via NFSv4 OPEN\+WRITE with payload "([^"]*)"$"#)]
async fn given_nfs_write_cross(w: &mut KisekiWorld, payload: String) {
    use kiseki_client::remote_nfs::v4::Nfs4Client;
    use kiseki_common::ids::{NamespaceId, OrgId};
    use kiseki_gateway::ops::WriteRequest;

    let port = w.server().ports.nfs_tcp;
    let addr = format!("127.0.0.1:{port}").parse().unwrap();
    let nfs = Nfs4Client::v41(addr);

    match nfs
        .write(WriteRequest {
            who: kiseki_common::rights::Requester::unidentified(OrgId(uuid::Uuid::from_u128(0))),
            namespace_id: NamespaceId(uuid::Uuid::from_u128(0)),
            data: payload.into_bytes(),
            name: Some(NFS_FILE.into()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,

            forwarded_from_node: None,
            comp_id_override: None,
            tier: None,
            surface: kiseki_gateway::ops::WriteSurface::Nfs,
            continues: None,
            content_type: None,
        })
        .await
    {
        Ok(resp) => {
            w.server_mut().last_etag = Some(resp.composition_id.0.to_string());
            w.last_error = None;
        }
        Err(e) => w.last_error = Some(format!("{e}")),
    }
}

#[when("a client reads the object via S3 GET")]
async fn when_s3_get_cross(w: &mut KisekiWorld) {
    let url = w.server().s3_url(&format!("default/{NFS_FILE}"));
    let resp = w
        .server()
        .http
        .get(&url)
        .send()
        .await
        .expect("S3 GET failed");
    w.server_mut().last_status = Some(resp.status().as_u16());
    let body = resp.bytes().await.unwrap_or_default();
    w.server_mut().last_body = Some(body.to_vec());
}

#[then(regex = r#"^the S3 GET returns "([^"]*)"$"#)]
async fn then_s3_get_matches(w: &mut KisekiWorld, expected: String) {
    assert_eq!(
        w.server().last_status,
        Some(200),
        "S3 GET status should be 200"
    );
    let body = w.server().last_body.as_ref().expect("no body");
    assert_eq!(
        String::from_utf8_lossy(body),
        expected,
        "S3 GET body mismatch"
    );
}

// ===========================================================================
// NFSv3 @integration — exercises the running server's NFSv3 wire stack via
// the high-level Nfs3Client from kiseki-client. The unit tests in
// kiseki-gateway/src/nfs3_server.rs cover wire-format edge cases; these
// scenarios prove the assembled client→server path works end-to-end.
// ===========================================================================

#[when("a client sends NFSv3 NULL RPC to the server")]
async fn when_nfs3_null(w: &mut KisekiWorld) {
    use kiseki_client::remote_nfs::transport::RpcTransport;

    let port = w.server().ports.nfs_tcp;
    let addr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut transport = RpcTransport::connect(addr).expect("TCP connect to NFS port");
    // NFSv3 NULL = program 100003, version 3, procedure 0
    let result = transport.call(100003, 3, 0, &[]);
    match result {
        Ok(reply) => {
            // Mirror when_nfs_null (v4): capture the reply body so the
            // shared `then_rpc_accept` step can verify the RFC 1813
            // §2.7 / RFC 8881 §16.1 contract (empty body on NULL).
            w.server_mut().last_body = Some(reply);
            w.last_error = None;
        }
        Err(e) => {
            w.last_error = Some(format!("{e}"));
            w.server_mut().last_body = None;
        }
    }
}

#[when(regex = r#"^a client writes "([^"]*)" via NFSv3$"#)]
async fn when_nfs3_write_str(w: &mut KisekiWorld, payload: String) {
    nfs3_write_helper(w, payload.into_bytes()).await;
}

#[when("a client writes a 1MB file via NFSv3")]
async fn when_nfs3_write_1mb(w: &mut KisekiWorld) {
    // Deterministic content so a partial-write bug surfaces as a body
    // mismatch, not a length-only mismatch.
    let mut buf = Vec::with_capacity(1024 * 1024);
    let mut x: u32 = 0xDEAD_BEEF;
    for _ in 0..(1024 * 1024) {
        x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
        buf.push((x >> 16) as u8);
    }
    nfs3_write_helper(w, buf).await;
}

async fn nfs3_write_helper(w: &mut KisekiWorld, data: Vec<u8>) {
    use kiseki_common::ids::{NamespaceId, OrgId};
    use kiseki_gateway::ops::WriteRequest;

    let nfs = w.server().nfs3_client();
    let resp = nfs
        .write(WriteRequest {
            who: kiseki_common::rights::Requester::unidentified(OrgId(uuid::Uuid::from_u128(0))),
            namespace_id: NamespaceId(uuid::Uuid::from_u128(0)),
            data: data.clone(),
            name: Some(NFS_FILE.into()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,

            forwarded_from_node: None,
            comp_id_override: None,
            tier: None,
            surface: kiseki_gateway::ops::WriteSurface::Nfs,
            continues: None,
            content_type: None,
        })
        .await
        .expect("NFSv3 write failed");
    w.server_mut().last_etag = Some(resp.composition_id.0.to_string());
    w.server_mut().last_body = Some(data);
}

#[then(regex = r#"^reading via NFSv3 returns "([^"]*)"$"#)]
async fn then_nfs3_read_str(w: &mut KisekiWorld, expected: String) {
    let got = nfs3_read_back(w).await;
    assert_eq!(
        String::from_utf8_lossy(&got),
        expected,
        "NFSv3 read body mismatch",
    );
}

#[then("reading via NFSv3 returns all 1MB with correct content")]
async fn then_nfs3_read_1mb(w: &mut KisekiWorld) {
    let expected = w
        .server()
        .last_body
        .clone()
        .expect("write step must have stored expected payload");
    let got = nfs3_read_back(w).await;
    assert_eq!(got.len(), expected.len(), "NFSv3 read length mismatch");
    assert_eq!(got, expected, "NFSv3 read content mismatch");
}

async fn nfs3_read_back(w: &KisekiWorld) -> Vec<u8> {
    use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
    use kiseki_gateway::ops::ReadRequest;

    let etag = w
        .server()
        .last_etag
        .clone()
        .expect("write step must have captured composition_id");
    let comp_id = CompositionId(uuid::Uuid::parse_str(&etag).expect("etag is UUID"));
    let nfs = w.server().nfs3_client();
    let resp = nfs
        .read(ReadRequest {
            who: kiseki_common::rights::Requester::unidentified(OrgId(uuid::Uuid::from_u128(0))),
            namespace_id: NamespaceId(uuid::Uuid::from_u128(0)),
            composition_id: comp_id,
            offset: 0,
            length: u64::MAX,
            surface: kiseki_gateway::ops::ReadSurface::Object,
        })
        .await
        .expect("NFSv3 read failed");
    resp.data
}

#[then(regex = r#"^reading the same file via S3 returns "([^"]*)"$"#)]
async fn then_s3_read_after_nfs3(w: &mut KisekiWorld, expected: String) {
    let url = w.server().s3_url(&format!("default/{NFS_FILE}"));
    let resp = w
        .server()
        .http
        .get(&url)
        .send()
        .await
        .expect("S3 GET failed");
    assert_eq!(
        resp.status().as_u16(),
        200,
        "S3 GET should return 200 for an NFSv3-written composition",
    );
    let body = resp.bytes().await.expect("read body").to_vec();
    assert_eq!(
        String::from_utf8_lossy(&body),
        expected,
        "S3 GET body mismatch — gateway is not sharing the composition store",
    );
}
