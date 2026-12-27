//! The rights list of what is made, and of what moves (ADR-059 D5, `I-Acc7`).

use std::sync::Arc;
use std::time::Instant;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::rights::{inherited, made_by, Entry, Requester, Source};
use kiseki_composition::look::Look;
use kiseki_composition::node::NameCondition;
use kiseki_composition::rights::{RightsNote, StoredList};

use super::changes::Allowed;
use super::judge::Judge;
use super::rights::{NamespaceNow, RightsSource};
use super::{gateway_read_retry_budget, InMemoryGateway};
use crate::error::GatewayError;

fn stored(list: &[Entry]) -> Result<Option<StoredList>, GatewayError> {
    let list = StoredList::of(list).map_err(|_| GatewayError::RightsListFull)?;
    Ok(Some(list))
}

/// Whether lists are not written down now. Nobody in the tenant can be identified, so
/// what would be written would leave everything open once somebody can (D8).
fn unwritten(now: &NamespaceNow) -> bool {
    now.source == Source::NoProvider
}

/// The list of what is made at a name, if the log finds nothing there. If something
/// has the name now, this is new content for it, and whoever writes that is not its
/// maker. If the log is to take it only where nothing is (`condition`), whoever asks
/// makes it.
fn list_at(
    who: &Requester,
    now: &NamespaceNow,
    look: &Look,
    directory: bool,
    condition: NameCondition,
) -> Result<Option<StoredList>, GatewayError> {
    if unwritten(now) {
        return Ok(None);
    }
    let judge = Judge::new(who, &now.rights, look);
    let above = judge.list_above();
    let list = if judge.list().is_some() && condition != NameCondition::Absent {
        inherited(above, directory)
    } else {
        made_by(who.identity(), above, directory)
    };
    if directory && !StoredList::leaves_room(&list) {
        return Err(GatewayError::RightsListFull);
    }
    stored(&list)
}

/// The same for a change that was judged.
pub(super) fn list_of_new(
    who: &Requester,
    allowed: &Allowed,
    directory: bool,
    condition: NameCondition,
) -> Result<Option<StoredList>, GatewayError> {
    list_at(
        who,
        &allowed.counts.now,
        &allowed.look,
        directory,
        condition,
    )
}

/// The list that counts for what is renamed, if it has none of its own: at its new
/// place it would inherit another one.
pub(super) fn list_to_take_along(
    who: &Requester,
    source: &Allowed,
) -> Result<Option<StoredList>, GatewayError> {
    let Allowed { counts, look } = source;
    let has_none = look
        .there
        .as_ref()
        .is_some_and(|there| there.list.is_none());
    if !has_none || unwritten(&counts.now) {
        return Ok(None);
    }
    let judge = Judge::new(who, &counts.now.rights, look);
    judge.list().map_or(Ok(None), stored)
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

    /// What a Create of `name` says of the thing's rights, see [`list_at`]. A write of
    /// an object is not judged yet: that comes with slice e4b.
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
        Ok(RightsNote {
            list: list_at(who, &now, &look, directory, condition)?,
            ..RightsNote::default()
        })
    }

    /// The namespace's rights, and what is at `name` and above it. `None`: lists are
    /// not written down now.
    async fn looked_at(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        name: &str,
    ) -> Result<Option<(NamespaceNow, Look)>, GatewayError> {
        let counts = self.what_counts(tenant, namespace).await?;
        let counts = counts.filter(|counts| !unwritten(&counts.now));
        let Some(counts) = counts else {
            return Ok(None);
        };
        let until = Instant::now() + gateway_read_retry_budget();
        let look = self.look(&counts, name, until).await?;
        Ok(Some((counts.now, look)))
    }
}
