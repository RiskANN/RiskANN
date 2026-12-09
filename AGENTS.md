# AGENTS.md

Guidance for AI agents and contributors working on RiskANN's storage layer and
graph build. User-facing documentation is in `README.md` (§5.3 build, §10.1
environment variables, §13 storage format and backends, §16 benchmarks).

## Goal

RiskANN exists to **benchmark storage backends** for a Vamana-style index;
the HTTP server and web console were removed (step 8). The target is running
it on datasets **larger than RAM**. That requires a `direct-io`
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
| 5. Bench streams synthetic base vectors into the build | `fb98f22` | 300k × 128: peak RSS 743 → 436 MiB; output byte-identical |
| 6. Cache page buffers from a recycling slab pool | `42f031f` | 300k × 128, 256 MiB cache: peak RSS 435 → 263 MiB; 50k, 8 MiB cache: 97 → 39 MiB; output byte-identical |
| 7. Baseline: `standard` suite on all five backends, 256 MiB cache | `fc5c51d` | See "Baseline" below; results in `bench_results/baseline-256mib/` |
| 8. Remove the server, web console and server-only engine code | (this commit) | Benchmark only; seeded runs give identical recall, visit and distance counts, out-degree and disk size (`--build-threads` 1 and 8) |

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
| Page buffers | `crates/storage/src/aligned.rs` (`AlignedBuffer`, `PagePool`) |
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
- Cache page buffers come from the cache's `PagePool`, never one
  `AlignedBuffer::new` per page: glibc places page-aligned pages 8 KiB
  apart, doubling the cache's memory (measured).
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

- `--cache-mb` smaller than the data reproduces the larger-than-RAM I/O pattern.
  The bench streams synthetic base vectors into the build (only queries stay
  in memory), so `peak_rss_kb` shows the engine's own memory.
- Read `build_cpu_util`, `build_io_wait_frac`, `*_page_reads_per_*` and the
  cache hit ratio together; a hit ratio alone hides prefetched reads.
- `bench_results/summary.csv` from before `4741d06` has an older column layout;
  the bench refuses to append to it. Move it or use another `--out`.

### Baseline (in-memory, all backends)

`standard` suite, `--cache-mb 256 --build-threads 0`, at `42f031f`, release,
btrfs on NVMe, 16 cores, 2026-12-09; **one run per backend** (±15 % noise).
Every dataset fits in the cache, so this measures per-access overhead, not
disk behaviour. Full tables: `bench_results/baseline-256mib/` (per-backend
`summary.csv` and JSON); `python3 bench_results/baseline-256mib/summarize.py
bench_results/baseline-256mib [ef]` prints them.

50k × 128 L2, `ef_search` 64:

| backend | build s | Recall@10 | p50 µs | p99 µs | QPS (1 thread) | cold p50 µs | exact QPS | peak RSS MiB |
|---|---|---|---|---|---|---|---|---|
| mmap | 5.46 | 0.964 | 207 | 290 | 4742 | 206 | 210 | 51 |
| buffered | 6.87 | 0.964 | 304 | 382 | 3303 | 307 | 93 | 53 |
| direct-io | 6.49 | 0.964 | 301 | 444 | 3237 | 308 | 105 | 53 |
| io-uring | 6.58 | 0.964 | 306 | 381 | 3228 | 314 | 93 | 52 |
| io-uring + direct-io | 6.69 | 0.964 | 289 | 383 | 3447 | 326 | 99 | 56 |

- Recall is identical on every backend in every configuration (same graph).
- The four cached backends are equal within noise when the data is cached.
- mmap is faster in memory: search ~1.45× at 50k L2 (~1.1× cosine, 1.15–1.4×
  at 10k), exact scans ~2×, builds ~20 %. The cached path pays a shard lock
  and a copy per record read. Whether this matters beyond RAM is what the
  public-dataset runs must show; reducing it (e.g. reading a vector without
  copying while the shard lock is held) is a possible later item.
- Compare a change against this baseline with the same command and two runs
  back to back before claiming a difference.

## Known trade-offs

- With a cache much smaller than the data, concurrent build searches widen the
  working set (n=6000, 1 MiB cache: 54 → 136 page reads per insert at 16
  threads). Fewer build threads can then be faster.
- Prefetch batches in a single search average ~3.6 pages: most neighbours of an
  expanded node are already visited and expansions are sequential, so one
  search cannot keep many reads in flight. Parallelism across searches can.
- io_uring keeps one ring per core per file (at most 64); queue depth defaults
  to 8 (`RISKANN_URING_QUEUE_DEPTH`). Depth 1 → 8 helped ~15 %; more did not.

## Target test: public datasets larger than RAM

The user will test with public ANN datasets larger than the development
machine's 24 GiB of RAM (106 GB free on the NVMe as of 2026-12-09). Synthetic
data from `riskann-bench` stays the tool for regression checks; the public
sets are the real test.

**Candidates** (big-ann-benchmarks / TEXMEX family; check sizes, formats and
licences against each dataset's own page before relying on them):

| Dataset | Type, dim | Metric | Bytes per vector in RiskANN (f32) |
|---|---|---|---|
| Deep1B (Yandex) | f32, 96 | L2 | 384 |
| BIGANN / SIFT1B | u8, 128 | L2 | 512 (4× the file: stored as f32) |
| MS Turing-ANNS | f32, 100 | L2 | 400 |
| MS SPACEV | i8, 100 | L2 | 400 (4× the file) |

Inner-product sets (e.g. Yandex Text-to-Image) need a metric RiskANN does not
have (L2 and cosine only). All of these come as 1B vectors; tests use a prefix
of the file (first N vectors).

**Sizing** (calculated, R = 32, graph record = R × 4 B = 128 B):
to exceed 24 GiB, `vectors.bin` needs about 67M Deep vectors or 50M SIFT
vectors. Deep 100M: 38.4 GB vectors + 12.8 GB graph + 38.4 GB source file =
~90 GB of disk, too close to the free space; Deep 80M (~72 GB) or SIFT 100M
(51.2 + 12.8 + 12.8 GB source = ~77 GB) fit. A smaller download favours SIFT.

**Ladder:** 1M (fits RAM: validates the reader and recall against the
published ground truth, all backends) → 10M with `--cache-mb` well below the
data (undersized-cache behaviour at scale) → 50–100M, larger than RAM.

**Ground truth.** `exact_search` scans all of `vectors.bin` per query: at
~3 GB/s, about 13 s per query for 38 GB (estimate), so 200 queries ≈ 45 min
and the 10k-query sets are out of reach. Use the dataset's ground truth
where it exists for the chosen prefix (big-ann-benchmarks publishes it for
some subset sizes: verify which), otherwise compute it once with a blocked
scan (all queries per pass over the base) and store it.

**Blockers found so far** (they set the order of the open items below):
- The bench only generates synthetic data: there is no dataset-file reader
  (the JSONL reader went with the server in step 8; as text, a 100M × 96 set
  would be ~10× the binary size and parsing would dominate). A binary
  reader is needed.
- **Id maps: 124 B per vector** (`external_ids: Vec<String>` + `id_map:
  HashMap<String, u32>`, ids `v0…`, measured alone at 100k and 300k), i.e.
  ~12.4 GB at 100M vectors, plus a transient while the HashMap resizes (old
  and new tables at once; not measured).
- `select_entry_points` makes one full scan per entry point (64 by default):
  at 38 GB of vectors and a cache smaller than the data, ~2.4 TB of reads.
- Build with an undersized cache: 300k × 128 with a 32 MiB cache at 16
  threads (io-uring + direct-io, btrfs) had not finished after 10 min at
  ~1.8 cores busy (observed 2026-12-09, run stopped); 50k with an 8 MiB
  cache takes ~200 s and reads ~406 pages per insert. A build at 50–100M
  with the cache a fraction of the data needs the partitioned build.
- Fixed in step 6: each cached page cost two pages of RAM (one
  `alloc_zeroed(4096, align 4096)` per page, placed 8 KiB apart by glibc;
  16 384 pages → 128 MiB RSS), and misses/evictions churned the heap.

**Memory accounting** (peak RSS of `riskann-bench`, n=300k, dim 128,
256 MiB cache, 16 threads, io-uring + direct-io, btrfs, 2026-12-09).
`peak_rss_kb` is in KiB (the kernel's "kB"):

| Part | How measured | Before step 6 | After |
|---|---|---|---|
| Cache page buffers | resident pages × 4 KiB (bench); after: `buffer_bytes_at_end` | 183 MiB + ~183 MiB gaps | 184 MiB |
| Id maps | same structures built alone for 300k ids | 36 MiB | 36 MiB |
| Baseline + build buffers | remainder | ~30 MiB | ~44 MiB |
| Total | measured peak (two runs) | 435 / 430 MiB | 263 / 264 MiB |

The data (300k × 640 B = 183 MiB of pages) fitted in the cache, so the
cache never reached its budget. Only the totals are exact: before step 6
small allocations evidently reused some of the gaps between pages, so the
old split overstates the waste and understates the remainder. Budget a run
as roughly `cache + 124 B × n + ~50 MiB`, plus a few MiB of pages in
flight (50k, 8 MiB cache, 16 threads: pool peak 14–15 MiB).

## Open items (not started, in suggested order)

1. **Binary dataset reader**: stream `.fbin` / `.u8bin` / `.i8bin` (header
   `u32 n, u32 dim`, then row-major data) and `.fvecs` / `.bvecs` into
   ingestion as `SourceItem`s, converting to f32, with a first-N limit; and
   `riskann-bench run --base FILE --queries FILE [--gt FILE]` using the
   published ground truth (big-ann format: `u32 n, u32 k`, n×k `u32` ids,
   then n×k `f32` distances). Verify the formats on a real file first.
2. **Bounded per-vector engine memory** (124 B per vector, see above):
   e.g. implicit dense ids (external id = index) for numeric
   datasets, or an on-disk id map.
3. **Parallelise entry-point selection** (`select_entry_points` scans all
   vectors once per entry point, single-threaded); now the largest serial part
   of a bulk build, and a blocker at 100M (see above). Consider sampling.
4. **Partitioned build** (build memory-sized partitions and merge) for data far
   larger than the cache, where random page reads dominate even in parallel.
5. **Beam width W > 1** (expand several frontier nodes per step, as in
   DiskANN) to enlarge I/O batches within one search. Changes results; needs
   the recall check above.
6. **Rest of the memory breakdown in `riskann-bench`**: the bench now writes
   `resident_bytes_at_end` and `buffer_bytes_at_end` per phase; still
   missing are an id-map estimate and a console line with peak RSS in MiB,
   so the accounting table above comes from every run.

## Working conventions

- Commit each step separately with measured before/after numbers in the
  message; do not push or open pull requests unless asked.
- **Update this file before every commit, in the same commit**: the status
  table (step, commit, result), new measurements and findings, the blockers,
  and the open items (mark done, reorder, add what was found). A commit
  cannot contain its own hash: its row says `(this commit)`, and the next
  commit replaces that with the hash. A commit must never leave AGENTS.md
  describing an older state of the branch.
- Report results with their conditions (backend, filesystem, cache size, n,
  dim, threads) and say when a number is an estimate.
- Keep `README.md` in step with behaviour (environment variables, bench
  options and outputs, §5.3, §13.1).
