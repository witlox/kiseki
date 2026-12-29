//! Where a shard's leader is asked for pins, or to end some: those that wait go into one command.
//! So pins share a position and the nodes' snapshots of it (ADR-060 D7), and whoever asks a lot
//! does not fill the log.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_common::locks::LockOrDie;
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::{AskedPin, PinEntry, PinId, MOST_PINS};
use crate::error::LogError;

/// There is so long between two commands at least.
const EVERY: Duration = Duration::from_millis(200);

/// For pins to be made. `None`: there is no room for that one.
pub(crate) type PinDesk = Desk<AskedPin, Option<PinEntry>>;
/// For pins to be ended.
pub(crate) type ReleaseDesk = Desk<(OrgId, PinId), ()>;

struct Waiting<A, M> {
    asked: A,
    answer: oneshot::Sender<Result<M, LogError>>,
}

/// `M` is the answer to an `A`.
pub(crate) struct Desk<A, M> {
    waiting: Mutex<Vec<Waiting<A, M>>>,
    /// Whose turn it is to send a command, and when the last one was sent.
    turn: Arc<tokio::sync::Mutex<Option<Instant>>>,
}

impl<A, M> Default for Desk<A, M> {
    fn default() -> Self {
        Self {
            waiting: Mutex::default(),
            turn: Arc::default(),
        }
    }
}

impl<A: Copy + Send + 'static, M: Send + 'static> Desk<A, M> {
    fn waiting(&self) -> MutexGuard<'_, Vec<Waiting<A, M>>> {
        self.waiting.lock().lock_or_die("pins.desk")
    }

    /// Those that somebody still waits for.
    fn take(&self) -> Vec<Waiting<A, M>> {
        let mut waiting = self.waiting();
        waiting.retain(|w| !w.answer.is_closed());
        let some = waiting.len().min(MOST_PINS);
        waiting.drain(..some).collect()
    }

    /// The command that was under way is done, or failed. What nobody waits for any more is in
    /// no later one.
    pub(crate) async fn settled(&self) {
        drop(self.turn.lock().await);
    }

    /// Ask for this. `commit` does it for those that wait then, this one or others, in one
    /// command, and has an answer for each.
    pub(crate) async fn ask<C, F>(self: &Arc<Self>, asked: A, commit: C) -> Result<M, LogError>
    where
        C: FnOnce(Vec<A>) -> F + Send + 'static,
        F: Future<Output = Result<Vec<M>, LogError>> + Send,
    {
        let (answer, mut made) = oneshot::channel();
        self.waiting().push(Waiting { asked, answer });
        let mut turn = tokio::select! {
            biased;
            made = &mut made => return made.unwrap_or(Err(LogError::Unavailable)),
            turn = Arc::clone(&self.turn).lock_owned() => turn,
        };
        if let Ok(made) = made.try_recv() {
            return made;
        }
        if let Some(last) = *turn {
            tokio::time::sleep_until(last + EVERY).await;
        }
        let desk = Arc::clone(self);
        // A task of its own: who asked can go away, and others wait for the same command.
        tokio::spawn(async move {
            let batch = desk.take();
            *turn = Some(Instant::now());
            match commit(batch.iter().map(|w| w.asked).collect()).await {
                Ok(made) => {
                    for (waiting, made) in batch.into_iter().zip(made) {
                        let _ = waiting.answer.send(Ok(made));
                    }
                }
                // Theirs is dropped, which says the same.
                Err(error) => tracing::debug!(%error, "what was asked about read pins is not done"),
            }
        });
        made.await.unwrap_or(Err(LogError::Unavailable))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_common::ids::{NamespaceId, SequenceNumber};
    use uuid::Uuid;

    fn asked(n: u128) -> AskedPin {
        AskedPin {
            id: Uuid::from_u128(n),
            tenant: OrgId(Uuid::from_u128(1)),
            namespace: NamespaceId(Uuid::from_u128(1)),
            ttl_ms: 1,
        }
    }

    /// The commands, by the ids in them, and when they were sent.
    type Sent = Arc<Mutex<Vec<(Vec<u128>, Instant)>>>;

    async fn commit(sent: Sent, asked: Vec<AskedPin>) -> Result<Vec<Option<PinEntry>>, LogError> {
        let ids: Vec<_> = asked.iter().map(|a| a.id.as_u128()).collect();
        let now = Instant::now();
        sent.lock().unwrap().push((ids, now));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut pins = crate::pins::Pins::default();
        let at = || (SequenceNumber(5), ([0; 32], [255; 32]), Vec::new());
        // The one with the number 9 finds no room.
        let made = asked.iter().map(|a| {
            let there = a.id.as_u128() != 9;
            there.then(|| pins.make(*a, at, 1)).flatten()
        });
        Ok(made.collect())
    }

    #[tokio::test(start_paused = true)] // Its times are exact, also on a busy machine.
    async fn those_that_wait_go_into_one_command() {
        let desk = Arc::new(PinDesk::default());
        let sent = Sent::default();
        let ask = |n| {
            let sent = Arc::clone(&sent);
            let desk = Arc::clone(&desk);
            tokio::spawn(async move { desk.ask(asked(n), |all| commit(sent, all)).await })
        };
        let first = ask(1);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let more: Vec<_> = (2..=9).map(ask).collect();
        let gone = ask(10);
        tokio::time::sleep(Duration::from_millis(10)).await;
        gone.abort();
        assert_eq!(first.await.unwrap().unwrap().unwrap().asked.id, asked(1).id);
        for (n, made) in (2..).zip(more) {
            let made = made.await.unwrap().unwrap();
            assert_eq!(made.map(|m| m.asked.id.as_u128()), (n != 9).then_some(n));
        }
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, [1]);
        assert_eq!(sent[1].0, (2..=9).collect::<Vec<_>>());
        assert!(sent[1].1 - sent[0].1 >= EVERY);
    }

    /// Who has sent the command goes away, and the others get their pins.
    #[tokio::test]
    async fn a_command_goes_on_without_who_sent_it() {
        let desk = Arc::new(PinDesk::default());
        let sent = Sent::default();
        let ask = |n| {
            let sent = Arc::clone(&sent);
            let desk = Arc::clone(&desk);
            tokio::spawn(async move { desk.ask(asked(n), |all| commit(sent, all)).await })
        };
        ask(1).await.unwrap().unwrap().unwrap();
        let (second, third) = (ask(2), ask(3));
        while sent.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        second.abort();
        assert_eq!(third.await.unwrap().unwrap().unwrap().asked.id, asked(3).id);
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn one_that_fails_is_told_and_the_next_goes_on() {
        let desk = Arc::new(PinDesk::default());
        let fails = desk.ask(asked(1), |_| async { Err(LogError::Unavailable) });
        assert!(matches!(fails.await, Err(LogError::Unavailable)));
        let sent = Sent::default();
        let made = desk.ask(asked(2), |all| commit(sent, all));
        assert!(made.await.unwrap().is_some());
    }
}
