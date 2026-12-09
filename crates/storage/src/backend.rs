//! Common engine-facing interface implemented by every storage backend.

use std::borrow::Cow;
use std::path::Path;

use crate::{CacheStats, OpenReport, StorageError};

/// Synchronous storage contract used by the engine.
///
/// A backend is owned by one collection. The engine serializes mutations with
/// its collection write lock; implementations may still support concurrent
/// reads through shared references.
pub trait StorageBackend: Send + Sync + Sized {
    fn create_new(
        dir: &Path,
        dim: usize,
        r: usize,
        capacity: u32,
    ) -> Result<Self, StorageError>;

    fn open_existing(
        dir: &Path,
        dim: usize,
        r: usize,
        required_slots: u32,
    ) -> Result<(Self, OpenReport), StorageError>;

    /// Returns a borrowed slice for mmap and owned storage for file backends.
    fn read_vector_cow(&self, node_id: u32) -> Result<Cow<'_, [f32]>, StorageError>;
    fn write_vector(&mut self, node_id: u32, vector: &[f32]) -> Result<(), StorageError>;
    fn read_edges(&self, node_id: u32) -> Result<Vec<u32>, StorageError>;
    fn read_edges_into(&self, node_id: u32, out: &mut Vec<u32>) -> Result<(), StorageError>;
    fn write_edges(&mut self, node_id: u32, edges: &[u32]) -> Result<(), StorageError>;
    fn resize(&mut self, new_capacity: u32) -> Result<(), StorageError>;
    fn flush(&self) -> Result<(), StorageError>;
    fn dim(&self) -> usize;
    fn r(&self) -> usize;
    fn capacity(&self) -> u32;
    fn disk_usage_bytes(&self) -> u64;
    /// Counters of the backend's own page cache; `None` when the backend
    /// relies on the kernel page cache (mmap).
    fn cache_stats(&self) -> Option<CacheStats> { None }
    /// Hint that these vectors are about to be read; backends with their
    /// own cache load them with one batched I/O. Never changes results.
    fn prefetch_vectors(&self, _node_ids: &[u32]) -> Result<(), StorageError> { Ok(()) }
    /// Like [`StorageBackend::prefetch_vectors`], for adjacency lists.
    fn prefetch_edges(&self, _node_ids: &[u32]) -> Result<(), StorageError> { Ok(()) }

    /// Whether [`StorageBackend::write_edges_shared`] is available (used by
    /// the parallel graph build).
    fn supports_shared_edge_writes(&self) -> bool { false }

    /// Replaces `node_id`'s adjacency list through a shared reference, with
    /// the same validation as [`StorageBackend::write_edges`].
    ///
    /// # Safety
    /// While this call runs, no other thread may read or write the
    /// adjacency list of `node_id`, and no thread may resize the store.
    /// Other nodes' adjacency lists and all vectors may be accessed.
    unsafe fn write_edges_shared(&self, node_id: u32, edges: &[u32]) -> Result<(), StorageError> {
        let _ = (node_id, edges);
        Err(StorageError::InvalidArgument("this storage backend does not support shared edge writes".into()))
    }
}

#[cfg(feature = "mmap")]
impl StorageBackend for crate::memory::DiskStore {
    fn create_new(dir: &Path, dim: usize, r: usize, capacity: u32) -> Result<Self, StorageError> {
        Self::create_new(dir, dim, r, capacity)
    }
    fn open_existing(dir: &Path, dim: usize, r: usize, required_slots: u32) -> Result<(Self, OpenReport), StorageError> {
        Self::open_existing(dir, dim, r, required_slots)
    }
    fn read_vector_cow(&self, node_id: u32) -> Result<Cow<'_, [f32]>, StorageError> {
        self.read_vector(node_id).map(Cow::Borrowed)
    }
    fn write_vector(&mut self, node_id: u32, vector: &[f32]) -> Result<(), StorageError> {
        Self::write_vector(self, node_id, vector)
    }
    fn read_edges(&self, node_id: u32) -> Result<Vec<u32>, StorageError> {
        Self::read_edges(self, node_id)
    }
    fn read_edges_into(&self, node_id: u32, out: &mut Vec<u32>) -> Result<(), StorageError> {
        Self::read_edges_into(self, node_id, out)
    }
    fn write_edges(&mut self, node_id: u32, edges: &[u32]) -> Result<(), StorageError> {
        Self::write_edges(self, node_id, edges)
    }
    fn resize(&mut self, new_capacity: u32) -> Result<(), StorageError> { Self::resize(self, new_capacity) }
    fn flush(&self) -> Result<(), StorageError> { Self::flush(self) }
    fn dim(&self) -> usize { Self::dim(self) }
    fn r(&self) -> usize { Self::r(self) }
    fn capacity(&self) -> u32 { Self::capacity(self) }
    fn disk_usage_bytes(&self) -> u64 { Self::disk_usage_bytes(self) }
    fn supports_shared_edge_writes(&self) -> bool { true }
    unsafe fn write_edges_shared(&self, node_id: u32, edges: &[u32]) -> Result<(), StorageError> {
        // SAFETY: same contract as the trait method.
        unsafe { Self::write_edges_shared(self, node_id, edges) }
    }
}

#[cfg(feature = "disk")]
impl<F: crate::block::BlockFile> StorageBackend for crate::paged::PagedStore<F> {
    fn create_new(dir: &Path, dim: usize, r: usize, capacity: u32) -> Result<Self, StorageError> {
        Self::create_new(dir, dim, r, capacity)
    }
    fn open_existing(dir: &Path, dim: usize, r: usize, required_slots: u32) -> Result<(Self, OpenReport), StorageError> {
        Self::open_existing(dir, dim, r, required_slots)
    }
    fn read_vector_cow(&self, node_id: u32) -> Result<Cow<'_, [f32]>, StorageError> {
        self.read_vector(node_id).map(Cow::Owned)
    }
    fn write_vector(&mut self, node_id: u32, vector: &[f32]) -> Result<(), StorageError> {
        Self::write_vector(self, node_id, vector)
    }
    fn read_edges(&self, node_id: u32) -> Result<Vec<u32>, StorageError> { Self::read_edges(self, node_id) }
    fn read_edges_into(&self, node_id: u32, out: &mut Vec<u32>) -> Result<(), StorageError> {
        Self::read_edges_into(self, node_id, out)
    }
    fn write_edges(&mut self, node_id: u32, edges: &[u32]) -> Result<(), StorageError> {
        Self::write_edges(self, node_id, edges)
    }
    fn resize(&mut self, new_capacity: u32) -> Result<(), StorageError> { Self::resize(self, new_capacity) }
    fn flush(&self) -> Result<(), StorageError> { Self::flush(self) }
    fn dim(&self) -> usize { Self::dim(self) }
    fn r(&self) -> usize { Self::r(self) }
    fn capacity(&self) -> u32 { Self::capacity(self) }
    fn disk_usage_bytes(&self) -> u64 { Self::disk_usage_bytes(self) }
    fn cache_stats(&self) -> Option<CacheStats> { Some(self.cache_stats()) }
    fn prefetch_vectors(&self, node_ids: &[u32]) -> Result<(), StorageError> { Self::prefetch_vectors(self, node_ids) }
    fn prefetch_edges(&self, node_ids: &[u32]) -> Result<(), StorageError> { Self::prefetch_edges(self, node_ids) }
    fn supports_shared_edge_writes(&self) -> bool { true }
    unsafe fn write_edges_shared(&self, node_id: u32, edges: &[u32]) -> Result<(), StorageError> {
        // Internally synchronised; the trait's contract is stricter than needed.
        Self::write_edges_shared(self, node_id, edges)
    }
}
