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
//! - **The seal is ordered after every in-flight ack**: an ack holds the
//!   read side of `gate` from the seal check until it is durable, and
//!   [`SealableIntentStore::seal_and_pending`] takes the write side before
//!   it reads the pending set. Every ack therefore either lands before the
//!   seal and is in the returned set, or is refused.
//! - **Recovery restores** (the synchronous [`IntentStore::put`] and
//!   [`IntentStore::put_batch`]) are not acks and are not refused.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::intent::{IntentError, IntentStore, PerspectiveSeq, PutOutcome, WriteIntent};
use futures::future::BoxFuture;

/// An [`IntentStore`] that can be sealed against new acks (see the module
/// docs).
pub struct SealableIntentStore {
    inner: Arc<dyn IntentStore>,
    sealed: AtomicBool,
    gate: tokio::sync::RwLock<()>,
    marker: Option<PathBuf>,
}

impl SealableIntentStore {
    /// Wrap `inner`. `marker` is the durable seal file; a store whose
    /// marker exists opens sealed. `None` keeps the seal in memory only
    /// (volatile stores, whose intents do not survive a restart anyway).
    #[must_use]
    pub fn new(inner: Arc<dyn IntentStore>, marker: Option<PathBuf>) -> Self {
        let sealed = marker.as_ref().is_some_and(|m| m.exists());
        Self {
            inner,
            sealed: AtomicBool::new(sealed),
            gate: tokio::sync::RwLock::new(()),
            marker,
        }
    }

    /// Whether the store refuses new acks.
    #[must_use]
    pub fn is_sealed(&self) -> bool {
        self.sealed.load(Ordering::Acquire)
    }

    fn persist_marker(&self) -> Result<(), IntentError> {
        let Some(marker) = &self.marker else {
            return Ok(());
        };
        let io = |e: std::io::Error| IntentError::Fjall(format!("intent seal marker: {e}"));
        let f = std::fs::File::create(marker).map_err(io)?;
        f.sync_all().map_err(io)?;
        if let Some(dir) = marker.parent() {
            std::fs::File::open(dir)
                .and_then(|d| d.sync_all())
                .map_err(io)?;
        }
        Ok(())
    }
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
            if self.is_sealed() {
                return Err(IntentError::Sealed);
            }
            self.inner.submit_batch(intents).await
        })
    }

    fn seal_and_pending(&self) -> BoxFuture<'_, Result<Vec<WriteIntent>, IntentError>> {
        Box::pin(async move {
            let _seal = self.gate.write().await;
            if !self.is_sealed() {
                self.persist_marker()?;
                self.sealed.store(true, Ordering::Release);
            }
            self.inner.pending()
        })
    }

    fn pending(&self) -> Result<Vec<WriteIntent>, IntentError> {
        self.inner.pending()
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
        self.inner.flush()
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

    /// I-V3 (F2): a sealed store acks nothing new, keeps what it held, and
    /// the seal survives a reopen.
    #[tokio::test]
    async fn a_sealed_store_refuses_acks_and_stays_sealed_across_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("intents.sealed");
        let inner: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let store = SealableIntentStore::new(Arc::clone(&inner), Some(marker.clone()));

        store
            .submit_batch(vec![intent(1)])
            .await
            .expect("open store acks");
        let pending = store.seal_and_pending().await.expect("seal");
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

        let reopened = SealableIntentStore::new(inner, Some(marker));
        assert!(reopened.is_sealed(), "the seal did not survive a reopen");
        assert!(matches!(
            reopened.submit_batch(vec![intent(4)]).await,
            Err(IntentError::Sealed)
        ));
    }
}
