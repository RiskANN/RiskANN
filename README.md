# RiskANN

**RiskANN is an experimental Rust implementation of a Vamana-style approximate nearest-neighbour index on disk, used to benchmark storage backends (memory mapping, buffered I/O, `O_DIRECT`, io_uring) for graph build and search, including on datasets larger than RAM.**

| | |
|---|---|
| Team | OSDBMS-V-2026-T305, Department of CSE, Graphic Era (Deemed to be University), Dehradun |
| Course | Project-Based Learning, OS / DBMS domain, Academic Session 2026–27 |
| Repository | <https://github.com/RiskANN/RiskANN> |
| License | MIT |
| Language | Rust (edition 2024, Rust ≥ 1.85) |

> **Status: experimental research code, not a database product.**
> - RiskANN is now a benchmark: `riskann-bench` (§16) builds an index on one storage backend and measures recall, latency, build cost, memory and I/O. The HTTP server and web console of Phases II–III were removed in Phase IV; they are in the git history (last on `main` at `a75f940`).
> - Results measured so far are in §16.7 and in `AGENTS.md` (backend baseline). The Phase-I target of 95 % Recall@K is a goal, **not a claim**.
> - Plan, invariants and open items for the storage work: [`AGENTS.md`](AGENTS.md).

Related documents: [`AGENTS.md`](AGENTS.md) (storage plan, invariants, measurements) · [`docs/BENCHMARK_STANDARDS.md`](docs/BENCHMARK_STANDARDS.md) (standard metrics and public datasets) · [`CHANGELOG.md`](CHANGELOG.md) (what changed and why) · [`docs/DESIGN.md`](docs/DESIGN.md) (design decisions and invariants).

---

## Table of contents

1. [Overview](#1-overview)
2. [Project context](#2-project-context)
3. [Status](#3-status)
4. [Features](#4-features)
5. [Concepts primer](#5-concepts-primer)
6. [Architecture](#6-architecture)
7. [Workspace structure](#7-workspace-structure)
8. [Technology stack](#8-technology-stack)
9. [Getting started](#9-getting-started)
10. [Configuration](#10-configuration)
11. [Distance semantics](#11-distance-semantics)
12. [Tuning: `k`, `ef_search`, `r`, `alpha`, `l_build`](#12-tuning-k-ef_search-r-alpha-l_build)
13. [On-disk storage format](#13-on-disk-storage-format)
14. [Persistence, crash behaviour and concurrency](#14-persistence-crash-behaviour-and-concurrency)
15. [Testing guide](#15-testing-guide)
16. [Benchmarks (`riskann-bench`)](#16-benchmarks-riskann-bench)
17. [Recall@K methodology and reporting](#17-recallk-methodology-and-reporting)
18. [Limitations and roadmap](#18-limitations-and-roadmap)
19. [Troubleshooting](#19-troubleshooting)
20. [FAQ](#20-faq)
21. [Contributing and coding conventions](#21-contributing-and-coding-conventions)
22. [Glossary](#22-glossary)
23. [References](#23-references)
24. [License](#24-license)

---

## 1. Overview

**Problem.** Vector-search applications, such as semantic search, recommendation and retrieval-augmented generation, need to find the vectors most similar to a query vector. An exact scan compares the query with every stored vector, so its cost grows linearly with the collection. Graph-based approximate indexes answer much faster by walking a navigable graph, but in-memory implementations keep the whole index in RAM. Keeping it on disk instead makes the storage path (how records are read, cached and written) decide build and search speed.

**What RiskANN does.**
- **Index.** A Vamana-style proximity graph is built over the vectors, following the graph used by DiskANN (Subramanya et al., NeurIPS 2019), with a sequential and a batch-parallel bulk build.
- **Retrieval.** Queries run a bounded best-first beam search from a set of entry points spread across the data; an exact brute-force search provides ground truth.
- **Storage.** Vectors and adjacency lists live in two binary files per collection. Five interchangeable backends, chosen at compile time, read and write them: memory mapping, or a bounded write-back page cache over `pread`/`pwrite`, `O_DIRECT` or io_uring (§13.1).
- **Benchmark.** `riskann-bench` builds a collection, sweeps `ef_search`, and records Recall@K, latency, QPS, build time, peak memory and per-phase I/O (device bytes, cache hit ratio, page reads, I/O wait).

**What RiskANN is not.**
- It is not a full DiskANN implementation: there is no product quantisation and no SSD sector layout.
- It is not a database service: there is no network API, authentication or multi-tenancy.
- It is not production-ready.

## 2. Project context

### 2.1 Team and mentor

| Member | Roll no. | Planned role (Phase-I plan) |
|---|---|---|
| Utkarsh Pant | 24021473 | Storage / index: vector storage, Vamana construction, persistence, integration |
| Kartikay Srivastava | 240211311 | Retrieval: query traversal, candidate management, top-k results, Recall@K |
| Mrigansh Chaudhary | 24021776 | Optimisation: I/O, `O_DIRECT`, SIMD and benchmarking exploration |

Mentor: (Prof.) Dr. Sumit Pundir. The roles above are the **Phase-I plan**; confirm actual responsibilities against the commit history.

### 2.2 Phases

| Phase | Scope | State |
|---|---|---|
| I | Requirements: collections, ids, graph/metadata design, evaluation goals (Recall@K, latency, memory, indexing time) | Done |
| II | Workspace split into crates; create/delete/upsert routes; JSONL bulk ingestion; mmap persistence; graph visualisation | Done (prototype) |
| III | Retrieval API, exact baseline, Recall@K, benchmarks, storage-safety fixes, ingestion status, tests, logging, documentation | Done |
| IV | Storage backends (buffered, `O_DIRECT`, io_uring) over a bounded page cache, parallel build, I/O accounting; the project narrowed to benchmarking backends (server and console removed); public datasets larger than RAM | **In progress** (`AGENTS.md`) |

### 2.3 Course concepts reflected in the code

| Course | Concept | Where |
|---|---|---|
| Operating Systems | Memory-mapped files (`mmap`), page cache, `msync`/`fsync`, atomic `rename`, file growth (`ftruncate`) | `crates/storage/src/memory.rs`, `write_atomic` in `crates/engine/src/collection.rs` |
| Operating Systems | `O_DIRECT` and alignment, io_uring, a user-space page cache with CLOCK eviction and write-back, slab allocation | `crates/storage/src/{block,uring,cache,aligned,paged}.rs` |
| Operating Systems | Reader–writer locks, sharded locks, worker threads, no I/O under locks | `collection.rs`, `cache.rs` |
| DBMS | Collections as tables, catalogue/metadata, keys (external ↔ internal ids), upsert semantics | `collection.rs` |
| DBMS | Durability via write ordering (data → sync → metadata), recovery checks on open, concurrency control | §14, `Collection::open` |
| DBMS | Index structure (proximity graph) and query processing (k-NN), exact versus approximate plans | `crates/core/src/vamana.rs`, `Collection::search` / `exact_search` |
| Systems programming | Ownership preventing aliasing during remap, an audited `unsafe` block, typed errors, deterministic testing | `storage`, `error.rs`, tests |

## 3. Status

| Implemented, with automated tests | Measured | Planned (`AGENTS.md`, open items) |
|---|---|---|
| Collection create / open, upsert by external id, approximate and exact search | Recall, latency, QPS, build time, peak RSS and per-phase I/O for synthetic data, all five backends (`AGENTS.md`, "Baseline") | Reading public dataset files (`.fbin`, `.u8bin`, `.fvecs`, …) and their ground truth |
| Persistent storage, reload without truncation, automatic growth, legacy format read | Build and search with a cache smaller than the data | Bounded per-vector memory (implicit ids) |
| Five storage backends over one record layer and a bounded write-back page cache | | Parallel entry-point selection, partitioned build |
| Sequential and batch-parallel bulk build; incremental build | | Beam width > 1 |
| Ingestion with `fail_fast` / `skip` policies and per-record errors | | |
| Deterministic synthetic datasets, Recall@K and the benchmark harness | | |

The verification record of Phase III (2 November 2026: 106 tests, first benchmark, the recall failure it exposed) is kept in `CHANGELOG.md`. Before committing, run the checks in §15.3 and, for storage or build changes, those in `AGENTS.md`.

## 4. Features

**Index and retrieval**
- **Vamana-inspired proximity graph.** Every node has at most `r` out-edges, chosen by RobustPrune with parameter `alpha` (α ≥ 1) so that edges point in diverse directions.
- **Two build modes.**
  - Incremental insertion links each new vector immediately (§5.3).
  - Bulk loading into an empty collection first chooses a medoid near the centroid, then links every node.
- **Approximate k-NN search.** A bounded best-first beam search with exploration budget `ef_search`. It is deterministic: equal distances are ordered by the lower internal id.
- **Exact k-NN search.** A separately named brute-force path using the same metric and ordering. It serves as the ground-truth oracle and is never a hidden fallback.
- **Metrics.** Euclidean (`L2`) and cosine distance (`COSINE`), both implemented and unit-tested in `riskann-core`.

**Data management**
- **Collections.** Each collection has its own dimension, metric and graph parameters, in its own directory.
- **Stable ids.** External string ids map to dense internal ids; an upsert keeps the internal id.
- **Growing storage.** Storage doubles automatically, and capacity is always derived from the files, so reopening never truncates data.
- **Durable metadata.** Metadata is written with temp-file, fsync and rename. Corrupt or inconsistent collections are reported, never silently re-initialised.
- **Streaming ingestion.** Any iterator of records can be ingested, with `fail_fast` or `skip` policies, per-record errors and live counters; the benchmark streams its data so it never holds the base set in memory.

**Storage backends**
- **Five backends** (§13.1), one compiled in at a time: `mmap`, `buffered`, `direct-io`, `io-uring`, `io-uring` + `direct-io`.
- **Bounded page cache** for the file backends: `RISKANN_CACHE_MB` of 4 KiB pages, CLOCK eviction, write-back, batched prefetch for beam search, no disk I/O under its locks.

**Evaluation**
- **`riskann-bench`.** Deterministic synthetic data, an `ef_search` sweep, Recall@K, latency p50/p95/p99, QPS, build and reload time, disk size, peak RSS, per-phase I/O (device bytes, cache hit ratio, page reads, CPU utilisation, I/O wait) with a cold-cache pass, and JSON + CSV output.

## 5. Concepts primer

This section explains the ideas the code implements. Readers who know Vamana/HNSW can skip to §6.

### 5.1 Approximate nearest-neighbour (ANN) search

Given a query vector `q` and a set of vectors `X`, the **k nearest neighbours** are the `k` vectors with the smallest distance to `q`.

| Approach | Accuracy | Cost per query |
|---|---|---|
| Exact (brute force) | Always exact | `n · dim` operations |
| Approximate (graph index) | Usually a high fraction of the true neighbours (**recall**) | Visits a small subset of the vectors |

### 5.2 The proximity graph

Each vector is a node, and each node stores up to `r` directed edges to other nodes. The graph is built so that a **greedy walk** that always moves towards the query reaches the query's neighbourhood in a few hops. Two properties make that possible:

- **Short edges** connect a node to its close neighbours, which gives local accuracy.
- **Diverse edges**, kept by RobustPrune, leave each node in different directions, which gives fast navigation.

```text
RobustPrune(p, candidates, r, α):
  sort candidates by distance to p (ties → lower id)
  for each candidate c, nearest first:
      if some already-selected s has α · d(s, c) ≤ d(p, c):
          drop c          # c is "behind" s as seen from p; s already covers it
      else:
          select c
      stop when r edges are selected
```

With α = 1 only strictly "uncovered" candidates survive. With α > 1 (e.g. 1.2) a few more long edges survive, which keeps the graph navigable.

### 5.3 Building the graph

**Inserting one vector `v` with internal id `i`:**
1. Run a beam search for `v` from the entry points with beam width `l_build`.
2. The candidate pool is every node expanded during that search plus the final beam.
3. `edges(i) = RobustPrune(i, pool, r, α)`.
4. For each new neighbour `j`, add the reverse edge `j → i`. If `j` now has more than `r` edges, re-prune `j`'s list.

**Bulk build (empty collection):**
1. Store all vectors.
2. Choose the entry points: the medoid (the stored vector nearest the centroid), then further vectors by farthest-point sampling, up to `min(64, ⌈√n⌉)` (§5.6).
3. Link every other vector, in id order, with the steps above — in parallel batches by default:
   - **Batch-parallel** (`build_threads` ≠ 1; default: one thread per core, `RISKANN_BUILD_THREADS`). Batches grow 1, 2, 4, … up to 2 % of the vectors. For each batch: (a) every member runs steps 1–3 on the graph as it was before the batch, in parallel; (b) the forward lists are written; (c) the new reverse edges are grouped by target, and each target adds all of them at once and is re-pruned once if it exceeds `r`. No step depends on thread timing, so **the graph is identical for every thread count**. Members of one batch only meet through reverse edges.
   - **Sequential** (`build_threads = 1`): one vector at a time; each insertion sees all earlier ones. This is the original algorithm; its graphs differ from the batch-parallel ones.

   Recall of the two is comparable (measured with `riskann-bench --build-threads`: e.g. 50 000 × 128 clustered L2, Recall@10 at `ef_search` 64 was 0.9645 sequential and 0.9640 parallel; build 100 s vs 5.3 s on 16 threads). Incremental ingestion and upserts are always sequential.

### 5.4 Searching the graph (beam search)

```text
frontier  ← min-heap {entry points} # nearest unexpanded first
results   ← best ef entry points    # max-heap of at most ef; top = worst
visited   ← {entry points}
loop:
    c ← pop nearest from frontier (stop if frontier empty)
    if |results| = ef and c is worse than worst(results): stop
    for each neighbour u of c not yet visited:
        mark u visited; compute d(u, q)
        if |results| < ef or u better than worst(results):
            push u to frontier and results; drop worst if |results| > ef
return the best k of results, ascending by (distance, id)
```

`ef_search` is the size of `results`. A larger value explores more nodes, so recall rises along with latency.

### 5.5 Recall@K

`Recall@K = |approximate top-K ∩ exact top-K| / K`, averaged over many queries. For example, 0.95 means that on average 95 % of the true 10 nearest neighbours were returned when K = 10. RiskANN computes it against its own exact search (§17).

### 5.6 Why several entry points

A greedy walk only finds what it can reach going "downhill" from where it starts. Data made of many well-separated clusters breaks that assumption.

- **In high dimensions, every other cluster looks equally far away.** From inside the wrong cluster, no neighbour is noticeably closer to the query, so the walk has no direction to follow.
- **Pruning cannot make room for long edges.** Points inside one cluster are almost equidistant from each other, so RobustPrune finds nothing to prune; all `r` edge slots fill with same-cluster neighbours, and clusters become islands.
- **One entry point therefore reaches only part of the graph.** In the first benchmark run (§16.7), only 79 % of a 10 000-vector collection was reachable from its single entry point, and Recall@10 was 0.20 at `ef_search` 32.

RiskANN therefore starts every search from a **set** of entry points chosen by **farthest-point sampling**:
1. Start with the medoid.
2. Repeatedly add the vector that is farthest from every entry point chosen so far (ties go to the lower id).

This gives every cluster a nearby starting point. The set size is `min(entry_points, ⌈√n⌉)`, with `entry_points` = 64 by default. It costs one distance computation per entry point per query, and is persisted in `metadata.json`.

## 6. Architecture

```text
 riskann-bench  (crates/engine/src/bin/riskann_bench.rs)
   dataset generator thread ──► ingestion ──► build ──► exact + ANN queries
   per-phase I/O snapshots (/proc/self/io, cache counters), JSON + CSV output
        │
        ▼
 ┌───────────────────────────────────────────────────────────┐
 │ engine                                                    │
 │  Collection: RwLock<IndexState>                           │
 │    IndexState = EngineStore + external_ids + id_map       │
 │                 + medoid + entry points                   │
 │  upsert/link · bulk build (sequential or batch-parallel)  │
 │  search · exact_search · ingest · persist                 │
 └──────────────┬──────────────────────────┬─────────────────┘
                ▼                          ▼
 ┌────────────────────────┐   ┌───────────────────────────────────────┐
 │ riskann-core           │   │ storage  (StorageBackend trait)       │
 │ distances (L2, cosine) │   │  mmap:  DiskStore (memory maps)       │
 │ beam search + prefetch │   │  file:  PagedStore<F>                 │
 │ robust_prune           │   │          └─ CachedFiles (page cache)  │
 └────────────────────────┘   │              └─ PosixFile / UringFile │
                              │  vectors.bin · graph.bin              │
                              └───────────────────────────────────────┘
```

| Crate | Responsibility | Knows about |
|---|---|---|
| `riskann-core` | Distance functions, candidate ordering, beam search (with a prefetch hook), RobustPrune | Nothing else: storage is accessed only through closures |
| `storage` | Two files per collection; bounds-checked vector/edge I/O; growth; the five backends and the page cache | Files only |
| `engine` | Collections, id mapping, graph build and maintenance, search, persistence, ingestion, datasets, the benchmark | `riskann-core`, `storage` |

**Threading model.**
- **Engine calls are synchronous.** Searches share a collection's read lock; writes take the write lock.
- **Bulk build.** With `build_threads > 1` the build runs in batches on worker threads (search, forward edges, reverse-edge merge as separate phases), so many reads are in flight at once (§5.3).
- **Benchmark.** A generator thread produces the data ahead of ingestion; `--threads N` runs N search threads on one collection.

## 7. Workspace structure

```text
RiskANN/
├── Cargo.toml                 workspace manifest and shared dependency versions
├── README.md                  this document
├── AGENTS.md                  storage plan, invariants, verification steps, measurements
├── CHANGELOG.md               change log, audit findings, Phase-III verification record
├── LICENSE                    MIT
├── bench_results/             recorded benchmark output (CSV + JSON per run)
├── Makefile                   BIGANN backend comparison (make, make search, make report, ...)
├── scripts/
│   ├── bench-suite.sh         the suite behind the Makefile
│   ├── bench-report.py        report.md for a results directory; variation across them
│   └── hw-ryzen7435hs-micron512/
│       ├── bench-env.sh       measurement environment for the maintainer's laptop
│       └── bench.mk           dataset and work paths on that machine
├── docs/
│   ├── BENCHMARK_STANDARDS.md standard metrics, public datasets, URLs
│   ├── DESIGN.md              design decisions and invariants
│   └── README.md              pointer to this file
└── crates/
    ├── core/                  package `riskann-core` (lib name `riskann_core`)
    │   └── src/
    │       ├── distances.rs   DistanceMetric, L2, cosine, checked variants (+ tests)
    │       └── vamana.rs      Candidate, beam search with prefetch, robust_prune (+ tests)
    ├── storage/
    │   ├── src/
    │   │   ├── backend.rs     StorageBackend: the engine-facing trait
    │   │   ├── memory.rs      DiskStore: the mmap backend
    │   │   ├── paged.rs       PagedStore<F>: record layer shared by the file backends
    │   │   ├── cache.rs       CachedFiles: sharded write-back CLOCK page cache
    │   │   ├── aligned.rs     AlignedBuffer, PagePool (slab-allocated page buffers)
    │   │   ├── block.rs       BlockFile, PosixFile (pread/pwrite, optional O_DIRECT)
    │   │   ├── uring.rs       UringFile, IoUringDiskStore
    │   │   ├── direct_io.rs   O_DIRECT alignment discovery
    │   │   ├── buffered.rs, buffered_direct.rs   backend aliases
    │   │   └── common.rs      file names, errors, CacheStats
    │   └── tests/backends.rs  cross-backend tests, raw-byte format checks, concurrency races
    └── engine/
        ├── src/
        │   ├── lib.rs         re-exports and the `limits` module
        │   ├── collection.rs  Collection: config, metadata, upsert/link, bulk build, search, ingest
        │   ├── ingest.rs      ingestion sources, options, progress counters, summary
        │   ├── dataset.rs     SplitMix64 generator and streamed synthetic datasets
        │   ├── error.rs       EngineError
        │   └── bin/
        │       ├── riskann_bench.rs          the benchmark CLI
        │       └── riskann_bench/iostat.rs   per-phase I/O accounting
        └── tests/engine.rs    engine integration tests
```

The core package was renamed from `core` to `riskann-core`; its directory is unchanged. A crate named `core` shadows Rust's built-in `core` crate in every crate that depends on it.

## 8. Technology stack

| Concern | Choice | Why |
|---|---|---|
| Language | Rust 2024 | Memory safety around raw file mappings and aligned buffers |
| Storage | memmap2, libc (`O_DIRECT`, `statx`), io-uring, bytemuck | The backends; safe `[u8]` ↔ `[f32]/[u32]` casts with alignment checks |
| Serialisation | Serde, serde_json | Collection metadata and benchmark output |
| Logging | tracing | Structured engine events (no subscriber is installed by the benchmark) |
| Tests | Rust test harness | Unit, integration and concurrency tests |

There is no random-number crate. Datasets use a SplitMix64 implementation in `dataset.rs`, so the generated data is identical on every platform and dependency version. `anndists` was removed in favour of explicit, tested distance functions (see `CHANGELOG.md`).

## 9. Getting started

### 9.1 Prerequisites

| Requirement | Notes |
|---|---|
| Rust ≥ 1.85 | Install with [rustup](https://rustup.rs/); `rustup update` if older |
| Linux | Required for `direct-io` and `io-uring` (kernel with io_uring support); `mmap` and `buffered` also build on macOS |
| Internet access on the first build | Cargo downloads crates from crates.io |
| Disk space | A run needs room for `vectors.bin` (n × dim × 4 B) and `graph.bin` (n × r × 4 B) in `--work-dir` |

### 9.2 Build and a first run

```bash
git clone https://github.com/RiskANN/RiskANN.git
cd RiskANN
cargo build --release -p engine --bin riskann-bench          # mmap backend (default)
target/release/riskann-bench run --n 10000 --dim 64           # ~seconds; prints a results table
```

Other backends are separate builds (§13.1), e.g. `--no-default-features --features io-uring,direct-io`. Commands and options: §16.

## 10. Configuration

### 10.1 Environment variables

The benchmark's `--cache-mb`, `--uring-queue-depth` and `--build-threads` options override the matching variables.

| Variable | Default | Meaning |
|---|---|---|
| `RISKANN_BUILD_THREADS` | `0` | Threads for bulk graph builds: `0` = one per core, `1` = the original sequential build (§5.3). |
| `RISKANN_CACHE_MB` | `256` | Page-cache budget per collection for the file backends (§13.1). Ignored by `mmap`. |
| `RISKANN_CACHE_PAGE_BYTES` | `4096` | Cache page size (power of two, 512 B – 1 MiB; raised to the file's `O_DIRECT` alignment). |
| `RISKANN_URING_QUEUE_DEPTH` | `8` | io_uring ring size / maximum reads in flight (`io-uring` backend only). |
| `RISKANN_URING_BATCH_SIZE` | `8` | Largest io_uring submission group (`io-uring` backend only). |

### 10.2 Limits

The limits are defined in `crates/engine/src/lib.rs`, module `limits`, and are checked by the engine (`EngineError::InvalidArgument` unless stated).

| Limit | Value |
|---|---|
| `k` | 1 – 1 000 (default 10) |
| `ef_search` | `k` – 4 096 (default `max(k, 64)`) |
| `dim` | 1 – 16 384 |
| `r` | 1 – 256 |
| `alpha` | 1.0 – 10.0, finite |
| `l_build` | 1 – 1 024 (default `max(2r, 64)`) |
| `initial_capacity` | 1 – 50 000 000 |
| Total vectors per collection | 2³² − 2 (`CapacityExceeded`) |
| External id | 1 – 512 bytes |
| Collection name | 1 – 64 characters from `[A-Za-z0-9_-]` (`InvalidCollectionName`) |

## 11. Distance semantics

| Metric | Formula returned | Range | Notes |
|---|---|---|---|
| `L2` | `sqrt(Σ (aᵢ − bᵢ)²)` | `[0, ∞)` | Euclidean, **not** squared |
| `COSINE` | `1 − (a·b) / (‖a‖ ‖b‖)` | `[0, 2]` | Cosine **distance**: 0 = same direction, 1 = orthogonal, 2 = opposite |

- **Smaller is always closer.** The same functions are used for graph construction, approximate search and exact search, so all three agree on ranking.
- **Precision.** Sums are accumulated in `f64` and the result is stored as `f32`.
- **Rejected inputs.** NaN and ±∞ components are rejected at insert and query time. For COSINE, zero vectors are rejected because the cosine is undefined.
- **Overflow.** A distance that overflows (beyond `f32::MAX`) is an error, never a ranked result.
- **Tie-break.** Equal distances are ordered by the lower internal id.

## 12. Tuning: `k`, `ef_search`, `r`, `alpha`, `l_build`

| Parameter | Set at | Effect of increasing it | Cost |
|---|---|---|---|
| `k` | query | More results | Slightly more work; `ef_search ≥ k` is required |
| `ef_search` | query | Explores more nodes, so recall usually rises | Latency and distance computations rise |
| `r` | creation | Denser graph, so recall rises at equal `ef_search` | Larger `graph.bin`; slower build and query |
| `alpha` | creation | Keeps more long-range edges (better navigation) | More edges kept per node, up to `r` |
| `l_build` | creation | Better neighbour candidates during build, so a better graph | Slower build |
| `entry_points` | creation | More starting points spread across the data, so clustered data stays reachable | About one extra distance computation per entry point per query |

**Practical procedure**
1. Start with `r = 16–32`, `alpha = 1.2` and the default `l_build`.
2. Build the index and run `riskann-bench` on representative queries.
3. Pick the smallest `ef_search` that reaches the recall you need. Recall is never guaranteed to be 1.0 for approximate search.
4. If recall plateaus too low, increase `r` or `l_build` and rebuild.

The Phase-II demo used `r = 3`. Such a small degree, especially with the old construction beam of `2r = 6`, gives low recall. New collections default to `l_build = max(2r, 64)`; still prefer `r ≥ 8`, and measure.

## 13. On-disk storage format

```text
<work-dir>/
└── <collection>/
    ├── config.json      collection configuration
    ├── metadata.json    ids, entry point, counts (format version 1)
    ├── vectors.bin      capacity × dim × f32
    └── graph.bin        capacity × r × u32
```

| File | Content | Example |
|---|---|---|
| `config.json` | `dim`, `metric`, `r`, `alpha`, `l_build` | `{"dim":3,"metric":"L2","r":16,"alpha":1.2,"l_build":64,"entry_points":64}` |
| `metadata.json` | `format_version`, `medoid_id` (primary entry point), `entry_points` (all entry points, medoid first), `next_id` (vector count), `capacity`, `external_ids` (index = internal id) | `{"format_version":1,"medoid_id":0,"entry_points":[0,1],"next_id":2,"capacity":1000,"external_ids":["a","b"]}` |
| `vectors.bin` | Slot `i` = bytes `[i·dim·4, (i+1)·dim·4)`, `dim` native-endian `f32` | — |
| `graph.bin` | Slot `i` = `r` native-endian `u32` neighbour ids; the list ends at the first `u32::MAX`; the rest is padded with `u32::MAX` | — |

**Invariants**
- **Live ids.** Internal ids `0 … next_id−1` are live; slots up to `capacity` are free. Capacity is always `file length / record size`, never a constant.
- **Growth.** When full, both files double (vectors first, then graph), and new adjacency slots are filled with `u32::MAX`.
- **Write order.** `config.json` is written last when a collection is created; a directory without it is not treated as a collection.
- **Byte order.** Native, i.e. little-endian on x86-64 and ARM64. Files are not portable to big-endian machines.

### 13.1 Storage backends and the page cache

The backend is chosen at compile time with cargo features on `engine` (exactly one; `io-uring` + `direct-io` is the combined backend):

| Feature | Backend | Caching |
|---|---|---|
| `mmap` (default) | `DiskStore`: memory-mapped files | Kernel page cache |
| `buffered` | `BufferedDiskStore`: `pread`/`pwrite` | RiskANN page cache + kernel page cache |
| `direct-io` | `DirectIoDiskStore`: `O_DIRECT` | RiskANN page cache only (bounded memory) |
| `io-uring` | `IoUringDiskStore`: io_uring | RiskANN page cache + kernel page cache |
| `io-uring,direct-io` | `IoUringDiskStore` with `O_DIRECT` | RiskANN page cache only; batched reads run concurrently |

Example: `cargo build --release -p engine --bin riskann-bench --no-default-features --features io-uring,direct-io`.

The three file backends share one record layer over a write-back page cache (`crates/storage/src/{block,cache,paged}.rs`):
- **Pages, not records.** A cached page serves every record on it; writing a record into a cached page needs no read-modify-write; adjacent dirty pages are written back as one transfer.
- **Bounded.** At most `RISKANN_CACHE_MB` of cached pages per collection, CLOCK eviction with cold insertion (a single scan does not flush pages used twice). Page buffers come from ~1 MiB slabs and are reused, so the memory used is about the pages held plus the few being read or written back at that moment (allocated one by one, glibc spent two pages per cached page).
- **Durability unchanged.** Writes reach the files on `flush` (the engine flushes before every metadata write), on eviction, and when the collection is closed.
- **Batched reads.** Searches announce each batch of nodes they are about to score; missing pages are read in one submission (concurrently with io_uring).
- **Concurrency.** Pages are updated under per-shard locks, but no disk I/O happens while a lock is held: misses load pages unlocked, and an evicted dirty page is written back by the evicting thread after it releases the lock (other threads wait for that page). io_uring uses a pool of rings per file (one per core). This is what lets the parallel build (§5.3) keep many reads in flight.
- **Datasets larger than RAM** need a backend with `direct-io`, so that memory use is set by `RISKANN_CACHE_MB` rather than by the kernel page cache. Measure with `riskann-bench --cache-mb` (§16).

**Legacy format 0** (Phase-II collections: `id_map` in metadata, no `format_version`) is read transparently.
- Its construction beam stays `2r`.
- The first write rewrites `metadata.json` in format 1, which older binaries cannot read. Back up the directory before upgrading if you need to roll back.

**Never edit these files while a collection is open.** Every backend assumes exclusive ownership (memory maps, or the page cache's view of the files).

## 14. Persistence, crash behaviour and concurrency

### 14.1 Write order

Every upsert, ingestion checkpoint and bulk-build completion follows the same order:

1. Write the vector and adjacency data into the mappings.
2. `msync` both files.
3. Write `metadata.json.tmp`, `fsync` it, rename it over `metadata.json`, and `fsync` the directory (Unix, best effort).

Metadata therefore never claims an id whose data was not synced first.

### 14.2 Checks on open

| Condition | Result |
|---|---|
| File length not a multiple of its record size, or zero | Error: collection not served |
| Files hold fewer slots than `next_id` | Error |
| `external_ids` count ≠ `next_id`, duplicate ids, entry point not live | Error |
| Missing or unparsable `metadata.json` / `config.json` | Error |
| `format_version` newer than supported | Error |
| The two files hold different slot counts (interrupted resize) | Shorter file **grown**; warning logged |
| Edges pointing to non-live ids, self-edges, duplicates | Removed; warning logged |

`Collection::open` returns the error. The collection is **left untouched**: never re-initialised, never overwritten, and `Collection::create` refuses an existing directory.

### 14.3 What a crash can lose (honest list)

| Situation | After restart |
|---|---|
| Crash during an initial bulk build | Collection is **empty**; re-run the build |
| Crash during incremental ingestion | Records after the last checkpoint are missing |
| Crash during an in-place update that was not yet persisted | The vector may be the old or the new value |
| Crash during resize | Repaired on open (shorter file grown) |

Full crash consistency (a write-ahead log) is **not** implemented or claimed.

### 14.4 Concurrency

| Operation | Lock taken | Runs concurrently with |
|---|---|---|
| Search, exact search, reading a vector | Read | Other reads |
| Upsert, one incremental-ingestion record | Write | Nothing in the same collection |
| Initial bulk build | Write, for the whole build | Nothing in the same collection; searches wait |

Operations on different collections are independent. Readers can never observe a partially written vector or adjacency list. Each collection has a single lock, so lock ordering cannot deadlock.

### 14.5 Closing a collection

Dropping a `Collection` flushes the storage backend: dirty cache pages are written and the files synced. The engine also flushes before every metadata write. `kill -9` skips the final flush; see §14.3 for what that can lose.

## 15. Testing guide

### 15.1 Running tests

```bash
cargo test --workspace                          # everything
cargo test -p riskann-core                      # one crate
cargo test -p engine --test engine              # engine integration tests only
cargo test -p engine ann_recall                 # tests whose name contains "ann_recall"
cargo test --workspace -- --nocapture           # show println output
cargo test --release -p engine --test engine    # faster for the recall tests
```

- **Isolation.** Every test creates its own temporary directory under the system temp dir (`TMPDIR`) and removes it afterwards. Nothing depends on fixed paths or network access.
- **Backends.** Tests run against the backend selected by features; `AGENTS.md` ("How to verify changes") lists the loop over all five, and why `TMPDIR` must be on a real disk for `direct-io`.
- **Logs.** Tests do not install a log subscriber, so log events are not printed during tests.

### 15.2 Test inventory

Counts are `#[test]` functions; `crates/storage/tests/backends.rs` runs each of its tests on every compiled backend, so `cargo test` reports more. With the default features, `cargo test --workspace` runs 98 tests.

| File | Tests | Covers |
|---|---:|---|
| `crates/core/src/distances.rs` | 11 | L2/cosine known values, Euclidean-not-squared, symmetry, identical/orthogonal/opposite vectors, zero-vector cosine, dimension mismatch, NaN/∞, overflow boundary, metric names |
| `crates/engine/src/collection.rs` | 5 | Collection names, config validation, legacy `l_build`, query defaults and limits, legacy metadata inversion |
| `crates/core/src/vamana.rs` | 27 | Candidate ordering and ties, NaN-safe ordering, empty/single/linear/cyclic/disconnected graphs, duplicate neighbours, `k = 1`, `k` > nodes, `ef = k`, invalid parameters, deterministic tie-break, out-of-range edges, brute-force equivalence, expansion order, callback errors, multiple entry points and their validation, prefetch hook, RobustPrune (occlusion, diversity, self/duplicate removal, α effect, invalid parameters) |
| `crates/storage/src/memory.rs` | 16 | mmap backend: create/reopen, no truncation on reopen, first/last/out-of-bounds slots, wrong dimension, non-finite values, empty/max-degree/invalid edges, refusal to overwrite, invalid shapes, malformed/empty files, metadata-vs-file mismatch, missing files, resize, interrupted-resize repair |
| `crates/storage/src/cache.rs` | 9 | Page cache: one read per page, full-page writes without a read, coalesced flush, partial writes, resistance to cold scans, dirty victims written before reuse, residency bits, the write-back log, shard sizing, configuration |
| `crates/storage/src/aligned.rs` | 4 | Aligned buffers and the page pool: alignment, zeroing, recycling, lifetime, threads |
| `crates/storage/src/direct_io.rs` | 3 | `O_DIRECT` alignment discovery (`direct-io` builds) |
| `crates/storage/tests/backends.rs` | 29 | Every compiled backend: round trips, reopen without truncation, bounds, validation, corrupt and missing files, resize and repair, batch operations, the documented on-disk bytes, randomized operations against a model, prefetch, concurrent writers and readers (`…_lose_no_updates`, mutation-tested, see `AGENTS.md`), io_uring queue settings |
| `crates/engine/src/datafile.rs` | 5 | `.u8bin`/`.i8bin`/`.fbin` and `.bvecs`/`.fvecs` reading, prefix downloads (header larger than the file), dimension checks, big-ann and `.ivecs`+`.fvecs` ground truth, tie-aware recall |
| `crates/engine/src/dataset.rs` | 5 | SplitMix64 reference values, determinism, Gaussian moments, distribution parsing, streamed datasets equal `generate` |
| `crates/engine/tests/engine.rs` | 29 | Empty/one-vector collections, hand-computed order, ties, `include_vectors`, id stability, validation, **Recall@10 ≥ 0.95** (L2 and cosine bulk, incremental), sorted/unique/deterministic results, identical builds, parallel build independent of thread count, sequential build kept, restart, growth beyond capacity, no truncation, dangling-edge repair, corrupt metadata, legacy format, ingestion (success, `fail_fast`, `skip`, fatal source error), concurrent search + upsert, `create` refusing existing directories and unsafe names, **clustered-L2 regression** (4 000 × 32-d, 32 clusters: Recall@10 ≥ 0.95 at `ef_search` 32 with entry points, and better than with one) |

The recall thresholds in the tests are regression guards on small datasets, not benchmark claims. The clustered-L2 test reproduces, at a smaller scale, the failure found in the first benchmark run.

### 15.3 Quality gates before committing

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## 16. Benchmarks (`riskann-bench`)

`riskann-bench` lives in `crates/engine/src/bin/riskann_bench.rs` and calls the engine directly.

### 16.1 Commands

```bash
# Always use --release for numbers you report.
cargo run --release -p engine --bin riskann-bench -- help

# One configuration with an ef_search sweep
cargo run --release -p engine --bin riskann-bench -- run \
  --n 10000 --dim 64 --metric l2 --distribution clustered --seed 42 \
  --queries 200 --k 10 --ef 16,32,64,128,256 --r 32 --alpha 1.2

# Storage cache smaller than the data, on the direct-I/O backend
cargo run --release -p engine --bin riskann-bench --no-default-features --features io-uring,direct-io -- run \
  --n 50000 --dim 128 --cache-mb 8 --work-dir /path/on/the/disk/to/test

# A public dataset (first N vectors of a file) with published ground truth
riskann-bench run --base data/bigann/base.1B.u8bin --n 10000000 \
  --query-file data/bigann/query.public.10K.u8bin --gt data/bigann/bigann-10M --exact-queries 20

# Build once and keep the index; search it again with another backend's binary
riskann-bench run ... --index ~/work/bigann-10M      # builds, keeps the directory
riskann-bench run ... --index ~/work/bigann-10M      # same options: reuses it, search only

# Predefined matrices
cargo run --release -p engine --bin riskann-bench -- suite --profile quick      # minutes
cargo run --release -p engine --bin riskann-bench -- suite --profile standard   # longer
cargo run --release -p engine --bin riskann-bench -- suite --profile full       # longest

```

### 16.2 `run` options

| Option | Default | Meaning |
|---|---|---|
| `--n` | 10000 | Base vectors |
| `--dim` | 64 | Dimension |
| `--metric` | `l2` | `l2` or `cosine` |
| `--distribution` | `clustered` | `uniform` ([-1,1)), `gaussian` (N(0,1)), `clustered` (32 Gaussian clusters), `clustered:N` |
| `--seed` | 42 | Dataset seed |
| `--queries` | 200 | Held-out queries (drawn independently of the base vectors) |
| `--k` | 10 | Neighbours per query |
| `--ef` | `16,32,64,128,256` | `ef_search` values to sweep (values < k are skipped) |
| `--r` | 32 | Graph degree |
| `--alpha` | 1.2 | Pruning parameter |
| `--l-build` | `max(2r, 64)` | Construction beam |
| `--entry-points` | 64 | Maximum number of entry points (`1` reproduces the single-entry behaviour) |
| `--build-mode` | `bulk` | `bulk` (initial build) or `incremental` (first vector upserted, rest ingested incrementally) |
| `--threads` | 1 | If > 1, also measure batch throughput: all queries once, split across this many threads (big-ann-benchmarks' QPS) |
| `--warmup` | 1 | Unmeasured passes over the queries before each measured pass |
| `--out` | `bench_results` | Output directory |
| `--work-dir` | system temp | Where the temporary collection is built (deleted afterwards; see `--index` to keep it) |
| `--label` | derived, e.g. `n10000_d64_l2_clustered-32_r32_e64_bulk` | File name for results |
| `--cache-mb` | `RISKANN_CACHE_MB` or 256 | Storage page-cache budget (file backends) |
| `--uring-queue-depth` | `RISKANN_URING_QUEUE_DEPTH` or 8 | io_uring queue depth and batch size |
| `--cold-ef` | `max(k, 64)` | `ef_search` of the cold-cache pass after reopening |
| `--build-threads` | 0 (one per core) | Bulk-build threads; `1` = sequential build (§5.3). Recorded as `build_threads` / `build_algorithm` |
| `--index` | — | Keep the collection in this directory (its name must be a valid collection name) and write `bench-index.json` describing the dataset, parameters and build. If the directory already exists, reuse it instead of building, after checking that dataset and index parameters match; the run then measures search only (`build_reused: true`, `built_with` in the JSON). The on-disk format is the same for every backend, so one build serves all five. |

**Dataset files** (instead of `--distribution`/`--seed`; formats in `crates/engine/src/datafile.rs` and `docs/BENCHMARK_STANDARDS.md`):

| Option | Default | Meaning |
|---|---|---|
| `--base` | — | Base vectors: a name containing `.u8bin`, `.i8bin`, `.fbin` (big-ann: `u32 n, u32 d` header) or `.bvecs`, `.fvecs` (TEXMEX). Converted to `f32`. A prefix downloaded with an HTTP range request works as is (only complete rows are used). |
| `--n` | all complete rows | Use the first N vectors; internal id = row number |
| `--query-file` | — | Queries, same formats; required with `--base` |
| `--queries` | all rows | Use the first N queries |
| `--gt` | — | Published ground truth for the first `--n` vectors: big-ann format (`u32 nq, u32 k`, ids, then distances) or `.ivecs`. Without it, exact search over the index is the ground truth (slow beyond a few million vectors). |
| `--gt-dist` | — | `.fvecs` distances for `.ivecs` ground truth |
| `--exact-queries` | all queries without `--gt`, 0 with it | Queries answered by exact search: the exact baseline, and with `--gt` a check of reader and metric (`recall_vs_ground_truth_file`, expected 1.0) |

With `--gt` and distances, `recall_at_k` counts neighbours tied with the k-th true distance (within 1e-6) as hits, as big-ann-benchmarks does; `recall_at_k_strict` in the JSON is the plain overlap. The base file's cached pages are dropped before the build and while it is read, so the build reads it from the device and it does not take memory from the index; `source_read_bytes` reports how much of the build's device reads it accounts for.

`suite` accepts `--cache-mb`, `--uring-queue-depth`, `--cold-ef` and `--build-threads` too. The backend is the one `riskann-bench` was compiled with (§13.1); put `--work-dir` on the disk you want to measure, not on a `tmpfs`.

**Measurement environment.** On the maintainer's laptop, wrap every run in `scripts/hw-ryzen7435hs-micron512/bench-env.sh` (`setup` before testing, `run -- riskann-bench …` per run, `teardown` afterwards): it enforces the 16 GiB memory budget with a cgroup, turns off btrfs compression for the work directory, and records cgroup peak memory and the device's I/O including traffic from other programs. Details and the reasons in `AGENTS.md` ("Bench environment"); other machines should copy the script and adjust it. What standard benchmarks report, and which public datasets fit: `docs/BENCHMARK_STANDARDS.md`.

**Public-dataset suite (`make`).** The root `Makefile` runs the BIGANN comparison unattended: for every size in `SIZES` it builds (or reuses) one index, checks exact search against the published ground truth, searches it with all five backends under every memory budget in `BUDGETS` (each run in its own cgroup, starting with the index evicted from the page cache), and writes `results/<date-time>-<target>/report.md` with everything behind it. `make final` is the published configuration (20M and 50M, budgets 16G and 8G, three runs), `make search` repeats only the searches, `make variation` compares runs, `make smoke` tries the pipeline on 1M vectors, and `make builds` compares builds across backends. Targets, settings and the disk and memory rules are in `AGENTS.md` ("Benchmark suite"); paths for the maintainer's machine are in `scripts/hw-ryzen7435hs-micron512/bench.mk`.

### 16.3 `suite` profiles

| Profile | Configurations (n × dim, metric) | `ef_search` sweep |
|---|---|---|
| `quick` | 1k × 3 L2 (r=16), 1k × 64 L2, 10k × 64 L2, 10k × 64 cosine (r=32) | 10, 16, 32, 64, 128 |
| `standard` | quick + 10k × 128 L2, 50k × 128 L2, 50k × 128 cosine | 10 … 256 |
| `full` | standard + 100k × 128 L2 | 10 … 256 |

All suite runs use 200 queries, k = 10, the clustered distribution and seed 42.

### 16.4 What one run does

1. **Generate** the queries (not timed) and keep them in memory.
2. **Build** the index (timed; includes the final fsync), unless `--index` names a kept index (then it is opened and checked instead), then verify the graph invariants and the average out-degree. Base vectors are generated (or read from `--base`) one at a time as ingestion takes them, so the bench never holds the base set in memory: with a `direct-io` backend and `--cache-mb`, a run can use more data than RAM (put `--work-dir` on a disk with room for `vectors.bin` and `graph.bin`). A generator thread runs up to 1 024 vectors ahead of ingestion, so the build time includes generation only where loading has to wait for it.
3. **Ground truth.** Run exact search for every query (or for `--exact-queries` of them when `--gt` provides the ground truth); this is also the exact-baseline latency.
4. **Sweep.** For each `ef_search`: warm up, then run the measured pass. Record Recall@K, latency percentiles, QPS, and mean visited nodes, expanded nodes and distance computations.
5. **Storage and reload.** Measure the on-disk size, close the collection, reopen it (timed).
6. **Cold search.** Run every query once at `--cold-ef` right after reopening. With a `direct-io` backend the cache starts empty; `buffered`/`io-uring`/`mmap` still benefit from the kernel page cache. Then check that 10 probe queries return the same results as before the reload.
7. **Memory.** Read peak RSS (`VmHWM`, Linux).
8. **Write** the JSON and CSV output and print a Markdown table with an I/O-by-phase summary.

Build, exact baseline, every measured `ef_search` pass, reload and the cold pass are each bracketed by I/O snapshots (step 4: the measured pass only, after warm-up).

### 16.5 Output files

**`bench_results/<label>.json`**, one per configuration:

| Key | Content |
|---|---|
| `machine` | `cpu_model`, `logical_cpus`, `mem_total_kb`, `os`, `arch`, `build_profile`, `riskann_version` |
| `dataset` | `source` (`synthetic` or `file`), `n`, `dim`, `queries`; synthetic: `distribution`, `seed`; file: `base`, `base_format`, `query_file`, `ground_truth`, `recall_rule` |
| `index` | `metric`, `r`, `alpha`, `l_build`, `build_mode` |
| `k`, `warmup_passes`, `threads` | Run parameters |
| `build_secs`, `avg_out_degree` | Build cost and graph density (`build_secs` is `null` when a kept index was reused) |
| `build_reused`, `kept_index`, `built_with` | `--index` bookkeeping: whether the build was reused, where the index is, and the original build's backend, storage, time and I/O |
| `source_read_bytes` | Bytes of the `--base` file read during the build (part of the build's device reads) |
| `exact_baseline` | `queries`, `latency_us{p50,p95,p99,mean}`, `qps_single_thread`, `recall_vs_ground_truth_file` (with `--gt`); `null` if no exact queries ran |
| `sweep[]` | Per `ef_search`: `recall_at_k`, `recall_at_k_strict`, `latency_us{p50,p95,p99,p999,mean}`, `qps_single_thread`, `qps_concurrent`, `avg_visited_nodes`, `avg_expanded_nodes`, `avg_distance_computations` |
| `disk_bytes` | Size of the collection directory (data + JSON files) |
| `reload_ms`, `reload_results_identical` | Reopen time and consistency check |
| `peak_rss_kb` | Process high-water mark (includes the queries, the engine's id maps, the storage cache and touched mmap pages; not the base vectors) |
| `sweep[].io`, `io.{build,exact_baseline,reload}`, `io.cold_search.io` | Per phase: `wall_secs`, `ops`, `cpu_secs`, `cpu_utilization` (1.0 = one core; omitted below 0.5 s), `proc_io` (device read/write bytes and syscalls, totals and per op), `cache` (hit ratio, hits, misses, page reads per op, prefetched pages and mean batch, pages written, write I/Os, evictions, read/write wait seconds, `io_wait_fraction`, and at the end of the phase `resident_pages_at_end`, `resident_bytes_at_end` and `buffer_bytes_at_end`, the page-buffer memory the cache holds) |
| `io.storage` | `backend`, `kernel_page_cache_bypassed`, the `RISKANN_*` storage variables, and the work directory's filesystem (type, device, mount options) |
| `io.cache_config` | Effective page size, capacity and shard count (`null` for `mmap`) |
| `io.cold_search` | `ef_search`, `latency_us{…}`, `io` |

**`bench_results/summary.csv`**: one row per (configuration, `ef_search`), appended across runs. Columns:

`label, backend, fs_type, cache_mib, n, dim, metric, distribution, r, alpha, l_build, build_mode, k, ef_search, queries, threads, build_threads, build_secs, build_cpu_util, build_dev_read_mib, build_dev_write_mib, build_page_reads_per_insert, build_hit_ratio, build_io_wait_frac, recall_at_k, p50_us, p95_us, p99_us, mean_us, qps_single, qps_concurrent, avg_visited, avg_distance_computations, search_dev_read_kib_per_query, search_page_reads_per_query, search_hit_ratio, cold_ef, cold_p50_us, cold_p99_us, cold_dev_read_kib_per_query, cold_page_reads_per_query, cold_hit_ratio, exact_p50_us, exact_qps, exact_dev_read_kib_per_query, disk_bytes, reload_ms, peak_rss_kb, build_profile, cpu_model`

For a run that reused a kept index the build columns are empty, and for one without exact queries the `exact_*` columns are; `distribution` holds `file:<name>` for dataset files and `recall_at_k` the tie-counting recall when `--gt` is given. A run refuses to start if an existing `summary.csv` has a different column layout (for example one written by an older version); move it away or choose another `--out`.

### 16.6 Measurement rules

- **Engine-level latency.** Latency is timed around `Collection::search` / `exact_search`.
- **QPS definitions.** `qps_single` = queries ÷ total measured latency on one thread. `qps_concurrent` = queries ÷ wall time when `--threads` threads answer the query set once between them (before step 13 every thread ran every query).
- **Warm and cold cache.** The `ef_search` sweep reflects a warm cache after warm-up; the cold pass (step 6) is the only cold measurement, and it is only truly cold for `direct-io` backends.
- **I/O counters.** Device bytes come from `/proc/self/io` (`read_bytes`/`write_bytes`); io_uring operations do not appear in the syscall counts. Cache counters (`hit_ratio`, page reads, waits) come from the storage backend; a read served by an earlier prefetch counts as a hit, so read `pages_read_per_op` alongside the hit ratio.
- **Comparability.** Numbers from different machines, build profiles, dimensions, distributions or cache states are **not** comparable.
- **Synthetic data.** It is not a substitute for real embeddings; repeat with real data before drawing conclusions.

### 16.7 Recorded results

Machine: AMD Ryzen 7 7735HS, 14 GiB RAM, Linux, `rustc 1.99.1`, release build, 2 November 2026.
Command: `riskann-bench suite --profile quick`.
Settings: 200 held-out queries, k = 10, seed 42, clustered data (32 clusters), α = 1.2, `l_build` = 64.

**These runs used the revision with a single entry point per collection.** The 10k × 64-d L2 rows show the failure described below; re-run the suite on the current revision and add its results here.

| Configuration | Build | Disk | Reload (results identical) | Exact search p50 | Exact QPS |
|---|---:|---:|---:|---:|---:|
| 1 000 × 3, L2, r = 16 | 0.04 s | 0.1 MiB | 0.3 ms (yes) | 20.5 µs | 48 555 |
| 1 000 × 64, L2, r = 32 | 0.19 s | 0.4 MiB | 0.4 ms (yes) | 41.1 µs | 23 368 |
| 10 000 × 64, L2, r = 32 | 5.14 s | 3.7 MiB | 3.4 ms (yes) | 334.7 µs | 2 938 |
| 10 000 × 64, cosine, r = 32 | 4.19 s | 3.7 MiB | 3.4 ms (yes) | 860.4 µs | 1 116 |

| Configuration | ef_search | Recall@10 | p50 µs | p99 µs | QPS (1 thread) | Nodes reached |
|---|---:|---:|---:|---:|---:|---:|
| 1 000 × 3, L2 | 10 | 0.9995 | 9.6 | 17.8 | 100 879 | 79 |
| | 32 | 1.0000 | 14.9 | 23.7 | 65 858 | 133 |
| | 128 | 1.0000 | 41.0 | 47.0 | 24 957 | 299 |
| 1 000 × 64, L2 | 10 | 1.0000 | 14.0 | 21.9 | 70 380 | 118 |
| | 32 | 1.0000 | 20.9 | 31.0 | 47 212 | 173 |
| | 128 | 1.0000 | 59.9 | 76.8 | 16 566 | 484 |
| 10 000 × 64, L2 | 10 | **0.0480** | 18.1 | 33.8 | 52 709 | 179 |
| | 32 | **0.1970** | 32.3 | 106.7 | 24 619 | 334 |
| | 128 | **0.5100** | 92.5 | 208.4 | 10 295 | 606 |
| 10 000 × 64, cosine | 10 | 0.9480 | 40.2 | 62.4 | 25 013 | 257 |
| | 32 | 1.0000 | 62.2 | 91.7 | 15 534 | 349 |
| | 128 | 1.0000 | 86.7 | 135.2 | 11 362 | 414 |

The `ef_search` values 16 and 64 were also measured and are in `bench_results/summary.csv`.

**Reading the results**
- **Where the index works, ANN is much faster than exact search.** On the cosine collection at `ef_search` 32, recall is 1.0 at 62 µs median, about 14 × faster than the 860 µs exact scan, while computing distances to 3.5 % of the vectors.
- **The 10 000 × 64-d L2 configuration is a failure, not a trade-off.** Recall stays far below 1 even at `ef_search` 128.

### Finding: recall collapse on clustered L2 data, and the fix

- **Cause.** Only **7 882 of 10 000 nodes (79 %) were reachable** from the single entry point, so whole clusters could not be found at any `ef_search`. Under L2 in 64-d, the 32 clusters are almost equidistant from each other and the points inside one cluster are almost equidistant from each other. RobustPrune therefore fills every node's `r` slots with same-cluster neighbours (§5.6). The data, graph code and storage were correct; construction quality was the problem.
- **Diagnosis.** The JavaScript port of the engine in the former web console reproduced the measured recall exactly (0.048 / 0.197 / 0.510).
- **Alternatives tried.** A second build pass, Vamana's α = 1 then α = 1.2 passes, and a random initial graph all left recall at or below 0.55.
- **Fix.** Search and construction start from a set of entry points chosen by farthest-point sampling (§5.6).

Measured with the same port on the same configuration (not yet the Rust engine):

| ef_search | 1 entry point | 64 entry points |
|---:|---:|---:|
| 10 | 0.048 | 0.949 |
| 32 | 0.197 | 0.996 |
| 128 | 0.510 | 1.000 |

Reachability rose to 99.9 % while fewer nodes were visited per query (317 instead of 334 at `ef_search` 32). Other datasets were unchanged or slightly better (`CHANGELOG.md`). The Rust test suite now pins this with a regression test (§15.2).

## 17. Recall@K methodology and reporting

For each held-out query:

1. **Exact top-K:** `exact_search` (brute force, same metric, same tie-break).
2. **Approximate top-K:** `search` at a given `ef_search`.
3. **Recall:** `|ANN ∩ exact| / min(K, n)`, comparing internal ids.
4. **Average** over all queries, and repeat for each `ef_search`.

Exact search has recall 1.0 by definition, but costs O(n · dim) per query. ANN trades a **measured** loss of recall for exploring far fewer nodes, and the `avg_distance_computations` column shows how many.

When reporting results, include all of the following:
- the dataset (`n`, `dim`, distribution, seed) and the number of queries;
- the metric and the `k`, `r`, `alpha`, `l_build` values;
- the build mode and every `ef_search` value;
- the machine (CPU, RAM, OS), `rustc -V` and the build profile;
- the exact command.

Report a recall target (e.g. 95 %) only for the configuration that achieved it.

## 18. Limitations and roadmap

### Limitations

| Area | Limitation |
|---|---|
| Deletion | Individual vectors cannot be deleted. Updates leave old in-edges, so many repeated updates can degrade graph quality. |
| Graph build | Single pass with the configured α (Vamana proper uses two passes); the entry point is fixed after the first build. |
| Writes | Serialised per collection. Each upsert syncs and rewrites the id list (O(n)), so bulk loads should use ingestion. |
| Initial bulk build | Holds the write lock until it finishes; searches on that collection wait. |
| Memory | The id map and id list are in RAM (measured: 124 B per vector, `AGENTS.md`). With `direct-io` the vectors and graph are bounded by `RISKANN_CACHE_MB`; no billion-scale claims are made. |
| Durability | Ordered writes, not a write-ahead log; the crash windows are listed in §14.3. |
| Platforms | Linux-first; Windows untested; data files use native byte order. |
| Evidence | Synthetic data only so far (§16.7, `AGENTS.md`); public datasets are the next step. |

### Roadmap

The storage plan and its ordered open items are in `AGENTS.md`: reading public datasets larger than RAM, bounded per-vector memory, parallel entry-point selection, a partitioned build, and beam width > 1.

## 19. Troubleshooting

| Symptom | Likely cause | Fix |
|---|---|---|
| `package requires rustc 1.85` / `edition 2024 is unstable` | Old toolchain | `rustup update stable` |
| `select a storage backend feature` / several backends selected | `--no-default-features` without a backend, or `mmap` plus another | Pass exactly one backend (§13.1) |
| `EINVAL` from `direct-io` | Filesystem without `O_DIRECT` support (e.g. tmpfs) | Put `--work-dir` (and `TMPDIR` for tests) on a real disk |
| `CollectionExists` | `--work-dir` already holds a collection of that name | Remove it or choose another directory |
| `summary.csv … different column layout` | Output from an older bench version | Move the file or use another `--out` |
| Low recall | Small `r`, small `ef_search`, or a narrow construction beam | Raise `ef_search` first; then `r` or `l_build` (§12) |
| Very slow build with a small `--cache-mb` | Random page reads dominate when the cache is much smaller than the data (`AGENTS.md`, known trade-offs) | Expected; compare `build_page_reads_per_insert`, or use fewer build threads |
| `cargo fmt -- --check` fails | Formatting differences | Run `cargo fmt --all` |
| Recall tests slow in debug mode | Unoptimised build | `cargo test --release -p engine --test engine` |

## 20. FAQ

**Is this DiskANN?**
No. RiskANN implements the Vamana graph and beam search used by DiskANN, with memory-mapped storage. It has none of DiskANN's compressed in-memory vectors or SSD sector layout; reads within one search are batched, but its beam width is 1.

**Are search results exact?**
`Collection::search` is approximate; `Collection::exact_search` is exact. Recall depends on the data and the parameters; measure it with `riskann-bench`.

**Why Euclidean and not squared L2?**
Results are reported in natural units. Squaring would not change the ranking but would change how α behaves during pruning; one convention is used everywhere.

**Does everything have to fit in RAM?**
No, with a `direct-io` backend: vectors and edges are then held only in RiskANN's bounded page cache. The id map and id list are in RAM. Performance is best when the working set is cached; measuring how much it drops beyond RAM is the point of the project.

**How many vectors can a collection hold?**
Up to 2³² − 2 by format; in practice it is limited by disk, RAM for the ids, and build time.

**Why is there a separate exact search?**
It provides ground truth for checking and measuring the approximate index. It is never used silently in place of approximate search.

## 21. Contributing and coding conventions

- **Layering.**
  - The benchmark goes through `engine`; it never touches storage or graph internals.
  - `riskann-core` stays storage-agnostic.
- **Errors.** No `unwrap`/`expect` in non-test code; return typed errors (`StorageError`, `EngineError`).
- **Unsafe code.** Every `unsafe` block needs a `SAFETY:` comment stating the invariant (mmap creation, raw copies into mappings, aligned buffers, io_uring submissions).
- **Logging.** Use `tracing` macros with structured fields (`collection = %name`), not formatted strings. Never log vectors.
- **Determinism.** No randomness in build or search; ties are broken by internal id. The parallel build must give the same graph for every thread count (`AGENTS.md`).
- **Tests.** Every behaviour change needs a test that uses a temporary directory, never fixed paths. Run §15.3 and, for storage or build changes, the backend loop in `AGENTS.md`.
- **Docs.** Update this README, `AGENTS.md` and `CHANGELOG.md` together with the code. Do not document planned features as implemented.

## 22. Glossary

| Term | Meaning |
|---|---|
| ANN | Approximate nearest neighbour |
| k-NN | The k nearest neighbours of a query |
| Recall@K | Fraction of the true top-K neighbours returned by approximate search |
| Vamana | Graph construction algorithm from DiskANN: greedy search + RobustPrune with α |
| RobustPrune | Neighbour selection that drops candidates "covered" by closer selected neighbours |
| α (alpha) | Pruning slack; larger keeps more long edges |
| r | Maximum out-degree of a node |
| `l_build` | Beam width used while inserting (Vamana's L during construction) |
| `ef_search` | Beam width (result-list size) during a query |
| Medoid / entry point | Node where every search starts |
| Beam search | Best-first graph search keeping the `ef` best candidates |
| Visited / expanded node | Distance computed / neighbour list read |
| Upsert | Insert or update by key |
| Internal id | Dense `u32` slot index; external id = client string |
| mmap | Memory-mapped file: file contents accessed as memory |
| msync / fsync | Flush mapped / file data to stable storage |
| `O_DIRECT` | Open flag that bypasses the kernel page cache; transfers must be aligned |
| io_uring | Linux interface for submitting many I/O requests through shared rings |

## 23. References

1. S. J. Subramanya, F. Devvrit, R. Kadekodi, R. Krishnaswamy, H. V. Simhadri. *DiskANN: Fast Accurate Billion-point Nearest Neighbor Search on a Single Node.* NeurIPS 2019.
2. A. Singh, S. J. Subramanya, R. Krishnaswamy, H. V. Simhadri. *FreshDiskANN: A Fast and Accurate Graph-Based ANN Index for Streaming Similarity Search.* arXiv:2105.09613, 2021.
3. Y. A. Malkov, D. A. Yashunin. *Efficient and Robust Approximate Nearest Neighbor Search Using Hierarchical Navigable Small World Graphs.* IEEE TPAMI, 2018.
4. G. L. Steele Jr., D. Lea, C. H. Flood. *Fast Splittable Pseudorandom Number Generators* (SplitMix64). OOPSLA 2014.
5. Rust documentation: <https://doc.rust-lang.org> · tracing: <https://docs.rs/tracing> · memmap2: <https://docs.rs/memmap2> · io-uring: <https://docs.rs/io-uring>.
6. RiskANN source: <https://github.com/RiskANN/RiskANN>.

## 24. License

MIT. See [`LICENSE`](LICENSE).
