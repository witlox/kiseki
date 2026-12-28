#![allow(clippy::unwrap_used, clippy::expect_used)]
//! End-to-end data path tests: write via gateway → encrypt → store → read back → decrypt.

#[path = "common/who.rs"]
mod who;
use kiseki_common::rights::Requester;
use who::unidentified;

use kiseki_chunk::store::ChunkStore;
use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::Namespace;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::ops::GatewayOps;

fn test_tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(100))
}

fn test_namespace() -> NamespaceId {
    NamespaceId(uuid::Uuid::from_u128(200))
}

fn setup_gateway() -> InMemoryGateway {
    let compositions = CompositionStore::new();
    compositions.add_namespace(Namespace {
        id: test_namespace(),
        tenant_id: test_tenant(),
        shard_id: ShardId(uuid::Uuid::from_u128(1)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),

        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });

    let chunks = ChunkStore::new();
    let master_key = SystemMasterKey::new([0x42; 32], KeyEpoch(1));

    InMemoryGateway::new(compositions, kiseki_chunk::arc_async(chunks), master_key)
}

#[tokio::test(flavor = "multi_thread")]
async fn write_then_read_roundtrip() {
    let gw = setup_gateway();
    let plaintext = b"hello kiseki world";

    // Write via gateway — plaintext is encrypted and stored.
    let write_resp = gw
        .write(kiseki_gateway::WriteRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            data: plaintext.to_vec(),
            name: Some(uuid::Uuid::new_v4().to_string()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,

            comp_id_override: None,
            tier: None,
            surface: kiseki_gateway::WriteSurface::S3,
            continues: None,
            content_type: None,
        })
        .await
        .unwrap();

    assert_eq!(write_resp.bytes_written, plaintext.len() as u64);

    // Read back — encrypted chunks are decrypted, plaintext returned.
    let read_resp = gw
        .read(kiseki_gateway::ReadRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            composition_id: write_resp.composition_id,
            offset: 0,
            length: u64::MAX,
            surface: kiseki_gateway::ops::ReadSurface::Object,
        })
        .await
        .unwrap();

    assert_eq!(read_resp.data, plaintext);
    assert!(read_resp.eof);
}

#[tokio::test(flavor = "multi_thread")]
async fn read_with_offset_and_length() {
    let gw = setup_gateway();
    let plaintext = b"abcdefghijklmnop";

    let write_resp = gw
        .write(kiseki_gateway::WriteRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            data: plaintext.to_vec(),
            name: Some(uuid::Uuid::new_v4().to_string()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,

            comp_id_override: None,
            tier: None,
            surface: kiseki_gateway::WriteSurface::S3,
            continues: None,
            content_type: None,
        })
        .await
        .unwrap();

    // Read middle portion.
    let read_resp = gw
        .read(kiseki_gateway::ReadRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            composition_id: write_resp.composition_id,
            offset: 4,
            length: 4,
            surface: kiseki_gateway::ops::ReadSurface::Object,
        })
        .await
        .unwrap();

    assert_eq!(read_resp.data, b"efgh");
    assert!(!read_resp.eof);
}

#[tokio::test(flavor = "multi_thread")]
async fn read_past_eof_returns_empty() {
    let gw = setup_gateway();

    let write_resp = gw
        .write(kiseki_gateway::WriteRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            data: b"short".to_vec(),
            name: Some(uuid::Uuid::new_v4().to_string()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,

            comp_id_override: None,
            tier: None,
            surface: kiseki_gateway::WriteSurface::S3,
            continues: None,
            content_type: None,
        })
        .await
        .unwrap();

    let read_resp = gw
        .read(kiseki_gateway::ReadRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            composition_id: write_resp.composition_id,
            offset: 100,
            length: 10,
            surface: kiseki_gateway::ops::ReadSurface::Object,
        })
        .await
        .unwrap();

    assert_eq!(read_resp.data, [] as [u8; 0]);
    assert!(read_resp.eof);
}

#[tokio::test(flavor = "multi_thread")]
async fn tenant_mismatch_rejected() {
    let gw = setup_gateway();

    let write_resp = gw
        .write(kiseki_gateway::WriteRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            data: b"secret".to_vec(),
            name: Some(uuid::Uuid::new_v4().to_string()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,

            comp_id_override: None,
            tier: None,
            surface: kiseki_gateway::WriteSurface::S3,
            continues: None,
            content_type: None,
        })
        .await
        .unwrap();

    // Try to read with a different tenant.
    let wrong_tenant = OrgId(uuid::Uuid::from_u128(999));
    let began = std::time::Instant::now();
    let err = gw
        .read(kiseki_gateway::ReadRequest {
            who: Requester::unidentified(wrong_tenant),
            namespace_id: test_namespace(),
            composition_id: write_resp.composition_id,
            offset: 0,
            length: u64::MAX,
            surface: kiseki_gateway::ops::ReadSurface::Object,
        })
        .await
        .unwrap_err();

    assert!(
        matches!(err, kiseki_gateway::GatewayError::AuthenticationFailed(_)),
        "expected AuthenticationFailed, got: {err:?}"
    );
    // An id that is nowhere is waited for, a second by default. If this one
    // were not, the time would say that it is there.
    let took = began.elapsed();
    assert!(took >= std::time::Duration::from_millis(900), "{took:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn bucket_isolation_list_returns_only_own_objects() {
    // Create two namespaces (buckets), write to each, verify list
    // returns only the objects belonging to each namespace.
    let ns1 = NamespaceId(uuid::Uuid::from_u128(201));
    let ns2 = NamespaceId(uuid::Uuid::from_u128(202));
    let tenant = test_tenant();

    let compositions = CompositionStore::new();
    compositions.add_namespace(Namespace {
        id: ns1,
        tenant_id: tenant,
        shard_id: ShardId(uuid::Uuid::from_u128(1)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),

        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    compositions.add_namespace(Namespace {
        id: ns2,
        tenant_id: tenant,
        shard_id: ShardId(uuid::Uuid::from_u128(1)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),

        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let chunks = ChunkStore::new();
    let master_key = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
    let gw = InMemoryGateway::new(compositions, kiseki_chunk::arc_async(chunks), master_key);

    // Write to ns1.
    gw.write(kiseki_gateway::WriteRequest {
        who: Requester::unidentified(tenant),
        namespace_id: ns1,
        data: b"object-in-bucket1".to_vec(),
        name: Some(uuid::Uuid::new_v4().to_string()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,

        comp_id_override: None,
        tier: None,
        surface: kiseki_gateway::WriteSurface::S3,
        continues: None,
        content_type: None,
    })
    .await
    .unwrap();

    // Write to ns2.
    gw.write(kiseki_gateway::WriteRequest {
        who: Requester::unidentified(tenant),
        namespace_id: ns2,
        data: b"object-in-bucket2".to_vec(),
        name: Some(uuid::Uuid::new_v4().to_string()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,

        comp_id_override: None,
        tier: None,
        surface: kiseki_gateway::WriteSurface::S3,
        continues: None,
        content_type: None,
    })
    .await
    .unwrap();

    // List ns1 — should see only its object.
    let list1 = gw.list(unidentified(tenant), ns1).await.unwrap();
    assert_eq!(list1.len(), 1, "ns1 should have exactly 1 object");

    // List ns2 — should see only its object.
    let list2 = gw.list(unidentified(tenant), ns2).await.unwrap();
    assert_eq!(list2.len(), 1, "ns2 should have exactly 1 object");

    // The composition IDs should be different.
    assert_ne!(list1[0].0, list2[0].0);
}

#[cfg(feature = "s3")]
mod s3_tests {
    use super::*;
    use kiseki_gateway::s3::{GetObjectRequest, PutObjectRequest, S3Gateway};

    #[tokio::test(flavor = "multi_thread")]
    async fn s3_put_then_get() {
        let gw = setup_gateway();
        let s3 = S3Gateway::new(gw);

        let put_resp = s3
            .put_object(PutObjectRequest {
                who: Requester::unidentified(test_tenant()),
                namespace_id: test_namespace(),
                body: b"s3 object data".to_vec(),
                content_type: None,
                key: Some(uuid::Uuid::new_v4().to_string()),
                conditional: None,
                workflow_ref: None,
            })
            .await
            .unwrap();

        assert_ne!(put_resp.etag, "");

        // Parse the etag back to composition ID to read.
        let comp_id =
            kiseki_common::ids::CompositionId(uuid::Uuid::parse_str(&put_resp.etag).unwrap());

        let get_resp = s3
            .get_object(GetObjectRequest {
                who: Requester::unidentified(test_tenant()),
                namespace_id: test_namespace(),
                composition_id: comp_id,
            })
            .await
            .unwrap();

        assert_eq!(get_resp.body, b"s3 object data");
        assert_eq!(get_resp.content_length, 14);
    }
}

#[cfg(feature = "nfs")]
mod nfs_tests {
    use super::*;
    use kiseki_gateway::nfs::{NfsGateway, NfsReadRequest, NfsWriteRequest};
    use kiseki_gateway::nfs_ops::{FileType, NfsContext};
    use std::sync::Arc;

    #[tokio::test(flavor = "multi_thread")]
    async fn nfs_write_then_read() {
        let gw = setup_gateway();
        let nfs = NfsGateway::new(gw);

        let write_resp = nfs
            .write(NfsWriteRequest {
                who: Requester::unidentified(test_tenant()),
                namespace_id: test_namespace(),
                data: b"nfs file content".to_vec(),
                comp_id_override: None,
                name: Some(uuid::Uuid::new_v4().to_string()),
                continues: None,
            })
            .await
            .unwrap();

        assert_eq!(write_resp.count, 16);

        let read_resp = nfs
            .read(NfsReadRequest {
                who: Requester::unidentified(test_tenant()),
                namespace_id: test_namespace(),
                composition_id: write_resp.composition_id,
                offset: 0,
                count: 1024,
                surface: kiseki_gateway::ops::ReadSurface::Posix,
            })
            .await
            .unwrap();

        assert_eq!(read_resp.data, b"nfs file content");
        assert!(read_resp.eof);
    }

    fn setup_nfs_ctx() -> NfsContext<Arc<InMemoryGateway>> {
        let gw = Arc::new(setup_gateway());
        let nfs_gw = NfsGateway::new(Arc::clone(&gw));
        NfsContext::new(
            nfs_gw,
            Requester::unidentified(test_tenant()),
            test_namespace(),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nfs3_getattr_root_is_directory() {
        let ctx = setup_nfs_ctx();
        let root_fh = ctx.handles.root_handle();
        let attrs = ctx.getattr(&root_fh).await.unwrap();
        assert_eq!(attrs.file_type, FileType::Directory);
        assert_eq!(attrs.mode, 0o755);
        assert_eq!(attrs.nlink, 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nfs3_write_named_then_lookup() {
        let ctx = setup_nfs_ctx();
        let (fh, resp) = ctx
            .write_named("test.dat", b"hello".to_vec())
            .await
            .unwrap();
        assert_eq!(resp.count, 5);

        let (lookup_fh, attrs) = ctx
            .lookup_by_name("test.dat")
            .await
            .expect("answered")
            .unwrap();
        assert_eq!(lookup_fh, fh);
        assert_eq!(attrs.file_type, FileType::Regular);
        assert_eq!(attrs.size, 5);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nfs3_readdir_includes_created_files() {
        let ctx = setup_nfs_ctx();
        ctx.write_named("a.txt", b"aaa".to_vec()).await.unwrap();
        ctx.write_named("b.txt", b"bbb".to_vec()).await.unwrap();

        let entries = ctx
            .readdir(&ctx.handles.pseudo_root_handle())
            .await
            .expect("answered");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        // 2026-05-04: `readdir()` no longer emits `.` / `..`. The
        // Linux NFS client (v3 and v4) synthesizes them locally
        // for every directory; emitting them server-side as well
        // produces duplicate entries in `ls -la`. Wire-test guard:
        // `nfs4_server::tests::readdir_response_omits_dot_and_dotdot`.
        assert!(!names.contains(&"."), "must not emit `.` (got: {names:?})");
        assert!(
            !names.contains(&".."),
            "must not emit `..` (got: {names:?})"
        );
        assert!(names.contains(&"a.txt"));
        assert!(names.contains(&"b.txt"));
        assert_eq!(entries.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nfs3_remove_file() {
        let ctx = setup_nfs_ctx();
        ctx.write_named("gone.txt", b"bye".to_vec()).await.unwrap();
        assert!(ctx
            .lookup_by_name("gone.txt")
            .await
            .expect("answered")
            .is_some());

        ctx.remove_file("gone.txt").await.unwrap();
        assert!(ctx
            .lookup_by_name("gone.txt")
            .await
            .expect("answered")
            .is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nfs3_rename_file() {
        let ctx = setup_nfs_ctx();
        ctx.write_named("old.txt", b"data".to_vec()).await.unwrap();

        ctx.rename_file("old.txt", "new.txt").await.unwrap();
        assert!(ctx
            .lookup_by_name("old.txt")
            .await
            .expect("answered")
            .is_none());
        assert!(ctx
            .lookup_by_name("new.txt")
            .await
            .expect("answered")
            .is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nfs3_mkdir_and_rmdir() {
        let ctx = setup_nfs_ctx();
        let (_fh, attrs) = ctx.mkdir("subdir").await.unwrap();
        assert_eq!(attrs.file_type, FileType::Directory);
        assert_eq!(attrs.mode, 0o755);

        // Should appear in readdir.
        let entries = ctx
            .readdir(&ctx.handles.pseudo_root_handle())
            .await
            .expect("answered");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"subdir"));

        // Remove it.
        ctx.rmdir("subdir").await.unwrap();
        let entries = ctx
            .readdir(&ctx.handles.pseudo_root_handle())
            .await
            .expect("answered");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(!names.contains(&"subdir"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nfs3_setattr_returns_attrs() {
        let ctx = setup_nfs_ctx();
        let root_fh = ctx.handles.root_handle();
        // The mode that is there, as on a server that keeps no lists.
        let shown = ctx.getattr(&root_fh).await.unwrap().mode;
        let attrs = ctx.setattr(&root_fh, Some(shown), None).await.unwrap();
        assert_eq!(attrs.file_type, FileType::Directory);
        // There are no rights lists here, and nobody is told that there are.
        assert!(ctx.setattr(&root_fh, Some(0o700), None).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nfs3_access_grants_all() {
        let ctx = setup_nfs_ctx();
        let root_fh = ctx.handles.root_handle();
        let bits = ctx.access(&root_fh).await.unwrap();
        assert_eq!(bits, 0x3F); // all access bits
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nfs3_symlink_and_readlink() {
        let ctx = setup_nfs_ctx();
        let (fh, attrs) = ctx.symlink("link.txt", "/target/path").await.unwrap();
        assert_eq!(attrs.size, 12); // "/target/path".len()

        let target = ctx.readlink(&fh).await.unwrap();
        assert_eq!(target, "/target/path");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nfs3_stale_handle_returns_error() {
        let ctx = setup_nfs_ctx();
        let bogus_fh = [0xDEu8; 32];
        assert!(ctx.getattr(&bogus_fh).await.is_err());
        assert!(ctx.read(&bogus_fh, 0, 100).await.is_err());
        assert!(ctx.access(&bogus_fh).await.is_err());
    }

    /// GH #36 — NFS REMOVE must reclaim the composition + decrement
    /// chunk refcounts. The pre-fix path only took the name out of
    /// an index in memory, leaving the composition (and its
    /// chunks) live in the gateway's `CompositionStore` forever.
    ///
    /// Symptom on the GCP 2026-05-15 perf cluster: ~200 GB of
    /// cumulative fio writes filled every node's chunk store despite
    /// `rm -rf` on the NFS mount between runs — the unlinks were no-
    /// ops at the chunk-store level, so the bitmap allocator's free
    /// list bled out until `largest_free_blocks=64` (256 KiB) and
    /// `device full` started rejecting every write.
    ///
    /// Contract: after `remove_file(name)`, the gateway's underlying
    /// `CompositionStore` MUST no longer hold the composition that
    /// `write_named(name, …)` minted. Otherwise the chunk
    /// `decrement_refcount` path never fires and GC has nothing to
    /// reclaim even when (and if) it eventually runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn nfs_remove_drops_composition_for_gc() {
        let gw = setup_gateway();
        let comps = gw.compositions_handle();
        let nfs_gw = NfsGateway::new(Arc::new(gw));
        let ctx = NfsContext::new(
            nfs_gw,
            Requester::unidentified(test_tenant()),
            test_namespace(),
        );

        // Write a named file — mints a fresh composition.
        ctx.write_named("doomed.dat", b"GC me please".to_vec())
            .await
            .unwrap();
        let before = comps.count().unwrap();
        assert_eq!(
            before, 1,
            "write_named must mint a composition (got {before})",
        );

        // NFS REMOVE: deletes the dir entry. Pre-fix it stopped there;
        // post-fix it must also call the gateway's delete path so the
        // composition is removed and chunk refcounts decremented.
        ctx.remove_file("doomed.dat").await.unwrap();

        let after = comps.count().unwrap();
        assert_eq!(
            after, 0,
            "NFS REMOVE must drop the composition so chunks can be \
             garbage-collected (got {after} compositions, expected 0)",
        );
    }
}
