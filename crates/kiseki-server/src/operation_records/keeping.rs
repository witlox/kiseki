//! When records leave the audit log, as admins say (`I-A8`): asked of the group's leader.

use kiseki_audit::operations::group::{Ask, Link, Reply};
use kiseki_audit::operations::ledger::{
    Answer, Change, Confirmed, HeldBy, LimitsOf, PipelineOf, UpTo,
};
use kiseki_audit::operations::limits::SetLimits;
use kiseki_audit::operations::ship::NotTaken;
use kiseki_common::ids::{CompositionId, NodeId, OrgId};
use kiseki_control::operation_records::{RecordHolder, RecordLimits, RecordsKeeper};
use kiseki_proto::v1 as pb;
use pb::list_waiting_records_response::Waiting;
use pb::record_pipeline::OfNode;
use tonic::Status;
use uuid::Uuid;

/// Over the audit group at the end of this way.
pub struct Keeping<L>(pub L);

/// The keys that this node gets from the keyservers.
pub struct Destroyed(pub std::sync::Arc<kiseki_gateway::tenant_key_cache::TenantKeyCache>);

#[tonic::async_trait]
impl kiseki_control::operation_records::DestroyedKeys for Destroyed {
    async fn is_destroyed(&self, tenant: OrgId) -> Result<bool, Status> {
        use kiseki_composition::sealing::DeltaCodecError;
        match self.0.key_age(tenant).await {
            Ok(_) => Ok(false),
            Err(DeltaCodecError::TenantShredded) => Ok(true),
            Err(_) => Err(Status::unavailable(
                "no keyserver says whether the tenant's key is destroyed",
            )),
        }
    }
}

#[allow(clippy::needless_pass_by_value)]
fn unavailable(why: NotTaken) -> Status {
    Status::unavailable(why.to_string())
}

fn mixed_up() -> Status {
    Status::unavailable("the audit group answered another question")
}

#[tonic::async_trait]
impl<L: Link> RecordsKeeper for Keeping<L> {
    async fn limits(&self) -> Result<Vec<RecordLimits>, Status> {
        let reply = self.0.ask(Ask::Limits).await.map_err(unavailable)?;
        let Reply::Limits(all) = reply else {
            return Err(mixed_up());
        };
        let limits = all.into_iter().map(|(of, now)| RecordLimits {
            node: match of {
                LimitsOf::Cluster => None,
                LimitsOf::Node(node) => Some(node),
            },
            kept_ms: now.kept_ms,
            share_ppm: now.share_ppm,
            events_kept_ms: None,
        });
        let mut limits: Vec<_> = limits.collect();
        let reply = self.0.ask(Ask::EventsKept).await.map_err(unavailable)?;
        let Reply::EventsKept(events_ms) = reply else {
            return Err(mixed_up());
        };
        for cluster in limits.iter_mut().filter(|of| of.node.is_none()) {
            cluster.events_kept_ms = Some(events_ms);
        }
        Ok(limits)
    }

    async fn set_limits(&self, to: RecordLimits) -> Result<(), Status> {
        if let Some(kept_ms) = to.events_kept_ms {
            let within = "the audit log keeps its own events for 90 to 3653 days";
            let kept = done(self.0.ask(Ask::KeepEvents(kept_ms)).await)?;
            return kept.then_some(()).ok_or(Status::invalid_argument(within));
        }
        let limits = SetLimits {
            kept_ms: to.kept_ms,
            share_ppm: to.share_ppm,
        };
        if !limits.are_admitted() {
            return Err(Status::invalid_argument(
                "records are kept for a day at least, and take between 0.1% and 10% of a node",
            ));
        }
        let node = to.node.map_or(0, |node| node.0);
        let change = Change::Limits {
            of: to.node.map_or(LimitsOf::Cluster, LimitsOf::Node),
            // The leader says when.
            at_ms: 0,
            to: limits,
        };
        let unknown = format!("the audit log has heard of no node {node}");
        let set = self.change(change).await?;
        set.then_some(()).ok_or(Status::not_found(unknown))
    }

    async fn held(&self, tenant: OrgId) -> Result<pb::RecordHold, Status> {
        let reply = self.0.ask(Ask::Held(tenant)).await.map_err(unavailable)?;
        let Reply::Held(held) = reply else {
            return Err(mixed_up());
        };
        Ok(pb::RecordHold {
            by_tenant_ms: held.by_tenant_ms,
            by_cluster_ms: held.by_cluster_ms,
            from_ms: held.from_ms,
        })
    }

    async fn hold(&self, tenant: OrgId, by: RecordHolder, on: bool) -> Result<(), Status> {
        let by = match by {
            RecordHolder::Tenant => HeldBy::Tenant,
            RecordHolder::Cluster => HeldBy::Cluster,
        };
        let since_ms = on.then_some(0);
        let hold = Change::Hold {
            tenant,
            by,
            since_ms,
        };
        self.change(hold).await?.then_some(()).ok_or_else(mixed_up)
    }

    async fn pipeline(&self, tenant: OrgId) -> Result<pb::RecordPipeline, Status> {
        let now = self.seen(tenant).await?;
        let from_ms = self.held(tenant).await?.from_ms;
        let ask = Ask::Events {
            tenant,
            after: None,
            limit: 0,
        };
        let Reply::Events(events) = self.0.ask(ask).await.map_err(unavailable)? else {
            return Err(mixed_up());
        };
        let (last_ms, last_by) = now.last.map_or((0, String::new()), |l| (l.at_ms, l.by));
        let nodes = now.nodes.into_iter().map(|of| OfNode {
            node_id: of.node.0,
            confirmed_ms: of.to_ms,
        });
        Ok(pb::RecordPipeline {
            on: now.on,
            number: now.generation,
            last_ms,
            last_by,
            nodes: nodes.collect(),
            from_ms,
            events_confirmed: events.confirmed,
            events_last: events.last,
        })
    }

    async fn set_pipeline(&self, tenant: OrgId, on: bool) -> Result<(), Status> {
        let after = self.seen(tenant).await?.generation;
        let turn = Change::Pipeline { tenant, on, after };
        let meanwhile = || Status::aborted("somebody else turned the pipeline meanwhile");
        self.change(turn).await?.then_some(()).ok_or_else(meanwhile)
    }

    async fn confirm(
        &self,
        tenant: OrgId,
        fetched: Vec<pb::RecordsFetched>,
        events: Option<pb::EventsFetched>,
        by: String,
    ) -> Result<(Vec<u64>, bool), Status> {
        // Those of one pipeline count, and that is the newest: the others are over.
        let numbers = fetched.iter().map(|f| f.pipeline);
        let numbers = numbers.chain(events.iter().map(|e| e.pipeline));
        let Some(generation) = numbers.max() else {
            return Ok((Vec::new(), false));
        };
        let events = events.filter(|e| e.pipeline == generation);
        let of = fetched.iter().filter(|f| f.pipeline == generation);
        let of = of.map(|f| UpTo {
            node: NodeId(f.node_id),
            to_ms: f.to_ms,
            late: f.late,
        });
        let of = of.collect();
        // The leader says when.
        let by = Confirmed { at_ms: 0, by };
        let confirm = match events {
            Some(events) => Change::Received {
                tenant,
                generation,
                of,
                events: events.last,
                by,
            },
            None => Change::Confirm {
                tenant,
                generation,
                of,
                by,
            },
        };
        let reply = self.0.ask(Ask::Change(confirm)).await;
        match reply.map_err(unavailable)? {
            Reply::Change(Answer::Holds(nodes)) => Ok((nodes.iter().map(|n| n.0).collect(), false)),
            Reply::Change(Answer::Received { nodes, events }) => {
                Ok((nodes.iter().map(|n| n.0).collect(), events))
            }
            _ => Err(mixed_up()),
        }
    }

    async fn give_up(&self, tenant: OrgId, node: NodeId, segment: Uuid) -> Result<(), Status> {
        let change = Change::GiveUp {
            tenant,
            node,
            segment: CompositionId(segment),
            generation: self.seen(tenant).await?.generation,
        };
        let unknown = || Status::not_found("no such segment waits for a receiver at this node");
        self.change(change).await?.then_some(()).ok_or_else(unknown)
    }

    async fn waiting(&self) -> Result<Vec<Waiting>, Status> {
        let reply = self.0.ask(Ask::Waiting).await.map_err(unavailable)?;
        let Reply::Waiting(all) = reply else {
            return Err(mixed_up());
        };
        let all = all.into_iter().map(|of| Waiting {
            tenant_id: Some(pb::OrgId {
                value: of.tenant.0.to_string(),
            }),
            bytes: of.bytes,
            since_ms: of.since_ms,
        });
        Ok(all.collect())
    }
}

impl<L: Link> Keeping<L> {
    async fn seen(&self, tenant: OrgId) -> Result<PipelineOf, Status> {
        let reply = self.0.ask(Ask::Pipeline(tenant)).await;
        let Reply::Pipeline(now) = reply.map_err(unavailable)? else {
            return Err(mixed_up());
        };
        Ok(now)
    }

    /// Whether the group did it.
    async fn change(&self, change: Change) -> Result<bool, Status> {
        done(self.0.ask(Ask::Change(change)).await)
    }
}

/// Whether the group did it.
fn done(reply: Result<Reply, NotTaken>) -> Result<bool, Status> {
    match reply.map_err(|why| {
        Status::unavailable(format!("{why}; it may have taken effect all the same"))
    })? {
        Reply::Change(Answer::Done) => Ok(true),
        Reply::Change(Answer::NotNow) => Ok(false),
        _ => Err(mixed_up()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use kiseki_audit::operations::ledger::{Ledger, Room};
    use kiseki_audit::raft::{EventsTold, OpenRaftAuditStore, EVENTS_KEPT_MS};
    use tonic::Code;

    use super::*;

    /// The ledger alone.
    #[derive(Default)]
    struct Group(Mutex<Ledger>);

    impl Link for Group {
        async fn ask(&self, ask: Ask) -> Result<Reply, NotTaken> {
            let mut ledger = self.0.lock().unwrap();
            match ask {
                Ask::Change(change) => Ok(Reply::Change(ledger.apply(&change))),
                Ask::Limits => Ok(Reply::Limits(ledger.limits())),
                Ask::Held(tenant) => Ok(Reply::Held(ledger.held(tenant))),
                Ask::Pipeline(tenant) => Ok(Reply::Pipeline(ledger.pipeline(tenant))),
                Ask::Waiting => Ok(Reply::Waiting(ledger.waiting())),
                Ask::EventsKept => Ok(Reply::EventsKept(EVENTS_KEPT_MS)),
                Ask::Events { .. } => Ok(Reply::Events(EventsTold::default())),
                other => Err(NotTaken(format!("{other:?}"))),
            }
        }
    }

    const DAY: u64 = 86_400_000;

    #[tokio::test]
    async fn what_an_admin_sets_is_what_the_group_goes_by() {
        let keeping = Keeping(Group::default());
        let room = Change::Room {
            node: NodeId(3),
            at_ms: 0,
            room: Room::default(),
        };
        keeping.0.ask(Ask::Change(room)).await.unwrap();
        let of = |node: Option<u64>, days: u64, share_ppm| RecordLimits {
            node: node.map(NodeId),
            kept_ms: Some(days * DAY),
            share_ppm: Some(share_ppm),
            // Only the cluster's.
            events_kept_ms: None,
        };
        let own = RecordLimits {
            share_ppm: None,
            ..of(Some(3), 90, 0)
        };
        keeping.set_limits(own).await.unwrap();
        keeping.set_limits(of(None, 60, 20_000)).await.unwrap();
        let all = keeping.limits().await.unwrap();
        let cluster = RecordLimits {
            events_kept_ms: Some(EVENTS_KEPT_MS),
            ..of(None, 60, 20_000)
        };
        assert_eq!(all, [cluster, of(Some(3), 90, 20_000)]);
        let unknown = keeping.set_limits(of(Some(4), 90, 20_000)).await;
        assert_eq!(unknown.unwrap_err().code(), Code::NotFound);
        for wrong in [
            of(None, 0, 10_000),
            of(None, 30, 999),
            of(None, 30, 100_001),
        ] {
            let refused = keeping.set_limits(wrong).await.unwrap_err();
            assert_eq!(refused.code(), Code::InvalidArgument);
        }
        assert_eq!(keeping.limits().await.unwrap(), all);
    }

    /// The group itself, as its leader asks it.
    struct Leader(OpenRaftAuditStore);

    impl Link for Leader {
        async fn ask(&self, ask: Ask) -> Result<Reply, NotTaken> {
            let reply = self.0.ask(ask).await;
            reply.map_err(|why| NotTaken(format!("{why:?}")))
        }
    }

    #[tokio::test]
    async fn an_admin_sets_how_long_events_are_kept() {
        let nobody = std::collections::BTreeMap::new();
        let group = OpenRaftAuditStore::new(1, &nobody, None).await.unwrap();
        let keeping = Keeping(Leader(group));
        let kept = || async { keeping.limits().await.unwrap()[0].events_kept_ms };
        let set = |days: u64| {
            keeping.set_limits(RecordLimits {
                events_kept_ms: Some(days * DAY),
                ..RecordLimits::default()
            })
        };
        assert_eq!(kept().await, Some(365 * DAY));
        for days in [89, 3654] {
            assert_eq!(set(days).await.unwrap_err().code(), Code::InvalidArgument);
        }
        assert_eq!(kept().await, Some(365 * DAY));
        set(90).await.unwrap();
        assert_eq!(kept().await, Some(90 * DAY));
    }

    #[tokio::test]
    async fn a_hold_is_of_whoever_set_it() {
        let keeping = Keeping(Group::default());
        let tenant = OrgId(Uuid::from_u128(1));
        let holders = || async {
            let held = keeping.held(tenant).await.unwrap();
            (held.by_tenant_ms.is_some(), held.by_cluster_ms.is_some())
        };
        for (by, on, now) in [
            (RecordHolder::Tenant, true, (true, false)),
            (RecordHolder::Cluster, false, (true, false)),
            (RecordHolder::Cluster, true, (true, true)),
            (RecordHolder::Tenant, false, (false, true)),
        ] {
            keeping.hold(tenant, by, on).await.unwrap();
            assert_eq!(holders().await, now);
        }
    }

    /// `I-T4`: a tenant is gone if the keyservers say so, and not because they say nothing.
    #[tokio::test]
    async fn only_the_keyservers_say_that_a_tenant_is_gone() {
        use kiseki_composition::sealing::DeltaCodecError;
        use kiseki_gateway::tenant_key_cache::{
            TenantKeyCache, TenantKeyFetcher, TenantKeyMaterial,
        };
        struct Says(Mutex<Option<DeltaCodecError>>);
        #[async_trait::async_trait]
        impl TenantKeyFetcher for Says {
            async fn fetch(&self, _: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
                let says = *self.0.lock().unwrap();
                says.map_or_else(
                    || Ok(TenantKeyMaterial::new([(1, [1; 32])].into(), [2; 32]).unwrap()),
                    Err,
                )
            }
        }
        let tenant = OrgId(Uuid::from_u128(1));
        let asked = |says| async move {
            let keys = std::sync::Arc::new(Says(Mutex::new(says)));
            let minute = std::time::Duration::from_secs(60);
            let cache = TenantKeyCache::new(keys, std::sync::Arc::new(|| None), minute);
            kiseki_control::operation_records::DestroyedKeys::is_destroyed(
                &Destroyed(std::sync::Arc::new(cache)),
                tenant,
            )
            .await
            .map_err(|e| e.code())
        };
        assert_eq!(asked(None).await, Ok(false));
        assert_eq!(asked(Some(DeltaCodecError::TenantShredded)).await, Ok(true));
        let away = asked(Some(DeltaCodecError::KeyUnavailable)).await;
        assert_eq!(away, Err(Code::Unavailable));
    }

    /// What an admin sees is what the ledger has.
    #[tokio::test]
    async fn a_pipeline_is_the_groups() {
        const TENANT: OrgId = OrgId(Uuid::from_u128(7));
        let keeping = Keeping(Group::default());
        let room = Room {
            capacity: 1 << 40,
            stored_percent: 300,
        };
        let there = Change::Room {
            node: NodeId(1),
            at_ms: 0,
            room,
        };
        keeping.0.ask(Ask::Change(there)).await.unwrap();
        let fetched = |pipeline, node_id| pb::RecordsFetched {
            pipeline,
            node_id,
            to_ms: 0,
            late: 0,
        };
        let confirm = |of: Vec<_>| keeping.confirm(TENANT, of, None, "CN=r".to_owned());
        assert_eq!(confirm(vec![fetched(1, 1)]).await.unwrap().0, [0; 0]);
        for number in [1, 2] {
            keeping.set_pipeline(TENANT, true).await.unwrap();
            let now = keeping.pipeline(TENANT).await.unwrap();
            assert_eq!((now.on, now.number, now.nodes.len()), (true, number, 1));
            let all = vec![
                fetched(number - 1, 1),
                fetched(number, 1),
                fetched(number, 9),
            ];
            assert_eq!(confirm(all).await.unwrap().0, [1]);
            keeping.set_pipeline(TENANT, false).await.unwrap();
            assert!(!keeping.pipeline(TENANT).await.unwrap().on);
        }
        assert_eq!(confirm(vec![]).await.unwrap().0, [0; 0]);
        let refused = keeping.give_up(TENANT, NodeId(1), Uuid::nil()).await;
        assert_eq!(refused.unwrap_err().code(), Code::NotFound);
        assert_eq!(keeping.waiting().await.unwrap(), []);
    }
}
