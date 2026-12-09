//! Buffered file backend: positional `pread`/`pwrite` through the kernel
//! page cache, plus RiskANN's own page cache (which saves the syscalls).
//!
//! The on-disk layout is shared with the mmap backend.

use crate::block::posix_block_file;
use crate::paged::PagedStore;

posix_block_file!(BufferedFile, false, "A storage file accessed with buffered positional I/O.");

/// File-I/O backend that never memory-maps its files.
pub type BufferedDiskStore = PagedStore<BufferedFile>;
