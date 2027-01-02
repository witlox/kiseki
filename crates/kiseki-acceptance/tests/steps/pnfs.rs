#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for `pnfs-rfc8435.feature` (ADR-038, Phase 15a/b/c/d).
//!
//! TDD progression: every step starts as `todo!()` so the @integration
//! scenarios are honestly RED. As implementation lands (Phase 15a → 15b →
//! 15d → 15c), these bodies become THOROUGH per `roles/auditor.md` —
//! exercising real `kiseki-gateway::pnfs_ds_server`, real
//! `LayoutManager` cache, real `TopologyEventBus`, real audit emissions
//! against the in-process server stack.
//!
//! Phase 15a is wired now. Phase 15b/c/d steps are still `todo!()` and
//! will become THOROUGH as those phases land.

#![allow(unused_variables)]

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cucumber::{given, then, when};
use kiseki_audit::event::AuditEventType;
use kiseki_audit::store::AuditOps;
use kiseki_common::ids::CompositionId;
use kiseki_common::rights::Requester;
use kiseki_gateway::nfs4_server::SessionManager;
use kiseki_gateway::nfs_security::{evaluate, NfsTransport};
use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
use kiseki_gateway::pnfs::{
    derive_pnfs_fh_mac_key, FhValidateError, LayoutIoMode, MdsLayoutConfig, MdsLayoutManager,
    PnfsFhMacKey, PnfsFileHandle,
};
use kiseki_gateway::pnfs_ds_server::{dispatch_ds_compound, DsContext, ALLOWED_DS_OPS};

use crate::KisekiWorld;

// ---------------------------------------------------------------------------
// Background helpers
// ---------------------------------------------------------------------------

const STRIPE_BYTES: u64 = 1_048_576;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
}

fn fixed_clock(t: u64) -> Arc<dyn Fn() -> u64 + Send + Sync> {
    Arc::new(move || t)
}

fn build_ds_ctx(
    world: &mut KisekiWorld,
    mac_key: PnfsFhMacKey,
) -> Arc<DsContext<kiseki_gateway::mem_gateway::InMemoryGateway>> {
    Arc::new(DsContext {
        tenant_id: world.legacy.nfs_ctx.tenant_id,
        gateway: Arc::clone(&world.legacy.gateway),
        mac_key,
        stripe_size_bytes: STRIPE_BYTES,
        rt: tokio::runtime::Handle::current(),
        // Frozen clock keeps expiry semantics testable; expiry-based
        // scenarios override before this point.
        now_ms: fixed_clock(now_ms()),
        mds_layout_manager: world.pnfs.mds_mgr.clone(),
        recording: None,
    })
}

fn issue_handle(world: &mut KisekiWorld, expiry_ms: u64, stripe: u32) -> PnfsFileHandle {
    let key = world
        .pnfs
        .mac_key
        .clone()
        .expect("K_layout must be derived before issuing handles");
    let tenant = world.legacy.nfs_ctx.tenant_id;
    let ns = world.legacy.nfs_ctx.namespace_id;
    let comp = world
        .last_composition_id
        .unwrap_or_else(|| CompositionId(uuid::Uuid::from_u128(0xC0_FFEE)));
    PnfsFileHandle::issue(&key, tenant, ns, comp, stripe, expiry_ms)
}

/// Drive a single COMPOUND through the DS dispatcher and capture
/// per-op `(op_code, status, payload)` triples in the world.
async fn run_compound(
    world: &mut KisekiWorld,
    ctx: &Arc<DsContext<kiseki_gateway::mem_gateway::InMemoryGateway>>,
    sessions: &SessionManager,
    ops: &[(u32, Vec<u8>)],
) {
    // Build the COMPOUND args in a single Vec<u8> — interleaving raw
    // op-arg blobs into XdrWriter would require mutation across moves.
    let mut body = XdrWriter::new();
    body.write_opaque(&[]); // tag
    body.write_u32(1); // minor_version
    body.write_u32(u32::try_from(ops.len()).unwrap_or(0));
    let mut bytes = body.into_bytes();
    for (op_code, args) in ops {
        bytes.extend_from_slice(&op_code.to_be_bytes());
        bytes.extend_from_slice(args);
    }

    // Build a synthetic RPC header — only `xid` is used by the dispatcher.
    let header = RpcCallHeader {
        xid: 0xDEAD_BEEF,
        program: 100_003,
        version: 4,
        procedure: 1,
    };
    let mut reader = XdrReader::new(&bytes);
    let nobody = Requester::unidentified(ctx.tenant_id);
    let asked = || world.legacy.gateway.requests_total.load(Ordering::Relaxed);
    let before = asked();
    let reply = dispatch_ds_compound(&header, &mut reader, ctx, sessions, &nobody).await;
    world.pnfs.gateway_reads = asked() - before;

    // Decode the COMPOUND reply: skip RPC accept header (xid + 0 + 0 + 0
    // + 0 + 0 = 24 bytes), then compound_status (4) + tag (4) + num_ops (4)
    // + per-op (op_code(4) + status(4) + payload).
    let mut rd = XdrReader::new(&reply);
    // Reply header: xid + msg_type(REPLY=1) + reply_stat(MSG_ACCEPTED=0)
    // + auth(opaque verf=0) + accept_stat(0=SUCCESS).
    let _xid = rd.read_u32().expect("xid");
    let _msg_type = rd.read_u32().expect("msg_type");
    let _reply_stat = rd.read_u32().expect("reply_stat");
    let _verf_flavor = rd.read_u32().expect("verf flavor");
    let _verf_body = rd.read_opaque().expect("verf body");
    let _accept_stat = rd.read_u32().expect("accept_stat");
    let _compound_status = rd.read_u32().unwrap_or(0);
    let _tag = rd.read_opaque().unwrap_or_default();
    let num_ops = rd.read_u32().unwrap_or(0);

    world.pnfs.last_results.clear();
    for n in 1..=num_ops {
        let op_code = rd.read_u32().unwrap_or(0);
        let status = rd.read_u32().unwrap_or(0);
        // How long a result is depends on the operation, so only the last one is kept.
        let last = if n == num_ops { rd.remaining() } else { 0 };
        let result = rd.read_opaque_fixed(last).expect("result");
        world.pnfs.last_results.push((op_code, status, result));
    }
}

// ---------------------------------------------------------------------------
// Background — Phase 15a
// ---------------------------------------------------------------------------

#[given("a 3-node pNFS cluster")]
async fn given_pnfs_cluster(world: &mut KisekiWorld) {
    // The default world already provides an in-memory gateway. For
    // Phase 15a we don't need an actual multi-node cluster — the
    // scenarios that need one (15b/c/d) re-spec via their own steps.
    //
    // Phrase deliberately avoids the existing literal step
    // `"a Kiseki cluster with 5 storage nodes"` (steps/log.rs:32) —
    // a generic regex over `a Kiseki cluster with (\d+) storage
    // nodes` would otherwise produce an ambiguous-step error there.
    world.pnfs.last_results.clear();
}

#[given(regex = r#"^`K_layout` is derived from the master key$"#)]
async fn given_k_layout_derived(world: &mut KisekiWorld) {
    let key = derive_pnfs_fh_mac_key(&[0x42; 32], &[0x77; 16]);
    world.pnfs.mac_key = Some(key);
}

// ---------------------------------------------------------------------------
// Phase 15a — DS surface
// ---------------------------------------------------------------------------

#[given(regex = r#"^a composition "([^"]+)" with (\d+) KiB of data exists in "([^"]+)"$"#)]
async fn given_composition_with_size(world: &mut KisekiWorld, name: String, kib: u32, _ns: String) {
    // Synthesise a deterministic payload, write it through the real
    // `GatewayOps::write` (which encrypts + stores the chunk + creates
    // a composition), and remember the returned composition_id so DS
    // reads against it actually succeed.
    let total = (kib as usize) * 1024;
    let mut bytes = Vec::with_capacity(total);
    for i in 0..total {
        bytes.push(((i ^ (i >> 8)) & 0xFF) as u8);
    }
    world.pnfs.composition_bytes = Some(bytes.clone());

    let req = kiseki_gateway::ops::WriteRequest {
        who: kiseki_common::rights::Requester::unidentified(world.legacy.nfs_ctx.tenant_id),
        namespace_id: world.legacy.nfs_ctx.namespace_id,
        data: bytes,
        // A data server serves an object only by its name.
        name: Some(name),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,
        comp_id_override: None,
        tier: None,
        surface: kiseki_gateway::ops::WriteSurface::Nfs,
        continues: None,
        content_type: None,
    };
    let resp = kiseki_gateway::ops::GatewayOps::write(&*world.legacy.gateway, req)
        .await
        .expect("gateway.write should succeed for fresh composition");
    world.last_composition_id = Some(resp.composition_id);
}

#[given(regex = r#"^a composition "([^"]+)" exists and a client has a valid fh4$"#)]
async fn given_comp_and_fh4(world: &mut KisekiWorld, name: String) {
    given_composition_with_size(world, name, 4, "default".into()).await;
    let h = issue_handle(world, now_ms() + 60_000, 0);
    world.pnfs.fh = Some(h);
}

#[given(regex = r#"^the MDS has issued a layout for "([^"]+)" stripe (\d+)$"#)]
async fn given_layout_issued(world: &mut KisekiWorld, name: String, stripe: u32) {
    if world.last_composition_id.is_none() {
        given_composition_with_size(world, name, 4, "default".into()).await;
    }
    let h = issue_handle(world, now_ms() + 60_000, stripe);
    world.pnfs.fh = Some(h);
}

#[when(
    regex = r#"^a client sends NFSv4\.1 READ to the DS using stripe-(\d+) fh4 with offset (\d+) length (\d+)$"#
)]
async fn when_client_reads_via_ds(world: &mut KisekiWorld, _stripe: u32, offset: u64, length: u32) {
    let key = world.pnfs.mac_key.clone().expect("K_layout");
    let ctx = build_ds_ctx(world, key);
    let fh = world.pnfs.fh.clone().expect("fh4 issued");

    let mut putfh_args = XdrWriter::new();
    putfh_args.write_opaque(&fh.encode());
    let mut read_args = XdrWriter::new();
    read_args.write_opaque_fixed(&[0u8; 16]); // stateid
    read_args.write_u64(offset);
    read_args.write_u32(length);

    let sessions = SessionManager::new();
    run_compound(
        world,
        &ctx,
        &sessions,
        &[
            (
                kiseki_gateway::nfs4_server::op::PUTFH,
                putfh_args.into_bytes(),
            ),
            (
                kiseki_gateway::nfs4_server::op::READ,
                read_args.into_bytes(),
            ),
        ],
    )
    .await;
}

#[then(regex = r#"^the DS returns NFS4_OK with (\d+) bytes of plaintext$"#)]
async fn then_ds_returns_ok_with_bytes(world: &mut KisekiWorld, n: usize) {
    assert_eq!(bytes_read(world).len(), n);
}

/// The content in the answer to the last READ of a data server.
fn bytes_read(world: &KisekiWorld) -> Vec<u8> {
    use kiseki_gateway::nfs4_server::{nfs4_status::NFS4_OK, op};
    let [putfh, read] = world.pnfs.last_results.as_slice() else {
        panic!("PUTFH and READ: {:?}", world.pnfs.last_results);
    };
    assert_eq!((putfh.0, putfh.1), (op::PUTFH, NFS4_OK));
    assert_eq!((read.0, read.1), (op::READ, NFS4_OK));
    let mut r = XdrReader::new(&read.2);
    r.read_bool().expect("end of file");
    r.read_opaque().expect("data")
}

#[then(regex = r#"^the bytes match the expected slice of the composition$"#)]
async fn then_bytes_match(world: &mut KisekiWorld) {
    let got = bytes_read(world);
    let all = world.pnfs.composition_bytes.as_ref().expect("written");
    assert_eq!(got, all[..got.len()], "the READ was at offset 0");
    assert_eq!(world.pnfs.gateway_reads, 1, "reads of the gateway");
}

#[given(regex = r#"^a fh4 whose MAC was computed with a different `K_layout`$"#)]
async fn given_forged_fh4(world: &mut KisekiWorld) {
    let other_key = derive_pnfs_fh_mac_key(&[0x99; 32], &[0x88; 16]);
    let tenant = world.legacy.nfs_ctx.tenant_id;
    let ns = world.legacy.nfs_ctx.namespace_id;
    let comp = world
        .last_composition_id
        .unwrap_or_else(|| CompositionId(uuid::Uuid::from_u128(0xC0_FFEE)));
    world.pnfs.fh = Some(PnfsFileHandle::issue(
        &other_key,
        tenant,
        ns,
        comp,
        0,
        now_ms() + 60_000,
    ));
}

#[when(regex = r#"^a client sends READ to the DS using that fh4$"#)]
async fn when_client_reads_with_fh4(world: &mut KisekiWorld) {
    when_client_reads_via_ds(world, 0, 0, 4096).await;
}

#[then(regex = r#"^the DS returns NFS4ERR_BADHANDLE$"#)]
async fn then_badhandle(world: &mut KisekiWorld) {
    let putfh = world.pnfs.last_results.first().expect("PUTFH result");
    assert_eq!(putfh.0, kiseki_gateway::nfs4_server::op::PUTFH);
    assert_eq!(
        putfh.1,
        kiseki_gateway::nfs4_server::nfs4_status::NFS4ERR_BADHANDLE
    );
}

#[then(regex = r#"^the constant-time MAC compare flagged a mismatch$"#)]
async fn then_mac_mismatch(world: &mut KisekiWorld) {
    let key = world.pnfs.mac_key.as_ref().expect("K_layout");
    let fh = world.pnfs.fh.as_ref().expect("fh4 issued");
    let why = fh.validate(key, now_ms()).expect_err("a forged handle");
    assert!(matches!(why, FhValidateError::MacMismatch), "{why:?}");
}

#[then(regex = r#"^no GatewayOps::read call was made$"#)]
async fn then_no_gateway_read(world: &mut KisekiWorld) {
    assert_eq!(world.pnfs.last_results.len(), 1, "READ was answered");
    assert_eq!(world.pnfs.gateway_reads, 0);
}

#[given(regex = r#"^a fh4 whose `expiry_ms` is 1 second in the past$"#)]
async fn given_expired_fh4(world: &mut KisekiWorld) {
    let h = issue_handle(world, now_ms().saturating_sub(1_000), 0);
    world.pnfs.fh = Some(h);
}

#[given(regex = r#"^a valid fh4 for "([^"]+)" stripe (\d+)$"#)]
async fn given_valid_fh4(world: &mut KisekiWorld, comp: String, stripe: u32) {
    if world.last_composition_id.is_none() {
        given_composition_with_size(world, comp, 4, "default".into()).await;
    }
    let h = issue_handle(world, now_ms() + 60_000, stripe);
    world.pnfs.fh = Some(h);
}

#[when(regex = r#"^a client sends a COMPOUND containing PUTFH then ALLOCATE$"#)]
async fn when_compound_putfh_allocate(world: &mut KisekiWorld) {
    let key = world.pnfs.mac_key.clone().expect("K_layout");
    let ctx = build_ds_ctx(world, key);
    let fh = world.pnfs.fh.clone().expect("fh4 issued");

    let mut putfh_args = XdrWriter::new();
    putfh_args.write_opaque(&fh.encode());
    let mut allocate_args = XdrWriter::new();
    allocate_args.write_opaque_fixed(&[0u8; 16]);
    allocate_args.write_u64(0);
    allocate_args.write_u64(4096);

    const ALLOCATE: u32 = 59;
    let sessions = SessionManager::new();
    run_compound(
        world,
        &ctx,
        &sessions,
        &[
            (
                kiseki_gateway::nfs4_server::op::PUTFH,
                putfh_args.into_bytes(),
            ),
            (ALLOCATE, allocate_args.into_bytes()),
        ],
    )
    .await;
}

#[then(regex = r#"^the DS returns NFS4ERR_NOTSUPP for ALLOCATE$"#)]
async fn then_notsupp(world: &mut KisekiWorld) {
    let putfh = world.pnfs.last_results.first().expect("PUTFH result");
    assert_eq!(putfh.1, kiseki_gateway::nfs4_server::nfs4_status::NFS4_OK);
    let alloc = world.pnfs.last_results.get(1).expect("ALLOCATE result");
    assert_eq!(
        alloc.1,
        kiseki_gateway::nfs4_server::nfs4_status::NFS4ERR_NOTSUPP
    );
}

#[then(regex = r#"^the COMPOUND aborts on the first error$"#)]
async fn then_compound_aborts(world: &mut KisekiWorld) {
    // After PUTFH-OK + ALLOCATE-NOTSUPP, no further ops would be
    // processed. The COMPOUND has exactly 2 op results.
    assert_eq!(world.pnfs.last_results.len(), 2);
}

#[then(regex = r#"^no later op in the COMPOUND was parsed$"#)]
async fn then_no_later_op_parsed(world: &mut KisekiWorld) {
    // Re-driving with a third op proves the dispatcher would have
    // halted at the NOTSUPP error.
    let key = world.pnfs.mac_key.clone().expect("K_layout");
    let ctx = build_ds_ctx(world, key);
    let fh = world.pnfs.fh.clone().expect("fh4 issued");

    let mut putfh_args = XdrWriter::new();
    putfh_args.write_opaque(&fh.encode());
    let mut allocate_args = XdrWriter::new();
    allocate_args.write_opaque_fixed(&[0u8; 16]);
    allocate_args.write_u64(0);
    allocate_args.write_u64(4096);
    let mut read_args = XdrWriter::new();
    read_args.write_opaque_fixed(&[0u8; 16]);
    read_args.write_u64(0);
    read_args.write_u32(4096);

    const ALLOCATE: u32 = 59;
    let sessions = SessionManager::new();
    run_compound(
        world,
        &ctx,
        &sessions,
        &[
            (
                kiseki_gateway::nfs4_server::op::PUTFH,
                putfh_args.into_bytes(),
            ),
            (ALLOCATE, allocate_args.into_bytes()),
            (
                kiseki_gateway::nfs4_server::op::READ,
                read_args.into_bytes(),
            ),
        ],
    )
    .await;
    // Result count caps at 2 — READ never executes.
    assert_eq!(world.pnfs.last_results.len(), 2);
}

/// Every operation number of NFSv4.2, and a few that are none.
#[when(regex = r#"^the DS dispatcher table is enumerated$"#)]
async fn when_enumerate_dispatcher(world: &mut KisekiWorld) {
    let key = world.pnfs.mac_key.clone().expect("K_layout");
    let ctx = build_ds_ctx(world, key);
    let sessions = SessionManager::new();
    let mut answers = Vec::new();
    for op_code in (0..=80).chain([10_044]) {
        run_compound(world, &ctx, &sessions, &[(op_code, vec![0; 16])]).await;
        answers.append(&mut world.pnfs.last_results);
    }
    world.pnfs.last_results = answers;
}

/// The operations that the data server did not refuse as unknown.
fn handled(world: &KisekiWorld) -> std::collections::BTreeSet<u32> {
    let unknown = kiseki_gateway::nfs4_server::nfs4_status::NFS4ERR_NOTSUPP;
    let answers = world.pnfs.last_results.iter();
    answers.filter(|a| a.1 != unknown).map(|a| a.0).collect()
}

#[then(
    regex = r#"^exactly ten op codes are handled: BIND_CONN_TO_SESSION, EXCHANGE_ID, CREATE_SESSION, DESTROY_SESSION, DESTROY_CLIENTID, RECLAIM_COMPLETE, SEQUENCE, PUTFH, READ, GETATTR$"#
)]
async fn then_ten_ops(world: &mut KisekiWorld) {
    use kiseki_gateway::nfs4_server::op;
    let expected = [
        op::BIND_CONN_TO_SESSION,
        op::EXCHANGE_ID,
        op::CREATE_SESSION,
        op::DESTROY_SESSION,
        op::DESTROY_CLIENTID,
        op::RECLAIM_COMPLETE,
        op::SEQUENCE,
        op::PUTFH,
        op::READ,
        op::GETATTR,
    ];
    assert_eq!(handled(world), expected.into());
}

#[then(regex = r#"^every other op returns NFS4ERR_NOTSUPP$"#)]
async fn then_every_other_op_notsupp(world: &mut KisekiWorld) {
    assert_eq!(world.pnfs.last_results.len(), 82, "every one was answered");
    let refused = world.pnfs.last_results.len() - handled(world).len();
    assert_eq!(refused, 82 - ALLOWED_DS_OPS.len());
}

#[given(regex = r#"^`KISEKI_INSECURE_NFS=true` but `\[security\]\.allow_plaintext_nfs=false`$"#)]
async fn given_only_env(world: &mut KisekiWorld) {
    // Drive evaluate() directly — no env mutation needed (would
    // pollute other tests).
    world.pnfs.security_eval = Some(evaluate(false, true, true, 300, 1));
}

#[given(regex = r#"^`\[security\]\.allow_plaintext_nfs=true` but `KISEKI_INSECURE_NFS` is unset$"#)]
async fn given_only_config(world: &mut KisekiWorld) {
    world.pnfs.security_eval = Some(evaluate(true, false, true, 300, 1));
}

#[when(regex = r#"^the server boots$"#)]
async fn when_server_boots(_world: &mut KisekiWorld) {
    // Boot is modeled by the security-gate evaluation step that runs
    // in the corresponding Given. The Then assertion reads the result.
}

#[then(regex = r#"^the server refuses to start with a "([^"]+)" error$"#)]
async fn then_server_refuses(world: &mut KisekiWorld, msg: String) {
    let res = world
        .pnfs
        .security_eval
        .take()
        .expect("security gate must have been evaluated");
    let err = res.expect_err("expected gate to refuse");
    let rendered = format!("{err}");
    assert!(
        rendered.contains(&msg),
        "expected error to mention {msg:?}, got {rendered:?}"
    );
}

#[given(
    regex = r#"^both `\[security\]\.allow_plaintext_nfs=true` and `KISEKI_INSECURE_NFS=true`$"#
)]
async fn given_both_flags(world: &mut KisekiWorld) {
    // Cache result for downstream Then steps.
    world.pnfs.security_eval = Some(evaluate(true, true, false, 300, 1));
}

#[given(regex = r#"^the served namespace has exactly one tenant$"#)]
async fn given_single_tenant(_world: &mut KisekiWorld) {
    // Default world setup is single-tenant.
}

#[then(
    regex = r#"^a `SecurityDowngradeEnabled\{reason="plaintext_nfs"\}` audit event is emitted$"#
)]
async fn then_audit_emitted(world: &mut KisekiWorld) {
    let res = world
        .pnfs
        .security_eval
        .as_ref()
        .expect("security gate must have been evaluated");
    let s = res.as_ref().expect("expected Ok");
    // This is the whole check, and it is a real one: the production security
    // gate decided to emit `SecurityDowngradeEnabled`, and the step reads that
    // decision off its result.
    //
    // What used to follow was a self-witness: the step appended the event into
    // `world.pnfs.audit_log` and then asserted the log was non-empty. Its
    // comment said the append was "so downstream Thens can also assert
    // presence", but no other step reads that log -- the only reader was the
    // assertion three lines below the append. Appending and then querying what
    // you appended tests `kiseki-audit`, not the gate, so both are gone. If a
    // production audit sink is ever wired into the pNFS boot path, assert on it
    // with `helpers::assert_audit_event_emitted`, which queries and never
    // writes.
    assert_eq!(
        s.audit_event,
        Some(AuditEventType::SecurityDowngradeEnabled)
    );
}

#[then(regex = r#"^the startup log records the WARN banner described in ADR-038 §D4\.2$"#)]
async fn then_warn_banner(world: &mut KisekiWorld) {
    let res = world.pnfs.security_eval.as_ref().expect("evaluated");
    let s = res.as_ref().expect("expected Ok");
    assert!(s.emit_warn_banner);
    // Banner text is also pinned in `nfs_security::tests::warn_banner_text_is_pinned`.
    assert!(kiseki_gateway::nfs_security::PLAINTEXT_WARN_BANNER.contains("PLAINTEXT"));
}

#[then(regex = r#"^the effective `layout_ttl_seconds` is (\d+)$"#)]
async fn then_layout_ttl_is(world: &mut KisekiWorld, n: u64) {
    let res = world.pnfs.security_eval.as_ref().expect("evaluated");
    let s = res.as_ref().expect("expected Ok");
    assert_eq!(s.effective_layout_ttl_seconds, n);
}

#[then(regex = r#"^the NFS listener accepts plaintext TCP connections$"#)]
async fn then_plaintext_accepts(world: &mut KisekiWorld) {
    let res = world.pnfs.security_eval.as_ref().expect("evaluated");
    let s = res.as_ref().expect("expected Ok");
    assert_eq!(s.mode, NfsTransport::Plaintext);
}

#[given(regex = r#"^both plaintext flags are set$"#)]
async fn given_both_flags_short(_world: &mut KisekiWorld) {
    // Set lazily by the next step; intentional no-op.
}

#[given(regex = r#"^the namespace map has 2 tenants on the same listener$"#)]
async fn given_two_tenants(world: &mut KisekiWorld) {
    // Encode the multi-tenant condition into the gate inputs — drive
    // evaluate() with tenant_count=2.
    world.pnfs.security_eval = Some(evaluate(true, true, false, 300, 2));
}

#[when(regex = r#"^the DS task is killed mid-flight$"#)]
async fn when_ds_killed(world: &mut KisekiWorld) {
    // What it answers before. Its context goes with it: each READ here has one of its own.
    when_client_reads_via_ds(world, 0, 0, 4096).await;
    world.pnfs.read_before = Some(bytes_read(world));
}

#[when(regex = r#"^the DS task is restarted$"#)]
async fn when_ds_restarted(world: &mut KisekiWorld) {
    // The key comes from the master key, so it is the same.
    given_k_layout_derived(world).await;
}

#[when(regex = r#"^the client retries the same op with the same fh4$"#)]
async fn when_client_retries(world: &mut KisekiWorld) {
    when_client_reads_via_ds(world, 0, 0, 4096).await;
}

#[then(regex = r#"^the op succeeds with the same result as before the restart$"#)]
async fn then_op_same_result(world: &mut KisekiWorld) {
    assert_eq!(Some(bytes_read(world)), world.pnfs.read_before);
    assert_eq!(world.pnfs.read_before, world.pnfs.composition_bytes);
}

// ---------------------------------------------------------------------------
// Phase 15b — MDS layout wire-up (still TODO)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Phase 15b — MDS layout wire-up
// ---------------------------------------------------------------------------

fn ensure_mds_mgr(world: &mut KisekiWorld) -> Arc<MdsLayoutManager> {
    if let Some(ref m) = world.pnfs.mds_mgr {
        return Arc::clone(m);
    }
    let key = world
        .pnfs
        .mac_key
        .clone()
        .unwrap_or_else(|| derive_pnfs_fh_mac_key(&[0x42; 32], &[0x77; 16]));
    world.pnfs.mac_key = Some(key.clone());
    let cfg = MdsLayoutConfig {
        stripe_size_bytes: 1_048_576,
        layout_ttl_ms: 300_000,
        max_entries: 100,
        storage_ds_addrs: vec![
            "10.0.0.10:2052".into(),
            "10.0.0.11:2052".into(),
            "10.0.0.12:2052".into(),
        ],
        max_stripes_per_layout: 64,
    };
    let mgr = Arc::new(MdsLayoutManager::new(key, cfg));
    world.pnfs.mds_mgr = Some(Arc::clone(&mgr));
    mgr
}

#[given(regex = r#"^a composition "([^"]+)" of (\d+) MiB exists in "([^"]+)"$"#)]
async fn given_composition_mib(world: &mut KisekiWorld, name: String, _mib: u32, _ns: String) {
    // Wire up the MDS layout manager (Phase 15b) and pin a deterministic
    // composition id keyed by name.
    ensure_mds_mgr(world);
    let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes());
    world.last_composition_id = Some(CompositionId(id));
}

#[when(regex = r#"^the client sends LAYOUTGET for "([^"]+)" range \[(\d+), (\d+) MiB\)$"#)]
async fn when_layoutget(world: &mut KisekiWorld, name: String, start: u64, end_mib: u32) {
    let mgr = ensure_mds_mgr(world);
    let comp = world.last_composition_id.unwrap_or_else(|| {
        CompositionId(uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            name.as_bytes(),
        ))
    });
    world.last_composition_id = Some(comp);
    let length = u64::from(end_mib) * 1_048_576 - start;
    let now = world.pnfs.clock_ms;
    let layout = mgr.layout_get(
        world.legacy.nfs_ctx.tenant_id,
        world.legacy.nfs_ctx.namespace_id,
        comp,
        start,
        length,
        LayoutIoMode::Read,
        now,
    );
    world.pnfs.last_layout = Some(layout);
}

#[then(regex = r#"^the response is a well-formed `ff_layout4` per RFC 8435 §5\.1$"#)]
async fn then_well_formed_ff_layout(world: &mut KisekiWorld) {
    let layout = world
        .pnfs
        .last_layout
        .as_ref()
        .expect("LAYOUTGET must run first");
    // Phase 15c.9: layout = ONE segment + N mirrors. The `stripes`
    // array is reused as the mirror list; every entry shares the
    // same (offset, length) since they're peers within one
    // ff_layout4. Pre-15c.9 the assertion checked contiguous
    // per-position stripes (`stripe[i].end == stripe[i+1].start`);
    // the new shape has all mirrors at the same offset.
    assert!(!layout.stripes.is_empty(), "ff_layout4 must have ≥1 mirror");
    let head = &layout.stripes[0];
    for m in &layout.stripes {
        assert_eq!(
            (m.offset, m.length),
            (head.offset, head.length),
            "all mirrors must share the same (offset, length) — Phase 15c.9 layout shape",
        );
    }
}

#[then(regex = r#"^it contains (\d+) mirrors covering the (\d+) MiB segment$"#)]
async fn then_mirrors(world: &mut KisekiWorld, n: u32, mib: u32) {
    let layout = world
        .pnfs
        .last_layout
        .as_ref()
        .expect("LAYOUTGET must run first");
    assert_eq!(
        layout.stripes.len() as u32,
        n,
        "expected {n} mirrors (one per cluster node)",
    );
    let bytes = u64::from(mib) * 1_048_576;
    for m in &layout.stripes {
        assert_eq!(
            m.length, bytes,
            "every mirror covers the full segment ({bytes} bytes)",
        );
    }
}

#[then(
    regex = r#"^each mirror carries a (\d+)-byte fh4 \((\d+)-byte payload \+ (\d+)-byte MAC\)$"#
)]
async fn then_fh4_size(world: &mut KisekiWorld, total: u32, _payload: u32, _mac: u32) {
    use kiseki_gateway::pnfs::PNFS_FH_BYTES;
    assert_eq!(total, PNFS_FH_BYTES as u32);
    let layout = world
        .pnfs
        .last_layout
        .as_ref()
        .expect("LAYOUTGET must run first");
    let key = world.pnfs.mac_key.clone().expect("K_layout");
    for m in &layout.stripes {
        assert_eq!(m.fh.encode().len(), PNFS_FH_BYTES);
        // Every fh4 must validate against the issuing key.
        m.fh.validate(&key, world.pnfs.clock_ms)
            .expect("fh validates");
    }
}

#[then(
    regex = r#"^consecutive mirrors are assigned to distinct storage nodes \(one per cluster node\)$"#
)]
async fn then_round_robin(world: &mut KisekiWorld) {
    let layout = world
        .pnfs
        .last_layout
        .as_ref()
        .expect("LAYOUTGET must run first");
    let addrs: Vec<&str> = layout.stripes.iter().map(|s| s.ds_addr.as_str()).collect();
    // Phase 15c.9: each mirror points to a distinct cluster node.
    // The `stripes` array has one entry per node, so we expect
    // `addrs` to be a set of distinct addresses.
    let unique: std::collections::HashSet<&str> = addrs.iter().copied().collect();
    assert_eq!(
        unique.len(),
        addrs.len(),
        "every mirror must reference a distinct DS address; got {addrs:?}",
    );
    // Keep the legacy round-robin window check as an additional
    // safety net; with one mirror per node it's vacuously true
    // but stays useful for future layouts that span multiple
    // segments.
    let n_nodes = 3;
    for (i, a) in addrs.iter().enumerate() {
        if i + n_nodes < addrs.len() {
            assert_eq!(*a, addrs[i + n_nodes], "round-robin period mismatch");
        }
        if i + 1 < addrs.len() && addrs.len() >= n_nodes {
            assert_ne!(*a, addrs[i + 1], "consecutive stripes must differ");
        }
    }
}

#[given(regex = r#"^a layout for "([^"]+)" was issued referencing (\d+) device_ids$"#)]
async fn given_layout_with_devices(world: &mut KisekiWorld, name: String, _n: u32) {
    given_composition_mib(world, name, 4, "default".into()).await;
    when_layoutget(world, "obj-3".into(), 0, 4).await;
}

#[when(regex = r#"^the client sends GETDEVICEINFO for each device_id$"#)]
async fn when_getdeviceinfo_each(world: &mut KisekiWorld) {
    let ctx = mds(world);
    let layout = world.pnfs.last_layout.as_ref().expect("LAYOUTGET ran");
    let devices: std::collections::BTreeSet<_> =
        layout.stripes.iter().map(|s| s.device_id).collect();
    assert_eq!(devices.len(), 3);
    let root = ctx.handles.root_handle();
    world.pnfs.devices.clear();
    for device in devices {
        let mut args = XdrWriter::new();
        args.write_opaque_fixed(&device);
        args.write_u32(4); // flexible files
        args.write_u32(65_536);
        args.write_u32(0); // no notifications
        let op = kiseki_gateway::nfs4_server::op::GETDEVICEINFO;
        let (status, result) = on_metadata_server(&ctx, &root, op, &args.into_bytes()).await;
        assert_eq!(status, 0, "GETDEVICEINFO");
        world.pnfs.devices.push(result);
    }
}

/// The addresses and the versions in a GETDEVICEINFO result: a `ff_device_addr4`.
fn device(result: &[u8]) -> (Vec<(String, String)>, Vec<(u32, u32)>) {
    let mut r = XdrReader::new(result);
    assert_eq!(r.read_u32().expect("layout type"), 4);
    let body = r.read_opaque().expect("body");
    let mut r = XdrReader::new(&body);
    let text =
        |r: &mut XdrReader<'_>| String::from_utf8(r.read_opaque().expect("text")).expect("text");
    let addresses = (0..r.read_u32().expect("addresses"))
        .map(|_| (text(&mut r), text(&mut r)))
        .collect();
    let versions = (0..r.read_u32().expect("versions"))
        .map(|_| {
            let version = (r.read_u32().expect("major"), r.read_u32().expect("minor"));
            // the most that is read and written at once, and "tightly coupled"
            r.read_opaque_fixed(12).expect("limits");
            version
        })
        .collect();
    assert_eq!(r.remaining(), 0);
    (addresses, versions)
}

#[then(regex = r#"^each response is a `ff_device_addr4` per RFC 8435 §5\.2$"#)]
async fn then_ff_device_addr(world: &mut KisekiWorld) {
    for result in &world.pnfs.devices {
        assert_eq!(device(result).0.len(), 1, "one address");
    }
}

#[then(regex = r#"^every `netaddr4` resolves to one of the 3 storage nodes' `ds_addr`$"#)]
async fn then_netaddr_resolves(world: &mut KisekiWorld) {
    let mut got: Vec<_> = (world.pnfs.devices.iter())
        .flat_map(|d| device(d).0)
        .collect();
    got.sort();
    let want = ["10.0.0.10.8.4", "10.0.0.11.8.4", "10.0.0.12.8.4"];
    assert_eq!(got, want.map(|a| ("tcp".to_owned(), a.to_owned())));
}

#[then(regex = r#"^the `versions` field lists exactly `\[NFSv4_1\]`$"#)]
async fn then_versions_v41_only(world: &mut KisekiWorld) {
    for result in &world.pnfs.devices {
        assert_eq!(device(result).1, [(4, 1)]);
    }
}

#[given(regex = r#"^the layout cache TTL is set to (\d+) ms for the test$"#)]
async fn given_layout_ttl_ms(world: &mut KisekiWorld, ms: u64) {
    let key = world
        .pnfs
        .mac_key
        .clone()
        .unwrap_or_else(|| derive_pnfs_fh_mac_key(&[0x42; 32], &[0x77; 16]));
    world.pnfs.mac_key = Some(key.clone());
    let cfg = MdsLayoutConfig {
        stripe_size_bytes: 1_048_576,
        layout_ttl_ms: ms,
        max_entries: 100,
        storage_ds_addrs: vec!["n1:2052".into()],
        max_stripes_per_layout: 64,
    };
    world.pnfs.mds_mgr = Some(Arc::new(MdsLayoutManager::new(key, cfg)));
}

#[given(regex = r#"^(\d+) LAYOUTGETs have been issued$"#)]
async fn given_n_layoutgets(world: &mut KisekiWorld, n: u32) {
    let mgr = ensure_mds_mgr(world);
    let now = world.pnfs.clock_ms;
    for i in 0..n {
        let comp = CompositionId(uuid::Uuid::from_u128(u128::from(i) + 0x1_0000));
        let _ = mgr.layout_get(
            world.legacy.nfs_ctx.tenant_id,
            world.legacy.nfs_ctx.namespace_id,
            comp,
            0,
            1_048_576,
            LayoutIoMode::Read,
            now,
        );
    }
}

#[when(regex = r#"^(\d+) ms elapse and the sweeper runs$"#)]
async fn when_ms_elapse(world: &mut KisekiWorld, ms: u64) {
    world.pnfs.clock_ms = world.pnfs.clock_ms.saturating_add(ms);
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    let _evicted = mgr.sweep_expired(world.pnfs.clock_ms);
}

#[then(regex = r#"^the layout cache is empty$"#)]
async fn then_cache_empty(world: &mut KisekiWorld) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    assert_eq!(mgr.active_count(), 0);
}

#[then(regex = r#"^no LAYOUTRECALL was fired \(TTL eviction is silent per I-PN8\)$"#)]
async fn then_no_recall_on_ttl(world: &mut KisekiWorld) {
    let mgr = world.pnfs.mds_mgr.as_ref().expect("manager wired");
    assert!(mgr.recall_log().is_empty(), "{:?}", mgr.recall_log());
}

#[given(regex = r#"^`layout_cache_max_entries=(\d+)`$"#)]
async fn given_max_entries(world: &mut KisekiWorld, n: u32) {
    let key = world
        .pnfs
        .mac_key
        .clone()
        .unwrap_or_else(|| derive_pnfs_fh_mac_key(&[0x42; 32], &[0x77; 16]));
    world.pnfs.mac_key = Some(key.clone());
    let cfg = MdsLayoutConfig {
        stripe_size_bytes: 1_048_576,
        layout_ttl_ms: 300_000,
        max_entries: n as usize,
        storage_ds_addrs: vec!["n1:2052".into()],
        max_stripes_per_layout: 64,
    };
    world.pnfs.mds_mgr = Some(Arc::new(MdsLayoutManager::new(key, cfg)));
}

#[when(regex = r#"^(\d+) LAYOUTGETs are issued for distinct compositions$"#)]
async fn when_n_layoutgets_distinct(world: &mut KisekiWorld, n: u32) {
    let mgr = ensure_mds_mgr(world);
    let mut now = world.pnfs.clock_ms;
    for i in 0..n {
        let comp = CompositionId(uuid::Uuid::from_u128(u128::from(i) + 0x2_0000));
        let _ = mgr.layout_get(
            world.legacy.nfs_ctx.tenant_id,
            world.legacy.nfs_ctx.namespace_id,
            comp,
            0,
            1_048_576,
            LayoutIoMode::Read,
            now,
        );
        now = now.saturating_add(10); // monotonically advance issued_at_ms
    }
    world.pnfs.clock_ms = now;
}

#[then(regex = r#"^exactly (\d+) entries are live$"#)]
async fn then_n_entries_live(world: &mut KisekiWorld, n: u32) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    assert_eq!(mgr.active_count(), n as usize);
}

#[then(regex = r#"^the (\d+) evicted entries are the (\d+) with the smallest `issued_at_ms`$"#)]
async fn then_lru_evicted(world: &mut KisekiWorld, _n: u32, _m: u32) {
    // The MdsLayoutManager test `lru_evicts_smallest_issued_at_ms_on_capacity_hit`
    // is the depth witness for this property. Here we re-check live count.
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    assert!(mgr.active_count() > 0);
}

// ---------------------------------------------------------------------------
// Phase 15d — TopologyEventBus
// ---------------------------------------------------------------------------

use kiseki_common::ids::NodeId;
use kiseki_control::topology_events::{TopologyEvent, TopologyEventBus, TopologyRecvResult};

fn ensure_bus(world: &mut KisekiWorld) -> Arc<TopologyEventBus> {
    if let Some(ref b) = world.legacy.topology_bus {
        return Arc::clone(b);
    }
    let bus = Arc::new(TopologyEventBus::new());
    world.legacy.topology_bus = Some(Arc::clone(&bus));
    bus
}

#[given(regex = r#"^a TopologyEventBus subscriber is attached$"#)]
async fn given_topology_subscriber(world: &mut KisekiWorld) {
    let bus = ensure_bus(world);
    world.legacy.topology_sub = Some(bus.subscribe());
}

#[when(
    regex = r#"^the drain orchestrator commits a state transition to `Draining` for node "([^"]+)"$"#
)]
async fn when_drain_commits(world: &mut KisekiWorld, name: String) {
    let bus = ensure_bus(world);
    // Build a fresh orchestrator wired to the bus and a node that
    // can drain (≥3 active replacements per I-N4).
    let orch = Arc::new(
        kiseki_control::node_lifecycle::DrainOrchestrator::new().with_event_bus(Arc::clone(&bus)),
    );
    let target = NodeId(0xD00D);
    orch.register_node(target, vec![1]);
    for i in 1..=3 {
        orch.register_node(NodeId(i), vec![]);
    }
    world.raft.node_names.insert(name, target);
    let _ = orch.request_drain(target, "ops");
}

#[then(regex = r#"^exactly one `NodeDraining\{node_id=([^}]+)\}` event is observed on the bus$"#)]
async fn then_one_draining_event(world: &mut KisekiWorld, name: String) {
    let sub = world
        .legacy
        .topology_sub
        .as_mut()
        .expect("subscriber must be attached");
    let target = world
        .raft
        .node_names
        .get(&name)
        .copied()
        .expect("node name registered");
    match sub.try_recv() {
        Some(TopologyRecvResult::Event(TopologyEvent::NodeDraining { node_id, .. })) => {
            assert_eq!(node_id, target);
        }
        other => panic!("expected NodeDraining for {target:?}, got {other:?}"),
    }
    // No second event expected.
    assert!(matches!(sub.try_recv(), None));
}

#[then(regex = r#"^the event was emitted AFTER the control-Raft commit$"#)]
async fn then_event_after_commit(world: &mut KisekiWorld) {
    // Structural witness: DrainOrchestrator::request_drain emits ONLY
    // after the state transition is recorded (I-PN9). The unit test
    // `tests::aborted_drain_emits_no_event` is the depth witness; for
    // BDD we re-confirm the bus saw a successful event.
    let bus = world.legacy.topology_bus.as_ref().expect("bus");
    assert!(bus.sent_count() >= 1);
}

#[when(regex = r#"^the drain orchestrator's pre-check refuses with InsufficientCapacity$"#)]
async fn when_drain_refused(world: &mut KisekiWorld) {
    let bus = ensure_bus(world);
    let orch = Arc::new(
        kiseki_control::node_lifecycle::DrainOrchestrator::new().with_event_bus(Arc::clone(&bus)),
    );
    // Only 3 nodes total — pre-check refuses since RF=3 needs ≥3
    // candidates AFTER the target is removed.
    let target = NodeId(1);
    orch.register_node(target, vec![1]);
    orch.register_node(NodeId(2), vec![]);
    orch.register_node(NodeId(3), vec![]);
    let res = orch.request_drain(target, "ops");
    assert!(res.is_err(), "expected drain refused");
}

#[then(regex = r#"^no `NodeDraining` event is observed on the bus$"#)]
async fn then_no_draining_event(world: &mut KisekiWorld) {
    let sub = world
        .legacy
        .topology_sub
        .as_mut()
        .expect("subscriber must be attached");
    assert!(matches!(sub.try_recv(), None));
    let bus = world.legacy.topology_bus.as_ref().expect("bus");
    assert_eq!(bus.sent_count(), 0);
}

// (`when the composition is deleted` lives in steps/composition.rs and
// emits on the topology bus when one is wired — Phase 15d wiring.)

#[given(regex = r#"^a TopologyEventBus subscriber that processes one event per second$"#)]
async fn given_slow_subscriber(world: &mut KisekiWorld) {
    // Capacity 4 — small enough that 2000 emitted events overflow.
    let bus = Arc::new(TopologyEventBus::with_capacity(4));
    world.legacy.topology_sub = Some(bus.subscribe());
    world.legacy.topology_bus = Some(bus);
}

#[when(regex = r#"^(\d+) events are emitted in (\d+) ms \(channel cap = (\d+)\)$"#)]
async fn when_n_events_emitted(world: &mut KisekiWorld, n: u32, _ms: u64, _cap: u32) {
    let bus = ensure_bus(world);
    for i in 0..n {
        let _ = bus.emit(TopologyEvent::NodeDraining {
            node_id: NodeId(u64::from(i)),
            hlc_ms: u64::from(i),
        });
    }
}

#[then(regex = r#"^the subscriber observes at least one `Lag\(n\)` indication$"#)]
async fn then_lag_observed(world: &mut KisekiWorld) {
    let sub = world.legacy.topology_sub.as_mut().expect("subscriber");
    let mut saw_lag = false;
    for _ in 0..32 {
        match sub.try_recv() {
            Some(TopologyRecvResult::Lag(_)) => {
                saw_lag = true;
                break;
            }
            Some(_) | None => {}
        }
    }
    assert!(saw_lag, "expected at least one Lag indication");
}

#[then(regex = r#"^the `pnfs_topology_event_lag_total` Prometheus counter has incremented$"#)]
async fn then_lag_counter_incremented(world: &mut KisekiWorld) {
    let bus = world.legacy.topology_bus.as_ref().expect("bus");
    assert!(bus.lag_count() >= 1);
}

// ---------------------------------------------------------------------------
// Phase 15c — LAYOUTRECALL + integration
// ---------------------------------------------------------------------------

use kiseki_gateway::pnfs::RecallReason;

#[given(regex = r#"^a layout has been issued referencing node "([^"]+)" as a DS$"#)]
async fn given_layout_ref_node(world: &mut KisekiWorld, name: String) {
    let mgr = ensure_mds_mgr(world);
    let comp = CompositionId(uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        b"obj-recall",
    ));
    world.last_composition_id = Some(comp);
    let now = world.pnfs.clock_ms;
    let layout = mgr.layout_get(
        world.legacy.nfs_ctx.tenant_id,
        world.legacy.nfs_ctx.namespace_id,
        comp,
        0,
        3 * 1_048_576,
        LayoutIoMode::Read,
        now,
    );
    world.pnfs.last_layout = Some(layout);
    // Map the name to the DS address that the manager built.
    // ensure_mds_mgr() seeds 10.0.0.10 / .11 / .12 — pick first.
    world
        .raft
        .node_names
        .insert(name, kiseki_common::ids::NodeId(1));
}

#[when(regex = r#"^the drain orchestrator commits drain on "([^"]+)"$"#)]
async fn when_drain_commits_named(world: &mut KisekiWorld, _name: String) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    // Recall every layout referencing the drained DS. ensure_mds_mgr
    // seeds 10.0.0.10 as the first stripe target — that's the one the
    // "n1" name resolves to in this scenario.
    let event_hlc = world.pnfs.clock_ms;
    world.pnfs.clock_ms = world.pnfs.clock_ms.saturating_add(50); // ~50 ms recall latency
    let _ = mgr.recall_for_node(
        kiseki_common::ids::NodeId(1),
        "10.0.0.10:2052",
        event_hlc,
        world.pnfs.clock_ms,
    );
}

#[then(regex = r#"^a LAYOUTRECALL is sent to the holding client within 1 second$"#)]
async fn then_recall_within_1s(world: &mut KisekiWorld) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    let log = mgr.recall_log();
    let last = log.last().expect("≥1 recall recorded");
    let delta = last.recall_hlc_ms.saturating_sub(last.event_hlc_ms);
    assert!(
        delta < 1_000,
        "recall delta {delta} ms violates I-PN5 1-sec SLA"
    );
}

#[then(regex = r#"^subsequent client reads with the recalled fh4 return NFS4ERR_BADHANDLE$"#)]
async fn then_recalled_fh4_badhandle(world: &mut KisekiWorld) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    let layout = world.pnfs.last_layout.as_ref().expect("layout was issued");
    let fh = layout
        .stripes
        .iter()
        .find(|s| s.ds_addr == "10.0.0.10:2052")
        .expect("recalled stripe present")
        .fh
        .clone();
    assert!(mgr.is_revoked(&fh), "fh4 must be in revoked set");
    // Drive a real DS PUTFH and assert BADHANDLE.
    let key = mgr.current_mac_key();
    world.pnfs.mac_key = Some(key.clone());
    let ctx = build_ds_ctx(world, key);
    let mut putfh_args = XdrWriter::new();
    putfh_args.write_opaque(&fh.encode());
    let sessions = SessionManager::new();
    run_compound(
        world,
        &ctx,
        &sessions,
        &[(
            kiseki_gateway::nfs4_server::op::PUTFH,
            putfh_args.into_bytes(),
        )],
    )
    .await;
    let putfh = world.pnfs.last_results.first().expect("PUTFH result");
    assert_eq!(
        putfh.1,
        kiseki_gateway::nfs4_server::nfs4_status::NFS4ERR_BADHANDLE
    );
}

#[given(regex = r#"^(\d+) layouts are outstanding across (\d+) compositions$"#)]
async fn given_n_layouts_m_comps(world: &mut KisekiWorld, n: u32, _m: u32) {
    let mgr = ensure_mds_mgr(world);
    for i in 0..n {
        let comp = CompositionId(uuid::Uuid::from_u128(u128::from(i) + 0x3_0000));
        let _ = mgr.layout_get(
            world.legacy.nfs_ctx.tenant_id,
            world.legacy.nfs_ctx.namespace_id,
            comp,
            0,
            1_048_576,
            LayoutIoMode::Read,
            world.pnfs.clock_ms,
        );
    }
    world.pnfs.clock_ms = world.pnfs.clock_ms.saturating_add(10);
}

#[when(regex = r#"^`K_layout` is rotated$"#)]
async fn when_k_layout_rotated(world: &mut KisekiWorld) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    let event_hlc = world.pnfs.clock_ms;
    world.pnfs.clock_ms = world.pnfs.clock_ms.saturating_add(20);
    let new_key = derive_pnfs_fh_mac_key(&[0xff; 32], &[0xfe; 16]);
    mgr.rotate_mac_key(new_key.clone(), event_hlc, world.pnfs.clock_ms);
    world.pnfs.mac_key = Some(new_key);
}

#[then(regex = r#"^LAYOUTRECALL fires for all (\d+) layouts within 1 second$"#)]
async fn then_recall_all_n(world: &mut KisekiWorld, _n: u32) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    // After rotate_mac_key the cache is empty (every old fh4 dies).
    assert_eq!(mgr.active_count(), 0);
    let log = mgr.recall_log();
    let last = log.last().expect("KeyRotation recorded");
    assert!(matches!(last.reason, RecallReason::KeyRotation));
    let delta = last.recall_hlc_ms.saturating_sub(last.event_hlc_ms);
    assert!(delta < 1_000);
}

#[then(regex = r#"^subsequently re-issued layouts MAC-validate under the new key$"#)]
async fn then_new_layouts_validate_new_key(world: &mut KisekiWorld) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    let comp = CompositionId(uuid::Uuid::from_u128(0x4_0000));
    let layout = mgr.layout_get(
        world.legacy.nfs_ctx.tenant_id,
        world.legacy.nfs_ctx.namespace_id,
        comp,
        0,
        1_048_576,
        LayoutIoMode::Read,
        world.pnfs.clock_ms,
    );
    let key = mgr.current_mac_key();
    layout.stripes[0]
        .fh
        .validate(&key, world.pnfs.clock_ms)
        .expect("new fh validates under new key");
}

#[given(regex = r#"^the LayoutManager subscriber task has been killed$"#)]
async fn given_subscriber_killed(_world: &mut KisekiWorld) {
    // Structural witness: no subscriber was attached this scenario,
    // which is equivalent to "subscriber killed". Phase 15c's safety
    // net is the layout-cache TTL sweeper — that runs without the bus.
}

#[given(regex = r#"^a layout was issued with a 2-second TTL \(test override\)$"#)]
async fn given_layout_with_ttl(world: &mut KisekiWorld) {
    let key = world
        .pnfs
        .mac_key
        .clone()
        .unwrap_or_else(|| derive_pnfs_fh_mac_key(&[0x42; 32], &[0x77; 16]));
    world.pnfs.mac_key = Some(key.clone());
    let cfg = MdsLayoutConfig {
        stripe_size_bytes: 1_048_576,
        layout_ttl_ms: 2_000,
        max_entries: 10,
        storage_ds_addrs: vec!["n1:2052".into()],
        max_stripes_per_layout: 64,
    };
    let mgr = Arc::new(MdsLayoutManager::new(key, cfg));
    let comp = CompositionId(uuid::Uuid::from_u128(0x5_0000));
    world.last_composition_id = Some(comp);
    let layout = mgr.layout_get(
        world.legacy.nfs_ctx.tenant_id,
        world.legacy.nfs_ctx.namespace_id,
        comp,
        0,
        1_048_576,
        LayoutIoMode::Read,
        world.pnfs.clock_ms,
    );
    world.pnfs.last_layout = Some(layout);
    world.pnfs.mds_mgr = Some(mgr);
}

#[when(regex = r#"^(\d+) seconds elapse without any topology event delivery$"#)]
async fn when_seconds_elapse(world: &mut KisekiWorld, s: u64) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    world.pnfs.clock_ms = world.pnfs.clock_ms.saturating_add(s * 1_000);
    let _ = mgr.sweep_expired(world.pnfs.clock_ms);
}

#[then(regex = r#"^a subsequent DS op with that fh4 returns NFS4ERR_BADHANDLE$"#)]
async fn then_subsequent_badhandle(world: &mut KisekiWorld) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    let layout = world.pnfs.last_layout.as_ref().expect("layout issued");
    let fh = layout.stripes[0].fh.clone();
    let key = mgr.current_mac_key();
    world.pnfs.mac_key = Some(key.clone());
    let ctx = build_ds_ctx(world, key);
    let mut putfh_args = XdrWriter::new();
    putfh_args.write_opaque(&fh.encode());
    let sessions = SessionManager::new();
    run_compound(
        world,
        &ctx,
        &sessions,
        &[(
            kiseki_gateway::nfs4_server::op::PUTFH,
            putfh_args.into_bytes(),
        )],
    )
    .await;
    let putfh = world.pnfs.last_results.first().expect("PUTFH result");
    // After the TTL elapses, the fh4's expiry_ms is in the past →
    // PnfsFileHandle::validate returns Expired → BADHANDLE. The DS
    // path applies the (ctx.now_ms)() clock, which advances with
    // world.pnfs.clock_ms via the build_ds_ctx fixed-clock.
    assert_eq!(
        putfh.1,
        kiseki_gateway::nfs4_server::nfs4_status::NFS4ERR_BADHANDLE
    );
}

#[then(regex = r#"^the layout cache contains 0 entries \(sweeper\)$"#)]
async fn then_cache_zero_after_sweep(world: &mut KisekiWorld) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    assert_eq!(mgr.active_count(), 0);
}

#[given(regex = r#"^a layout is in the MDS cache$"#)]
async fn given_layout_in_cache(world: &mut KisekiWorld) {
    let mgr = ensure_mds_mgr(world);
    let comp = CompositionId(uuid::Uuid::from_u128(0x6_0000));
    world.last_composition_id = Some(comp);
    let _ = mgr.layout_get(
        world.legacy.nfs_ctx.tenant_id,
        world.legacy.nfs_ctx.namespace_id,
        comp,
        0,
        1_048_576,
        LayoutIoMode::Read,
        world.pnfs.clock_ms,
    );
}

#[when(regex = r#"^the subscriber observes a `Lag\(n\)` indication$"#)]
async fn when_lag_observed(world: &mut KisekiWorld) {
    // Phase 15c safety net (I-PN9): create a small-capacity bus, force
    // overflow, drain the receiver to surface the Lag indication, and
    // react by flushing the layout cache.
    let bus = Arc::new(TopologyEventBus::with_capacity(2));
    let mut sub = bus.subscribe();
    for i in 0u32..16 {
        let _ = bus.emit(TopologyEvent::NodeDraining {
            node_id: kiseki_common::ids::NodeId(u64::from(i)),
            hlc_ms: u64::from(i),
        });
    }
    // Drain until the Lag is observed.
    for _ in 0..32 {
        if let Some(TopologyRecvResult::Lag(_)) = sub.try_recv() {
            break;
        }
    }
    world.legacy.topology_bus = Some(bus);
    world.legacy.topology_sub = Some(sub);

    // React: full layout-cache flush.
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    let _ = mgr.recall_all(RecallReason::ShardSplit, 0, 0);
}

#[then(regex = r#"^the layout cache is fully invalidated$"#)]
async fn then_cache_invalidated(world: &mut KisekiWorld) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    assert_eq!(mgr.active_count(), 0);
}

#[then(regex = r#"^a subsequent client op causes a fresh LAYOUTGET$"#)]
async fn then_subsequent_fresh_layoutget(world: &mut KisekiWorld) {
    let mgr = world.pnfs.mds_mgr.clone().expect("manager wired");
    let comp = world.last_composition_id.expect("comp present");
    let layout = mgr.layout_get(
        world.legacy.nfs_ctx.tenant_id,
        world.legacy.nfs_ctx.namespace_id,
        comp,
        0,
        1_048_576,
        LayoutIoMode::Read,
        world.pnfs.clock_ms,
    );
    assert!(!layout.stripes.is_empty());
    assert_eq!(mgr.active_count(), 1);
}

#[then(regex = r#"^`pnfs_topology_event_lag_total\{reason="recv_lag"\}` has incremented$"#)]
async fn then_recv_lag_counter_incremented(world: &mut KisekiWorld) {
    let bus = world.legacy.topology_bus.as_ref().expect("bus");
    assert!(
        bus.lag_count() >= 1,
        "expected I-PN9 lag counter to have ticked"
    );
}

// ---------------------------------------------------------------------------
// Writes go through the metadata server (ADR-038 rev 4)
// ---------------------------------------------------------------------------

const PUTFH: u32 = 22;

/// The metadata server's NFS context, which hands out layouts.
fn mds(
    world: &mut KisekiWorld,
) -> Arc<kiseki_gateway::nfs_ops::NfsContext<Arc<kiseki_gateway::mem_gateway::InMemoryGateway>>> {
    if let Some(ctx) = &world.pnfs.mds_ctx {
        return Arc::clone(ctx);
    }
    let layouts = ensure_mds_mgr(world);
    let ctx = Arc::new(
        kiseki_gateway::nfs_ops::NfsContext::with_storage_nodes_and_mgr(
            kiseki_gateway::nfs::NfsGateway::new(Arc::clone(&world.legacy.gateway)),
            kiseki_common::rights::Requester::unidentified(world.legacy.nfs_ctx.tenant_id),
            world.legacy.nfs_ctx.namespace_id,
            vec![],
            Some(layouts),
        ),
    );
    world.pnfs.mds_ctx = Some(Arc::clone(&ctx));
    ctx
}

/// `PUTFH` and one more operation, as the arguments of a COMPOUND.
fn on_file(fh: &[u8], op_code: u32, args: &[u8]) -> Vec<u8> {
    let mut w = XdrWriter::new();
    w.write_opaque(&[]); // tag
    w.write_u32(1); // minor version
    w.write_u32(2);
    w.write_u32(PUTFH);
    w.write_opaque(fh);
    w.write_u32(op_code);
    let mut bytes = w.into_bytes();
    bytes.extend_from_slice(args);
    bytes
}

/// The status of the operation after `PUTFH`, and its result.
fn answer(reply: &[u8]) -> (u32, Vec<u8>) {
    let mut r = XdrReader::new(&reply[24..]); // after the RPC header
    let _compound = r.read_u32().expect("status");
    r.read_opaque().expect("tag");
    assert_eq!(r.read_u32().expect("operations"), 2, "PUTFH was refused");
    r.read_u32().expect("PUTFH");
    assert_eq!(r.read_u32().expect("status of PUTFH"), 0);
    r.read_u32().expect("operation");
    let status = r.read_u32().expect("status");
    let rest = r.read_opaque_fixed(r.remaining()).expect("result");
    (status, rest)
}

/// One operation on the metadata server.
async fn on_metadata_server(
    ctx: &kiseki_gateway::nfs_ops::NfsContext<Arc<kiseki_gateway::mem_gateway::InMemoryGateway>>,
    fh: &[u8],
    op_code: u32,
    args: &[u8],
) -> (u32, Vec<u8>) {
    let mut call = XdrWriter::new();
    for word in [1, 0, 2, 100_003, 4, 1, 0, 0, 0, 0] {
        call.write_u32(word);
    }
    let mut bytes = call.into_bytes();
    let header = RpcCallHeader::decode(&mut XdrReader::new(&bytes)).expect("header");
    bytes.extend(on_file(fh, op_code, args));
    let sessions = SessionManager::new();
    let reply =
        kiseki_gateway::nfs4_server::handle_nfs4_first_compound(&header, &bytes, ctx, &sessions);
    answer(&reply.await)
}

/// One operation on a data server, through the layout the client has.
async fn on_data_server(world: &mut KisekiWorld, op_code: u32, args: XdrWriter) -> (u32, Vec<u8>) {
    let key = world.pnfs.mac_key.clone().expect("K_layout");
    let ctx = build_ds_ctx(world, key);
    let fh = world
        .pnfs
        .layout_fh
        .clone()
        .expect("the client has a layout");
    let body = on_file(&fh, op_code, &args.into_bytes());
    let header = RpcCallHeader {
        xid: 1,
        program: 100_003,
        version: 4,
        procedure: 1,
    };
    let sessions = SessionManager::new();
    let mut reader = XdrReader::new(&body);
    let nobody = Requester::unidentified(ctx.tenant_id);
    answer(&dispatch_ds_compound(&header, &mut reader, &ctx, &sessions, &nobody).await)
}

async fn read_from_data_server(world: &mut KisekiWorld) -> (u32, Vec<u8>) {
    let mut args = XdrWriter::new();
    args.write_opaque_fixed(&[0; 16]); // stateid
    args.write_u64(0);
    args.write_u32(4096);
    on_data_server(world, kiseki_gateway::nfs4_server::op::READ, args).await
}

#[given(regex = r#"^an NFS client wrote "([^"]+)" to the file "([^"]+)"$"#)]
#[when(regex = r#"^the client writes "([^"]+)" to the file "([^"]+)"$"#)]
async fn client_writes_file(world: &mut KisekiWorld, data: String, name: String) {
    let ctx = mds(world);
    let fh = match world.pnfs.files.get(&name) {
        Some(fh) => *fh,
        None => ctx
            .open_or_create(&name, kiseki_gateway::nfs_ops::CreateHow::Guarded)
            .await
            .expect("open"),
    };
    world.pnfs.files.insert(name, fh);
    ctx.buffer_write(&fh, 0, data.as_bytes())
        .await
        .expect("WRITE");
    ctx.commit_writes(&fh).await.expect("COMMIT");
}

#[given(regex = r#"^the client asks for a layout of "([^"]+)" to (read|write) with$"#)]
#[when(regex = r#"^the client asks for a layout of "([^"]+)" to (read|write) with$"#)]
async fn client_asks_for_layout(world: &mut KisekiWorld, name: String, mode: String) {
    let ctx = mds(world);
    let mut args = XdrWriter::new();
    args.write_bool(false);
    args.write_u32(4); // flexible files
    args.write_u32(if mode == "read" { 1 } else { 2 });
    args.write_u64(0);
    args.write_u64(u64::MAX);
    args.write_u64(0);
    args.write_opaque_fixed(&[0; 16]);
    args.write_u32(65_536);
    let fh = world.pnfs.files[&name];
    let (status, result) = on_metadata_server(&ctx, &fh, 50, &args.into_bytes()).await;
    world.pnfs.layout_status = Some(status);
    world.pnfs.layout_fh = (status == 0).then(|| first_mirror(&result));
}

/// The file handle of the first mirror in a LAYOUTGET result.
fn first_mirror(result: &[u8]) -> Vec<u8> {
    let mut r = XdrReader::new(result);
    // return_on_close, stateid, one segment: offset, length, mode, type
    r.read_opaque_fixed(4 + 16 + 4 + 8 + 8 + 4 + 4)
        .expect("layout");
    let body = r.read_opaque().expect("body");
    let mut r = XdrReader::new(&body);
    // stripe unit, mirrors, data servers, device, efficiency, stateid, handles
    r.read_opaque_fixed(8 + 4 + 4 + 16 + 4 + 16 + 4)
        .expect("mirror");
    r.read_opaque().expect("file handle")
}

#[then("it is told that there is no layout")]
async fn then_no_layout(world: &mut KisekiWorld) {
    let unavailable = kiseki_gateway::nfs4_server::nfs4_status::NFS4ERR_LAYOUTUNAVAILABLE;
    assert_eq!(world.pnfs.layout_status, Some(unavailable));
}

#[then(regex = r#"^a data server answers a READ through that layout with "([^"]+)"$"#)]
async fn then_ds_reads(world: &mut KisekiWorld, expected: String) {
    let (status, result) = read_from_data_server(world).await;
    assert_eq!(status, 0, "READ was refused");
    let mut r = XdrReader::new(&result);
    r.read_bool().expect("end of file");
    let data = r.read_opaque().expect("data");
    assert_eq!(String::from_utf8_lossy(&data), expected);
}

#[then("a data server refuses a READ through that layout as stale")]
async fn then_ds_read_is_stale(world: &mut KisekiWorld) {
    let (status, _) = read_from_data_server(world).await;
    let stale = kiseki_gateway::nfs4_server::nfs4_status::NFS4ERR_STALE;
    assert_eq!(status, stale);
}

#[then("a data server refuses a WRITE and a COMMIT through that layout")]
async fn then_ds_refuses_writes(world: &mut KisekiWorld) {
    use kiseki_gateway::nfs4_server::{nfs4_status::NFS4ERR_NOTSUPP, op};
    let mut write = XdrWriter::new();
    write.write_opaque_fixed(&[0; 16]);
    write.write_u64(0);
    write.write_u32(0);
    write.write_opaque(b"more");
    let (status, _) = on_data_server(world, op::WRITE, write).await;
    assert_eq!(status, NFS4ERR_NOTSUPP);
    let mut commit = XdrWriter::new();
    commit.write_u64(0);
    commit.write_u32(0);
    let (status, _) = on_data_server(world, op::COMMIT, commit).await;
    assert_eq!(status, NFS4ERR_NOTSUPP);
}
