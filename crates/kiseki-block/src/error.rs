//! Error types for block device operations.

use thiserror::Error;

/// Block device I/O errors.
#[derive(Debug, Error)]
pub enum BlockError {
    /// I/O operation failed.
    #[error("block I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Data corruption detected (CRC32 mismatch).
    #[error(
        "data corruption at offset {offset}: expected CRC {expected:#010x}, got {actual:#010x}"
    )]
    Corruption {
        /// Byte offset on device.
        offset: u64,
        /// Expected CRC32 value.
        expected: u32,
        /// Actual CRC32 value.
        actual: u32,
    },

    /// The device has no such place, or no extent has that length.
    #[error("no place at offset {offset} with length {length} on a device of {size} bytes")]
    Outside {
        /// Of the extent.
        offset: u64,
        /// Of the extent.
        length: u64,
        /// Of the device's data.
        size: u64,
    },

    /// Superblock validation failed.
    #[error("invalid superblock: {0}")]
    InvalidSuperblock(String),

    /// Device is not initialized.
    #[error("device not initialized (no Kiseki superblock found)")]
    NotInitialized,

    /// The device has something of somebody else on it.
    #[error(
        "it has {what} on it, and is not used: name another device, or remove that with wipefs \
         if nothing on it is needed"
    )]
    InUse {
        /// What it looks like.
        what: &'static str,
    },

    /// Something else on this machine has the device open for itself.
    #[error("it is mounted, or part of a volume or RAID that runs: name another device")]
    Busy,

    /// The devices are not the ones that the store wrote down.
    #[error("{0}")]
    WrongDevices(String),

    /// The device had its place, and is not there.
    #[error("the device at place {0} is not there")]
    Away(usize),

    /// Device already initialized (use --force to reinitialize).
    #[error("device already initialized with Kiseki superblock")]
    AlreadyInitialized,

    /// Existing filesystem detected on device.
    #[error("existing filesystem detected: {0}")]
    ExistingFilesystem(String),
}

/// Allocation errors.
#[derive(Debug, Error)]
pub enum AllocError {
    /// Device is full — no extent large enough.
    #[error("device full: requested {requested} bytes, largest free extent is {available} bytes")]
    DeviceFull {
        /// Requested allocation size.
        requested: u64,
        /// Largest available contiguous extent.
        available: u64,
    },

    /// Single-extent request exceeds the per-extent cap. Caller must
    /// split the payload across multiple extents.
    #[error(
        "request {requested} bytes exceeds per-extent cap {max}; caller must split across extents"
    )]
    RequestTooLarge {
        /// Requested allocation size.
        requested: u64,
        /// Maximum bytes (including overhead) per single extent.
        max: u64,
    },

    /// Internal allocator inconsistency.
    #[error("allocator inconsistency: {0}")]
    Inconsistency(String),
}
