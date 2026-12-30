//! Chunk Storage for Kiseki.
//!
//! Manages encrypted, content-addressed chunks. Chunks are immutable
//! (I-C1), reference-counted (I-C2), placed in affinity pools (I-C3),
//! and protected by retention holds (I-C2b).
//!
//! Invariant mapping:
//!   - I-C1 — chunks immutable; no update API
//!   - I-C2 — no GC while refcount > 0
//!   - I-C2b — no GC while retention hold active
//!   - I-C3 — placement per affinity policy
//!   - I-C4 — EC per pool (durability strategy)

#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod async_ops;
pub mod crush_placement_kernel;
pub mod device;
pub mod dying;
pub mod ec;
pub mod error;

#[cfg(any(feature = "gpu-cuda", feature = "gpu-rocm", test))]
#[allow(unsafe_code)]
pub mod gpu_direct;
pub mod persistent;
pub mod persistent_store;
pub mod placement;
pub mod pool;
pub mod rebalance;
pub mod reclaim_fence;
pub mod reclaim_fence_kernel;
pub mod scrub_engine;
mod shared_flush;
pub mod slab;
pub mod small_object_store;
pub mod store;
pub mod striping;

pub use async_ops::{arc_async, AsyncChunkOps, Held, SyncBridge};
pub use ec::EcEncoded;
pub use error::ChunkError;
#[cfg(any(feature = "gpu-cuda", feature = "gpu-rocm", test))]
pub use gpu_direct::{GpuBackend, GpuDmaAllocator, GpuDmaBuffer, MockDmaAllocator};
pub use persistent_store::{ChunkFlusher, PersistentChunkStore};
pub use pool::{select_pool_for_write, AffinityPool, DeviceClass, DurabilityStrategy};
pub use reclaim_fence::{Cover, ReclaimFence};
pub use small_object_store::{SmallObjectFlusher, SmallObjectStore};
pub use store::{
    pool_of, ChunkOps, ChunkStore, FragmentSet, OnDevice, SealedUnder, SegmentPart, StorageStats,
    StoredSet, AUDIT_SEGMENTS, WHOLE_COPY,
};
