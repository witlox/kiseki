//! Changes ask (ADR-059 D6, D7; `I-Acc3`, `I-Acc5`): whoever makes one has the right
//! to it, judged once this node has all that was acknowledged before the request began.

use std::time::Instant;

use kiseki_common::ids::{CompositionId, NamespaceId, ShardId};
use kiseki_common::rights::{Requester, Source};
use kiseki_composition::look::{names_above, Look};
use kiseki_composition::node::{NameCondition, NodeCreate, NodeKind};
use kiseki_composition::rights::{JudgedBy, RightsNote, StoredList};

use super::asked::{heard, Counts};
use super::judge::{Judge, Verdict, Wants};
use super::{gateway_read_retry_budget, same_tenant, InMemoryGateway};
use crate::error::GatewayError;
use crate::ops::{FileRef, Upload, WriteRequest, WriteSurface};
use crate::recording;

/// What a change that may be made was judged by.
pub(super) struct Allowed {
    pub(super) counts: Counts,
    pub(super) look: Look,
}

/// The answer to whoever may not know that a thing is there: as if it were not.
fn nothing_there() -> GatewayError {
    GatewayError::NotFound("nothing has the name".into())
}

fn no_namespace(id: NamespaceId) -> GatewayError {
    let missing = kiseki_composition::CompositionError::NamespaceNotFound(id);
    GatewayError::NamespaceNotFound(missing.to_string())
}

/// What storing an object needs. Where the log takes it only if nothing is there, it
/// makes something, and is no new content.
fn to_store(condition: NameCondition) -> Wants {
    if condition == NameCondition::Absent {
        Wants::Create
    } else {
        Wants::Store
    }
}

/// By when a judgement has to be there. What a change is judged by does not become
/// too old, as what a read shows does: it has all that was acknowledged before.
fn in_time() -> Instant {
    Instant::now() + gateway_read_retry_budget()
}

impl InMemoryGateway {
    /// What the rights say to this, by a look at its name. That a new directory has
    /// something below its name (`over_names`) is found out here.
    ///
    /// # Errors
    /// `ServiceUnavailable`: this node cannot tell.
    pub(super) async fn decide(
        &self,
        who: &Requester,
        counts: &Counts,
        look: &Look,
        wants: Wants,
        until: Instant,
    ) -> Result<Verdict, GatewayError> {
        let says = |wants| Judge::new(who, &counts.now.rights, look).says(wants);
        let over_names = match wants {
            Wants::CreateDirectory { over_names: false } => {
                Wants::CreateDirectory { over_names: true }
            }
            Wants::TakeName {
                directory: true,
                over_names: false,
            } => Wants::TakeName {
                directory: true,
                over_names: true,
            },
            wants => return Ok(says(wants)),
        };
        // A directory without a list of its own changes nobody's rights (D8).
        let gets_no_list = counts.now.source == Source::OneNode;
        let (free, over_names) = (says(wants), says(over_names));
        if free != Verdict::Yes || over_names == Verdict::Yes || gets_no_list {
            return Ok(free);
        }
        // This reads every name of the namespace, so it comes last.
        let prefix = format!("{}/", look.name);
        let below = self.below(counts, &prefix, until).await?;
        Ok(if below.things.is_empty() {
            Verdict::Yes
        } else {
            over_names
        })
    }

    /// Whether `who` may do this to what `which` leads to. The caller has met the
    /// floor of a change. `None`: this gateway has no rights, as in a test.
    ///
    /// # Errors
    /// `AccessDenied`. `NotFound`: nothing is there, or `who` may not know of it.
    /// `ServiceUnavailable`: this node cannot tell.
    pub(super) async fn may_change(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        which: FileRef<'_>,
        wants: Wants,
    ) -> Result<Option<Allowed>, GatewayError> {
        let Some(counts) = self.what_counts(who.tenant(), namespace).await? else {
            return Ok(None);
        };
        let until = in_time();
        let look = self.look_at(&counts, which, until).await?;
        let look = look.ok_or_else(nothing_there)?;
        let verdict = self.decide(who, &counts, &look, wants, until).await?;
        match heard(&counts, look.there.as_ref(), verdict) {
            Verdict::Yes => Ok(Some(Allowed { counts, look })),
            Verdict::Refused => Err(GatewayError::AccessDenied),
            Verdict::NotThere => Err(nothing_there()),
        }
    }

    /// The same for the object `id`, by the name that leads to it now. One that no
    /// name leads to is not there.
    pub(super) async fn may_change_object(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        id: CompositionId,
        wants: Wants,
    ) -> Result<(), GatewayError> {
        self.may(who, namespace, id, wants, in_time()).await
    }

    /// The positions that a change of what has the look's name carries: those of the
    /// shards that can have a directory above it. A new directory decides for what is
    /// below it, and that can be in any shard (D7).
    pub(super) fn positions(
        &self,
        allowed: &Allowed,
        directory: bool,
    ) -> Result<JudgedBy, GatewayError> {
        let Allowed { counts, look } = allowed;
        // In one log everything is in order.
        if look.seen.positions().len() < 2 {
            return Ok(JudgedBy::default());
        }
        if directory {
            return Ok(look.seen.clone());
        }
        let ns = &counts.ns;
        let mut above: Vec<ShardId> = Vec::new();
        for name in names_above(&look.name) {
            let key = counts.key.token(ns.id, name).0;
            above.push(self.write_shard(ns.tenant_id, ns.id, ns.shard_id, &key)?);
        }
        let above = self.with_all_children(above);
        let seen = look.seen.positions().iter().copied();
        // The map changed since the look: a shard that was split or merged is among
        // these under another name.
        if !above
            .iter()
            .all(|shard| seen.clone().any(|(s, _)| s == *shard))
        {
            return Ok(look.seen.clone());
        }
        Ok(JudgedBy::of(
            seen.filter(|(shard, _)| above.contains(shard)),
        ))
    }

    /// Whether `who` may make a node of this name, and what its Create says of rights.
    ///
    /// # Errors
    /// As [`Self::may_change`], but for `NotFound`.
    pub(super) async fn rights_to_make(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        name: &str,
        node: &NodeCreate,
    ) -> Result<RightsNote, GatewayError> {
        let (condition, mode) = (node.condition, node.mode);
        let directory = node.kind == NodeKind::Directory;
        let wants = if directory {
            Wants::CreateDirectory { over_names: false }
        } else if condition == NameCondition::Absent {
            Wants::Create
        } else {
            // It would take the place of what is there.
            Wants::Store
        };
        let which = FileRef::Name(name);
        let Some(allowed) = self.may_change(who, namespace, which, wants).await? else {
            return Ok(RightsNote::default());
        };
        let judged_by = self.positions(&allowed, directory)?;
        let list = super::made::list_of_new(who, &allowed, directory, condition, mode)?;
        Ok(RightsNote {
            list,
            judged_by,
            ..RightsNote::default()
        })
    }

    /// Whether `who` may take `from` to the name `to`, or remove it, and what the
    /// change says of rights: the list that counts for it here, if it has none of its
    /// own. At its new place it would inherit another one.
    pub(super) async fn rights_to_rename(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        from: FileRef<'_>,
        to: Option<&str>,
    ) -> Result<RightsNote, GatewayError> {
        let wants = match to {
            Some(_) => Wants::GiveName,
            None => Wants::Remove,
        };
        let Some(source) = self.may_change(who, namespace, from, wants).await? else {
            return Ok(RightsNote::default());
        };
        let there = source.look.there.as_ref();
        let directory = there.is_some_and(|there| there.object.node.is_directory());
        let Some(to) = to else {
            // A file that is gone shows nothing that somebody could be too early for.
            // A directory has shut people out of what was below it, which can still
            // be there on a node that is behind.
            let judged_by = if directory {
                self.positions(&source, true)?
            } else {
                JudgedBy::default()
            };
            return Ok(RightsNote {
                judged_by,
                ..RightsNote::default()
            });
        };
        let wants = Wants::TakeName {
            directory,
            over_names: false,
        };
        let target = self.may_change(who, namespace, FileRef::Name(to), wants);
        let target = target.await;
        // The request is about what gets the name, and not about what has it now.
        recording::saw(namespace, there.map(|there| there.object.id));
        let target = target?.ok_or_else(nothing_there)?;
        let mut judged_by = self.positions(&source, directory)?;
        judged_by.and(&self.positions(&target, directory)?);
        Ok(RightsNote {
            list: super::made::list_to_take_along(who, &source)?,
            judged_by,
            ..RightsNote::default()
        })
    }

    /// Whether `who` may write new content into the file, which keeps its list.
    pub(super) async fn rights_to_write(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        file: CompositionId,
    ) -> Result<RightsNote, GatewayError> {
        let which = FileRef::Id(file);
        let allowed = self.may_change(who, namespace, which, Wants::Write);
        let judged_by = match allowed.await? {
            Some(allowed) => self.positions(&allowed, false)?,
            None => JudgedBy::default(),
        };
        Ok(RightsNote {
            judged_by,
            ..RightsNote::default()
        })
    }

    /// Whether `who` may store an object under `name`, whatever has it now, and what
    /// its Create says of rights. If the log takes it only where nothing is
    /// (`condition`), it makes something, and is no new content.
    ///
    /// A refusal does not say what is there (`I-Acc5`: for a PUT it is always 403).
    ///
    /// # Errors
    /// `AccessDenied`. `ServiceUnavailable`: this node cannot tell.
    pub(super) async fn rights_to_store(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        name: &str,
        condition: NameCondition,
    ) -> Result<RightsNote, GatewayError> {
        // A PUT is acknowledged before it is in the log, so I-V3's barrier is not
        // enough of an answer, and more than is needed.
        let barrier = self.await_rights_barrier(who.tenant(), namespace, name);
        // `I-Acc9` lets a node judge by rights of the namespace that are a minute old.
        // But what they hand down is written into the object, and would stay there.
        let control = self.await_control_of_now(Instant::now() + gateway_read_retry_budget());
        futures::try_join!(barrier, control)?;
        self.may_store(who, namespace, name, (to_store(condition), condition))
            .await
    }

    /// Whether `who` may start an upload to `name`. That makes nothing yet, so rights of
    /// the namespace that are a minute old will do; its end is judged again.
    pub(super) async fn may_start_upload(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        name: &str,
    ) -> Result<(), GatewayError> {
        self.await_rights_barrier(who.tenant(), namespace, name)
            .await?;
        let any = (Wants::Store, NameCondition::Any);
        self.may_store(who, namespace, name, any).await.map(|_| ())
    }

    /// The same as [`Self::rights_to_store`], for a caller that has met the barrier.
    async fn may_store(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        name: &str,
        (wants, condition): (Wants, NameCondition),
    ) -> Result<RightsNote, GatewayError> {
        let allowed = self.may_change(who, namespace, FileRef::Name(name), wants);
        let Some(allowed) = allowed.await? else {
            return Ok(RightsNote::default());
        };
        Ok(RightsNote {
            list: super::made::list_of_new(who, &allowed, false, condition, None)?,
            judged_by: self.positions(&allowed, false)?,
            ..RightsNote::default()
        })
    }

    /// Whether whoever started `upload` may still complete it. A part, or an end of
    /// the upload, changes nothing that others see, so what this node has at hand
    /// says yes. Only after the barrier it says no.
    pub(super) async fn rights_to_go_on(
        &self,
        upload: &Upload,
        name: Option<&str>,
    ) -> Result<(), GatewayError> {
        let Some(name) = name else {
            return Ok(());
        };
        let (who, namespace) = (&upload.who, upload.namespace_id);
        let any = (Wants::Store, NameCondition::Any);
        let at_hand = self.may_store(who, namespace, name, any);
        if at_hand.await.is_ok() {
            return Ok(());
        }
        self.rights_to_store(who, namespace, name, NameCondition::Any)
            .await
            .map(|_| ())
    }

    /// Whether this write may be made, and what its Create says of rights. It meets
    /// the floor that such a write needs.
    pub(super) async fn rights_of_write(
        &self,
        req: &WriteRequest,
        condition: NameCondition,
        decoupled: bool,
    ) -> Result<RightsNote, GatewayError> {
        let namespace = req.namespace_id;
        match (&req.continues, &req.name) {
            // The log knows the file, and its list stays.
            (Some(next), _) => self.rights_to_write(&req.who, namespace, next.file).await,
            // I-V1: this node judges a condition too, so that a write that cannot get
            // the name stores nothing. A PUT of the name that was acknowledged before
            // it, and enters the log after it, would take the name back. As for a
            // delete, that PUT may be on a shard this node has not heard of.
            (None, Some(name)) if !decoupled => {
                if !self.await_floor_of_now(namespace).await? {
                    // Confirmed unknown: the answer `create` gives without a condition.
                    return Err(no_namespace(namespace));
                }
                let wants = match req.surface {
                    WriteSurface::NameUnnamed => Wants::NameUnnamed,
                    _ => to_store(condition),
                };
                let note = self.may_store(&req.who, namespace, name, (wants, condition));
                let note = note.await?;
                let shut = |list: &StoredList| list.entries().is_ok_and(|all| all.is_empty());
                if wants == Wants::NameUnnamed && note.list.as_ref().is_some_and(shut) {
                    // Its nameless copy would be removed, and no call changes a file's list.
                    let why = "nobody could reach the object under this name: \
                               the bucket's rights give nobody anything yet";
                    return Err(GatewayError::InvalidArgument(why.into()));
                }
                Ok(note)
            }
            // A name that is a directory's is judged by this, too.
            (None, Some(name)) => {
                let here = || {
                    let ns = self.compositions.namespace(namespace);
                    ns.is_some_and(|ns| same_tenant(ns.tenant_id, req.who.tenant()))
                };
                // It may have been made on another node just now. If not, the answer is
                // that of another tenant's namespace (I-T1).
                if !here() && (!self.await_floor_of_now(namespace).await? || !here()) {
                    return Err(no_namespace(namespace));
                }
                self.rights_to_store(&req.who, namespace, name, condition)
                    .await
            }
            (None, None) => Ok(RightsNote::default()),
        }
    }
}
