//! Synchronous Linux `O_DIRECT` backend.
//!
//! The kernel page cache is bypassed, so RiskANN's page cache is the only
//! cache: memory use is bounded by [`crate::CacheConfig`], which is what
//! makes this backend suitable for datasets larger than RAM. Transfers are
//! whole aligned pages; alignment is discovered once per file at open.

use crate::block::posix_block_file;
use crate::paged::PagedStore;

posix_block_file!(DirectFile, true, "A storage file opened with `O_DIRECT`.");

/// Direct-I/O backend with a bounded page cache.
pub type DirectIoDiskStore = PagedStore<DirectFile>;
