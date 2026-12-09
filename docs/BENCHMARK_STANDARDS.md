# Standard ANN benchmarks: metrics and datasets

Research notes for comparing RiskANN with published disk-based ANN work.
Collected 2026-12-09 from primary sources (benchmark repositories, official
pages, papers). File sizes come from HTTP HEAD requests; formats, norms and
prefix ground truth were checked with range reads of a few KB per file.
Anything not checked that way is marked *unverified*. Re-check a URL before
relying on it.

## 1. What standard benchmarks report

| Metric | Definition | Reported by | How measured |
|---|---|---|---|
| Recall@10 (10-recall@10) | \|top-10 returned ∩ true top-10\| / 10, mean over queries | big-ann T1/T2 ('21), '23 tracks, Starling, PipeANN, SPANN | big-ann widens the GT set for distances within 1e-6 of the k-th (ties count as hits; not applied to BIGANN in the T2 table); DiskANN code: exact-equality ties; ann-benchmarks: distance ≤ d_k + 1e-3 |
| 1-recall@1, 5-recall@5 | Same with k = 1 or 5 | DiskANN ('19), FreshDiskANN | — |
| Recall at ≥ X QPS | Best recall on the Pareto frontier at ≥ X QPS | big-ann '21 (T2: 1500 QPS on 8 vCPU / 64 GB) | All queries at once, all threads, best of 5 runs |
| QPS at recall ≥ 0.9 | Highest QPS with Recall@10 ≥ 0.9 | big-ann '23 (filter, OOD, sparse; 8 vCPU / 16 GiB), PipeANN | Same batch protocol |
| QPS | nq / wall time of the whole query batch | big-ann, DiskANN code, Starling (8 threads), PipeANN (all cores) | One query per thread; ann-benchmarks instead uses 1 / mean single-query time on 1 CPU |
| Mean latency | Mean per-query time | DiskANN, Starling, SPANN, FreshDiskANN, big-ann `mean_latency` | In the multi-threaded run (DiskANN, Starling) or on 1 thread (PipeANN) |
| Tail latency | p99.9 (DiskANN code, big-ann `latency_999`), p99 (FreshDiskANN, VectorDBBench), p50–p99.9 (ann-benchmarks) | as listed | Per-query timers |
| Mean I/Os per query | 4 KB disk reads per query, cache hits excluded | big-ann `mean_ssd_ios`, DiskANN, Starling, PipeANN | Counted in the search code |
| Hops | Rounds of disk reads on the critical path | DiskANN (`n_hops`) | At a stated beam width W (2/4/8) |
| Distance computations | Per query | big-ann, ann-benchmarks | Counted |
| Build time | Wall clock | all | big-ann '21: ≤ 4 days on 64 vCPU; '23: ≤ 12 h |
| Index memory | RSS growth while loading the index (kB), not disk size | big-ann `indexsize`, ann-benchmarks | Papers also give RAM budget and on-disk size separately |
| Streaming recall | Mean Recall@10 over all search steps of a runbook | big-ann '23 streaming (MS Turing 30M, 8 GB DRAM, 1 h) | — |

Minimum for a single-node disk benchmark, as these sources practise it:
hardware and I/O path (`O_DIRECT`, io_uring, cache bypass, cold or warm);
a recall–QPS curve over the search parameter; QPS and latency (mean and
p99.9) at Recall@10 = 0.9 and 0.95 with the tie rule stated; mean disk I/Os
and hops per query with the beam width; build time, peak RAM and on-disk
size.

Reference points (big-ann '21 T2, Recall@10 at ≥ 1500 QPS, public queries,
DiskANN baseline R = L = 100, beam width 4, 16 threads): BIGANN-1B 0.949,
DEEP-1B 0.937, SPACEV-1B 0.901, Turing-1B 0.936. A DiskANN-variant entry on
BIGANN-1B: 1564 QPS, 62.3 mean SSD I/Os, 5069 µs mean latency, recall 0.949.

Sources: [NeurIPS'21 results, arXiv 2205.03763](https://arxiv.org/abs/2205.03763) ·
[big-ann-benchmarks.com/neurips21](https://big-ann-benchmarks.com/neurips21.html) ·
[big-ann-benchmarks repo](https://github.com/harsha-simhadri/big-ann-benchmarks)
(`benchmark/plotting/metrics.py`, `benchmark/datasets.py`, `neurips23/`) ·
[NeurIPS'23 results, arXiv 2409.17424](https://arxiv.org/abs/2409.17424) ·
[DiskANN `search_disk_index.cpp`](https://github.com/microsoft/DiskANN/blob/cpp_main/apps/search_disk_index.cpp) ·
[FreshDiskANN, arXiv 2105.09613](https://arxiv.org/abs/2105.09613) ·
[SPANN, arXiv 2111.08566](https://arxiv.org/abs/2111.08566) ·
[Starling, arXiv 2401.02116](https://arxiv.org/abs/2401.02116) ·
[PipeANN, OSDI'25](https://www.usenix.org/conference/osdi25/presentation/guo) ·
[ann-benchmarks](https://github.com/erikbern/ann-benchmarks) ·
[VectorDBBench](https://github.com/zilliztech/VectorDBBench).

## 2. File formats (verified)

- `.u8bin` / `.i8bin` / `.fbin`: `u32 n, u32 d`, then n·d row-major values
  (u8 / i8 / f32). File size is exactly 8 + n·d·itemsize. A 1B file's header
  says 1B: a reader of the first N vectors must be told N.
- Ground truth (big-ann): `u32 nq, u32 k`, nq·k ids (u32), then nq·k `f32`
  distances. k = 100 in every file checked. **Distances are squared L2**
  (recomputed for 3 neighbours of query 0 in 12 files).
- Prefix GT (`GT_10M/...`, `GT_100M/...`, `*-gt-1M`) is for the **first N**
  base vectors (all ids < N; distances match vectors read from the 1B file).
- `.bvecs` / `.fvecs` / `.ivecs` (TEXMEX): per vector an `i32` dimension, then
  the values.
- Deep and Turing vectors are unit-norm (L2 and cosine rank the same).

## 3. Datasets

Sizes: f32 in RiskANN = N·d·4; graph = N·128 (R = 32); disk = f32 + graph
+ downloaded source. 16 GiB = 17.18 GB.

| Dataset | Type, dim, metric | Queries | Published GT (first N) | Licence (as stated) | 100M (or noted) f32 / disk |
|---|---|---|---|---|---|
| BIGANN (SIFT1B) | u8, 128, L2 | 10K | 10M, 100M, 1B (no 1M; TEXMEX tarball claims 1M…1B with k = 1000, *unverified*) | CC0 | 51.2 / 76.8 GB |
| Yandex Deep1B | f32, 96, L2 | 10K | 10M, 100M, 1B | CC BY 4.0 | 38.4 / 89.6 GB |
| MS Turing-ANNS | f32, 100, L2 | 100K | 1M, 10M, 100M, 1B | non-commercial research only | 40 / 92.8 GB |
| MS SPACEV1B | i8, 100, L2 | 29,316 | 1M, 10M, 100M, 1B | O-UDA v1.0 | 40 / 62.8 GB |
| DINO-10B (DINOv3 patches) | u8, 1024, L2 | 100K (`.bvecs`) | 100K … 2B, checked 1M/5M/10M/20M | CC BY-NC 4.0 | 5M: 20.5 / 26.3 GB; 10M: 41 / 52.5 GB |
| Caselaw (OpenAI 3-small) | f32, 1536, unit norm | 89,812 | 100K, 1M, full 7.4M | CDLA-Permissive-2.0 | 7.4M: 45.6 / 92.6 GB |
| VectorDBBench Cohere-10M | f32, 768, cosine (not normalised) | 1,000 | full 10M; separate 1M set | not stated | 30.7 / ~63 GB (parquet size estimated) |
| ann-benchmarks SIFT1M, GIST1M, GloVe, … | HDF5 with GT | — | full set | various | validation only |

Not usable with L2/cosine without recomputing GT: Text2Image-1B, Wikipedia-
Cohere-35M and MSMARCO-WebSearch (inner product on non-normalised vectors).
`DEEP/base.10M.fbin` is not a prefix of `base.1B.fbin`; do not pair it with
`deep-10M` GT. SIFT and SPACEV distances are integers (ties are common);
SPACEV contains exact duplicates.

### URLs (HEAD 200, or 206 for range reads)

BIGANN:
- https://dl.fbaipublicfiles.com/billion-scale-ann-benchmarks/bigann/base.1B.u8bin
- https://dl.fbaipublicfiles.com/billion-scale-ann-benchmarks/bigann/query.public.10K.u8bin
- https://dl.fbaipublicfiles.com/billion-scale-ann-benchmarks/GT_10M/bigann-10M
- https://dl.fbaipublicfiles.com/billion-scale-ann-benchmarks/GT_100M/bigann-100M

Deep1B:
- https://storage.yandexcloud.net/yandex-research/ann-datasets/DEEP/base.1B.fbin
- https://storage.yandexcloud.net/yandex-research/ann-datasets/DEEP/query.public.10K.fbin
- https://dl.fbaipublicfiles.com/billion-scale-ann-benchmarks/GT_10M/deep-10M
- https://dl.fbaipublicfiles.com/billion-scale-ann-benchmarks/GT_100M/deep-100M

MS Turing (base `https://comp21storage.z5.web.core.windows.net/comp21/MSFT-TURING-ANNS/`):
`base1b.fbin`, `query100K.fbin`, `msturing-gt-1M`, `msturing-gt-10M`,
`msturing-gt-100M`; terms: https://big-ann-benchmarks.com/MSFT-Turing-ANNS-terms.txt

MS SPACEV (base `https://comp21storage.z5.web.core.windows.net/comp21/spacev1b/`):
`spacev1b_base.i8bin`, `spacev100m_base.i8bin` (exactly the first 100M),
`query.i8bin`, `msspacev-gt-1M`, `msspacev-gt-10M`, `msspacev-gt-100M`;
licence: https://github.com/microsoft/SPTAG/blob/master/datasets/SPACEV1B/LICENSE

DINO-10B (base `http://dl.fbaipublicfiles.com/large_objects/dino_vitl_10B/`):
`dino_vitl_1B_base.u8bin`, `queries_clean.bvecs`,
`gts_bin/gts_dino_patch_{N}_k100.bin`; doc:
https://github.com/harsha-simhadri/big-ann-benchmarks/blob/main/dataset_preparation/dino10b_dataset.md

Caselaw (base `https://comp21storage.z5.web.core.windows.net/caselaw/single_vector/`):
`caselaw_base_embeddings.bin`, `caselaw_query_embeddings.bin`,
`caselaw_gt.bin`, `caselaw_gt_1M.bin`

VectorDBBench (base `https://assets.zilliz.com/benchmark/`):
`cohere_large_10m/{train-NN-of-10,test,neighbors}.parquet`, `cohere_medium_1m/…`

ann-benchmarks: `http://ann-benchmarks.com/<name>.hdf5`, e.g.
`sift-128-euclidean.hdf5` (525 MB), `gist-960-euclidean.hdf5` (3.84 GB).
