//! How long a shard's pruning waits for a member it cannot reach (I-L4,
//! GH #540).
//!
//! Pruning passes no member's hydrator. A member that is gone would hold
//! every shard's log for ever, so one that nobody has heard from for
//! [`member_wait`] is left out of the round. It comes back through a shard
//! base (ADR-040 §D6.2).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use kiseki_common::ids::ShardId;

use crate::member_behind::Behind;

/// How long a node may answer reads on one confirmation of its position,
/// whatever staleness a namespace prefers. The gateway caps its bound here.
pub const READ_CONFIRMATION_MAX: Duration = Duration::from_secs(10);

/// While a member is left out, the boundary stays at or below the log's tip
/// of this long ago. The leader may be unable to reach a member that can
/// still reach the leader: a confirmation that member got since then names
/// that tip or a later one, and one it got before has expired. So whatever
/// it still answers from is not behind the boundary.
const TIP_AGE: Duration = Duration::from_secs(2 * READ_CONFIRMATION_MAX.as_secs());

const DEFAULT_MEMBER_WAIT_S: u64 = 86_400;

/// `KISEKI_PRUNE_MEMBER_WAIT_S`; `None` (0) waits for ever.
pub(crate) fn member_wait() -> Option<Duration> {
    parse_member_wait(std::env::var("KISEKI_PRUNE_MEMBER_WAIT_S").ok().as_deref())
}

fn parse_member_wait(value: Option<&str>) -> Option<Duration> {
    let secs = value.map_or(DEFAULT_MEMBER_WAIT_S, |v| {
        v.trim().parse().unwrap_or_else(|_| {
            tracing::warn!(
                value = v,
                default = DEFAULT_MEMBER_WAIT_S,
                "KISEKI_PRUNE_MEMBER_WAIT_S is not a number of seconds; using the default"
            );
            DEFAULT_MEMBER_WAIT_S
        })
    });
    (secs != 0).then(|| Duration::from_secs(secs))
}

/// What a member said when it was asked for its position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Its slowest consumer has applied this position.
    At(u64),
    /// It has no position yet, or this node does not know where to ask.
    NoPosition,
    /// It did not answer.
    Silent,
}

/// The shard's membership, as far as a round needs it.
pub(crate) struct Voters<'a> {
    pub ids: &'a BTreeSet<u64>,
    /// Voters are being changed: which of them are a majority is not settled.
    pub changing: bool,
}

/// What one round may do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Round {
    /// Wait for these members.
    Wait(Vec<u64>),
    /// Every position the boundary must not pass, and the members left out.
    Bounds {
        positions: Vec<u64>,
        left_out: Vec<u64>,
    },
}

/// The leader's record of when it last heard from each member. It belongs
/// to one leadership: a new leader starts it again.
pub(crate) struct MemberWatch {
    wait: Option<Duration>,
    heard: BTreeMap<u64, Instant>,
    /// The log's tip as earlier rounds saw it, oldest first. At most one
    /// entry is older than [`TIP_AGE`].
    tips: VecDeque<(Instant, u64)>,
    /// When a waiting round, or a member left out, was last warned about.
    pub warned: Option<Instant>,
    /// Those that answer and are far behind.
    pub behind: Behind,
}

impl MemberWatch {
    pub fn new(shard: ShardId, wait: Option<Duration>) -> Self {
        Self {
            wait,
            heard: BTreeMap::new(),
            tips: VecDeque::new(),
            warned: None,
            behind: Behind::new(shard),
        }
    }

    /// The wait in seconds, 0 for ever, as it is configured.
    pub fn wait_secs(&self) -> u64 {
        self.wait.map_or(0, |w| w.as_secs())
    }

    /// Judge one round. `acked` is when each member last acknowledged Raft
    /// traffic; `tip` is the tip of the log this leader has applied.
    pub fn judge(
        &mut self,
        now: Instant,
        answers: &[(u64, Answer)],
        acked: &BTreeMap<u64, Instant>,
        voters: &Voters<'_>,
        tip: u64,
    ) -> Round {
        self.tips.push_back((now, tip));
        while self.tips.get(1).is_some_and(|(t, _)| *t + TIP_AGE <= now) {
            self.tips.pop_front();
        }
        self.heard
            .retain(|id, _| answers.iter().any(|(m, _)| m == id));
        for (id, answer) in answers {
            let heard = self.heard.entry(*id).or_insert(now);
            if *answer != Answer::Silent {
                *heard = now;
            } else if let Some(at) = acked.get(id) {
                *heard = (*heard).max(*at);
            }
        }

        let mut positions = Vec::new();
        let mut held_by = Vec::new();
        let mut left_out = Vec::new();
        for (id, answer) in answers {
            match answer {
                Answer::At(p) => positions.push(*p),
                Answer::Silent if self.gave_up_on(*id, now) => left_out.push(*id),
                Answer::Silent | Answer::NoPosition => held_by.push(*id),
            }
        }
        if !held_by.is_empty() {
            return Round::Wait(held_by);
        }
        if left_out.is_empty() {
            return Round::Bounds {
                positions,
                left_out,
            };
        }
        // What is pruned must still be held by a quorum of voters.
        let holding = voters.ids.iter().filter(|v| !left_out.contains(v)).count();
        let old_tip = self
            .tips
            .front()
            .filter(|(t, _)| *t + TIP_AGE <= now)
            .map(|(_, tip)| *tip);
        match old_tip {
            Some(old_tip) if !voters.changing && 2 * holding > voters.ids.len() => {
                positions.push(old_tip);
                Round::Bounds {
                    positions,
                    left_out,
                }
            }
            _ => Round::Wait(left_out),
        }
    }

    fn gave_up_on(&self, id: u64, now: Instant) -> bool {
        self.wait
            .zip(self.heard.get(&id))
            .is_some_and(|(wait, heard)| now.saturating_duration_since(*heard) >= wait)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Answer::{At, NoPosition, Silent};

    const WAIT: Duration = Duration::from_secs(3600);

    struct Clock {
        watch: MemberWatch,
        start: Instant,
        voters: BTreeSet<u64>,
        changing: bool,
        acked: BTreeMap<u64, Instant>,
    }

    impl Clock {
        fn new(wait: Option<Duration>) -> Self {
            Self {
                watch: MemberWatch::new(ShardId(uuid::Uuid::nil()), wait),
                start: Instant::now(),
                voters: [1, 2, 3].into(),
                changing: false,
                acked: BTreeMap::new(),
            }
        }

        fn at(&self, secs: u64) -> Instant {
            self.start + Duration::from_secs(secs)
        }

        fn round(&mut self, secs: u64, answers: [Answer; 4], tip: u64) -> Round {
            let answers: Vec<_> = (1..).zip(answers).collect();
            let now = self.at(secs);
            let voters = Voters {
                ids: &self.voters,
                changing: self.changing,
            };
            self.watch.judge(now, &answers, &self.acked, &voters, tip)
        }
    }

    fn bounds(positions: &[u64], left_out: &[u64]) -> Round {
        Round::Bounds {
            positions: positions.to_vec(),
            left_out: left_out.to_vec(),
        }
    }

    #[test]
    fn the_wait_is_a_day_unless_set_and_zero_is_for_ever() {
        let day = Some(Duration::from_secs(86_400));
        assert_eq!(parse_member_wait(None), day);
        assert_eq!(parse_member_wait(Some("60")), Some(Duration::from_secs(60)));
        assert_eq!(parse_member_wait(Some("0")), None);
        assert_eq!(parse_member_wait(Some("a day")), day);
    }

    #[test]
    fn a_silent_member_holds_the_boundary_until_the_wait_is_over() {
        let mut c = Clock::new(Some(WAIT));
        let all = [At(9), At(8), At(7), At(3)];
        assert_eq!(c.round(0, all, 9), bounds(&[9, 8, 7, 3], &[]));
        let silent = [At(50), At(50), At(50), Silent];
        assert_eq!(c.round(3599, silent, 50), Round::Wait(vec![4]));
        // Bounded by the tip of the last round that is old enough, not by
        // the tip of a moment ago.
        assert_eq!(c.round(3600, silent, 60), bounds(&[50, 50, 50, 9], &[4]));
        assert_eq!(c.round(3619, silent, 70), bounds(&[50, 50, 50, 50], &[4]));
        assert_eq!(c.round(3620, silent, 80), bounds(&[50, 50, 50, 60], &[4]));
        // It answers again, far behind: it holds the boundary at once.
        assert_eq!(c.round(3621, all, 80), bounds(&[9, 8, 7, 3], &[]));
        assert_eq!(c.round(7220, silent, 90), Round::Wait(vec![4]));
    }

    #[test]
    fn without_a_wait_a_silent_member_holds_the_boundary_for_ever() {
        let mut c = Clock::new(None);
        c.round(0, [At(9); 4], 9);
        let year = 365 * 86_400;
        let got = c.round(year, [At(9), At(9), At(9), Silent], 9);
        assert_eq!(got, Round::Wait(vec![4]));
    }

    #[test]
    fn a_member_that_is_there_holds_the_boundary_whatever_its_age() {
        let mut c = Clock::new(Some(WAIT));
        c.round(0, [At(9); 4], 9);
        // It answers, but its hydrator has no position.
        let halted = [At(9), At(9), At(9), NoPosition];
        assert_eq!(c.round(9000, halted, 9), Round::Wait(vec![4]));
        // It does not answer this question, but it still acknowledges Raft.
        c.acked.insert(4, c.at(17_000));
        let silent = [At(9), At(9), At(9), Silent];
        assert_eq!(c.round(18_000, silent, 9), Round::Wait(vec![4]));
        assert_eq!(c.round(20_600, silent, 9), bounds(&[9, 9, 9, 9], &[4]));
    }

    #[test]
    fn a_new_leader_starts_the_wait_again() {
        let mut c = Clock::new(Some(WAIT));
        c.start += Duration::from_secs(90_000);
        let silent = [At(9), At(9), At(9), Silent];
        // An acknowledgement from an earlier leadership does not shorten it.
        c.acked
            .insert(4, c.start.checked_sub(Duration::from_secs(80_000)).unwrap());
        assert_eq!(c.round(0, silent, 9), Round::Wait(vec![4]));
        assert_eq!(c.round(3599, silent, 9), Round::Wait(vec![4]));
        assert_eq!(c.round(3600, silent, 9), bounds(&[9, 9, 9, 9], &[4]));
    }

    #[test]
    fn a_quorum_of_voters_must_hold_what_is_pruned() {
        let mut c = Clock::new(Some(WAIT));
        c.round(0, [At(9); 4], 9);
        // A learner's position does not make up for a voter's.
        let two_gone = [At(9), Silent, Silent, At(9)];
        assert_eq!(c.round(9000, two_gone, 9), Round::Wait(vec![2, 3]));
        let one_gone = [At(9), At(9), Silent, At(9)];
        c.changing = true;
        assert_eq!(c.round(9001, one_gone, 9), Round::Wait(vec![3]));
        c.changing = false;
        assert_eq!(c.round(9002, one_gone, 9), bounds(&[9, 9, 9, 9], &[3]));
    }

    #[test]
    fn a_member_is_not_left_out_before_an_old_tip_is_known() {
        let mut c = Clock::new(Some(Duration::from_secs(1)));
        let silent = [At(9), At(9), At(9), Silent];
        c.round(0, silent, 5);
        assert_eq!(c.round(19, silent, 9), Round::Wait(vec![4]));
        assert_eq!(c.round(20, silent, 9), bounds(&[9, 9, 9, 5], &[4]));
    }
}
