//! ADR-010 §3 (I-K5, I-C2b): before a tenant's keys are destroyed, the
//! control plane says which of its namespaces have to be retained and which
//! are under a retention hold. [`can_shred_with_compliance`] decides. Without
//! an answer the tenant counts as one that has to retain and has no hold.

use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_crypto::key_epoch_dedup_kernel::can_shred_with_compliance;
use kiseki_proto::v1 as pb;
use kiseki_transport::roles::ROLE_FABRIC;
use tonic::Status;

use crate::keyserver_client::{mtls_channel, KeyserverClientConfig};

/// Namespaces of one tenant that are alike in what ADR-010 asks.
pub type Alike = pb::NamespacesByRetention;

/// Who knows a tenant's compliance tags and retention holds.
#[tonic::async_trait]
pub trait Retention: Send + Sync {
    /// The tenant's namespaces, by whether they have to be retained and
    /// whether a hold covers them.
    ///
    /// # Errors
    /// Why nobody could say.
    async fn of(&self, tenant: OrgId) -> Result<Vec<Alike>, String>;
}

/// Whether `tenant`'s keys may be destroyed now. `force` is
/// `force_without_hold_check`, which the caller has put on record. Says whether a hold that
/// nobody set, but a tag makes, had to answer for some of its data: that goes on record too.
///
/// # Errors
/// `FAILED_PRECONDITION`: a namespace has to be retained and is under no hold,
/// or nobody could say.
pub async fn check(who: &dyn Retention, tenant: OrgId, force: bool) -> Result<bool, Status> {
    let refused = |why: String| {
        Err(Status::failed_precondition(format!(
            "crypto-shred: {why}. Set a retention hold, or ask for a shred without the check, with \
             a reason"
        )))
    };
    match who.of(tenant).await {
        Ok(all) => {
            let kept = all
                .iter()
                .find(|n| !can_shred_with_compliance(n.retention_implied, n.hold_active, force));
            let by_tag = all.iter().any(|n| n.retention_implied && n.held_by_tag);
            kept.map_or(Ok(by_tag && !force), |n| {
                refused(format!(
                    "{} namespace(s) have to be retained and are under no hold, {} for one",
                    n.count, n.example
                ))
            })
        }
        Err(_) if can_shred_with_compliance(true, false, force) => Ok(false),
        Err(why) => refused(format!(
            "it is not known whether data has to be retained ({why})"
        )),
    }
}

/// What `answer` says of the tenant, where it says something. `only`: the node
/// is the only one there is to ask.
///
/// One of several that runs on its own has lost its cluster, and knows nothing.
/// A cluster that never heard of the tenant may be another tenant's cluster: a
/// tenant that stored anything has a namespace.
fn usable(answer: pb::TenantRetentionResponse, only: bool) -> Result<Vec<Alike>, String> {
    if answer.alone && !only {
        return Err("a storage node runs on its own, and is one of several here".into());
    }
    if !answer.alone && answer.namespaces.is_empty() {
        return Err("the storage cluster has no namespace of this tenant".into());
    }
    Ok(answer.namespaces)
}

/// Asks every one of `addrs` at the same time, and takes the first usable
/// answer: each is the whole one, and some nodes may be down.
async fn first_usable<F>(addrs: &[String], ask: impl Fn(String) -> F) -> Result<Vec<Alike>, String>
where
    F: std::future::Future<Output = Result<pb::TenantRetentionResponse, String>> + Send + 'static,
{
    let mut asked = tokio::task::JoinSet::new();
    for addr in addrs {
        let answer = tokio::time::timeout(ATTEMPT, ask(addr.clone()));
        let addr = addr.clone();
        asked.spawn(async move { (addr, answer.await) });
    }
    let mut last = "no storage node gave an answer".to_owned();
    while let Some(done) = asked.join_next().await {
        // The caller is a tenant: where the nodes are is for the log only.
        match done {
            Ok((addr, Ok(Ok(answer)))) => match usable(answer, addrs.len() == 1) {
                Ok(all) => return Ok(all),
                Err(why) => {
                    tracing::warn!(%addr, %why, "keyserver: no use for what a storage node says");
                    last = why;
                }
            },
            Ok((addr, Ok(Err(error)))) => {
                tracing::warn!(%addr, %error, "keyserver: a storage node does not say what is retained");
            }
            Ok((addr, Err(_))) => {
                tracing::warn!(%addr, "keyserver: a storage node does not answer in time");
            }
            Err(error) => tracing::warn!(%error, "keyserver: asking a storage node"),
        }
    }
    Err(last)
}

const ATTEMPT: Duration = Duration::from_secs(6);

/// Asks the storage nodes.
pub struct AsksStorage(pub KeyserverClientConfig);

#[tonic::async_trait]
impl Retention for AsksStorage {
    async fn of(&self, tenant: OrgId) -> Result<Vec<Alike>, String> {
        first_usable(&self.0.addrs, |addr| {
            let cfg = self.0.clone();
            async move {
                let channel = mtls_channel(&cfg, &addr, ROLE_FABRIC, ATTEMPT).await?;
                pb::storage_admin_service_client::StorageAdminServiceClient::new(channel)
                    .tenant_retention(pb::TenantRetentionRequest {
                        tenant_id: tenant.0.as_bytes().to_vec(),
                    })
                    .await
                    .map(tonic::Response::into_inner)
                    .map_err(|s| format!("{:?}: {}", s.code(), s.message()))
            }
        })
        .await
    }
}

/// A keyserver of the test and dev profiles that knows no storage node.
pub struct NobodyToAsk;

#[tonic::async_trait]
impl Retention for NobodyToAsk {
    async fn of(&self, _: OrgId) -> Result<Vec<Alike>, String> {
        Err("KISEKI_KEYSERVER_AUDIT_ADDRS names no storage node to ask".to_owned())
    }
}

/// Whom a keyserver asks that records its key operations at `storage`.
#[must_use]
pub fn asks(storage: Option<KeyserverClientConfig>) -> Arc<dyn Retention> {
    match storage {
        Some(cfg) => Arc::new(AsksStorage(cfg)),
        None => Arc::new(NobodyToAsk),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Says(Result<Vec<Alike>, String>);

    #[tonic::async_trait]
    impl Retention for Says {
        async fn of(&self, _: OrgId) -> Result<Vec<Alike>, String> {
            self.0.clone()
        }
    }

    fn alike(retention_implied: bool, hold_active: bool) -> Alike {
        Alike {
            retention_implied,
            hold_active,
            count: 2,
            example: "ns-a".into(),
            held_by_tag: false,
        }
    }

    async fn may(says: Result<Vec<Alike>, String>, force: bool) -> Result<bool, String> {
        let done = check(&Says(says), OrgId(uuid::Uuid::from_u128(7)), force).await;
        done.map_err(|s| {
            assert_eq!(s.code(), tonic::Code::FailedPrecondition);
            s.message().to_owned()
        })
    }

    #[tokio::test]
    async fn one_namespace_that_is_to_be_retained_without_a_hold_stops_the_shred() {
        let fine = vec![alike(false, false), alike(false, true), alike(true, true)];
        assert_eq!(may(Ok(fine.clone()), false).await, Ok(false));
        assert_eq!(may(Ok(vec![]), false).await, Ok(false));
        let mut one = fine;
        one.push(alike(true, false));
        let why = may(Ok(one.clone()), false).await.unwrap_err();
        assert!(
            why.contains("2 namespace(s)") && why.contains("ns-a"),
            "{why}"
        );
        assert_eq!(may(Ok(one.clone()), true).await, Ok(false));
        // The hold of a tag answers, and only for where it is.
        let by_tag = Alike {
            held_by_tag: true,
            ..alike(true, true)
        };
        assert!(may(Ok(vec![by_tag.clone(), one.pop().unwrap()]), false)
            .await
            .is_err());
        assert_eq!(may(Ok(vec![by_tag.clone()]), false).await, Ok(true));
        assert_eq!(may(Ok(vec![by_tag]), true).await, Ok(false), "nobody asked");
    }

    #[tokio::test]
    async fn without_an_answer_only_the_override_shreds() {
        let why = may(Err("n1: gone".into()), false).await.unwrap_err();
        assert!(why.contains("n1: gone"), "{why}");
        assert_eq!(may(Err("n1: gone".into()), true).await, Ok(false));
        let none = check(&*asks(None), OrgId(uuid::Uuid::from_u128(7)), false).await;
        assert!(none.is_err());
    }

    fn says(alone: bool, namespaces: Vec<Alike>) -> pb::TenantRetentionResponse {
        pb::TenantRetentionResponse { namespaces, alone }
    }

    /// Asks nodes that answer after so many milliseconds.
    async fn asked(
        nodes: Vec<(u64, Result<pb::TenantRetentionResponse, String>)>,
    ) -> Result<Vec<Alike>, String> {
        let addrs: Vec<String> = (0..nodes.len()).map(|i| i.to_string()).collect();
        let nodes = Arc::new(nodes);
        first_usable(&addrs, move |addr| {
            let nodes = Arc::clone(&nodes);
            async move {
                let (after, answer) = nodes[addr.parse::<usize>().unwrap()].clone();
                tokio::time::sleep(Duration::from_millis(after)).await;
                answer
            }
        })
        .await
    }

    /// One of three that starts with an empty disk and no peers is on its own,
    /// answers first, and knows of nothing.
    #[tokio::test(start_paused = true)]
    async fn a_node_that_lost_its_cluster_does_not_let_a_shred_through() {
        let kept = vec![alike(true, false)];
        let (lost, knows) = (Ok(says(true, vec![])), Ok(says(false, kept.clone())));
        let all = asked(vec![(1, lost.clone()), (50, knows)]).await;
        assert_eq!(all, Ok(kept));
        let down = Err("10.0.0.7:9100: refused".to_owned());
        let why = asked(vec![(1, lost.clone()), (2, down)]).await.unwrap_err();
        assert!(why.contains("on its own"), "{why}");
        // The only node of a server without a cluster.
        assert_eq!(asked(vec![(1, lost)]).await, Ok(vec![]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_cluster_that_never_heard_of_the_tenant_does_not_say_go() {
        let why = asked(vec![(1, Ok(says(false, vec![])))]).await.unwrap_err();
        assert!(why.contains("no namespace of this tenant"), "{why}");
    }

    #[tokio::test(start_paused = true)]
    async fn one_node_that_answers_is_enough_and_none_is_no_answer() {
        let fine = vec![alike(false, false)];
        let down = || (0, Err("10.0.0.7:9100: refused".to_owned()));
        let slow = || (60_000, Ok(says(false, fine.clone())));
        let up = (30, Ok(says(false, fine.clone())));
        assert_eq!(asked(vec![down(), up, slow()]).await, Ok(fine.clone()));
        let why = asked(vec![down(), slow()]).await.unwrap_err();
        assert!(!why.contains("10.0.0.7"), "a tenant reads this: {why}");
        assert!(asked(vec![]).await.is_err());
    }
}
