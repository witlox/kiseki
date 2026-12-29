//! The way of the records of operations (`I-NG7`) to the audit group: this node asks the
//! group's leader, which may be itself. ADR-009, amendment of 2026-12-28.

pub mod ages;
pub mod demands;
pub mod gone;
pub mod keeping;
pub mod reading;
mod removing;
pub mod room;
pub mod running;
pub mod segments;

use std::sync::Arc;
use std::time::Duration;

use kiseki_audit::operations::group::{Ask, Link, Reply};
use kiseki_audit::operations::ship::NotTaken;
use kiseki_audit::raft::{AppendFromError, OpenRaftAuditStore};
use kiseki_common::ids::NodeId;
use kiseki_proto::v1 as pb;
use tonic::Status;

use crate::audit_forward::{retryable, GrpcForwardTransport};

/// How long a question is tried, and how long one attempt may take.
const WITHIN: (Duration, Duration) = (Duration::from_secs(10), Duration::from_secs(5));
const PAUSE: Duration = Duration::from_millis(50);
/// An answer can have all the begun records of a node: the group takes 64 MiB of them.
const ANSWER_MAX: usize = 80 << 20;

/// The leader's side.
pub struct OperationRecords {
    group: Arc<OpenRaftAuditStore>,
}

impl OperationRecords {
    /// Answers for `group`.
    #[must_use]
    pub const fn new(group: Arc<OpenRaftAuditStore>) -> Self {
        Self { group }
    }

    /// The voters of the group: only they may ask.
    #[must_use]
    pub fn voters(&self) -> Vec<(u64, String)> {
        self.group.voters()
    }

    /// Answer `caller`, whom its certificate proves to be this voter. `None` on a cluster
    /// without certificates, which production refuses before.
    ///
    /// # Errors
    /// `INVALID_ARGUMENT` for something that is no question, `PERMISSION_DENIED` for one
    /// about another node, `UNAVAILABLE` if this node does not lead or cannot commit.
    pub async fn answer(
        &self,
        caller: Option<u64>,
        req: &pb::OperationRecordsRequest,
    ) -> Result<pb::OperationRecordsResponse, Status> {
        let ask: Ask = postcard::from_bytes(&req.ask)
            .map_err(|_| Status::invalid_argument("OperationRecords: not a question"))?;
        if caller.is_some_and(|c| ask.node().is_some_and(|node| node != NodeId(c))) {
            // It could say that another node's records are complete, or replace them.
            return Err(Status::permission_denied(
                "OperationRecords: a node may ask about its own records only",
            ));
        }
        if caller.is_some() && ask.is_the_leaders_own() {
            return Err(Status::permission_denied(
                "OperationRecords: only the group's leader removes records",
            ));
        }
        let reply = self.group.ask(ask).await.map_err(|e| match e {
            AppendFromError::NotLeader(_) => {
                Status::unavailable("OperationRecords: this node is not the audit group's leader")
            }
            AppendFromError::Unavailable => {
                Status::unavailable("OperationRecords: the audit group does not answer")
            }
        })?;
        let reply = postcard::to_stdvec(&reply)
            .map_err(|e| Status::internal(format!("OperationRecords: {e}")))?;
        Ok(pb::OperationRecordsResponse { reply })
    }
}

/// The asking side.
#[derive(Clone)]
pub struct ToTheLeader {
    /// This node's member of the group.
    pub group: Arc<OpenRaftAuditStore>,
    /// This node.
    pub node: u64,
    /// The way to the others.
    pub others: Arc<GrpcForwardTransport>,
}

impl ToTheLeader {
    async fn once(&self, ask: &Ask) -> Result<Reply, Status> {
        let Some(leader) = self.group.current_leader().await else {
            return Err(Status::unavailable("the audit group has no leader"));
        };
        if leader == self.node {
            let reply = self.group.ask(ask.clone()).await;
            return reply.map_err(|e| Status::unavailable(format!("the audit group: {e:?}")));
        }
        let ask = postcard::to_stdvec(ask).map_err(|e| Status::invalid_argument(e.to_string()))?;
        let mut req = tonic::Request::new(pb::OperationRecordsRequest { ask });
        req.set_timeout(WITHIN.1);
        let leader = self.others.client(leader).await?;
        let mut leader = leader.max_decoding_message_size(ANSWER_MAX);
        let told = leader.operation_records(req).await?.into_inner();
        postcard::from_bytes(&told.reply)
            .map_err(|e| Status::invalid_argument(format!("the leader's answer: {e}")))
    }
}

impl Link for ToTheLeader {
    async fn ask(&self, ask: Ask) -> Result<Reply, NotTaken> {
        let until = tokio::time::Instant::now() + WITHIN.0;
        loop {
            let error = match tokio::time::timeout(WITHIN.1, self.once(&ask)).await {
                Ok(Ok(reply)) => return Ok(reply),
                Ok(Err(error)) if !retryable(error.code()) => {
                    return Err(NotTaken(format!("refused: {}", error.message())));
                }
                Ok(Err(error)) => error.message().to_owned(),
                Err(_) => "no answer in time".to_owned(),
            };
            if tokio::time::Instant::now() + PAUSE >= until {
                return Err(NotTaken(error));
            }
            tokio::time::sleep(PAUSE).await;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
