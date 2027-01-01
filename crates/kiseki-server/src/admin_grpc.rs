//! gRPC `AdminService`. ADR-016 wants snapshots of a cluster's data behind it. They are not
//! built, so each RPC says that.

use async_trait::async_trait;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::admin_service_server::AdminService;
use tonic::{Request, Response, Status};

/// Answers each RPC with `UNIMPLEMENTED`.
pub struct AdminGrpc;

fn no_backup(rpc: &str) -> Status {
    Status::unimplemented(format!(
        "AdminService.{rpc}: Kiseki has no backup of a cluster's data yet. What protects the \
         data, and how to copy it out, is in docs/admin/backup-recovery.md"
    ))
}

#[async_trait]
impl AdminService for AdminGrpc {
    async fn create_snapshot(
        &self,
        _request: Request<pb::CreateSnapshotRequest>,
    ) -> Result<Response<pb::CreateSnapshotResponse>, Status> {
        Err(no_backup("CreateSnapshot"))
    }

    async fn restore_snapshot(
        &self,
        _request: Request<pb::RestoreSnapshotRequest>,
    ) -> Result<Response<pb::RestoreSnapshotResponse>, Status> {
        Err(no_backup("RestoreSnapshot"))
    }

    async fn list_snapshots(
        &self,
        _request: Request<pb::ListSnapshotsRequest>,
    ) -> Result<Response<pb::ListSnapshotsResponse>, Status> {
        Err(no_backup("ListSnapshots"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nobody is told that there is a snapshot, or that one was put back.
    #[tokio::test]
    async fn no_rpc_says_that_there_is_a_backup() {
        let create = Request::new(pb::CreateSnapshotRequest {});
        let restore = Request::new(pb::RestoreSnapshotRequest {
            snapshot_id: "s1".into(),
        });
        let list = Request::new(pb::ListSnapshotsRequest {});
        let create = AdminGrpc.create_snapshot(create).await.map(|_| ());
        let restore = AdminGrpc.restore_snapshot(restore).await.map(|_| ());
        let list = AdminGrpc.list_snapshots(list).await.map(|_| ());
        for (rpc, answer) in [
            ("CreateSnapshot", create),
            ("RestoreSnapshot", restore),
            ("ListSnapshots", list),
        ] {
            let why = answer.expect_err(rpc);
            assert_eq!(why.code(), tonic::Code::Unimplemented, "{rpc}");
            assert!(why.message().contains(rpc), "{why:?}");
            assert!(why.message().contains("no backup"), "{why:?}");
            assert!(
                why.message().contains("docs/admin/backup-recovery.md"),
                "{why:?}"
            );
        }
    }
}
