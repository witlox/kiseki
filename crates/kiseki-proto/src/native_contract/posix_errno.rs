//! Why a POSIX verb was refused, as the reason of an error (ADR-042 §1.4).
//!
//! A status alone does not tell "nothing has this name" from "the file is
//! gone", or a full directory from another shard. The reason is the name of an
//! errno and nothing else: no name and no path of a tenant is in it.

/// What a mount answers to the program that asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PosixErrno {
    /// Nothing has the name, or the namespace does not exist.
    NoEntry,
    /// The file, directory or symlink that the client has is gone.
    Stale,
    /// The name is taken.
    Exists,
    /// It is not a directory.
    NotDirectory,
    /// It is a directory.
    IsDirectory,
    /// The directory has something in it.
    NotEmpty,
    /// The rename would lead into another shard (I-L8).
    CrossDevice,
    /// The name, or the target of a symlink, is too long.
    NameTooLong,
    /// The file would be too large.
    FileTooLarge,
    /// No space.
    NoSpace,
    /// The tenant, or the namespace, has all that it may have (I-T2).
    Quota,
    /// The requester has no right to it, and may know that it is there.
    AccessDenied,
    /// The namespace takes no writes.
    ReadOnly,
    /// The request makes no sense.
    Invalid,
    /// Not built.
    NotSupported,
    /// Not now. Ask again.
    Again,
    /// The tenant asks for more in a second than it may (I-T2). Nothing was done, and the server
    /// is there: ask again for as long as it says so.
    TooMany,
    /// The tenant's key is destroyed. Final.
    KeyDestroyed,
    /// The lease that the request was made under is not that of the file (I-NG12). The reason
    /// says more: see [`Fenced`].
    Fenced,
    /// Somebody else changed the file since it was written to under a lease. What was written
    /// is dropped: read it again.
    Changed,
    /// Anything else. What was written may be lost.
    Io,
}

impl PosixErrno {
    /// Every one of them.
    pub const ALL: [Self; 21] = [
        Self::NoEntry,
        Self::Stale,
        Self::Exists,
        Self::NotDirectory,
        Self::IsDirectory,
        Self::NotEmpty,
        Self::CrossDevice,
        Self::NameTooLong,
        Self::FileTooLarge,
        Self::NoSpace,
        Self::Quota,
        Self::AccessDenied,
        Self::ReadOnly,
        Self::Invalid,
        Self::NotSupported,
        Self::Again,
        Self::TooMany,
        Self::KeyDestroyed,
        Self::Fenced,
        Self::Changed,
        Self::Io,
    ];

    /// The reason on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoEntry => "ENOENT",
            Self::Stale => "ESTALE",
            Self::Exists => "EEXIST",
            Self::NotDirectory => "ENOTDIR",
            Self::IsDirectory => "EISDIR",
            Self::NotEmpty => "ENOTEMPTY",
            Self::CrossDevice => "EXDEV",
            Self::NameTooLong => "ENAMETOOLONG",
            Self::FileTooLarge => "EFBIG",
            Self::NoSpace => "ENOSPC",
            Self::Quota => "EDQUOT",
            Self::AccessDenied => "EACCES",
            Self::ReadOnly => "EROFS",
            Self::Invalid => "EINVAL",
            Self::NotSupported => "EOPNOTSUPP",
            Self::Again => "EAGAIN",
            Self::TooMany => "ETOOMANY",
            Self::KeyDestroyed => "EKEYREVOKED",
            Self::Fenced => "EFENCED",
            Self::Changed => "ECHANGED",
            Self::Io => "EIO",
        }
    }

    /// The other way. `None` for the reason of something else, such as a
    /// refused certificate.
    #[must_use]
    pub fn from_reason(reason: &str) -> Option<Self> {
        if Fenced::read(reason).is_some() {
            return Some(Self::Fenced);
        }
        Self::ALL.into_iter().find(|e| e.as_str() == reason)
    }
}

/// Why a change under a lease was refused (I-NG12, I-NG18).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fenced {
    /// The token of the lease that the file has, 0 if it has none.
    pub current: u64,
    /// Whether the same change was made earlier, when the lease was good. `None`: that is not
    /// known.
    pub taken: Option<bool>,
}

impl Fenced {
    /// The reason on the wire.
    #[must_use]
    pub fn reason(self) -> String {
        let taken = match self.taken {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        };
        let name = PosixErrno::Fenced.as_str();
        format!("{name} current={} taken={taken}", self.current)
    }

    /// The other way.
    #[must_use]
    pub fn read(reason: &str) -> Option<Self> {
        let rest = reason.strip_prefix(PosixErrno::Fenced.as_str())?;
        let (current, taken) = rest.strip_prefix(" current=")?.split_once(" taken=")?;
        let taken = match taken {
            "yes" => Some(true),
            "no" => Some(false),
            "unknown" => None,
            _ => return None,
        };
        let current = current.parse().ok()?;
        Some(Self { current, taken })
    }
}

#[cfg(test)]
mod tests {
    use super::{Fenced, PosixErrno};

    #[test]
    fn a_fenced_change_says_whether_it_was_made() {
        for taken in [Some(true), Some(false), None] {
            let told = Fenced { current: 7, taken };
            assert_eq!(Fenced::read(&told.reason()), Some(told));
            let errno = PosixErrno::from_reason(&told.reason());
            assert_eq!(errno, Some(PosixErrno::Fenced));
        }
        for other in [
            "EFENCED",
            "EFENCED current=x taken=no",
            "EFENCED current=1 taken=",
        ] {
            assert_eq!(Fenced::read(other), None);
        }
    }

    #[test]
    fn every_reason_is_read_as_what_it_was() {
        for e in PosixErrno::ALL {
            assert_eq!(PosixErrno::from_reason(e.as_str()), Some(e));
        }
        assert_eq!(PosixErrno::from_reason("EXDEV: more"), None);
    }
}
