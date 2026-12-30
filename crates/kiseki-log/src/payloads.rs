//! I-SF5: the bytes of small objects on a member that catches up by a Raft
//! snapshot.
//!
//! A small object's sealed bytes travel in the log entry that creates it, and
//! each member writes them to its small-object store when it applies the
//! entry. A snapshot stands for entries the member never sees and does not
//! carry the bytes: it would outgrow a Raft message (GH #220). So the member
//! notes that it may lack some ([`PayloadMark`]) and asks the others for them
//! ([`serve`]). While the note is there, the member does not count as one that
//! holds the shard's data (`RaftShardStore::base_holders`).

use std::collections::HashSet;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use kiseki_common::ids::ShardId;
use kiseki_common::inline_store::{InlineKey, InlineStore};
use kiseki_common::locks::LockOrDie as _;

/// The name under which a member tells others that payloads may be missing,
/// beside its consumer positions. Pruning does not look at it.
pub(crate) const PAYLOADS_OWED: &str = "payloads_owed";

/// Payload bytes in one answer. The first payload is sent whatever its size.
const ANSWER_BYTES: usize = 4 << 20;

/// How long one member may take to answer.
const MEMBER_TIMEOUT: Duration = Duration::from_secs(5);

/// Keys that one request may name.
pub(crate) const REQUEST_KEYS: usize = 1024;

/// A payload and the key it is stored under.
pub type Payload = ([u8; 32], serde_bytes::ByteBuf);

/// What became of the payloads that this node lacked.
#[derive(Debug)]
pub struct Fetched {
    /// Those that no member sent.
    pub left: Vec<[u8; 32]>,
    /// No other member seems to have them: one that says it has everything
    /// was asked, or all were.
    pub nowhere: bool,
    /// The members that did not answer, or could not be asked. One of them
    /// may have what the others lost.
    pub silent: std::collections::BTreeSet<String>,
}

/// One member's answer.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Answer {
    /// The member has the payloads of every delta up to here. `None` if it may
    /// lack some itself.
    pub(crate) holds_upto: Option<u64>,
    /// Those asked for that it has, or the first part of them.
    pub(crate) found: Vec<Payload>,
}

/// What a member answers from.
#[derive(Clone)]
pub struct Source {
    pub(crate) store: Arc<dyn InlineStore>,
    /// See [`Answer::holds_upto`].
    pub(crate) holds_upto: Arc<dyn Fn() -> BoxFuture<'static, Option<u64>> + Send + Sync>,
}

impl Source {
    pub(crate) async fn answer(self, keys: Vec<[u8; 32]>) -> io::Result<Answer> {
        // First: what it has up to here is in the store by now.
        let holds_upto = (self.holds_upto)().await;
        let found = tokio::task::spawn_blocking(move || serve(self.store.as_ref(), &keys)).await;
        Ok(Answer {
            holds_upto,
            found: found.map_err(io::Error::other)??,
        })
    }
}

/// How a member met a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Heard {
    /// It did not answer all of it.
    No,
    /// It answered, and may lack payloads too.
    Some,
    /// It answered, and has the payloads of every delta that matters.
    All,
}

/// Ask the member at `addr` for `missing`, and `keep` what it sends. The rest
/// is returned. A member that fails once is not asked further.
pub(crate) async fn ask_member(
    addr: &str,
    shard: ShardId,
    upto: u64,
    missing: Vec<[u8; 32]>,
    keep: &(dyn Fn(Vec<Payload>) -> BoxFuture<'static, io::Result<()>> + Sync),
) -> io::Result<(Vec<[u8; 32]>, Heard)> {
    let mut left = Vec::new();
    let mut heard = Heard::All;
    for keys in missing.chunks(REQUEST_KEYS) {
        let mut ask = keys.to_vec();
        while heard != Heard::No && !ask.is_empty() {
            let answer = crate::intent_sync::fetch_inline_payloads(addr, shard, &ask);
            let answer = match tokio::time::timeout(MEMBER_TIMEOUT, answer).await {
                Ok(Ok(answer)) => answer,
                other => {
                    tracing::debug!(shard = %shard.0, addr, ?other, "payloads: member did not answer");
                    heard = Heard::No;
                    break;
                }
            };
            if answer.holds_upto.is_none_or(|p| p < upto) {
                heard = Heard::Some;
            }
            let asked: HashSet<[u8; 32]> = ask.iter().copied().collect();
            let mut found = answer.found;
            found.retain(|(k, _)| asked.contains(k));
            if found.is_empty() {
                break;
            }
            let sent: HashSet<[u8; 32]> = found.iter().map(|(k, _)| *k).collect();
            keep(found).await?;
            ask.retain(|k| !sent.contains(k));
        }
        left.append(&mut ask);
    }
    Ok((left, heard))
}

/// The answer to a request for payloads: those of `keys` this node has, up to
/// [`ANSWER_BYTES`]. A caller asks again for the rest.
pub(crate) fn serve(store: &dyn InlineStore, keys: &[[u8; 32]]) -> io::Result<Vec<Payload>> {
    let mut answer: Vec<Payload> = Vec::new();
    let mut size = 0;
    for key in keys.iter().take(REQUEST_KEYS) {
        let Some(bytes) = store.get(&InlineKey::Object(*key))? else {
            continue;
        };
        size += bytes.len();
        if size > ANSWER_BYTES && !answer.is_empty() {
            break;
        }
        answer.push((*key, bytes.into()));
    }
    Ok(answer)
}

/// Whether this node may lack payloads of a shard, and up to which delta
/// position. Kept in a file, so that a restart does not forget it.
#[derive(Debug)]
pub(crate) struct PayloadMark {
    path: PathBuf,
    upto: Mutex<Option<u64>>,
    /// Payloads other members have sent since this process started.
    pub fetched: AtomicU64,
    /// How often [`Self::owe`] was called since then.
    pub noted: AtomicU64,
}

impl PayloadMark {
    /// The mark kept beside the snapshot at `snapshot`.
    pub fn open(snapshot: &Path) -> io::Result<Arc<Self>> {
        let mut path = snapshot.as_os_str().to_owned();
        path.push(".payloads");
        let path = PathBuf::from(path);
        let upto = match std::fs::read_to_string(&path) {
            // Unreadable: something is owed, up to wherever the log is.
            Ok(s) => Some(s.trim().parse().unwrap_or(u64::MAX)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Ok(Arc::new(Self {
            path,
            upto: Mutex::new(upto),
            fetched: AtomicU64::new(0),
            noted: AtomicU64::new(0),
        }))
    }

    pub fn owed(&self) -> Option<u64> {
        *self.upto.lock().lock_or_die("payloads.mark")
    }

    /// Note durably that payloads of the deltas up to `upto` may be missing.
    pub fn owe(&self, upto: u64) -> io::Result<()> {
        let mut now = self.upto.lock().lock_or_die("payloads.mark");
        let upto = now.map_or(upto, |n| n.max(upto));
        // First, so that it holds for this process if the disk is full.
        *now = Some(upto);
        self.noted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let new = self.path.with_extension("payloads-new");
        let mut file = std::fs::File::create(&new)?;
        write!(file, "{upto}")?;
        file.sync_all()?;
        std::fs::rename(&new, &self.path)?;
        if let Some(dir) = self.path.parent() {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }

    /// Everything up to `upto` is here. Nothing changes if more was noted
    /// meanwhile.
    pub fn settle(&self, upto: u64) -> io::Result<()> {
        let mut now = self.upto.lock().lock_or_die("payloads.mark");
        if *now == Some(upto) {
            std::fs::remove_file(&self.path)?;
            *now = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Store(Mutex<std::collections::HashMap<InlineKey, Vec<u8>>>);

    impl InlineStore for Store {
        fn put(&self, key: &InlineKey, data: &[u8]) -> io::Result<bool> {
            let old = self.0.lock().unwrap().insert(*key, data.to_vec());
            Ok(old.is_none())
        }
        fn get(&self, key: &InlineKey) -> io::Result<Option<Vec<u8>>> {
            Ok(self.0.lock().unwrap().get(key).cloned())
        }
        fn delete(&self, key: &InlineKey) -> io::Result<bool> {
            Ok(self.0.lock().unwrap().remove(key).is_some())
        }
    }

    #[test]
    fn an_answer_is_bounded_and_never_empty_while_there_is_something_to_send() {
        let store = Store::default();
        let keys: Vec<[u8; 32]> = (0..4).map(|i| [i; 32]).collect();
        store
            .put(&InlineKey::Object(keys[1]), &vec![1; ANSWER_BYTES + 1])
            .unwrap();
        store.put(&InlineKey::Object(keys[2]), b"small").unwrap();
        let sent = |keys: &[[u8; 32]]| -> Vec<u8> {
            let answer = serve(&store, keys).unwrap();
            answer.iter().map(|(k, _)| k[0]).collect()
        };
        assert_eq!(sent(&keys), [1]);
        assert_eq!(sent(&[keys[0], keys[2], keys[3]]), [2]);
        assert_eq!(sent(&[keys[0]]), Vec::<u8>::new());
    }

    #[test]
    fn a_mark_outlives_a_restart_and_settles_only_what_it_was_read_as() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("shard-1.snapshot");
        let mark = PayloadMark::open(&snapshot).unwrap();
        assert_eq!(mark.owed(), None);
        mark.owe(7).unwrap();
        mark.owe(5).unwrap();
        assert_eq!(PayloadMark::open(&snapshot).unwrap().owed(), Some(7));
        // A second snapshot came while a pass for the first ran.
        mark.owe(9).unwrap();
        mark.settle(7).unwrap();
        assert_eq!(mark.owed(), Some(9));
        mark.settle(9).unwrap();
        assert_eq!(mark.owed(), None);
        assert_eq!(PayloadMark::open(&snapshot).unwrap().owed(), None);
        std::fs::write(dir.path().join("shard-1.snapshot.payloads"), "?").unwrap();
        assert_eq!(PayloadMark::open(&snapshot).unwrap().owed(), Some(u64::MAX));
    }
}
