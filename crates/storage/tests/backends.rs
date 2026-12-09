//! Behaviour shared by every file-based backend, run for each backend with
//! the default cache and with a one-page cache (every access that is not to
//! the same page evicts, including dirty pages).

#![cfg(feature = "disk")]

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use storage::{CacheConfig, StorageError, EMPTY_EDGE, GRAPH_FILE, VECTORS_FILE};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!("riskann-backend-test-{}-{n}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Deterministic xorshift64* generator (no external dependency).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

pub fn tiny_cache() -> CacheConfig {
    CacheConfig::new(1, 4096, 1).unwrap()
}

/// The generic suite. `$store` is the backend type, `$cache` a
/// `CacheConfig` expression.
macro_rules! backend_suite {
    ($mod_name:ident, $store:ty, $cache:expr) => {
        mod $mod_name {
            use super::*;
            type S = $store;

            fn create(dir: &Path, dim: usize, r: usize, cap: u32) -> Result<S, StorageError> {
                S::create_with(dir, dim, r, cap, $cache, Default::default())
            }
            fn open(dir: &Path, dim: usize, r: usize, req: u32) -> Result<(S, storage::OpenReport), StorageError> {
                S::open_with(dir, dim, r, req, $cache, Default::default())
            }

            #[test]
            fn create_write_reopen_preserves_vectors_and_edges() {
                let dir = TempDir::new();
                {
                    let mut s = create(dir.path(), 3, 4, 10).unwrap();
                    s.write_vector(0, &[1.0, 2.0, 3.0]).unwrap();
                    s.write_vector(9, &[7.0, 8.0, 9.0]).unwrap();
                    s.write_edges(0, &[9, 3]).unwrap();
                    s.flush().unwrap();
                }
                let (s, report) = open(dir.path(), 3, 4, 10).unwrap();
                assert!(!report.repaired);
                assert_eq!(s.capacity(), 10);
                assert_eq!(s.read_vector(0).unwrap(), &[1.0, 2.0, 3.0]);
                assert_eq!(s.read_vector(9).unwrap(), &[7.0, 8.0, 9.0]);
                assert_eq!(s.read_edges(0).unwrap(), vec![9, 3]);
            }

            #[test]
            fn reopen_never_truncates() {
                let dir = TempDir::new();
                {
                    let mut s = create(dir.path(), 2, 2, 20_000).unwrap();
                    s.write_vector(19_999, &[5.0, 6.0]).unwrap();
                    s.flush().unwrap();
                }
                let before = std::fs::metadata(dir.path().join(VECTORS_FILE)).unwrap().len();
                let (s, _) = open(dir.path(), 2, 2, 1).unwrap();
                let after = std::fs::metadata(dir.path().join(VECTORS_FILE)).unwrap().len();
                assert_eq!(before, after);
                assert_eq!(s.capacity(), 20_000);
                assert_eq!(s.read_vector(19_999).unwrap(), &[5.0, 6.0]);
            }

            #[test]
            fn first_and_last_slot_and_out_of_bounds() {
                let dir = TempDir::new();
                let mut s = create(dir.path(), 2, 2, 5).unwrap();
                s.write_vector(0, &[0.5, 0.25]).unwrap();
                s.write_vector(4, &[4.5, 4.25]).unwrap();
                assert_eq!(s.read_vector(4).unwrap(), &[4.5, 4.25]);
                assert!(matches!(s.write_vector(5, &[1.0, 1.0]), Err(StorageError::OutOfBounds { node_id: 5, capacity: 5 })));
                assert!(matches!(s.read_vector(5), Err(StorageError::OutOfBounds { .. })));
                assert!(matches!(s.read_edges(u32::MAX), Err(StorageError::OutOfBounds { .. })));
                assert!(matches!(s.write_edges(5, &[]), Err(StorageError::OutOfBounds { .. })));
            }

            #[test]
            fn rejects_wrong_dimension_and_non_finite() {
                let dir = TempDir::new();
                let mut s = create(dir.path(), 3, 2, 2).unwrap();
                assert!(matches!(s.write_vector(0, &[1.0, 2.0]), Err(StorageError::DimensionMismatch { expected: 3, got: 2 })));
                assert!(matches!(s.write_vector(0, &[1.0, f32::NAN, 2.0]), Err(StorageError::NonFinite { node_id: 0 })));
                assert!(matches!(s.write_vector(0, &[1.0, f32::NEG_INFINITY, 2.0]), Err(StorageError::NonFinite { .. })));
            }

            #[test]
            fn edges_empty_max_degree_and_invalid() {
                let dir = TempDir::new();
                let mut s = create(dir.path(), 1, 3, 10).unwrap();
                // Fresh slots are empty lists, not lists of zeros.
                assert!(s.read_edges(7).unwrap().is_empty());
                s.write_edges(1, &[2, 3, 4]).unwrap();
                assert_eq!(s.read_edges(1).unwrap(), vec![2, 3, 4]);
                s.write_edges(1, &[]).unwrap();
                assert!(s.read_edges(1).unwrap().is_empty());
                assert!(matches!(s.write_edges(1, &[2, 3, 4, 5]), Err(StorageError::TooManyEdges { count: 4, max: 3 })));
                assert!(matches!(s.write_edges(1, &[1]), Err(StorageError::InvalidEdge { reason: "self-edge", .. })));
                assert!(matches!(s.write_edges(1, &[2, 2]), Err(StorageError::InvalidEdge { reason: "duplicate edge", .. })));
                assert!(matches!(s.write_edges(1, &[10]), Err(StorageError::InvalidEdge { reason: "target out of range", .. })));
                assert!(matches!(s.write_edges(1, &[EMPTY_EDGE]), Err(StorageError::InvalidEdge { .. })));
            }

            #[test]
            fn read_edges_into_appends() {
                let dir = TempDir::new();
                let mut s = create(dir.path(), 1, 2, 4).unwrap();
                s.write_edges(0, &[1, 2]).unwrap();
                let mut out = vec![99];
                s.read_edges_into(0, &mut out).unwrap();
                assert_eq!(out, vec![99, 1, 2]);
            }

            #[test]
            fn create_new_refuses_to_overwrite() {
                let dir = TempDir::new();
                let _s = create(dir.path(), 2, 2, 2).unwrap();
                assert!(matches!(create(dir.path(), 2, 2, 2), Err(StorageError::Io { .. })));
            }

            #[test]
            fn invalid_shapes_rejected() {
                let dir = TempDir::new();
                assert!(create(dir.path(), 0, 2, 2).is_err());
                assert!(create(dir.path(), 2, 0, 2).is_err());
                assert!(create(dir.path(), 2, 2, 0).is_err());
                assert!(create(dir.path(), 2, 2, u32::MAX).is_err());
            }

            #[test]
            fn malformed_file_length_is_corrupt() {
                let dir = TempDir::new();
                drop(create(dir.path(), 3, 2, 4).unwrap());
                let f = OpenOptions::new().write(true).open(dir.path().join(VECTORS_FILE)).unwrap();
                f.set_len(4 * 12 + 5).unwrap();
                drop(f);
                assert!(matches!(open(dir.path(), 3, 2, 0), Err(StorageError::Corrupt(_))));
            }

            #[test]
            fn empty_file_is_corrupt() {
                let dir = TempDir::new();
                drop(create(dir.path(), 3, 2, 4).unwrap());
                OpenOptions::new().write(true).open(dir.path().join(GRAPH_FILE)).unwrap().set_len(0).unwrap();
                assert!(matches!(open(dir.path(), 3, 2, 0), Err(StorageError::Corrupt(_))));
            }

            #[test]
            fn wrong_shape_on_open_is_corrupt() {
                let dir = TempDir::new();
                drop(create(dir.path(), 3, 2, 4).unwrap()); // 48 bytes of vectors
                // dim 5 -> 20-byte records; 48 is not a multiple.
                assert!(matches!(open(dir.path(), 5, 2, 0), Err(StorageError::Corrupt(_))));
            }

            #[test]
            fn metadata_claiming_more_slots_than_files_is_corrupt() {
                let dir = TempDir::new();
                drop(create(dir.path(), 2, 2, 4).unwrap());
                assert!(matches!(open(dir.path(), 2, 2, 5), Err(StorageError::Corrupt(_))));
            }

            #[test]
            fn missing_files_are_io_errors() {
                let dir = TempDir::new();
                assert!(matches!(open(dir.path(), 2, 2, 0), Err(StorageError::Io { .. })));
            }

            #[test]
            fn resize_preserves_data_and_initialises_new_slots() {
                let dir = TempDir::new();
                let mut s = create(dir.path(), 2, 3, 4).unwrap();
                s.write_vector(3, &[3.0, 3.5]).unwrap();
                s.write_edges(3, &[0, 1]).unwrap();
                s.resize(9).unwrap();
                assert_eq!(s.capacity(), 9);
                assert_eq!(s.read_vector(3).unwrap(), &[3.0, 3.5]);
                assert_eq!(s.read_edges(3).unwrap(), vec![0, 1]);
                assert!(s.read_edges(8).unwrap().is_empty());
                s.write_vector(8, &[8.0, 8.5]).unwrap();
                assert!(s.resize(9).is_err());
                assert!(s.resize(2).is_err());
                drop(s); // no flush: drop must still hand the write to the OS
                let (s, report) = open(dir.path(), 2, 3, 9).unwrap();
                assert!(!report.repaired);
                assert_eq!(s.capacity(), 9);
                assert_eq!(s.read_vector(8).unwrap(), &[8.0, 8.5]);
            }

            #[test]
            fn capacity_mismatch_is_repaired_by_growing() {
                let dir = TempDir::new();
                {
                    let mut s = create(dir.path(), 2, 2, 4).unwrap();
                    s.write_edges(0, &[1]).unwrap();
                    s.flush().unwrap();
                }
                // Simulate a crash after vectors.bin grew to 8 slots but before graph.bin did.
                OpenOptions::new().write(true).open(dir.path().join(VECTORS_FILE)).unwrap().set_len(8 * 8).unwrap();
                let (s, report) = open(dir.path(), 2, 2, 8).unwrap();
                assert!(report.repaired);
                assert_eq!(report.vectors_capacity, 8);
                assert_eq!(report.graph_capacity, 4);
                assert_eq!(s.capacity(), 8);
                assert_eq!(s.read_edges(0).unwrap(), vec![1]);
                for id in 4..8 {
                    assert!(s.read_edges(id).unwrap().is_empty());
                }
                assert_eq!(std::fs::metadata(dir.path().join(GRAPH_FILE)).unwrap().len(), 8 * 8);
            }

            #[test]
            fn round_trips_and_reuses_vector_buffer() {
                let dir = TempDir::new();
                {
                    let mut store = create(dir.path(), 3, 4, 5).unwrap();
                    store.write_vector(2, &[1.25, 2.5, 3.75]).unwrap();
                    store.write_edges(2, &[0, 4]).unwrap();
                    store.flush().unwrap();
                }
                let (store, report) = open(dir.path(), 3, 4, 5).unwrap();
                assert!(!report.repaired);
                assert_eq!(store.read_vector(2).unwrap(), vec![1.25, 2.5, 3.75]);
                assert_eq!(store.read_edges(2).unwrap(), vec![0, 4]);
                let mut buffer = vec![99.0; 16];
                store.read_vector_into(2, &mut buffer).unwrap();
                assert_eq!(buffer, vec![1.25, 2.5, 3.75]);
                assert!(store.read_edges(4).unwrap().is_empty());
            }

            #[test]
            fn resize_initializes_new_edges_and_reopens() {
                let dir = TempDir::new();
                let mut store = create(dir.path(), 2, 3, 2).unwrap();
                store.write_vector(1, &[8.0, 9.0]).unwrap();
                store.resize(6).unwrap();
                assert_eq!(store.capacity(), 6);
                assert!(store.read_edges(5).unwrap().is_empty());
                drop(store);
                let (store, report) = open(dir.path(), 2, 3, 6).unwrap();
                assert!(!report.repaired);
                assert_eq!(store.read_vector(1).unwrap(), vec![8.0, 9.0]);
            }

            #[test]
            fn batch_vector_and_edge_operations() {
                let dir = TempDir::new();
                let mut store = create(dir.path(), 2, 3, 20).unwrap();
                let vectors = (0..10u32).map(|id| (id, vec![id as f32, id as f32 + 0.5])).collect::<Vec<_>>();
                let writes = vectors.iter().map(|(id, v)| (*id, v.as_slice())).collect::<Vec<_>>();
                store.write_vectors_batch(&writes).unwrap();
                let edge_data = (0..10u32).map(|id| (id, vec![(id + 1) % 20, (id + 2) % 20])).collect::<Vec<_>>();
                let edge_writes = edge_data.iter().map(|(id, e)| (*id, e.as_slice())).collect::<Vec<_>>();
                store.write_edges_batch(&edge_writes).unwrap();
                let ids = (0..10u32).collect::<Vec<_>>();
                for (i, v) in store.read_vectors_batch(&ids).unwrap().iter().enumerate() {
                    assert_eq!(v, &vectors[i].1);
                }
                for (i, e) in store.read_edges_batch(&ids).unwrap().iter().enumerate() {
                    assert_eq!(e, &edge_data[i].1);
                }
            }

            #[test]
            fn batch_into_methods_reuse_output_allocations_and_replace_contents() {
                let dir = TempDir::new();
                let mut store = create(dir.path(), 2, 3, 5).unwrap();
                store.write_vector(1, &[4.0, 5.0]).unwrap();
                store.write_edges(1, &[2, 3]).unwrap();
                let ids = [1, 0];
                let mut vectors = vec![vec![99.0; 2], vec![88.0; 2]];
                store.read_vectors_batch_into(&ids, &mut vectors).unwrap();
                assert_eq!(vectors, vec![vec![4.0, 5.0], vec![0.0, 0.0]]);
                let mut edges = vec![vec![99, 98], vec![88]];
                store.read_edges_batch_into(&ids, &mut edges).unwrap();
                assert_eq!(edges, vec![vec![2, 3], vec![]]);
                assert!(matches!(store.read_vectors_batch_into(&ids, &mut vectors[..1]), Err(StorageError::InvalidArgument(_))));
            }

            #[test]
            fn batch_writes_validate_all_requests_before_writing() {
                let dir = TempDir::new();
                let mut store = create(dir.path(), 2, 2, 4).unwrap();
                let good = [1.0, 2.0];
                let bad = [3.0];
                let writes = [(0, good.as_slice()), (1, bad.as_slice())];
                assert!(matches!(store.write_vectors_batch(&writes), Err(StorageError::DimensionMismatch { .. })));
                assert_eq!(store.read_vector(0).unwrap(), vec![0.0, 0.0]);
                let duplicate = [(0, good.as_slice()), (0, good.as_slice())];
                assert!(matches!(store.write_vectors_batch(&duplicate), Err(StorageError::InvalidArgument(_))));
                let edges = [(0u32, [1u32].as_slice()), (1, [1u32].as_slice())];
                assert!(matches!(store.write_edges_batch(&edges), Err(StorageError::InvalidEdge { .. })));
                assert!(store.read_edges(0).unwrap().is_empty());
            }

            #[test]
            fn empty_batches_are_noops() {
                let dir = TempDir::new();
                let mut store = create(dir.path(), 2, 2, 4).unwrap();
                assert!(store.read_vectors_batch(&[]).unwrap().is_empty());
                assert!(store.read_edges_batch(&[]).unwrap().is_empty());
                store.write_vectors_batch(&[]).unwrap();
                store.write_edges_batch(&[]).unwrap();
            }

            /// The cache must not change the on-disk format.
            #[test]
            fn flushed_files_have_the_documented_layout() {
                let dir = TempDir::new();
                let (dim, r, cap) = (100usize, 7usize, 50u32); // 400-byte records straddle pages
                let mut s = create(dir.path(), dim, r, cap).unwrap();
                let mut expect_v = vec![0f32; dim * cap as usize];
                let mut expect_g = vec![EMPTY_EDGE; r * cap as usize];
                for id in (0..cap).step_by(3) {
                    let v: Vec<f32> = (0..dim).map(|i| id as f32 * 1000.0 + i as f32).collect();
                    s.write_vector(id, &v).unwrap();
                    expect_v[id as usize * dim..][..dim].copy_from_slice(&v);
                    let e: Vec<u32> = (1..=(id as usize % r)).map(|k| (id + k as u32) % cap).filter(|&t| t != id).collect();
                    s.write_edges(id, &e).unwrap();
                    let slot = &mut expect_g[id as usize * r..][..r];
                    slot.fill(EMPTY_EDGE);
                    slot[..e.len()].copy_from_slice(&e);
                }
                s.flush().unwrap();
                let raw_v = std::fs::read(dir.path().join(VECTORS_FILE)).unwrap();
                let raw_g = std::fs::read(dir.path().join(GRAPH_FILE)).unwrap();
                // The documented format is native-endian (README §13).
                let ne_f32: Vec<u8> = expect_v.iter().flat_map(|x| x.to_ne_bytes()).collect();
                let ne_u32: Vec<u8> = expect_g.iter().flat_map(|x| x.to_ne_bytes()).collect();
                assert!(raw_v == ne_f32, "vectors.bin differs from the documented layout");
                assert!(raw_g == ne_u32, "graph.bin differs from the documented layout");
            }

            #[test]
            fn randomized_operations_match_a_model() {
                for (seed, (dim, r, cap)) in [(3usize, 4usize, 8u32), (100, 7, 40), (1500, 33, 12)].into_iter().enumerate() {
                    model_check(seed as u64 + 1, dim, r, cap, 1_500, create, open);
                }
            }

            #[test]
            fn prefetched_pages_serve_reads_without_misses() {
                let dir = TempDir::new();
                let (dim, n) = (64usize, 200u32); // 16 vectors per 4 KiB page
                {
                    let mut s = create(dir.path(), dim, 8, n).unwrap();
                    for id in 0..n {
                        s.write_vector(id, &vec![id as f32; dim]).unwrap();
                        s.write_edges(id, &[(id + 1) % n]).unwrap();
                    }
                    s.flush().unwrap();
                }
                let (s, _) = open(dir.path(), dim, 8, n).unwrap();
                let ids: Vec<u32> = (0..n).rev().step_by(3).collect();
                s.prefetch_vectors(&ids).unwrap();
                s.prefetch_edges(&ids).unwrap();
                let after_prefetch = s.cache_stats();
                for &id in &ids {
                    assert_eq!(s.read_vector(id).unwrap()[0], id as f32);
                    assert_eq!(s.read_edges(id).unwrap(), vec![(id + 1) % n]);
                }
                let st = s.cache_stats();
                if st.capacity_pages >= 64 {
                    assert_eq!(st.misses, 0, "{st:?}");
                    assert_eq!(st.pages_read, after_prefetch.prefetched);
                    assert_eq!(st.prefetched, after_prefetch.prefetched);
                }
                assert!(s.prefetch_vectors(&[n]).is_err(), "out-of-range prefetch must be rejected");
            }

            /// Parallel builds write different nodes from different threads
            /// while others read. Records share pages, and a tiny cache forces
            /// constant eviction, so a read miss that reinstalled an old copy
            /// of a page would lose a write.
            #[test]
            fn concurrent_writers_and_readers_lose_no_updates() {
                let dir = TempDir::new();
                let (cap, writers, versions) = (2_000u32, 4u32, 40u32);
                let s = create(dir.path(), 4, 4, cap).unwrap();
                let edge = |id: u32, v: u32| vec![(id + 1 + v) % cap];
                let done = std::sync::atomic::AtomicBool::new(false);
                std::thread::scope(|scope| {
                    for t in 0..2u64 {
                        let (s, done) = (&s, &done);
                        scope.spawn(move || {
                            let mut rng = Rng::new(t + 7);
                            let mut buf = Vec::new();
                            while !done.load(Ordering::Relaxed) {
                                buf.clear();
                                s.read_edges_into(rng.below(cap as u64) as u32, &mut buf).unwrap();
                            }
                        });
                    }
                    let handles: Vec<_> = (0..writers)
                        .map(|w| {
                            let s = &s;
                            scope.spawn(move || {
                                for v in 0..versions {
                                    for id in (w..cap).step_by(writers as usize) {
                                        s.write_edges_shared(id, &edge(id, v)).unwrap();
                                    }
                                }
                            })
                        })
                        .collect();
                    for h in handles {
                        h.join().unwrap();
                    }
                    done.store(true, Ordering::Relaxed);
                });
                for id in 0..cap {
                    assert_eq!(s.read_edges(id).unwrap(), edge(id, versions - 1), "node {id} before reopen");
                }
                s.flush().unwrap();
                drop(s);
                let (s, _) = open(dir.path(), 4, 4, cap).unwrap();
                for id in 0..cap {
                    assert_eq!(s.read_edges(id).unwrap(), edge(id, versions - 1), "node {id} after reopen");
                }
            }

            #[test]
            fn concurrent_readers_see_consistent_records() {
                let dir = TempDir::new();
                let (dim, n) = (16usize, 3_000u32);
                let mut s = create(dir.path(), dim, 4, n).unwrap();
                for id in 0..n {
                    let v: Vec<f32> = (0..dim).map(|i| (id as usize * dim + i) as f32).collect();
                    s.write_vector(id, &v).unwrap();
                    s.write_edges(id, &[(id + 1) % n]).unwrap();
                }
                s.flush().unwrap();
                let s = std::sync::Arc::new(s);
                let handles: Vec<_> = (0..8u64)
                    .map(|t| {
                        let s = s.clone();
                        std::thread::spawn(move || {
                            let mut rng = Rng::new(t + 100);
                            let mut buf = Vec::new();
                            for _ in 0..4_000 {
                                let id = rng.below(n as u64) as u32;
                                s.read_vector_into(id, &mut buf).unwrap();
                                assert_eq!(buf[0], (id as usize * dim) as f32);
                                assert_eq!(buf[dim - 1], (id as usize * dim + dim - 1) as f32);
                                assert_eq!(s.read_edges(id).unwrap(), vec![(id + 1) % n]);
                            }
                        })
                    })
                    .collect();
                for h in handles {
                    h.join().unwrap();
                }
            }
        }
    };
}

/// Random writes, reads, flushes, resizes, batch reads and reopen (with and
/// without flush) checked against an in-memory model.
pub fn model_check<S, C, O>(seed: u64, dim: usize, r: usize, cap: u32, steps: usize, create: C, open: O)
where
    S: StoreOps,
    C: Fn(&Path, usize, usize, u32) -> Result<S, StorageError>,
    O: Fn(&Path, usize, usize, u32) -> Result<(S, storage::OpenReport), StorageError>,
{
    let dir = TempDir::new();
    let mut rng = Rng::new(seed);
    let mut cap = cap;
    let mut store = Some(create(dir.path(), dim, r, cap).unwrap());
    let mut vecs = vec![vec![0f32; dim]; cap as usize];
    let mut edges: Vec<Vec<u32>> = vec![Vec::new(); cap as usize];
    let check_all = |s: &S, vecs: &[Vec<f32>], edges: &[Vec<u32>]| {
        for id in 0..vecs.len() {
            assert_eq!(s.vector(id as u32), vecs[id], "vector {id} (seed {seed}, dim {dim})");
            assert_eq!(s.edges(id as u32), edges[id], "edges {id} (seed {seed}, dim {dim})");
        }
    };
    for _ in 0..steps {
        let s = store.as_mut().unwrap();
        let id = rng.below(cap as u64) as u32;
        match rng.below(100) {
            0..40 => {
                let v: Vec<f32> = (0..dim).map(|_| (rng.below(2_000) as f32) - 1_000.0).collect();
                s.put_vector(id, &v);
                vecs[id as usize] = v;
            }
            40..65 => {
                let want = rng.below(r as u64 + 1) as usize;
                let mut e = Vec::new();
                while e.len() < want.min(cap as usize - 1) {
                    let t = rng.below(cap as u64) as u32;
                    if t != id && !e.contains(&t) {
                        e.push(t);
                    }
                }
                s.put_edges(id, &e);
                edges[id as usize] = e;
            }
            65..85 => {
                assert_eq!(s.vector(id), vecs[id as usize]);
                assert_eq!(s.edges(id), edges[id as usize]);
            }
            85..89 => s.sync(),
            89..92 if cap < 200 => {
                let new_cap = cap + 1 + rng.below(cap as u64) as u32;
                s.grow(new_cap);
                vecs.resize(new_cap as usize, vec![0f32; dim]);
                edges.resize(new_cap as usize, Vec::new());
                cap = new_cap;
            }
            92..96 => {
                if rng.below(2) == 0 {
                    s.sync();
                }
                drop(store.take());
                let (reopened, report) = open(dir.path(), dim, r, cap).unwrap();
                assert!(!report.repaired);
                check_all(&reopened, &vecs, &edges);
                store = Some(reopened);
            }
            _ => {
                let ids: Vec<u32> = (0..1 + rng.below(6)).map(|_| rng.below(cap as u64) as u32).collect();
                let (vs, es) = s.batch(&ids);
                for (k, &i) in ids.iter().enumerate() {
                    assert_eq!(vs[k], vecs[i as usize]);
                    assert_eq!(es[k], edges[i as usize]);
                }
            }
        }
    }
    check_all(store.as_ref().unwrap(), &vecs, &edges);
}

/// Minimal adapter so `model_check` is generic over backends.
pub trait StoreOps {
    fn vector(&self, id: u32) -> Vec<f32>;
    fn edges(&self, id: u32) -> Vec<u32>;
    fn put_vector(&mut self, id: u32, v: &[f32]);
    fn put_edges(&mut self, id: u32, e: &[u32]);
    fn sync(&self);
    fn grow(&mut self, cap: u32);
    fn batch(&self, ids: &[u32]) -> (Vec<Vec<f32>>, Vec<Vec<u32>>);
}

impl<F: storage::block::BlockFile> StoreOps for storage::PagedStore<F> {
    fn vector(&self, id: u32) -> Vec<f32> { self.read_vector(id).unwrap() }
    fn edges(&self, id: u32) -> Vec<u32> { self.read_edges(id).unwrap() }
    fn put_vector(&mut self, id: u32, v: &[f32]) { self.write_vector(id, v).unwrap() }
    fn put_edges(&mut self, id: u32, e: &[u32]) { self.write_edges(id, e).unwrap() }
    fn sync(&self) { self.flush().unwrap() }
    fn grow(&mut self, cap: u32) { self.resize(cap).unwrap() }
    fn batch(&self, ids: &[u32]) -> (Vec<Vec<f32>>, Vec<Vec<u32>>) {
        (self.read_vectors_batch(ids).unwrap(), self.read_edges_batch(ids).unwrap())
    }
}

backend_suite!(buffered_default, storage::BufferedDiskStore, CacheConfig::default());
backend_suite!(buffered_tiny, storage::BufferedDiskStore, tiny_cache());
backend_suite!(buffered_small_pages, storage::BufferedDiskStore, CacheConfig::new(4 * 512, 512, 2).unwrap());

#[cfg(all(feature = "direct-io", target_os = "linux"))]
backend_suite!(direct_default, storage::DirectIoDiskStore, CacheConfig::default());
#[cfg(all(feature = "direct-io", target_os = "linux"))]
backend_suite!(direct_tiny, storage::DirectIoDiskStore, tiny_cache());

#[cfg(feature = "io-uring")]
backend_suite!(uring_default, storage::IoUringDiskStore, CacheConfig::default());
#[cfg(feature = "io-uring")]
backend_suite!(uring_tiny, storage::IoUringDiskStore, tiny_cache());

#[cfg(feature = "io-uring")]
mod uring_config {
    use super::*;
    use storage::{IoUringConfig, IoUringDiskStore};

    #[test]
    fn configurable_queue_depth_and_batch_size_work_independently() {
        let dir = TempDir::new();
        let config = IoUringConfig::new(4, 2).unwrap();
        let mut store = IoUringDiskStore::create_new_with_config(dir.path(), 2, 2, 12, config).unwrap();
        assert_eq!((store.queue_depth(), store.batch_size(), store.config()), (4, 2, config));
        let vectors = (0..10u32).map(|id| (id, [id as f32, id as f32 + 0.5])).collect::<Vec<_>>();
        let writes = vectors.iter().map(|(id, v)| (*id, v.as_slice())).collect::<Vec<_>>();
        store.write_vectors_batch(&writes).unwrap();
        store.flush().unwrap();
        drop(store);
        // A fresh store reads every page through the ring in batches.
        let (store, _) =
            IoUringDiskStore::open_with(dir.path(), 2, 2, 10, tiny_cache(), config).unwrap();
        let ids = (0..10u32).collect::<Vec<_>>();
        for (id, out) in ids.iter().zip(store.read_vectors_batch(&ids).unwrap()) {
            assert_eq!(out, vec![*id as f32, *id as f32 + 0.5]);
        }
        let reopened = IoUringDiskStore::open_existing_with_config(dir.path(), 2, 2, 10, config).unwrap().0;
        assert_eq!(reopened.config(), config);
    }

    #[test]
    fn batched_reads_span_many_pages_and_groups() {
        let dir = TempDir::new();
        let config = IoUringConfig::new(2, 5).unwrap();
        let (dim, n) = (1024usize, 40u32); // one 4 KiB page per vector
        {
            let mut store = IoUringDiskStore::create_with(dir.path(), dim, 2, n, CacheConfig::default(), config).unwrap();
            for id in 0..n {
                store.write_vector(id, &vec![id as f32; dim]).unwrap();
            }
            store.flush().unwrap();
        }
        let (store, _) = IoUringDiskStore::open_with(dir.path(), dim, 2, n, CacheConfig::default(), config).unwrap();
        let ids: Vec<u32> = (0..n).rev().collect();
        let out = store.read_vectors_batch(&ids).unwrap();
        for (id, v) in ids.iter().zip(out) {
            assert!(v.iter().all(|&x| x == *id as f32));
        }
        assert_eq!(store.cache_stats().pages_read, n as u64);
    }

    #[test]
    fn io_uring_config_rejects_zero_values() {
        assert!(IoUringConfig::new(0, 1).is_err());
        assert!(IoUringConfig::new(1, 0).is_err());
    }
}
