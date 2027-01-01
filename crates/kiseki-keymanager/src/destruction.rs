//! Who may still need the keys of epochs that are to be destroyed (ADR-003, "Destroying the key").
//!
//! The leader of the key group asks each storage node itself, and looks who else has asked the
//! keyserver for keys lately. [`rewrap_ready_for_atomic_switch`] decides.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt as _};
use kiseki_crypto::key_epoch_dedup_kernel::rewrap_ready_for_atomic_switch;
use kiseki_proto::v1 as pb;
use kiseki_transport::roles::{cluster_role_id, unique_cluster_role_id, ROLE_FABRIC};
use tokio::time::Instant;
use uuid::Uuid;

use crate::keyserver_client::{mtls_channel_to, KeyserverClientConfig};

/// A node's last count is worth nothing if it began longer ago.
const LASTS: Duration = Duration::from_secs(4 * 24 * 3600);

/// All nodes together have so long to answer. An audited change may take ten seconds.
const LIMIT: Duration = Duration::from_secs(8);

/// A node that lies can name others without end.
const AT_MOST: usize = 4096;

/// Each node asks for the epochs at least every five minutes.
const REMEMBERS: Duration = Duration::from_secs(3600);

/// A keyserver that runs for less does not know yet who asks.
pub const KNOWS_AFTER: Duration = Duration::from_secs(600);

/// The storage nodes that asked this keyserver for epochs or keys, by the fabric ids in their
/// certificates. `None`: one whose certificate has more than one.
pub struct Askers {
    since: Instant,
    knows_after: Duration,
    last: Mutex<BTreeMap<Option<String>, Instant>>,
}

impl Askers {
    /// From now on. It says nothing before `knows_after`.
    #[must_use]
    pub fn new(knows_after: Duration) -> Self {
        Self {
            since: Instant::now(),
            knows_after,
            last: Mutex::default(),
        }
    }

    /// Whoever shows `leaf` asks.
    pub fn note(&self, leaf: &[u8]) {
        if cluster_role_id(leaf, ROLE_FABRIC).is_some() {
            self.asks(unique_cluster_role_id(leaf, ROLE_FABRIC));
        }
    }

    fn asks(&self, id: Option<String>) {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        last.retain(|_, at| at.elapsed() < REMEMBERS);
        last.insert(id, Instant::now());
    }

    /// Why it is not known that only `these` ask.
    fn others_than(&self, these: &BTreeSet<&str>) -> Vec<String> {
        if self.since.elapsed() < self.knows_after {
            return vec![format!(
                "this keyserver has to run for {} minutes to know which nodes ask for keys",
                self.knows_after.as_secs().div_ceil(60)
            )];
        }
        let last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        let lately = last.iter().filter(|(_, at)| at.elapsed() < REMEMBERS);
        let others = lately.filter(|(id, _)| !id.as_deref().is_some_and(|id| these.contains(id)));
        let others = others.map(|(id, _)| match id {
            Some(id) => format!("{id} asks for keys, and is none of the nodes that answered"),
            None => "a node asks for keys whose certificate has more than one fabric id".to_owned(),
        });
        others.collect()
    }
}

/// A storage node, as another one names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    /// Its number.
    pub node: u64,
    /// Where it is, if the other knows that.
    pub addr: Option<String>,
}

/// What a storage node says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    /// Its number.
    pub node: u64,
    /// The fabric id in the certificate that it showed.
    pub fabric: String,
    /// The nodes that it knows of.
    pub nodes: Vec<Named>,
    /// Whether it has anything under the epochs of the retirement, and how long ago it began to
    /// look. `None`: it has not counted.
    pub has: Option<(bool, Duration)>,
}

/// Whom to ask.
#[tonic::async_trait]
pub trait Storage: Send + Sync {
    /// The addresses to begin with.
    fn known(&self) -> &[String];

    /// What the node at `addr` says of `retirement`.
    ///
    /// # Errors
    /// Why it says nothing.
    async fn ask(&self, addr: &str, retirement: Uuid) -> Result<Said, String>;
}

/// The storage cluster that this keyserver records its key operations at.
pub struct AsksNodes(pub KeyserverClientConfig);

#[tonic::async_trait]
impl Storage for AsksNodes {
    fn known(&self) -> &[String] {
        &self.0.addrs
    }

    async fn ask(&self, addr: &str, retirement: Uuid) -> Result<Said, String> {
        use pb::storage_admin_service_client::StorageAdminServiceClient;
        let (channel, leaf) = mtls_channel_to(&self.0, addr, ROLE_FABRIC, LIMIT).await?;
        let fabric = unique_cluster_role_id(&leaf, ROLE_FABRIC)
            .ok_or("its certificate has more than one fabric id")?;
        let request = pb::SystemKeysLeftRequest {
            retirement: retirement.as_bytes().to_vec(),
        };
        let said = StorageAdminServiceClient::new(channel)
            .system_keys_left(request)
            .await
            .map_err(|s| format!("{:?}: {}", s.code(), s.message()))?
            .into_inner();
        let named = |n: pb::KnownNode| Named {
            node: n.node_id,
            addr: Some(n.addr).filter(|addr| !addr.is_empty()),
        };
        let count = said.last_count;
        Ok(Said {
            node: said.node_id,
            fabric,
            nodes: said.nodes.into_iter().map(named).collect(),
            has: count.map(|c| (!c.has_nothing, Duration::from_millis(c.age_ms))),
        })
    }
}

/// A keyserver of the test and dev profiles that knows no storage node.
pub struct Nobody;

#[tonic::async_trait]
impl Storage for Nobody {
    fn known(&self) -> &[String] {
        &[]
    }

    async fn ask(&self, _: &str, _: Uuid) -> Result<Said, String> {
        Err("there is no storage node to ask".into())
    }
}

/// Whom a keyserver asks that records its key operations at `storage`.
#[must_use]
pub fn nodes_of(storage: Option<KeyserverClientConfig>) -> Arc<dyn Storage> {
    match storage {
        Some(cfg) => Arc::new(AsksNodes(cfg)),
        None => Arc::new(Nobody),
    }
}

/// What came back from each address.
#[derive(Default)]
struct Told {
    at: BTreeMap<String, Result<Said, String>>,
    /// Where somebody says that a node is.
    named: BTreeMap<u64, BTreeSet<String>>,
    /// Not all were asked.
    too_many: bool,
}

async fn ask_all(storage: &dyn Storage, retirement: Uuid) -> Told {
    let deadline = Instant::now() + LIMIT;
    let ask = |addr: String| async move {
        let said = tokio::time::timeout_at(deadline, storage.ask(&addr, retirement)).await;
        let said = said.unwrap_or_else(|_| Err("no answer in time".to_owned()));
        (addr, said)
    };
    let mut told = Told::default();
    let mut asked: BTreeSet<String> = storage.known().iter().cloned().collect();
    let mut open: FuturesUnordered<_> = asked.iter().cloned().map(ask).collect();
    while let Some((addr, said)) = open.next().await {
        for other in said.iter().flat_map(|said| &said.nodes) {
            let at = told.named.entry(other.node).or_default();
            let Some(addr) = &other.addr else { continue };
            at.insert(addr.clone());
            if asked.contains(addr) {
                continue;
            }
            if asked.len() >= AT_MOST {
                told.too_many = true;
                break;
            }
            asked.insert(addr.clone());
            open.push(ask(addr.clone()));
        }
        told.at.insert(addr, said);
    }
    told
}

impl Told {
    /// Why it is not known that `node` has nothing. Empty if it is.
    fn against(&self, node: u64) -> Vec<String> {
        let mut why = Vec::new();
        let its = self.at.iter().filter_map(|(addr, said)| {
            let said = said.as_ref().ok()?;
            (said.node == node).then_some((addr, said))
        });
        let its: Vec<(&String, &Said)> = its.collect();
        let at = self.named.get(&node).into_iter().flatten();
        for addr in at.filter(|addr| !its.iter().any(|(own, _)| own == addr)) {
            why.push(match self.at.get(addr) {
                Some(Ok(said)) => format!("node {} answers at {addr}", said.node),
                Some(Err(e)) => format!("no answer from {addr}: {e}"),
                None => format!("{addr} was not asked"),
            });
        }
        if its.is_empty() && why.is_empty() {
            why.push("nobody knows where it is: add it to KISEKI_KEYSERVER_AUDIT_ADDRS".into());
        }
        for (addr, said) in its {
            match said.has {
                None => why.push(format!("it has not counted yet ({addr})")),
                Some((true, _)) => why.push(format!("it has something under these keys ({addr})")),
                Some((false, ago)) if ago > LASTS => {
                    why.push(format!("its last count is too old ({addr})"));
                }
                Some((false, _)) => {}
            }
            let is_shared = |other: &&Said| (other.node == node) != (other.fabric == said.fabric);
            let answers = self.at.values().filter_map(|said| said.as_ref().ok());
            if let Some(other) = answers.into_iter().find(is_shared) {
                why.push(format!(
                    "{} answers as node {node}, and {} as node {}",
                    said.fabric, other.fabric, other.node
                ));
            }
        }
        why
    }

    fn judge(&self, askers: &Askers, is_cancelled: bool) -> Result<(), String> {
        let answers = self.at.values().filter_map(|said| said.as_ref().ok());
        let fabric: BTreeSet<&str> = answers.clone().map(|said| said.fabric.as_str()).collect();
        let nodes = answers.map(|said| said.node);
        let nodes: BTreeSet<u64> = nodes.chain(self.named.keys().copied()).collect();
        let against = nodes.iter().map(|node| (node, self.against(*node)));
        let against = against.filter(|(_, why)| !why.is_empty());
        let against = against.map(|(node, why)| format!("node {node}: {}", why.join(", ")));
        let mut why: Vec<String> = against.collect();
        let named: BTreeSet<&String> = self.named.values().flatten().collect();
        // One of those to begin with, of which nobody knows which node it is.
        for (addr, said) in &self.at {
            if let (Err(e), false) = (said, named.contains(addr)) {
                why.push(format!("no answer from {addr}: {e}"));
            }
        }
        if self.too_many {
            why.push(format!("more than {AT_MOST} addresses are named"));
        }
        let failed = why.len() as u64;
        let done = nodes.iter().filter(|node| self.against(**node).is_empty());
        let done = done.count() as u64;
        why.extend(askers.others_than(&fabric));
        if nodes.is_empty() {
            why.push("no storage node has answered".into());
        }
        if is_cancelled {
            why.push("the retirement does not go on".into());
        }
        let is_ready = rewrap_ready_for_atomic_switch(done, failed, done + failed, is_cancelled);
        if is_ready && why.is_empty() {
            return Ok(());
        }
        let more = why.len().saturating_sub(SHOWN);
        why.truncate(SHOWN);
        if more > 0 {
            why.push(format!("and {more} more"));
        }
        Err(why.join("; "))
    }
}

/// So many reasons are enough to go on.
const SHOWN: usize = 8;

/// Whether nobody needs the epochs of `retirement` any more, by the word of each node now.
/// `is_cancelled`: it does not go on.
///
/// # Errors
/// Why that is not known.
pub async fn check(
    storage: &dyn Storage,
    askers: &Askers,
    retirement: Uuid,
    is_cancelled: bool,
) -> Result<(), String> {
    let told = ask_all(storage, retirement).await;
    told.judge(askers, is_cancelled)
}

#[cfg(test)]
mod tests;
