//! What a node says before a shard is split, or two are merged, that nobody asked for (ADR-033
//! §3b, ADR-034 §4a).

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use kiseki_common::ids::{NamespaceId, SequenceNumber, ShardId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::persistent::PersistentStoreError;
use kiseki_proto::v1 as pb;

use super::moves::{Here, OfVotes};
use super::quiet::{Pair, Quiet};
use super::Answer;

use crate::system_disk::{compute_capacity, NodeMetadataCapacity};

/// What a node answers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Says {
    /// Whether it has room for one more shard.
    pub(crate) room: bool,
    /// Which of the namespaces it knows as file systems. Also those of which it cannot tell.
    pub(crate) as_files: Vec<NamespaceId>,
    /// One for each pair that was asked about.
    pub(crate) pairs: Vec<OfPair>,
    /// What moves of votes go by. `None`: the node is of an older version.
    pub(crate) votes: Option<OfVotes>,
}

/// What a node is asked.
#[derive(Clone, Debug, Default)]
pub(crate) struct Question {
    /// Which of these it knows as file systems.
    pub(crate) namespaces: Vec<NamespaceId>,
    /// Whether these can be merged.
    pub(crate) pairs: Vec<AskedPair>,
    /// Whether it has room for so many new shards. 0: for one.
    pub(crate) shards: u32,
    /// Only what moves of votes go by is asked. Then nobody looks how much room there is.
    pub(crate) only_votes: bool,
}

impl Question {
    /// So long an answer may take. Splits are asked about once a minute, before all else; the
    /// hydrators have [`FOLLOWS_WITHIN`] of the time for pairs.
    pub(super) fn answer_within(&self) -> Duration {
        let is_of_a_split = self.pairs.is_empty() && self.shards == 0;
        Duration::from_secs(if is_of_a_split { 3 } else { 10 })
    }
}

/// So much of the disk each of several new shards has to find (measured: 0.25 MiB while it is
/// empty, ADR-033 §1a).
const OF_A_SHARD: u64 = 4 << 20;

/// Two shards that are to be merged, as a node is asked about them (ADR-034 §4a).
#[derive(Clone, Copy, Debug)]
pub(crate) struct AskedPair {
    pub(crate) pair: Pair,
    /// How far their leaders have come.
    pub(crate) upto: (SequenceNumber, SequenceNumber),
    /// For how long they must have been quiet.
    pub(crate) quiet: Duration,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OfPair {
    /// The node has applied both logs up to there, and can go on.
    pub(crate) follows: bool,
    /// It has seen both quiet for so long.
    pub(crate) is_quiet: bool,
}

impl AskedPair {
    pub(super) fn to_proto(self) -> pb::room_for_a_shard_request::Pair {
        let (lower, upper) = self.pair;
        pb::room_for_a_shard_request::Pair {
            lower: lower.0.as_bytes().to_vec(),
            upper: upper.0.as_bytes().to_vec(),
            lower_upto: self.upto.0 .0,
            upper_upto: self.upto.1 .0,
            quiet_ms: u64::try_from(self.quiet.as_millis()).unwrap_or(u64::MAX),
        }
    }

    /// `None`: it names no shards.
    pub(crate) fn from_proto(pair: &pb::room_for_a_shard_request::Pair) -> Option<Self> {
        let shard = |id| uuid::Uuid::from_slice(id).ok().map(ShardId);
        Some(Self {
            pair: (shard(&pair.lower)?, shard(&pair.upper)?),
            upto: (
                SequenceNumber(pair.lower_upto),
                SequenceNumber(pair.upper_upto),
            ),
            quiet: Duration::from_millis(pair.quiet_ms),
        })
    }
}

impl OfPair {
    pub(crate) fn to_proto(self) -> pb::room_for_a_shard_response::OfPair {
        pb::room_for_a_shard_response::OfPair {
            follows: self.follows,
            is_quiet: self.is_quiet,
        }
    }

    pub(super) fn from_proto(says: pb::room_for_a_shard_response::OfPair) -> Self {
        Self {
            follows: says.follows,
            is_quiet: says.is_quiet,
        }
    }
}

/// So long all hydrators together have to come as far as is asked.
const FOLLOWS_WITHIN: Duration = Duration::from_secs(2);

/// What a node needs for that.
#[derive(Clone)]
pub(crate) struct Room {
    pub(crate) compositions: Arc<CompositionStore>,
    /// Where a shard's files go: its log, and the writes that wait for it.
    pub(crate) dirs: Vec<PathBuf>,
    /// The soft limit of the system disk (`I-SF2`), in percent.
    pub(crate) soft_pct: u8,
    /// Which neighbours the node has seen quiet.
    pub(crate) quiet: Arc<Mutex<Quiet>>,
    pub(crate) votes: Here,
}

impl Room {
    /// Never held while something is waited for.
    pub(super) fn quiet(&self) -> MutexGuard<'_, Quiet> {
        self.quiet.lock().lock_or_die("by_itself.quiet")
    }

    /// [`Room::says`], as other nodes answer it.
    pub(crate) async fn answer(&self, asked: Question) -> Answer {
        let says = tokio::time::timeout(asked.answer_within(), self.says(asked)).await;
        says.map_or(Answer::Silent, Answer::Says)
    }

    /// Whether the node can split a shard of the namespaces, merge the pairs, or open so many
    /// new shards.
    pub(crate) async fn says(&self, asked: Question) -> Says {
        if asked.only_votes {
            return Says {
                votes: Some(self.votes.says()),
                ..Says::default()
            };
        }
        let has = self.has(asked.namespaces, asked.shards);
        let (mut says, pairs) = tokio::join!(has, self.of_pairs(&asked.pairs));
        says.pairs = pairs;
        says.votes = Some(self.votes.says());
        says
    }

    async fn of_pairs(&self, pairs: &[AskedPair]) -> Vec<OfPair> {
        let deadline = Instant::now() + FOLLOWS_WITHIN;
        let mut follows = vec![false; pairs.len()];
        loop {
            for (asked, follows) in pairs.iter().zip(&mut follows) {
                *follows = *follows || self.follows(asked);
            }
            if follows.iter().all(|follows| *follows) || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (quiet, now) = (self.quiet(), Instant::now());
        let of = pairs.iter().zip(follows).map(|(asked, follows)| {
            let since = quiet.since(asked.pair, now);
            let is_quiet = since.is_some_and(|since| since >= asked.quiet);
            OfPair { follows, is_quiet }
        });
        of.collect()
    }

    /// The upper hydrator stops at the join until the lower one is through (ADR-034 §2a). On a
    /// node on which that one is stuck, the readers of the other one would be stuck too.
    fn follows(&self, asked: &AskedPair) -> bool {
        let is_there = |shard, upto: SequenceNumber| {
            self.compositions.with_storage_locked(|rows| {
                let applied = rows.last_applied_seq(shard)?;
                let goes_on = !rows.halted(shard)? && rows.stuck_state(shard)?.is_none();
                Ok::<_, PersistentStoreError>(
                    goes_on && applied >= upto && applied >= rows.base_from(shard)?,
                )
            })
        };
        let there = [
            is_there(asked.pair.0, asked.upto.0),
            is_there(asked.pair.1, asked.upto.1),
        ];
        there.into_iter().all(|there| there.unwrap_or(false))
    }

    async fn has(&self, mut of: Vec<NamespaceId>, shards: u32) -> Says {
        let here = self.clone();
        // It runs `df`, and reads the store.
        let says = tokio::task::spawn_blocking(move || {
            of.retain(|ns| here.compositions.used_as_files(*ns).unwrap_or(true));
            Says {
                room: here.has_room(shards),
                as_files: of,
                ..Says::default()
            }
        });
        // No room, if it panics.
        says.await.unwrap_or_default()
    }

    fn has_room(&self, shards: u32) -> bool {
        let more = u64::from(shards.saturating_sub(1)) * OF_A_SHARD;
        let mut dirs = self.dirs.iter();
        dirs.all(|dir| is_below(&compute_capacity(dir, self.soft_pct, 100), more))
    }
}

/// A disk that does not say how full it is counts as one that has room.
fn is_below(disk: &NodeMetadataCapacity, more: u64) -> bool {
    disk.total_bytes == 0 || disk.used_bytes.saturating_add(more) < disk.soft_limit_bytes
}

#[cfg(test)]
mod tests {
    use kiseki_composition::persistent::HydrationBatch;
    use kiseki_composition::rights::JudgedBy;

    use super::*;

    fn about(pairs: Vec<AskedPair>) -> Question {
        Question {
            pairs,
            ..Question::default()
        }
    }

    fn of_files(namespace: NamespaceId) -> Question {
        Question {
            namespaces: vec![namespace],
            ..Question::default()
        }
    }

    #[test]
    fn who_is_asked_about_pairs_has_time_to_catch_up() {
        let pair = AskedPair {
            pair: (ShardId(uuid::Uuid::nil()), ShardId(uuid::Uuid::nil())),
            upto: (SequenceNumber(0), SequenceNumber(0)),
            quiet: Duration::ZERO,
        };
        assert!(about(vec![pair]).answer_within() > FOLLOWS_WITHIN * 4);
        let of_shards = Question {
            shards: 1,
            ..Question::default()
        };
        assert!(of_shards.answer_within() > Question::default().answer_within());
    }

    /// `I-L10`: many new shards need more than one does.
    #[test]
    fn room_is_asked_for_as_many_shards_as_there_will_be() {
        let disk = |used_bytes| NodeMetadataCapacity {
            total_bytes: 1 << 40,
            used_bytes,
            soft_limit_bytes: 1 << 30,
            ..compute_capacity(std::path::Path::new("/"), 50, 100)
        };
        let nearly = disk((1 << 30) - 8 * OF_A_SHARD);
        assert!(is_below(&nearly, 7 * OF_A_SHARD));
        assert!(!is_below(&nearly, 8 * OF_A_SHARD));
        let here = room(vec!["/".into()], 100);
        assert!(here.has_room(0) && here.has_room(1));
        assert!(!here.has_room(u32::MAX), "2^54 bytes");
    }

    /// To say how full the disk is takes a process, and this is asked by every node each minute.
    #[tokio::test]
    async fn who_asks_about_votes_hears_of_nothing_else() {
        let here = room(vec!["/".into()], 100);
        let asked = |only_votes| Question {
            only_votes,
            ..Question::default()
        };
        assert!(here.says(asked(false)).await.room);
        let says = here.says(asked(true)).await;
        assert!(!says.room);
        assert_eq!(says.votes, Some(here.votes.says()));
    }

    fn room(dirs: Vec<PathBuf>, soft_pct: u8) -> Room {
        Room {
            compositions: Arc::new(CompositionStore::new()),
            dirs,
            soft_pct,
            quiet: Arc::new(Mutex::new(Quiet::new(Duration::MAX, Duration::ZERO))),
            votes: Here::new(Some(true), false, 1),
        }
    }

    /// ADR-034 §4a: a node whose hydrator of either shard is behind or stuck is no place to join
    /// them on, and it answers for each pair.
    #[tokio::test]
    async fn a_node_says_whether_it_follows_both_logs() {
        const UPTO: SequenceNumber = SequenceNumber(5);
        let sid = |n| ShardId(uuid::Uuid::from_u128(n));
        let batch = |shard: u128, to, stuck, halted| HydrationBatch {
            shard_id: sid(shard),
            puts: vec![],
            removes: vec![],
            owned: vec![],
            name_ops: vec![],
            namespaces: vec![],
            new_last_applied_seq: SequenceNumber(to),
            stuck_state: Some(stuck),
            halted: Some(halted),
            migrated_chunk_evictions: vec![],
            gone: JudgedBy::default(),
            as_files: vec![],
        };
        let room = room(vec![], 100);
        let rows = Arc::clone(&room.compositions);
        let apply = |batch| {
            let applied = rows.with_storage_locked(|rows| rows.apply_hydration_batch(batch));
            applied.unwrap();
        };
        let says = |lower, upper| {
            let pair = (sid(lower), sid(upper));
            let asked = AskedPair {
                pair,
                upto: (UPTO, UPTO),
                quiet: Duration::ZERO,
            };
            AskedPair::from_proto(&asked.to_proto()).unwrap()
        };
        apply(batch(1, 5, None, false));
        apply(batch(2, 6, None, false));
        apply(batch(3, 4, None, false));
        apply(batch(4, 5, Some((SequenceNumber(6), 1)), false));
        apply(batch(5, 5, None, true));
        apply(batch(6, 5, None, false));
        let base = rows.with_storage_locked(|rows| rows.need_base(sid(6), SequenceNumber(9)));
        base.unwrap();
        let mut asked = vec![says(1, 2)];
        for bad in 3..=6 {
            asked.extend([says(1, bad), says(bad, 1)]);
        }
        let follows = |says: &Says| -> Vec<bool> { says.pairs.iter().map(|p| p.follows).collect() };
        let mut expected = vec![false; 9];
        expected[0] = true;
        let began = Instant::now();
        assert_eq!(follows(&room.says(about(asked)).await), expected);
        assert!(began.elapsed() < FOLLOWS_WITHIN * 2, "once for all of them");
        // One that is only a moment behind is waited for.
        let (late, ()) = tokio::join!(room.says(about(vec![says(1, 3)])), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            apply(batch(3, 5, None, false));
        });
        assert_eq!(follows(&late), [true]);
    }

    /// For as long as is asked.
    #[tokio::test]
    async fn a_node_says_whether_it_has_seen_both_quiet() {
        let pair = (
            ShardId(uuid::Uuid::from_u128(1)),
            ShardId(uuid::Uuid::from_u128(2)),
        );
        let room = room(vec![], 100);
        let hour = Duration::from_secs(3600);
        let then = Instant::now().checked_sub(hour).unwrap();
        let is_quiet = |quiet| {
            let room = &room;
            let asked = AskedPair {
                pair,
                upto: (SequenceNumber(0), SequenceNumber(0)),
                quiet,
            };
            async move { room.says(about(vec![asked])).await.pairs[0].is_quiet }
        };
        assert!(!is_quiet(Duration::ZERO).await);
        room.quiet().look(&[(pair, [[0; 32]; 3])].into(), then);
        assert!(is_quiet(hour).await);
        assert!(!is_quiet(hour + Duration::from_secs(60)).await);
    }

    #[tokio::test]
    async fn a_node_says_no_when_one_of_its_disks_is_at_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let of = NamespaceId(uuid::Uuid::from_u128(1));
        let says = |dirs, pct| async move { room(dirs, pct).says(of_files(of)).await };
        let here = dir.path().to_path_buf();
        let says_it = Here::new(Some(true), false, 1).says();
        let yes = Says {
            votes: Some(says_it),
            room: true,
            as_files: vec![],
            pairs: vec![],
        };
        assert_eq!(says(vec![here.clone()], 100).await, yes);
        assert_eq!(says(vec![], 0).await, yes);
        assert!(!says(vec![here.clone()], 0).await.room);
        assert!(!says(vec!["/dev/shm".into(), here], 0).await.room);
        // It does not say how full it is.
        assert!(says(vec!["/not/there".into()], 0).await.room);
    }
}
