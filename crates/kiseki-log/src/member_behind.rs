//! Which members of a shard answer, but are far behind its log (`I-L4`).
//!
//! The log keeps what they lack, and it keeps that in memory at every member. Nobody gives up
//! on a member that answers ([`crate::member_watch`]), so the operators have to hear of it.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use kiseki_common::ids::ShardId;

use crate::member_watch::Answer;
use crate::shard_kernel::is_consumer_stalled;

const DEFAULT_BEHIND: u64 = 100_000;
/// At most one warning per shard in this time.
const WARN_EVERY: Duration = Duration::from_secs(60);

/// `KISEKI_MEMBER_BEHIND_DELTAS`: a member that lacks more than so many deltas is reported.
fn most_behind(value: Option<&str>) -> u64 {
    value.map_or(DEFAULT_BEHIND, |v| {
        v.trim().parse().unwrap_or_else(|_| {
            tracing::warn!(
                value = v,
                default = DEFAULT_BEHIND,
                "KISEKI_MEMBER_BEHIND_DELTAS is not a number of deltas; using the default"
            );
            DEFAULT_BEHIND
        })
    })
}

fn gauge() -> &'static prometheus::IntGaugeVec {
    static G: std::sync::OnceLock<prometheus::IntGaugeVec> = std::sync::OnceLock::new();
    G.get_or_init(|| {
        prometheus::register_int_gauge_vec!(
            prometheus::Opts::new(
                "kiseki_log_member_behind_deltas",
                "How many deltas a member of a shard has not applied, as the shard's leader \
                 sees it. Only members that answer and lack more than \
                 KISEKI_MEMBER_BEHIND_DELTAS are listed. The shard's log keeps what they \
                 lack, at every member."
            ),
            &["shard", "member"],
        )
        .expect("kiseki-log: failed to register member_behind_deltas gauge")
    })
}

/// What a shard's leader says of its members while it leads.
pub(crate) struct Behind {
    shard: String,
    most: u64,
    told: BTreeMap<u64, u64>,
    warned: Option<Instant>,
}

impl Behind {
    pub fn new(shard: ShardId) -> Self {
        let most = std::env::var("KISEKI_MEMBER_BEHIND_DELTAS").ok();
        Self::more_than(most_behind(most.as_deref()), shard)
    }

    fn more_than(most: u64, shard: ShardId) -> Self {
        Self {
            shard: shard.0.to_string(),
            most,
            told: BTreeMap::new(),
            warned: None,
        }
    }

    /// The members that are far behind the log's `tip`, with how many deltas they lack.
    pub fn look(
        &mut self,
        answers: &[(u64, Answer)],
        tip: u64,
        now: Instant,
    ) -> &BTreeMap<u64, u64> {
        let far = answers.iter().filter_map(|(member, answer)| match answer {
            Answer::At(at) if is_consumer_stalled(*at, tip, self.most) => {
                Some((*member, tip.saturating_sub(*at)))
            }
            _ => None,
        });
        let far: BTreeMap<u64, u64> = far.collect();
        for member in self.told.keys().filter(|m| !far.contains_key(m)) {
            self.forget(*member);
        }
        for (member, lacks) in &far {
            let series = gauge().with_label_values(&[&self.shard, &member.to_string()]);
            series.set(i64::try_from(*lacks).unwrap_or(i64::MAX));
        }
        let is_due = |last| now.saturating_duration_since(last) >= WARN_EVERY;
        if !far.is_empty() && self.warned.is_none_or(is_due) {
            self.warned = Some(now);
            tracing::warn!(
                shard_id = %self.shard,
                lacking = ?far,
                "member(s) answer but are far behind the shard's log, which keeps what \
                 they lack (I-L4): see whether the node is overloaded or its disk slow",
            );
        }
        self.told = far;
        &self.told
    }

    fn forget(&self, member: u64) {
        let _ = gauge().remove_label_values(&[&self.shard, &member.to_string()]);
    }
}

/// The next leader says how it is from now on.
impl Drop for Behind {
    fn drop(&mut self) {
        for member in self.told.keys() {
            self.forget(*member);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Answer::{At, NoPosition, Silent};

    /// What the metrics say about the shard.
    fn told(shard: ShardId) -> Vec<(String, i64)> {
        use prometheus::core::Collector as _;
        let mut told = Vec::new();
        let all = gauge().collect();
        for series in all
            .iter()
            .flat_map(prometheus::proto::MetricFamily::get_metric)
        {
            let label = |name: &str| {
                let mut labels = series.get_label().iter();
                labels
                    .find(|l| l.name() == name)
                    .unwrap()
                    .value()
                    .to_owned()
            };
            if label("shard") == shard.0.to_string() {
                #[allow(clippy::cast_possible_truncation)]
                told.push((label("member"), series.get_gauge().value() as i64));
            }
        }
        told.sort();
        told
    }

    #[test]
    fn a_member_far_behind_is_told_until_it_has_caught_up() {
        let shard = ShardId(uuid::Uuid::from_u128(0xbe41));
        let now = Instant::now();
        let mut behind = Behind::more_than(10, shard);
        let answers = [(1, At(100)), (2, At(90)), (3, At(89)), (4, Silent)];
        assert_eq!(behind.look(&answers, 100, now), &[(3, 11)].into());
        assert_eq!(told(shard), [("3".to_owned(), 11)]);
        // It goes on, but the log goes faster.
        let answers = [(1, At(200)), (2, At(200)), (3, At(120)), (4, At(0))];
        assert_eq!(behind.look(&answers, 200, now), &[(3, 80), (4, 200)].into());
        let both = [("3".to_owned(), 80), ("4".to_owned(), 200)];
        assert_eq!(told(shard), both);
        // Who has applied more than this leader knows of is not behind.
        let answers = [(1, At(200)), (2, At(300)), (3, At(195)), (4, NoPosition)];
        assert!(behind.look(&answers, 200, now).is_empty());
        assert_eq!(told(shard), []);
        behind.look(&[(3, At(0))], 200, now);
        assert_eq!(told(shard).len(), 1);
        drop(behind);
        assert_eq!(told(shard), [], "it leads no longer");
    }

    #[test]
    fn the_limit_can_be_set() {
        assert_eq!(most_behind(None), 100_000);
        assert_eq!(most_behind(Some(" 7 ")), 7);
        assert_eq!(most_behind(Some("many")), 100_000);
    }
}
