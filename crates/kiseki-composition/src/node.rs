//! What a name leads to. An S3 object is a file; NFS also has directories and
//! symlinks. They are rows without chunks (I-V2, ADR-013).

use kiseki_common::ids::{CompositionId, NamespaceId};
use serde::{Deserialize, Serialize};

use crate::naming::SealedAttribute;
use crate::rights::{JudgedBy, SealedRights};

/// The kind of a row. `T` is a symlink's target: in clear in a delta, whose
/// payload is sealed as a whole, and sealed in the store (I-L7).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeKind<T> {
    /// Bytes.
    #[default]
    File,
    /// Names below it are `<its name>/<name>`.
    Directory,
    /// Leads to its target, which this system never follows.
    Symlink(T),
}

impl<T> NodeKind<T> {
    /// What it is, without where a symlink leads.
    pub fn without_target(&self) -> NodeKind<()> {
        match self {
            Self::File => NodeKind::File,
            Self::Directory => NodeKind::Directory,
            Self::Symlink(_) => NodeKind::Symlink(()),
        }
    }
}

/// What must hold for the name when the log reaches the Create. The hydrator
/// judges it, so every node decides alike. This needs the namespace's names
/// in one shard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NameCondition {
    /// Nothing: the name is taken from whatever has it.
    #[default]
    Any,
    /// Nothing has the name.
    Absent,
    /// The new object is the next version of this file, which is called after
    /// its first object. It gets the name the file has, whatever the Create
    /// calls it, and takes over what its predecessor's Create said. A file
    /// without a name has ended.
    Continues {
        /// The file.
        file: CompositionId,
        /// The version that the new one was made from. If the file is another
        /// one by now, the Create does nothing: it would take back what its
        /// maker did not know of.
        from: CompositionId,
    },
    /// The name leads to this object (`If-Match`).
    Is(CompositionId),
}

/// POSIX attributes. Nothing sets them yet (ADR-013); the format has them so
/// that it changes once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PosixAttrs {
    /// Permission bits.
    pub mode: u32,
    /// Owner.
    pub uid: u32,
    /// Group.
    pub gid: u32,
    /// Last change, in milliseconds since 1970.
    pub mtime_ms: u64,
}

/// What a Create delta says besides an S3 object's.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeCreate {
    /// What it is.
    pub kind: NodeKind<String>,
    /// When it may be made.
    pub condition: NameCondition,
    /// The verifier of an exclusive create: its client can repeat it.
    pub verifier: Option<[u8; 8]>,
    /// Attributes a client set.
    pub posix: Option<PosixAttrs>,
    /// The Content-Type of an S3 object.
    pub content_type: Option<String>,
    /// The mode that its maker asks for. It decides which list it gets (ADR-059 D5),
    /// and only that is in the log.
    #[serde(skip)]
    pub mode: Option<u32>,
}

/// A Rename's payload, and a Delete's that is by name, and a change of rights:
/// it holds only while `name` leads to `file`. A [`crate::rights::RightsNote`]
/// can be behind it. In a Rename its list is for a file that has none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedChange {
    /// Its own. Sent again after an answer that was lost, it says the same.
    pub id: uuid::Uuid,
    /// Namespace of the names.
    pub namespace_id: NamespaceId,
    /// Which file.
    pub file: CompositionId,
    /// The name it has.
    pub name: String,
    /// The name it gets. None: it is removed.
    pub to: Option<String>,
}

/// The same in the row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    /// What it is.
    pub kind: NodeKind<SealedAttribute>,
    /// See [`NodeCreate::verifier`].
    pub verifier: Option<[u8; 8]>,
    /// Attributes a client set.
    pub posix: Option<PosixAttrs>,
    /// When it was written, in milliseconds since 1970. From the Create, so
    /// every node says the same. 0 as long as the row is not from the log.
    pub at_ms: u64,
    /// Who may do what with it. None: it is from before there were lists.
    pub rights: Option<SealedRights>,
    /// What the requests were judged by that made the row what it is.
    pub judged_by: JudgedBy,
    /// A write of the tenant gave its name to another object, or it lost the name to a later one:
    /// it is over, gets no name any more, and leaves (ADR-040 §D12). This is what has the name
    /// instead, or the object itself if nothing has. `None` for one without a name says that it
    /// never had one: that is the tenant's to end (ADR-059 D1).
    pub replaced_by: Option<CompositionId>,
    /// Since when it is over, in milliseconds since 1970: what ended it says so, and it is never
    /// before the object was written. 0 as long as it is not (ADR-010, T5).
    pub ended_ms: u64,
}

/// This node's clock, in milliseconds since 1970.
pub(crate) fn now_ms() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |now| u64::try_from(now.as_millis()).unwrap_or(0))
}

impl Node {
    /// It is over since `at_ms`, and `by` has its name.
    pub(crate) fn end(&mut self, by: CompositionId, at_ms: u64) {
        self.replaced_by = Some(by);
        self.ended_ms = at_ms.max(self.at_ms);
    }

    /// A file written now.
    pub(crate) fn written_now() -> Self {
        Self {
            at_ms: now_ms(),
            ..Self::default()
        }
    }

    /// Whether the row is what S3 calls an object.
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.kind == NodeKind::File
    }

    /// Whether names can be below it.
    #[must_use]
    pub fn is_directory(&self) -> bool {
        self.kind == NodeKind::Directory
    }

    /// The row of a Create, with a symlink's target sealed by `seal`.
    ///
    /// # Errors
    /// `seal` failed.
    pub(crate) fn of<E>(
        create: NodeCreate,
        seal: impl FnOnce(&str) -> Result<SealedAttribute, E>,
    ) -> Result<Self, E> {
        Ok(Self {
            kind: match create.kind {
                NodeKind::File => NodeKind::File,
                NodeKind::Directory => NodeKind::Directory,
                NodeKind::Symlink(target) => NodeKind::Symlink(seal(&target)?),
            },
            verifier: create.verifier,
            posix: create.posix,
            ..Self::default()
        })
    }
}
