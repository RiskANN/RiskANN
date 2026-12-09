//! RiskANN benchmark and Recall@K harness.
//!
//! ```text
//! riskann-bench run   [options]            one configuration + ef_search sweep
//! riskann-bench suite [--profile quick|standard|full] [--out DIR]
//! riskann-bench gen-jsonl --n N --dim D --out FILE [--seed S] [--distribution D]
//! ```
//!
//! Everything is generated from fixed seeds, so a run is reproducible on the
//! same machine and build. Numbers from different machines, build profiles,
//! dimensions or data distributions are not directly comparable.
//!
//! Measurement notes (also written into every result file):
//! * Latency is measured around `Collection::search` / `exact_search`
//!   (engine level: validation, read lock, traversal, result assembly). It
//!   excludes HTTP and JSON.
//! * Warm-up: every query is run `--warmup` times (default 1) per `ef_search`
//!   before the measured pass, so results reflect a warm page cache.
//! * `qps_single` = measured queries / total measured latency on one thread.
//!   `qps_concurrent` (only with `--threads > 1`) = queries / wall time with
//!   that many threads sharing one collection.
//! * Recall@K = |ANN top-K ∩ exact top-K| / min(K, n), averaged over queries.
//! * `peak_rss_kb` is the process high-water mark (Linux `VmHWM`); it
//!   includes the query vectors, the engine's id maps, touched mmap pages
//!   and the storage backend's page cache, but not the base vectors (see
//!   below).
//! * I/O (`io` in the result file, see `iostat.rs`): per phase (build,
//!   exact baseline, each measured `ef_search` pass, reload, cold search)
//!   device bytes and syscalls from `/proc/self/io`, CPU utilisation, and
//!   the storage page-cache counters (hit ratio, page reads, prefetch batch
//!   size, time waiting on I/O). "Cold search" runs every query once right
//!   after reopening the collection: with a direct-io backend the cache
//!   starts empty; buffered/mmap still see the kernel page cache.
//! * Base vectors are generated one at a time while the build reads them;
//!   only the queries are kept in memory. With a direct-io backend and
//!   `--cache-mb`, a run can therefore use a dataset larger than RAM (put
//!   `--work-dir` on a disk with room for it). Ground truth is computed by
//!   `exact_search`, which scans the stored vectors once per query.
//!   A generator thread runs ahead of ingestion, so build time includes
//!   generation only where the build waits for it (it used to include
//!   copying every vector into an ingestion record instead).

#[path = "riskann_bench/iostat.rs"]
mod iostat;

use engine::DistanceMetric;
use engine::collection::{Collection, CollectionConfig, QueryOptions, default_l_build};
use engine::dataset::{self, DatasetSpec, Distribution};
use engine::ingest::{IngestOptions, IngestProgress, IngestRecord, SourceItem};
use engine::limits::DEFAULT_ENTRY_POINTS;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

type BoxError = Box<dyn std::error::Error>;

const USAGE: &str = "\
usage:
  riskann-bench run [--n 10000] [--dim 64] [--metric l2|cosine] [--distribution clustered|gaussian|uniform|clustered:N]
                    [--seed 42] [--queries 200] [--k 10] [--ef 16,32,64,128,256] [--r 32] [--alpha 1.2]
                    [--l-build 64] [--entry-points 64] [--build-mode bulk|incremental] [--threads 1] [--warmup 1]
                    [--out bench_results] [--work-dir DIR] [--label NAME]
                    [--cache-mb MiB] [--uring-queue-depth N] [--cold-ef 64] [--build-threads 0]
  riskann-bench suite [--profile quick|standard|full] [--out bench_results] [--threads 1]
                      [--cache-mb MiB] [--uring-queue-depth N] [--cold-ef 64] [--build-threads 0]
  riskann-bench gen-jsonl --n N --dim D --out FILE [--seed 42] [--distribution clustered] [--id-prefix v]";

struct Args {
    values: HashMap<String, String>,
}

impl Args {
    fn parse(raw: &[String]) -> Result<Self, BoxError> {
        let mut values = HashMap::new();
        let mut i = 0;
        while i < raw.len() {
            let key = raw[i]
                .strip_prefix("--")
                .ok_or_else(|| format!("unexpected argument '{}'", raw[i]))?;
            let value = raw
                .get(i + 1)
                .ok_or_else(|| format!("missing value for --{key}"))?;
            values.insert(key.to_string(), value.clone());
            i += 2;
        }
        Ok(Self { values })
    }

    fn check_known(&self, known: &[&str]) -> Result<(), BoxError> {
        for k in self.values.keys() {
            if !known.contains(&k.as_str()) {
                return Err(format!("unknown option --{k}").into());
            }
        }
        Ok(())
    }

    fn get<T: std::str::FromStr>(&self, key: &str, default: T) -> Result<T, BoxError> {
        match self.values.get(key) {
            None => Ok(default),
            Some(v) => v
                .parse()
                .map_err(|_| format!("invalid value '{v}' for --{key}").into()),
        }
    }

    fn get_str(&self, key: &str, default: &str) -> String {
        self.values
            .get(key)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    }
}

#[derive(Debug, Clone)]
struct RunConfig {
    label: String,
    n: usize,
    dim: usize,
    metric: DistanceMetric,
    distribution: Distribution,
    seed: u64,
    queries: usize,
    k: usize,
    efs: Vec<usize>,
    r: usize,
    alpha: f32,
    l_build: usize,
    entry_points: usize,
    incremental: bool,
    threads: usize,
    warmup: usize,
    out: PathBuf,
    work_dir: PathBuf,
    /// Storage page-cache budget (sets `RISKANN_CACHE_MB`).
    cache_mb: Option<usize>,
    /// io_uring queue depth and batch size (sets `RISKANN_URING_*`).
    uring_queue_depth: Option<usize>,
    /// `ef_search` of the cold-cache pass after reopening.
    cold_ef: usize,
    /// Bulk-build threads (resolved: 0 on the command line = all cores).
    build_threads: usize,
}

const RUN_KEYS: &[&str] = &[
    "n",
    "dim",
    "metric",
    "distribution",
    "seed",
    "queries",
    "k",
    "ef",
    "r",
    "alpha",
    "l-build",
    "entry-points",
    "build-mode",
    "threads",
    "warmup",
    "out",
    "work-dir",
    "label",
    "cache-mb",
    "uring-queue-depth",
    "cold-ef",
    "build-threads",
];

impl RunConfig {
    fn from_args(a: &Args) -> Result<Self, BoxError> {
        a.check_known(RUN_KEYS)?;
        let n: usize = a.get("n", 10_000)?;
        let dim: usize = a.get("dim", 64)?;
        let metric = DistanceMetric::parse(&a.get_str("metric", "l2"))
            .ok_or("--metric must be l2 or cosine")?;
        let distribution = Distribution::parse(&a.get_str("distribution", "clustered"))
            .ok_or("--distribution must be uniform, gaussian, clustered or clustered:N")?;
        let r: usize = a.get("r", 32)?;
        let efs: Vec<usize> = a
            .get_str("ef", "16,32,64,128,256")
            .split(',')
            .map(|s| s.trim().parse::<usize>())
            .collect::<Result<_, _>>()
            .map_err(|_| "--ef must be a comma-separated list of integers")?;
        let build_mode = a.get_str("build-mode", "bulk");
        let incremental = match build_mode.as_str() {
            "bulk" => false,
            "incremental" => true,
            _ => return Err("--build-mode must be bulk or incremental".into()),
        };
        let seed: u64 = a.get("seed", 42)?;
        let entry_points: usize = a.get("entry-points", DEFAULT_ENTRY_POINTS)?;
        let label = a.get_str(
            "label",
            &format!(
                "n{n}_d{dim}_{}_{}_r{r}_e{entry_points}_{}",
                metric.name().to_lowercase(),
                distribution.to_string().replace(':', "-"),
                build_mode
            ),
        );
        let work_dir = match a.values.get("work-dir") {
            Some(p) => PathBuf::from(p),
            None => std::env::temp_dir().join(format!("riskann-bench-{}", std::process::id())),
        };
        let cfg = RunConfig {
            label,
            n,
            dim,
            metric,
            distribution,
            seed,
            queries: a.get("queries", 200)?,
            k: a.get("k", 10)?,
            efs,
            r,
            alpha: a.get("alpha", 1.2f32)?,
            l_build: a.get("l-build", default_l_build(r))?,
            entry_points,
            incremental,
            threads: a.get("threads", 1usize)?.max(1),
            warmup: a.get("warmup", 1)?,
            out: PathBuf::from(a.get_str("out", "bench_results")),
            work_dir,
            cache_mb: a.values.get("cache-mb").map(|v| v.parse()).transpose().map_err(|_| "--cache-mb must be an integer")?,
            uring_queue_depth: a
                .values
                .get("uring-queue-depth")
                .map(|v| v.parse())
                .transpose()
                .map_err(|_| "--uring-queue-depth must be an integer")?,
            cold_ef: 0,
            build_threads: engine::collection::resolve_build_threads(a.get("build-threads", 0usize)?),
        };
        let mut cfg = cfg;
        cfg.cold_ef = a.get("cold-ef", cfg.k.max(64))?;
        if cfg.n == 0 || cfg.queries == 0 || cfg.k == 0 {
            return Err("--n, --queries and --k must be positive".into());
        }
        if cfg.cold_ef < cfg.k {
            return Err("--cold-ef must be >= --k".into());
        }
        if cfg.cache_mb == Some(0) || cfg.uring_queue_depth == Some(0) {
            return Err("--cache-mb and --uring-queue-depth must be positive".into());
        }
        Ok(cfg)
    }
}

fn percentile(sorted_us: &[f64], p: f64) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    // Nearest-rank method.
    let rank = ((p / 100.0) * sorted_us.len() as f64).ceil() as usize;
    sorted_us[rank.clamp(1, sorted_us.len()) - 1]
}

struct LatencySummary {
    p50: f64,
    p95: f64,
    p99: f64,
    mean: f64,
    qps: f64,
}

fn summarize(mut us: Vec<f64>) -> LatencySummary {
    us.sort_by(|a, b| a.total_cmp(b));
    let total: f64 = us.iter().sum();
    LatencySummary {
        p50: percentile(&us, 50.0),
        p95: percentile(&us, 95.0),
        p99: percentile(&us, 99.0),
        mean: if us.is_empty() {
            0.0
        } else {
            total / us.len() as f64
        },
        qps: if total > 0.0 {
            us.len() as f64 / (total / 1e6)
        } else {
            0.0
        },
    }
}

fn micros(d: Duration) -> f64 {
    d.as_secs_f64() * 1e6
}

fn machine_info() -> Value {
    let cpu = std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("model name"))
                .and_then(|l| l.split(':').nth(1))
                .map(|m| m.trim().to_string())
        })
        .unwrap_or_else(|| "unknown".into());
    let mem_total_kb = read_status_kb("/proc/meminfo", "MemTotal:");
    json!({
        "cpu_model": cpu,
        "logical_cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
        "mem_total_kb": mem_total_kb,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "build_profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "riskann_version": env!("CARGO_PKG_VERSION"),
    })
}

fn read_status_kb(file: &str, key: &str) -> Option<u64> {
    let text = std::fs::read_to_string(file).ok()?;
    let line = text.lines().find(|l| l.starts_with(key))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

fn dir_size(p: &Path) -> u64 {
    std::fs::read_dir(p)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

/// Base vectors a generator thread may produce ahead of ingestion.
const GENERATE_AHEAD: usize = 1024;

/// Ingestion source for base vectors `skip..`. A separate thread generates
/// them at most [`GENERATE_AHEAD`] vectors ahead of the build, so the bench
/// never holds the base set in memory and generation (single-threaded,
/// ~4 s per million 128-d clustered vectors) overlaps loading.
fn base_source(spec: &DatasetSpec, skip: usize) -> impl Iterator<Item = SourceItem> + use<> {
    let (tx, rx) = std::sync::mpsc::sync_channel(GENERATE_AHEAD);
    let spec = *spec;
    std::thread::spawn(move || {
        for (i, vector) in dataset::base_vectors(&spec).enumerate().skip(skip) {
            let item = SourceItem::Record {
                line: (i - skip) as u64 + 1,
                record: IngestRecord {
                    id: format!("v{i}"),
                    vector,
                },
            };
            if tx.send(item).is_err() {
                break; // ingestion stopped early and dropped the receiver
            }
        }
    });
    rx.into_iter()
}

fn run(cfg: &RunConfig, machine: &Value) -> Result<Vec<Value>, BoxError> {
    if cfg!(debug_assertions) {
        eprintln!("warning: debug build; use `cargo run --release` for meaningful numbers");
    }
    check_csv_header(&cfg.out)?;
    // SAFETY: the storage backend reads these when the collection is
    // created/opened below. No other thread exists at this point (search
    // threads of earlier runs have been joined), so nothing reads the
    // environment concurrently.
    unsafe {
        if let Some(mb) = cfg.cache_mb {
            std::env::set_var("RISKANN_CACHE_MB", mb.to_string());
        }
        if let Some(qd) = cfg.uring_queue_depth {
            std::env::set_var("RISKANN_URING_QUEUE_DEPTH", qd.to_string());
            std::env::set_var("RISKANN_URING_BATCH_SIZE", qd.to_string());
        }
    }
    let spec = DatasetSpec {
        n: cfg.n,
        dim: cfg.dim,
        seed: cfg.seed,
        distribution: cfg.distribution,
    };
    let queries: Vec<Vec<f32>> = dataset::query_vectors(&spec, cfg.queries).collect();

    let coll_dir = cfg.work_dir.join(&cfg.label);
    if coll_dir.exists() {
        std::fs::remove_dir_all(&coll_dir)?;
    }
    std::fs::create_dir_all(&cfg.work_dir)?;
    let storage = iostat::storage_context(&cfg.work_dir);
    let config = CollectionConfig {
        dim: cfg.dim,
        metric: cfg.metric,
        r: cfg.r,
        alpha: cfg.alpha,
        l_build: Some(cfg.l_build),
        entry_points: Some(cfg.entry_points),
    };
    let initial_capacity = u32::try_from(cfg.n).map_err(|_| "--n too large")?;

    // ---- build ----
    eprintln!(
        "[{}] building index ({})",
        cfg.label,
        if cfg.incremental {
            "incremental"
        } else {
            "bulk"
        }
    );
    let build_start = Instant::now();
    let build_snap = iostat::Snapshot::take(None);
    let collection = Collection::create(coll_dir.clone(), "bench", config, initial_capacity)?;
    let summary = if cfg.incremental {
        let first = dataset::base_vectors(&spec).next().ok_or("--n must be positive")?;
        collection.upsert("v0", &first)?;
        collection.ingest(
            base_source(&spec, 1),
            &IngestOptions { build_threads: cfg.build_threads, ..IngestOptions::default() },
            &IngestProgress::default(),
        )
    } else {
        collection.ingest(
            base_source(&spec, 0),
            &IngestOptions { build_threads: cfg.build_threads, ..IngestOptions::default() },
            &IngestProgress::default(),
        )
    };
    let build_secs = build_start.elapsed().as_secs_f64();
    let build_io = iostat::delta(&build_snap, &iostat::Snapshot::take(Some(&collection)), cfg.n as u64);
    if let Some(e) = &summary.error {
        return Err(format!("build failed: {e}").into());
    }
    collection.verify_graph()?;
    let n_live = collection.len()? as usize;
    let mut degree_sum = 0usize;
    for id in 0..n_live as u32 {
        degree_sum += collection.neighbors(id)?.len();
    }
    let avg_degree = degree_sum as f64 / n_live.max(1) as f64;
    eprintln!(
        "[{}] built in {:.2}s, avg degree {:.1}",
        cfg.label, build_secs, avg_degree
    );
    eprintln!("[{}] build I/O: {}", cfg.label, build_io.summary("insert"));

    // ---- exact baseline / ground truth ----
    let mut truth: Vec<HashSet<u32>> = Vec::with_capacity(cfg.queries);
    let mut exact_us = Vec::with_capacity(cfg.queries);
    let exact_snap = iostat::Snapshot::take(Some(&collection));
    for q in &queries {
        let t = Instant::now();
        let r = collection.exact_search(q, cfg.k, false)?;
        exact_us.push(micros(t.elapsed()));
        truth.push(r.hits.iter().map(|h| h.internal_id).collect());
    }
    let exact = summarize(exact_us);
    let exact_io = iostat::delta(&exact_snap, &iostat::Snapshot::take(Some(&collection)), cfg.queries as u64);
    let denom = cfg.k.min(n_live).max(1) as f64;

    // ---- ANN sweep ----
    let collection = Arc::new(collection);
    let mut rows = Vec::new();
    let mut sweep = Vec::new();
    for &ef in &cfg.efs {
        if ef < cfg.k {
            eprintln!("[{}] skipping ef_search={ef} < k={}", cfg.label, cfg.k);
            continue;
        }
        let opts = QueryOptions::new(cfg.k, Some(ef));
        for _ in 0..cfg.warmup {
            for q in &queries {
                collection.search(q, &opts)?;
            }
        }
        let mut lat = Vec::with_capacity(cfg.queries);
        let (mut recall_sum, mut visited, mut expanded, mut dists) =
            (0.0f64, 0usize, 0usize, 0usize);
        let pass_snap = iostat::Snapshot::take(Some(&collection));
        for (q, t_set) in queries.iter().zip(&truth) {
            let t = Instant::now();
            let r = collection.search(q, &opts)?;
            lat.push(micros(t.elapsed()));
            let hit = r
                .hits
                .iter()
                .filter(|h| t_set.contains(&h.internal_id))
                .count();
            recall_sum += hit as f64 / denom;
            visited += r.stats.visited_nodes;
            expanded += r.stats.expanded_nodes;
            dists += r.stats.distance_computations;
        }
        let pass_io = iostat::delta(&pass_snap, &iostat::Snapshot::take(Some(&collection)), cfg.queries as u64);
        let nq = cfg.queries as f64;
        let s = summarize(lat);
        let qps_concurrent = if cfg.threads > 1 {
            Some(concurrent_qps(
                &collection,
                &queries,
                opts,
                cfg.threads,
            )?)
        } else {
            None
        };
        let recall = recall_sum / nq;
        eprintln!(
            "[{}] ef={ef:<4} recall@{}={recall:.4} p50={:.1}us p99={:.1}us",
            cfg.label, cfg.k, s.p50, s.p99
        );
        sweep.push(json!({
            "ef_search": ef,
            "recall_at_k": recall,
            "latency_us": {"p50": s.p50, "p95": s.p95, "p99": s.p99, "mean": s.mean},
            "qps_single_thread": s.qps,
            "qps_concurrent": qps_concurrent,
            "avg_visited_nodes": visited as f64 / nq,
            "avg_expanded_nodes": expanded as f64 / nq,
            "avg_distance_computations": dists as f64 / nq,
            "io": pass_io.to_json(),
        }));
        rows.push(SweepRow {
            ef,
            recall,
            latency: s,
            qps_concurrent,
            visited: visited as f64 / nq,
            distance_computations: dists as f64 / nq,
            io: pass_io,
        });
    }

    // ---- storage, reload, memory ----
    let disk_bytes = dir_size(&coll_dir);
    let probe: Vec<Vec<u32>> = queries
        .iter()
        .take(10)
        .map(|q| {
            collection
                .search(q, &QueryOptions::new(cfg.k, Some(cfg.k.max(64))))
                .map(|r| r.hits.iter().map(|h| h.internal_id).collect())
        })
        .collect::<Result<_, _>>()?;
    drop(collection);
    let reload_start = Instant::now();
    let reload_snap = iostat::Snapshot::take(None);
    let reopened = Collection::open(coll_dir.clone())?;
    let reload_ms = reload_start.elapsed().as_secs_f64() * 1e3;
    let reload_io = iostat::delta(&reload_snap, &iostat::Snapshot::take(Some(&reopened)), cfg.n as u64);

    // ---- cold search: first pass after reopening ----
    let cold_opts = QueryOptions::new(cfg.k, Some(cfg.cold_ef));
    let cold_snap = iostat::Snapshot::take(Some(&reopened));
    let mut cold_us = Vec::with_capacity(cfg.queries);
    for q in &queries {
        let t = Instant::now();
        reopened.search(q, &cold_opts)?;
        cold_us.push(micros(t.elapsed()));
    }
    let cold_io = iostat::delta(&cold_snap, &iostat::Snapshot::take(Some(&reopened)), cfg.queries as u64);
    let cold = summarize(cold_us);
    eprintln!(
        "[{}] cold search ef={}: p50={:.1}us p99={:.1}us | {}",
        cfg.label, cfg.cold_ef, cold.p50, cold.p99, cold_io.summary("query")
    );
    let mut reload_consistent = true;
    for (q, want) in queries.iter().take(10).zip(&probe) {
        let got: Vec<u32> = reopened
            .search(q, &QueryOptions::new(cfg.k, Some(cfg.k.max(64))))?
            .hits
            .iter()
            .map(|h| h.internal_id)
            .collect();
        reload_consistent &= &got == want;
    }
    drop(reopened);
    let peak_rss_kb = read_status_kb("/proc/self/status", "VmHWM:");
    std::fs::remove_dir_all(coll_dir).ok();

    let result = json!({
        "label": cfg.label,
        "machine": machine,
        "dataset": {
            "n": cfg.n, "dim": cfg.dim, "distribution": cfg.distribution.to_string(),
            "seed": cfg.seed, "queries": cfg.queries, "queries_held_out": true,
        },
        "index": {
            "metric": cfg.metric.name(), "r": cfg.r, "alpha": cfg.alpha, "l_build": cfg.l_build, "entry_points": cfg.entry_points,
            "build_mode": if cfg.incremental { "incremental" } else { "bulk" },
        },
        "k": cfg.k,
        "warmup_passes": cfg.warmup,
        "threads": cfg.threads,
        "build_threads": cfg.build_threads,
        "build_algorithm": if cfg.incremental { "incremental (sequential)" } else if cfg.build_threads > 1 { "batch-parallel" } else { "sequential" },
        "build_secs": build_secs,
        "avg_out_degree": avg_degree,
        "exact_baseline": {"latency_us": {"p50": exact.p50, "p95": exact.p95, "p99": exact.p99, "mean": exact.mean}, "qps_single_thread": exact.qps},
        "sweep": sweep,
        "disk_bytes": disk_bytes,
        "reload_ms": reload_ms,
        "reload_results_identical": reload_consistent,
        "peak_rss_kb": peak_rss_kb,
        "io": {
            "storage": storage,
            "cache_config": build_io.cache.as_ref().map(iostat::cache_config_json),
            "build": build_io.to_json(),
            "exact_baseline": exact_io.to_json(),
            "reload": reload_io.to_json(),
            "cold_search": {
                "ef_search": cfg.cold_ef,
                "latency_us": {"p50": cold.p50, "p95": cold.p95, "p99": cold.p99, "mean": cold.mean},
                "io": cold_io.to_json(),
            },
        },
        "notes": "Latency measured around engine search calls (no HTTP). Recall@K = |ANN ∩ exact| / min(K, n). Per-ef I/O covers the measured pass only (after warm-up). See iostat.rs for I/O counter definitions.",
    });

    std::fs::create_dir_all(&cfg.out)?;
    let json_path = cfg.out.join(format!("{}.json", cfg.label));
    std::fs::write(&json_path, serde_json::to_string_pretty(&result)?)?;
    let report = RunReport {
        build_secs,
        exact: &exact,
        disk_bytes,
        reload_ms,
        reload_consistent,
        peak_rss_kb,
        rows: &rows,
        build_io: &build_io,
        exact_io: &exact_io,
        reload_io: &reload_io,
        cold: &cold,
        cold_io: &cold_io,
    };
    append_csv(cfg, machine, &report)?;
    print_table(cfg, &report);
    eprintln!("[{}] wrote {}", cfg.label, json_path.display());
    Ok(vec![result])
}

fn concurrent_qps(
    collection: &Arc<Collection>,
    queries: &[Vec<f32>],
    opts: QueryOptions,
    threads: usize,
) -> Result<f64, BoxError> {
    // Each thread runs the full query set once.
    let start = Instant::now();
    let outcome: Result<(), String> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let c = Arc::clone(collection);
                s.spawn(move || -> Result<(), String> {
                    for q in queries {
                        c.search(q, &opts).map_err(|e| e.to_string())?;
                    }
                    Ok(())
                })
            })
            .collect();
        for h in handles {
            h.join()
                .map_err(|_| "benchmark thread panicked".to_string())??;
        }
        Ok(())
    });
    outcome?;
    let secs = start.elapsed().as_secs_f64();
    Ok((threads * queries.len()) as f64 / secs.max(1e-9))
}

struct SweepRow {
    ef: usize,
    recall: f64,
    latency: LatencySummary,
    qps_concurrent: Option<f64>,
    visited: f64,
    distance_computations: f64,
    io: iostat::PhaseIo,
}

struct RunReport<'a> {
    build_secs: f64,
    exact: &'a LatencySummary,
    disk_bytes: u64,
    reload_ms: f64,
    reload_consistent: bool,
    peak_rss_kb: Option<u64>,
    rows: &'a [SweepRow],
    build_io: &'a iostat::PhaseIo,
    exact_io: &'a iostat::PhaseIo,
    reload_io: &'a iostat::PhaseIo,
    cold: &'a LatencySummary,
    cold_io: &'a iostat::PhaseIo,
}

const CSV_HEADER: &str = "label,backend,fs_type,cache_mib,n,dim,metric,distribution,r,alpha,l_build,build_mode,k,\
ef_search,queries,threads,build_threads,build_secs,build_cpu_util,build_dev_read_mib,build_dev_write_mib,\
build_page_reads_per_insert,build_hit_ratio,build_io_wait_frac,recall_at_k,p50_us,p95_us,p99_us,mean_us,\
qps_single,qps_concurrent,avg_visited,avg_distance_computations,search_dev_read_kib_per_query,\
search_page_reads_per_query,search_hit_ratio,cold_ef,cold_p50_us,cold_p99_us,cold_dev_read_kib_per_query,\
cold_page_reads_per_query,cold_hit_ratio,exact_p50_us,exact_qps,exact_dev_read_kib_per_query,disk_bytes,\
reload_ms,peak_rss_kb,build_profile,cpu_model";

/// Refuses to append to a `summary.csv` written in another format. Checked
/// before any work so a long run cannot fail at the end.
fn check_csv_header(out: &Path) -> Result<(), BoxError> {
    let path = out.join("summary.csv");
    let Ok(text) = std::fs::read_to_string(&path) else { return Ok(()) };
    match text.lines().next() {
        None => Ok(()),
        Some(h) if h == CSV_HEADER => Ok(()),
        Some(_) => Err(format!(
            "{} has a different column layout; move or delete it (or use --out DIR)",
            path.display()
        )
        .into()),
    }
}

fn opt(v: Option<f64>, precision: usize) -> String {
    v.map(|x| format!("{x:.precision$}")).unwrap_or_default()
}

fn append_csv(cfg: &RunConfig, machine: &Value, r: &RunReport) -> Result<(), BoxError> {
    let path = cfg.out.join("summary.csv");
    let new = !path.exists();
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    if new {
        writeln!(f, "{CSV_HEADER}")?;
    }
    let cpu = machine["cpu_model"].as_str().unwrap_or("unknown").replace(',', " ");
    let profile = machine["build_profile"].as_str().unwrap_or("unknown");
    let mib = |b: Option<u64>| opt(b.map(|b| b as f64 / 1048576.0), 2);
    let kib = |b: Option<f64>| opt(b.map(|b| b / 1024.0), 2);
    let b = r.build_io;
    let cache_mib = b.cache.map(|c| (c.capacity_pages * c.page_size) as f64 / 1048576.0);
    for row in r.rows {
        let fields: Vec<String> = vec![
            cfg.label.clone(),
            engine::collection::STORAGE_BACKEND.into(),
            iostat::filesystem_type(&cfg.work_dir),
            opt(cache_mib, 1),
            cfg.n.to_string(),
            cfg.dim.to_string(),
            cfg.metric.name().into(),
            cfg.distribution.to_string(),
            cfg.r.to_string(),
            cfg.alpha.to_string(),
            cfg.l_build.to_string(),
            if cfg.incremental { "incremental" } else { "bulk" }.into(),
            cfg.k.to_string(),
            row.ef.to_string(),
            cfg.queries.to_string(),
            cfg.threads.to_string(),
            cfg.build_threads.to_string(),
            format!("{:.4}", r.build_secs),
            opt(b.cpu_util(), 3),
            mib(b.io.map(|i| i.read_bytes)),
            mib(b.io.map(|i| i.write_bytes)),
            opt(b.page_reads_per_op(), 2),
            opt(b.hit_ratio(), 4),
            opt(b.io_wait_fraction(), 3),
            format!("{:.5}", row.recall),
            format!("{:.2}", row.latency.p50),
            format!("{:.2}", row.latency.p95),
            format!("{:.2}", row.latency.p99),
            format!("{:.2}", row.latency.mean),
            format!("{:.1}", row.latency.qps),
            opt(row.qps_concurrent, 1),
            format!("{:.1}", row.visited),
            format!("{:.1}", row.distance_computations),
            kib(row.io.dev_read_per_op()),
            opt(row.io.page_reads_per_op(), 2),
            opt(row.io.hit_ratio(), 4),
            cfg.cold_ef.to_string(),
            format!("{:.2}", r.cold.p50),
            format!("{:.2}", r.cold.p99),
            kib(r.cold_io.dev_read_per_op()),
            opt(r.cold_io.page_reads_per_op(), 2),
            opt(r.cold_io.hit_ratio(), 4),
            format!("{:.2}", r.exact.p50),
            format!("{:.1}", r.exact.qps),
            kib(r.exact_io.dev_read_per_op()),
            r.disk_bytes.to_string(),
            format!("{:.2}", r.reload_ms),
            r.peak_rss_kb.map(|k| k.to_string()).unwrap_or_default(),
            profile.into(),
            cpu.clone(),
        ];
        debug_assert_eq!(fields.len(), CSV_HEADER.split(',').count());
        writeln!(f, "{}", fields.join(","))?;
    }
    Ok(())
}

fn print_table(cfg: &RunConfig, r: &RunReport) {
    println!();
    println!(
        "### {} — n={} dim={} metric={} data={} r={} alpha={} l_build={} entry_points={} k={} queries={} backend={} build_threads={}",
        cfg.label,
        cfg.n,
        cfg.dim,
        cfg.metric.name(),
        cfg.distribution,
        cfg.r,
        cfg.alpha,
        cfg.l_build,
        cfg.entry_points,
        cfg.k,
        cfg.queries,
        engine::collection::STORAGE_BACKEND,
        cfg.build_threads,
    );
    println!(
        "build {:.2}s | disk {:.1} MiB | reload {:.1} ms (results identical: {}) | exact baseline p50 {:.1} us, {:.0} QPS",
        r.build_secs,
        r.disk_bytes as f64 / (1024.0 * 1024.0),
        r.reload_ms,
        r.reload_consistent,
        r.exact.p50,
        r.exact.qps
    );
    println!();
    println!(
        "| ef_search | Recall@{} | p50 µs | p95 µs | p99 µs | QPS (1 thread) | visited | dist. comps | dev. read/query | page reads/query | cache hit |",
        cfg.k
    );
    println!("|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for row in r.rows {
        println!(
            "| {} | {:.4} | {:.1} | {:.1} | {:.1} | {:.0} | {:.1} | {:.1} | {} | {} | {} |",
            row.ef,
            row.recall,
            row.latency.p50,
            row.latency.p95,
            row.latency.p99,
            row.latency.qps,
            row.visited,
            row.distance_computations,
            row.io.dev_read_per_op().map(iostat::bytes).unwrap_or_else(|| "n/a".into()),
            opt(row.io.page_reads_per_op(), 1),
            row.io.hit_ratio().map(|h| format!("{:.1}%", h * 100.0)).unwrap_or_else(|| "n/a".into()),
        );
    }
    println!();
    println!("I/O by phase:");
    println!("- build:        {}", r.build_io.summary("insert"));
    println!("- exact:        {}", r.exact_io.summary("query"));
    println!("- reload:       {}", r.reload_io.summary("vector"));
    println!(
        "- cold search:  ef={} p50 {:.1} us, p99 {:.1} us | {}",
        cfg.cold_ef,
        r.cold.p50,
        r.cold.p99,
        r.cold_io.summary("query")
    );
    println!();
}

fn suite(a: &Args, machine: &Value) -> Result<(), BoxError> {
    a.check_known(&["profile", "out", "threads", "work-dir", "cache-mb", "uring-queue-depth", "cold-ef", "build-threads"])?;
    let profile = a.get_str("profile", "quick");
    // (n, dim, metric, r)
    let mut plan: Vec<(usize, usize, &str, usize)> = vec![
        (1_000, 3, "l2", 16),
        (1_000, 64, "l2", 32),
        (10_000, 64, "l2", 32),
        (10_000, 64, "cosine", 32),
    ];
    let efs = match profile.as_str() {
        "quick" => "10,16,32,64,128",
        "standard" | "full" => {
            plan.push((10_000, 128, "l2", 32));
            plan.push((50_000, 128, "l2", 32));
            plan.push((50_000, 128, "cosine", 32));
            if profile == "full" {
                plan.push((100_000, 128, "l2", 32));
            }
            "10,16,32,64,128,256"
        }
        _ => return Err("--profile must be quick, standard or full".into()),
    };
    for (n, dim, metric, r) in plan {
        let mut values: HashMap<String, String> = HashMap::new();
        values.insert("n".into(), n.to_string());
        values.insert("dim".into(), dim.to_string());
        values.insert("metric".into(), metric.into());
        values.insert("r".into(), r.to_string());
        values.insert("ef".into(), efs.into());
        values.insert("queries".into(), "200".into());
        for key in ["out", "threads", "work-dir", "cache-mb", "uring-queue-depth", "cold-ef", "build-threads"] {
            if let Some(v) = a.values.get(key) {
                values.insert(key.into(), v.clone());
            }
        }
        let cfg = RunConfig::from_args(&Args { values })?;
        run(&cfg, machine)?;
    }
    Ok(())
}

fn gen_jsonl(a: &Args) -> Result<(), BoxError> {
    a.check_known(&["n", "dim", "out", "seed", "distribution", "id-prefix"])?;
    let n: usize = a.get("n", 0)?;
    let dim: usize = a.get("dim", 0)?;
    if n == 0 || dim == 0 {
        return Err("--n and --dim are required and must be positive".into());
    }
    let out = a.values.get("out").ok_or("--out is required")?;
    let distribution = Distribution::parse(&a.get_str("distribution", "clustered"))
        .ok_or("invalid --distribution")?;
    let prefix = a.get_str("id-prefix", "v");
    let spec = DatasetSpec {
        n,
        dim,
        seed: a.get("seed", 42)?,
        distribution,
    };
    // A typed struct keeps f32 formatting short (serde_json::Value would
    // widen every component to f64 and print e.g. 0.10000000149011612).
    #[derive(Serialize)]
    struct Line<'a> {
        id: String,
        vector: &'a [f32],
    }
    let mut w = BufWriter::new(File::create(out)?);
    for (i, v) in dataset::base_vectors(&spec).enumerate() {
        let line = serde_json::to_string(&Line {
            id: format!("{prefix}{i}"),
            vector: &v,
        })?;
        writeln!(w, "{line}")?;
    }
    w.flush()?;
    eprintln!("wrote {n} records of dimension {dim} to {out}");
    Ok(())
}

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = raw.split_first() else {
        eprintln!("{USAGE}");
        std::process::exit(2);
    };
    let result = Args::parse(rest).and_then(|args| {
        let machine = machine_info();
        match cmd.as_str() {
            "run" => RunConfig::from_args(&args).and_then(|cfg| run(&cfg, &machine).map(|_| ())),
            "suite" => suite(&args, &machine),
            "gen-jsonl" => gen_jsonl(&args),
            "help" | "--help" | "-h" => {
                println!("{USAGE}");
                Ok(())
            }
            other => Err(format!("unknown command '{other}'\n{USAGE}").into()),
        }
    });
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
