//! The rights list of what is made, and of what moves (ADR-059 D5, `I-Acc7`).

use std::sync::Arc;

use kiseki_common::locks::LockOrDie as _;
use kiseki_common::rights::view::made_with;
use kiseki_common::rights::{inherited, made_by, Entry, Requester, Source};
use kiseki_composition::look::Look;
use kiseki_composition::node::NameCondition;
use kiseki_composition::rights::StoredList;

use super::changes::Allowed;
use super::judge::Judge;
use super::rights::{NamespaceNow, RightsSource};
use super::InMemoryGateway;
use crate::error::GatewayError;

fn stored(list: &[Entry]) -> Result<Option<StoredList>, GatewayError> {
    let list = StoredList::of(list).map_err(|_| GatewayError::RightsListFull)?;
    Ok(Some(list))
}

/// Whether lists are not written down now. A server of one node cannot keep lists of
/// namespaces, and what would be written from its default would leave everything open
/// if it ever became one of a cluster (D8).
fn unwritten(now: &NamespaceNow) -> bool {
    now.source == Source::OneNode
}

/// The list of what is made at a name, if the log finds nothing there. If something
/// has the name now, this is new content for it, and whoever writes that is not its
/// maker. If the log is to take it only where nothing is (`condition`), whoever asks
/// makes it, with the `mode` that they want.
fn list_at(
    who: &Requester,
    now: &NamespaceNow,
    look: &Look,
    directory: bool,
    condition: NameCondition,
    mode: Option<u32>,
) -> Result<Option<StoredList>, GatewayError> {
    if unwritten(now) {
        return Ok(None);
    }
    let judge = Judge::new(who, &now.rights, look);
    let above = judge.list_above();
    let list = if judge.list().is_some() && condition != NameCondition::Absent {
        inherited(above, directory)
    } else {
        let made = made_by(who.maker(), above, directory);
        match mode.filter(|_| who.maker().is_some()) {
            Some(mode) => made_with(&made, mode, directory),
            None => made,
        }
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
    mode: Option<u32>,
) -> Result<Option<StoredList>, GatewayError> {
    let Allowed { counts, look } = allowed;
    list_at(who, &counts.now, look, directory, condition, mode)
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
}
