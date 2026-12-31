//! Log context for Kiseki.
//!
//! The Log accepts deltas from the Composition context, assigns total
//! ordering within a shard via Raft, replicates for durability, and
//! manages shard lifecycle (split, compaction, truncation).
//!
//! Invariant mapping:
//!   - I-L1 — total order within a shard (Raft sequence numbers)
//!   - I-L2 — durable on majority before ack (Raft commit)
//!   - I-L3 — delta immutable once committed (append-only store)
//!   - I-L4 — GC requires all consumers advanced (watermark check)
//!   - I-L6 — hard shard ceiling triggers split
//!   - I-L7 — header/payload structural separation

#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod auto_split;
pub mod committer_pipeline;
pub mod compaction_worker;
pub mod counts;
pub mod delta;
pub mod error;
pub mod fence;
pub mod grpc;
pub mod instrumented;
pub mod intent;
pub mod intent_committer;
pub mod intent_fan_coalescer;
pub mod intent_metrics;
pub mod intent_seal;
pub mod intent_sync;
pub mod leases;
pub mod maintenance;
mod member_behind;
pub mod member_watch;
pub mod metrics;
pub mod old_keys;
pub mod payloads;
pub mod persistent_store;
pub mod pins;
pub mod raft;
pub mod raft_intent_sink;
pub mod raft_shard_store;
pub mod raft_store;
pub mod round;
pub mod settled;
pub mod shard;
pub mod shard_committer;
pub mod shard_inline_threshold;
pub mod shard_kernel;
pub mod split;
pub mod split_merge_kernel;
pub mod splitting;
pub mod store;
#[cfg(test)]
#[path = "../tests/common/sealed.rs"]
mod test_sealed;
pub mod traits;
pub mod voter;
pub mod watermark;

pub use delta::{Delta, DeltaHeader, DeltaPayload, OperationType};
pub use error::LogError;
pub use instrumented::InstrumentedLogOps;
pub use metrics::LogMetrics;
pub use persistent_store::PersistentShardStore;
pub use raft_shard_store::RaftShardStore;
pub use shard::{ShardConfig, ShardInfo, ShardState};
pub use store::MemShardStore;
pub use traits::{AppendDeltaRequest, LogOps, ReadDeltasRequest};
pub use watermark::ConsumerWatermarks;
