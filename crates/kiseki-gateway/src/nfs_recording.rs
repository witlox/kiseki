//! `I-NG7` at the edge of NFS: each procedure of `NFSv3`, and each operation in a COMPOUND of
//! `NFSv4`, that is about a tenant's data leaves its record. A COMPOUND that is answered from
//! the slot of its session was carried out before, and recorded then.
//!
//! A call that is answered before it is known who asks is nobody's and has no record: the
//! connection of somebody who is not served ends, and a node that cannot judge a pass says
//! "later".

use std::future::Future;
use std::sync::Arc;

use kiseki_audit::operations::{Operation, Outcome};
use kiseki_common::rights::Requester;

use crate::nfs3_server::{self, proc};
use crate::nfs4_server::{self, nfs4_status as status, op};
use crate::nfs4_state::{ShownAs, Way};
use crate::nfs_xdr::XdrReader;
use crate::rates::Counts;
use crate::recording::{certificate_of, Asked, Edge};

/// The edges of a server of NFS, one for each version.
#[derive(Clone, Debug)]
pub struct NfsEdges {
    /// Of `NFSv3`.
    pub v3: Arc<Edge>,
    /// Of `NFSv4`.
    pub v4: Arc<Edge>,
}

/// What a procedure of `NFSv3` asks for; `arguments` are at its first one. `None`: it is about
/// no data, or this server does not have it.
pub(crate) fn operation3(procedure: u32, arguments: &XdrReader<'_>) -> Option<Operation> {
    Some(match procedure {
        proc::GETATTR | proc::LOOKUP | proc::ACCESS | proc::READLINK => Operation::Look,
        proc::READ => Operation::Read,
        proc::READDIR | proc::READDIRPLUS => Operation::List,
        proc::SETATTR if nfs3_server::changes_rights(arguments.clone()) => Operation::ChangeRights,
        proc::SETATTR => Operation::SetAttributes,
        // COMMIT stores what was written before.
        proc::WRITE | proc::COMMIT => Operation::Write,
        proc::CREATE | proc::MKDIR | proc::SYMLINK => Operation::Create,
        proc::REMOVE | proc::RMDIR => Operation::Delete,
        proc::RENAME => Operation::Rename,
        _ => return None,
    })
}

/// The same for an operation of `NFSv4`.
pub(crate) fn operation4(op_code: u32, arguments: &XdrReader<'_>) -> Option<Operation> {
    Some(match op_code {
        op::OPEN if nfs4_server::may_make(arguments.clone()) => Operation::Create,
        op::GETATTR | op::LOOKUP | op::ACCESS | op::READLINK | op::SECINFO | op::OPEN => {
            Operation::Look
        }
        // These are judged by the rights to the file, so they can be refused. A CLOSE stores
        // what was written and not committed: those writes have their records.
        op::LOCK | op::LOCKT | op::LAYOUTGET | op::CLOSE => Operation::Look,
        op::READ => Operation::Read,
        op::READDIR => Operation::List,
        op::SETATTR if nfs4_server::changes_rights(arguments.clone()) => Operation::ChangeRights,
        op::SETATTR => Operation::SetAttributes,
        op::WRITE | op::COMMIT => Operation::Write,
        op::CREATE => Operation::Create,
        op::REMOVE => Operation::Delete,
        op::RENAME => Operation::Rename,
        _ => return None,
    })
}

/// How the operations of one COMPOUND count for what the tenant may ask for in a second (`I-T2`).
/// Each does by itself, and one that is too much ends the COMPOUND there: the client sees what was done
/// before it. But most clients ask in the same COMPOUND how a file is after a change of its name or
/// attributes, and some of them make the change again if that has no answer. So the first looks behind such a change are let in with it.
#[derive(Default)]
pub(crate) struct Compound {
    looks: u8,
}

impl Compound {
    /// More than clients send. Who could send as many as they like would get past the limit.
    const LOOKS: u8 = 4;

    pub(crate) fn counts(&mut self, operation: Option<Operation>) -> Counts {
        match operation {
            Some(Operation::Look) if self.looks > 0 => {
                self.looks -= 1;
                return Counts::Along;
            }
            Some(
                Operation::Create
                | Operation::Delete
                | Operation::Rename
                | Operation::SetAttributes
                | Operation::ChangeRights,
            ) => self.looks = Self::LOOKS,
            _ => {}
        }
        Counts::Yes
    }
}

/// What a status says of how it ended. Both versions have the same numbers.
pub(crate) fn outcome(operation: Operation, told: u32) -> Outcome {
    match told {
        status::NFS4_OK => Outcome::Done,
        // Not PERM: that also says that a mode or an owner is one that cannot be set. If a
        // right is wanting, whoever judged it said so.
        status::NFS4ERR_ACCESS => Outcome::NotPermitted,
        status::NFS4ERR_NOENT | status::NFS4ERR_STALE => Outcome::NotThere,
        status::NFS4ERR_EXIST
        | status::NFS4ERR_XDEV
        | status::NFS4ERR_NOTDIR
        | status::NFS4ERR_ISDIR
        | status::NFS4ERR_ROFS
        | status::NFS4ERR_NOTEMPTY
        | status::NFS4ERR_DENIED => Outcome::Conflict,
        // A change that the node gave up waiting for can still take effect.
        status::NFS4ERR_IO | status::NFS4ERR_SERVERFAULT | status::NFS4ERR_DELAY
            if !operation.is_read() =>
        {
            Outcome::Unknown
        }
        status::NFS4ERR_DELAY => Outcome::Unavailable,
        // Where there is no room, nothing was stored.
        status::NFS4ERR_IO | status::NFS4ERR_SERVERFAULT | status::NFS4ERR_NOSPC => Outcome::Failed,
        _ => Outcome::Invalid,
    }
}

/// Carry `act` out for `who`, who came by `way`, and record it, if there is an `edge` and
/// `operation` is one. `told` is the status in its answer. `None`: there can be no record of
/// it, or the tenant asks for more in a second than it may. Nothing was done then, whatever the
/// rights are, and the client is told to ask later.
pub(crate) async fn recorded<T>(
    edge: Option<&Arc<Edge>>,
    (who, way): (&Requester, &Way),
    (operation, counts): (Option<Operation>, Counts),
    act: impl Future<Output = T>,
    told: impl FnOnce(&T) -> u32,
) -> Option<T> {
    let (Some(edge), Some(operation)) = (edge, operation) else {
        return Some(act.await);
    };
    let asked = Asked {
        operation,
        who,
        principal: match way.shown {
            ShownAs::Certificate => certificate_of(who.tenant()),
            // Whose it is, the identity says.
            ShownAs::Pass => Arc::from("nfs-pass"),
            ShownAs::Nothing => Arc::from("unauthenticated"),
        },
        // NFS has no place for one.
        workflow: None,
        token: None,
        counts,
    };
    let ended = |done: &T| outcome(operation, told(done));
    edge.run(asked, act, ended).await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `I-T2`
    #[test]
    fn the_first_looks_behind_a_change_belong_to_it() {
        use Operation::SetAttributes;
        use Operation::{ChangeRights, Create, Delete, List, Look, Read, Rename, Write};
        let (yes, along) = (Counts::Yes, Counts::Along);
        for (operations, wanted) in [
            (vec![Create, Look, Look], vec![yes, along, along]),
            (vec![Look, Look, Delete, Look], vec![yes, yes, yes, along]),
            (vec![Rename, Look, Rename], vec![yes, along, yes]),
            (
                vec![SetAttributes, Look, ChangeRights, Look],
                vec![yes, along, yes, along],
            ),
            // A client can do these again.
            (vec![Read, Look, Write, Look, List, Look], vec![yes; 6]),
            (
                vec![Create, Look, Look, Look, Look, Look, Look],
                vec![yes, along, along, along, along, yes, yes],
            ),
        ] {
            let mut together = Compound::default();
            let mut counts = Vec::new();
            for operation in &operations {
                counts.push(together.counts(Some(*operation)));
                together.counts(None);
            }
            assert_eq!(counts, wanted, "{operations:?}");
        }
    }

    #[test]
    fn a_change_that_may_have_been_made_is_not_said_to_have_failed() {
        for told in [
            status::NFS4ERR_IO,
            status::NFS4ERR_DELAY,
            status::NFS4ERR_SERVERFAULT,
        ] {
            assert_eq!(outcome(Operation::Write, told), Outcome::Unknown);
        }
        let away = outcome(Operation::Read, status::NFS4ERR_DELAY);
        assert_eq!(away, Outcome::Unavailable);
        let full = outcome(Operation::Write, status::NFS4ERR_NOSPC);
        assert_eq!(full, Outcome::Failed);
    }

    #[test]
    fn each_status_says_how_it_ended() {
        for (told, wanted) in [
            (status::NFS4_OK, Outcome::Done),
            (status::NFS4ERR_ACCESS, Outcome::NotPermitted),
            (status::NFS4ERR_NOENT, Outcome::NotThere),
            (status::NFS4ERR_STALE, Outcome::NotThere),
            (status::NFS4ERR_EXIST, Outcome::Conflict),
            (status::NFS4ERR_XDEV, Outcome::Conflict),
            (status::NFS4ERR_NOTDIR, Outcome::Conflict),
            (status::NFS4ERR_ISDIR, Outcome::Conflict),
            (status::NFS4ERR_ROFS, Outcome::Conflict),
            (status::NFS4ERR_NOTEMPTY, Outcome::Conflict),
            (status::NFS4ERR_DENIED, Outcome::Conflict),
            (status::NFS4ERR_IO, Outcome::Failed),
            (status::NFS4ERR_INVAL, Outcome::Invalid),
            (status::NFS4ERR_PERM, Outcome::Invalid),
        ] {
            assert_eq!(outcome(Operation::Read, told), wanted, "{told}");
        }
    }
}
