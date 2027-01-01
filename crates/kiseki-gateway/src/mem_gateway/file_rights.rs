//! The rights list, mode, owner and group of what is there (ADR-059 D5, `I-Acc7`): whoever
//! has the right to change them, does so by an entry of the log.

use std::sync::Arc;
use std::time::Instant;

use tokio::sync::OwnedSemaphorePermit;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::rights::view::{
    made_with, mode as mode_of, owner, with_group, with_mode, with_owner, View,
};
use kiseki_common::rights::{named_fault, Entry, Requester, Source, Who};
use kiseki_composition::hydration_signal::Outcome;
use kiseki_composition::node::NamedChange;
use kiseki_composition::rights::{JudgedBy, RightsNote, SealedRights, StoredList};
use kiseki_control::control_audit::{
    place_among, AuditPhase, ControlAuditAction, ControlAuditRecorder, FileRightsChange,
    GATEWAY_ACTOR,
};

use super::asked::heard;
use super::judge::{Judge, Verdict, Wants};
use super::rights::{in_the_records, RightsSource};
use super::{
    gateway_read_retry_budget, name_error, outcome_unknown, InMemoryGateway, OUTCOME_WAIT,
};
use crate::error::GatewayError;
use crate::logged_change::{Became, LoggedChange};
use crate::ops::{no_lists, FileList, FileRef, NewRights, RightsChange, Sends};
use crate::recording;

/// How many of these changes a tenant may have in progress on a node. Each has two records
/// in the audit log, which all tenants share.
const PLACES: usize = 16;

/// The outcome of a change that is on record as asked for.
struct OnRecord {
    recorder: Arc<dyn ControlAuditRecorder>,
    action: ControlAuditAction,
    /// Kept until the outcome is on record. `None` then.
    place: Option<OwnedSemaphorePermit>,
}

impl OnRecord {
    async fn ended<T>(mut self, outcome: Result<T, GatewayError>) -> Result<T, GatewayError> {
        let phase = match &outcome {
            Ok(_) => AuditPhase::Applied,
            // What an error says may be about a name.
            // These say that it was not made. The others can come after it was sent.
            Err(
                GatewayError::AccessDenied
                | GatewayError::NotFound(_)
                | GatewayError::RightsChanged
                | GatewayError::RightsListFull
                | GatewayError::InvalidArgument(_)
                | GatewayError::OperationNotSupported(_),
            ) => AuditPhase::Refused("not done".into()),
            Err(_) => unconfirmed(),
        };
        let told = self
            .recorder
            .commit(GATEWAY_ACTOR, &self.action, &phase)
            .await;
        self.place = None;
        if let Err(e) = told {
            tracing::warn!(error = %e, "audit: the outcome of a change of rights is not on record");
        }
        outcome
    }
}

fn unconfirmed() -> AuditPhase {
    AuditPhase::Refused("not confirmed; it may still take effect".into())
}

/// The request was given up. The change may be in the log.
impl Drop for OnRecord {
    fn drop(&mut self) {
        let Some(place) = self.place.take() else {
            return;
        };
        let (recorder, action) = (Arc::clone(&self.recorder), self.action.clone());
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            let phase = unconfirmed();
            let _ = recorder.commit(GATEWAY_ACTOR, &action, &phase).await;
            drop(place);
        });
    }
}

/// Which request a change is of. Each time it is sent it has another id, as the log takes
/// one only once, and each of them begins with this. So the request that is sent again, by
/// this node or by a client that had no answer, finds that its change was made, also if
/// whoever asked may not change the thing any more: they have given it away.
#[derive(Clone, Copy)]
struct OfRequest([u8; 8]);

impl OfRequest {
    /// `request` is what its client calls it.
    fn new(request: Option<[u8; 8]>) -> Self {
        let random = || {
            let mut own = [0; 8];
            own.copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[..8]);
            own
        };
        Self(request.unwrap_or_else(random))
    }

    fn change(self) -> uuid::Uuid {
        let mut id = uuid::Uuid::new_v4().into_bytes();
        id[..8].copy_from_slice(&self.0);
        uuid::Uuid::from_bytes(id)
    }

    fn made(self, set_by: Option<uuid::Uuid>) -> bool {
        set_by.is_some_and(|id| id.as_bytes()[..8] == self.0)
    }
}

/// What a change of a thing's rights is made from.
struct Found {
    directory: bool,
    list: Vec<Entry>,
    /// Whether this server keeps lists.
    kept: bool,
    /// Its row. The root of a namespace has none.
    row: Option<Row>,
}

struct Row {
    file: CompositionId,
    name: String,
    /// Which change set the list.
    set_by: Option<uuid::Uuid>,
    object: kiseki_composition::Composition,
    judged_by: JudgedBy,
}

impl Found {
    /// The list that `who` makes of it. `None`: it stays as it is.
    fn becomes(
        &self,
        who: &Requester,
        new: &NewRights,
    ) -> Result<Option<Vec<Entry>>, GatewayError> {
        let (old, directory) = (&self.list, self.directory);
        let list = match new {
            NewRights::List { list, .. } => list.clone(),
            NewRights::Mode(mode) => {
                let mode = mode & 0o777;
                let owned = owner(old).is_some();
                // The tenant's admin changes rights by office, and gets none by that
                // (`I-Acc10`).
                let owner = who.maker().filter(|_| !owned);
                let stays = !self.kept || self.row.is_none() || (!owned && owner.is_none());
                // Programs set the mode that is there already.
                if stays && mode_of(old, directory) == mode {
                    return Ok(None);
                }
                // Whoever may change it and is somebody becomes the owner that a mode
                // needs. Without one it would shut everybody out.
                match owner {
                    Some(owner) => {
                        let list = with_owner(old, owner, directory).ok_or_else(denied)?;
                        with_mode(&list, mode, directory)
                    }
                    None if owned => with_mode(old, mode, directory),
                    None => return Err(no_owner()),
                }
            }
            NewRights::Created(mode) => {
                let view = View::of(old, directory);
                let theirs = who.maker().is_some() && view.is_owner(who);
                if !theirs || !self.kept || self.row.is_none() {
                    return Ok(None);
                }
                made_with(old, mode & 0o777, directory)
            }
            NewRights::Owner(owner) => with_owner(old, owner, directory).ok_or_else(denied)?,
            NewRights::Group { issuer, name } => {
                with_group(old, issuer, name, directory).ok_or_else(denied)?
            }
        };
        if list == *old && !matches!(new, NewRights::List { .. }) {
            return Ok(None);
        }
        if let Some(why) = list.iter().find_map(|entry| named_fault(&entry.who)) {
            return Err(GatewayError::InvalidArgument(why.into()));
        }
        Ok(Some(list))
    }

    fn row(self) -> Result<Row, GatewayError> {
        if !self.kept {
            return Err(no_lists());
        }
        self.row.ok_or_else(|| {
            let why = "the list of a bucket is changed with `kiseki-admin rights set`";
            GatewayError::OperationNotSupported(why.into())
        })
    }
}

fn denied() -> GatewayError {
    let why = "its rights list denies them something: change that first";
    GatewayError::InvalidArgument(why.into())
}

fn no_owner() -> GatewayError {
    let why = "it has no owner, and who asks cannot become it: set its rights list or its owner";
    GatewayError::OperationNotSupported(why.into())
}

impl InMemoryGateway {
    /// Attach the audit log that has every change of rights before it is made (`I-A7`).
    /// Without it none is.
    pub fn set_rights_records(&self, records: Arc<dyn ControlAuditRecorder>) {
        let _ = self.rights_records.set(records);
    }

    /// [`GatewayOps::file_list`](crate::ops::GatewayOps::file_list).
    pub(super) async fn list_of_file(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        which: FileRef<'_>,
    ) -> Result<Option<FileList>, GatewayError> {
        // Whoever has just changed it, on whatever node, sees that.
        if !self.await_floor_of_now(namespace).await? {
            return Ok(None);
        }
        let counts = self.what_counts(who.tenant(), namespace).await?;
        let counts = counts.ok_or_else(no_lists)?;
        let until = Instant::now() + gateway_read_retry_budget();
        let Some(look) = self.look_at(&counts, which, until).await? else {
            return Ok(None);
        };
        let judge = Judge::new(who, &counts.now.rights, &look);
        match heard(&counts, look.there.as_ref(), judge.says(Wants::SeeRights)) {
            Verdict::Yes => {}
            Verdict::Refused => return Err(GatewayError::AccessDenied),
            Verdict::NotThere => return Ok(None),
        }
        let there = look.there.as_ref();
        Ok(judge.list().map(|list| FileList {
            list: list.to_vec(),
            change: there.and_then(|t| t.object.node.rights.as_ref().map(SealedRights::set_by)),
            directory: judge.is_directory(),
        }))
    }

    /// What `who` may change the rights of.
    async fn whose_rights(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        which: FileRef<'_>,
    ) -> Result<Found, GatewayError> {
        let allowed = self.may_change(who, namespace, which, Wants::ChangeRights);
        let allowed = allowed.await?.ok_or_else(no_lists)?;
        let now = &allowed.counts.now;
        let judge = Judge::new(who, &now.rights, &allowed.look);
        let (list, directory) = (judge.list().unwrap_or_default(), judge.is_directory());
        let row = match &allowed.look.there {
            None => None,
            Some(there) => Some(Row {
                file: there.file,
                name: allowed.look.name.clone(),
                set_by: there.object.node.rights.as_ref().map(SealedRights::set_by),
                object: there.object.clone(),
                judged_by: self.positions(&allowed, directory)?,
            }),
        };
        Ok(Found {
            directory,
            list: list.to_vec(),
            kept: now.source != Source::OneNode,
            row,
        })
    }

    /// [`GatewayOps::change_file_rights`](crate::ops::GatewayOps::change_file_rights).
    pub(super) async fn set_file_rights(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        which: FileRef<'_>,
        new: NewRights,
        request: Option<[u8; 8]>,
    ) -> Result<RightsChange, GatewayError> {
        self.writable(namespace)?;
        // As a rename: what was acknowledged before this is in the log before it.
        self.await_delete_floor(namespace).await?;
        let of = OfRequest::new(request);
        let found = match self.not_made_yet(who, namespace, which, of).await? {
            Ok(found) => found,
            Err(made) => return Ok(made),
        };
        let Some(list) = found.becomes(who, &new)? else {
            return Ok(RightsChange::Made);
        };
        let what = match new {
            NewRights::List { .. } => FileRightsChange::List,
            NewRights::Mode(_) | NewRights::Created(_) => FileRightsChange::Mode,
            NewRights::Owner(_) => FileRightsChange::Owner,
            NewRights::Group { .. } => FileRightsChange::Group,
        };
        // An entry that stays may name somebody as they were once called. A mode, an owner
        // or a group makes others of those who are named there.
        let is_new = |new: &&Entry| {
            let mut old = found.list.iter();
            match &what {
                FileRightsChange::List => !found.list.contains(new),
                _ => !old.any(|old| old.who == new.who),
            }
        };
        let new_ones = list.iter().filter(is_new).map(|entry| &entry.who);
        self.name_somebody(who.tenant(), new_ones).await?;
        let directory = found.directory;
        let row = found.row()?;
        // As every change it is on record before it happens (D10).
        let on_record = self.put_on_record(who, namespace, row.file, what);
        let record = on_record.await?;
        let done = self
            .change_list_of(who, namespace, (row, list, directory), &new, of)
            .await;
        if done.is_ok() {
            recording::took_effect();
        }
        record.ended(done).await
    }

    /// Refuses `whom` if one of them is somebody as their provider never names them
    /// (ADR-059 D3, step 9): who denies `Alice` something means `alice`.
    async fn name_somebody(
        &self,
        tenant: OrgId,
        whom: impl Iterator<Item = &Who>,
    ) -> Result<(), GatewayError> {
        let source = self.rights_source.read();
        let source: Option<Arc<dyn RightsSource>> =
            source.lock_or_die("mem_gateway.rights_source").clone();
        let Some(source) = source else {
            return Ok(());
        };
        for who in whom.filter(|who| matches!(who, Who::Identity { .. })) {
            let nobody = source.names_nobody(tenant, who).await.map_err(|_| {
                let why = "ADR-059: this node cannot tell now whom an entry names";
                GatewayError::ServiceUnavailable(why.into())
            })?;
            if nobody {
                let why = "an entry names somebody as their identity provider never does";
                return Err(GatewayError::InvalidArgument(why.into()));
            }
        }
        Ok(())
    }

    /// [`Self::whose_rights`], or that the request `of` has made its change already.
    async fn not_made_yet(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        which: FileRef<'_>,
        of: OfRequest,
    ) -> Result<Result<Found, RightsChange>, GatewayError> {
        let refused = match self.whose_rights(who, namespace, which).await {
            Ok(found) => {
                let set_by = found.row.as_ref().and_then(|row| row.set_by);
                let made = of.made(set_by);
                return Ok(if made {
                    Err(RightsChange::Made)
                } else {
                    Ok(found)
                });
            }
            Err(e @ (GatewayError::AccessDenied | GatewayError::NotFound(_))) => e,
            Err(e) => return Err(e),
        };
        let counts = self.what_counts(who.tenant(), namespace).await?;
        let counts = counts.ok_or_else(no_lists)?;
        let until = Instant::now() + gateway_read_retry_budget();
        let look = self.look_at(&counts, which, until).await?;
        let rights = look.and_then(|look| look.there?.object.node.rights);
        if of.made(rights.as_ref().map(SealedRights::set_by)) {
            return Ok(Err(RightsChange::MadeBefore));
        }
        Err(refused)
    }

    async fn put_on_record(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        file: CompositionId,
        what: FileRightsChange,
    ) -> Result<OnRecord, GatewayError> {
        let unavailable = |why: &str| GatewayError::ServiceUnavailable(why.to_owned());
        let recorder = self.rights_records.get().cloned();
        let recorder = recorder.ok_or_else(|| unavailable("this node has no audit log yet"))?;
        let tenant = who.tenant();
        let place = place_among(&format!("files of {}", tenant.0), PLACES).await;
        let place = place.map_err(|_| unavailable("too many changes of rights at once"))?;
        let key = self.tenant_name_key(tenant).await?;
        let by = in_the_records(who, key.as_ref());
        let action = ControlAuditAction::ChangeFileRights {
            tenant,
            namespace,
            file,
            what,
            by: by.map_err(|e| GatewayError::ServiceUnavailable(e.to_string()))?,
        };
        // In a task of its own: if the request is given up meanwhile, this ends all the
        // same, and nobody takes the result, which puts the outcome on record.
        let on_record = tokio::spawn(async move {
            let asked = AuditPhase::Requested;
            let taken = recorder.commit(GATEWAY_ACTOR, &action, &asked).await;
            taken.ok().map(|()| OnRecord {
                recorder,
                action,
                place: Some(place),
            })
        });
        let refused = || unavailable("the audit log does not take the change");
        on_record.await.map_err(|_| refused())?.ok_or_else(refused)
    }

    /// Send the change until the log took or refused it. It is judged anew each time.
    async fn change_list_of(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        (mut row, mut list, mut directory): (Row, Vec<Entry>, bool),
        new: &NewRights,
        of: OfRequest,
    ) -> Result<RightsChange, GatewayError> {
        let file = row.file;
        let deadline = Instant::now() + OUTCOME_WAIT;
        loop {
            if let NewRights::List { seen, .. } = new {
                if *seen != row.set_by {
                    return Err(GatewayError::RightsChanged);
                }
            }
            if directory && !StoredList::leaves_room(&list) {
                return Err(GatewayError::RightsListFull);
            }
            let list_now = StoredList::of(&list).map_err(|_| GatewayError::RightsListFull)?;
            let became = self.send_list(who.tenant(), namespace, &row, (list_now, of), deadline);
            match became.await? {
                Became::Judged(Outcome::Made) => return Ok(RightsChange::Made),
                // Renamed, removed, changed by somebody else, or in another shard now.
                Became::Judged(_) | Became::Moved | Became::RuledOut => {}
                Became::Unknown => return Err(outcome_unknown()),
            }
            self.pause_before_again(deadline).await?;
            let found = self.not_made_yet(who, namespace, FileRef::Id(file), of);
            let found = match found.await? {
                Ok(found) => found,
                // By this very call, before somebody else shut them out.
                Err(made) => return Ok(made),
            };
            let Some(next) = found.becomes(who, new)? else {
                return Ok(RightsChange::Made);
            };
            (list, directory) = (next, found.directory);
            row = found.row()?;
        }
    }

    async fn send_list(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        row: &Row,
        (list, of): (StoredList, OfRequest),
        deadline: Instant,
    ) -> Result<Became, GatewayError> {
        let log = self.compositions.log().ok_or_else(no_lists)?;
        let id = of.change();
        let change = NamedChange {
            id,
            namespace_id: namespace,
            file: row.file,
            name: row.name.clone(),
            to: None,
        };
        let note = RightsNote {
            list: Some(list),
            replaces: row.set_by,
            judged_by: row.judged_by.clone(),
            ..RightsNote::default()
        };
        let payload = kiseki_composition::encode_named_change(&change, &note);
        // The key of the object's Create, so this follows it in one shard.
        let hashed_key = row.object.hashed_key;
        let shard = self.write_shard(tenant, namespace, row.object.shard_id, &hashed_key)?;
        let logged = LoggedChange {
            shard,
            tenant_id: tenant,
            operation: kiseki_log::delta::OperationType::SetAttribute,
            hashed_key,
            payload: payload.map_err(|e| name_error(&e))?,
            named: Some(id),
            once: Some(self.seq_of(&Sends::default(), id, shard)),
            deletes: None,
            under: Vec::new(),
        };
        self.log_change(&log, logged, "change of rights", deadline)
            .await
    }
}

// The audit log speaks with `tonic`, which only this feature brings.
#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Phases(std::sync::Mutex<Vec<AuditPhase>>);

    #[async_trait::async_trait]
    impl ControlAuditRecorder for Phases {
        async fn commit(
            &self,
            _: &str,
            _: &ControlAuditAction,
            phase: &AuditPhase,
        ) -> Result<(), tonic::Status> {
            self.0.lock().unwrap().push(phase.clone());
            Ok(())
        }
    }

    /// `@lemma I-A7`: the record of a change that nobody knows the outcome of does not say
    /// that it was not made.
    #[tokio::test]
    async fn an_unknown_outcome_is_recorded_as_that() {
        let phases = Arc::new(Phases::default());
        let change = || OnRecord {
            recorder: Arc::clone(&phases) as _,
            action: ControlAuditAction::ChangeFileRights {
                tenant: OrgId(uuid::Uuid::nil()),
                namespace: NamespaceId(uuid::Uuid::nil()),
                file: CompositionId(uuid::Uuid::nil()),
                what: FileRightsChange::Mode,
                by: String::new(),
            },
            place: None,
        };
        let unknown = change().ended::<()>(Err(outcome_unknown())).await;
        assert!(unknown.is_err());
        let refused = change().ended::<()>(Err(GatewayError::AccessDenied)).await;
        assert!(refused.is_err());
        change().ended(Ok(())).await.unwrap();
        let not_done = AuditPhase::Refused("not done".into());
        let recorded = phases.0.lock().unwrap().clone();
        assert_eq!(recorded, [unconfirmed(), not_done, AuditPhase::Applied]);
    }
}
