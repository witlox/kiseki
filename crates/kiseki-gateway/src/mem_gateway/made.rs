//! The rights list of what is made, and of what moves (ADR-059 D5, `I-Acc7`).

use std::sync::Arc;
use std::time::Instant;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::rights::{inherited, made_by, Entry, Requester, Source};
use kiseki_composition::look::Look;
use kiseki_composition::node::NameCondition;
use kiseki_composition::rights::{RightsNote, StoredList};

use super::judge::Judge;
use super::rights::{NamespaceNow, RightsSource};
use super::{gateway_read_retry_budget, InMemoryGateway};
use crate::error::GatewayError;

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
        let counts = self.what_counts(tenant, namespace).await?;
        let counts = counts.filter(|counts| counts.now.source != Source::NoProvider);
        let Some(counts) = counts else {
            return Ok(None);
        };
        let until = Instant::now() + gateway_read_retry_budget();
        let look = self.look(&counts, name, until).await?;
        Ok(Some((counts.now, look)))
    }
}
