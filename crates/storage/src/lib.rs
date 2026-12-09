//! Persistent storage for RiskANN vectors and graph adjacency.
//!
//! Backends (one is selected by the engine's cargo features):
//! * [`DiskStore`] (`mmap`): memory-mapped files; the kernel page cache is
//!   the cache.
//! * [`BufferedDiskStore`] (`disk`), [`DirectIoDiskStore`] (`direct-io`) and
//!   [`IoUringDiskStore`] (`io-uring`): one record layer, [`PagedStore`],
//!   over a bounded write-back page cache ([`CacheConfig`]); they differ
//!   only in how pages reach the disk.

pub mod common;
pub use common::{CacheStats, EMPTY_EDGE, GRAPH_FILE, MAX_CAPACITY, OpenReport, StorageError, VECTORS_FILE};

#[cfg(feature = "mmap")]
pub mod memory;
#[cfg(feature = "mmap")]
pub use memory::DiskStore;

#[cfg(feature = "disk")]
mod aligned;
#[cfg(feature = "disk")]
pub mod block;
#[cfg(feature = "disk")]
pub mod cache;
#[cfg(feature = "disk")]
pub mod paged;
#[cfg(feature = "disk")]
pub use aligned::AlignedBuffer;
#[cfg(feature = "disk")]
pub use cache::CacheConfig;
#[cfg(feature = "disk")]
pub use paged::PagedStore;

#[cfg(feature = "disk")]
pub mod buffered;
#[cfg(feature = "disk")]
pub use buffered::BufferedDiskStore;

#[cfg(feature = "io-uring")]
pub mod uring;
#[cfg(feature = "io-uring")]
pub use uring::{IoUringConfig, IoUringDiskStore};

#[cfg(all(feature = "direct-io", target_os = "linux"))]
pub mod direct_io;
#[cfg(all(feature = "direct-io", target_os = "linux"))]
pub mod buffered_direct;
#[cfg(all(feature = "direct-io", target_os = "linux"))]
pub use buffered_direct::DirectIoDiskStore;
#[cfg(all(feature = "direct-io", target_os = "linux"))]
pub use direct_io::DirectIoAlignment;

#[cfg(all(feature = "direct-io", not(target_os = "linux")))]
compile_error!("the direct-io feature currently requires Linux");

/// Common interface implemented by all storage backends.
pub mod backend;
pub use backend::StorageBackend;
