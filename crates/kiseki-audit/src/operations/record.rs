//! One record.

use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use serde::{Deserialize, Serialize};

/// The protocol that a request came by. Append only: segments keep the number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Surface {
    /// S3 over HTTP.
    S3,
    /// The native API, which a FUSE mount uses too.
    Native,
    /// `NFSv3`.
    Nfs3,
    /// `NFSv4`.
    Nfs4,
    /// A pNFS data server.
    DataServer,
    /// The advisory service.
    Advisory,
}

impl Surface {
    /// As an auditor reads it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::S3 => "s3",
            Self::Native => "native",
            Self::Nfs3 => "nfs3",
            Self::Nfs4 => "nfs4",
            Self::DataServer => "pnfs-data-server",
            Self::Advisory => "advisory",
        }
    }
}

/// What a request asks for. Append only: segments keep the number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Operation {
    /// Content.
    Read,
    /// The names in a directory or bucket.
    List,
    /// Attributes, or whether something is there.
    Look,
    /// To store content.
    Write,
    /// To make a file, a link or a directory.
    Create,
    /// To remove something.
    Delete,
    /// To give something another name.
    Rename,
    /// To set size or times.
    SetAttributes,
    /// To set the list, the owner, the group or the mode.
    ChangeRights,
    /// To begin an upload in parts.
    StartUpload,
    /// To send a part.
    UploadPart,
    /// To make an object of the parts.
    CompleteUpload,
    /// To give an upload up.
    AbortUpload,
    /// To say what is planned. One record is of all hints of a second that belong to one
    /// workflow and ended alike: [`Record::bytes`] is how many (`I-WA8`).
    Hint,
    /// Content as it is stored, and the keys to open it (`I-NG6c`). [`Record::bytes`] is how much
    /// content that is.
    ReadSealed,
}

impl Operation {
    /// As an auditor reads it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::List => "list",
            Self::Look => "look",
            Self::Write => "write",
            Self::Create => "create",
            Self::Delete => "delete",
            Self::Rename => "rename",
            Self::SetAttributes => "set-attributes",
            Self::ChangeRights => "change-rights",
            Self::StartUpload => "start-upload",
            Self::UploadPart => "upload-part",
            Self::CompleteUpload => "complete-upload",
            Self::AbortUpload => "abort-upload",
            Self::Hint => "hint",
            Self::ReadSealed => "read-sealed",
        }
    }

    /// It shows something and changes nothing.
    #[must_use]
    pub const fn is_read(self) -> bool {
        matches!(
            self,
            Self::Read | Self::List | Self::Look | Self::ReadSealed
        )
    }

    /// It is on record whatever is set (`I-NG7`). What only shows something is where the tenant or
    /// the namespace has reads switched on, and for a strict tenant; but whoever was given a key
    /// can go on reading with it.
    #[must_use]
    pub const fn is_always_recorded(self) -> bool {
        !self.is_read() || matches!(self, Self::ReadSealed)
    }
}

/// How it ended. A closed list and never a text: an error's text can hold a name
/// (`I-A3`). Append only: segments keep the number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Outcome {
    /// The node takes it on, and it has had no effect yet. How it ended is in a later
    /// record, which names this one; without one that is not known.
    Begun,
    /// It was done.
    Done,
    /// Refused for want of a right.
    NotPermitted,
    /// What it asks for is not there, or whoever asks may not know that it is.
    NotThere,
    /// Something is there already, or a condition of the request does not hold.
    Conflict,
    /// The request makes no sense, or asks for what is not supported.
    Invalid,
    /// The node could not serve it now. It had no effect.
    Unavailable,
    /// It failed.
    Failed,
    /// The node does not know: it may have been done.
    Unknown,
    /// The client was told that it failed, but some of it was done, or all of it: a request
    /// can set the size and then have no right to set the mode.
    InPart,
    /// The tenant has, or did, all that its quota allows (`I-T2`). One record is of all such
    /// requests that are alike and came since the node wrote its records last: [`Record::bytes`]
    /// is how many. A tenant in backpressure mode has a record for each.
    OverQuota,
}

impl Outcome {
    /// As an auditor reads it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Begun => "begun",
            Self::Done => "done",
            Self::NotPermitted => "not-permitted",
            Self::NotThere => "not-there",
            Self::Conflict => "conflict",
            Self::Invalid => "invalid",
            Self::Unavailable => "unavailable",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::InPart => "in-part",
            Self::OverQuota => "over-quota",
        }
    }

    /// Whether this is a refusal, which is recorded for reads too.
    #[must_use]
    pub const fn is_refusal(self) -> bool {
        matches!(self, Self::NotPermitted | Self::OverQuota)
    }
}

/// Who asked.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Who {
    /// The name in the certificate, or the id of the key.
    pub principal: Arc<str>,
    /// The identity, if the credential shows one, sealed under the tenant's key
    /// (`I-Acc8`). The rest of a record is not sealed: it outlives the key.
    pub identity: Option<Arc<str>>,
}

/// One request of a client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Its number among this tenant's records of this node. It goes on over a restart, with
    /// a hole. A number for all tenants would tell each by its holes what the others do.
    pub sequence: u64,
    /// When it ended, by the node's clock, which here never goes back, in milliseconds since 1970.
    pub at_ms: u64,
    /// The protocol.
    pub surface: Surface,
    /// What was asked.
    pub operation: Operation,
    /// How it ended.
    pub outcome: Outcome,
    /// The sequence of the record that says that it was begun, if there is one: only a
    /// tenant in backpressure mode has them.
    pub begun: Option<u64>,
    /// Whose data.
    pub tenant: OrgId,
    /// Who asked.
    pub who: Who,
    /// The namespace, if the request got as far as naming one that is there.
    pub namespace: Option<NamespaceId>,
    /// The object. Never its name (`I-A3`, `I-L7`).
    pub object: Option<CompositionId>,
    /// The workflow that the client says it belongs to; none is `unattributed`.
    pub workflow: Option<uuid::Uuid>,
    /// How much content went in or out; for [`Operation::Hint`] how many hints, and for
    /// [`Outcome::OverQuota`] how many requests.
    pub bytes: u64,
    /// The token of the lease that the request says it is made under (`I-NG12`). It is stored
    /// beside the records, see [`tokens`].
    #[serde(skip)]
    pub token: Option<u64>,
}

/// The tokens of `records`, each with the number of its record in it: nothing if there is none.
/// They come after what a node wrote before there were any, which reads that and stops there.
pub(super) fn tokens(records: &[Record]) -> Result<Vec<u8>, postcard::Error> {
    let with = records.iter().enumerate();
    let with = with.filter_map(|(n, r)| Some((n as u64, r.token?)));
    let with: Vec<(u64, u64)> = with.collect();
    if with.is_empty() {
        return Ok(Vec::new());
    }
    postcard::to_allocvec(&with)
}

/// Give `records` their [`tokens`]. `None`: it cannot be read.
pub(super) fn take_tokens(records: &mut [Record], bytes: &[u8]) -> Option<()> {
    if bytes.is_empty() {
        return Some(());
    }
    let with: Vec<(u64, u64)> = postcard::from_bytes(bytes).ok()?;
    for (n, token) in with {
        records.get_mut(usize::try_from(n).ok()?)?.token = Some(token);
    }
    Some(())
}
