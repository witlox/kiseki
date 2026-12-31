//! How much the log of a shard takes in a second, over a longer time (`I-L6`).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use kiseki_log::shard::TakenIn;

/// What a replica took in, look by look.
#[derive(Debug)]
pub(super) struct Rate {
    last: (Instant, TakenIn),
    /// How long each piece of time was, and the bytes in it. Together they are as long as the
    /// window, or not yet.
    pieces: VecDeque<(Duration, u64)>,
    /// Small objects are kept out of the log, and the log took in too much when that began.
    kept_out: bool,
    was_low: bool,
}

impl Rate {
    pub(super) fn new(now: Instant, taken: TakenIn, is_low: bool) -> Self {
        Self {
            last: (now, taken),
            pieces: VecDeque::new(),
            kept_out: false,
            was_low: is_low,
        }
    }

    /// The replica has taken in `taken` until `now`. `is_low`: only the smallest objects go into
    /// the log now. `ceiling`: how many bytes a second are too many.
    ///
    /// The log can be ahead of the clock: a replica that catches up takes in an hour in a
    /// minute. So the time is that of the one that went further.
    pub(super) fn look(
        &mut self,
        now: Instant,
        taken: TakenIn,
        is_low: bool,
        ceiling: u64,
        window: Duration,
    ) {
        let (at, before) = std::mem::replace(&mut self.last, (now, taken));
        let of_log = match before.log_ms {
            0 => 0,
            ms => taken.log_ms.saturating_sub(ms),
        };
        let time = now.duration_since(at).max(Duration::from_millis(of_log));
        let mut bytes = taken.bytes.saturating_sub(before.bytes);
        let at_ceiling = in_time(ceiling, time);
        if is_low && !self.was_low {
            self.kept_out = bytes >= at_ceiling;
        }
        self.kept_out &= is_low;
        self.was_low = is_low;
        if self.kept_out {
            bytes = bytes.max(at_ceiling);
        }
        self.pieces.push_back((time, bytes));
        while let Some((first, _)) = self.pieces.front() {
            if self.time().saturating_sub(*first) < window {
                break;
            }
            self.pieces.pop_front();
        }
    }

    fn time(&self) -> Duration {
        self.pieces.iter().map(|(time, _)| *time).sum()
    }

    /// Bytes a second. `None`: it was not looked at for a whole `window` yet.
    pub(super) fn per_second(&self, window: Duration) -> Option<u64> {
        let time = self.time();
        let bytes: u128 = self.pieces.iter().map(|(_, b)| u128::from(*b)).sum();
        let millis = time.as_millis().max(1);
        (time >= window).then(|| u64::try_from(bytes * 1000 / millis).unwrap_or(u64::MAX))
    }
}

/// `rate` bytes a second for `time`.
fn in_time(rate: u64, time: Duration) -> u64 {
    let bytes = u128::from(rate) * time.as_millis() / 1000;
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(60);

    /// Ten seconds a look; `(bytes, the log's milliseconds, whether the threshold is low)`.
    fn after(looks: &[(u64, u64, bool)]) -> Option<u64> {
        let start = Instant::now();
        let of = |(bytes, log_ms, _): (u64, u64, bool)| TakenIn { bytes, log_ms };
        let mut rate = Rate::new(start, of(looks[0]), looks[0].2);
        for (n, look) in (1u64..).zip(&looks[1..]) {
            let now = start + Duration::from_secs(10 * n);
            rate.look(now, of(*look), look.2, 1000, WINDOW);
        }
        rate.per_second(WINDOW)
    }

    fn steady(looks: u64, each: u64) -> Vec<(u64, u64, bool)> {
        (0..=looks).map(|n| (n * each, 0, false)).collect()
    }

    #[test]
    fn it_is_the_mean_of_a_whole_window_and_of_no_more() {
        assert_eq!(after(&steady(5, 10_000)), None);
        assert_eq!(after(&steady(6, 10_000)), Some(1000));
        let mut busy_before = steady(6, 10_000);
        busy_before.extend([(60_000, 0, false); 3]);
        assert_eq!(after(&busy_before), Some(500));
        busy_before.extend([(60_000, 0, false); 3]);
        assert_eq!(after(&busy_before), Some(0));
        // It was opened anew.
        assert_eq!(after(&[(9000, 0, false), (0, 0, false)]), None);
    }

    /// An hour of the log in a minute is not a busy minute.
    #[test]
    fn who_catches_up_is_not_busy() {
        let hour = 3_600_000;
        let looks: Vec<_> = (0..=6)
            .map(|n| (n * 600_000, 1 + n * hour, false))
            .collect();
        assert_eq!(after(&looks), Some(166));
        // What the log says first is no time that went by.
        assert_eq!(after(&[(0, 0, false), (1, hour, false)]), None);
    }

    /// The log looks quiet while small objects are kept out of it because it was busy, and is
    /// quiet when they are kept out for a full disk.
    #[test]
    fn a_log_that_is_spared_for_a_while_counts_as_busy() {
        let looks = |first| {
            let mut looks = vec![(0, 0, false), (first, 0, true)];
            looks.extend([(first, 0, true); 5]);
            looks
        };
        assert_eq!(after(&looks(12_000)), Some((12_000 + 50_000) / 60));
        assert_eq!(after(&looks(9_999)), Some(9_999 / 60));
        let mut over = looks(12_000);
        over.extend([(12_000, 0, false); 3]);
        assert_eq!(after(&over), Some(500));
        // Nobody saw why they are kept out.
        assert_eq!(after(&[(0, 0, true); 7]), Some(0));
    }
}
