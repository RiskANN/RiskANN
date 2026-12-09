//! Record layer shared by every file-based backend.
//!
//! On-disk format (unchanged, shared with the mmap backend):
//! * `vectors.bin`: `capacity` records of `dim` native-endian `f32`;
//! * `graph.bin`: `capacity` records of `r` native-endian `u32`, padded with
//!   [`EMPTY_EDGE`] (fresh slots are all `0xFF`).
//!
//! All record access goes through one [`CachedFiles`] page cache; the
//! backend type `F` only decides how pages move to and from disk.

use crate::block::{fill_to_end, BlockFile, IoOptions};
use crate::cache::{effective_page_size, CacheConfig, CachedFiles, GRAPH, VEC};
use crate::common::{
    byte_len, capacity_from_len, strides, validate_capacity, CacheStats, OpenReport, StorageError, EMPTY_EDGE,
    GRAPH_FILE, VECTORS_FILE,
};
use std::collections::HashSet;
use std::fmt;
use std::path::Path;

/// Vector and adjacency storage over two files and a shared page cache.
///
/// Reads take `&self` and may run concurrently; writes take `&mut self`.
/// Writes are durable after [`PagedStore::flush`]. Dropping the store hands
/// pending writes to the OS without syncing them.
pub struct PagedStore<F: BlockFile> {
    files: CachedFiles<F>,
    dim: usize,
    r: usize,
    capacity: u32,
    vec_stride: usize,
    graph_stride: usize,
    cache_config: CacheConfig,
}

impl<F: BlockFile> fmt::Debug for PagedStore<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(std::any::type_name::<Self>())
            .field("dim", &self.dim)
            .field("r", &self.r)
            .field("capacity", &self.capacity)
            .field("page_size", &self.files.page_size())
            .field("io", self.files.file(VEC).options())
            .finish()
    }
}

impl<F: BlockFile> PagedStore<F> {
    /// Creates both files with cache and I/O options from the environment
    /// ([`CacheConfig::from_env`], [`IoOptions::from_env`]). Existing files
    /// are never overwritten.
    pub fn create_new(dir: &Path, dim: usize, r: usize, capacity: u32) -> Result<Self, StorageError> {
        Self::create_with(dir, dim, r, capacity, CacheConfig::from_env()?, F::Options::from_env()?)
    }

    /// Creates both files with explicit cache and I/O options.
    pub fn create_with(
        dir: &Path,
        dim: usize,
        r: usize,
        capacity: u32,
        cache: CacheConfig,
        io: F::Options,
    ) -> Result<Self, StorageError> {
        let (vec_stride, graph_stride) = strides(dim, r)?;
        validate_capacity(capacity)?;
        let vec_len = byte_len(capacity, vec_stride)?;
        let graph_len = byte_len(capacity, graph_stride)?;
        let vec_file = F::open(&dir.join(VECTORS_FILE), true, &io)?;
        let graph_file = F::open(&dir.join(GRAPH_FILE), true, &io)?;
        // New regions read as zero, which is a valid (zero) vector.
        vec_file.set_len(vec_len)?;
        graph_file.set_len(graph_len)?;
        let page = effective_page_size(&cache, std::slice::from_ref(&graph_file));
        fill_to_end(&graph_file, page, 0, graph_len, 0xFF)?;
        Ok(Self {
            files: CachedFiles::new([vec_file, graph_file], [vec_len, graph_len], &cache)?,
            dim,
            r,
            capacity,
            vec_stride,
            graph_stride,
            cache_config: cache,
        })
    }

    /// Opens existing files with cache and I/O options from the environment.
    /// Grows the shorter file if a previous resize was interrupted.
    pub fn open_existing(dir: &Path, dim: usize, r: usize, required_slots: u32) -> Result<(Self, OpenReport), StorageError> {
        Self::open_with(dir, dim, r, required_slots, CacheConfig::from_env()?, F::Options::from_env()?)
    }

    /// Opens existing files with explicit cache and I/O options.
    pub fn open_with(
        dir: &Path,
        dim: usize,
        r: usize,
        required_slots: u32,
        cache: CacheConfig,
        io: F::Options,
    ) -> Result<(Self, OpenReport), StorageError> {
        let (vec_stride, graph_stride) = strides(dim, r)?;
        let vec_file = F::open(&dir.join(VECTORS_FILE), false, &io)?;
        let graph_file = F::open(&dir.join(GRAPH_FILE), false, &io)?;
        let vec_len = vec_file.len()?;
        let graph_len = graph_file.len()?;
        let cap_v = capacity_from_len(vec_len, vec_stride, VECTORS_FILE)?;
        let cap_g = capacity_from_len(graph_len, graph_stride, GRAPH_FILE)?;
        // A resize can be interrupted after one file has grown. Validate the
        // metadata requirement against the larger on-disk capacity, then grow
        // the shorter file to match it.
        let capacity = cap_v.max(cap_g);
        if capacity < required_slots {
            return Err(StorageError::Corrupt(format!(
                "metadata references {required_slots} vectors but {VECTORS_FILE} holds {cap_v} slots and {GRAPH_FILE} holds {cap_g}"
            )));
        }
        let new_vec_len = byte_len(capacity, vec_stride)?;
        let new_graph_len = byte_len(capacity, graph_stride)?;
        if cap_v < capacity {
            vec_file.set_len(new_vec_len)?;
        }
        if cap_g < capacity {
            graph_file.set_len(new_graph_len)?;
            let page = effective_page_size(&cache, std::slice::from_ref(&graph_file));
            fill_to_end(&graph_file, page, graph_len, new_graph_len, 0xFF)?;
        }
        let store = Self {
            files: CachedFiles::new([vec_file, graph_file], [new_vec_len, new_graph_len], &cache)?,
            dim,
            r,
            capacity,
            vec_stride,
            graph_stride,
            cache_config: cache,
        };
        Ok((store, OpenReport { vectors_capacity: cap_v, graph_capacity: cap_g, repaired: cap_v != cap_g }))
    }

    pub fn dim(&self) -> usize { self.dim }
    pub fn r(&self) -> usize { self.r }
    pub fn capacity(&self) -> u32 { self.capacity }
    pub fn cache_config(&self) -> CacheConfig { self.cache_config }
    pub fn cache_stats(&self) -> CacheStats { self.files.stats() }
    /// I/O options the files were opened with.
    pub fn io_options(&self) -> &F::Options { self.files.file(VEC).options() }

    /// Total logical bytes occupied by the two files.
    pub fn disk_usage_bytes(&self) -> u64 {
        byte_len(self.capacity, self.vec_stride).unwrap_or(0)
            .saturating_add(byte_len(self.capacity, self.graph_stride).unwrap_or(0))
    }

    fn slot_offset(&self, node_id: u32, stride: usize) -> Result<u64, StorageError> {
        if node_id >= self.capacity {
            return Err(StorageError::OutOfBounds { node_id, capacity: self.capacity });
        }
        Ok(node_id as u64 * stride as u64)
    }

    fn validate_vector(&self, node_id: u32, vector: &[f32]) -> Result<u64, StorageError> {
        if vector.len() != self.dim {
            return Err(StorageError::DimensionMismatch { expected: self.dim, got: vector.len() });
        }
        if vector.iter().any(|x| !x.is_finite()) {
            return Err(StorageError::NonFinite { node_id });
        }
        self.slot_offset(node_id, self.vec_stride)
    }

    fn validate_edges(&self, node_id: u32, edges: &[u32]) -> Result<u64, StorageError> {
        if edges.len() > self.r {
            return Err(StorageError::TooManyEdges { count: edges.len(), max: self.r });
        }
        for (i, &edge) in edges.iter().enumerate() {
            if edge == EMPTY_EDGE || edge >= self.capacity {
                return Err(StorageError::InvalidEdge { node_id, edge, reason: "target out of range" });
            }
            if edge == node_id {
                return Err(StorageError::InvalidEdge { node_id, edge, reason: "self-edge" });
            }
            if edges[..i].contains(&edge) {
                return Err(StorageError::InvalidEdge { node_id, edge, reason: "duplicate edge" });
            }
        }
        self.slot_offset(node_id, self.graph_stride)
    }

    /// Reads a vector into a reusable buffer, resizing it to `dim`.
    pub fn read_vector_into(&self, node_id: u32, out: &mut Vec<f32>) -> Result<(), StorageError> {
        let offset = self.slot_offset(node_id, self.vec_stride)?;
        out.resize(self.dim, 0.0);
        self.files.read(VEC, offset, bytemuck::cast_slice_mut(out.as_mut_slice()))
    }

    pub fn read_vector(&self, node_id: u32) -> Result<Vec<f32>, StorageError> {
        let mut out = Vec::with_capacity(self.dim);
        self.read_vector_into(node_id, &mut out)?;
        Ok(out)
    }

    pub fn write_vector(&mut self, node_id: u32, vector: &[f32]) -> Result<(), StorageError> {
        let offset = self.validate_vector(node_id, vector)?;
        self.files.write(VEC, offset, bytemuck::cast_slice(vector))
    }

    /// Appends the adjacency list to `out` without clearing it.
    pub fn read_edges_into(&self, node_id: u32, out: &mut Vec<u32>) -> Result<(), StorageError> {
        let offset = self.slot_offset(node_id, self.graph_stride)?;
        let start = out.len();
        out.resize(start + self.r, EMPTY_EDGE);
        if let Err(e) = self.files.read(GRAPH, offset, bytemuck::cast_slice_mut(&mut out[start..])) {
            out.truncate(start);
            return Err(e);
        }
        let used = out[start..].iter().position(|&e| e == EMPTY_EDGE).unwrap_or(self.r);
        out.truncate(start + used);
        Ok(())
    }

    pub fn read_edges(&self, node_id: u32) -> Result<Vec<u32>, StorageError> {
        let mut out = Vec::with_capacity(self.r);
        self.read_edges_into(node_id, &mut out)?;
        Ok(out)
    }

    pub fn write_edges(&mut self, node_id: u32, edges: &[u32]) -> Result<(), StorageError> {
        self.write_edges_shared(node_id, edges)
    }

    /// [`Self::write_edges`] through a shared reference, for parallel graph
    /// builds. The cache serialises page updates, so concurrent calls are
    /// memory-safe; calls for the *same* node may interleave across a page
    /// boundary, so callers give each node to one thread at a time.
    pub fn write_edges_shared(&self, node_id: u32, edges: &[u32]) -> Result<(), StorageError> {
        let offset = self.validate_edges(node_id, edges)?;
        let mut padded = vec![EMPTY_EDGE; self.r];
        padded[..edges.len()].copy_from_slice(edges);
        self.files.write(GRAPH, offset, bytemuck::cast_slice(&padded))
    }

    /// Writes cached changes to the files and syncs them to the device.
    pub fn flush(&self) -> Result<(), StorageError> {
        self.files.flush()
    }

    /// Grows both files; shrinking is deliberately unsupported. New vector
    /// slots read as zero and new adjacency slots as empty.
    pub fn resize(&mut self, new_capacity: u32) -> Result<(), StorageError> {
        validate_capacity(new_capacity)?;
        if new_capacity <= self.capacity {
            return Err(StorageError::InvalidArgument(format!(
                "new capacity {new_capacity} must exceed current capacity {}", self.capacity
            )));
        }
        self.flush()?;
        let old_vec_len = byte_len(self.capacity, self.vec_stride)?;
        let old_graph_len = byte_len(self.capacity, self.graph_stride)?;
        let new_vec_len = byte_len(new_capacity, self.vec_stride)?;
        let new_graph_len = byte_len(new_capacity, self.graph_stride)?;
        // The page holding the old end-of-file changes on disk below.
        self.files.invalidate_from(VEC, old_vec_len)?;
        self.files.invalidate_from(GRAPH, old_graph_len)?;
        self.files.set_len(VEC, new_vec_len)?;
        self.files.set_len(GRAPH, new_graph_len)?;
        fill_to_end(self.files.file(GRAPH), self.files.page_size(), old_graph_len, new_graph_len, 0xFF)?;
        self.capacity = new_capacity;
        self.flush()
    }

    fn check_batch<T>(ids: &[u32], outputs: &[T]) -> Result<(), StorageError> {
        if ids.len() != outputs.len() {
            return Err(StorageError::InvalidArgument(format!(
                "batch has {} node IDs but {} output buffers", ids.len(), outputs.len()
            )));
        }
        Ok(())
    }

    /// Loads the pages holding these vectors into the cache with one batched
    /// read (concurrent on io_uring). A hint: later reads return the same
    /// data either way.
    pub fn prefetch_vectors(&self, node_ids: &[u32]) -> Result<(), StorageError> {
        self.prefetch_records(VEC, node_ids, self.vec_stride)
    }

    /// Like [`Self::prefetch_vectors`], for adjacency lists.
    pub fn prefetch_edges(&self, node_ids: &[u32]) -> Result<(), StorageError> {
        self.prefetch_records(GRAPH, node_ids, self.graph_stride)
    }

    fn prefetch_records(&self, file: usize, node_ids: &[u32], stride: usize) -> Result<(), StorageError> {
        if let Some(&node_id) = node_ids.iter().find(|&&id| id >= self.capacity) {
            return Err(StorageError::OutOfBounds { node_id, capacity: self.capacity });
        }
        self.files.prefetch(file, node_ids.iter().map(|&id| (id as u64 * stride as u64, stride)))
    }

    /// Reads several vectors; pages not in cache are loaded together
    /// (concurrently on io_uring).
    pub fn read_vectors_batch(&self, node_ids: &[u32]) -> Result<Vec<Vec<f32>>, StorageError> {
        let mut outputs = vec![Vec::with_capacity(self.dim); node_ids.len()];
        self.read_vectors_batch_into(node_ids, &mut outputs)?;
        Ok(outputs)
    }

    /// Like [`Self::read_vectors_batch`], reusing caller-owned buffers.
    pub fn read_vectors_batch_into(&self, node_ids: &[u32], outputs: &mut [Vec<f32>]) -> Result<(), StorageError> {
        Self::check_batch(node_ids, outputs)?;
        self.prefetch_vectors(node_ids)?;
        for (&id, out) in node_ids.iter().zip(outputs) {
            self.read_vector_into(id, out)?;
        }
        Ok(())
    }

    /// Reads several adjacency lists; each output is replaced, not appended to.
    pub fn read_edges_batch(&self, node_ids: &[u32]) -> Result<Vec<Vec<u32>>, StorageError> {
        let mut outputs = vec![Vec::with_capacity(self.r); node_ids.len()];
        self.read_edges_batch_into(node_ids, &mut outputs)?;
        Ok(outputs)
    }

    pub fn read_edges_batch_into(&self, node_ids: &[u32], outputs: &mut [Vec<u32>]) -> Result<(), StorageError> {
        Self::check_batch(node_ids, outputs)?;
        self.prefetch_edges(node_ids)?;
        for (&id, out) in node_ids.iter().zip(outputs) {
            out.clear();
            self.read_edges_into(id, out)?;
        }
        Ok(())
    }

    /// Writes several vectors. Every request is validated (including
    /// duplicate ids) before anything is written.
    pub fn write_vectors_batch(&mut self, writes: &[(u32, &[f32])]) -> Result<(), StorageError> {
        let mut seen = HashSet::with_capacity(writes.len());
        for &(id, vector) in writes {
            if !seen.insert(id) {
                return Err(StorageError::InvalidArgument(format!("duplicate node {id} in vector batch")));
            }
            self.validate_vector(id, vector)?;
        }
        writes.iter().try_for_each(|&(id, v)| self.write_vector(id, v))
    }

    /// Writes several adjacency lists, validating all of them first.
    pub fn write_edges_batch(&mut self, writes: &[(u32, &[u32])]) -> Result<(), StorageError> {
        let mut seen = HashSet::with_capacity(writes.len());
        for &(id, edges) in writes {
            if !seen.insert(id) {
                return Err(StorageError::InvalidArgument(format!("duplicate node {id} in edge batch")));
            }
            self.validate_edges(id, edges)?;
        }
        writes.iter().try_for_each(|&(id, e)| self.write_edges(id, e))
    }
}
