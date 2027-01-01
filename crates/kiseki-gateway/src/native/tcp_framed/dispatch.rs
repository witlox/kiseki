//! Verb dispatch for the TCP-framed binding (ADR-042 §2.2, V3 wire).
//!
//! Per-frame work:
//! 1. Postcard-decode the request `meta` bytes against the verb's
//!    typed request struct.
//! 2. For request-bulk verbs (`put_object`, `write`): attach the
//!    request `bulk` bytes onto the typed struct's bulk field.
//! 3. Call the corresponding inherent method on [`ServerImpl`].
//! 4. For response-bulk verbs (`get_object`, `read`): take the bulk
//!    field OUT of the response, postcard-encode the rest as
//!    `meta_bytes`, return the bulk separately.
//! 5. For non-bulk verbs: postcard-encode the full response as
//!    `meta_bytes`, `bulk_bytes` is empty.
//!
//! Returns `(WireStatus, meta_bytes, bulk_bytes)` — the V3 frame
//! layout writes these as three iovecs in one syscall, no postcard
//! encode/decode of the bulk path on either side.

use kiseki_proto::native_contract::wire_tcp_framed::WireStatus;
use kiseki_proto::native_contract::RequestPrincipal;
use kiseki_proto::v1::native as np;
use tonic::Status;

use crate::native::server::ServerImpl;

/// V3 dispatch outcome: `(status, meta_bytes, bulk_bytes)`. Bulk is
/// empty for non-bulk verbs and on error responses.
pub type DispatchOutcome = (WireStatus, Vec<u8>, Vec<u8>);

/// Map a `tonic::Status` (returned by `ServerImpl` inherent methods)
/// to the wire's [`WireStatus`] byte. The reason string travels in
/// `meta_bytes`, encoded by the dispatch caller.
#[must_use]
pub fn status_to_wire(status: &Status) -> WireStatus {
    use tonic::Code;
    match status.code() {
        Code::Ok => WireStatus::Ok,
        Code::Cancelled | Code::Aborted => WireStatus::Aborted,
        Code::InvalidArgument => WireStatus::InvalidArgument,
        Code::NotFound => WireStatus::NotFound,
        Code::AlreadyExists => WireStatus::AlreadyExists,
        Code::PermissionDenied => WireStatus::PermissionDenied,
        Code::ResourceExhausted => WireStatus::ResourceExhausted,
        Code::FailedPrecondition => WireStatus::PreconditionFailed,
        Code::OutOfRange => WireStatus::OutOfRange,
        Code::Unavailable | Code::DeadlineExceeded => WireStatus::Unavailable,
        Code::Unauthenticated => WireStatus::Unauthenticated,
        // As over gRPC, which has one code for both.
        Code::Unimplemented => WireStatus::UnknownVerb,
        Code::Internal | Code::Unknown | Code::DataLoss => WireStatus::Internal,
    }
}

/// Build an error outcome: status mapped, meta = reason string,
/// bulk empty.
fn err_outcome(verb: &str, status: &Status) -> DispatchOutcome {
    let reason = status.message();
    let payload = if reason.is_empty() {
        format!("{verb}: handler returned status without message").into_bytes()
    } else {
        reason.as_bytes().to_vec()
    };
    (status_to_wire(status), payload, Vec::new())
}

fn protocol_error(verb: &str, e: impl std::fmt::Display) -> DispatchOutcome {
    (
        WireStatus::ProtocolError,
        format!("postcard decode failed in {verb}: {e}").into_bytes(),
        Vec::new(),
    )
}

fn internal_encode_error(verb: &str, e: impl std::fmt::Display) -> DispatchOutcome {
    (
        WireStatus::Internal,
        format!("postcard encode failed in {verb}: {e}").into_bytes(),
        Vec::new(),
    )
}

/// Macro: one match arm for a unary, NON-bulk verb. Decodes
/// `req_meta` as the typed request, calls the handler, encodes the
/// response as `meta_bytes`. `bulk_bytes` is always empty.
macro_rules! unary_verb {
    ($verb:literal, $req_meta:expr, $handler:expr) => {{
        let req = match postcard::from_bytes($req_meta) {
            Ok(r) => r,
            Err(e) => return protocol_error($verb, e),
        };
        match $handler(req).await {
            Ok(resp) => match postcard::to_allocvec(&resp) {
                Ok(meta) => (WireStatus::Ok, meta, Vec::new()),
                Err(e) => internal_encode_error($verb, e),
            },
            Err(status) => err_outcome($verb, &status),
        }
    }};
}

/// Dispatch one V3 TCP-framed RPC. Returns `(status, meta, bulk)`.
/// See module docs for the per-verb logic.
///
/// One arm per native verb makes this function long by design;
/// splitting verbs into helpers would shuffle code without
/// improving clarity (every helper would need the same `server`,
/// `principal`, `req_meta`, `req_bulk` hand-off).
#[allow(clippy::too_many_lines)]
pub async fn dispatch_verb(
    server: &ServerImpl,
    principal: &dyn RequestPrincipal,
    verb_tag: &str,
    req_meta: &[u8],
    req_bulk: &[u8],
) -> DispatchOutcome {
    match verb_tag {
        // ---------------- Object verbs ----------------
        // Request-bulk verb: PutObjectRequest.data ← req_bulk.
        // `put_object_posix` is the FUSE client's verb: the same request,
        // never fast-acked (I-V3, the FUSE escalation; the name carries the
        // surface because the postcard wire has no room for a new field).
        "put_object" | "put_object_posix" => {
            let mut req: np::PutObjectRequest = match postcard::from_bytes(req_meta) {
                Ok(r) => r,
                Err(e) => return protocol_error("put_object", e),
            };
            // V3: attach bulk bytes onto the typed struct's bulk
            // field. The encoded `meta_bytes` had `data` empty; the
            // server reassembles here. One memcopy from the wire
            // buffer into the Vec<u8> of the request struct.
            req.data = req_bulk.to_vec();
            let surface = if verb_tag == "put_object_posix" {
                crate::ops::WriteSurface::Fuse
            } else {
                crate::ops::WriteSurface::Native
            };
            match server.put_object_as(principal, req, surface).await {
                Ok(resp) => match postcard::to_allocvec(&resp) {
                    Ok(meta) => (WireStatus::Ok, meta, Vec::new()),
                    Err(e) => internal_encode_error("put_object", e),
                },
                Err(status) => err_outcome("put_object", &status),
            }
        }
        // Response-bulk verb: GetObjectResponse.data → bulk.
        // `get_object_posix`: the FUSE client's read, which meets the POSIX
        // read floor first (I-V3, the FUSE escalation).
        "get_object" | "get_object_posix" => {
            let req: np::GetObjectRequest = match postcard::from_bytes(req_meta) {
                Ok(r) => r,
                Err(e) => return protocol_error("get_object", e),
            };
            let surface = if verb_tag == "get_object_posix" {
                crate::ops::ReadSurface::Posix
            } else {
                crate::ops::ReadSurface::Object
            };
            match server.get_object_as(principal, req, surface).await {
                Ok(mut resp) => {
                    // V3 hot path: take the bulk OUT of the response
                    // before postcard-encoding, ship it raw on the
                    // wire as `bulk_bytes`. Skips one full-body
                    // postcard encode + matching decode on the
                    // client (84% of CPU pre-fix at 64 KiB).
                    let bulk = std::mem::take(&mut resp.data);
                    match postcard::to_allocvec(&resp) {
                        Ok(meta) => (WireStatus::Ok, meta, bulk),
                        Err(e) => internal_encode_error("get_object", e),
                    }
                }
                Err(status) => err_outcome("get_object", &status),
            }
        }
        "delete_object" => {
            unary_verb!("delete_object", req_meta, |req: np::DeleteObjectRequest| {
                server.delete_object(principal, req)
            })
        }
        "head_object" => unary_verb!("head_object", req_meta, |req: np::HeadObjectRequest| {
            server.head_object(principal, req)
        }),
        "list_objects" => unary_verb!("list_objects", req_meta, |req: np::ListObjectsRequest| {
            server.list_objects(principal, req)
        }),
        "lookup_by_name" => unary_verb!(
            "lookup_by_name",
            req_meta,
            |req: np::LookupByNameRequest| server.lookup_by_name(principal, req)
        ),
        // ---------------- Read pins ----------------
        "make_read_pin" => {
            unary_verb!("make_read_pin", req_meta, |req: np::MakeReadPinRequest| {
                server.make_read_pin(principal, req)
            })
        }
        "release_read_pin" => {
            unary_verb!(
                "release_read_pin",
                req_meta,
                |req: np::ReleaseReadPinRequest| { server.release_read_pin(principal, req) }
            )
        }
        "head_object_by_pin" => {
            unary_verb!(
                "head_object_by_pin",
                req_meta,
                |req: np::HeadObjectByPinRequest| { server.head_object_by_pin(principal, req) }
            )
        }
        "list_objects_by_pin" => {
            unary_verb!(
                "list_objects_by_pin",
                req_meta,
                |req: np::ListObjectsByPinRequest| { server.list_objects_by_pin(principal, req) }
            )
        }
        // Response-bulk, as `get_object`.
        "get_object_by_pin" => {
            let req: np::GetObjectByPinRequest = match postcard::from_bytes(req_meta) {
                Ok(r) => r,
                Err(e) => return protocol_error("get_object_by_pin", e),
            };
            match server.get_object_by_pin(principal, req).await {
                Ok(mut resp) => {
                    let bulk = std::mem::take(&mut resp.data);
                    match postcard::to_allocvec(&resp) {
                        Ok(meta) => (WireStatus::Ok, meta, bulk),
                        Err(e) => internal_encode_error("get_object_by_pin", e),
                    }
                }
                Err(status) => err_outcome("get_object_by_pin", &status),
            }
        }
        // ---------------- Multipart ----------------
        "init_multipart" => unary_verb!(
            "init_multipart",
            req_meta,
            |req: np::InitMultipartRequest| server.init_multipart(principal, req)
        ),
        "complete_multipart" => unary_verb!(
            "complete_multipart",
            req_meta,
            |req: np::CompleteMultipartRequest| server.complete_multipart(principal, req)
        ),
        "abort_multipart" => unary_verb!(
            "abort_multipart",
            req_meta,
            |req: np::AbortMultipartRequest| server.abort_multipart(principal, req)
        ),
        // ---------------- Lease ----------------
        "acquire_lease" => {
            unary_verb!("acquire_lease", req_meta, |req: np::AcquireLeaseRequest| {
                server.acquire_lease(principal, req)
            })
        }
        "renew_file_lease" => {
            unary_verb!(
                "renew_file_lease",
                req_meta,
                |req: np::RenewFileLeaseRequest| server.renew_file_lease(principal, req)
            )
        }
        "release_file_lease" => {
            unary_verb!(
                "release_file_lease",
                req_meta,
                |req: np::ReleaseFileLeaseRequest| server.release_file_lease(principal, req)
            )
        }
        "renew_lease" | "release_lease" => err_outcome(verb_tag, &server.lease_without_a_file()),
        // Request-bulk if it is a write.
        "under_lease" => {
            unary_verb!("under_lease", req_meta, |mut req: np::UnderLeaseRequest| {
                if let Some(np::under_lease_request::Request::Write(write)) = &mut req.request {
                    if !req_bulk.is_empty() {
                        write.data = req_bulk.to_vec();
                    }
                }
                server.under_lease(principal, req)
            })
        }
        // ---------------- Content that the client opens itself ----------------
        "read_sealed" => unary_verb!("read_sealed", req_meta, |req: np::ReadSealedRequest| {
            server.read_sealed(principal, req)
        }),
        "read_sealed_keys" => {
            unary_verb!(
                "read_sealed_keys",
                req_meta,
                |req: np::ReadSealedRequest| { server.read_sealed_keys(principal, req) }
            )
        }
        // ---------------- Key state ----------------
        "get_tenant_key_state" => unary_verb!(
            "get_tenant_key_state",
            req_meta,
            |req: np::GetTenantKeyStateRequest| server.get_tenant_key_state(principal, req)
        ),
        "get_cache_policy" => unary_verb!(
            "get_cache_policy",
            req_meta,
            |req: np::GetCachePolicyRequest| server.get_cache_policy(principal, req)
        ),
        // ---------------- NFS ----------------
        "get_nfs_pass" => {
            unary_verb!("get_nfs_pass", req_meta, |req: np::GetNfsPassRequest| {
                server.get_nfs_pass(principal, req)
            })
        }
        // ---------------- Topology ----------------
        "get_topology" => unary_verb!("get_topology", req_meta, |req: np::GetTopologyRequest| {
            server.get_topology(principal, req)
        }),
        // ---------------- POSIX verbs ----------------
        "path_lookup" => unary_verb!("path_lookup", req_meta, |req: np::PathLookupRequest| {
            server.path_lookup(principal, req)
        }),
        "getattr" => unary_verb!("getattr", req_meta, |req: np::GetattrRequest| {
            server.getattr(principal, req)
        }),
        "setattr" => unary_verb!("setattr", req_meta, |req: np::SetattrRequest| {
            server.setattr(principal, req)
        }),
        "get_file_rights" => unary_verb!(
            "get_file_rights",
            req_meta,
            |req: np::GetFileRightsRequest| server.get_file_rights(principal, req)
        ),
        "set_file_rights" => unary_verb!(
            "set_file_rights",
            req_meta,
            |req: np::SetFileRightsRequest| server.set_file_rights(principal, req)
        ),
        "read_dir" => unary_verb!("read_dir", req_meta, |req: np::ReadDirRequest| {
            server.read_dir(principal, req)
        }),
        "create" => unary_verb!("create", req_meta, |req: np::CreateRequest| {
            server.create(principal, req)
        }),
        "mkdir" => unary_verb!("mkdir", req_meta, |req: np::MkdirRequest| {
            server.mkdir(principal, req)
        }),
        "symlink" => unary_verb!("symlink", req_meta, |req: np::SymlinkRequest| {
            server.symlink(principal, req)
        }),
        "access" => unary_verb!("access", req_meta, |req: np::AccessRequest| {
            server.access(principal, req)
        }),
        "readlink" => unary_verb!("readlink", req_meta, |req: np::ReadlinkRequest| {
            server.readlink(principal, req)
        }),
        "unlink" => unary_verb!("unlink", req_meta, |req: np::UnlinkRequest| {
            server.unlink(principal, req)
        }),
        "rmdir" => unary_verb!("rmdir", req_meta, |req: np::RmdirRequest| {
            server.rmdir(principal, req)
        }),
        "rename_within_shard" => {
            unary_verb!("rename_within_shard", req_meta, |req: np::RenameRequest| {
                server.rename_within_shard(principal, req)
            })
        }
        "fsync" => unary_verb!("fsync", req_meta, |req: np::FsyncRequest| {
            server.fsync(principal, req)
        }),
        // Response-bulk verb: ReadResponse.data → bulk.
        "read" => {
            let req: np::ReadRequest = match postcard::from_bytes(req_meta) {
                Ok(r) => r,
                Err(e) => return protocol_error("read", e),
            };
            match server.read(principal, req).await {
                Ok(mut resp) => {
                    let bulk = std::mem::take(&mut resp.data);
                    match postcard::to_allocvec(&resp) {
                        Ok(meta) => (WireStatus::Ok, meta, bulk),
                        Err(e) => internal_encode_error("read", e),
                    }
                }
                Err(status) => err_outcome("read", &status),
            }
        }
        // The same: ReadVersionResponse.data → bulk.
        "read_version" => {
            let req: np::ReadVersionRequest = match postcard::from_bytes(req_meta) {
                Ok(r) => r,
                Err(e) => return protocol_error("read_version", e),
            };
            match server.read_version(principal, req).await {
                Ok(mut resp) => {
                    let bulk = std::mem::take(&mut resp.data);
                    match postcard::to_allocvec(&resp) {
                        Ok(meta) => (WireStatus::Ok, meta, bulk),
                        Err(e) => internal_encode_error("read_version", e),
                    }
                }
                Err(status) => err_outcome("read_version", &status),
            }
        }
        // Request-bulk verb: WriteRequest.data ← req_bulk.
        "write" => unary_verb!("write", req_meta, |mut req: np::WriteRequest| {
            if !req_bulk.is_empty() {
                req.data = req_bulk.to_vec();
            }
            server.write(principal, req)
        }),
        _ => (
            WireStatus::UnknownVerb,
            verb_tag.as_bytes().to_vec(),
            Vec::new(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mem_gateway::InMemoryGateway;
    use crate::native::signing_keys::SigningKeys;
    use crate::native::tcp_framed::TcpFramedPrincipal;
    use kiseki_chunk::ChunkStore;
    use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_composition::namespace::Namespace;
    use kiseki_crypto::keys::SystemMasterKey;
    use kiseki_proto::native_contract::ConnectionId;
    use std::sync::Arc;

    async fn make_server() -> Arc<ServerImpl> {
        let gw = Arc::new(InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0xCC; 32], KeyEpoch(1)),
        ));
        gw.add_namespace(Namespace {
            id: NamespaceId(uuid::Uuid::from_bytes([2; 16])),
            tenant_id: OrgId(uuid::Uuid::from_bytes([1; 16])),
            shard_id: ShardId(uuid::Uuid::nil()),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),

            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        })
        .await;
        let signing = Arc::new(SigningKeys::new(
            &SystemMasterKey::new([0xCC; 32], KeyEpoch(1)),
            60_000,
        ));
        Arc::new(ServerImpl::new(
            gw as Arc<dyn crate::ops::GatewayOps>,
            signing,
        ))
    }

    fn anon_principal() -> TcpFramedPrincipal {
        TcpFramedPrincipal::new("", ConnectionId(0))
    }

    fn ctrl(tenant: OrgId) -> np::ControlFields {
        np::ControlFields {
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: tenant.0.to_string(),
            }),
            idempotency_key: vec![0xAB; 8],
            workflow_ref: String::new(),
            cache_hint: None,
            conditional: None,
        }
    }

    fn ns_proto(ns: NamespaceId) -> kiseki_proto::v1::NamespaceId {
        kiseki_proto::v1::NamespaceId {
            value: ns.0.to_string(),
        }
    }

    /// V3 PUT round-trip via dispatch: meta carries a `PutObjectRequest`
    /// with empty `data`; the actual bulk rides as `req_bulk`.
    /// Server reassembles, calls handler, returns
    /// (Ok, postcard(PutObjectResponse), empty bulk).
    #[tokio::test]
    async fn put_object_v3_dispatches_with_bulk_split() {
        let server = make_server().await;
        let tenant = OrgId(uuid::Uuid::from_bytes([1; 16]));
        let ns = NamespaceId(uuid::Uuid::from_bytes([2; 16]));
        let mut req = np::PutObjectRequest {
            control: Some(ctrl(tenant)),
            namespace_id: Some(ns_proto(ns)),
            name: "alpha".into(),
            data: Vec::new(), // empty in meta — bulk rides separately
        };
        let meta_bytes = postcard::to_allocvec(&req).unwrap();
        req.data = b"hello".to_vec(); // would-be bulk
        let bulk_bytes = req.data;
        let principal = anon_principal();
        let (status, resp_meta, resp_bulk) =
            dispatch_verb(&server, &principal, "put_object", &meta_bytes, &bulk_bytes).await;
        assert_eq!(status, WireStatus::Ok);
        assert!(resp_bulk.is_empty(), "PutObject response has no bulk");
        let resp: np::PutObjectResponse = postcard::from_bytes(&resp_meta).unwrap();
        assert_eq!(resp.size, 5);
        assert!(resp.composition_id.is_some());
    }

    /// V3 GET round-trip: server splits the response's `data` field
    /// out of the postcard meta and returns it as `bulk_bytes`.
    /// Client reassembles. The full `GetObjectResponse` rides the
    /// wire WITHOUT postcard-encoding the bulk bytes themselves.
    #[tokio::test]
    async fn get_object_v3_dispatches_with_bulk_split() {
        let server = make_server().await;
        let tenant = OrgId(uuid::Uuid::from_bytes([1; 16]));
        let ns = NamespaceId(uuid::Uuid::from_bytes([2; 16]));
        let principal = anon_principal();

        // Seed an object via dispatch.
        let put_req = np::PutObjectRequest {
            control: Some(ctrl(tenant)),
            namespace_id: Some(ns_proto(ns)),
            name: "k".into(),
            data: Vec::new(),
        };
        let put_meta = postcard::to_allocvec(&put_req).unwrap();
        let (s, _, _) = dispatch_verb(&server, &principal, "put_object", &put_meta, b"value").await;
        assert_eq!(s, WireStatus::Ok);

        // GET via dispatch: lookup by name.
        let get_req = np::GetObjectRequest {
            control: Some(ctrl(tenant)),
            namespace_id: Some(ns_proto(ns)),
            range_start: 0,
            range_end: 0,
            key: Some(np::get_object_request::Key::Name("k".into())),
        };
        let get_meta = postcard::to_allocvec(&get_req).unwrap();
        let (status, resp_meta, resp_bulk) =
            dispatch_verb(&server, &principal, "get_object", &get_meta, &[]).await;
        assert_eq!(status, WireStatus::Ok);
        // Bulk on the wire is the actual data.
        assert_eq!(resp_bulk, b"value");
        // Meta decodes as GetObjectResponse with EMPTY data — the
        // bulk has been hoisted out.
        let resp: np::GetObjectResponse = postcard::from_bytes(&resp_meta).unwrap();
        assert!(resp.data.is_empty(), "data field must be empty in meta");
        assert_eq!(resp.size, 5);
    }

    #[tokio::test]
    async fn unknown_verb_returns_unknown_verb_with_tag_in_meta() {
        let server = make_server().await;
        let principal = anon_principal();
        let (status, meta, bulk) = dispatch_verb(&server, &principal, "not_a_verb", &[], &[]).await;
        assert_eq!(status, WireStatus::UnknownVerb);
        assert_eq!(meta, b"not_a_verb");
        assert_eq!(bulk, [] as [u8; 0]);
    }

    #[tokio::test]
    async fn corrupt_meta_returns_protocol_error() {
        let server = make_server().await;
        let principal = anon_principal();
        let (status, _meta, bulk) =
            dispatch_verb(&server, &principal, "lookup_by_name", &[0xFF; 4], &[]).await;
        assert_eq!(status, WireStatus::ProtocolError);
        assert_eq!(bulk, [] as [u8; 0]);
    }

    #[tokio::test]
    async fn streaming_verbs_surface_as_unknown_verb() {
        let server = make_server().await;
        let principal = anon_principal();
        for verb in [
            "put_object_stream",
            "get_object_stream",
            "put_part",
            "read_stream",
            "write_stream",
        ] {
            let (status, _, _) = dispatch_verb(&server, &principal, verb, &[], &[]).await;
            assert_eq!(status, WireStatus::UnknownVerb);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_to_wire_covers_all_tonic_codes() {
        use tonic::Code;
        let cases: Vec<(Code, WireStatus)> = vec![
            (Code::Ok, WireStatus::Ok),
            (Code::Cancelled, WireStatus::Aborted),
            (Code::Aborted, WireStatus::Aborted),
            (Code::InvalidArgument, WireStatus::InvalidArgument),
            (Code::NotFound, WireStatus::NotFound),
            (Code::AlreadyExists, WireStatus::AlreadyExists),
            (Code::PermissionDenied, WireStatus::PermissionDenied),
            (Code::ResourceExhausted, WireStatus::ResourceExhausted),
            (Code::FailedPrecondition, WireStatus::PreconditionFailed),
            (Code::OutOfRange, WireStatus::OutOfRange),
            (Code::Unavailable, WireStatus::Unavailable),
            (Code::DeadlineExceeded, WireStatus::Unavailable),
            (Code::Unauthenticated, WireStatus::Unauthenticated),
            (Code::Internal, WireStatus::Internal),
            (Code::Unknown, WireStatus::Internal),
            (Code::Unimplemented, WireStatus::UnknownVerb),
            (Code::DataLoss, WireStatus::Internal),
        ];
        for (code, want) in cases {
            let st = Status::new(code, "x");
            assert_eq!(status_to_wire(&st), want, "code {code:?}");
        }
    }
}
