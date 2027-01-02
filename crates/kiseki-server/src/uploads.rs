//! Uploads in parts that another node has (GH #716, ADR-040 §D11): which nodes are asked, and
//! which ones may ask here.

use std::collections::BTreeSet;
use std::sync::Arc;

use kiseki_common::ids::NodeId;
use kiseki_gateway::native::uploads_grpc::{AnswerUploads, AskUploads, ClusterNodes};
use kiseki_gateway::InMemoryGateway;
use kiseki_proto::v1::upload_service_server::UploadServiceServer;
use tonic::service::interceptor::InterceptedService;
use tonic::{Request, Status};

use crate::cluster_control::OpenRaftControlStore;
use crate::storage_admin::admit_other_node;

type Control = Option<Arc<OpenRaftControlStore>>;

/// The nodes that this one was told of when it started, and those that the control plane has.
struct KnownNodes {
    told: BTreeSet<u64>,
    control: Control,
}

/// Whether the cluster has `node`. An evicted one never comes back with what it had.
fn has(
    node: NodeId,
    told: &BTreeSet<u64>,
    voters: &[(u64, String)],
    evicted: &BTreeSet<NodeId>,
) -> bool {
    let known = told.contains(&node.0) || voters.iter().any(|(id, _)| *id == node.0);
    known && !evicted.contains(&node)
}

#[async_trait::async_trait]
impl ClusterNodes for KnownNodes {
    async fn has(&self, node: NodeId) -> bool {
        let (voters, evicted) = match &self.control {
            Some(control) => (control.voters(), control.state().evicted_nodes().await),
            None => Default::default(),
        };
        has(node, &self.told, &voters, &evicted)
    }
}

/// What asks the other nodes, over the connections of `proxy`.
pub(crate) fn asking(
    proxy: Arc<kiseki_gateway::native::proxy_client::ProxyClient>,
    control: Control,
) -> Arc<AskUploads> {
    let told = proxy.registered_nodes().into_iter();
    let told = told.map(|(id, _)| id.0).collect();
    let nodes = KnownNodes { told, control };
    Arc::new(AskUploads::new(proxy, Arc::new(nodes)))
}

/// Lets only other nodes of the cluster in.
#[derive(Clone)]
pub(crate) struct OnlyNodes {
    control: Control,
    production: bool,
    node_id: u64,
}

impl tonic::service::Interceptor for OnlyNodes {
    fn call(&mut self, req: Request<()>) -> Result<Request<()>, Status> {
        let voters = self.control.as_ref().map(|c| c.voters());
        let voters = voters.unwrap_or_default();
        admit_other_node(
            &req,
            "UploadService",
            self.production,
            &voters,
            self.node_id,
        )?;
        Ok(req)
    }
}

/// What answers the other nodes.
pub(crate) fn answering(
    gateway: Arc<InMemoryGateway>,
    control: Control,
    production: bool,
    node_id: u64,
) -> InterceptedService<UploadServiceServer<AnswerUploads>, OnlyNodes> {
    let only = OnlyNodes {
        control,
        production,
        node_id,
    };
    let answers = UploadServiceServer::new(AnswerUploads::new(gateway));
    InterceptedService::new(answers, only)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_evicted_node_and_one_that_nobody_knows_are_gone() {
        let told = BTreeSet::from([1, 2, 3]);
        let voters = [(4, "node-4:1".to_owned())];
        let evicted = BTreeSet::from([NodeId(3)]);
        let has = |node| has(NodeId(node), &told, &voters, &evicted);
        assert!(has(1) && has(2), "told of when it started");
        assert!(has(4), "it came later");
        assert!(!has(3), "evicted");
        assert!(!has(5), "made up");
    }
}
