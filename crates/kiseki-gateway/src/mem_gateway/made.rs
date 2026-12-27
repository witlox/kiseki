//! The rights list of what is made, and of what moves (ADR-059 D5, `I-Acc7`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::rights::{inherited, made_by, Entry, Requester, Source};
use kiseki_composition::look::{Look, Looked};
use kiseki_composition::node::NameCondition;
use kiseki_composition::rights::{RightsNote, StoredList};
use kiseki_composition::CompositionError;

use super::judge::Judge;
use super::rights::{NamespaceNow, RightsSource};
use super::{gateway_read_retry_budget, name_error, same_tenant, InMemoryGateway};
use crate::error::GatewayError;

/// `δ_Z`: how old this node's copy of the namespace's rights may be.
const OLDEST_RIGHTS: Duration = Duration::from_secs(60);

fn note(list: &[Entry]) -> Result<RightsNote, GatewayError> {
    let list = StoredList::of(list).map_err(|_| GatewayError::RightsListFull)?;
    Ok(RightsNote {
        list: Some(list),
        ..RightsNote::default()
    })
}

impl InMemoryGateway {
    /// Attach the rights that the control plane keeps. Without them nothing gets a
    /// list.
    pub fn set_rights_source(&self, source: Arc<dyn RightsSource>) {
        *self
            .rights_source
            .write()
            .lock_or_die("mem_gateway.rights_source") = Some(source);
    }

    /// What a Create of `name` says of the thing's rights: the list that it gets if
    /// the log finds nothing of that name. If something has the name now, this is
    /// new content for it, and whoever writes that is not its maker. If the log is to
    /// take it only where nothing is (`condition`), whoever asks makes it.
    pub(super) async fn rights_of_new(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        name: &str,
        directory: bool,
        condition: NameCondition,
    ) -> Result<RightsNote, GatewayError> {
        let Some((now, look)) = self.looked_at(who.tenant(), namespace, name).await? else {
            return Ok(RightsNote::default());
        };
        let judge = Judge::new(who, &now.rights, &look);
        let above = judge.list_above();
        if judge.list().is_some() && condition != NameCondition::Absent {
            note(&inherited(above, directory))
        } else {
            note(&made_by(who.identity(), above, directory))
        }
    }

    /// What a rename of `name` says: the list that counts for it here, if it has none
    /// of its own. At its new place it would inherit another one.
    pub(super) async fn rights_to_move(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        name: &str,
    ) -> Result<RightsNote, GatewayError> {
        let Some((now, look)) = self.looked_at(who.tenant(), namespace, name).await? else {
            return Ok(RightsNote::default());
        };
        let has_none = look
            .there
            .as_ref()
            .is_some_and(|there| there.list.is_none());
        match Judge::new(who, &now.rights, &look).list() {
            Some(list) if has_none => note(list),
            _ => Ok(RightsNote::default()),
        }
    }

    /// The namespace's rights, and what is at `name` and above it. `None`: lists are
    /// not written down now. Nobody in the tenant can be identified, so what would be
    /// written would leave everything open once somebody can (D8).
    async fn looked_at(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        name: &str,
    ) -> Result<Option<(NamespaceNow, Look)>, GatewayError> {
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
        if now.source == Source::NoProvider {
            return Ok(None);
        }
        let key = self.tenant_name_key(tenant).await?;
        let deadline = Instant::now() + gateway_read_retry_budget();
        loop {
            let shards = self.shards_of(&ns);
            let look = self
                .compositions
                .look(namespace, name, &now.judged_by, &shards, key.as_ref())
                .map_err(|e| match e {
                    CompositionError::NameTooLong => GatewayError::NameTooLong,
                    CompositionError::Name(_) => name_error(&e),
                    // A list that this node cannot read could deny.
                    _ => GatewayError::ServiceUnavailable(e.to_string()),
                })?;
            let behind = match look {
                Looked::All(look) => return Ok(Some((now, *look))),
                Looked::Behind(behind) => behind,
            };
            for &(shard, at) in behind.positions() {
                let what = "ADR-059: a look at rights";
                self.await_applied(shard, deadline, what, || async { Ok(at) })
                    .await?;
            }
        }
    }
}
