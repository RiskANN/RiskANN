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
| 5. Bench streams synthetic base vectors into the build | `fb98f22` | 300k × 128: peak RSS 760 → 445 MB; output byte-identical |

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

- `--cache-mb` smaller than the data reproduces the larger-than-RAM I/O pattern.
  The bench streams synthetic base vectors into the build (only queries stay
  in memory), so `peak_rss_kb` shows the engine's own memory.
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
- Only JSONL ingestion exists; as JSON text a 100M × 96 set is roughly 10×
  the binary size, and parsing it dominates. A binary reader is needed.
- **Each cached page costs two pages of RAM.** Every 4 KiB frame is its own
  `alloc_zeroed(4096, align 4096)`; glibc places such blocks 8 KiB apart
  (measured: 16 384 pages → 128 MiB RSS). Misses allocate and evictions
  free, so with 16 build threads and an 8 MiB cache linking also shows
  30–50 MB of transient heap (released after the build). Once the data
  exceeds the cache, a 256 MiB budget therefore costs ~512 MiB.
- **Id maps: 124 B per vector** (`external_ids: Vec<String>` + `id_map:
  HashMap<String, u32>`, ids `v0…`, measured alone at 100k and 300k), i.e.
  ~12.4 GB at 100M vectors, plus a transient while the HashMap resizes (old
  and new tables at once; not measured).

**Memory accounting** (peak RSS of `riskann-bench`, n=300k, dim 128,
256 MiB cache, 16 threads, io-uring + direct-io, 2026-12-09). `peak_rss_kb`
is in KiB (the kernel's "kB"):

| Part | How measured | RSS |
|---|---|---|
| Cached pages | 46 875 resident pages (bench cache stats) × 4 KiB | 183 MiB |
| Allocator waste on them | pages placed 8 KiB apart | +183 MiB |
| Id maps | same structures built alone for 300k ids | 36 MiB |
| Baseline + build buffers | remainder (24 MiB already at t = 0.1 s) | ~31 MiB |
| Total | measured peak | 432 MiB |

The data (300k × 640 B = 183 MiB of pages) fitted in the cache, so the
cache never reached its budget. Budget for a run as roughly
`2 × cache + 124 B × n + ~30 MiB` until the slab fix lands, then
`cache + 124 B × n + ~30 MiB`.
- `select_entry_points` makes one full scan per entry point (64 by default):
  at 38 GB of vectors and a cache smaller than the data, ~2.4 TB of reads.
- Build with an undersized cache: 300k × 128 with a 32 MiB cache at 16
  threads (io-uring + direct-io, btrfs) had not finished after 10 min at
  ~1.8 cores busy (observed 2026-12-09, run stopped). A build at 50–100M with
  the cache a fraction of the data needs the partitioned build.

## Open items (not started, in suggested order)

1. **Cache frames from a slab**: allocate each shard's frames as one
   page-aligned block and reuse a victim's buffer for the page replacing it
   (pool the buffers of unlocked loads too). Expected: cache RSS ≈ pages
   held instead of 2×. Touches `cache.rs`: run the mutation tests. Verify
   with the accounting above: same run, cache share should drop from
   366 MiB to ~183 MiB.
1b. **Memory breakdown in `riskann-bench`**: report cache bytes held
   (resident pages × page size), the heap the cache actually uses, an
   id-map estimate, and peak RSS in MiB, so the table above comes from
   every run instead of a manual decomposition.
2. **Binary dataset reader**: stream `.fbin` / `.u8bin` / `.i8bin` (header
   `u32 n, u32 dim`, then row-major data) and `.fvecs` / `.bvecs` into
   ingestion as `SourceItem`s, converting to f32, with a first-N limit; and
   `riskann-bench run --base FILE --queries FILE [--gt FILE]` using the
   published ground truth (big-ann format: `u32 n, u32 k`, n×k `u32` ids,
   then n×k `f32` distances). Verify the formats on a real file first.
3. **Bounded per-vector engine memory** (124 B per vector, see above):
   e.g. implicit dense ids (external id = index) for numeric
   datasets, or an on-disk id map.
4. **Parallelise entry-point selection** (`select_entry_points` scans all
   vectors once per entry point, single-threaded); now the largest serial part
   of a bulk build, and a blocker at 100M (see above). Consider sampling.
5. **Partitioned build** (build memory-sized partitions and merge) for data far
   larger than the cache, where random page reads dominate even in parallel.
6. **Beam width W > 1** (expand several frontier nodes per step, as in
   DiskANN) to enlarge I/O batches within one search. Changes results; needs
   the recall check above.

## Working conventions

- Commit each step separately with measured before/after numbers in the
  message; do not push or open pull requests unless asked.
- **Update this file before every commit, in the same commit**: the status
  table (step, commit, result; amend the hash in a follow-up only if it
  cannot be known), new measurements and findings, the blockers, and the
  open items (mark done, reorder, add what was found). A commit must never
  leave AGENTS.md describing an older state of the branch.
- Report results with their conditions (backend, filesystem, cache size, n,
  dim, threads) and say when a number is an estimate.
- Keep `README.md` in step with behaviour (environment variables, bench
  options and outputs, §5.3, §22.1).
