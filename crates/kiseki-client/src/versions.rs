//! Which version of a file a mount reads, and which one the kernel's pages are of (ADR-031 §12 K3).
//!
//! Answers can overtake each other, so each question has a number, and each change of what is
//! known here is counted. Nothing in here waits or asks: who asks does so between two calls.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use kiseki_common::locks::LockOrDie as _;

use crate::client_cache_kernel::metadata_entry_is_fresh;

/// The number of a question that a server is about to be asked, about whatever file. Each is
/// higher than the one before.
pub(crate) fn next_question() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::SeqCst) + 1
}

/// The content of a file at one time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Version {
    pub(crate) number: u64,
    pub(crate) size: u64,
}

/// What a server is about to be asked. To be made before it is.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Question {
    number: u64,
    at: Instant,
    /// See [`State::forgotten`].
    forgotten: u64,
    /// How much of the last tenth of its time what it confirms does without, of 255.
    spread: u8,
}

/// What a read goes by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Now {
    Counts(Version),
    /// It has to be confirmed first.
    WasLast(Version),
    /// It has to be asked for strictly.
    Unknown,
}

/// A new handle.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Handle {
    /// No other has it.
    pub(crate) number: u64,
    /// How often writes had been lost.
    pub(crate) losses: u64,
    pub(crate) is_direct: bool,
}

/// What is known of the content.
#[derive(Debug)]
struct Known {
    version: Version,
    /// When the last question was asked whose answer was that it is this one.
    confirmed: Instant,
    spread: u8,
}

/// A handle that a program has the file open with.
#[derive(Debug)]
struct Open {
    losses: u64,
    /// With `O_DIRECT`: whoever reads with it wants no cache.
    is_direct: bool,
    /// The kernel was told to drop its pages. When it asks for something by this handle it has
    /// done so, and has none but of this version, if there were as many changes as now.
    drops: Option<(u64, u64)>,
}

#[derive(Debug, Default)]
struct State {
    known: Option<Known>,
    /// The version that all of the kernel's pages are of. `None`: that is not known.
    label: Option<u64>,
    /// How often `known` got another version, or none.
    changes: u64,
    /// How often this mount changed the file, or dropped all. What was asked before says nothing.
    forgotten: u64,
    /// The number of the strict question that `known` is from.
    strict: u64,
    /// The last question whose answer named a version by the way, and that version.
    seen: Option<(u64, u64)>,
    opens: HashMap<u64, Open>,
    /// See [`Versions::is_new`].
    told: Option<u64>,
}

impl State {
    fn change(&mut self, known: Option<Known>) {
        self.known = known;
        self.label = None;
        self.changes += 1;
    }

    fn number(&self) -> Option<u64> {
        self.known.as_ref().map(|known| known.version.number)
    }
}

/// The state of one file.
#[derive(Debug, Default)]
pub(crate) struct Versions(Mutex<State>);

impl Versions {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().lock_or_die("versions.state")
    }

    pub(crate) fn ask(&self) -> Question {
        self.ask_at(Instant::now(), uuid::Uuid::new_v4().as_bytes()[0])
    }

    fn ask_at(&self, at: Instant, spread: u8) -> Question {
        let state = self.state();
        Question {
            number: next_question(),
            at,
            forgotten: state.forgotten,
            spread,
        }
    }

    /// An answer that was given after all that was finished before the question. `None`: the
    /// file has no version now, since something of it is not stored.
    pub(crate) fn strict(&self, asked: Question, version: Option<Version>) {
        Self::learn(&mut self.state(), asked, version);
    }

    fn learn(state: &mut State, asked: Question, version: Option<Version>) {
        if asked.forgotten != state.forgotten || asked.number < state.strict {
            return;
        }
        // It can be from before what was seen since.
        let is_other = |(later, seen)| {
            asked.number < later && version.map(|version| version.number) != Some(seen)
        };
        if state.seen.is_some_and(is_other) {
            return;
        }
        state.strict = asked.number;
        match (&mut state.known, version) {
            (Some(known), Some(version)) if known.version.number == version.number => {
                Self::confirm(known, asked);
            }
            (None, None) => {}
            (_, version) => {
                let known = version.map(|version| Known {
                    version,
                    confirmed: asked.at,
                    spread: asked.spread,
                });
                state.change(known);
            }
        }
    }

    fn confirm(known: &mut Known, asked: Question) {
        if asked.at > known.confirmed {
            known.confirmed = asked.at;
            known.spread = asked.spread;
        }
    }

    /// An answer from a node that may be behind. Whether it confirms what is known. If not, it says
    /// nothing at all, and a strict one is needed.
    pub(crate) fn confirmed(&self, asked: Question, version: Option<u64>) -> bool {
        let mut state = self.state();
        if asked.forgotten != state.forgotten {
            return false;
        }
        match &mut state.known {
            Some(known) if version == Some(known.version.number) => {
                Self::confirm(known, asked);
                true
            }
            _ => false,
        }
    }

    /// What a read goes by that began at `now`, if a version counts for `ttl_ms`. What was asked
    /// since then counts for it in any case.
    pub(crate) fn at(&self, now: Instant, ttl_ms: u64) -> Now {
        let state = self.state();
        let Some(known) = &state.known else {
            return Now::Unknown;
        };
        // Not all files that were opened together are asked for together.
        let less = ttl_ms / 10 * u64::from(known.spread) / 255;
        let elapsed = now.saturating_duration_since(known.confirmed);
        // One that is just over is over.
        let elapsed = elapsed + Duration::from_micros(999);
        let elapsed = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        if metadata_entry_is_fresh(elapsed, ttl_ms - less) {
            Now::Counts(known.version)
        } else {
            Now::WasLast(known.version)
        }
    }

    /// This mount changes the file, or has just done so, or drops all that it has. What was asked
    /// before now says nothing any more.
    pub(crate) fn forget(&self) {
        let mut state = self.state();
        state.forgotten += 1;
        state.change(None);
    }

    /// A read was told of another version than it wanted.
    pub(crate) fn doubt(&self, version: Version) {
        let mut state = self.state();
        if state.number() == Some(version.number) {
            state.change(None);
        }
    }

    /// The server names this version of the file, to whom it may be that asks. If it is another one
    /// than was known, a strict question has to say which it is. `asked`: [`next_question`] before
    /// the server was asked.
    pub(crate) fn seen(&self, asked: u64, number: u64) {
        let mut state = self.state();
        if state.seen.is_none_or(|(before, _)| before < asked) {
            state.seen = Some((asked, number));
        }
        if state.number().is_some_and(|known| known != number) {
            state.change(None);
        }
    }

    /// Whether this was not called with `number` the last time.
    pub(crate) fn is_new(&self, number: u64) -> bool {
        self.state().told.replace(number) != Some(number)
    }

    /// The strict answer to an `open` is `version`. Whether the kernel may keep its pages. `reads`:
    /// it said also that who opens the file may read it.
    pub(crate) fn open(
        &self,
        asked: Question,
        version: Version,
        reads: bool,
        handle: Handle,
    ) -> bool {
        let mut state = self.state();
        if reads {
            Self::learn(&mut state, asked, Some(version));
        } else if state.number().is_some_and(|known| known != version.number) {
            state.change(None);
        }
        let number = version.number;
        let keeps = state.label == Some(number) && state.number() == Some(number);
        let drops = (!keeps).then_some((number, state.changes));
        let Handle {
            number,
            losses,
            is_direct,
        } = handle;
        let open = Open {
            losses,
            is_direct,
            drops,
        };
        state.opens.insert(number, open);
        keeps
    }

    /// The kernel uses `handle` for the first time or again, so it is past the `open`. Not to be
    /// called for a `release`, which comes also if it gave the `open` up.
    pub(crate) fn used(&self, handle: u64) {
        let mut state = self.state();
        let Some(open) = state.opens.get_mut(&handle) else {
            return;
        };
        if let Some((number, changes)) = open.drops.take() {
            if changes == state.changes && state.number() == Some(number) {
                state.label = Some(number);
            }
        }
    }

    /// How often writes had been lost when `handle` was opened. One that is not known hears of
    /// each loss.
    pub(crate) fn losses(&self, handle: u64) -> u64 {
        let state = self.state();
        state.opens.get(&handle).map_or(0, |open| open.losses)
    }

    pub(crate) fn is_direct(&self, handle: u64) -> bool {
        let state = self.state();
        state.opens.get(&handle).is_some_and(|open| open.is_direct)
    }

    pub(crate) fn closed(&self, handle: u64) {
        self.state().opens.remove(&handle);
    }
}

#[cfg(test)]
mod tests;
