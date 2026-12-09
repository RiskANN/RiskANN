//! Shared types and constants for RiskANN storage backends.

use std::{fmt, io};

pub const VECTORS_FILE: &str = "vectors.bin";
pub const GRAPH_FILE: &str = "graph.bin";
/// Sentinel that terminates an adjacency list.
pub const EMPTY_EDGE: u32 = u32::MAX;
/// Largest supported capacity; `u32::MAX` is reserved for [`EMPTY_EDGE`].
pub const MAX_CAPACITY: u32 = u32::MAX - 1;

/// Typed storage errors. `Io` contexts may contain file paths; callers that
/// face untrusted clients must log them rather than return them.
#[derive(Debug)]
pub enum StorageError {
    Io { context: String, source: io::Error },
    InvalidArgument(String),
    OutOfBounds { node_id: u32, capacity: u32 },
    DimensionMismatch { expected: usize, got: usize },
    NonFinite { node_id: u32 },
    TooManyEdges { count: usize, max: usize },
    InvalidEdge { node_id: u32, edge: u32, reason: &'static str },
    Corrupt(String),
    Overflow(&'static str),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(f, "I/O error ({context}): {source}"),
            Self::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            Self::OutOfBounds { node_id, capacity } => write!(f, "node id {node_id} is out of bounds (capacity {capacity})"),
            Self::DimensionMismatch { expected, got } => write!(f, "vector has {got} components, expected {expected}"),
            Self::NonFinite { node_id } => write!(f, "vector for node {node_id} contains NaN or infinity"),
            Self::TooManyEdges { count, max } => write!(f, "{count} edges exceed the maximum degree {max}"),
            Self::InvalidEdge { node_id, edge, reason } => write!(f, "invalid edge {node_id} -> {edge}: {reason}"),
            Self::Corrupt(m) => write!(f, "corrupt or inconsistent storage: {m}"),
            Self::Overflow(what) => write!(f, "arithmetic overflow computing {what}"),
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self { Self::Io { source, .. } => Some(source), _ => None }
    }
}

pub(crate) fn io_err(context: String) -> impl FnOnce(io::Error) -> StorageError {
    move |source| StorageError::Io { context, source }
}

/// Result of opening an existing store. A capacity mismatch is repaired by
/// growing the shorter file; storage is never truncated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenReport {
    pub vectors_capacity: u32,
    pub graph_capacity: u32,
    pub repaired: bool,
}

pub(crate) const F32_BYTES: usize = std::mem::size_of::<f32>();
pub(crate) const U32_BYTES: usize = std::mem::size_of::<u32>();

/// Record sizes in bytes: `(vector record, adjacency record)`.
#[allow(dead_code)] // unused when only the mmap backend is compiled
pub(crate) fn strides(dim: usize, r: usize) -> Result<(usize, usize), StorageError> {
    if dim == 0 { return Err(StorageError::InvalidArgument("dim must be > 0".into())); }
    if r == 0 { return Err(StorageError::InvalidArgument("r must be > 0".into())); }
    let vs = dim.checked_mul(F32_BYTES).ok_or(StorageError::Overflow("vector record size"))?;
    let gs = r.checked_mul(U32_BYTES).ok_or(StorageError::Overflow("graph record size"))?;
    Ok((vs, gs))
}

#[allow(dead_code)]
pub(crate) fn validate_capacity(capacity: u32) -> Result<(), StorageError> {
    if capacity == 0 || capacity > MAX_CAPACITY {
        return Err(StorageError::InvalidArgument(format!("capacity must be in 1..={MAX_CAPACITY}")));
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn byte_len(capacity: u32, stride: usize) -> Result<u64, StorageError> {
    let bytes = (capacity as u64).checked_mul(stride as u64).ok_or(StorageError::Overflow("file size"))?;
    usize::try_from(bytes).map_err(|_| StorageError::Overflow("file size"))?;
    Ok(bytes)
}

#[allow(dead_code)]
pub(crate) fn capacity_from_len(len: u64, stride: usize, name: &str) -> Result<u32, StorageError> {
    let stride64 = u64::try_from(stride).map_err(|_| StorageError::Overflow("record size"))?;
    if len == 0 { return Err(StorageError::Corrupt(format!("{name} is empty"))); }
    if len % stride64 != 0 {
        return Err(StorageError::Corrupt(format!("{name} length {len} is not a multiple of the record size {stride}")));
    }
    let cap = len / stride64;
    if cap > MAX_CAPACITY as u64 {
        return Err(StorageError::Corrupt(format!("{name} holds {cap} slots, more than the supported maximum")));
    }
    Ok(cap as u32)
}

/// Counters of a backend's block cache since it was opened.
///
/// `hits`/`misses` count demand page lookups (a record spanning two pages
/// counts twice); a lookup served by an earlier prefetch is a hit.
/// `prefetched` counts pages loaded ahead of use, `pages_read`/
/// `pages_written` all pages moved to or from the files, and `write_ios`
/// write calls after coalescing adjacent pages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub pages_read: u64,
    pub pages_written: u64,
    pub write_ios: u64,
    pub prefetched: u64,
    /// Prefetch calls that issued I/O (`prefetched / prefetch_batches` is
    /// the mean batch size).
    pub prefetch_batches: u64,
    /// Wall time spent waiting for file reads and writes, summed over
    /// threads, in microseconds.
    pub read_wait_us: u64,
    pub write_wait_us: u64,
    pub page_size: usize,
    pub capacity_pages: usize,
    pub shards: usize,
    pub resident_pages: usize,
    pub dirty_pages: usize,
    /// Memory held for page buffers: cached pages, pages being loaded or
    /// written back, and free pages kept for reuse. Grows to the most pages
    /// ever alive at once; never returned while the store is open.
    pub buffer_bytes: usize,
}

impl CacheStats {
    /// Fraction of page lookups served from memory (0 when nothing was read).
    pub fn hit_ratio(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 { 0.0 } else { self.hits as f64 / total as f64 }
    }
}
