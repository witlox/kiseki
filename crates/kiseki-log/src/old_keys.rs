//! What a member's copy of a shard's log still has under system keys that are retired
//! (ADR-003 Rev 3, "Retiring an epoch", step 5).
//!
//! Nothing in the log is sealed again. It leaves: the payloads of the state when every
//! consumer has them (`I-L4`), then the state's old snapshot, then the entries of the
//! Raft log that brought them.

use kiseki_crypto::delta_payload::parse_sealed_delta;
use kiseki_crypto::envelope::Envelope;

use crate::intent::WriteIntent;
use crate::raft_store::{IncorporateItem, InlinePayloadEntry, LogCommand};

/// What is left. Zero and `false` everywhere: nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StillOld {
    /// So many writes that wait to get into the log.
    pub waiting: u64,
    /// So many payloads of the state.
    pub in_state: u64,
    /// The snapshot is from a time when the state had some, or may be.
    pub in_snapshot: bool,
    /// Entries of the Raft log have some.
    pub in_log: bool,
    /// Of the snapshot that is only a guess. The member has not seen an old one since it started,
    /// and does not know what was in the entries that are gone.
    pub is_guess: bool,
}

impl StillOld {
    /// Whether nothing is left.
    #[must_use]
    pub fn is_nothing(&self) -> bool {
        *self == Self::default()
    }

    /// Whether something is known to be there.
    #[must_use]
    pub fn is_something(&self) -> bool {
        !self.is_nothing() && !self.is_guess
    }
}

/// Whether the payload of an entry is sealed under `up_to` or an earlier epoch. The notes
/// that a split or a merge leaves are not sealed.
pub(crate) fn is_old(payload: &[u8], up_to: u64) -> bool {
    parse_sealed_delta(payload).is_ok_and(|header| header.system_epoch.0 <= up_to)
}

/// The same of a small object's bytes, as they are in the log and in the small stores.
#[must_use]
pub fn is_old_object(bytes: &[u8], up_to: u64) -> bool {
    let sealed = postcard::from_bytes::<Envelope>(bytes);
    sealed.is_ok_and(|sealed| sealed.system_epoch.0 <= up_to)
}

/// The same of what is in a small store. Bytes that cannot be read do not say which key they need.
#[must_use]
pub fn may_be_old_object(bytes: &[u8], up_to: u64) -> bool {
    let sealed = postcard::from_bytes::<Envelope>(bytes);
    sealed.map_or(true, |sealed| sealed.system_epoch.0 <= up_to)
}

/// The same of a write that waits.
pub(crate) fn intent_is_old(intent: &WriteIntent, up_to: u64) -> bool {
    let mut objects = intent.append.inline_payloads.iter();
    is_old(&intent.append.delta.payload, up_to)
        || objects.any(|(_, bytes)| is_old_object(bytes, up_to))
}

/// Whether a command brings something that is sealed under `up_to` or below.
pub(crate) fn brings_old(command: &LogCommand, up_to: u64) -> bool {
    let of = |payload: &[u8], objects: &[InlinePayloadEntry]| {
        let mut objects = objects.iter();
        is_old(payload, up_to) || objects.any(|o| is_old_object(&o.payload, up_to))
    };
    let item = |item: &IncorporateItem| of(&item.payload, &item.inline_payloads);
    match command {
        LogCommand::AppendDelta { payload, .. } => of(payload, &[]),
        LogCommand::ChunkAndDelta {
            payload,
            inline_payloads,
            ..
        }
        | LogCommand::IncorporateIntent {
            payload,
            inline_payloads,
            ..
        } => of(payload, inline_payloads),
        LogCommand::IncorporateIntents { items } => items.iter().any(item),
        LogCommand::Once { item: one } | LogCommand::FencedOnce { item: one, .. } => item(one),
        // A new kind of command has to say here whether it brings something sealed.
        LogCommand::IncrementChunkRefcount { .. }
        | LogCommand::DecrementChunkRefcount { .. }
        | LogCommand::SetMaintenance { .. }
        | LogCommand::AdvanceWatermark { .. }
        | LogCommand::SetShardState { .. }
        | LogCommand::UpdateShardRange { .. }
        | LogCommand::SetShardConfig { .. }
        | LogCommand::RelocateChunkFragment { .. }
        | LogCommand::SettleFloor { .. }
        | LogCommand::SetMinAcks { .. }
        | LogCommand::BeginSplit { .. }
        | LogCommand::AbortSplit { .. }
        | LogCommand::CutSplit { .. }
        | LogCommand::EndSplit { .. }
        | LogCommand::Birth { .. }
        | LogCommand::BeginMerge { .. }
        | LogCommand::Join { .. }
        | LogCommand::MakePins { .. }
        | LogCommand::ReleasePins { .. }
        | LogCommand::AgePins { .. }
        | LogCommand::Lease { .. }
        | LogCommand::AgeLeases { .. }
        | LogCommand::BirthWithLeases { .. }
        | LogCommand::JoinWithLeases { .. }
        | LogCommand::JoinWithCounts { .. }
        | LogCommand::SealCounts { .. }
        | LogCommand::TakeCounts { .. } => false,
    }
}

/// What a member knows of its Raft log and of its snapshot, so that it reads no entry twice.
#[derive(Debug, Default)]
pub(crate) struct Looked {
    /// All epochs up to this one are retired.
    pub(crate) up_to: u64,
    /// It has read the entries up to here.
    pub(crate) through: u64,
    /// The last one of them that brings something old. Only of those that are applied: another
    /// leader can put others in the place of the rest.
    pub(crate) last_old: Option<u64>,
    /// It has met something old, in the state or in an entry.
    pub(crate) has_seen: bool,
    /// Since this entry the state has nothing old.
    pub(crate) clean_at: Option<u64>,
}

impl Looked {
    /// Of the entries that it has just read these bring something old, the last one at the end. The
    /// state has the entries up to `applied`. The answer is the last one that it does not have yet:
    /// that one counts now, and is read again.
    pub(crate) fn found(&mut self, old: &[u64], applied: u64) -> Option<u64> {
        let (here, ahead) = old.split_at(old.partition_point(|entry| *entry <= applied));
        self.last_old = here.last().copied().or(self.last_old);
        ahead.last().copied()
    }
}
