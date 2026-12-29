//! Reads ask (ADR-059 D6, D7; `I-Acc2`, `I-Acc5`): what an answer tells, whoever asks
//! has the right to, by the lists that are in the store at the same instant.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId, ShardId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::rights::view::View;
use kiseki_common::rights::{Requester, Rights};
use kiseki_composition::look::{Below, Look, Looked, There};
use kiseki_composition::namespace::Namespace;
use kiseki_composition::naming::NameKey;
use kiseki_composition::CompositionError;

use super::judge::{may_list, things_shown, Judge, Verdict, Wants};
use super::rights::NamespaceNow;
use super::{
    composition_error, composition_missing, most_of, name_error, same_tenant,
    unconfirmed_namespace, FoundFile, InMemoryGateway,
};
use crate::error::GatewayError;
use crate::ops::{Directory, FileRef, ListedFile, FIND_TRIES};
use crate::recording;

/// `δ_Z`: how old this node's copy of the namespace's rights may be. Where a read's
/// own floor is stricter (D7), that floor has just confirmed the same copy.
pub(super) const OLDEST_RIGHTS: Duration = Duration::from_secs(60);

/// What a request in a namespace is judged by, beside what the store has.
pub(super) struct Counts {
    pub(super) now: NamespaceNow,
    pub(super) ns: Namespace,
    pub(super) key: Arc<dyn NameKey>,
}

/// Tell the request's record which object it is about, and if whoever asks may not do this:
/// they can be told only that it is not there (`I-NG7`).
pub(super) fn heard(counts: &Counts, there: Option<&There>, verdict: Verdict) -> Verdict {
    if let Some(there) = there {
        recording::saw(counts.ns.id, Some(there.object.id));
    }
    if verdict == Verdict::Refused || (verdict == Verdict::NotThere && there.is_some()) {
        recording::refused();
    }
    verdict
}

/// What a look that could not be taken is answered.
fn no_look(e: &CompositionError) -> GatewayError {
    match e {
        CompositionError::NameTooLong => GatewayError::NameTooLong,
        CompositionError::Name(_) => name_error(e),
        // A list that this node cannot read could deny.
        _ => GatewayError::ServiceUnavailable(e.to_string()),
    }
}

fn keeps_changing() -> GatewayError {
    GatewayError::ServiceUnavailable("the name keeps changing".into())
}

/// The owner, group and mode of what has the name.
fn view_of(judge: &Judge<'_>, key: &dyn NameKey) -> Option<View> {
    let mut view = View::of(judge.list()?, judge.is_directory());
    view.names = matches!(judge.says(Wants::SeeRights), Verdict::Yes);
    // The tokens of a namespace that there is not: they are no name's.
    let nowhere = NamespaceId(uuid::Uuid::nil());
    Some(view.numbered(|issuer, name| {
        let token = key.token(nowhere, &format!("group {issuer}#{name}")).0;
        u32::from_be_bytes([token[0], token[1], token[2], token[3]])
    }))
}

/// Whether a look at the name that led to `file` still found that one.
fn is_at(there: Option<&There>, file: CompositionId) -> bool {
    there.is_some_and(|there| there.file == file)
}

/// What the rights say of the object `id`, by a look at the name that led to it.
/// `None`: the name does not lead to it any more, and the look is at something else.
fn says_of(
    id: CompositionId,
    who: &Requester,
    counts: &Counts,
    look: &Look,
    wants: Wants,
) -> Option<Verdict> {
    let there = look.there.as_ref();
    let is_it = there.is_some_and(|there| there.object.id == id);
    is_it.then(|| Judge::new(who, &counts.now.rights, look).says(wants))
}

impl InMemoryGateway {
    /// The rights that count in a namespace of `tenant`. `None`: nobody gave this
    /// gateway a source of them, as in a test. A server always does.
    ///
    /// # Errors
    /// `NamespaceNotFound`; `ServiceUnavailable` if this node cannot tell.
    pub(super) async fn what_counts(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Result<Option<Counts>, GatewayError> {
        let source = self
            .rights_source
            .read()
            .lock_or_die("mem_gateway.rights_source")
            .clone();
        let Some(source) = source else {
            return Ok(None);
        };
        let ns = self.compositions.namespace(namespace);
        let ns = ns.filter(|ns| same_tenant(ns.tenant_id, tenant));
        let ns = ns.ok_or_else(|| {
            let missing = CompositionError::NamespaceNotFound(namespace);
            GatewayError::NamespaceNotFound(missing.to_string())
        })?;
        let now = source.namespace(tenant, namespace, OLDEST_RIGHTS).await;
        let now = now.map_err(|_| {
            let why = "ADR-059: this node cannot tell now which rights count here";
            GatewayError::ServiceUnavailable(why.into())
        })?;
        recording::saw(namespace, None);
        let key = self.tenant_name_key(tenant).await?;
        Ok(Some(Counts { now, ns, key }))
    }

    /// Look at `name` and at what is above it, until then at the latest.
    pub(super) async fn look(
        &self,
        counts: &Counts,
        name: &str,
        until: Instant,
    ) -> Result<Look, GatewayError> {
        let Counts { now, ns, key } = counts;
        let look = |shards: &[ShardId]| {
            let comps = self.compositions.as_ref();
            comps.look(ns.id, name, &now.judged_by, shards, key.as_ref())
        };
        self.look_until_whole(ns, until, look).await
    }

    /// Take a look, and a new one as long as this node is behind on something that
    /// whoever wrote one of the rows had seen. After `until` what this node has may
    /// be older than a read may show, so it is not looked at.
    async fn look_until_whole<T>(
        &self,
        ns: &Namespace,
        until: Instant,
        look: impl Fn(&[ShardId]) -> Result<Looked<T>, CompositionError>,
    ) -> Result<T, GatewayError> {
        loop {
            if Instant::now() > until {
                let why = "ADR-059: it took too long to learn which rights count";
                return Err(GatewayError::ServiceUnavailable(why.into()));
            }
            let behind = match look(&self.shards_of(ns)).map_err(|e| no_look(&e))? {
                Looked::All(look) => return Ok(*look),
                Looked::Behind(behind) => behind,
            };
            for &(shard, at) in behind.positions() {
                let what = "ADR-059: a look at rights";
                self.await_applied(shard, until, what, || async { Ok(at) })
                    .await?;
            }
        }
    }

    /// What has `name`, if `who` may do this with it. `None` is what they are told if
    /// nothing has it. The caller has met the read floor, which holds `until` then.
    async fn asked_by_name(
        &self,
        who: &Requester,
        counts: &Counts,
        name: &str,
        wants: Wants,
        until: Instant,
    ) -> Result<Option<There>, GatewayError> {
        let look = self.look(counts, name, until).await?;
        let verdict = Judge::new(who, &counts.now.rights, &look).says(wants);
        match heard(counts, look.there.as_ref(), verdict) {
            Verdict::Yes => Ok(look.there),
            Verdict::Refused => Err(GatewayError::AccessDenied),
            Verdict::NotThere => Ok(None),
        }
    }

    /// Whether `who` may do this with the object `id`, by the name that leads to it
    /// now. The caller has met the read floor, which holds `until` then, and has the
    /// object from the store.
    ///
    /// # Errors
    /// `AccessDenied`. `NotFound`: no name leads to it, or `who` may not know of it.
    /// `ServiceUnavailable`: this node cannot tell.
    pub(super) async fn may(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        id: CompositionId,
        wants: Wants,
        until: Instant,
    ) -> Result<(), GatewayError> {
        let Some(counts) = self.what_counts(who.tenant(), namespace).await? else {
            return Ok(());
        };
        // It can be renamed between the two looks, and has a name all the time.
        for _ in 0..FIND_TRIES {
            let named = self.compositions.name_for(id, counts.key.as_ref());
            let named = named.map_err(|e| name_error(&e))?;
            let Some((_, name)) = named.filter(|(ns, _)| *ns == namespace) else {
                return Err(composition_missing(id));
            };
            let look = self.look(&counts, &name, until).await?;
            let verdict = says_of(id, who, &counts, &look, wants);
            match verdict.map(|verdict| heard(&counts, look.there.as_ref(), verdict)) {
                None => {}
                Some(Verdict::Yes) => return Ok(()),
                Some(Verdict::Refused) => return Err(GatewayError::AccessDenied),
                Some(Verdict::NotThere) => return Err(composition_missing(id)),
            }
        }
        Err(keeps_changing())
    }

    /// The object that a client's `name` leads to, if they may know of it. `named` is
    /// what has the name, looked up after the read floor, which holds `until` then.
    pub(super) async fn object_named(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        name: &str,
        named: Option<(CompositionId, bool)>,
        until: Instant,
    ) -> Result<Option<CompositionId>, GatewayError> {
        let counts = match self.what_counts(who.tenant(), namespace).await {
            Ok(Some(counts)) => counts,
            Ok(None) => return Ok(named.filter(|(_, file)| *file).map(|(id, _)| id)),
            Err(GatewayError::NamespaceNotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let asked = self.asked_by_name(who, &counts, name, Wants::Attributes, until);
        let there = asked.await?.filter(|there| {
            there.object.node.is_file() && same_tenant(there.object.tenant_id, who.tenant())
        });
        Ok(there.map(|there| there.object.id))
    }

    /// A look at a file that a client knows by its name or by its id. `None`: no name
    /// leads to that id.
    pub(super) async fn look_at(
        &self,
        counts: &Counts,
        which: FileRef<'_>,
        until: Instant,
    ) -> Result<Option<Look>, GatewayError> {
        let file = match which {
            FileRef::Name(name) => return self.look(counts, name, until).await.map(Some),
            FileRef::Id(file) => file,
        };
        // It can be renamed between the two looks, and has a name all the time.
        for _ in 0..FIND_TRIES {
            let found = self.find_file(counts.ns.id, which, counts.key.as_ref())?;
            let Some(found) = found else {
                return Ok(None);
            };
            let look = self.look(counts, &found.name, until).await?;
            if is_at(look.there.as_ref(), file) {
                return Ok(Some(look));
            }
        }
        Err(keeps_changing())
    }

    /// `found`, as far as `who` may be told this of it. The caller has met the read
    /// floor, which holds `until` then, and has looked for the file after it.
    pub(super) async fn told(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        which: FileRef<'_>,
        found: Option<FoundFile>,
        wants: Wants,
        until: Instant,
    ) -> Result<Option<FoundFile>, GatewayError> {
        let Some(counts) = self.what_counts(who.tenant(), namespace).await? else {
            return Ok(found);
        };
        let Some(look) = self.look_at(&counts, which, until).await? else {
            return Ok(None);
        };
        let verdict = self.decide(who, &counts, &look, wants, until).await?;
        match heard(&counts, look.there.as_ref(), verdict) {
            Verdict::Yes => {}
            Verdict::Refused => return Err(GatewayError::AccessDenied),
            Verdict::NotThere => return Ok(None),
        }
        let view = view_of(
            &Judge::new(who, &counts.now.rights, &look),
            counts.key.as_ref(),
        );
        let Look { name, there, .. } = look;
        Ok(there.map(|there| FoundFile {
            file: there.file,
            name,
            object: there.object,
            view,
        }))
    }

    /// The owner, group and mode of something, for whoever has just changed it.
    pub(super) async fn view_now(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        which: FileRef<'_>,
        until: Instant,
    ) -> Result<Option<View>, GatewayError> {
        let Some(counts) = self.what_counts(who.tenant(), namespace).await? else {
            return Ok(None);
        };
        let look = self.look_at(&counts, which, until).await?;
        Ok(look.and_then(|look| {
            view_of(
                &Judge::new(who, &counts.now.rights, &look),
                counts.key.as_ref(),
            )
        }))
    }

    /// [`GatewayOps::file_rights`](crate::ops::GatewayOps::file_rights).
    pub(super) async fn rights_on(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        which: FileRef<'_>,
    ) -> Result<Option<(Rights, Option<View>)>, GatewayError> {
        let (confirmed, key, until) = self.named_floor(who.tenant(), namespace).await?;
        let Some(key) = key else {
            return Ok(None);
        };
        let is_root = matches!(which, FileRef::Name(""));
        if !confirmed {
            // There is no such namespace. A row of it would say otherwise.
            return match which {
                _ if is_root => Ok(None),
                which if self.find_file(namespace, which, key.as_ref())?.is_none() => Ok(None),
                _ => Err(unconfirmed_namespace(namespace)),
            };
        }
        let Some(counts) = self.what_counts(who.tenant(), namespace).await? else {
            let there = is_root || self.find_file(namespace, which, key.as_ref())?.is_some();
            return Ok(there.then_some((Rights::ALL, None)));
        };
        let look = self.look_at(&counts, which, until).await?;
        let theirs = |look: &Look| {
            let object = look.there.as_ref().map(|there| &there.object);
            is_root || object.is_some_and(|object| same_tenant(object.tenant_id, who.tenant()))
        };
        let Some(look) = look.filter(theirs) else {
            return Ok(None);
        };
        let judge = Judge::new(who, &counts.now.rights, &look);
        match heard(&counts, look.there.as_ref(), judge.says(Wants::Attributes)) {
            Verdict::Yes => Ok(Some((judge.rights(), view_of(&judge, counts.key.as_ref())))),
            Verdict::Refused => Err(GatewayError::AccessDenied),
            Verdict::NotThere => Ok(None),
        }
    }

    /// Wait until a listing of the namespace can be taken, and by when it has to be.
    /// The counts are `None` if this gateway has no rights, see [`Self::what_counts`].
    ///
    /// # Errors
    /// `NamespaceNotFound`, for one of another tenant too. `ServiceUnavailable`: this
    /// node cannot tell.
    async fn ready_to_list(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Result<(Option<Counts>, Instant), GatewayError> {
        // The floor first: it may bring the namespace.
        let (confirmed, key, until) = self.named_floor(tenant, namespace).await?;
        let missing = || {
            let missing = CompositionError::NamespaceNotFound(namespace);
            GatewayError::NamespaceNotFound(missing.to_string())
        };
        if key.is_none() {
            return Err(missing());
        }
        if self.compositions.namespace(namespace).is_none() {
            // The floor confirmed that there is none. But a node can have rows from
            // before a restart, and not know yet whose they are.
            let rows = self.compositions.list_by_namespace(namespace);
            let rows = rows.map_err(|e| composition_error(&e))?;
            return Err(if rows.is_empty() {
                missing()
            } else {
                unconfirmed_namespace(namespace)
            });
        }
        if !confirmed {
            // It came after the floor was met without it.
            return Err(unconfirmed_namespace(namespace));
        }
        let counts = self.what_counts(tenant, namespace).await?;
        if counts.is_some() {
            let pending = self.compositions.pending_in(namespace);
            self.await_incorporated(&pending, most_of(until)).await?;
        }
        Ok((counts, until))
    }

    pub(super) async fn below(
        &self,
        counts: &Counts,
        prefix: &str,
        until: Instant,
    ) -> Result<Below, GatewayError> {
        let Counts { now, ns, key } = counts;
        let look = |shards: &[ShardId]| {
            let comps = self.compositions.as_ref();
            comps.look_below(ns.id, prefix, &now.judged_by, shards, key.as_ref())
        };
        self.look_until_whole(ns, until, look).await
    }

    /// What a listing of the names that begin with `prefix` shows to `who`, in the
    /// order of the names. `None`: this gateway has no rights, see
    /// [`Self::what_counts`].
    ///
    /// # Errors
    /// `NamespaceNotFound`, for one of another tenant too. `AccessDenied`.
    /// `ServiceUnavailable`: this node cannot tell.
    pub(super) async fn names_for(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        prefix: &str,
    ) -> Result<Option<Vec<(String, There)>>, GatewayError> {
        let (counts, until) = self.ready_to_list(who.tenant(), namespace).await?;
        let Some(counts) = counts else {
            return Ok(None);
        };
        let below = self.below(&counts, prefix, until).await?;
        Self::names_shown(who, &counts, below).map(Some)
    }

    /// What a listing shows to `who`, as [`Self::names_for`].
    pub(super) fn names_shown(
        who: &Requester,
        counts: &Counts,
        below: Below,
    ) -> Result<Vec<(String, There)>, GatewayError> {
        let is_there = !below.things.is_empty();
        match things_shown(who, &counts.now.rights, below) {
            Ok(mut shown) => {
                shown.retain(|(_, there)| same_tenant(there.object.tenant_id, who.tenant()));
                Ok(shown)
            }
            Err(Verdict::Refused) => Err(GatewayError::AccessDenied),
            Err(_) => {
                recording::not_there();
                if is_there {
                    recording::refused();
                }
                Ok(Vec::new())
            }
        }
    }

    /// [`GatewayOps::list_directory`](crate::ops::GatewayOps::list_directory).
    pub(super) async fn directory_for(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        directory: Option<CompositionId>,
    ) -> Result<Option<Directory>, GatewayError> {
        let (counts, until) = self.ready_to_list(who.tenant(), namespace).await?;
        // It can be renamed between the two looks, and has a name all the time.
        for _ in 0..FIND_TRIES {
            let mut path = String::new();
            if let Some(directory) = directory {
                let key = self.tenant_name_key(who.tenant()).await?;
                let found = self.find_file(namespace, FileRef::Id(directory), key.as_ref())?;
                let Some(found) = found.filter(|found| found.object.node.is_directory()) else {
                    return Ok(None);
                };
                path = found.name;
            }
            let prefix = if path.is_empty() {
                String::new()
            } else {
                format!("{path}/")
            };
            let is_in = |name: &str| !name[prefix.len()..].contains('/');
            let Some(counts) = &counts else {
                let rows = self
                    .named_rows(who.tenant(), namespace, Some(&prefix))
                    .await?;
                let files = rows.into_iter().map(|(file, _)| file);
                let files = files.filter(|file| is_in(&file.name)).collect();
                return Ok(Some(Directory { path, files }));
            };
            let below = self.below(counts, &prefix, until).await?;
            let last = below.directories.last().map(|(_, there)| there);
            if directory.is_some_and(|directory| !is_at(last, directory)) {
                continue;
            }
            match heard(counts, last, may_list(who, &counts.now.rights, &below)) {
                Verdict::Yes => {}
                Verdict::Refused => return Err(GatewayError::AccessDenied),
                Verdict::NotThere => return Ok(None),
            }
            let theirs = |there: &There| same_tenant(there.object.tenant_id, who.tenant());
            let files = below.things.into_iter();
            let files = files.filter(|(name, there)| is_in(name) && theirs(there));
            let files = files.map(|(name, there)| ListedFile {
                name,
                file: there.file,
                object: there.object.id,
                kind: there.object.node.kind.without_target(),
            });
            let files = files.collect();
            return Ok(Some(Directory { path, files }));
        }
        Err(keeps_changing())
    }

    /// The row of an object, for somebody who may see what kind of thing it is.
    pub(super) async fn row_for(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        id: CompositionId,
    ) -> Result<Option<kiseki_composition::Composition>, GatewayError> {
        let row = self.row(who.tenant(), namespace, id).await?;
        let Some((row, until)) = row.filter(|(row, _)| row.node.is_file()) else {
            return Ok(None);
        };
        match self.may(who, namespace, id, Wants::Attributes, until).await {
            Ok(()) => Ok(Some(row)),
            Err(GatewayError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests;
