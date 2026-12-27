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
    /// The tenant's key is destroyed. Final.
    KeyDestroyed,
    /// Anything else. What was written may be lost.
    Io,
}

impl PosixErrno {
    /// Every one of them.
    pub const ALL: [Self; 17] = [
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
        Self::AccessDenied,
        Self::ReadOnly,
        Self::Invalid,
        Self::NotSupported,
        Self::Again,
        Self::KeyDestroyed,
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
            Self::AccessDenied => "EACCES",
            Self::ReadOnly => "EROFS",
            Self::Invalid => "EINVAL",
            Self::NotSupported => "EOPNOTSUPP",
            Self::Again => "EAGAIN",
            Self::KeyDestroyed => "EKEYREVOKED",
            Self::Io => "EIO",
        }
    }

    /// The other way. `None` for the reason of something else, such as a
    /// refused certificate.
    #[must_use]
    pub fn from_reason(reason: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.as_str() == reason)
    }
}

#[cfg(test)]
mod tests {
    use super::PosixErrno;

    #[test]
    fn every_reason_is_read_as_what_it_was() {
        for e in PosixErrno::ALL {
            assert_eq!(PosixErrno::from_reason(e.as_str()), Some(e));
        }
        assert_eq!(PosixErrno::from_reason("EXDEV: more"), None);
    }
}
