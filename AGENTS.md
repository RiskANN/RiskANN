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
| 8. Remove the server, web console and server-only engine code | `096a2dd` | Benchmark only; seeded runs give identical recall, visit and distance counts, out-degree and disk size (`--build-threads` 1 and 8) |
| 9. Bench environment script for the maintainer's machine | `dfd264c` | cgroup memory limit, device-wide vs own I/O, cgroup peak memory; found btrfs compression skewing backends (see "Bench environment") |
| 10. Dataset files, published ground truth, kept and reused indexes | `b941858` | BIGANN first 1M (u8, 128-d): built with io-uring + direct-io, searched again with mmap from the kept index: identical recall and visit counts, nothing written; synthetic results unchanged |
| 11. Unattended BIGANN suite: `make`, reports, variation | `c7dbe81` | `make smoke` (1M, 5 backends, 16G and 1G): exact search = TEXMEX ground truth (1.0000), recall identical on all backends; found and fixed an unfair cache size for direct-io under small budgets |
| 12. Suite hardening for unattended runs | `f520dfe` | Opening an index measured at 208 B/vector (10M) → cache formula and a memory pre-flight; scripts run from snapshots; big-ann 10M ground truth = exact search (1.0000); default `SIZES=50M` |
| 13. Published-run settings and standard metrics | (this commit) | `make final`: 20M and 50M × 16G and 8G (50M at 8G skipped: ids), 2000 queries, `ef_search` to 256, 3 runs; batch QPS as big-ann measures it, p99.9, QPS/latency at Recall@10 0.90 / 0.95 in the report |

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

### Bench environment (maintainer's machine)

`scripts/hw-ryzen7435hs-micron512/bench-env.sh` is the measurement setup for
**one machine**: Ryzen 7 7435HS (8 cores / 16 threads), 24 GiB RAM with zram
swap, Micron 512 GB NVMe (`nvme0n1`, btrfs `/`, `compress=zstd:4`), Gentoo
with OpenRC and cgroup v2 (the user is in group `cgroup`, so no root is
needed). On another machine, copy the directory and change its settings
block. **Run it before every benchmark on that machine:**

```bash
S=scripts/hw-ryzen7435hs-micron512/bench-env.sh
$S setup      # cgroup /sys/fs/cgroup/riskann: memory.max 16G, swap off;
              # work dir ~/.work/riskann-work with btrfs compression off; then check
$S check      # CPU policy, power, and other programs' disk traffic over 5 s
$S run --out bench_results/x --label name -- \
   target/release/riskann-bench run ... --work-dir ~/.work/riskann-work --out bench_results/x
$S status
$S teardown   # close it: removes the cgroup and /dev/shm scratch; keeps the work dir
```

- `run` executes the command in a fresh child cgroup and writes
  `env-<label>-<time>.json` next to the results: cgroup `memory.peak` (RSS
  **plus** page cache, the real footprint under the limit), memory events
  (`max` = times the limit forced reclaim, `oom_kill`), the cgroup's own disk
  I/O (`io.stat`), the whole device's I/O (`/sys/block/nvme0n1/stat`), their
  difference as **foreign** I/O from other programs, CPU time, and the CPU
  policy. A 1 s CSV time series is kept in `/dev/shm` during the run (so
  recording does not use the disk under test) and copied out at the end.
  It warns when foreign traffic exceeds 1 MiB/s.
- `memory.swap.max = 0` is essential here: with zram, memory over the limit
  would otherwise be swapped to RAM instead of being re-read from disk.
- Verified 2026-12-09: `io.stat` counts both `O_DIRECT` and writeback
  writes (200 MiB written each way: cgroup 200.0 / 200.3 MiB, device 200 /
  201 MiB); a 20k × 64 bench run showed 10.2 MiB own writes, 0.5 MiB foreign.
- **btrfs compression skews backend comparisons.** With `compress=zstd:4`,
  buffered and mmap writes are compressed but `O_DIRECT` writes are not
  (200 MiB of zeros written buffered reached the device as ~6 MiB). `setup`
  sets `chattr +m` on the work dir (no root needed; new files inherit it).
  Collections must be created **inside** that directory.
- Normal desktop use wrote ~5 MiB/s to the device (10 s sample, 1.2 % busy:
  syncthing, browsers). Final runs: close programs, run from a TTY, check
  that `check` shows near-zero traffic, and set the CPU policy as root:
  `echo performance | tee /sys/devices/system/cpu/cpu*/cpufreq/energy_performance_preference`
  (default here is governor `powersave` with EPP `power`, which lowers clock
  speed under light load). Record what you used; the script stores it.
- CPU pinning: `RISKANN_BENCH_CPUS=2-15 $S run ...` sets the child
  cgroup's `cpuset.cpus`. Default off; see the open item on pinning.

### Benchmark suite (`make`)

The root `Makefile` drives `scripts/bench-suite.sh` (generic) with the paths
in `scripts/hw-ryzen7435hs-micron512/bench.mk` (this machine). Data in
`~/.work/riskann-data/bigann/`: the first 100M BIGANN vectors
(`base.1B.u8bin.first100M`, range download), `query.public.10K.u8bin`,
big-ann ground truth `bigann-10M`, `bigann-100M`, and the TEXMEX tarball
`bigann_gnd.tar.gz` (ground truth for 1M, 2M, 5M, 10M, 20M, 50M, 100M,
200M, 500M, 1B; k = 1000; `make data` extracts the sizes in `SIZES`).

| Target | What it does |
|---|---|
| `make` | For each size in `SIZES` (default `50M`; 100M cannot run under 16 GiB until open item 4): build the index once with `BUILD_BACKEND` under `BUILD_MEM` (22G) unless kept, check exact search against the ground truth (`EXACT_QUERIES`), then search it with every backend in `BACKENDS` under every budget in `BUDGETS` (default `16G`), `RUNS` times; report |
| `make search` | Search runs only on kept indexes (repeat for variation) |
| `make indexes` | Builds only |
| `make builds` | Every backend builds its own index under the first budget (build comparison) |
| `make report`, `make variation` | `results/latest/report.md`; mean and spread across all `results/*` |
| `make final` | The published run: `SIZES="20M 50M"`, `BUDGETS="16G 8G"`, 2000 queries, `EF=16,32,64,128,256`, `RUNS=3`. 20M at 16G is the in-memory reference (cache ≈ index), 20M at 8G and 50M at 16G are disk-bound (cache 32 % and 20 % of the index), 50M at 8G is skipped (ids need ~10 GiB) |
| `make smoke` | The whole pipeline on 1M vectors, budgets 16G and 1G (minutes) |
| `make status`, `make clean-indexes`, `make env-check` | Kept indexes and disk, cgroup; delete kept indexes; machine check |

- Every run goes through `bench-env.sh run` with `RISKANN_BENCH_RUN_MEM`
  = the budget (per-run child cgroup, swap off), after `bench-env.sh
  drop-cache` evicts the index files from the page cache, so every run
  starts cold and no run inherits another's cache.
- File backends get `--cache-mb` = budget − 210 B × n (id maps plus the
  transient of reading `metadata.json` on open; **measured peak 208 B per
  vector** opening the 10M index with a 64 MiB cache) − ground-truth file
  size − queries − 256 MiB, capped at 1.1 × the index, at least 64 MiB, so the direct-io backends
  can use the same memory mmap gets for pages. mmap is bounded by the
  cgroup limit alone; the buffered backends keep their cache **and** kernel
  page cache within the same limit (double caching is part of what they
  are). At 16G: 50M → 9.2 GiB cache, 100M → 2.7 GiB (id maps take 11.5 GiB).
- Pre-flight: a size and budget whose fixed memory leaves less than
  256 MiB of cache is skipped at once (`skipped.txt`, report), instead of
  being OOM-killed hours into a run. 100M needs ~20 GiB to open, so it is
  skipped under 16G and would build with only ~1.8 GiB of cache under 22G.
- The suite runs `bench-env.sh` and the report from copies in
  `results/<run>/scripts/`, and its own top level is parsed before it
  runs: editing a script during a run once broke the end of a 74-min run
  (bash reads scripts lazily; the outputs were already written).
- Smoke test (1M, 2026-12-09, desktop running, 10M build in parallel):
  a fixed 1 GiB headroom left direct-io a 256 MiB cache under a 1G budget
  while mmap used ~780 MiB for pages (p50 at `ef` 32: 27 ms; with the
  formula above, 557 MiB cache, 3.1 ms, cgroup peak 812 MiB). A budget
  larger than the index measures in-memory behaviour for mmap and the
  buffered backends; the report says so per budget.
- Results: `results/<date-time>-<target>/` with `report.md`, `meta.txt`
  (commit, settings), `env-check.txt`, `bench/` (JSON + `summary.csv`),
  `env/` (cgroup peak, own and foreign I/O, 1 s samples), `logs/`,
  `failures.txt`. `results/` is not in git.
- Disk: the 50M (32 GB) and 100M (64 GB) indexes and the 12.8 GB source
  do not fit together on the 105 GB free; with `KEEP_INDEXES=fit` a build
  deletes other kept suite indexes (largest first, logged). A full `make`
  over both sizes therefore rebuilds one of them every time; repeat runs
  for variation should use `make search SIZES=...` on the kept one.
- Build times at 50M/100M are unknown (open items 5 and 6 are not done);
  the bench prints progress with an ETA every `PROGRESS_SECS`.

**Final runs:** reboot, log in on a TTY without starting the desktop,
optionally `echo performance | tee
/sys/devices/system/cpu/cpu*/cpufreq/energy_performance_preference` as root,
then `make` (and `btop` on another TTY). Afterwards `make report`; repeat
`make search` (after a reboot for independent runs) and `make variation`.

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
- Caveat found later (step 9): the baseline ran on btrfs with
  `compress=zstd:4` and no `chattr +m`, outside the cgroup, with EPP
  `power`. The data fitted in memory, so search numbers are unlikely to be
  affected much, but the build write volumes of mmap/buffered/io-uring were
  compressed and direct-io's were not. Re-run it with `bench-env.sh` before
  comparing disk-bound results against it.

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

The user will test with public ANN datasets larger than a **16 GiB RAM
budget**, enforced with the cgroup of `bench-env.sh` on the 24 GiB machine
(105 GB free on the NVMe as of 2026-12-09). This matches the NeurIPS'23
big-ann machine (8 vCPU, 16 GiB). Synthetic data from `riskann-bench` stays
the tool for regression checks; the public sets are the real test.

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

**Verified facts** (research 2026-12-09 from the big-ann-benchmarks repo,
HEAD requests and range reads of the files; URLs, sizes and sources in
`docs/BENCHMARK_STANDARDS.md`):
- `.u8bin/.i8bin/.fbin`: `u32 n, u32 d`, then row-major data; the header of
  a 1B file says 1B, so the reader must take N. Ground truth: `u32 nq, u32
  k`, nq·k `u32` ids, then nq·k `f32` **squared L2** distances, k = 100.
  Published prefix GT is for the **first N** vectors.
- Published GT sizes: BIGANN and Deep 10M/100M (no 1M); Turing and SPACEV
  1M/10M/100M. `DEEP/base.10M.fbin` is **not** a prefix of the 1B file.
- SIFT and SPACEV distances are integers, so ties at rank k are common;
  big-ann counts tied neighbours as hits. SPACEV has exact duplicates.
- Newer sets with prefix GT: **DINO-10B** (u8, 1024-d, L2, GT for the first
  1M/5M/10M/20M…, CC BY-NC, added July 2026, not yet in papers); Caselaw
  (f32 1536-d, unit norm, GT for 1M and full 7.4M); VectorDBBench Cohere-10M
  (f32 768-d cosine, not normalised). Inner-product sets (Text2Image,
  Wikipedia-Cohere-35M, MSMARCO-WebSearch) do not fit RiskANN's metrics.
- Licences as stated: BIGANN CC0, Deep CC BY 4.0, Turing non-commercial
  research, SPACEV O-UDA, DINO CC BY-NC 4.0.

**Sizing** (calculated, R = 32, graph record = 128 B; disk = vectors +
graph + source file): `vectors.bin` exceeds 16 GiB at ~34M BIGANN, ~45M Deep,
~43M Turing/SPACEV, or ~4.2M DINO vectors.

| Run | f32 vectors | Disk | Published GT |
|---|---|---|---|
| BIGANN-100M | 51.2 GB | 76.8 GB | yes |
| SPACEV-100M | 40 GB | 62.8 GB | yes |
| DINO-5M / 10M | 20.5 / 41 GB | 26.3 / 52.5 GB | yes |
| Deep-100M / Turing-100M | 38.4 / 40 GB | 89.6 / 92.8 GB | yes (too tight on disk) |

**Ladder:** 1M (fits RAM: validates the reader and recall against the
published ground truth, all backends) → 10M with `--cache-mb` well below the
data (undersized-cache behaviour at scale) → 100M (BIGANN or SPACEV) or
DINO-5M/10M, larger than the 16 GiB budget. Dataset choice is still open.

**Standard metrics** (big-ann NeurIPS'21 T2 and '23, DiskANN code, Starling,
PipeANN, ann-benchmarks; research 2026-12-09, sources in
`docs/BENCHMARK_STANDARDS.md`). What `riskann-bench` already
reports: Recall@k sweep over `ef_search`, p50/p95/p99/mean latency on one
thread, concurrent QPS (`--threads`), distance computations, visited and
expanded nodes (= hops at beam width 1), page reads and device bytes per
query (≈ DiskANN "mean I/Os"), build time, peak RSS (≈ big-ann `indexsize`),
disk size, cold pass. Missing:
- recall against **published GT with ties** (big-ann: tied distances within
  1e-6 of the k-th count as hits; GT distances are squared L2);
- **batch QPS** with all threads, all queries at once, **best of 5 runs**
  (big-ann protocol; T2 ranks recall at ≥ 1500 QPS on 8 vCPU);
- **p99.9 latency** (DiskANN code, big-ann `latency_999`);
- **QPS and latency at Recall@10 = 0.9 / 0.95** (interpolated from the sweep);
- latency at 1 thread and throughput at all threads reported side by side
  (PipeANN convention);
- beam width W (open item) and, for inserts, a NeurIPS'23-style runbook
  (average recall over search steps).

**Ground truth.** `exact_search` scans all of `vectors.bin` per query: at
~3 GB/s, about 13 s per query for 38 GB (estimate), so 200 queries ≈ 45 min
and the 10k-query sets are out of reach. Use the dataset's ground truth
where it exists for the chosen prefix (big-ann-benchmarks publishes it for
some subset sizes: verify which), otherwise compute it once with a blocked
scan (all queries per pass over the base) and store it.

**Blockers found so far** (they set the order of the open items below):
- Fixed in step 10: the bench reads dataset files (`--base`, `--query-file`,
  `--gt`). Still open: validating the tie-aware recall against a
  *published* ground-truth file on real data (BIGANN has none at 1M on
  big-ann; the TEXMEX tarball with 1M…1B ground truth downloads at
  ~15 KiB/s, ~9 h; the 10M prefix with big-ann GT is a 1.28 GB download).
- **Id maps block 100M under 16 GiB** (step 11): opening an index peaks at
  ~208 B per vector (10M measured: 124 B of id maps plus the transient of
  parsing `metadata.json`, whose `Vec` grows by doubling), i.e. ~20 GB at
  100M. Open item 4 is now the gate for 100M.
- `exact_search` is single-threaded: 215 ms per query at 1M × 128 (BIGANN,
  io-uring + direct-io, data cached; 94 ms with mmap), so exact ground truth
  is impractical beyond a few million vectors; use published GT.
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

**BIGANN 10M check** (`results/20261209-194025-10M-check/`, io-uring +
direct-io, `--cache-mb 8192`, desktop running and a 1M smoke run in
parallel for part of it): build 69 min (4162 s, 10.6 cores busy), exact
search = big-ann `bigann-10M` ground truth (1.0000 on 20 queries),
Recall@10 0.701 / 0.803 / 0.880 / 0.932 at `ef_search` 16 / 32 / 64 / 128
over all 10K queries (R 32, `l_build` 64). Build time at 50M is unknown;
CPU-bound scaling from this suggests 6 h or more, longer once the index
exceeds the build cache.

**First real dataset** (BIGANN first 1M, u8 → f32, 128-d, L2, R 32,
`l_build` 64, 64 entry points, 16 build threads, `--cache-mb 1024` so the
620 MiB index fits, under `bench-env.sh`, desktop running, EPP `power`,
2026-12-09; 200 queries, exact search as ground truth; one run, not a
final measurement):
- build 228 s at 13.2 cores busy (CPU-bound; 122 MiB of source read, 743
  MiB written), Recall@10 0.819 / 0.895 / 0.948 / 0.977 at `ef_search`
  16 / 32 / 64 / 128; cgroup peak 924 MiB.
- Search p50 at `ef_search` 64: io-uring + direct-io 851 µs (cache warm),
  mmap 447 µs on the same kept index. Cold pass on io-uring + direct-io:
  p50 12.8 ms, 522 page reads (2.0 MiB) per query.
- Foreign writes from the desktop: 0.3–1.3 MiB/s, independent of the
  build's own writes (checked in the 1 s samples).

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

## Open items (in suggested order)

1. ~~Search an existing index~~: done in step 10 (`--index DIR`).
2. ~~Binary dataset reader~~: done in step 10 (`engine::datafile`,
   `--base/--query-file/--gt/--gt-dist/--exact-queries`, tie-aware recall).
   Remaining: validate against a published ground-truth file on real data
   (see blockers), and an i8 or f32 set when one is downloaded.
3. **Standard metrics**: done in step 13 except best-of-N (the report
   gives mean ± CV over `RUNS`; big-ann takes the best of 5) and beam
   width (item 7).
4. **Bounded per-vector engine memory** (124 B per vector at rest, ~208 B
   while opening; blocks 100M under 16 GiB, see above):
   e.g. implicit dense ids (external id = index) for numeric
   datasets, or an on-disk id map.
5. **Parallelise entry-point selection** (`select_entry_points` scans all
   vectors once per entry point, single-threaded); now the largest serial part
   of a bulk build, and a blocker at 100M (see above). Consider sampling.
6. **Partitioned build** (build memory-sized partitions and merge) for data far
   larger than the cache, where random page reads dominate even in parallel.
7. **Beam width W > 1** (expand several frontier nodes per step, as in
   DiskANN) to enlarge I/O batches within one search. Changes results; needs
   the recall check above.
8. **CPU pinning decision**: measure run-to-run variance pinned vs unpinned
   (same config, 3 runs each) before adopting it; see "Bench environment".
9. **Rest of the memory breakdown in `riskann-bench`**: the bench now writes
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
