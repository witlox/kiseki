//! What a voter may say of the intents it holds (ADR-047 R3-3).
//!
//! An intent is acknowledged once `min_acks` voters hold it, and each syncs
//! its store shortly after, not before. A voter that lost power can therefore
//! be without an intent it was counted for. It must not vouch for its pending
//! set then, until the others have filled it in.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::intent::{PerspectiveSeq, WriteIntent};

/// How far a sequence may be ahead of a voter's clock (ADR-047 R3-3).
pub(crate) const MAX_AHEAD_MS: u64 = 20_000;

/// A voter's answer to a gather.
#[derive(Clone, Debug, Default)]
pub struct VoterView {
    /// Its pending intents, ascending.
    pub pending: Vec<WriteIntent>,
    /// `Some`: it may be without intents it was counted for. The number
    /// tells this loss from others.
    pub loss: Option<u64>,
    /// It acknowledges nothing at or below this.
    pub promise: Option<PerspectiveSeq>,
    /// It acknowledges nothing any more: it is being removed.
    pub sealed: bool,
    /// Its wall clock.
    pub wall_ms: u64,
    /// The voters it has fenced ([`crate::fence`]).
    pub fenced: Vec<u64>,
}

/// How a node opens the store of a shard it hosts.
#[derive(Clone, Copy, Debug)]
pub struct Opening {
    /// The machine's current boot ([`boot_id`]).
    pub boot: [u8; 16],
    /// The shard's Raft log is new on this node. Then a new store lost
    /// nothing: the shard is new, or the voter lost its disk and does not
    /// vote.
    pub new_log: bool,
    /// Every put is synced before it is answered.
    pub synced_puts: bool,
}

/// What a voter keeps of itself, as one file that is replaced durably.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
struct Record {
    boot: [u8; 16],
    /// Nothing that was answered is unsynced, whatever happens next.
    synced: bool,
    /// How many losses there were.
    losses: u64,
    /// The last loss is not made good yet.
    incomplete: bool,
    promise: Option<PerspectiveSeq>,
}

/// A voter's durable record.
#[derive(Debug, Default)]
pub(crate) struct Voter {
    /// `None` for a store that does not outlive the process.
    path: Option<PathBuf>,
    record: Record,
    /// The record could not be stored. The voter must acknowledge nothing.
    broken: bool,
    /// The shard's floor as applied here. It binds like a promise, and needs
    /// no write of its own: the Raft log has it.
    floor: Option<PerspectiveSeq>,
}

impl Voter {
    /// Open the record at `path` and settle, in one durable write, whether
    /// the store may have lost anything.
    pub(crate) fn open(path: PathBuf, opening: Opening) -> io::Result<Self> {
        let old = match std::fs::read(&path) {
            Ok(bytes) => Some(postcard::from_bytes::<Record>(&bytes).map_err(|e| {
                let why = format!(
                    "{} is damaged: {e}. Without it this voter counts as one that lost intents, \
                     and may forget what it promised: remove it only while all other voters are up",
                    path.display()
                );
                io::Error::new(io::ErrorKind::InvalidData, why)
            })?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let lost = match &old {
            Some(old) => !old.synced && old.boot != opening.boot,
            None => !opening.new_log,
        };
        let mut record = old.unwrap_or_default();
        record.boot = opening.boot;
        record.synced = opening.synced_puts;
        record.losses += u64::from(lost);
        record.incomplete |= lost;
        kiseki_common::durable_file::replace(&path, &encode(&record)?)?;
        Ok(Self {
            path: Some(path),
            record,
            broken: false,
            floor: None,
        })
    }

    /// Change the record durably. If that fails, the voter is broken.
    fn change(&mut self, change: impl FnOnce(&mut Record)) -> io::Result<()> {
        let mut new = self.record.clone();
        change(&mut new);
        if new == self.record {
            return Ok(());
        }
        if let Some(path) = &self.path {
            let stored = encode(&new).and_then(|b| kiseki_common::durable_file::replace(path, &b));
            self.broken |= stored.is_err();
            stored?;
        }
        self.record = new;
        Ok(())
    }

    /// Acknowledge nothing at or below `floor` from now on.
    pub(crate) fn promise(&mut self, floor: PerspectiveSeq) -> io::Result<()> {
        self.change(|r| r.promise = r.promise.max(Some(floor)))
    }

    /// The shard's floor was applied here.
    pub(crate) fn settled(&mut self, floor: Option<PerspectiveSeq>) {
        self.floor = self.floor.max(floor);
    }

    /// Answered intents may be gone, though the machine is up.
    pub(crate) fn lose(&mut self) -> io::Result<()> {
        self.change(|r| {
            r.losses += 1;
            r.incomplete = true;
        })
    }

    /// Loss number `loss` is made good. A later one is not.
    pub(crate) fn restored(&mut self, loss: u64) -> io::Result<()> {
        self.change(|r| r.incomplete &= r.losses != loss)
    }

    /// Everything answered is synced, and nothing more will be answered.
    pub(crate) fn stopped(&mut self) -> io::Result<()> {
        self.change(|r| r.synced = true)
    }

    /// Whether an acknowledgement of `seq` may be given at `now_ms`.
    pub(crate) fn accepts(&self, seq: PerspectiveSeq, now_ms: u64) -> bool {
        !self.broken
            && Some(seq) > self.record.promise.max(self.floor)
            && seq.0.physical_ms <= now_ms.saturating_add(MAX_AHEAD_MS)
    }

    /// The last loss, if it is not made good.
    pub(crate) fn loss(&self) -> Option<u64> {
        self.record.incomplete.then_some(self.record.losses)
    }

    pub(crate) fn view(&self, pending: Vec<WriteIntent>, sealed: bool) -> VoterView {
        VoterView {
            pending,
            sealed,
            loss: self.loss(),
            promise: self.record.promise,
            wall_ms: wall_ms(),
            fenced: Vec::new(),
        }
    }
}

fn encode(record: &Record) -> io::Result<Vec<u8>> {
    postcard::to_stdvec(record).map_err(io::Error::other)
}

pub(crate) fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The machine's boot: another one means that unsynced data is gone. A random
/// one where the system does not tell, so that every start counts as a boot.
#[must_use]
pub fn boot_id() -> [u8; 16] {
    let of = |p: &Path| std::fs::read_to_string(p).ok()?.trim().parse().ok();
    let id: Option<uuid::Uuid> = of(Path::new("/proc/sys/kernel/random/boot_id"));
    *id.unwrap_or_else(uuid::Uuid::new_v4).as_bytes()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const OPEN: Opening = Opening {
        boot: [1; 16],
        new_log: false,
        synced_puts: false,
    };

    struct Node(tempfile::TempDir);

    impl Node {
        fn open(&self, opening: Opening) -> Voter {
            Voter::open(self.0.path().join("voter"), opening).unwrap()
        }
        fn new() -> Self {
            let node = Self(tempfile::tempdir().unwrap());
            node.open(Opening {
                new_log: true,
                ..OPEN
            });
            node
        }
    }

    #[test]
    fn a_new_store_lost_nothing_only_beside_a_new_log() {
        let node = Node::new();
        assert_eq!(node.open(OPEN).loss(), None);
        let wiped = Node(tempfile::tempdir().unwrap());
        assert_eq!(wiped.open(OPEN).loss(), Some(1));
    }

    #[test]
    fn a_reboot_may_lose_intents_and_a_crash_does_not() {
        let rebooted = Opening {
            boot: [2; 16],
            ..OPEN
        };
        let node = Node::new();
        assert_eq!(node.open(OPEN).loss(), None, "the process crashed");
        assert_eq!(node.open(rebooted).loss(), Some(1));
        // It stays so, also when the process dies right after it opened.
        assert_eq!(node.open(rebooted).loss(), Some(1));

        // After a clean stop nothing is lost, but only by that boot.
        let node = Node::new();
        node.open(OPEN).stopped().unwrap();
        assert_eq!(node.open(rebooted).loss(), None);
        assert_eq!(node.open(OPEN).loss(), Some(1));

        let node = Node::new();
        node.open(Opening {
            synced_puts: true,
            ..OPEN
        });
        assert_eq!(node.open(rebooted).loss(), None, "each put was synced");
    }

    /// Word that one loss is made good does not make good the next.
    #[test]
    fn a_loss_is_made_good_by_its_number() {
        let node = Node::new();
        let mut voter = node.open(OPEN);
        voter.lose().unwrap();
        voter.lose().unwrap();
        voter.restored(1).unwrap();
        assert_eq!(voter.loss(), Some(2));
        voter.restored(2).unwrap();
        assert_eq!(voter.loss(), None);
        assert_eq!(node.open(OPEN).loss(), None);
    }

    #[test]
    fn a_promise_holds_across_a_restart_and_never_goes_down() {
        let at = |ms| crate::intent::test_intent(ms).perspective_seq;
        let node = Node::new();
        let mut voter = node.open(OPEN);
        voter.promise(at(500)).unwrap();
        voter.promise(at(400)).unwrap();
        let voter = node.open(OPEN);
        assert!(!voter.accepts(at(500), 1000));
        assert!(voter.accepts(at(501), 1000));
        assert!(voter.accepts(at(1000 + MAX_AHEAD_MS), 1000));
        assert!(!voter.accepts(at(1001 + MAX_AHEAD_MS), 1000));
    }

    /// A voter that cannot keep what it promises acknowledges nothing.
    #[test]
    fn a_voter_that_cannot_store_its_record_accepts_nothing() {
        let seq = crate::intent::test_intent(500).perspective_seq;
        let node = Node::new();
        let mut voter = node.open(OPEN);
        std::fs::remove_dir_all(node.0.path()).unwrap();
        assert!(voter.accepts(seq, 1000));
        voter.lose().unwrap_err();
        assert!(!voter.accepts(seq, 1000));
    }
}
