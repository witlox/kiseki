//! openraft state machine for the key manager.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::io::Cursor;
use std::sync::Arc;

use futures::TryStreamExt;
use kiseki_common::ids::OrgId;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::{LockedSecret32, SystemMasterKey};
use openraft::alias::{LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf};
use openraft::storage::{EntryResponder, RaftStateMachine};
use openraft::{EntryPayload, OptionalSend, RaftSnapshotBuilder};
use zeroize::Zeroizing;

use super::slots::{Owner, Slots};
use super::types::{KeyResponse, KeyTypeConfig};
use crate::break_glass::{break_glass_shred_ready, BreakGlassShred, Readiness, TenantResponse};
use crate::own_key::{self, OwnKey};
use crate::raft_store::KeyCommand;
use crate::retirement::{may_begin, Quiet, Retirement};

type C = KeyTypeConfig;

/// An epoch entry in the live state machine.
pub(crate) struct EpochEntry {
    pub epoch: KeyEpoch,
    /// `None`: the key is destroyed, and the entry that says so comes later in the log.
    pub key: Option<Arc<SystemMasterKey>>,
    pub is_current: bool,
    pub migration_complete: bool,
}

/// A tenant's keys in the tenant key group (GH #332): every KEK epoch,
/// newest last, and the root wrapped under the newest. Those that are destroyed are `None`, and
/// the root is empty: the tenant's shred comes later in the log.
pub(crate) struct TenantEntry {
    pub keks: Vec<(u64, Option<LockedSecret32>)>,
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
    /// The last retirement whose epochs are destroyed, and up to which one they are.
    pub destroyed: Option<(uuid::Uuid, u64)>,
    /// Whose secrets are to be erased from the log, now that the state does not have them.
    pub to_erase: Vec<Owner>,
    pub last_applied_log: Option<LogIdOf<C>>,
    pub last_membership: StoredMembershipOf<C>,
}

/// A key in an entry, or `None` if it is destroyed. Who makes an entry gives 32 bytes.
fn whole(bytes: &[u8]) -> Option<Zeroizing<[u8; 32]>> {
    bytes.try_into().ok().map(Zeroizing::new)
}

fn locked(bytes: &[u8]) -> Option<LockedSecret32> {
    whole(bytes).map(|key| LockedSecret32::new(*key))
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
            destroyed: None,
            to_erase: Vec::new(),
            last_applied_log: None,
            last_membership: StoredMembershipOf::<C>::default(),
        }
    }

    /// The current system key epoch, 0 while there is none.
    fn current_epoch(&self) -> u64 {
        self.epochs
            .iter()
            .find(|e| e.is_current)
            .map_or(0, |e| e.epoch.0)
    }

    pub(crate) fn apply_command(&mut self, cmd: &KeyCommand) -> KeyResponse {
        match cmd {
            KeyCommand::CreateEpoch {
                epoch,
                key_material,
            } => {
                // The epoch exists, or is an earlier one (I-K6): nothing
                // changes, and a caller that wanted a new one must not be told
                // it has it.
                let current = self.current_epoch();
                let is_there = self.epochs.iter().any(|e| e.epoch == KeyEpoch(*epoch));
                if is_there || *epoch < current {
                    return KeyResponse::RotationRefused { current };
                }
                let epoch = KeyEpoch(*epoch);
                let key = whole(key_material).map(|key| SystemMasterKey::new(*key, epoch));
                for entry in &mut self.epochs {
                    entry.is_current = false;
                }
                self.epochs.push(EpochEntry {
                    epoch,
                    key: key.map(Arc::new),
                    is_current: true,
                    migration_complete: false,
                });
                KeyResponse::Epoch(epoch.0)
            }
            KeyCommand::RotateToEpoch { epoch } => {
                // #373 item 5: an unknown epoch changes nothing. Before,
                // every entry lost `is_current`, leaving no current epoch.
                // An earlier one does not come back (I-K6).
                let current = self.current_epoch();
                let is_there = self.epochs.iter().any(|e| e.epoch == KeyEpoch(*epoch));
                if !is_there || *epoch < current {
                    return KeyResponse::RotationRefused { current };
                }
                for entry in &mut self.epochs {
                    entry.is_current = entry.epoch == KeyEpoch(*epoch);
                }
                KeyResponse::Epoch(*epoch)
            }
            KeyCommand::MarkMigrationComplete { epoch } => {
                let mut all = self.epochs.iter_mut();
                if let Some(entry) = all.find(|e| e.epoch == KeyEpoch(*epoch)) {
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
                entry.keks.push((*epoch, locked(kek)));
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
            KeyCommand::DestroyEpochs { id, since_ms } => self.destroy(id, *since_ms),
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
            keks: vec![(1, locked(kek))],
            wrapped_root: root.to_vec(),
        });
        KeyResponse::Epoch(1)
    }

    fn shred(&mut self, tenant: uuid::Uuid) {
        self.tenants.remove(&tenant);
        self.own_keys.remove(&tenant);
        self.shredded.insert(tenant);
        self.to_erase.push(Owner::Tenant(tenant));
    }

    /// Destroy the epochs of a retirement. That every node has said that it has nothing is the
    /// leader's to know; that the group holds so still is checked here, as one of them may have
    /// said otherwise since.
    fn destroy(&mut self, id: &uuid::Uuid, since_ms: u64) -> KeyResponse {
        if let Some((_, up_to)) = self.destroyed.filter(|(done, _)| done == id) {
            return KeyResponse::EpochsDestroyed(up_to);
        }
        let Some(of) = self.retirement.as_ref().filter(|r| r.id == *id) else {
            return KeyResponse::RetirementRefused(format!("no retirement {id} goes on"));
        };
        if self.quiet.is_none_or(|quiet| quiet.since_ms != since_ms) {
            let why = "a node has found something under these epochs since";
            return KeyResponse::RetirementRefused(why.into());
        }
        let up_to = of.up_to;
        if up_to >= self.current_epoch() {
            let why = "the current epoch is one of them";
            return KeyResponse::RetirementRefused(why.into());
        }
        self.epochs.retain(|e| e.epoch.0 > up_to);
        let before = self.destroyed.map_or(0, |(_, up_to)| up_to);
        // Also those of an entry that was refused.
        self.to_erase.extend((before + 1..=up_to).map(Owner::Epoch));
        self.destroyed = Some((*id, up_to));
        self.retirement = None;
        self.quiet = None;
        KeyResponse::EpochsDestroyed(up_to)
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
        let first = self.epochs.iter().map(|e| e.epoch.0).min();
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
    /// Where the log has its secrets' keys. `None`: the log is in memory.
    slots: Option<Arc<Slots>>,
}

impl KeyStateMachine {
    pub(crate) fn new(
        inner: Arc<tokio::sync::Mutex<StateMachineInner>>,
        slots: Option<Arc<Slots>>,
    ) -> Self {
        Self { inner, slots }
    }
}

/// The groups keep their whole log (`I-K21`). A snapshot would be another copy of all keys.
fn no_snapshots() -> io::Error {
    io::Error::other("a key group makes and takes no snapshots")
}

impl RaftSnapshotBuilder<C> for KeyStateMachine {
    async fn build_snapshot(&mut self) -> Result<SnapshotOf<C>, io::Error> {
        Err(no_snapshots())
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
            // The state has let go of them. Who asked is told when the log has too.
            let to_erase = std::mem::take(&mut inner.to_erase);
            if let Some(slots) = &self.slots {
                for owner in to_erase {
                    slots.erase(owner)?;
                }
            }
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
        _: &SnapshotMetaOf<C>,
        _: <C as openraft::RaftTypeConfig>::SnapshotData,
    ) -> Result<(), io::Error> {
        Err(no_snapshots())
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<SnapshotOf<C>>, io::Error> {
        Ok(None)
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

    /// A snapshot would have all keys in it, where no slot is over them.
    #[tokio::test]
    async fn the_group_makes_and_takes_no_snapshot() {
        let inner = Arc::new(tokio::sync::Mutex::new(sm_with_tenant()));
        let mut sm = KeyStateMachine::new(inner, None);
        assert!(sm.get_current_snapshot().await.unwrap().is_none());
        assert!(sm.build_snapshot().await.is_err());
    }

    /// ADR-003, "Destroying the key": in the log of a member that has erased them already the
    /// secrets are empty. The state comes out the same but for the keys.
    #[test]
    fn a_key_that_is_gone_is_no_key_of_zeros() {
        let mut sm = StateMachineInner::new();
        for (epoch, bytes) in [(1, vec![]), (2, vec![7; 31]), (3, vec![7; 32])] {
            let _ = sm.apply_command(&KeyCommand::CreateEpoch {
                epoch,
                key_material: bytes,
            });
        }
        let has: Vec<bool> = sm.epochs.iter().map(|e| e.key.is_some()).collect();
        assert_eq!((has, sm.current_epoch()), (vec![false, false, true], 3));
        let gone = |epoch| KeyCommand::RotateTenantKek {
            tenant: tenant(),
            epoch,
            kek: vec![],
            wrapped_root: vec![],
        };
        let mut sm = sm_with_tenant();
        assert!(matches!(sm.apply_command(&gone(2)), KeyResponse::Epoch(2)));
        let keks = &sm.tenants.get(&tenant()).unwrap().keks;
        assert!(keks[0].1.is_some() && keks[1].1.is_none());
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
            .map(|e| e.epoch.0)
            .collect();
        assert_eq!(current, vec![1]);
    }

    /// ADR-003 Rev 3: the group keeps in mind what is being retired, and every
    /// epoch stays usable.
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
        assert_eq!(sm.retirement, Some(up_to(2)));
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
        assert_eq!(sm.quiet, quiet);

        let another = KeyCommand::CancelRetirement { id: up_to(1).id };
        assert!(refused(sm.apply_command(&another)));
        assert_eq!(sm.retirement, Some(up_to(2)));
        let this = KeyCommand::CancelRetirement { id: up_to(2).id };
        assert!(matches!(sm.apply_command(&this), KeyResponse::Ok));
        assert_eq!(sm.retirement, None);
        assert_eq!(sm.quiet, None, "the next one begins anew");
    }

    /// Only what is being retired is destroyed, while the group holds that nobody has anything
    /// under it, and only once.
    #[test]
    fn epochs_are_destroyed_only_when_nobody_needs_them() {
        let mut sm = StateMachineInner::new();
        for epoch in [1, 2, 4] {
            let _ = sm.apply_command(&KeyCommand::CreateEpoch {
                epoch,
                key_material: vec![7; 32],
            });
        }
        let id = uuid::Uuid::from_u128;
        let refused = |answer| matches!(answer, KeyResponse::RetirementRefused(_));
        let retire = |n, up_to| {
            KeyCommand::RetireEpochs(Retirement {
                id: id(n),
                up_to,
                by: "CN=ops".into(),
                reason: "a laptop was lost".into(),
                at_ms: 1,
            })
        };
        let says = |n, has_nothing| KeyCommand::StorageSaid {
            id: id(n),
            has_nothing,
            at_ms: 5,
        };
        let destroy_since = |n, since_ms| KeyCommand::DestroyEpochs {
            id: id(n),
            since_ms,
        };
        let destroy = |n| destroy_since(n, 5);
        assert!(refused(sm.apply_command(&destroy(1))), "no retirement");
        let _ = sm.apply_command(&retire(1, 2));
        assert!(refused(sm.apply_command(&destroy(1))), "nobody has spoken");
        let _ = sm.apply_command(&says(1, true));
        assert!(refused(sm.apply_command(&destroy(2))), "another one");
        let _ = sm.apply_command(&says(1, false));
        assert!(
            refused(sm.apply_command(&destroy(1))),
            "a node found something"
        );
        assert_eq!((sm.epochs.len(), sm.to_erase.len()), (3, 0));

        let _ = sm.apply_command(&says(1, true));
        assert!(
            refused(sm.apply_command(&destroy_since(1, 4))),
            "the days have begun anew since it was judged"
        );
        for _ in 0..2 {
            let done = sm.apply_command(&destroy(1));
            assert!(matches!(done, KeyResponse::EpochsDestroyed(2)), "{done}");
        }
        let left: Vec<u64> = sm.epochs.iter().map(|e| e.epoch.0).collect();
        assert_eq!((left, sm.current_epoch()), (vec![4], 4));
        assert_eq!((&sm.retirement, sm.quiet), (&None, None));
        assert_eq!(sm.to_erase, [1, 2].map(Owner::Epoch));

        // The next one goes on from there, past a number that no epoch got.
        assert!(refused(sm.apply_command(&retire(3, 2))), "gone already");
        let _ = sm.apply_command(&KeyCommand::CreateEpoch {
            epoch: 5,
            key_material: vec![7; 32],
        });
        let _ = sm.apply_command(&retire(3, 4));
        let _ = sm.apply_command(&says(3, true));
        sm.to_erase.clear();
        let _ = sm.apply_command(&destroy(3));
        assert_eq!(sm.to_erase, [3, 4].map(Owner::Epoch));
        assert!(
            refused(sm.apply_command(&destroy(1))),
            "only the last is known"
        );

        // Such a retirement is refused, so none should be there. If one is, the key stays.
        sm.retirement = Some(Retirement {
            id: id(4),
            up_to: 5,
            by: "CN=ops".into(),
            reason: String::new(),
            at_ms: 1,
        });
        let _ = sm.apply_command(&says(4, true));
        assert!(refused(sm.apply_command(&destroy(4))), "the current one");
        assert_eq!(sm.current_epoch(), 5);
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
        assert_eq!(sm.epochs[0].key.as_ref().unwrap().material(), &[7; 32]);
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
