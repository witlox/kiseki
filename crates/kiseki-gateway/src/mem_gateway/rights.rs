//! What a change is judged by (ADR-059 D7): this node has to know every change
//! of rights, and every new object, that was acknowledged before the change
//! began, as far as it is about the name or a directory above it.

use std::collections::{BTreeSet, HashMap};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use futures::future::join_all;
use kiseki_common::ids::{NamespaceId, OrgId, SequenceNumber, ShardId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::rights::{Entry, Identity, NamespaceRights, Requester, Source, Who};
use kiseki_composition::look::names_above;
use kiseki_composition::namespace::Namespace;
use kiseki_composition::naming::NameKey;
use kiseki_composition::rights::{JudgedBy, ListError, RecordError, SealedRecord};
use kiseki_log::error::LogError;
use kiseki_log::traits::LogOps;

use super::{
    append_error, composition_error, gateway_read_retry_budget, same_tenant, unconfirmed_namespace,
    InMemoryGateway, NOT_MAPPED,
};

const RIGHTS_BARRIER: &str = "ADR-059: rights barrier";
use crate::error::GatewayError;
use crate::ops::path_fits;

/// This node cannot tell now which rights count: what it knows is too old, or it
/// cannot read it. Nobody may do anything until it can.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RightsUnavailable;

/// What counts for a namespace now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespaceNow {
    /// Its list and policy.
    pub rights: NamespaceRights,
    /// Where they are from.
    pub source: Source,
    /// Up to where this node has to have applied each shard's log before it
    /// judges anything by them (ADR-059 D7). Whoever set them had seen as much:
    /// they may have cleaned a file and then opened the namespace.
    pub judged_by: JudgedBy,
}

/// A namespace that a requester made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedNamespace {
    /// What they called it.
    pub name: String,
    /// What counts for it now.
    pub rights: NamespaceRights,
}

/// Whether somebody may make a namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MayMake {
    /// They may not.
    No,
    /// They may, and nothing is stored for it. What counts for a namespace that
    /// nobody set rights for lets its maker in; a list with their entry alone
    /// would shut everybody else out, and a maker without an identity too.
    Unset,
    /// They may, and this is its list beside its maker's entry.
    With(Vec<Entry>),
}

/// Knows what is in the log.
#[async_trait::async_trait]
pub trait SeenNow: Send + Sync {
    /// A position in each shard of a namespace of `tenant` that has every change
    /// acknowledged before this call.
    ///
    /// # Errors
    /// `ServiceUnavailable` if this node cannot tell.
    async fn seen_now(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Result<JudgedBy, GatewayError>;
}

#[async_trait::async_trait]
impl SeenNow for InMemoryGateway {
    async fn seen_now(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Result<JudgedBy, GatewayError> {
        let confirmed = self.await_floor_of_now(namespace).await?;
        let ns = self.compositions.namespace(namespace);
        let ns = ns.filter(|ns| confirmed && same_tenant(ns.tenant_id, tenant));
        let ns = ns.ok_or_else(|| unconfirmed_namespace(namespace))?;
        let mut seen = Vec::new();
        for shard in self.shards_of(&ns) {
            let at = self.compositions.applied(shard);
            seen.push((shard, at.map_err(|e| composition_error(&e))?));
        }
        Ok(JudgedBy::of(seen))
    }
}

/// Why a token does not show who somebody is. It is never answered as if they had shown
/// none (ADR-059 D3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoIdentity {
    /// It does not hold, and why, without anything that is in it.
    Refused(String),
    /// This node cannot tell now.
    Unavailable,
}

/// Why somebody whose token was shown gets no key and no pass for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotGiven {
    /// The token does not hold, or there is no such tenant or provider. Which of them is
    /// told to nobody: this is a door for everybody.
    Refused,
    /// The token holds, and with its groups what it is traded for would be too long.
    TooLong,
    /// This node can't tell now, or can't record it.
    Unavailable,
}

/// Who it is, for an audit log that the operator reads too: sealed under the tenant's key
/// (`I-Acc8`).
///
/// # Errors
/// Sealing failed.
pub fn in_the_records(who: &Requester, key: &dyn NameKey) -> Result<String, RecordError> {
    let Some(identity) = who.identity() else {
        return Ok("a request without an identity".into());
    };
    let sealed = SealedRecord::of_whoever(who.tenant(), identity, uuid::Uuid::new_v4(), key)?;
    let sealed = postcard::to_allocvec(&sealed);
    let sealed = sealed.map_err(|_| RecordError::List(ListError::Unreadable))?;
    Ok(STANDARD.encode(sealed))
}

/// A bucket's policy as somebody wrote it, or that it is to have none. The control plane's
/// leader reads it too, so it goes there as it came.
#[derive(Clone, Copy)]
pub struct AskedPolicy<'a> {
    /// What they call the bucket.
    pub bucket: &'a str,
    /// The policy. `None`: none from now on.
    pub text: Option<&'a str>,
    /// Whether they know that they may not be able to change it back.
    pub may_lock_out: bool,
}

/// It names people (`I-Acc8`).
impl std::fmt::Debug for AskedPolicy<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = if self.text.is_some() {
            "a policy"
        } else {
            "no policy"
        };
        f.write_str(what)
    }
}

/// Changes a policy where all rights are kept (ADR-059 D9).
#[async_trait::async_trait]
pub trait ChangesPolicies: Send + Sync {
    /// Give the namespace this policy if `who` has the right to change its rights, by those
    /// that are in force when it is done.
    ///
    /// # Errors
    /// `AccessDenied`. `InvalidArgument`: it is not taken, and why. `ServiceUnavailable`: it
    /// is not confirmed, and may be in force.
    async fn change(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        policy: AskedPolicy<'_>,
    ) -> Result<(), GatewayError>;
}

/// The rights that the control plane keeps (ADR-059 D8).
#[async_trait::async_trait]
pub trait RightsSource: Send + Sync {
    /// The rights that count for a namespace of `tenant`, by a copy that was
    /// confirmed no longer than `within` ago, and in no case longer than `δ_Z`, 60 s.
    /// The control plane is asked once a second at most, so under a bound of less
    /// than that many requests wait together for the next answer.
    ///
    /// # Errors
    /// [`RightsUnavailable`], also if the tenant has no such namespace.
    async fn namespace(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        within: std::time::Duration,
    ) -> Result<NamespaceNow, RightsUnavailable>;

    /// Whether `requester` may make a namespace now, and with what list.
    ///
    /// # Errors
    /// [`RightsUnavailable`].
    async fn new_namespace(&self, requester: &Requester) -> Result<MayMake, RightsUnavailable>;

    /// Who shows `token`, by the identity providers of `tenant` (ADR-059 D2). Nobody
    /// does where none are kept.
    ///
    /// # Errors
    /// [`NoIdentity`].
    async fn identity(&self, tenant: OrgId, token: &str) -> Result<Identity, NoIdentity> {
        let _ = (tenant, token);
        let why = "no identity provider can be entered on this server";
        Err(NoIdentity::Refused(why.into()))
    }

    /// Whether `who` is an identity that its provider never gives anybody, by the
    /// providers of `tenant`: in another case than the one it uses, for example.
    ///
    /// # Errors
    /// [`RightsUnavailable`].
    async fn names_nobody(&self, tenant: OrgId, who: &Who) -> Result<bool, RightsUnavailable> {
        let _ = (tenant, who);
        Ok(false)
    }

    /// Whether it keeps what namespaces are called ([`Self::names`]).
    fn keeps_names(&self) -> bool {
        false
    }

    /// The namespaces of `tenant` that a requester made, all that were made before this
    /// call. One whose records cannot be read is left out: it must not take the others
    /// away.
    ///
    /// # Errors
    /// [`RightsUnavailable`].
    async fn names(&self, tenant: OrgId) -> Result<Vec<NamedNamespace>, RightsUnavailable> {
        let _ = tenant;
        Err(RightsUnavailable)
    }
}

impl InMemoryGateway {
    /// All shards that can have something of `ns`, as far as this node knows: also
    /// one that was split off and is not in the map yet.
    pub(super) fn shards_of(&self, ns: &Namespace) -> Vec<ShardId> {
        let shards = self.namespace_read_shards(ns).into_iter();
        self.with_all_children(shards.map(|(shard, _)| shard).collect())
    }

    /// `shards`, and those that were split off from them.
    pub(super) fn with_all_children(&self, shards: Vec<ShardId>) -> Vec<ShardId> {
        let mut shards: Vec<_> = shards.into_iter().map(|s| (s, NOT_MAPPED)).collect();
        let mut next = 0;
        while let Some((shard, _)) = shards.get(next).copied() {
            self.with_children(shard, &mut shards);
            next += 1;
        }
        shards.into_iter().map(|(shard, _)| shard).collect()
    }

    /// Wait until this node has applied every change about `name`, and about the
    /// directories above it, that was acknowledged before this call (`I-Acc3`).
    /// The leader of each shard that has one of them says up to where that is, and
    /// refuses if it does not have it now. Then the control plane is asked and the
    /// names are routed anew.
    ///
    /// # Errors
    /// `ServiceUnavailable` if that takes longer than a read may, or the
    /// tenant's key is missing, or this node does not know the namespace as one of
    /// the tenant's. Then nobody can say what the change may do. `NameTooLong`:
    /// there is nothing of that name.
    pub async fn await_rights_barrier(
        &self,
        tenant: OrgId,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<(), GatewayError> {
        path_fits(name)?;
        let Some(log) = self.compositions.log() else {
            return Ok(());
        };
        let deadline = std::time::Instant::now() + gateway_read_retry_budget();
        let ns = self.compositions.namespace(namespace_id);
        let ns = ns.filter(|ns| same_tenant(ns.tenant_id, tenant));
        let ns = ns.ok_or_else(|| unconfirmed_namespace(namespace_id))?;
        let key = self.tenant_name_key(tenant).await?;
        // All that the log says about a name later is in the shard of that name's
        // key: what is said about the file goes by the key of the name that it was
        // made with, and that is in the same shard (ADR-033 §3a).
        let mut left: BTreeSet<[u8; 32]> = names_above(name)
            .chain([name])
            .map(|name| key.token(namespace_id, name).0)
            .collect();
        loop {
            let mut ask: HashMap<ShardId, Vec<[u8; 32]>> = HashMap::new();
            for key in &left {
                let shard = self.write_shard(tenant, namespace_id, ns.shard_id, key)?;
                ask.entry(shard).or_default().push(*key);
            }
            let asked = ask.iter().map(|(shard, keys)| {
                let log = log.as_ref();
                async move {
                    (
                        keys,
                        self.await_rights_of(log, *shard, keys, deadline).await,
                    )
                }
            });
            let mut refused = None;
            for (keys, answer) in join_all(asked).await {
                match answer? {
                    None => left.retain(|key| !keys.contains(key)),
                    gone => refused = gone,
                }
            }
            let Some(refused) = refused else {
                return Ok(());
            };
            // Without a map there is no other shard to ask, and none will come.
            if !self.has_shard_map() {
                return Err(append_error(RIGHTS_BARRIER, &refused));
            }
            self.await_new_map(deadline).await?;
        }
    }

    /// One shard's part. `Some`: how it said that it does not have one of the keys.
    async fn await_rights_of(
        &self,
        log: &(dyn LogOps + Send + Sync),
        shard: ShardId,
        keys: &[[u8; 32]],
        deadline: std::time::Instant,
    ) -> Result<Option<LogError>, GatewayError> {
        let gone = std::sync::Mutex::new(None);
        let ask = || async {
            match log.rights_barrier(shard, keys).await {
                Err(e @ (LogError::KeyOutOfRange(_) | LogError::ShardNotFound(_))) => {
                    *gone.lock().lock_or_die("rights.gone") = Some(e);
                    Ok(SequenceNumber(0))
                }
                answer => answer,
            }
        };
        self.await_applied(shard, deadline, RIGHTS_BARRIER, ask)
            .await?;
        Ok(gone.into_inner().lock_or_die("rights.gone"))
    }

    /// A shard was split or merged, and this node's map does not say so.
    async fn await_new_map(&self, deadline: std::time::Instant) -> Result<(), GatewayError> {
        let control = self
            .control_read
            .read()
            .lock_or_die("mem_gateway.control_read")
            .clone();
        if let Some(control) = control {
            self.confirm_control_now(control.as_ref(), deadline).await?;
        }
        // The map follows the log: the shard knows before the control plane does.
        self.pause_before_again(deadline).await.map_err(|_| {
            let why = "this node does not know yet which shard has the name";
            GatewayError::ServiceUnavailable(why.into())
        })
    }
}
