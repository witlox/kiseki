//! Retiring epochs of the system key (ADR-003 Rev 3, "Retiring an epoch").
//!
//! A rotation leaves what is stored under its old epoch. A cluster admin asks
//! that nothing needs the old epochs any more, and the storage nodes hear of it
//! with the current epoch. The entry here is only the request: it destroys no
//! key, and to begin or cancel one leaves every epoch usable.

use serde::{Deserialize, Serialize};

/// What a cluster admin asked for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retirement {
    /// Tells it from an earlier one that was cancelled.
    pub id: uuid::Uuid,
    /// This epoch and all before it.
    pub up_to: u64,
    /// The admin's identity.
    pub by: String,
    /// Why.
    pub reason: String,
    /// The leader's clock when it was asked for, ms since the epoch.
    pub at_ms: u64,
}

/// How long nobody may have anything under a retired epoch, unless the keyserver is told otherwise.
pub const DEFAULT_RETIRED_KEEP: std::time::Duration = std::time::Duration::from_secs(7 * 86_400);

/// Two words of the storage nodes that are further apart say nothing of the time between them.
pub const GAP_MS: u64 = 2 * 24 * 3_600_000;

/// One word stands for no more time than this before it. The nodes speak each hour, so what is more
/// is a time in which nobody knew, or a leader whose clock is ahead.
const PER_WORD_MS: u64 = 2 * 3_600_000;

/// For how long nobody has had anything under the epochs, as far as the storage nodes said.
///
/// The group keeps the times and not whether that is long enough: each member may have
/// another setting, and all must come to the same state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quiet {
    /// The first time that they said so, by the leader's clock.
    pub since_ms: u64,
    /// The last time.
    pub last_ms: u64,
    /// So much time their words cover.
    pub lasted_ms: u64,
}

impl Quiet {
    /// What holds after the nodes said at `at_ms` that they have something or nothing.
    #[must_use]
    pub fn after(now: Option<Self>, has_nothing: bool, at_ms: u64) -> Option<Self> {
        if !has_nothing {
            return None;
        }
        // Another leader's clock may be behind. Then no time has passed.
        let passed = |now: Self| at_ms.saturating_sub(now.last_ms);
        let now = now.filter(|now| passed(*now) <= GAP_MS);
        Some(Self {
            since_ms: now.map_or(at_ms, |now| now.since_ms),
            last_ms: at_ms,
            lasted_ms: now.map_or(0, |now| now.lasted_ms + passed(now).min(PER_WORD_MS)),
        })
    }

    /// Whether it was so for `keep_ms`, and still is at `now_ms`.
    #[must_use]
    pub const fn is_through(&self, keep_ms: u64, now_ms: u64) -> bool {
        self.lasted_ms >= keep_ms && now_ms.abs_diff(self.last_ms) <= GAP_MS
    }
}

/// Whether `wanted` takes the place of `ongoing`, where `current` is the
/// current epoch and `first` the earliest that there is.
///
/// # Errors
/// Why not.
pub fn may_begin(
    wanted: &Retirement,
    ongoing: Option<&Retirement>,
    first: u64,
    current: u64,
) -> Result<(), String> {
    if wanted.up_to >= current {
        return Err(format!(
            "epoch {} is not before the current one, {current}: rotate the key first",
            wanted.up_to
        ));
    }
    if wanted.up_to < first {
        return Err(format!(
            "there is no epoch up to {}: the first is {first}",
            wanted.up_to
        ));
    }
    // One that goes further takes in what the other was for.
    if let Some(ongoing) = ongoing.filter(|o| o.up_to >= wanted.up_to) {
        return Err(format!(
            "the epochs up to {} are being retired already: retirement {}",
            ongoing.up_to, ongoing.id
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up_to(up_to: u64) -> Retirement {
        Retirement {
            id: uuid::Uuid::from_u128(u128::from(up_to)),
            up_to,
            by: "CN=ops".into(),
            reason: "a laptop was lost".into(),
            at_ms: 1,
        }
    }

    #[test]
    fn only_what_is_before_the_current_epoch_can_be_retired() {
        assert_eq!(may_begin(&up_to(2), None, 1, 3), Ok(()));
        let why = may_begin(&up_to(3), None, 1, 3).unwrap_err();
        assert!(why.contains("rotate the key first"), "{why}");
        assert!(may_begin(&up_to(4), None, 1, 3).is_err());
        let why = may_begin(&up_to(1), None, 2, 3).unwrap_err();
        assert!(why.contains("the first is 2"), "{why}");
    }

    #[test]
    fn quiet_is_what_was_said_again_and_again() {
        const HOUR: u64 = 3_600_000;
        let said = |now, at| Quiet::after(now, true, at);
        let first = said(None, 100 * HOUR);
        let quiet = |since: u64, last: u64, lasted: u64| {
            Some(Quiet {
                since_ms: since * HOUR,
                last_ms: last * HOUR,
                lasted_ms: lasted * HOUR,
            })
        };
        assert_eq!(first, quiet(100, 100, 0));
        let mut now = first;
        for at in 101..=106 {
            now = said(now, at * HOUR);
        }
        assert_eq!(now, quiet(100, 106, 6));
        let through = |keep: u64, at: u64| now.unwrap().is_through(keep, at);
        assert!(through(6 * HOUR, 106 * HOUR) && !through(6 * HOUR + 1, 106 * HOUR));
        // Nobody has said anything for a while, or the clock of whoever is asked is wrong.
        assert!(through(0, 154 * HOUR) && !through(0, 154 * HOUR + 1));
        assert!(through(0, 58 * HOUR) && !through(0, 58 * HOUR - 1));

        // What nobody saw does not count, whether nobody spoke or a clock went ahead.
        let later = said(now, 130 * HOUR);
        assert_eq!(later, quiet(100, 130, 8));
        // A clock that is behind adds nothing, and time goes on from there.
        let behind = said(later, 107 * HOUR);
        assert_eq!(behind, quiet(100, 107, 8));
        assert_eq!(said(behind, 108 * HOUR), quiet(100, 108, 9));
        // After too long it begins anew.
        assert_eq!(said(now, 154 * HOUR), quiet(100, 154, 8));
        assert_eq!(said(now, 155 * HOUR), quiet(155, 155, 0));
        assert_eq!(Quiet::after(now, false, 107 * HOUR), None);
    }

    #[test]
    fn a_second_one_has_to_go_further() {
        let ongoing = up_to(2);
        assert!(may_begin(&up_to(1), Some(&ongoing), 1, 4).is_err());
        // Whoever has lost the id hears it again.
        let why = may_begin(&up_to(2), Some(&ongoing), 1, 4).unwrap_err();
        assert!(why.contains(&ongoing.id.to_string()), "{why}");
        assert_eq!(may_begin(&up_to(3), Some(&ongoing), 1, 4), Ok(()));
    }
}
