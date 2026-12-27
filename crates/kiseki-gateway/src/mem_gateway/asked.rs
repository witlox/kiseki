//! Reads ask (ADR-059 D6, D7; `I-Acc2`, `I-Acc5`): what an answer tells, whoever asks
//! has the right to, by the lists that are in the store at the same instant.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId, ShardId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::rights::Requester;
use kiseki_composition::look::{Look, Looked, There};
use kiseki_composition::namespace::Namespace;
use kiseki_composition::naming::NameKey;
use kiseki_composition::CompositionError;

use super::judge::{things_shown, Judge, Verdict, Wants};
use super::rights::NamespaceNow;
use super::{
    composition_error, composition_missing, name_error, same_tenant, unconfirmed_namespace,
    InMemoryGateway,
};
use crate::error::GatewayError;
use crate::ops::FIND_TRIES;

/// `δ_Z`: how old this node's copy of the namespace's rights may be. Where a read's
/// own floor is stricter (D7), that floor has just confirmed the same copy.
const OLDEST_RIGHTS: Duration = Duration::from_secs(60);

/// What a request in a namespace is judged by, beside what the store has.
pub(super) struct Counts {
    pub(super) now: NamespaceNow,
    ns: Namespace,
    key: Arc<dyn NameKey>,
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
        match verdict {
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
            match says_of(id, who, &counts, &look, wants) {
                None => {}
                Some(Verdict::Yes) => return Ok(()),
                Some(Verdict::Refused) => return Err(GatewayError::AccessDenied),
                Some(Verdict::NotThere) => return Err(composition_missing(id)),
            }
        }
        Err(GatewayError::ServiceUnavailable(
            "the name keeps changing".into(),
        ))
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
        // The floor first: it may bring the namespace.
        let (confirmed, key, until) = self.named_floor(who.tenant(), namespace).await?;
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
        let Some(counts) = self.what_counts(who.tenant(), namespace).await? else {
            return Ok(None);
        };
        let comps = self.compositions.as_ref();
        // A write may stay out of the log for as long as this waits. What is in it is
        // shown then, so some of the time is left to look at that.
        let left = until.saturating_duration_since(Instant::now());
        let by = Instant::now() + left / 4 * 3;
        self.await_incorporated(&comps.pending_in(namespace), by)
            .await?;
        let Counts { now, ns, key } = &counts;
        let look =
            |shards: &[ShardId]| comps.look_below(ns.id, prefix, &now.judged_by, shards, &**key);
        let below = self.look_until_whole(ns, until, look).await?;
        if !below.things.is_empty() && !confirmed {
            return Err(unconfirmed_namespace(namespace));
        }
        match things_shown(who, &now.rights, below) {
            Ok(mut shown) => {
                shown.retain(|(_, there)| same_tenant(there.object.tenant_id, who.tenant()));
                Ok(Some(shown))
            }
            Err(Verdict::Refused) => Err(GatewayError::AccessDenied),
            Err(_) => Ok(Some(Vec::new())),
        }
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
