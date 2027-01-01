//! openraft state machine for the key manager.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::io::Cursor;
use std::sync::Arc;

use futures::TryStreamExt;
use kiseki_common::ids::OrgId;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;
use openraft::alias::{LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf};
use openraft::storage::{EntryResponder, RaftStateMachine};
use openraft::{EntryPayload, OptionalSend, RaftSnapshotBuilder};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::types::{KeyResponse, KeyTypeConfig};
use crate::break_glass::{break_glass_shred_ready, BreakGlassShred, Readiness, TenantResponse};
use crate::own_key::{self, OwnKey};
use crate::raft_store::KeyCommand;
use crate::retirement::{may_begin, Quiet, Retirement};

type C = KeyTypeConfig;

#[derive(Clone, Serialize, Deserialize)]
struct SnapshotEpoch {
    epoch: u64,
    key_material: Vec<u8>,
    is_current: bool,
    migration_complete: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct SnapshotTenant {
    tenant: uuid::Uuid,
    keks: Vec<(u64, Vec<u8>)>,
    wrapped_root: Vec<u8>,
}

#[derive(Clone, Serialize, Deserialize)]
struct KeySnapshot {
    epochs: Vec<SnapshotEpoch>,
    #[serde(default)]
    tenants: Vec<SnapshotTenant>,
    #[serde(default)]
    shredded: Vec<uuid::Uuid>,
    /// D26a break-glass requests.
    #[serde(default)]
    shred_requests: Vec<crate::break_glass::BreakGlassShred>,
    /// D26c-ii: the group's recorded deployment profile.
    #[serde(default)]
    profile: Option<String>,
    /// ADR-003 Rev 3: which epochs are being retired.
    #[serde(default)]
    retirement: Option<Retirement>,
    /// Since when nobody has anything under them.
    #[serde(default)]
    quiet: Option<Quiet>,
    /// ADR-028: tenants that take a key of their own.
    #[serde(default)]
    own_keys: Vec<(uuid::Uuid, OwnKey)>,
}

/// An epoch entry in the live state machine.
pub(crate) struct EpochEntry {
    pub key: Arc<SystemMasterKey>,
    pub is_current: bool,
    pub migration_complete: bool,
}

/// A tenant's keys in the tenant key group (GH #332): every KEK epoch,
/// newest last, and the root wrapped under the newest.
pub(crate) struct TenantEntry {
    pub keks: Vec<(u64, Zeroizing<[u8; 32]>)>,
    pub wrapped_root: Vec<u8>,
}

/// Inner state shared with `RaftKeyStore` for reads.
pub(crate) struct StateMachineInner {
    pub epochs: Vec<EpochEntry>,
    /// Tenant key group only; empty in the system group.
    pub tenants: BTreeMap<uuid::Uuid, TenantEntry>,
    /// Crypto-shredded tenant ids; never re-created.
    pub shredded: BTreeSet<uuid::Uuid>,
    /// D26a break-glass shred requests, by id; ids are assigned in apply
    /// order, one past the largest so far.
    pub shred_requests: BTreeMap<u64, crate::break_glass::BreakGlassShred>,
    /// D26c-ii: the group's deployment profile, once recorded.
    pub profile: Option<String>,
    /// ADR-003 Rev 3: which epochs are being retired, if any are.
    pub retirement: Option<Retirement>,
    /// Since when nobody has anything under them. Of the retirement above.
    pub quiet: Option<Quiet>,
    /// ADR-028: tenants that take a key of their own.
    pub own_keys: BTreeMap<uuid::Uuid, OwnKey>,
    pub last_applied_log: Option<LogIdOf<C>>,
    pub last_membership: StoredMembershipOf<C>,
}

fn key32(bytes: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut k = Zeroizing::new([0u8; 32]);
    let len = bytes.len().min(32);
    k[..len].copy_from_slice(&bytes[..len]);
    k
}

impl StateMachineInner {
    pub(crate) fn new() -> Self {
        Self {
            epochs: Vec::new(),
            tenants: BTreeMap::new(),
            shredded: BTreeSet::new(),
            shred_requests: BTreeMap::new(),
            profile: None,
            retirement: None,
            quiet: None,
            own_keys: BTreeMap::new(),
            last_applied_log: None,
            last_membership: StoredMembershipOf::<C>::default(),
        }
    }

    fn snapshot(&self) -> KeySnapshot {
        KeySnapshot {
            epochs: self
                .epochs
                .iter()
                .map(|e| SnapshotEpoch {
                    epoch: e.key.epoch.0,
                    key_material: e.key.material().to_vec(),
                    is_current: e.is_current,
                    migration_complete: e.migration_complete,
                })
                .collect(),
            tenants: self
                .tenants
                .iter()
                .map(|(t, e)| SnapshotTenant {
                    tenant: *t,
                    keks: e.keks.iter().map(|(n, k)| (*n, k.to_vec())).collect(),
                    wrapped_root: e.wrapped_root.clone(),
                })
                .collect(),
            shredded: self.shredded.iter().copied().collect(),
            shred_requests: self.shred_requests.values().cloned().collect(),
            profile: self.profile.clone(),
            retirement: self.retirement.clone(),
            quiet: self.quiet,
            own_keys: self.own_keys.clone().into_iter().collect(),
        }
    }

    /// The current system key epoch, 0 while there is none.
    fn current_epoch(&self) -> u64 {
        self.epochs
            .iter()
            .find(|e| e.is_current)
            .map_or(0, |e| e.key.epoch.0)
    }

    fn apply_command(&mut self, cmd: &KeyCommand) -> KeyResponse {
        match cmd {
            KeyCommand::CreateEpoch {
                epoch,
                key_material,
            } => {
                // The epoch exists, or is an earlier one (I-K6): nothing
                // changes, and a caller that wanted a new one must not be told
                // it has it.
                let current = self.current_epoch();
                let is_there = self.epochs.iter().any(|e| e.key.epoch == KeyEpoch(*epoch));
                if is_there || *epoch < current {
                    return KeyResponse::RotationRefused { current };
                }
                let mut material = [0u8; 32];
                let len = key_material.len().min(32);
                material[..len].copy_from_slice(&key_material[..len]);
                for entry in &mut self.epochs {
                    entry.is_current = false;
                }
                self.epochs.push(EpochEntry {
                    key: Arc::new(SystemMasterKey::new(material, KeyEpoch(*epoch))),
                    is_current: true,
                    migration_complete: false,
                });
                KeyResponse::Epoch(*epoch)
            }
            KeyCommand::RotateToEpoch { epoch } => {
                // #373 item 5: an unknown epoch changes nothing. Before,
                // every entry lost `is_current`, leaving no current epoch.
                // An earlier one does not come back (I-K6).
                let current = self.current_epoch();
                let is_there = self.epochs.iter().any(|e| e.key.epoch == KeyEpoch(*epoch));
                if !is_there || *epoch < current {
                    return KeyResponse::RotationRefused { current };
                }
                for entry in &mut self.epochs {
                    entry.is_current = entry.key.epoch == KeyEpoch(*epoch);
                }
                KeyResponse::Epoch(*epoch)
            }
            KeyCommand::MarkMigrationComplete { epoch } => {
                let mut all = self.epochs.iter_mut();
                if let Some(entry) = all.find(|e| e.key.epoch == KeyEpoch(*epoch)) {
                    entry.migration_complete = true;
                }
                KeyResponse::Ok
            }
            KeyCommand::CreateTenant {
                tenant,
                kek,
                wrapped_root,
            } => self.create_tenant(*tenant, kek, wrapped_root),
            KeyCommand::RotateTenantKek {
                tenant,
                epoch,
                kek,
                wrapped_root,
            } => {
                if self.shredded.contains(tenant) {
                    return KeyResponse::Shredded;
                }
                // #373 item 4: admit only the next epoch of a known tenant,
                // by the verified `next_rotated_epoch` (I-K6). Before, a
                // non-increasing epoch overwrote `wrapped_root`, an unknown
                // tenant was answered `Epoch`, and a rotation that lost a
                // race was answered `Epoch` although its KEK was discarded.
                let Some(entry) = self.tenants.get_mut(tenant) else {
                    return KeyResponse::RotationRefused { current: 0 };
                };
                let current = entry.keks.iter().map(|(n, _)| *n).max().unwrap_or(0);
                let next = kiseki_crypto::key_epoch_dedup_kernel::next_rotated_epoch(current);
                if next <= current || *epoch != next {
                    return KeyResponse::RotationRefused { current };
                }
                entry.keks.push((*epoch, key32(kek)));
                entry.wrapped_root.clone_from(wrapped_root);
                KeyResponse::Epoch(*epoch)
            }
            KeyCommand::ShredTenant { tenant } => {
                self.shred(*tenant);
                KeyResponse::Ok
            }
            KeyCommand::OwnKey { tenant, step } => self.own_key(*tenant, step),
            KeyCommand::ProposeTenantShred { .. }
            | KeyCommand::ProposeTenantShredUnchecked { .. }
            | KeyCommand::ApproveTenantShred { .. }
            | KeyCommand::RespondTenantShred { .. }
            | KeyCommand::ExecuteTenantShred { .. } => self.apply_break_glass(cmd),
            KeyCommand::SetGroupProfile { profile } => {
                // The first record stands.
                self.profile.get_or_insert_with(|| profile.clone());
                KeyResponse::Ok
            }
            KeyCommand::RetireEpochs(wanted) => self.retire(wanted),
            KeyCommand::CancelRetirement { id } => self.cancel(id),
            KeyCommand::StorageSaid {
                id,
                has_nothing,
                at_ms,
            } => self.hear(id, *has_nothing, *at_ms),
        }
    }

    fn create_tenant(&mut self, tenant: uuid::Uuid, kek: &[u8], root: &[u8]) -> KeyResponse {
        if self.shredded.contains(&tenant) {
            return KeyResponse::Shredded;
        }
        let own = self.own_keys.get(&tenant);
        if own.is_some_and(|own| own.is_marked && own.in_force().is_none()) {
            return KeyResponse::OwnKeyAwaited;
        }
        self.tenants.entry(tenant).or_insert_with(|| TenantEntry {
            keks: vec![(1, key32(kek))],
            wrapped_root: root.to_vec(),
        });
        KeyResponse::Epoch(1)
    }

    fn shred(&mut self, tenant: uuid::Uuid) {
        self.tenants.remove(&tenant);
        self.own_keys.remove(&tenant);
        self.shredded.insert(tenant);
    }

    /// What there is of `tenant` after `step`, or the answer to one that is not taken.
    pub(crate) fn after(
        &self,
        tenant: uuid::Uuid,
        step: &own_key::Step,
    ) -> Result<OwnKey, KeyResponse> {
        if self.shredded.contains(&tenant) {
            return Err(KeyResponse::Shredded);
        }
        if [OrgId::CLUSTER.0, OrgId::BOOTSTRAP.0].contains(&tenant) {
            let why = "the cluster's own tenants have Internal keys";
            return Err(KeyResponse::OwnKeyRefused(why.into()));
        }
        let has_keys = self.tenants.contains_key(&tenant);
        let now = self.own_keys.get(&tenant);
        own_key::after(now, step, has_keys).map_err(KeyResponse::OwnKeyRefused)
    }

    fn own_key(&mut self, tenant: uuid::Uuid, step: &own_key::Step) -> KeyResponse {
        match self.after(tenant, step) {
            Ok(own) => {
                self.own_keys.insert(tenant, own);
                KeyResponse::Ok
            }
            Err(not) => not,
        }
    }

    /// What the storage nodes say about a retirement.
    fn hear(&mut self, id: &uuid::Uuid, has_nothing: bool, at_ms: u64) -> KeyResponse {
        if self.retirement.as_ref().is_none_or(|r| r.id != *id) {
            return KeyResponse::RetirementRefused(format!("no retirement {id} goes on"));
        }
        self.quiet = Quiet::after(self.quiet, has_nothing, at_ms);
        KeyResponse::Ok
    }

    fn cancel(&mut self, id: &uuid::Uuid) -> KeyResponse {
        if self.retirement.as_ref().is_none_or(|r| r.id != *id) {
            return KeyResponse::RetirementRefused(format!("no retirement {id} goes on"));
        }
        self.retirement = None;
        self.quiet = None;
        KeyResponse::Ok
    }

    fn retire(&mut self, wanted: &Retirement) -> KeyResponse {
        let first = self.epochs.iter().map(|e| e.key.epoch.0).min();
        let (first, current) = (first.unwrap_or(0), self.current_epoch());
        match may_begin(wanted, self.retirement.as_ref(), first, current) {
            Ok(()) => {
                self.retirement = Some(wanted.clone());
                self.quiet = None;
                KeyResponse::Ok
            }
            Err(why) => KeyResponse::RetirementRefused(why),
        }
    }

    /// Record `request` under the next id.
    fn propose_shred(&mut self, mut request: BreakGlassShred) -> KeyResponse {
        if self.shredded.contains(&request.tenant) {
            return KeyResponse::Shredded;
        }
        if request.reason.trim().is_empty() {
            return KeyResponse::ShredRefused("a reason is required".into());
        }
        let id = self.shred_requests.keys().next_back().map_or(1, |k| k + 1);
        request.id = id;
        self.shred_requests.insert(id, request);
        KeyResponse::ShredProposed(id)
    }

    /// D26a: the break-glass shred commands.
    fn apply_break_glass(&mut self, cmd: &KeyCommand) -> KeyResponse {
        match cmd {
            KeyCommand::ProposeTenantShred {
                tenant,
                reason,
                proposer,
                at_ms,
                window_ms,
            }
            | KeyCommand::ProposeTenantShredUnchecked {
                tenant,
                reason,
                proposer,
                at_ms,
                window_ms,
            } => self.propose_shred(BreakGlassShred {
                id: 0,
                tenant: *tenant,
                reason: reason.clone(),
                proposer: proposer.clone(),
                proposed_at_ms: *at_ms,
                window_ms: *window_ms,
                approver: None,
                response: None,
                executed: false,
                without_hold_check: matches!(cmd, KeyCommand::ProposeTenantShredUnchecked { .. }),
            }),
            KeyCommand::ApproveTenantShred { id, approver } => {
                let Some(req) = self.shred_requests.get_mut(id) else {
                    return KeyResponse::ShredRefused(format!("no shred request {id}"));
                };
                if req.executed || req.response == Some(TenantResponse::Objected) {
                    return KeyResponse::ShredRefused(format!("shred request {id} is closed"));
                }
                if *approver == req.proposer {
                    return KeyResponse::ShredRefused(
                        "the approver must be a cluster admin other than the proposer".into(),
                    );
                }
                match &req.approver {
                    Some(a) if a != approver => KeyResponse::ShredRefused(format!(
                        "shred request {id} is already approved by {a}"
                    )),
                    _ => {
                        req.approver = Some(approver.clone());
                        KeyResponse::Ok
                    }
                }
            }
            KeyCommand::RespondTenantShred {
                id,
                tenant,
                response,
            } => {
                let Some(req) = self.shred_requests.get_mut(id) else {
                    return KeyResponse::ShredRefused(format!("no shred request {id}"));
                };
                if req.tenant != *tenant {
                    return KeyResponse::ShredRefused(format!(
                        "shred request {id} is not for this tenant"
                    ));
                }
                if req.executed {
                    return KeyResponse::ShredRefused(format!("shred request {id} is closed"));
                }
                match req.response {
                    Some(r) if r != *response => KeyResponse::ShredRefused(format!(
                        "shred request {id} is already answered: {r:?}"
                    )),
                    _ => {
                        req.response = Some(*response);
                        KeyResponse::Ok
                    }
                }
            }
            KeyCommand::ExecuteTenantShred { id, at_ms } => {
                let Some(req) = self.shred_requests.get(id) else {
                    return KeyResponse::ShredRefused(format!("no shred request {id}"));
                };
                match break_glass_shred_ready(req, *at_ms) {
                    Readiness::Ready { acknowledged } => {
                        let tenant = req.tenant;
                        if let Some(req) = self.shred_requests.get_mut(id) {
                            req.executed = true;
                        }
                        self.shred(tenant);
                        KeyResponse::ShredExecuted { acknowledged }
                    }
                    other => KeyResponse::ShredRefused(other.to_string()),
                }
            }
            _ => KeyResponse::ShredRefused("not a break-glass command".into()),
        }
    }
}

#[derive(Clone)]
pub struct KeyStateMachine {
    pub(crate) inner: Arc<tokio::sync::Mutex<StateMachineInner>>,
}

impl KeyStateMachine {
    pub(crate) fn new(inner: Arc<tokio::sync::Mutex<StateMachineInner>>) -> Self {
        Self { inner }
    }
}

impl RaftSnapshotBuilder<C> for KeyStateMachine {
    async fn build_snapshot(&mut self) -> Result<SnapshotOf<C>, io::Error> {
        let inner = self.inner.lock().await;
        let snap = inner.snapshot();
        let data = serde_json::to_vec(&snap).map_err(io::Error::other)?;
        let snapshot_id = format!(
            "snap-{}",
            inner
                .last_applied_log
                .as_ref()
                .map_or(0, openraft::LogId::index)
        );
        let meta = SnapshotMetaOf::<C> {
            last_log_id: inner.last_applied_log,
            last_membership: inner.last_membership.clone(),
            snapshot_id,
        };
        Ok(openraft::storage::Snapshot {
            meta,
            snapshot: Cursor::new(data),
        })
    }
}

impl RaftStateMachine<C> for KeyStateMachine {
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogIdOf<C>>, StoredMembershipOf<C>), io::Error> {
        let inner = self.inner.lock().await;
        Ok((inner.last_applied_log, inner.last_membership.clone()))
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), io::Error>
    where
        Strm: futures::Stream<Item = Result<EntryResponder<C>, io::Error>> + Unpin + OptionalSend,
    {
        let mut inner = self.inner.lock().await;
        while let Some((entry, responder)) = entries.try_next().await? {
            inner.last_applied_log = Some(entry.log_id);
            let response = match &entry.payload {
                EntryPayload::Blank => KeyResponse::Ok,
                EntryPayload::Normal(cmd) => inner.apply_command(cmd),
                EntryPayload::Membership(mem) => {
                    inner.last_membership =
                        openraft::StoredMembership::new(Some(entry.log_id), mem.clone());
                    KeyResponse::Ok
                }
            };
            if let Some(responder) = responder {
                responder.send(response);
            }
        }
        Ok(())
    }

    async fn begin_receiving_snapshot(
        &mut self,
    ) -> Result<<C as openraft::RaftTypeConfig>::SnapshotData, io::Error> {
        Ok(Cursor::new(Vec::new()))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMetaOf<C>,
        snapshot: <C as openraft::RaftTypeConfig>::SnapshotData,
    ) -> Result<(), io::Error> {
        let data = snapshot.into_inner();
        let snap: KeySnapshot = serde_json::from_slice(&data)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut inner = self.inner.lock().await;
        inner.epochs.clear();
        for se in &snap.epochs {
            let mut material = [0u8; 32];
            let len = se.key_material.len().min(32);
            material[..len].copy_from_slice(&se.key_material[..len]);
            inner.epochs.push(EpochEntry {
                key: Arc::new(SystemMasterKey::new(material, KeyEpoch(se.epoch))),
                is_current: se.is_current,
                migration_complete: se.migration_complete,
            });
        }
        inner.tenants = snap
            .tenants
            .iter()
            .map(|t| {
                (
                    t.tenant,
                    TenantEntry {
                        keks: t.keks.iter().map(|(n, k)| (*n, key32(k))).collect(),
                        wrapped_root: t.wrapped_root.clone(),
                    },
                )
            })
            .collect();
        inner.shredded = snap.shredded.iter().copied().collect();
        inner.shred_requests = snap
            .shred_requests
            .iter()
            .map(|r| (r.id, r.clone()))
            .collect();
        inner.profile.clone_from(&snap.profile);
        inner.retirement.clone_from(&snap.retirement);
        inner.quiet = snap.quiet;
        inner.own_keys = snap.own_keys.into_iter().collect();
        inner.last_applied_log = meta.last_log_id;
        inner.last_membership = meta.last_membership.clone();
        Ok(())
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<SnapshotOf<C>>, io::Error> {
        let inner = self.inner.lock().await;
        let Some(ref last) = inner.last_applied_log else {
            return Ok(None);
        };
        let snap = inner.snapshot();
        let data = serde_json::to_vec(&snap).map_err(io::Error::other)?;
        let meta = SnapshotMetaOf::<C> {
            last_log_id: Some(*last),
            last_membership: inner.last_membership.clone(),
            snapshot_id: format!("snap-{}", last.index()),
        };
        Ok(Some(openraft::storage::Snapshot {
            meta,
            snapshot: Cursor::new(data),
        }))
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant() -> uuid::Uuid {
        uuid::Uuid::from_u128(7)
    }

    fn rotate(epoch: u64, kek: u8) -> KeyCommand {
        KeyCommand::RotateTenantKek {
            tenant: tenant(),
            epoch,
            kek: vec![kek; 32],
            wrapped_root: vec![kek; 8],
        }
    }

    fn create() -> KeyCommand {
        KeyCommand::CreateTenant {
            tenant: tenant(),
            kek: vec![1; 32],
            wrapped_root: vec![1; 8],
        }
    }

    fn sm_with_tenant() -> StateMachineInner {
        let mut sm = StateMachineInner::new();
        let _ = sm.apply_command(&create());
        sm
    }

    /// A member that is given the state instead of the log would make whole keys for a tenant
    /// that takes its own, or hand out its halves without saying so (ADR-028).
    #[tokio::test]
    async fn a_snapshot_has_what_is_said_about_a_tenants_own_key() {
        let mut sm = StateMachineInner::new();
        let step = own_key::Step::Mark { at_ms: 1 };
        let _ = sm.apply_command(&KeyCommand::OwnKey {
            tenant: tenant(),
            step,
        });
        assert_eq!(sm.own_keys.len(), 1);
        let copy = |sm| KeyStateMachine::new(Arc::new(tokio::sync::Mutex::new(sm)));
        let taken = copy(sm).build_snapshot().await.unwrap();
        let mut other = copy(StateMachineInner::new());
        let installed = other.install_snapshot(&taken.meta, taken.snapshot);
        installed.await.unwrap();
        let made = other.inner.lock().await.apply_command(&create());
        assert!(matches!(made, KeyResponse::OwnKeyAwaited), "{made}");

        // One of an earlier version has no such field.
        let snap = serde_json::to_value(StateMachineInner::new().snapshot()).unwrap();
        let mut old = snap.as_object().unwrap().clone();
        old.remove("own_keys").unwrap();
        let old: KeySnapshot = serde_json::from_value(old.into()).unwrap();
        assert_eq!(old.own_keys, Vec::new());
    }

    /// With a tenant's keys goes what was said about its own, the wrapped share included.
    #[test]
    fn a_shred_takes_what_is_said_about_a_tenants_own_key() {
        let mut sm = StateMachineInner::new();
        let step = own_key::Step::Mark { at_ms: 1 };
        let tenant = tenant();
        let _ = sm.apply_command(&KeyCommand::OwnKey { tenant, step });
        assert_eq!(sm.own_keys.len(), 1);
        let _ = sm.apply_command(&KeyCommand::ShredTenant { tenant });
        assert_eq!(sm.own_keys, BTreeMap::new());
    }

    /// #373 item 5: rotating to an epoch that does not exist is refused
    /// and leaves the current epoch current.
    #[test]
    fn rotate_to_an_unknown_epoch_keeps_the_current_one() {
        let mut sm = StateMachineInner::new();
        let _ = sm.apply_command(&KeyCommand::CreateEpoch {
            epoch: 1,
            key_material: vec![7; 32],
        });
        assert!(matches!(
            sm.apply_command(&KeyCommand::RotateToEpoch { epoch: 9 }),
            KeyResponse::RotationRefused { current: 1 }
        ));
        let current: Vec<u64> = sm
            .epochs
            .iter()
            .filter(|e| e.is_current)
            .map(|e| e.key.epoch.0)
            .collect();
        assert_eq!(current, vec![1]);
    }

    /// ADR-003 Rev 3: the group keeps in mind what is being retired, and every
    /// epoch stays usable. A snapshot carries it.
    #[test]
    fn a_retirement_goes_on_until_it_is_cancelled() {
        let mut sm = StateMachineInner::new();
        for epoch in [1, 2, 3] {
            let _ = sm.apply_command(&KeyCommand::CreateEpoch {
                epoch,
                key_material: vec![7; 32],
            });
        }
        let up_to = |up_to: u64| Retirement {
            id: uuid::Uuid::from_u128(u128::from(up_to)),
            up_to,
            by: "CN=ops".into(),
            reason: "a laptop was lost".into(),
            at_ms: 1,
        };
        let refused = |answer| matches!(answer, KeyResponse::RetirementRefused(_));
        assert!(refused(
            sm.apply_command(&KeyCommand::RetireEpochs(up_to(3)))
        ));
        assert_eq!(sm.retirement, None);
        let answer = sm.apply_command(&KeyCommand::RetireEpochs(up_to(2)));
        assert!(matches!(answer, KeyResponse::Ok), "{answer:?}");
        assert!(refused(
            sm.apply_command(&KeyCommand::RetireEpochs(up_to(1)))
        ));
        assert_eq!(sm.snapshot().retirement, Some(up_to(2)));
        assert_eq!(sm.epochs.len(), 3, "no key is destroyed");

        let says = |of: &Retirement, has_nothing, at_ms| KeyCommand::StorageSaid {
            id: of.id,
            has_nothing,
            at_ms,
        };
        // Whoever speaks of one that is over is not heard.
        assert!(refused(sm.apply_command(&says(&up_to(1), true, 5))));
        assert_eq!(sm.quiet, None);
        for at in [5, 7] {
            let answer = sm.apply_command(&says(&up_to(2), true, at));
            assert!(matches!(answer, KeyResponse::Ok), "{answer:?}");
        }
        let quiet = Some(Quiet {
            since_ms: 5,
            last_ms: 7,
            lasted_ms: 2,
        });
        assert_eq!(sm.snapshot().quiet, quiet);

        let another = KeyCommand::CancelRetirement { id: up_to(1).id };
        assert!(refused(sm.apply_command(&another)));
        assert_eq!(sm.retirement, Some(up_to(2)));
        let this = KeyCommand::CancelRetirement { id: up_to(2).id };
        assert!(matches!(sm.apply_command(&this), KeyResponse::Ok));
        assert_eq!(sm.retirement, None);
        assert_eq!(sm.quiet, None, "the next one begins anew");
    }

    /// I-K6: a rotation goes forward. What was sealed since would have to be
    /// sealed again under the older key.
    #[test]
    fn an_earlier_epoch_does_not_become_current_again() {
        let mut sm = StateMachineInner::new();
        let create = |epoch| KeyCommand::CreateEpoch {
            epoch,
            key_material: vec![7; 32],
        };
        for epoch in [1, 2, 4] {
            let _ = sm.apply_command(&create(epoch));
        }
        assert!(matches!(
            sm.apply_command(&create(3)),
            KeyResponse::RotationRefused { current: 4 }
        ));
        assert_eq!(sm.epochs.len(), 3, "no key under an epoch that is over");
        assert!(matches!(
            sm.apply_command(&KeyCommand::RotateToEpoch { epoch: 1 }),
            KeyResponse::RotationRefused { current: 4 }
        ));
        assert_eq!(sm.current_epoch(), 4);
    }

    /// A leader that had not applied every epoch may propose one that
    /// exists. The key stays, and the caller is not told it rotated.
    #[test]
    fn creating_an_epoch_that_exists_is_refused() {
        let mut sm = StateMachineInner::new();
        let create = |n| KeyCommand::CreateEpoch {
            epoch: 1,
            key_material: vec![n; 32],
        };
        assert!(matches!(
            sm.apply_command(&create(7)),
            KeyResponse::Epoch(1)
        ));
        assert!(matches!(
            sm.apply_command(&create(8)),
            KeyResponse::RotationRefused { current: 1 }
        ));
        assert_eq!(sm.epochs.len(), 1);
        assert_eq!(sm.epochs[0].key.material(), &[7; 32]);
    }

    /// #373 item 4: only the next epoch rotates; a stale, repeated or
    /// skipping epoch, and an unknown tenant, are refused and change
    /// nothing.
    #[test]
    fn kek_rotation_admits_only_the_next_epoch_of_a_known_tenant() {
        let mut sm = sm_with_tenant();
        assert!(matches!(
            sm.apply_command(&rotate(2, 2)),
            KeyResponse::Epoch(2)
        ));

        // The loser of a race to epoch 2 must not be told it won.
        assert!(matches!(
            sm.apply_command(&rotate(2, 9)),
            KeyResponse::RotationRefused { current: 2 }
        ));
        assert!(matches!(
            sm.apply_command(&rotate(1, 9)),
            KeyResponse::RotationRefused { current: 2 }
        ));
        assert!(matches!(
            sm.apply_command(&rotate(4, 9)),
            KeyResponse::RotationRefused { current: 2 }
        ));
        let entry = sm.tenants.get(&tenant()).unwrap();
        assert_eq!(
            entry.wrapped_root,
            vec![2; 8],
            "a refused rotation changes nothing"
        );
        assert_eq!(entry.keks.len(), 2);

        let mut empty = StateMachineInner::new();
        assert!(matches!(
            empty.apply_command(&rotate(2, 2)),
            KeyResponse::RotationRefused { .. }
        ));
    }
}
