# AGENTS.md

Guidance for AI agents and contributors working on RiskANN's storage layer and
graph build. User-facing documentation is in `README.md` (§5.3 build, §11.1
environment variables, §22 storage format and backends, §25 benchmarks).

## Goal

Run RiskANN on datasets **larger than RAM**. That requires a `direct-io`
storage backend, so that memory use is bounded by RiskANN's own page cache
(`RISKANN_CACHE_MB`) instead of the kernel page cache, and a graph build that
is not limited by one thread waiting on one disk read at a time.

## Status of the plan

All work is on branch `storage_update`, one commit per step so each can be
reverted on its own.

| Step | Commit | Result |
|---|---|---|
| 0. Read each vector once per insertion (`VectorScratch`) | `eea2fc5` | Build reads per insert 23 058 → 386 (n=5000); output bit-identical |
| 1. One record layer + write-back page cache for all file backends | `0814741` | Data in cache: direct-io build ~100 s → 4.8 s (n=5000) |
| 1b. Cache shard count scales with capacity | `07e90dc` | 1 MiB cache: hit 85.2 % → 87.7 % |
| 2. Batched vector prefetch in beam search | `cb39ca2` | Undersized cache: search 1.65× faster, build −22 % |
| 3. Per-phase I/O section in `riskann-bench` | `4741d06` | Device bytes, cache hit ratio, CPU use, I/O wait per phase |
| 4a. Concurrent adjacency writes in storage | `321b404` | Prerequisite for 4c |
| 4b. No I/O under cache locks; per-page stale check; io_uring ring pool | `b4d4056` | 16-thread direct-io build 65.5 s → 12.9 s |
| 4c. Batch-parallel bulk build | `94f06e7` | 50k × 128: 100 s → 5.3 s at equal recall |

The original problem and its measurement: with `O_DIRECT`, every 128–256 byte
record access was a 4 KiB transfer, every write a 4 KiB read-modify-write, and
95 % of build reads came from `robust_prune` re-reading both vectors of every
pair it compared.

## Architecture (where things live)

| Concern | File |
|---|---|
| Backend selection (cargo features) | `crates/engine/src/collection.rs` (`EngineStore`, `STORAGE_BACKEND`) |
| Engine-facing storage trait | `crates/storage/src/backend.rs` (`StorageBackend`) |
| mmap backend | `crates/storage/src/memory.rs` (`DiskStore`) |
| Record layer shared by file backends | `crates/storage/src/paged.rs` (`PagedStore<F>`) |
| Page cache | `crates/storage/src/cache.rs` (`CachedFiles`, `CacheConfig`) |
| Page I/O | `crates/storage/src/block.rs` (`BlockFile`, `PosixFile`), `uring.rs` (`UringFile`) |
| Backend aliases | `buffered.rs`, `buffered_direct.rs`, `uring.rs` |
| Beam search with prefetch hook | `crates/core/src/vamana.rs` (`beam_search_with_prefetch`) |
| Insertion and bulk build | `crates/engine/src/collection.rs` (`link_node`, `forward_edges`, `merge_reverse`, `link_all`, `link_batched`, `parallel_map`) |
| Benchmark and I/O accounting | `crates/engine/src/bin/riskann_bench.rs`, `riskann_bench/iostat.rs` |

The on-disk format (`vectors.bin`, `graph.bin`, native-endian) must not change
without a format-version bump; `crates/storage/tests/backends.rs` checks the
raw bytes.

## Invariants you must keep

**Storage concurrency.**
- `StorageBackend::write_edges_shared` is `unsafe`: while it runs, no other
  thread may read or write that node's adjacency list, and nobody may resize.
  Other lists and all vectors may be accessed. The mmap backend relies on this
  (raw copies into an `MmapRaw`; never create a reference into `graph.bin`'s
  mapping).
- The page cache does **no disk I/O while holding a shard lock**, except in
  `write_back` (flush) and `invalidate_from` (resize, `&mut self`).
- A page loaded without the lock is installed only if
  `Shard::written_since(key, seen)` is false. Pages being written back after
  eviction are *in transit*; a miss on one must wait, never read the file.
  Removing either check reintroduces a lost-write race (see verification).
- `flush` waits for in-transit write-backs before syncing; dirty pages are
  written on flush, eviction and drop. The engine flushes before writing
  `metadata.json`; that ordering is the durability guarantee.

**Graph build.**
- `build_threads = 1` is the original sequential build and must stay
  **bit-identical** to earlier builds of the same input.
- The batch-parallel build must produce the **same graph for every thread
  count > 1** and every backend. Keep its phases separated: search reads only;
  forward writes touch only the batch's own nodes; reverse merges touch only
  their own target. Do not add work whose result depends on scheduling.
- Prefetch is a hint: it must never change what a read returns.

## How to verify changes

Run these before every commit that touches storage or the build:

```bash
for f in disk direct-io io-uring "io-uring,direct-io"; do
  cargo test -q -p storage --no-default-features --features "$f"; done
for f in mmap buffered direct-io io-uring "io-uring,direct-io"; do
  cargo test -q -p engine --no-default-features --features "$f"; done
cargo test -q --workspace
```

- **Run direct-io tests on the real filesystem**: set `TMPDIR` to a directory
  on it (tmpfs and btrfs behave differently under `O_DIRECT`).
- **Output identity.** For refactors that should not change results, build the
  same seeded dataset on the old commit (`git worktree add --detach … <commit>`)
  and the new one, and compare `graph.bin`, `vectors.bin` and the search
  results byte for byte. Both `build_threads = 1` and a parallel count.
- **Recall.** When the build algorithm changes, compare Recall@10 against the
  sequential build with `riskann-bench --build-threads 1` vs `--build-threads N`
  on clustered *and* uniform data; differences should be within sampling noise
  (about ±0.01 with 200 queries).
- **Prove that concurrency tests can fail.** The race tests passed on the first
  try, so they were mutation-tested: disable the check (for example make
  `written_since` return `false`, or treat in-transit pages as misses) and run
  `cargo test -p storage --features disk --test backends lose_no_updates`
  five times; it must fail every time. Repeat this when changing `cache.rs`.
- **Timing.** Single runs vary by about ±15 % on the development machine (btrfs
  on NVMe). Compare old and new builds back to back, at least twice, before
  claiming a speed-up or a regression.

## Benchmarking

```bash
# Backend is chosen at compile time; put --work-dir on the disk under test.
cargo run --release -p engine --bin riskann-bench --no-default-features \
  --features io-uring,direct-io -- run --n 50000 --dim 128 \
  --cache-mb 8 --build-threads 0 --work-dir /path/on/disk
```

- `--cache-mb` smaller than the data reproduces the larger-than-RAM I/O pattern
  (the bench itself holds the dataset in memory).
- Read `build_cpu_util`, `build_io_wait_frac`, `*_page_reads_per_*` and the
  cache hit ratio together; a hit ratio alone hides prefetched reads.
- `bench_results/summary.csv` from before `4741d06` has an older column layout;
  the bench refuses to append to it. Move it or use another `--out`.
- The intended next measurement is the `standard` suite profile.

## Known trade-offs

- With a cache much smaller than the data, concurrent build searches widen the
  working set (n=6000, 1 MiB cache: 54 → 136 page reads per insert at 16
  threads). Fewer build threads can then be faster.
- Prefetch batches in a single search average ~3.6 pages: most neighbours of an
  expanded node are already visited and expansions are sequential, so one
  search cannot keep many reads in flight. Parallelism across searches can.
- io_uring keeps one ring per core per file (at most 64); queue depth defaults
  to 8 (`RISKANN_URING_QUEUE_DEPTH`). Depth 1 → 8 helped ~15 %; more did not.

## Open items (not started, in suggested order)

1. **Stream data into the build** so `riskann-bench` (and ingestion of large
   files) need not hold the whole dataset in memory; required for a real
   larger-than-RAM run.
2. **Parallelise entry-point selection** (`select_entry_points` scans all
   vectors once per entry point, single-threaded); now the largest serial part
   of a bulk build.
3. **Beam width W > 1** (expand several frontier nodes per step, as in
   DiskANN) to enlarge I/O batches within one search. Changes results; needs
   the recall check above.
4. **Partitioned build** (build memory-sized partitions and merge) for data far
   larger than the cache, where random page reads dominate even in parallel.

## Working conventions

- Commit each step separately with measured before/after numbers in the
  message; do not push or open pull requests unless asked.
- Report results with their conditions (backend, filesystem, cache size, n,
  dim, threads) and say when a number is an estimate.
- Keep `README.md` in step with behaviour (environment variables, bench
  options and outputs, §5.3, §22.1).
