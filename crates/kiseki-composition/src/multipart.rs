//! Multipart upload FSM (I-L5).
//!
//! A multipart upload goes through: Started → parts uploaded →
//! Finalized (visible to readers) or Aborted.

use std::sync::Arc;

use kiseki_common::ids::{ChunkId, CompositionId, ShardId};
use kiseki_common::rights::Requester;
use kiseki_log::intent::{PerspectiveSeq, WriteIntent};

use crate::error::CompositionError;
use crate::rights::RightsNote;
use crate::room::Room;

/// Multipart upload state.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum MultipartState {
    /// Upload started, accepting parts.
    InProgress,
    /// All parts confirmed durable, composition visible to readers.
    Finalized,
    /// Upload aborted, parts eligible for GC.
    Aborted,
}

/// A multipart upload tracking structure.
#[derive(Clone, Debug)]
pub struct MultipartUpload {
    /// Unique upload identifier.
    pub upload_id: String,
    /// What the object is going to be called.
    pub name: Option<String>,
    /// Who started it. Nobody else goes on with it (ADR-059 D6).
    pub by: Option<Requester>,
    /// Current state.
    pub state: MultipartState,
    /// Parts uploaded so far, in the order of their numbers, each number once.
    pub parts: Vec<MultipartPart>,
    /// The object the completion creates, once one was tried. A retry with
    /// the same parts creates the same object, so a first attempt that
    /// survived on some replica is not a second one. Nor may the retry have
    /// another name: the name decides the object's shard (ADR-033 §6).
    pub object: Option<(CompositionId, Option<String>)>,
    /// The tries that the log was given and may still take, oldest first
    /// (ADR-047 R3-6).
    pub sent: Vec<SentCompletion>,
    /// When the client last did something for it.
    pub(crate) used: std::time::Instant,
    /// The room that its parts have.
    pub(crate) room: Arc<Room>,
}

/// A try of a completion: the write that creates `object`.
#[derive(Clone, Debug)]
pub struct SentCompletion {
    /// What it creates.
    pub object: CompositionId,
    /// The shard it was sent to.
    pub shard_id: ShardId,
    /// Its sequence.
    pub seq: PerspectiveSeq,
    /// What was sent, as it was sealed, to send it again. `None` once a part
    /// was changed: the next completion is another write.
    pub intent: Option<WriteIntent>,
    /// What `intent` says about rights.
    pub rights: RightsNote,
    /// `CompositionStore::bases` of the shard when it was sent there first.
    pub bases: u64,
}

/// A single part of a multipart upload.
#[derive(Clone, Debug)]
pub struct MultipartPart {
    /// Part number (1-based).
    pub part_number: u32,
    /// Chunk ID for this part's data.
    pub chunk_id: ChunkId,
    /// The chunk's secret wrapped under the tenant KEK (ADR-003 Rev 2,
    /// GH #332); carried into the completed composition's reference.
    pub wrapped_secret: Vec<u8>,
    /// Size in bytes.
    pub size: u64,
}

impl MultipartUpload {
    /// Whether its client has done nothing for so long. Not while it is being completed.
    pub(crate) fn is_idle_for(&self, at_least: std::time::Duration) -> bool {
        self.state == MultipartState::InProgress && self.used.elapsed() >= at_least
    }

    /// Start a new multipart upload.
    #[must_use]
    pub fn new(upload_id: String, room: Arc<Room>) -> Self {
        Self {
            upload_id,
            name: None,
            by: None,
            state: MultipartState::InProgress,
            parts: Vec::new(),
            object: None,
            sent: Vec::new(),
            used: std::time::Instant::now(),
            room,
        }
    }

    /// Add a part, or replace the one with its number: parts arrive in any
    /// order, and again when an answer is lost. Only allowed in `InProgress`
    /// state.
    pub fn add_part(&mut self, part: MultipartPart) -> bool {
        if self.state != MultipartState::InProgress {
            return false;
        }
        self.used = std::time::Instant::now();
        let number = part.part_number;
        match self.parts.binary_search_by_key(&number, |p| p.part_number) {
            Ok(at) => self.parts[at] = part,
            Err(at) => self.parts.insert(at, part),
        }
        self.changed();
        true
    }

    /// Make the object from `listed` only: parts by their numbers, ascending
    /// (others are not found),
    /// each with the content that the client was told. The other parts are
    /// dropped. A list of all parts changes nothing, so a completion that is
    /// sent again is the same one.
    ///
    /// # Errors
    /// [`CompositionError::PartNotFound`]: the upload has no such part, or has
    /// it with another content. Nothing is dropped then.
    /// [`CompositionError::MultipartNotFinalized`]: a completion with other
    /// parts is under way.
    pub fn choose(&mut self, listed: &[(u32, ChunkId)]) -> Result<(), CompositionError> {
        let has = |(number, chunk): &(u32, ChunkId)| {
            let at = self.parts.binary_search_by_key(number, |p| p.part_number);
            at.is_ok_and(|at| self.parts[at].chunk_id == *chunk)
        };
        if let Some((number, _)) = listed.iter().find(|part| !has(part)) {
            return Err(CompositionError::PartNotFound(*number));
        }
        if listed.len() == self.parts.len() {
            return Ok(());
        }
        if self.state != MultipartState::InProgress {
            return Err(CompositionError::MultipartNotFinalized(
                self.upload_id.clone(),
            ));
        }
        self.parts
            .retain(|p| listed.binary_search_by_key(&p.part_number, |l| l.0).is_ok());
        self.changed();
        Ok(())
    }

    /// The next completion is another write than those before it.
    fn changed(&mut self) {
        self.room.set(self.total_size());
        self.object = None;
        for sent in &mut self.sent {
            sent.intent = None;
        }
    }

    /// The try that the next completion repeats.
    #[must_use]
    pub fn last_sent(&self) -> Option<&SentCompletion> {
        let (object, _) = self.object.as_ref()?;
        self.sent.iter().find(|s| s.object == *object)
    }

    /// Finalize the upload — makes the composition visible (I-L5).
    pub fn finalize(&mut self) -> bool {
        if self.state != MultipartState::InProgress {
            return false;
        }
        self.state = MultipartState::Finalized;
        true
    }

    /// Undo [`Self::finalize`] after the composition's create failed
    /// (#374 item 1): the upload is open again, so the client can retry
    /// the completion or abort it.
    pub fn reopen(&mut self) -> bool {
        if self.state != MultipartState::Finalized {
            return false;
        }
        self.state = MultipartState::InProgress;
        true
    }

    /// Abort the upload. Not while the log may still take a try of its
    /// completion: any but those of `ended`.
    pub fn abort(&mut self, ended: &[CompositionId]) -> bool {
        let open = self.sent.iter().any(|s| !ended.contains(&s.object));
        if self.state != MultipartState::InProgress || open {
            return false;
        }
        self.state = MultipartState::Aborted;
        true
    }

    /// Total size across all parts.
    #[must_use]
    pub fn total_size(&self) -> u64 {
        self.parts.iter().map(|p| p.size).sum()
    }
}
