//! When a cluster admin retires old system keys, the leader of each shard seals again what its
//! objects have in the chunk stores (ADR-003 Rev 3). [`kiseki_chunk_cluster::reseal`] does it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use kiseki_chunk_cluster::reclaim::all_caught_up;
use kiseki_chunk_cluster::reseal::{CannotSeal, Objects, Pace, Page, Resealer, Round, Sealing};
use kiseki_chunk_cluster::ShardSource;
use kiseki_common::cluster_nodes::ClusterNodes;
use kiseki_common::ids::{ChunkRef, CompositionId, OrgId, ShardId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::ChunkRefLocation;
use kiseki_composition::composition::CompositionStore;
use kiseki_crypto::envelope::Envelope;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_keymanager::keyserver_client::Retiring;
use kiseki_log::traits::LogOps;
use tokio::sync::watch;

pub(crate) use own_copy::{OwnCopy, AT_ONCE, LATE};

use crate::cluster_control::OpenRaftControlStore;
use crate::small_reclaim::rows_caught_up;

pub(crate) mod count;
mod own_copy;

/// So many objects are looked up at once.
const PAGE: usize = 1000;

/// Between two rounds that found nothing to do: a write that was on its way can come late.
const IDLE: Duration = Duration::from_secs(3600);

/// The keys and the nodes that this node knows of.
pub(crate) struct Here {
    pub(crate) gateway: Arc<InMemoryGateway>,
    pub(crate) nodes: ClusterNodes,
    /// This node. It counts, whatever the list says.
    pub(crate) me: u64,
    pub(crate) control: Option<Arc<OpenRaftControlStore>>,
    pub(crate) closed: Closed,
}

/// The keys of tenants, each with its epoch, that could not be had, and why. The keyservers are not
/// asked for them with each object: the others wait meanwhile.
#[derive(Default)]
pub(crate) struct Closed(Mutex<HashMap<TenantKey, (Instant, CannotSeal)>>);

/// The epoch is 0 for the key that the tenant has now, and if an object does not say which it needs.
type TenantKey = (OrgId, u64);

fn key_of(tenant: OrgId, named: &ChunkRef) -> TenantKey {
    let epoch = kiseki_crypto::object_key::wrapped_secret_epoch(&named.wrapped_secret);
    (tenant, epoch.map_or(0, |epoch| epoch.0))
}

/// After this they are asked again.
const ASK_AGAIN: Duration = Duration::from_secs(60);

impl Closed {
    fn check(&self, key: TenantKey, now: Instant) -> Result<(), CannotSeal> {
        let mut closed = self.0.lock().lock_or_die("reseal.closed");
        let since = |at: Instant| now.saturating_duration_since(at);
        closed.retain(|_, (at, _)| since(*at) < ASK_AGAIN);
        closed.get(&key).map_or(Ok(()), |(_, why)| Err(why.clone()))
    }

    /// What it means that `key` was asked for and `e` was the answer.
    fn note(&self, key: TenantKey, now: Instant, e: &GatewayError) -> CannotSeal {
        let (why, is_the_keys) = match e {
            GatewayError::TenantShredded(_) => (CannotSeal::Shredded, true),
            GatewayError::ServiceUnavailable(why) => (CannotSeal::Now(why.clone()), true),
            // Something with this object.
            e => (CannotSeal::Now(e.to_string()), false),
        };
        if is_the_keys {
            let mut closed = self.0.lock().lock_or_die("reseal.closed");
            closed.insert(key, (now, why.clone()));
        }
        why
    }
}

/// Every node that can have data, `me` included: those there are, with those that vote in the
/// control plane, without those that are out for good.
async fn who_can_hold(
    nodes: &ClusterNodes,
    me: u64,
    control: Option<&OpenRaftControlStore>,
) -> Vec<u64> {
    let mut nodes: BTreeSet<u64> = nodes.who_can_have().ids().iter().copied().collect();
    nodes.insert(me);
    if let Some(control) = control {
        nodes.extend(control.voters().into_iter().map(|(id, _)| id));
        for gone in control.state().evicted_nodes().await {
            nodes.remove(&gone.0);
        }
    }
    nodes.into_iter().collect()
}

#[async_trait]
impl Sealing for Here {
    fn seals_under(&self) -> Option<u64> {
        self.gateway.seals_under()
    }

    async fn nodes(&self) -> Result<Vec<u64>, String> {
        Ok(who_can_hold(&self.nodes, self.me, self.control.as_deref()).await)
    }

    async fn can_open(&self, tenant: OrgId, named: &ChunkRef) -> Result<(), CannotSeal> {
        let key = key_of(tenant, named);
        self.closed.check(key, Instant::now())?;
        let can = self.gateway.can_open(tenant, named).await;
        can.map_err(|e| self.closed.note(key, Instant::now(), &e))
    }

    async fn is_shredded(&self, tenant: OrgId) -> bool {
        // That of the key that it has now.
        let key = (tenant, 0);
        let known = match self.closed.check(key, Instant::now()) {
            Ok(()) => {
                let has = self.gateway.has_tenant_key(tenant).await;
                has.map_err(|e| self.closed.note(key, Instant::now(), &e))
            }
            closed => closed,
        };
        known == Err(CannotSeal::Shredded)
    }

    async fn seal_again(
        &self,
        tenant: OrgId,
        named: &ChunkRef,
        old: &Envelope,
        epoch: u64,
    ) -> Result<Envelope, CannotSeal> {
        self.can_open(tenant, named).await?;
        let new = self.gateway.seal_again(tenant, named, old, epoch).await;
        new.map_err(|e| CannotSeal::Now(e.to_string()))
    }
}

/// What the objects of some shards name.
struct Led {
    rows: Arc<CompositionStore>,
    shards: HashSet<ShardId>,
}

#[async_trait]
impl Objects for Led {
    async fn page(&self, after: Option<CompositionId>) -> Result<Page, String> {
        let rows = Arc::clone(&self.rows);
        let read = move || {
            let frozen = rows.with_storage_locked(|s| s.freeze())?;
            frozen.rows_after(after, PAGE)
        };
        let read = tokio::task::spawn_blocking(read).await;
        let rows = read.map_err(|e| e.to_string())?;
        let rows = rows.map_err(|e| e.to_string())?;
        let mut page = Page::default();
        if rows.len() == PAGE {
            page.last = rows.last().map(|(row, _)| row.id);
        }
        for (row, shard) in rows {
            if !shard.is_some_and(|shard| self.shards.contains(&shard)) {
                continue;
            }
            for (i, named) in row.chunks.iter().enumerate() {
                match row.location_for(i) {
                    ChunkRefLocation::Hot { .. } => {
                        page.named.push((row.tenant_id, named.clone()));
                    }
                    ChunkRefLocation::Cold { .. } => page.in_slabs += 1,
                }
            }
        }
        Ok(page)
    }
}

/// The shards that this node leads, each with its first and its last key. `None`: not known.
type Shards = HashMap<ShardId, Option<([u8; 32], [u8; 32])>>;

/// Once through all objects, in as many rounds as it takes.
struct Pass {
    request: Retiring,
    /// The round looks at the objects of these.
    led: Shards,
    /// The rounds before are through with everything up to here.
    at: Option<CompositionId>,
    /// What they left for another pass.
    left: u64,
    in_slabs: u64,
    of_shredded: u64,
    done: u64,
    /// The objects of a shard were not looked at from the start. It came later, or took the keys of
    /// another one.
    has_gaps: bool,
    /// The rows of a shard were behind.
    left_one_out: bool,
    /// So many passes one after the other could do nothing of what is left.
    in_vain: u32,
}

impl Pass {
    fn new(request: Retiring, led: Shards) -> Self {
        Self {
            request,
            led,
            at: None,
            left: 0,
            in_slabs: 0,
            of_shredded: 0,
            done: 0,
            has_gaps: false,
            left_one_out: false,
            in_vain: 0,
        }
    }

    /// There is a shard, or a range of one, that `now` has and this pass had not.
    fn lacks(&self, now: &Shards) -> bool {
        now.iter()
            .any(|(shard, keys)| self.led.get(shard) != Some(keys))
    }
}

/// One per node.
pub(crate) struct Walk {
    pub(crate) resealer: Arc<Resealer>,
    pub(crate) log: Arc<dyn LogOps + Send + Sync>,
    pub(crate) rows: Arc<CompositionStore>,
    /// The shards that this node leads now.
    pub(crate) leads: ShardSource,
    pub(crate) retiring: watch::Receiver<Option<Retiring>>,
    /// Between two rounds while something is left.
    pub(crate) between: Duration,
    pub(crate) sealed_again: prometheus::IntCounter,
    pub(crate) left: prometheus::IntGauge,
}

/// The grace period of the chunk stores, within reason.
pub(crate) fn between(grace: Duration) -> Duration {
    grace.clamp(Duration::from_secs(1), Duration::from_secs(60))
}

/// `I-O6`: it seals nothing while the cluster is in maintenance, and goes on where it was afterwards.
fn rests(log: &Arc<dyn LogOps + Send + Sync>) -> impl Fn() -> bool {
    let mark = log.maintenance();
    move || mark.as_ref().is_some_and(|mark| mark.now().all)
}

impl Walk {
    pub(crate) fn spawn(mut self) {
        tokio::spawn(async move {
            let mut pass = None;
            loop {
                let request = *self.retiring.borrow_and_update();
                let Some(request) = request else {
                    pass = None;
                    self.left.set(0);
                    if self.retiring.changed().await.is_err() {
                        return;
                    }
                    continue;
                };
                let is_last = self.go_on(&mut pass, request).await;
                self.pause(pass.as_ref(), is_last).await;
            }
        });
    }

    async fn led(&self) -> Shards {
        let mut led = Shards::new();
        for shard in (self.leads)() {
            let info = self.log.shard_health(shard).await.ok();
            led.insert(shard, info.map(|info| (info.range_start, info.range_end)));
        }
        led
    }

    /// One round. Whether a whole pass has found nothing to do.
    async fn go_on(&self, before: &mut Option<Pass>, request: Retiring) -> bool {
        if rests(&self.log)() {
            self.left.set(self.left.get().max(1));
            return false;
        }
        let led = self.led().await;
        if led.is_empty() {
            *before = None;
            self.left.set(0);
            return false;
        }
        let before_it = before.take().filter(|p| p.request == request);
        let mut pass = if let Some(mut pass) = before_it {
            pass.has_gaps |= pass.at.is_some() && pass.lacks(&led);
            pass.led = led;
            pass
        } else {
            // It is not known how many there are, but not that there are none.
            self.left.set(self.left.get().max(1));
            Pass::new(request, led)
        };
        let round = self.round(&mut pass).await;
        self.sealed_again.inc_by(round.done);
        pass.at = round.at;
        pass.left += round.left;
        pass.in_slabs += round.in_slabs;
        pass.of_shredded += round.of_shredded;
        pass.done += round.done;
        pass.has_gaps |= pass.lacks(&self.led().await);
        tell(&pass, &round);
        let is_over = round.ended.is_none();
        // What changes its place while a pass goes on can be missed by it. So one that had something
        // to do is not the last.
        let nothing = pass.left + pass.done == 0;
        let is_last = is_over && nothing && !pass.has_gaps && !pass.left_one_out;
        if pass.done > 0 || pass.has_gaps || is_last {
            pass.in_vain = 0;
        } else if is_over {
            pass.in_vain += 1;
        }
        let left = pass.left + pass.in_slabs;
        let left = if is_last { left } else { left.max(1) };
        self.left.set(i64::try_from(left).unwrap_or(i64::MAX));
        *before = Some(if is_over {
            Pass {
                in_vain: pass.in_vain,
                ..Pass::new(request, pass.led)
            }
        } else {
            pass
        });
        is_last
    }

    async fn round(&self, pass: &mut Pass) -> Round {
        let mut shards = HashSet::new();
        for shard in pass.led.keys().copied() {
            match self.caught_up(shard).await {
                Ok(()) => {
                    shards.insert(shard);
                }
                Err(why) => {
                    tracing::warn!(why, "retiring old system keys: a shard is left out for now");
                    pass.left_one_out = true;
                }
            }
        }
        let objects = Led {
            rows: Arc::clone(&self.rows),
            shards,
        };
        let retiring = self.retiring.clone();
        let request = pass.request;
        let rests = rests(&self.log);
        let wanted = move || *retiring.borrow() == Some(request) && !rests();
        let (up_to, pace) = (request.up_to.0, Pace::default());
        let round = self.resealer.round(&objects, pass.at, up_to, pace, &wanted);
        round.await
    }

    /// The rows of the shard have all that was acknowledged before now. An object that is missing
    /// here would not be looked at.
    async fn caught_up(&self, shard: ShardId) -> Result<(), String> {
        let log = self.log.as_ref();
        let caught_up = all_caught_up(log, vec![shard]).await;
        caught_up.map_err(|e| format!("shard {}: {e}", shard.0))?;
        rows_caught_up(log, &self.rows, shard).await
    }

    /// A pass asks all holders of all chunks. So while nothing can be done, each waits longer.
    fn wait(&self, pass: Option<&Pass>, is_last: bool) -> Duration {
        let times = 1 << pass.map_or(0, |pass| pass.in_vain.min(12));
        let wait = self.between.saturating_mul(times).min(IDLE);
        if is_last {
            IDLE
        } else {
            wait
        }
    }

    /// Until there may be something to do again: at once for another request, or for a shard that this
    /// node did not lead.
    async fn pause(&mut self, pass: Option<&Pass>, is_last: bool) {
        let until = tokio::time::Instant::now() + self.wait(pass, is_last);
        while tokio::time::Instant::now() < until {
            tokio::select! {
                changed = self.retiring.changed() => {
                    if changed.is_err() {
                        // Nobody is left who could ask for another one.
                        tokio::time::sleep(self.between).await;
                    }
                    return;
                }
                () = tokio::time::sleep(self.between) => {}
            }
            let led = self.led().await;
            if pass.map_or(!led.is_empty(), |pass| pass.lacks(&led)) {
                return;
            }
        }
    }
}

fn tell(pass: &Pass, round: &Round) {
    let Retiring { id, up_to } = pass.request;
    let (up_to, done, left, in_slabs) = (up_to.0, round.done, round.left, round.in_slabs);
    let why = round.why.as_deref().unwrap_or_default();
    if let Some(ended) = &round.ended {
        tracing::warn!(
            %id, up_to, done, left, why, ended,
            "retiring old system keys: a round ended early, and the next one goes on from there"
        );
    } else if done + left + in_slabs + pass.of_shredded > 0 {
        let of_shredded = pass.of_shredded;
        tracing::info!(
            %id, up_to, done, left, in_slabs, of_shredded, why,
            "retiring old system keys: all objects were looked at"
        );
    }
}

#[cfg(test)]
mod tests;
