//! Records of data operations (`I-NG7`; ADR-009, amendment of 2026-12-28).
//!
//! One node makes thousands of them each second, so they do not go into the audit
//! group's log, which is kept in memory. They take this way: a request leaves a
//! [`Record`] with the [`recorder`]; the node writes it to its [`spool`]; a file of the spool becomes a
//! [`segment`] for each tenant in it; each is stored as an object; and the audit group is
//! told of them.

pub mod events;
pub mod fetch;
pub mod group;
pub mod ledger;
pub mod limits;
pub mod merge;
pub mod places;
pub mod read;
pub mod record;
pub mod recorder;
pub mod segment;
pub mod ship;
pub mod spool;
pub mod writer;

/// A node's clock may be ahead of another's by so much. More than that is wrong.
pub(crate) const AHEAD_MS: u64 = 20_000;

pub use record::{Operation, Outcome, Record, Surface, Who};

#[cfg(test)]
pub(crate) mod tests;
