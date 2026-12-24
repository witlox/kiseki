//! The voters whose copies count for no acknowledgement (ADR-047 R3-9).
//!
//! The file lies beside the shard's Raft log, not beside the intent store: a
//! voter whose intent disk is replaced goes on voting, and must still name
//! what it has fenced.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Orders what the leaders of a shard ask for: the leader's term, then how
/// many requests it had made in it.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct FenceStamp {
    /// The term of the leader that asks.
    pub term: u64,
    /// The number of its request. It grows over restarts of the leader, which
    /// can lead again in the same term.
    pub request: u64,
}

/// What a leader asks of the other voters about one of them.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct FenceOrder {
    /// The voter it is about.
    pub node: u64,
    /// The age of the request.
    pub stamp: FenceStamp,
    /// Whether it is to be fenced, or its fence lifted.
    pub fenced: bool,
}

/// What was last asked for a voter: to fence it, or to lift the fence.
type Marks = BTreeMap<u64, (FenceStamp, bool)>;

/// A voter's durable list.
#[derive(Debug, Default)]
pub(crate) struct Fences {
    /// `None` for a store that does not outlive the process.
    path: Option<PathBuf>,
    marks: Marks,
}

impl Fences {
    pub(crate) fn open(path: PathBuf) -> io::Result<Self> {
        let marks = match std::fs::read(&path) {
            Ok(bytes) => postcard::from_bytes(&bytes).map_err(|e| {
                let why = format!(
                    "{} is damaged ({e}); without it this node could count for acknowledged \
                     writes what a removed node held: restore it, or drain this node and add it \
                     under a new id with an empty disk",
                    path.display()
                );
                io::Error::new(io::ErrorKind::InvalidData, why)
            })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Marks::new(),
            Err(e) => return Err(e),
        };
        Ok(Self {
            path: Some(path),
            marks,
        })
    }

    /// Note this durably. Refused if a later request was seen.
    pub(crate) fn set(&mut self, order: FenceOrder) -> io::Result<()> {
        let FenceOrder {
            node,
            stamp,
            fenced,
        } = order;
        let later = |mark: &(FenceStamp, bool)| *mark != (stamp, fenced) && mark.0 >= stamp;
        if self.marks.get(&node).is_some_and(later) {
            return Err(io::Error::other(
                "a later request about this voter was seen",
            ));
        }
        let mut marks = self.marks.clone();
        marks.insert(node, (stamp, fenced));
        if let Some(path) = &self.path {
            let bytes = postcard::to_stdvec(&marks).map_err(io::Error::other)?;
            kiseki_common::durable_file::replace(path, &bytes)?;
        }
        self.marks = marks;
        Ok(())
    }

    pub(crate) fn fenced(&self) -> Vec<u64> {
        let fenced = self.marks.iter().filter(|(_, (_, fenced))| *fenced);
        fenced.map(|(node, _)| *node).collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const fn order(term: u64, request: u64, fenced: bool) -> FenceOrder {
        FenceOrder {
            node: 4,
            stamp: FenceStamp { term, request },
            fenced,
        }
    }

    #[test]
    fn a_fence_stays_until_a_later_request_lifts_it() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Fences::open(dir.path().join("fenced")).unwrap();
        open().set(order(2, 7, true)).unwrap();
        assert_eq!(open().fenced(), [4]);
        // What an earlier leader or an earlier request asked for comes late.
        open().set(order(1, 9, false)).unwrap_err();
        open().set(order(2, 6, false)).unwrap_err();
        open().set(order(2, 7, false)).unwrap_err();
        open().set(order(2, 7, true)).unwrap();
        assert_eq!(open().fenced(), [4]);
        open().set(order(2, 8, false)).unwrap();
        assert_eq!(open().fenced(), [0; 0]);
        open().set(order(2, 7, true)).unwrap_err();
        assert_eq!(open().fenced(), [0; 0]);
    }

    #[test]
    fn a_damaged_file_is_not_taken_for_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fenced");
        std::fs::write(&path, [9]).unwrap();
        Fences::open(path).unwrap_err();
    }
}
