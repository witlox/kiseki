//! I-V3 (adversary F2): a sealable intent store.
//!
//! The recovery gather's overlap argument (`N − min_acks + 1` views meet
//! every ack quorum) holds only while every ack quorum lies inside the
//! current voter set. A voter removed by a drain may hold the only copies
//! outside it of an acked intent, and a gateway with a stale view may keep
//! fanning intents to it after removal.
//!
//! So before a voter is removed, the shard leader **seals** its intent
//! store. A sealed store refuses every new ack, which in this codebase is
//! every [`IntentStore::submit_batch`]: the producer's local copy and the
//! inbound `intent_put`. It still serves gathers. The leader then folds
//! the sealed store's pending set into the log before `remove_member`.
//!
//! - **The seal is durable**: a marker file, fsynced together with its
//!   directory, so a restart does not reopen the store for acks.
//! - **The leader lifts it** once the voter is seen to stay (ADR-047 R3-9).
//!   The marker has the stamp of the last request, so that one which comes
//!   late changes nothing.
//! - **The seal is ordered after every in-flight ack**: an ack holds the
//!   read side of `gate` from the seal check until it is durable, and
//!   [`IntentStore::seal_and_view`] takes the write side before
//!   it reads the pending set. Every ack therefore either lands before the
//!   seal and is in the returned set, or is refused.
//! - **Recovery restores** (the synchronous [`IntentStore::put`] and
//!   [`IntentStore::put_batch`]) are not acks and are not refused.
//!
//! The store is also where a voter's durable record ([`crate::voter`]) meets
//! its acks: its promise is raised under the same write side, so an ack comes
//! before the view that answers a round, or is refused (ADR-047 R3-2).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::fence::{FenceOrder, FenceStamp, Fences};
use crate::intent::{IntentError, IntentStore, PerspectiveSeq, PutOutcome, WriteIntent};
use crate::voter::{wall_ms, Applied, Opening, Voter, VoterView};
use futures::future::BoxFuture;
use kiseki_common::ids::ShardId;
use kiseki_common::locks::LockOrDie;
use serde::{Deserialize, Serialize};

/// How long a clean stop waits for the acks being given.
const STOP_WAIT: Duration = Duration::from_secs(1);

/// How long a voter waits for the acks that are being given before it notes a
/// split. The shard's supervisor waits with it, and asks again.
const NOTE_WAIT: Duration = Duration::from_millis(200);

/// What a leader asked last about the seal, as the marker has it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
struct Seal {
    sealed: bool,
    /// `None`: a leader of an older version asked. Nobody can tell whether a
    /// lift is later than that.
    stamp: Option<FenceStamp>,
}

impl Seal {
    /// A marker of an older version is empty. One that cannot be read counts
    /// as such a one: a seal too many loses nothing.
    fn open(marker: &std::path::Path) -> Self {
        match std::fs::read(marker) {
            Ok(bytes) => postcard::from_bytes(&bytes).unwrap_or(Self {
                sealed: true,
                stamp: None,
            }),
            Err(e) => Self {
                sealed: e.kind() != std::io::ErrorKind::NotFound,
                stamp: None,
            },
        }
    }
}

/// An [`IntentStore`] that can be sealed against new acks (see the module
/// docs).
pub struct SealableIntentStore {
    inner: Arc<dyn IntentStore>,
    /// What `seal` says, for the acks.
    sealed: AtomicBool,
    seal: Mutex<Seal>,
    stopped: AtomicBool,
    gate: tokio::sync::RwLock<()>,
    marker: Option<PathBuf>,
    voter: Mutex<Voter>,
    fences: Mutex<Fences>,
    /// The time the settled floors of the node's shards have reached. It
    /// counts as the node's clock where the wall clock is behind it, or a
    /// correction of the clocks backwards would stop the acks.
    settled_ms: Arc<AtomicU64>,
}

impl SealableIntentStore {
    /// Wrap a store that does not outlive the process.
    #[must_use]
    pub fn volatile(inner: Arc<dyn IntentStore>) -> Self {
        Self {
            inner,
            sealed: AtomicBool::new(false),
            seal: Mutex::default(),
            stopped: AtomicBool::new(false),
            gate: tokio::sync::RwLock::new(()),
            marker: None,
            voter: Mutex::default(),
            fences: Mutex::default(),
            settled_ms: Arc::default(),
        }
    }

    /// Wrap the durable `inner`, whose files are at `path`. The seal is the
    /// file `path.sealed` beside them.
    /// The voter's record is `path.voter`.
    ///
    /// # Errors
    /// The record cannot be read or stored. The voter must not serve then.
    pub fn open(
        inner: Arc<dyn IntentStore>,
        path: &std::path::Path,
        opening: Opening,
        settled_ms: Arc<AtomicU64>,
    ) -> std::io::Result<Self> {
        let marker = path.with_extension("sealed");
        let seal = Seal::open(&marker);
        Ok(Self {
            sealed: AtomicBool::new(seal.sealed),
            seal: Mutex::new(seal),
            marker: Some(marker),
            voter: Mutex::new(Voter::open(path.with_extension("voter"), opening)?),
            settled_ms,
            ..Self::volatile(inner)
        })
    }

    /// Whether the store refuses new acks.
    #[must_use]
    pub fn is_sealed(&self) -> bool {
        self.sealed.load(Ordering::Acquire)
    }

    fn voter(&self) -> MutexGuard<'_, Voter> {
        self.voter.lock().lock_or_die("intent_seal.voter")
    }

    fn fences(&self) -> MutexGuard<'_, Fences> {
        self.fences.lock().lock_or_die("intent_seal.fences")
    }

    /// This voter's view, with what is pending or what `pending` says.
    fn answer(
        &self,
        pending: impl FnOnce(&dyn IntentStore) -> Result<Vec<WriteIntent>, IntentError>,
    ) -> Result<VoterView, IntentError> {
        // Before the pending set: an ack that a note did not stop is in it.
        let barred = self.voter().barred();
        let pending = pending(&*self.inner)?;
        let view = self.voter().view(pending, self.is_sealed());
        Ok(VoterView {
            fenced: self.fenced(),
            settled_ms: self.settled_ms.load(Ordering::Acquire),
            barred,
            ..view
        })
    }

    /// Keep the fences in the file at `path`, which has to be on the disk of
    /// the shard's Raft log ([`crate::fence`]).
    ///
    /// # Errors
    /// The file cannot be read. The voter must not serve then.
    pub fn with_fences_at(mut self, path: PathBuf) -> std::io::Result<Self> {
        self.fences = Mutex::new(Fences::open(path)?);
        Ok(self)
    }

    fn seal(&self) -> MutexGuard<'_, Seal> {
        self.seal.lock().lock_or_die("intent_seal.seal")
    }

    /// Store `seal`, and go by it. Under the write side of `gate`.
    fn set_seal(&self, seal: Seal) -> Result<(), IntentError> {
        let mut now = self.seal();
        if *now != seal {
            if let Some(marker) = &self.marker {
                let bytes = postcard::to_stdvec(&seal).map_err(std::io::Error::other)?;
                kiseki_common::durable_file::replace(marker, &bytes)?;
            }
            *now = seal;
        }
        self.sealed.store(seal.sealed, Ordering::Release);
        Ok(())
    }
}

fn late() -> std::io::Error {
    std::io::Error::other("a later request about the seal was seen")
}

impl IntentStore for SealableIntentStore {
    fn put(&self, intent: WriteIntent) -> Result<PutOutcome, IntentError> {
        self.inner.put(intent)
    }

    fn put_batch(&self, intents: Vec<WriteIntent>) -> Result<Vec<PutOutcome>, IntentError> {
        self.inner.put_batch(intents)
    }

    fn submit_batch(
        &self,
        intents: Vec<WriteIntent>,
    ) -> BoxFuture<'_, Result<Vec<PutOutcome>, IntentError>> {
        Box::pin(async move {
            let _ack = self.gate.read().await;
            if self.is_sealed() || self.stopped.load(Ordering::Acquire) {
                return Err(IntentError::Sealed);
            }
            let now = wall_ms().max(self.settled_ms.load(Ordering::Acquire));
            let accepted: Vec<bool> = {
                let voter = self.voter();
                let accepts = |i: &WriteIntent| voter.accepts(i, now);
                intents.iter().map(accepts).collect()
            };
            let mut keep = accepted.iter().copied();
            let mut intents = intents;
            intents.retain(|_| keep.next().unwrap_or(false));
            let mut stored = self.inner.submit_batch(intents).await?.into_iter();
            let answer = |accepted| {
                let outcome = if accepted { stored.next() } else { None };
                outcome.unwrap_or(PutOutcome::Refused)
            };
            Ok(accepted.into_iter().map(answer).collect())
        })
    }

    fn seal_and_view(
        &self,
        stamp: Option<FenceStamp>,
    ) -> BoxFuture<'_, Result<VoterView, IntentError>> {
        Box::pin(async move {
            let _acks = self.gate.write().await;
            let now = *self.seal();
            let is_late = stamp.is_some() && stamp < now.stamp;
            if is_late && !now.sealed {
                return Err(late().into());
            }
            if !is_late {
                let sealed = true;
                self.set_seal(Seal { sealed, stamp })?;
            }
            self.answer(|inner| inner.pending())
        })
    }

    fn lift_seal(&self, stamp: FenceStamp) -> BoxFuture<'_, Result<(), IntentError>> {
        Box::pin(async move {
            let _acks = self.gate.write().await;
            let now = *self.seal();
            if !now.sealed {
                return Ok(());
            }
            if now.stamp.is_none_or(|sealed| sealed >= stamp) {
                return Err(late().into());
            }
            let stamp = Some(stamp);
            self.set_seal(Seal {
                sealed: false,
                stamp,
            })
        })
    }

    fn set_fence(&self, order: FenceOrder) -> Result<(), IntentError> {
        Ok(self.fences().set(order)?)
    }

    fn fenced(&self) -> Vec<u64> {
        self.fences().fenced()
    }

    fn view(
        &self,
        promise: Option<PerspectiveSeq>,
    ) -> BoxFuture<'_, Result<VoterView, IntentError>> {
        Box::pin(async move {
            if let Some(floor) = promise {
                let _acks = self.gate.write().await;
                self.voter().promise(floor)?;
            }
            // Acks given since are in it too, which does no harm.
            self.answer(|inner| inner.pending())
        })
    }

    fn applied<'a>(&'a self, here: &'a Applied) -> BoxFuture<'a, Result<(), IntentError>> {
        Box::pin(async move {
            // An ack that is being given comes before the note, or is refused.
            let has_to_bar = self.voter().has_to_bar(here);
            let _acks = if has_to_bar {
                let gate = tokio::time::timeout(NOTE_WAIT, self.gate.write()).await;
                Some(gate.map_err(|_| {
                    self.voter().reach(here.floor);
                    std::io::Error::from(std::io::ErrorKind::TimedOut)
                })?)
            } else {
                None
            };
            Ok(self.voter().applied(here)?)
        })
    }

    fn awaits_birth(&self) -> Option<ShardId> {
        self.voter().awaits_birth()
    }

    fn loss(&self) -> Option<u64> {
        self.voter().loss()
    }

    fn restored(&self, loss: u64) -> Result<(), IntentError> {
        Ok(self.voter().restored(loss)?)
    }

    fn stop(&self) -> Result<(), IntentError> {
        self.stopped.store(true, Ordering::Release);
        let began = Instant::now();
        // An ack that is being given holds the read side.
        let _acks = loop {
            match self.gate.try_write() {
                Ok(acks) => break acks,
                Err(_) if began.elapsed() < STOP_WAIT => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return Err(IntentError::Sealed),
            }
        };
        self.flush()?;
        Ok(self.voter().stopped()?)
    }

    fn pending(&self) -> Result<Vec<WriteIntent>, IntentError> {
        self.inner.pending()
    }

    fn pending_about(&self, keys: &[[u8; 32]]) -> Result<Vec<WriteIntent>, IntentError> {
        self.inner.pending_about(keys)
    }

    fn seqs_about(&self, keys: &[[u8; 32]]) -> Result<Vec<PerspectiveSeq>, IntentError> {
        self.inner.seqs_about(keys)
    }

    fn view_about(&self, keys: &[[u8; 32]]) -> Result<VoterView, IntentError> {
        self.answer(|inner| inner.pending_about(keys))
    }

    fn pending_seqs(&self) -> Result<Vec<PerspectiveSeq>, IntentError> {
        self.inner.pending_seqs()
    }

    fn next_pending_seq(&self) -> Result<Option<PerspectiveSeq>, IntentError> {
        self.inner.next_pending_seq()
    }

    fn last_pending_seq(&self) -> Result<Option<PerspectiveSeq>, IntentError> {
        self.inner.last_pending_seq()
    }

    fn prune(&self, up_to: PerspectiveSeq) -> Result<(), IntentError> {
        self.inner.prune(up_to)
    }

    fn remove_seq(&self, seq: PerspectiveSeq) -> Result<(), IntentError> {
        self.inner.remove_seq(seq)
    }

    fn remove_seqs(&self, seqs: &[PerspectiveSeq]) -> Result<(), IntentError> {
        self.inner.remove_seqs(seqs)
    }

    fn flush(&self) -> Result<(), IntentError> {
        // After a failed sync the system may drop what it could not write.
        self.inner.flush().inspect_err(|_| {
            if let Err(e) = self.voter().lose() {
                tracing::error!(error = %e, "intent voter record not stored; acknowledging nothing");
            }
        })
    }

    fn pending_len(&self) -> Result<usize, IntentError> {
        self.inner.pending_len()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::intent::InMemIntentStore;

    fn intent(ms: u64) -> WriteIntent {
        crate::intent::test_intent(ms)
    }

    fn open(dir: &tempfile::TempDir, inner: &Arc<dyn IntentStore>) -> SealableIntentStore {
        let opening = Opening {
            boot: [1; 16],
            new_log: true,
            synced_puts: false,
            child_of: None,
        };
        let path = dir.path().join("intents");
        SealableIntentStore::open(Arc::clone(inner), &path, opening, Arc::default()).unwrap()
    }

    /// I-L17: the shard's supervisor calls this. It must not hang with an ack
    /// that hangs, and the note comes later than the floor then.
    #[tokio::test]
    async fn a_note_does_not_wait_for_ever_for_an_ack() {
        let dir = tempfile::tempdir().unwrap();
        let inner: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let store = open(&dir, &inner);
        let here = Applied {
            floor: Some(intent(3).perspective_seq),
            index: 7,
            to_cut: Some(crate::voter::Bar {
                number: 5,
                from: [0; 32],
                index: 7,
            }),
            ..Applied::default()
        };
        let ack = store.gate.read().await;
        let noted = tokio::time::timeout(Duration::from_secs(5), store.applied(&here));
        noted.await.expect("it hangs").unwrap_err();
        assert_eq!(store.view(None).await.unwrap().barred, [0; 0]);
        assert!(!store.voter().accepts(&intent(3), wall_ms()));
        assert!(store.voter().accepts(&intent(4), wall_ms()));
        drop(ack);
        store.applied(&here).await.unwrap();
        assert_eq!(store.view(None).await.unwrap().barred, [5]);
        assert!(!store.voter().accepts(&intent(4), wall_ms()));
    }

    /// I-L16: once a voter has answered a round, it acknowledges nothing the
    /// round has settled, also not what it holds. The others sent with it are
    /// acknowledged, and a restore is not refused.
    #[tokio::test]
    async fn a_promise_refuses_late_intents_and_only_those() {
        let dir = tempfile::tempdir().unwrap();
        let inner: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let store = open(&dir, &inner);
        store.submit_batch(vec![intent(3)]).await.unwrap();
        let view = store.view(Some(intent(5).perspective_seq)).await.unwrap();
        assert_eq!(view.pending.len(), 1);
        assert_eq!(view.promise, Some(intent(5).perspective_seq));

        let sent = [3, 6, 4, 5, 7].map(intent).to_vec();
        let kept = store.submit_batch(sent).await.unwrap();
        let kept: Vec<bool> = kept.iter().map(|o| o.is_held()).collect();
        assert_eq!(kept, [false, true, false, false, true]);
        store.put(intent(4)).unwrap();
        assert_eq!(inner.pending_len().unwrap(), 4);

        // The floor that was applied here binds without a promise.
        let here = Applied {
            floor: Some(intent(7).perspective_seq),
            ..Applied::default()
        };
        store.applied(&here).await.unwrap();
        let kept = store.submit_batch([7, 8].map(intent).to_vec()).await;
        let kept: Vec<bool> = kept.unwrap().iter().map(|o| o.is_held()).collect();
        assert_eq!(kept, [false, true]);

        // The time the floors have reached counts where it is ahead.
        let far = intent(wall_ms() + 60_000);
        let refused = store.submit_batch(vec![far.clone()]).await.unwrap();
        assert!(!refused[0].is_held());
        store
            .settled_ms
            .store(wall_ms() + 50_000, Ordering::Release);
        let kept = store.submit_batch(vec![far]).await.unwrap();
        assert!(kept[0].is_held());
    }

    /// A store that cannot sync.
    struct Unsyncable(InMemIntentStore);

    impl IntentStore for Unsyncable {
        fn put(&self, intent: WriteIntent) -> Result<PutOutcome, IntentError> {
            self.0.put(intent)
        }
        fn pending(&self) -> Result<Vec<WriteIntent>, IntentError> {
            self.0.pending()
        }
        fn next_pending_seq(&self) -> Result<Option<PerspectiveSeq>, IntentError> {
            self.0.next_pending_seq()
        }
        fn prune(&self, up_to: PerspectiveSeq) -> Result<(), IntentError> {
            self.0.prune(up_to)
        }
        fn remove_seq(&self, seq: PerspectiveSeq) -> Result<(), IntentError> {
            self.0.remove_seq(seq)
        }
        fn flush(&self) -> Result<(), IntentError> {
            Err(IntentError::Sealed)
        }
        fn pending_len(&self) -> Result<usize, IntentError> {
            self.0.pending_len()
        }
    }

    /// A stopped store acknowledges nothing, so it can say that nothing it
    /// answered is unsynced, and a reboot after it is no loss.
    #[tokio::test]
    async fn a_reboot_after_a_clean_stop_loses_nothing() {
        let reboot = |inner: Arc<dyn IntentStore>, stops: bool| async move {
            let dir = tempfile::tempdir().unwrap();
            let store = open(&dir, &inner);
            if stops {
                let _ = store.stop();
                store.submit_batch(vec![intent(1)]).await.unwrap_err();
            }
            let opening = Opening {
                boot: [2; 16],
                new_log: false,
                synced_puts: false,
                child_of: None,
            };
            let path = dir.path().join("intents");
            let store = SealableIntentStore::open(inner, &path, opening, Arc::default());
            store.unwrap().loss()
        };
        let good = || Arc::new(InMemIntentStore::new());
        assert_eq!(reboot(good(), true).await, None);
        assert_eq!(reboot(good(), false).await, Some(1));
        let bad = Arc::new(Unsyncable(InMemIntentStore::new()));
        assert_eq!(reboot(bad, true).await, Some(2), "the sync and the boot");
    }

    /// I-V3: what the store could not sync may be gone.
    #[test]
    fn a_failed_sync_is_a_loss() {
        let dir = tempfile::tempdir().unwrap();
        let inner: Arc<dyn IntentStore> = Arc::new(Unsyncable(InMemIntentStore::new()));
        let store = open(&dir, &inner);
        assert_eq!(store.loss(), None);
        store.flush().unwrap_err();
        assert_eq!(store.loss(), Some(1));
        store.restored(1).unwrap();
        assert_eq!(store.loss(), None);
    }

    /// I-V3 (F2): a sealed store acks nothing new, keeps what it held, and
    /// the seal survives a reopen.
    #[tokio::test]
    async fn a_sealed_store_refuses_acks_and_stays_sealed_across_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let inner: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let store = open(&dir, &inner);

        store
            .submit_batch(vec![intent(1)])
            .await
            .expect("open store acks");
        let pending = store.seal_and_view(None).await.expect("seal").pending;
        assert_eq!(
            pending.len(),
            1,
            "the seal returns what was acked before it"
        );
        assert!(
            matches!(
                store.submit_batch(vec![intent(2)]).await,
                Err(IntentError::Sealed)
            ),
            "a sealed store acked"
        );
        assert_eq!(inner.pending_len().unwrap(), 1);
        // A recovery restore is not an ack.
        store.put(intent(3)).expect("restore into a sealed store");

        let reopened = open(&dir, &inner);
        assert!(reopened.is_sealed(), "the seal did not survive a reopen");
        assert!(matches!(
            reopened.submit_batch(vec![intent(4)]).await,
            Err(IntentError::Sealed)
        ));
    }

    /// ADR-047 R3-9: a voter that stays acknowledges again, also after a
    /// restart. What was asked before the last seal does not lift it.
    #[tokio::test]
    async fn a_seal_is_lifted_by_a_later_request_only() {
        let dir = tempfile::tempdir().unwrap();
        let inner: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let store = open(&dir, &inner);
        let at = |term, request| FenceStamp { term, request };

        store.seal_and_view(Some(at(2, 7))).await.unwrap();
        for early in [at(1, 9), at(2, 6), at(2, 7)] {
            store.lift_seal(early).await.unwrap_err();
        }
        assert!(open(&dir, &inner).is_sealed());
        store.lift_seal(at(2, 8)).await.unwrap();
        for store in [&store, &open(&dir, &inner)] {
            assert!(!store.is_sealed());
            // The seal that was lifted comes once more, late.
            store.seal_and_view(Some(at(2, 7))).await.unwrap_err();
            assert!(!store.is_sealed());
        }
        store.submit_batch(vec![intent(1)]).await.unwrap();

        // A seal that is there stays, and keeps the later of two stamps.
        store.seal_and_view(Some(at(3, 2))).await.unwrap();
        store.seal_and_view(Some(at(3, 1))).await.unwrap();
        store.lift_seal(at(3, 2)).await.unwrap_err();
        assert!(store.is_sealed());
    }

    /// Nobody knows how old the seal of an older version is, so nothing lifts
    /// it, until a leader that says when seals the store again.
    #[tokio::test]
    async fn a_seal_without_a_stamp_stays() {
        let inner: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        for marker in [&[][..], &[9]] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("intents.sealed"), marker).unwrap();
            let store = open(&dir, &inner);
            assert!(store.is_sealed());
            let late = FenceStamp {
                term: u64::MAX,
                request: 1,
            };
            store.lift_seal(late).await.unwrap_err();
            assert!(open(&dir, &inner).is_sealed());
            let again = FenceStamp {
                term: 1,
                request: 1,
            };
            store.seal_and_view(Some(again)).await.unwrap();
            store.lift_seal(late).await.unwrap();
            assert!(!store.is_sealed());
        }
    }
}
