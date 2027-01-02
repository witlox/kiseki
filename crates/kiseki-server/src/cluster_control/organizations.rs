//! Organizations: what a cluster admin calls a tenant, and the tags it starts with (ADR-025,
//! amendment of 2027-01-02). Nothing that a tenant does asks whether it has a record.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::tenancy::ComplianceTag;
use kiseki_composition::namespace::ComplianceTag as Kept;
use kiseki_composition::naming::NameKeySource;
use kiseki_control::organizations::{
    Listed, Organization, OrganizationName, Organizations, MAX_ORGANIZATIONS,
};
use serde::{Deserialize, Serialize};
use tonic::Status;
use uuid::Uuid;

use super::commands::ControlCommand;
use super::current::CATCH_UP_WAIT;
use super::hold_registry::ControlRaftRegistry;
use super::state_machine::{
    bootstrap_namespace, namespace_uuid, StateMachineInner, BOOTSTRAP_NAMESPACE,
};
use super::store::OpenRaftControlStore;
use super::types::ControlResponse;
use super::ControlStateMachine;

/// What the cluster keeps of one, by the tenant's id. Its tags are beside those that a version
/// without records kept, in [`super::state_machine::StalenessRules::tenant_tags`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrganizationRecord {
    /// What a cluster admin calls it.
    pub name: OrganizationName,
}

fn kept(tag: &ComplianceTag) -> Kept {
    match tag {
        ComplianceTag::Hipaa => Kept::Hipaa,
        ComplianceTag::Gdpr => Kept::Gdpr,
        ComplianceTag::RevFadp => Kept::RevFadp,
        ComplianceTag::SwissResidency => Kept::Custom("swiss-residency".to_owned()),
        ComplianceTag::Custom(name) => Kept::Custom(name.clone()),
    }
}

fn shown<'a>(tags: impl IntoIterator<Item = &'a Kept>) -> Vec<ComplianceTag> {
    let tag = |tag: &Kept| match tag {
        Kept::Hipaa => ComplianceTag::Hipaa,
        Kept::Gdpr => ComplianceTag::Gdpr,
        Kept::RevFadp => ComplianceTag::RevFadp,
        Kept::Custom(name) if name == "swiss-residency" => ComplianceTag::SwissResidency,
        Kept::Custom(name) => ComplianceTag::Custom(name.clone()),
    };
    tags.into_iter().map(tag).collect()
}

impl StateMachineInner {
    /// The record and its tags at once, so that there is never one without the other.
    pub(super) fn create_organization(
        &mut self,
        tenant: OrgId,
        name: &OrganizationName,
        tags: &[Kept],
    ) -> ControlResponse {
        let refused = |reason: String| ControlResponse::AccessRejected { reason };
        if tenant == OrgId::CLUSTER || tenant.0.is_nil() || tenant == BOOTSTRAP_NAMESPACE.1 {
            return refused("the cluster uses this id itself".into());
        }
        if let Some(why) = name.problem() {
            return refused(why.into());
        }
        match self.organizations.get(&tenant.0) {
            Some(there) if there.name == *name => return ControlResponse::Applied,
            Some(_) => return refused("the tenant has another name already".into()),
            None => {}
        }
        if self.organizations.values().any(|there| there.name == *name) {
            return ControlResponse::OrganizationExists;
        }
        if self.organizations.len() >= MAX_ORGANIZATIONS {
            return refused(format!(
                "the cluster keeps {MAX_ORGANIZATIONS} organizations at most; a tenant needs no \
                 record to work"
            ));
        }
        let record = OrganizationRecord { name: name.clone() };
        self.organizations.insert(tenant.0, record);
        if !tags.is_empty() {
            let kept = self.staleness.tenant_tags.entry(tenant.0).or_default();
            kept.extend(tags.iter().cloned());
        }
        ControlResponse::Applied
    }

    fn organization(&self, tenant: Uuid) -> Option<Organization> {
        let record = self.organizations.get(&tenant);
        let tags = self.staleness.tenant_tags.get(&tenant);
        let tags = shown(tags.into_iter().flatten());
        (record.is_some() || !tags.is_empty()).then(|| Organization {
            tenant: OrgId(tenant),
            name: record.map(|record| record.name.clone()),
            tags,
        })
    }
}

impl ControlStateMachine {
    /// Each tenant that has a record or tags, by id.
    pub(crate) async fn organizations(&self) -> Vec<Organization> {
        let inner = self.inner.read().await;
        let tagged = inner.staleness.tenant_tags.keys();
        let ids: BTreeSet<_> = inner.organizations.keys().chain(tagged).collect();
        let all = ids.into_iter().filter_map(|id| inner.organization(*id));
        all.collect()
    }

    /// What there is of `tenant`.
    pub(crate) async fn organization(&self, tenant: OrgId) -> Option<Organization> {
        self.inner.read().await.organization(tenant.0)
    }

    /// The namespaces of `tenant` after `after`, by id.
    async fn listed(&self, tenant: OrgId, after: Option<NamespaceId>) -> Vec<Listed> {
        let inner = self.inner.read().await;
        let made = inner.namespaces.iter();
        let made = made.filter(|(_, n)| n.tenant_id == tenant);
        let made = made.map(|(named, n)| Listed {
            id: NamespaceId(namespace_uuid(named)),
            shards: u32::try_from(n.shards.len()).unwrap_or(u32::MAX),
            tags: shown(&n.fidelity.compliance_tags),
        });
        let mut all: Vec<_> = made.collect();
        // It has no map, and one shard.
        if tenant == BOOTSTRAP_NAMESPACE.1 {
            all.push(Listed {
                id: bootstrap_namespace(),
                shards: 1,
                tags: Vec::new(),
            });
        }
        all.retain(|n| after.is_none_or(|after| n.id.0 > after.0));
        all.sort_by_key(|n| n.id.0);
        all
    }
}

/// [`Organizations`] over this node's control-plane Raft.
pub(crate) struct OrganizationsAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) store: Arc<OpenRaftControlStore>,
    /// For the names of namespaces.
    pub(crate) keys: Arc<dyn NameKeySource>,
}

impl OrganizationsAdmin {
    /// This node's copy, with all that was committed when this was called.
    async fn current(&self) -> Result<ControlStateMachine, Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        Ok(self.store.state())
    }
}

#[tonic::async_trait]
impl Organizations for OrganizationsAdmin {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn create(
        &self,
        tenant: OrgId,
        name: OrganizationName,
        tags: Vec<ComplianceTag>,
    ) -> Result<(), Status> {
        let cmd = ControlCommand::CreateOrganization {
            tenant_id: tenant,
            name,
            tags: tags.iter().map(kept).collect(),
        };
        self.registry.at_leader("CreateOrganization", cmd).await
    }

    async fn list(&self) -> Result<Vec<Organization>, Status> {
        Ok(self.current().await?.organizations().await)
    }

    async fn get(&self, tenant: OrgId) -> Result<Option<Organization>, Status> {
        Ok(self.current().await?.organization(tenant).await)
    }

    async fn namespaces(
        &self,
        tenant: OrgId,
        after: Option<NamespaceId>,
    ) -> Result<Vec<Listed>, Status> {
        Ok(self.current().await?.listed(tenant, after).await)
    }

    async fn names(&self, tenant: OrgId) -> HashMap<NamespaceId, String> {
        let sealed = self.store.state().namespace_names(tenant).await;
        if sealed.is_empty() {
            return HashMap::new();
        }
        let key = match self.keys.name_key(tenant).await {
            Ok(key) => key,
            Err(e) => {
                tracing::warn!(tenant = %tenant.0, error = %e, "its namespaces are listed without names");
                return HashMap::new();
            }
        };
        let open = sealed.into_iter().filter_map(|(id, name, _)| {
            let name = name.open_name(id, key.as_ref());
            let name = name.inspect_err(|e| {
                tracing::warn!(tenant = %tenant.0, namespace = %id.0, error = %e, "a name cannot be read");
            });
            Some((id, name.ok()?))
        });
        open.collect()
    }
}

#[cfg(test)]
mod tests {
    use kiseki_common::ids::{NodeId, ShardId};
    use kiseki_composition::rights::SealedRecord;
    use openraft::storage::RaftStateMachine as _;
    use openraft::RaftSnapshotBuilder as _;
    use tonic::Code;

    use super::super::access_keys::tests::{access_keys_from, Roots, OTHER, TENANT};
    use super::super::commands::{NamespaceFidelity, ShardRecord};
    use super::*;
    use crate::cluster_control::state_machine::ControlSnapshot;

    const NAME: &str = "marker-name";

    fn make(n: u128, name: &str, tags: &[Kept]) -> ControlCommand {
        ControlCommand::CreateOrganization {
            tenant_id: OrgId(Uuid::from_u128(n)),
            name: OrganizationName::new(name.into()),
            tags: tags.to_vec(),
        }
    }

    fn of(n: u128, name: Option<&str>, tags: Vec<ComplianceTag>) -> Organization {
        Organization {
            tenant: OrgId(Uuid::from_u128(n)),
            name: name.map(|name| OrganizationName::new(name.into())),
            tags,
        }
    }

    async fn applied(sm: &ControlStateMachine, cmd: &ControlCommand) {
        let done = sm.apply_for_tests(cmd).await;
        let refused = matches!(
            done,
            ControlResponse::AccessRejected { .. } | ControlResponse::OrganizationExists
        );
        assert!(!refused, "{cmd}: {done}");
    }

    async fn image(sm: &ControlStateMachine) -> String {
        serde_json::to_string(&sm.snapshot().await).unwrap()
    }

    /// `I-K9`: one entry makes it with its tags, and the same entry again changes nothing. A tenant
    /// that has tags from before has them still, and whoever has only tags is there too.
    #[tokio::test]
    async fn it_is_there_with_its_tags_at_once() {
        let sm = ControlStateMachine::new();
        let before = image(&sm).await;
        // Until the first is made a node of the version before can read the snapshots.
        assert!(!before.contains("organizations"), "{before}");
        for tenant_id in [TENANT, OTHER] {
            let tags = vec![Kept::Gdpr];
            applied(&sm, &ControlCommand::RecordTenantTags { tenant_id, tags }).await;
        }
        let swiss = kept(&ComplianceTag::SwissResidency);
        let (seven, nine) = (
            make(7, NAME, &[Kept::Hipaa, swiss]),
            make(9, "no tags", &[]),
        );
        for cmd in [&seven, &nine, &seven] {
            applied(&sm, cmd).await;
        }
        let tags = vec![
            ComplianceTag::Hipaa,
            ComplianceTag::Gdpr,
            ComplianceTag::SwissResidency,
        ];
        let all = [
            of(7, Some(NAME), tags),
            of(8, None, vec![ComplianceTag::Gdpr]),
            of(9, Some("no tags"), vec![]),
        ];
        assert_eq!(sm.organizations().await, all);
        for (n, want) in [(7, Some(&all[0])), (8, Some(&all[1])), (77, None)] {
            let got = sm.organization(OrgId(Uuid::from_u128(n))).await;
            assert_eq!(got.as_ref(), want, "{n}");
        }
        // They apply, and do not only stand there.
        let any = NamespaceId(Uuid::from_u128(60));
        assert!(sm.is_held(TENANT, any).await);
        assert!(!sm.is_held(OTHER, any).await);
    }

    /// `I-K5`: each of these tags keeps the tenant's key from a shred that says nothing of it, and
    /// is shown as what it is.
    #[tokio::test]
    async fn each_tag_that_is_given_implies_retention() {
        for tag in [
            ComplianceTag::Hipaa,
            ComplianceTag::Gdpr,
            ComplianceTag::RevFadp,
        ] {
            let sm = ControlStateMachine::new();
            let without_tags = ControlCommand::CreateNamespace {
                namespace_id: Uuid::from_u128(60).to_string(),
                tenant_id: TENANT,
                shards: Vec::new(),
                fidelity: NamespaceFidelity::default(),
            };
            applied(&sm, &without_tags).await;
            let implied = || async {
                let by = sm.retention_of(TENANT).await;
                by.iter().any(|n| n.retention_implied)
            };
            assert!(!implied().await);
            applied(&sm, &make(7, NAME, &[kept(&tag)])).await;
            assert!(implied().await, "{tag:?}");
            let shown = sm.organization(TENANT).await.unwrap().tags;
            assert_eq!(shown, std::slice::from_ref(&tag));
        }
    }

    /// What is refused changes nothing, and that is the tags too. No refusal says a name, nor
    /// whose it is.
    #[tokio::test]
    async fn what_is_refused_changes_nothing() {
        let sm = ControlStateMachine::new();
        applied(&sm, &make(7, NAME, &[])).await;
        let before = image(&sm).await;
        let hipaa = &[Kept::Hipaa][..];
        for (cmd, taken) in [
            (make(u128::MAX, "marker", hipaa), false),
            (make(0, "marker", hipaa), false),
            (make(1, "marker", hipaa), false),
            (make(8, " marker", hipaa), false),
            (make(8, "", hipaa), false),
            (make(7, "marker", hipaa), false),
            (make(8, NAME, hipaa), true),
        ] {
            let answer = sm.apply_for_tests(&cmd).await;
            let as_taken = answer == ControlResponse::OrganizationExists;
            let refused = matches!(answer, ControlResponse::AccessRejected { .. });
            assert_eq!((as_taken, refused), (taken, !taken), "{cmd}: {answer}");
            assert!(!answer.to_string().contains("marker"), "{answer}");
            assert!(!answer.to_string().contains(&TENANT.0.to_string()));
            assert_eq!(image(&sm).await, before, "{cmd}");
        }
        // Names are compared as they were typed.
        applied(&sm, &make(8, "Marker-name", &[])).await;
    }

    /// Two copies agree which was the last one that there was room for. The tags of others take
    /// no room.
    #[tokio::test]
    async fn there_is_room_for_so_many() {
        let (one, two) = (ControlStateMachine::new(), ControlStateMachine::new());
        for sm in [&one, &two] {
            let tags = vec![Kept::Gdpr];
            let tenant_id = OTHER;
            applied(sm, &ControlCommand::RecordTenantTags { tenant_id, tags }).await;
            for n in 0..MAX_ORGANIZATIONS as u128 {
                applied(sm, &make(100 + n, &format!("n{n}"), &[])).await;
            }
            let more = make(99, "one more", &[Kept::Hipaa]);
            let refused = sm.apply_for_tests(&more).await;
            let ControlResponse::AccessRejected { reason } = refused else {
                panic!("{refused}");
            };
            assert!(reason.contains("needs no record to work"), "{reason}");
            assert_eq!(sm.organization(OrgId(Uuid::from_u128(99))).await, None);
            // Once more what is there is no new one.
            applied(sm, &make(100, "n0", &[])).await;
        }
        assert_eq!(one.snapshot().await, two.snapshot().await);
    }

    #[tokio::test]
    async fn they_are_in_a_snapshot() {
        let mut sm = ControlStateMachine::new();
        applied(&sm, &make(7, NAME, &[Kept::Hipaa])).await;
        let taken = sm.build_snapshot().await.unwrap();
        let mut other = ControlStateMachine::new();
        let installed = other.install_snapshot(&taken.meta, taken.snapshot).await;
        installed.expect("installed");
        let want = [of(7, Some(NAME), vec![ComplianceTag::Hipaa])];
        assert_eq!(other.organizations().await, want);
        assert_eq!(other.snapshot().await, sm.snapshot().await);
        let text = image(&other).await;
        let parsed: ControlSnapshot = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, sm.snapshot().await);
    }

    /// Logs and errors have the id only.
    #[test]
    fn a_command_is_shown_without_the_name() {
        let cmd = make(7, NAME, &[Kept::Hipaa]);
        let (said, debugged) = (cmd.to_string(), format!("{cmd:?}"));
        assert!(!debugged.contains(NAME), "{debugged}");
        let want = format!("CreateOrganization(org={}, tags=1)", TENANT.0);
        assert_eq!(said, want);
    }

    fn namespace(named: &str, tenant_id: OrgId, name: Option<&str>) -> ControlCommand {
        let fidelity = NamespaceFidelity {
            compliance_tags: vec![Kept::Gdpr],
            ..NamespaceFidelity::default()
        };
        let range = |n: u8| ShardRecord {
            shard_id: ShardId(Uuid::from_u128(n.into())),
            range_start: [n << 7; 32],
            range_end: [0x7f | (n << 7); 32],
            leader_node: NodeId(1),
            members: Vec::new(),
        };
        let (namespace_id, shards) = (named.to_owned(), vec![range(0), range(1)]);
        let Some(name) = name else {
            return ControlCommand::CreateNamespace {
                namespace_id,
                tenant_id,
                shards,
                fidelity,
            };
        };
        let keks = std::collections::BTreeMap::from([(1, [1; 32])]);
        let key = kiseki_gateway::tenant_key_cache::TenantKeyMaterial::new(keks, [2; 32]);
        let (id, change) = (NamespaceId(namespace_uuid(named)), Uuid::from_u128(1));
        let name = SealedRecord::of_name(id, name, change, &key.unwrap()).unwrap();
        ControlCommand::MakeNamespace {
            namespace_id,
            tenant_id,
            shards,
            fidelity,
            rights: None,
            name: Some(name),
        }
    }

    /// Over a real group of one: it is made there and read there, and the namespaces of a tenant
    /// are all that it has and no others, whether the map calls them by their id or their bucket.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tenant_and_its_namespaces_are_read_from_the_log() {
        let roots = Arc::new(Roots::default());
        let made = access_keys_from(Arc::clone(&roots)).await;
        let admin = OrganizationsAdmin {
            registry: made.registry,
            store: made.store,
            keys: made.tenant_keys,
        };
        admin.ready().await.expect("the only node leads");
        let (name, tags) = (OrganizationName::new(NAME.into()), ComplianceTag::Gdpr);
        let create = |tenant| admin.create(tenant, name.clone(), vec![tags.clone()]);
        create(TENANT).await.expect("made");
        let taken = create(OTHER).await.unwrap_err();
        assert_eq!(taken.code(), Code::AlreadyExists);
        assert!(!taken.message().contains(NAME), "{taken}");
        let want = of(7, Some(NAME), vec![ComplianceTag::Gdpr]);
        assert_eq!(admin.list().await.unwrap(), std::slice::from_ref(&want));
        assert_eq!(admin.get(TENANT).await.unwrap(), Some(want));
        assert_eq!(admin.get(OTHER).await.unwrap(), None);

        let by_id = Uuid::from_u128(60);
        for cmd in [
            namespace(&by_id.to_string(), TENANT, Some("trials")),
            namespace("a-bucket", TENANT, None),
            namespace("theirs", OTHER, None),
        ] {
            applied(&admin.store.state(), &cmd).await;
        }
        let bucket = NamespaceId::named("a-bucket");
        let all = admin.namespaces(TENANT, None).await.unwrap();
        let mut want = [NamespaceId(by_id), bucket];
        want.sort_by_key(|id| id.0);
        assert_eq!(all.iter().map(|n| n.id).collect::<Vec<_>>(), want);
        let as_kept = |n: &Listed| (n.shards, &n.tags[..]) == (2, &[ComplianceTag::Gdpr]);
        assert!(all.iter().all(as_kept), "{all:?}");
        let rest = admin.namespaces(TENANT, Some(want[0])).await.unwrap();
        assert_eq!(rest, all[1..]);
        let theirs = admin.namespaces(OTHER, None).await.unwrap();
        assert_eq!(theirs.len(), 1);
        let first = admin.namespaces(BOOTSTRAP_NAMESPACE.1, None).await.unwrap();
        let first: Vec<_> = first.iter().map(|n| (n.id, n.shards)).collect();
        assert_eq!(first, [(bootstrap_namespace(), 1)]);

        let names = HashMap::from([(NamespaceId(by_id), "trials".to_owned())]);
        assert_eq!(admin.names(TENANT).await, names);
        assert_eq!(admin.names(OTHER).await, HashMap::new());

        // A copy that may be old answers nothing at all.
        admin.store.raft().shutdown().await.expect("shut down");
        let answers = [
            admin.list().await.err(),
            admin.get(TENANT).await.err(),
            admin.namespaces(TENANT, None).await.err(),
        ];
        for refused in answers {
            assert_eq!(refused.expect("refused").code(), Code::Unavailable);
        }
    }

    /// A name that cannot be read is left out. The namespace is there without it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_that_cannot_be_read_is_left_out() {
        let roots = Arc::new(Roots::default());
        let made = access_keys_from(Arc::clone(&roots)).await;
        let admin = OrganizationsAdmin {
            registry: made.registry,
            store: made.store,
            keys: made.tenant_keys,
        };
        let id = Uuid::from_u128(60).to_string();
        let cmd = namespace(&id, TENANT, Some("trials"));
        applied(&admin.store.state(), &cmd).await;
        let shredded = std::sync::atomic::Ordering::SeqCst;
        roots.shredded.store(true, shredded);
        assert_eq!(admin.names(TENANT).await, HashMap::new());
        assert_eq!(admin.namespaces(TENANT, None).await.unwrap().len(), 1);
    }
}
