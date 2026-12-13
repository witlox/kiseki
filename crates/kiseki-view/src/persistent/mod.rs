//! Persistent `ViewStore` (ADR-040).
//!
//! Symmetric to `kiseki_composition::persistent` (which makes
//! `compositions` durable across restart). For views, ADR-040 §D11
//! specifies "all of it persists" since views aren't transient — but
//! pins ARE session state with millisecond TTLs, so they're dropped
//! on restart and clients re-pin.
//!
//! Module layout mirrors the composition equivalent:
//!   - `storage` — `ViewStorage` trait + `MemoryStorage` impl
//!   - `fjall`   — `PersistentFjallStorage` impl. Replaced the redb
//!     backend in ADR-022 rev-7; unlike rev-2/3/4 this was a
//!     dependency removal, not a throughput fix.

pub mod fjall;
pub mod storage;

pub use fjall::{PersistentFjallStorage, VIEW_RECORD_SCHEMA_VERSION};
pub use storage::{MemoryStorage, PersistedView, PersistentStoreError, ViewStorage};
