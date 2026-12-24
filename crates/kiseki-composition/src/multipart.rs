//! Multipart upload FSM (I-L5).
//!
//! A multipart upload goes through: Started → parts uploaded →
//! Finalized (visible to readers) or Aborted.

use kiseki_common::ids::{ChunkId, CompositionId, ShardId};
use kiseki_log::intent::{PerspectiveSeq, WriteIntent};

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
    /// Start a new multipart upload.
    #[must_use]
    pub fn new(upload_id: String) -> Self {
        Self {
            upload_id,
            state: MultipartState::InProgress,
            parts: Vec::new(),
            object: None,
            sent: Vec::new(),
        }
    }

    /// Add a part, or replace the one with its number: parts arrive in any
    /// order, and again when an answer is lost. Only allowed in `InProgress`
    /// state.
    pub fn add_part(&mut self, part: MultipartPart) -> bool {
        if self.state != MultipartState::InProgress {
            return false;
        }
        let number = part.part_number;
        match self.parts.binary_search_by_key(&number, |p| p.part_number) {
            Ok(at) => self.parts[at] = part,
            Err(at) => self.parts.insert(at, part),
        }
        self.object = None;
        for sent in &mut self.sent {
            sent.intent = None;
        }
        true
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
    /// completion.
    pub fn abort(&mut self) -> bool {
        if self.state != MultipartState::InProgress || !self.sent.is_empty() {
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
