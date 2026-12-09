//! RiskANN benchmark and Recall@K harness.
//!
//! ```text
//! riskann-bench run   [options]            one configuration + ef_search sweep
//! riskann-bench suite [--profile quick|standard|full] [--out DIR]
//! ```
//!
//! Data is either generated from fixed seeds (reproducible on the same
//! machine and build) or read from public dataset files (`--base`,
//! `--query-file`, optional published ground truth `--gt`; see
//! `engine::datafile`). Numbers from different machines, build profiles,
//! dimensions or datasets are not directly comparable.
//!
//! `--index DIR` keeps the built collection in DIR with a description of
//! the dataset and parameters (`bench-index.json`). A later run with the
//! same `--index` reuses it instead of building, after checking that the
//! dataset and parameters match: one build can be searched with every
//! storage backend (the on-disk format is the same).
//!
//! Measurement notes (also written into every result file):
//! * Latency is measured around `Collection::search` / `exact_search`
//!   (engine level: validation, read lock, traversal, result assembly).
//! * Warm-up: every query is run `--warmup` times (default 1) per `ef_search`
//!   before the measured pass, so results reflect a warm page cache.
//! * `qps_single` = measured queries / total measured latency on one thread.
//!   `qps_concurrent` (only with `--threads > 1`) = queries / wall time when
//!   that many threads answer the query set once between them (big-ann's
//!   batch throughput; until step 13 every thread ran every query).
//! * Latency percentiles include p99.9 (`p999`, DiskANN's tail metric).
//! * Recall@K = |ANN top-K ∩ true top-K| / min(K, n), averaged over queries.
//!   The true top-K comes from `exact_search`, or from `--gt`; with a
//!   ground-truth file that has distances, neighbours tied with the K-th
//!   true distance count as hits (big-ann-benchmarks' rule), and
//!   `recall_at_k_strict` gives the plain overlap. `--exact-queries N`
//!   then runs exact search on the first N queries as a baseline and as a
//!   check of the reader against the ground truth.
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
use engine::datafile::{GroundTruth, VectorFile};
use engine::dataset::{self, DatasetSpec, Distribution};
use engine::ingest::{IngestOptions, IngestProgress, IngestRecord, SourceItem};
use engine::limits::DEFAULT_ENTRY_POINTS;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

type BoxError = Box<dyn std::error::Error>;

const USAGE: &str = "\
usage:
  riskann-bench run [--n 10000] [--dim 64] [--metric l2|cosine] [--distribution clustered|gaussian|uniform|clustered:N]
                    [--seed 42] [--queries 200] [--k 10] [--ef 16,32,64,128,256] [--r 32] [--alpha 1.2]
                    [--l-build 64] [--entry-points 64] [--build-mode bulk|incremental] [--threads 1] [--warmup 1]
                    [--out bench_results] [--work-dir DIR] [--label NAME] [--index DIR] [--build-only yes]
                    [--progress-secs 60]
                    [--cache-mb MiB] [--uring-queue-depth N] [--cold-ef 64] [--build-threads 0]
      dataset files instead of synthetic data (--n/--queries then default to all rows):
                    --base FILE --query-file FILE [--gt FILE [--gt-dist FILE]] [--exact-queries N]
                    FILE names contain .u8bin, .i8bin, .fbin, .bvecs or .fvecs; --gt is big-ann
                    format or .ivecs (+ --gt-dist .fvecs)
  riskann-bench suite [--profile quick|standard|full] [--out bench_results] [--threads 1]
                      [--cache-mb MiB] [--uring-queue-depth N] [--cold-ef 64] [--build-threads 0]";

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

/// Where the base vectors and queries come from.
#[derive(Debug, Clone)]
enum DataSource {
    /// Deterministic synthetic data (`engine::dataset`).
    Synthetic { distribution: Distribution, seed: u64 },
    /// Public dataset files (`engine::datafile`): the first `n` base
    /// vectors and the first `queries` queries.
    File {
        base: VectorFile,
        query_file: VectorFile,
        gt: Option<PathBuf>,
        gt_dist: Option<PathBuf>,
    },
}

#[derive(Debug, Clone)]
struct RunConfig {
    label: String,
    n: usize,
    dim: usize,
    metric: DistanceMetric,
    data: DataSource,
    queries: usize,
    /// Queries answered by exact search (the exact baseline). Without a
    /// ground-truth file these are the ground truth, so all queries.
    exact_queries: usize,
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
    /// Keep the collection in this directory, and reuse it if it exists.
    index: Option<PathBuf>,
    /// Build (or check a kept index) and stop: no search phases.
    build_only: bool,
    /// Storage page-cache budget (sets `RISKANN_CACHE_MB`).
    cache_mb: Option<usize>,
    /// io_uring queue depth and batch size (sets `RISKANN_URING_*`).
    uring_queue_depth: Option<usize>,
    /// `ef_search` of the cold-cache pass after reopening.
    cold_ef: usize,
    /// Bulk-build threads (resolved: 0 on the command line = all cores).
    build_threads: usize,
    /// Seconds between build progress lines on stderr (0 = none).
    progress_secs: u64,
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
    "base",
    "query-file",
    "gt",
    "gt-dist",
    "exact-queries",
    "index",
    "build-only",
    "progress-secs",
];

/// First component of a file name ("base.1B.u8bin" -> "base"), prefixed
/// with its directory's name ("bigann-base").
fn file_tag(p: &Path) -> String {
    let stem = p
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.split('.').next())
        .unwrap_or("file");
    match p.parent().and_then(|d| d.file_name()).and_then(|d| d.to_str()) {
        Some(dir) => format!("{dir}-{stem}"),
        None => stem.to_string(),
    }
}

impl RunConfig {
    fn from_args(a: &Args) -> Result<Self, BoxError> {
        a.check_known(RUN_KEYS)?;
        let metric = DistanceMetric::parse(&a.get_str("metric", "l2"))
            .ok_or("--metric must be l2 or cosine")?;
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
        let entry_points: usize = a.get("entry-points", DEFAULT_ENTRY_POINTS)?;

        let (data, n, dim, queries) = match a.values.get("base") {
            None => {
                for key in ["query-file", "gt", "gt-dist"] {
                    if a.values.contains_key(key) {
                        return Err(format!("--{key} needs --base").into());
                    }
                }
                let distribution = Distribution::parse(&a.get_str("distribution", "clustered"))
                    .ok_or("--distribution must be uniform, gaussian, clustered or clustered:N")?;
                let data = DataSource::Synthetic { distribution, seed: a.get("seed", 42)? };
                (data, a.get("n", 10_000usize)?, a.get("dim", 64usize)?, a.get("queries", 200usize)?)
            }
            Some(base_path) => {
                for key in ["distribution", "seed"] {
                    if a.values.contains_key(key) {
                        return Err(format!("--{key} applies to synthetic data, not --base").into());
                    }
                }
                let base = VectorFile::open(base_path).map_err(|e| format!("--base: {e}"))?;
                let qpath = a.values.get("query-file").ok_or("--base needs --query-file")?;
                let query_file = VectorFile::open(qpath).map_err(|e| format!("--query-file: {e}"))?;
                if query_file.dim != base.dim {
                    return Err(format!("queries have dimension {}, base vectors {}", query_file.dim, base.dim).into());
                }
                if let Some(d) = a.values.get("dim").map(|d| d.parse::<usize>()) {
                    if d.ok() != Some(base.dim) {
                        return Err(format!("--dim does not match the file's dimension {}", base.dim).into());
                    }
                }
                let n: usize = a.get("n", base.rows as usize)?;
                if n as u64 > base.rows {
                    return Err(format!("--n {n}: {} holds {} complete vectors", base_path, base.rows).into());
                }
                let queries: usize = a.get("queries", query_file.rows as usize)?;
                if queries as u64 > query_file.rows {
                    return Err(format!("--queries {queries}: {} holds {}", qpath, query_file.rows).into());
                }
                let dim = base.dim;
                let data = DataSource::File {
                    base,
                    query_file,
                    gt: a.values.get("gt").map(PathBuf::from),
                    gt_dist: a.values.get("gt-dist").map(PathBuf::from),
                };
                (data, n, dim, queries)
            }
        };
        let has_gt = matches!(&data, DataSource::File { gt: Some(_), .. });
        if !has_gt && a.values.contains_key("gt-dist") {
            return Err("--gt-dist needs --gt".into());
        }
        let build_only = matches!(a.get_str("build-only", "no").as_str(), "yes" | "true" | "1");
        let exact_queries: usize = a.get("exact-queries", if has_gt || build_only { 0 } else { queries })?;
        if !has_gt && !build_only && exact_queries != queries {
            return Err("without --gt, exact search is the ground truth: --exact-queries must equal --queries".into());
        }
        let data_tag = match &data {
            DataSource::Synthetic { distribution, .. } => distribution.to_string().replace(':', "-"),
            DataSource::File { base, .. } => file_tag(&base.path),
        };
        let label = a.get_str(
            "label",
            &format!(
                "n{n}_d{dim}_{}_{data_tag}_r{r}_e{entry_points}_{build_mode}",
                metric.name().to_lowercase(),
            ),
        );
        let work_dir = match a.values.get("work-dir") {
            Some(p) => PathBuf::from(p),
            None => std::env::temp_dir().join(format!("riskann-bench-{}", std::process::id())),
        };
        let index = a.values.get("index").map(PathBuf::from);
        if let Some(dir) = &index {
            let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            engine::collection::validate_collection_name(name)
                .map_err(|e| format!("--index: the directory name {e}"))?;
        }
        let cfg = RunConfig {
            label,
            n,
            dim,
            metric,
            data,
            queries,
            exact_queries,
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
            index,
            build_only: match a.get_str("build-only", "no").as_str() {
                "yes" | "true" | "1" => true,
                "no" | "false" | "0" => false,
                _ => return Err("--build-only must be yes or no".into()),
            },
            progress_secs: a.get("progress-secs", 60u64)?,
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
        if cfg.exact_queries > cfg.queries {
            return Err("--exact-queries must be <= --queries".into());
        }
        if cfg.cold_ef < cfg.k {
            return Err("--cold-ef must be >= --k".into());
        }
        if cfg.build_only && cfg.index.is_none() {
            return Err("--build-only needs --index (the built collection would be deleted)".into());
        }
        if cfg.cache_mb == Some(0) || cfg.uring_queue_depth == Some(0) {
            return Err("--cache-mb and --uring-queue-depth must be positive".into());
        }
        Ok(cfg)
    }

    /// The dataset as recorded in results (and compared on index reuse;
    /// `queries` is left out of that comparison).
    fn dataset_json(&self) -> Value {
        match &self.data {
            DataSource::Synthetic { distribution, seed } => json!({
                "source": "synthetic", "n": self.n, "dim": self.dim,
                "distribution": distribution.to_string(), "seed": seed,
            }),
            DataSource::File { base, .. } => json!({
                "source": "file",
                "base": base.path.canonicalize().unwrap_or_else(|_| base.path.clone()),
                "base_format": format!("{:?} {}", base.layout, base.component.name()),
                "n": self.n, "dim": self.dim,
            }),
        }
    }

    /// `dataset_json` plus the query and ground-truth details of this run.
    fn dataset_report(&self) -> Value {
        let mut dataset = self.dataset_json();
        dataset["queries"] = json!(self.queries);
        dataset["queries_held_out"] = json!(true);
        if let DataSource::File { query_file, gt, gt_dist, .. } = &self.data {
            dataset["query_file"] = json!(query_file.path);
            dataset["ground_truth"] = json!(gt);
            dataset["ground_truth_distances"] = json!(gt_dist);
            dataset["recall_rule"] = json!(if gt.is_some() {
                "recall_at_k counts neighbours tied with the k-th true distance (within 1e-6) as hits, as big-ann-benchmarks does; recall_at_k_strict does not"
            } else {
                "ground truth from exact_search"
            });
        }
        dataset
    }

    fn index_json(&self) -> Value {
        json!({
            "metric": self.metric.name(), "r": self.r, "alpha": self.alpha, "l_build": self.l_build,
            "entry_points": self.entry_points,
            "build_mode": if self.incremental { "incremental" } else { "bulk" },
        })
    }

    /// Data column of the CSV and the table header.
    fn data_name(&self) -> String {
        match &self.data {
            DataSource::Synthetic { distribution, .. } => distribution.to_string(),
            DataSource::File { base, .. } => format!(
                "file:{}",
                base.path.file_name().and_then(|n| n.to_str()).unwrap_or("?")
            ),
        }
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
    p999: f64,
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
        p999: percentile(&us, 99.9),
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

/// Base vectors a generator or reader thread may produce ahead of ingestion.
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

/// Ingestion source for rows `skip..n` of a dataset file, read by a
/// separate thread ahead of the build. The reader drops consumed pages of
/// the file from the kernel page cache, so the source does not compete
/// with the index for memory. `bytes` receives the bytes read.
fn file_source(
    file: &VectorFile,
    n: usize,
    skip: usize,
    bytes: Arc<AtomicU64>,
) -> Result<impl Iterator<Item = SourceItem> + use<>, BoxError> {
    let mut reader = file.reader(n as u64)?;
    let (tx, rx) = std::sync::mpsc::sync_channel(GENERATE_AHEAD);
    std::thread::spawn(move || {
        for i in 0..n {
            let Some(row) = reader.next() else { break };
            bytes.store(reader.bytes_read(), Ordering::Relaxed);
            let item = match row {
                Ok(vector) if i >= skip => SourceItem::Record {
                    line: (i - skip) as u64 + 1,
                    record: IngestRecord { id: format!("v{i}"), vector },
                },
                Ok(_) => continue,
                Err(e) => SourceItem::Fatal { line: (i + 1) as u64, reason: format!("dataset read error: {e}") },
            };
            let fatal = matches!(item, SourceItem::Fatal { .. });
            if tx.send(item).is_err() || fatal {
                break;
            }
        }
    });
    Ok(rx.into_iter())
}

/// Prints build progress to stderr every `--progress-secs` until dropped:
/// vectors loaded, then nodes linked, with rate and a linear ETA.
struct ProgressReporter {
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ProgressReporter {
    fn start(cfg: &RunConfig, progress: Arc<IngestProgress>, started: Instant) -> Self {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if cfg.progress_secs == 0 {
            return Self { stop, handle: None };
        }
        let (label, n, every) = (cfg.label.clone(), cfg.n as u64, Duration::from_secs(cfg.progress_secs));
        let flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut next = started + every;
            // (time, nodes linked) when linking was first observed.
            let mut link_start: Option<(Instant, u64)> = None;
            while !flag.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
                let now = Instant::now();
                if now < next {
                    continue;
                }
                next = now + every;
                let elapsed = now - started;
                let read = progress.records_read.load(Ordering::Relaxed);
                let linked = progress.nodes_linked.load(Ordering::Relaxed);
                let peak = read_status_kb("/proc/self/status", "VmHWM:").unwrap_or(0) / 1024;
                let line = if linked == 0 && read < n {
                    format!("loading vectors {read}/{n} ({:.1} %)", 100.0 * read as f64 / n as f64)
                } else if linked == 0 {
                    "choosing entry points (full scans of the vectors)".to_string()
                } else {
                    let (t0, linked0) = *link_start.get_or_insert((now, linked));
                    let since = (now - t0).as_secs_f64();
                    let rate = if since > 0.0 { (linked - linked0) as f64 / since } else { 0.0 };
                    let eta = if rate > 0.0 {
                        format!("ETA {}", hms((n.saturating_sub(linked)) as f64 / rate))
                    } else {
                        "ETA n/a".into()
                    };
                    format!(
                        "linking {linked}/{n} ({:.1} %), {rate:.0} nodes/s, {eta}",
                        100.0 * linked as f64 / n as f64
                    )
                };
                eprintln!("[{label}] {} build: {line} | peak RSS {peak} MiB", hms(elapsed.as_secs_f64()));
            }
        });
        Self { stop, handle: Some(handle) }
    }
}

impl Drop for ProgressReporter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn hms(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Written into a kept index directory: what was built, and how.
const INDEX_SIDECAR: &str = "bench-index.json";

/// Build results, measured now or read from a kept index.
struct BuildInfo {
    reused: bool,
    secs: f64,
    avg_degree: f64,
    io: Option<iostat::PhaseIo>,
    sidecar: Value,
}

fn build(cfg: &RunConfig, coll_dir: &Path, storage: &Value) -> Result<(Collection, BuildInfo), BoxError> {
    let config = CollectionConfig {
        dim: cfg.dim,
        metric: cfg.metric,
        r: cfg.r,
        alpha: cfg.alpha,
        l_build: Some(cfg.l_build),
        entry_points: Some(cfg.entry_points),
    };
    let initial_capacity = u32::try_from(cfg.n).map_err(|_| "--n too large")?;
    eprintln!(
        "[{}] building index ({})",
        cfg.label,
        if cfg.incremental { "incremental" } else { "bulk" }
    );
    let source_bytes = Arc::new(AtomicU64::new(0));
    let options = IngestOptions { build_threads: cfg.build_threads, ..IngestOptions::default() };
    if let DataSource::File { base, .. } = &cfg.data {
        // Read the source from the device on every run, not from a cache
        // left by an earlier run or the download.
        base.drop_page_cache();
    }
    let build_start = Instant::now();
    let build_snap = iostat::Snapshot::take(None);
    let collection = Collection::create(coll_dir.to_path_buf(), "bench", config, initial_capacity)?;
    let skip = usize::from(cfg.incremental);
    let source: Box<dyn Iterator<Item = SourceItem>> = match &cfg.data {
        DataSource::Synthetic { distribution, seed } => {
            let spec = DatasetSpec { n: cfg.n, dim: cfg.dim, seed: *seed, distribution: *distribution };
            if cfg.incremental {
                let first = dataset::base_vectors(&spec).next().ok_or("--n must be positive")?;
                collection.upsert("v0", &first)?;
            }
            Box::new(base_source(&spec, skip))
        }
        DataSource::File { base, .. } => {
            if cfg.incremental {
                let first = base.read_all(1)?.pop().ok_or("empty base file")?;
                collection.upsert("v0", &first)?;
            }
            Box::new(file_source(base, cfg.n, skip, Arc::clone(&source_bytes))?)
        }
    };
    let progress = Arc::new(IngestProgress::default());
    let reporter = ProgressReporter::start(cfg, Arc::clone(&progress), build_start);
    let summary = collection.ingest(source, &options, &progress);
    drop(reporter);
    let secs = build_start.elapsed().as_secs_f64();
    let io = iostat::delta(&build_snap, &iostat::Snapshot::take(Some(&collection)), cfg.n as u64);
    if let Some(e) = &summary.error {
        return Err(format!("build failed: {e}").into());
    }
    let n_live = collection.len()? as usize;
    if n_live != cfg.n {
        // Recall against a ground-truth file relies on internal id == row.
        return Err(format!("built {n_live} vectors, expected {}", cfg.n).into());
    }
    collection.verify_graph()?;
    let mut degree_sum = 0usize;
    for id in 0..n_live as u32 {
        degree_sum += collection.neighbors(id)?.len();
    }
    let avg_degree = degree_sum as f64 / n_live.max(1) as f64;
    eprintln!("[{}] built in {:.2}s, avg degree {:.1}", cfg.label, secs, avg_degree);
    eprintln!("[{}] build I/O: {}", cfg.label, io.summary("insert"));
    let source_read = source_bytes.load(Ordering::Relaxed);
    if source_read > 0 {
        eprintln!(
            "[{}] dataset file read: {} (included in the build's device reads)",
            cfg.label,
            iostat::bytes(source_read as f64)
        );
    }
    let sidecar = json!({
        "dataset": cfg.dataset_json(),
        "index": cfg.index_json(),
        "built_with": {
            "backend": engine::collection::STORAGE_BACKEND,
            "storage": storage,
            "build_threads": cfg.build_threads,
            "build_secs": secs,
            "avg_out_degree": avg_degree,
            "source_read_bytes": source_read,
            "io": io.to_json(),
        },
    });
    let info = BuildInfo { reused: false, secs, avg_degree, io: Some(io), sidecar };
    Ok((collection, info))
}

/// Opens a kept index after checking that it holds the requested dataset
/// and index parameters.
fn reuse(cfg: &RunConfig, coll_dir: &Path) -> Result<(Collection, BuildInfo), BoxError> {
    let path = coll_dir.join(INDEX_SIDECAR);
    let text = std::fs::read_to_string(&path).map_err(|e| {
        format!("{} exists but has no readable {INDEX_SIDECAR} ({e}); not an index kept by riskann-bench", coll_dir.display())
    })?;
    let sidecar: Value = serde_json::from_str(&text)?;
    for (key, want) in [("dataset", cfg.dataset_json()), ("index", cfg.index_json())] {
        if sidecar[key] != want {
            return Err(format!(
                "--index {} was built for a different {key}:\n  kept:      {}\n  requested: {}",
                coll_dir.display(),
                sidecar[key],
                want
            )
            .into());
        }
    }
    eprintln!(
        "[{}] reusing index {} (built with {})",
        cfg.label,
        coll_dir.display(),
        sidecar["built_with"]["backend"]
    );
    let collection = Collection::open(coll_dir.to_path_buf())?;
    if collection.len()? as usize != cfg.n {
        return Err(format!("kept index holds {} vectors, expected {}", collection.len()?, cfg.n).into());
    }
    let built = &sidecar["built_with"];
    let info = BuildInfo {
        reused: true,
        secs: built["build_secs"].as_f64().unwrap_or(f64::NAN),
        avg_degree: built["avg_out_degree"].as_f64().unwrap_or(f64::NAN),
        io: None,
        sidecar,
    };
    Ok((collection, info))
}

/// Recall of one query's results: (with ties counted, strict).
enum Truth {
    /// Exact top-k internal ids from `exact_search`.
    Exact(Vec<HashSet<u32>>),
    /// Published ground truth; internal id == row of the base file.
    File(GroundTruth),
}

impl Truth {
    fn recall(&self, query: usize, k: usize, denom: f64, found: &[u32]) -> (f64, f64) {
        match self {
            Truth::Exact(sets) => {
                let r = found.iter().filter(|id| sets[query].contains(id)).count() as f64 / denom;
                (r, r)
            }
            Truth::File(gt) => gt.recall(query, k, found),
        }
    }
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
    let queries: Vec<Vec<f32>> = match &cfg.data {
        DataSource::Synthetic { distribution, seed } => {
            let spec = DatasetSpec { n: cfg.n, dim: cfg.dim, seed: *seed, distribution: *distribution };
            dataset::query_vectors(&spec, cfg.queries).collect()
        }
        DataSource::File { query_file, .. } => query_file.read_all(cfg.queries as u64)?,
    };
    let file_gt = match &cfg.data {
        DataSource::File { gt: Some(path), gt_dist, .. } => {
            let gt = GroundTruth::read(path, gt_dist.as_deref()).map_err(|e| format!("--gt: {e}"))?;
            if gt.queries < cfg.queries || gt.k < cfg.k {
                return Err(format!(
                    "--gt has {} queries × {} neighbours; the run needs {} × {}",
                    gt.queries, gt.k, cfg.queries, cfg.k
                )
                .into());
            }
            if let Some(max) = gt.max_id().filter(|&m| m as usize >= cfg.n) {
                return Err(format!(
                    "--gt refers to vector {max}, but only the first {} are used: is it for another prefix?",
                    cfg.n
                )
                .into());
            }
            Some(gt)
        }
        _ => None,
    };

    std::fs::create_dir_all(&cfg.work_dir)?;
    let (coll_dir, keep) = match &cfg.index {
        Some(dir) => (dir.clone(), true),
        None => (cfg.work_dir.join(&cfg.label), false),
    };
    let storage = iostat::storage_context(coll_dir.parent().unwrap_or(&cfg.work_dir));
    let (collection, build_info) = if keep && coll_dir.exists() {
        reuse(cfg, &coll_dir)?
    } else {
        if coll_dir.exists() {
            std::fs::remove_dir_all(&coll_dir)?;
        }
        if let Some(parent) = coll_dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let (c, info) = build(cfg, &coll_dir, &storage)?;
        if keep {
            std::fs::write(coll_dir.join(INDEX_SIDECAR), serde_json::to_string_pretty(&info.sidecar)?)?;
        }
        (c, info)
    };

    // ---- exact baseline (and ground truth when there is no file) ----
    let mut exact_sets: Vec<HashSet<u32>> = Vec::with_capacity(cfg.exact_queries);
    let mut exact_us = Vec::with_capacity(cfg.exact_queries);
    let mut exact_vs_gt = 0.0f64;
    let exact_snap = iostat::Snapshot::take(Some(&collection));
    for (i, q) in queries.iter().take(cfg.exact_queries).enumerate() {
        let t = Instant::now();
        let r = collection.exact_search(q, cfg.k, false)?;
        exact_us.push(micros(t.elapsed()));
        let ids: Vec<u32> = r.hits.iter().map(|h| h.internal_id).collect();
        if let Some(gt) = &file_gt {
            exact_vs_gt += gt.recall(i, cfg.k, &ids).0;
        }
        exact_sets.push(ids.into_iter().collect());
    }
    let exact = (cfg.exact_queries > 0).then(|| summarize(exact_us));
    let exact_io = iostat::delta(&exact_snap, &iostat::Snapshot::take(Some(&collection)), cfg.exact_queries as u64);
    let exact_vs_gt = (file_gt.is_some() && cfg.exact_queries > 0).then(|| exact_vs_gt / cfg.exact_queries as f64);
    if let Some(r) = exact_vs_gt {
        eprintln!(
            "[{}] exact search vs published ground truth on {} queries: recall@{} {r:.4} (checks the reader and the metric)",
            cfg.label, cfg.exact_queries, cfg.k
        );
    }
    let truth = match file_gt {
        Some(gt) => Truth::File(gt),
        None => Truth::Exact(exact_sets),
    };
    let denom = cfg.k.min(cfg.n).max(1) as f64;

    if cfg.build_only {
        let disk_bytes = dir_size(&coll_dir);
        drop(collection);
        let result = json!({
            "label": cfg.label,
            "machine": machine,
            "dataset": cfg.dataset_report(),
            "index": cfg.index_json(),
            "build_only": true,
            "build_reused": build_info.reused,
            "kept_index": cfg.index,
            "build_threads": cfg.build_threads,
            "build_secs": (!build_info.reused).then_some(build_info.secs),
            "avg_out_degree": build_info.avg_degree,
            "built_with": build_info.sidecar["built_with"],
            "exact_baseline": exact.as_ref().map(|e| json!({
                "queries": cfg.exact_queries,
                "latency_us": {"p50": e.p50, "p95": e.p95, "p99": e.p99, "p999": e.p999, "mean": e.mean},
                "qps_single_thread": e.qps,
                "recall_vs_ground_truth_file": exact_vs_gt,
            })),
            "disk_bytes": disk_bytes,
            "peak_rss_kb": read_status_kb("/proc/self/status", "VmHWM:"),
            "io": {
                "storage": storage,
                "build": build_info.io.as_ref().map(|b| b.to_json()),
                "exact_baseline": exact_io.to_json(),
            },
        });
        std::fs::create_dir_all(&cfg.out)?;
        let json_path = cfg.out.join(format!("{}.json", cfg.label));
        std::fs::write(&json_path, serde_json::to_string_pretty(&result)?)?;
        eprintln!(
            "[{}] build only: {} | index {} | wrote {}",
            cfg.label,
            if build_info.reused { "kept index checked".to_string() } else { format!("built in {}", hms(build_info.secs)) },
            iostat::bytes(disk_bytes as f64),
            json_path.display()
        );
        return Ok(vec![result]);
    }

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
        let (mut recall_sum, mut strict_sum, mut visited, mut expanded, mut dists) =
            (0.0f64, 0.0f64, 0usize, 0usize, 0usize);
        let pass_snap = iostat::Snapshot::take(Some(&collection));
        for (i, q) in queries.iter().enumerate() {
            let t = Instant::now();
            let r = collection.search(q, &opts)?;
            lat.push(micros(t.elapsed()));
            let found: Vec<u32> = r.hits.iter().map(|h| h.internal_id).collect();
            let (with_ties, strict) = truth.recall(i, cfg.k, denom, &found);
            recall_sum += with_ties;
            strict_sum += strict;
            visited += r.stats.visited_nodes;
            expanded += r.stats.expanded_nodes;
            dists += r.stats.distance_computations;
        }
        let pass_io = iostat::delta(&pass_snap, &iostat::Snapshot::take(Some(&collection)), cfg.queries as u64);
        let nq = cfg.queries as f64;
        let s = summarize(lat);
        let qps_concurrent = if cfg.threads > 1 {
            Some(concurrent_qps(&collection, &queries, opts, cfg.threads)?)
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
            "recall_at_k_strict": strict_sum / nq,
            "latency_us": {"p50": s.p50, "p95": s.p95, "p99": s.p99, "p999": s.p999, "mean": s.mean},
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
    if !keep {
        std::fs::remove_dir_all(&coll_dir).ok();
    }

    let dataset = cfg.dataset_report();
    let cache_config = build_info
        .io
        .as_ref()
        .and_then(|b| b.cache.as_ref())
        .or(rows.first().and_then(|r| r.io.cache.as_ref()))
        .map(iostat::cache_config_json);
    let result = json!({
        "label": cfg.label,
        "machine": machine,
        "dataset": dataset,
        "index": cfg.index_json(),
        "k": cfg.k,
        "warmup_passes": cfg.warmup,
        "threads": cfg.threads,
        "build_threads": cfg.build_threads,
        "build_algorithm": if cfg.incremental { "incremental (sequential)" } else if cfg.build_threads > 1 { "batch-parallel" } else { "sequential" },
        "build_reused": build_info.reused,
        "build_secs": (!build_info.reused).then_some(build_info.secs),
        "avg_out_degree": build_info.avg_degree,
        "kept_index": cfg.index,
        "built_with": if build_info.reused { build_info.sidecar["built_with"].clone() } else { Value::Null },
        "source_read_bytes": build_info.sidecar["built_with"]["source_read_bytes"],
        "exact_baseline": exact.as_ref().map(|e| json!({
            "queries": cfg.exact_queries,
            "latency_us": {"p50": e.p50, "p95": e.p95, "p99": e.p99, "p999": e.p999, "mean": e.mean},
            "qps_single_thread": e.qps,
            "recall_vs_ground_truth_file": exact_vs_gt,
        })),
        "sweep": sweep,
        "disk_bytes": disk_bytes,
        "reload_ms": reload_ms,
        "reload_results_identical": reload_consistent,
        "peak_rss_kb": peak_rss_kb,
        "io": {
            "storage": storage,
            "cache_config": cache_config,
            "build": build_info.io.as_ref().map(|b| b.to_json()),
            "exact_baseline": exact_io.to_json(),
            "reload": reload_io.to_json(),
            "cold_search": {
                "ef_search": cfg.cold_ef,
                "latency_us": {"p50": cold.p50, "p95": cold.p95, "p99": cold.p99, "p999": cold.p999, "mean": cold.mean},
                "io": cold_io.to_json(),
            },
        },
        "notes": "Latency measured around engine search calls. Recall@K = |ANN ∩ true top-K| / min(K, n) (see dataset.recall_rule). Per-ef I/O covers the measured pass only (after warm-up). With a dataset file, build device reads include reading the file (source_read_bytes). See iostat.rs for I/O counter definitions.",
    });

    std::fs::create_dir_all(&cfg.out)?;
    let json_path = cfg.out.join(format!("{}.json", cfg.label));
    std::fs::write(&json_path, serde_json::to_string_pretty(&result)?)?;
    let report = RunReport {
        build_secs: (!build_info.reused).then_some(build_info.secs),
        exact: exact.as_ref(),
        disk_bytes,
        reload_ms,
        reload_consistent,
        peak_rss_kb,
        rows: &rows,
        build_io: build_info.io.as_ref(),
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
    // Batch throughput as big-ann-benchmarks measures it: every query once,
    // the threads taking the next unanswered query until none is left;
    // QPS = queries / wall time.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let start = Instant::now();
    let outcome: Result<(), String> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let c = Arc::clone(collection);
                let next = &next;
                s.spawn(move || -> Result<(), String> {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(q) = queries.get(i) else { break };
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
    Ok(queries.len() as f64 / secs.max(1e-9))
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
    /// `None` when a kept index was reused.
    build_secs: Option<f64>,
    /// `None` when no exact queries were run.
    exact: Option<&'a LatencySummary>,
    disk_bytes: u64,
    reload_ms: f64,
    reload_consistent: bool,
    peak_rss_kb: Option<u64>,
    rows: &'a [SweepRow],
    build_io: Option<&'a iostat::PhaseIo>,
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
    let cache_mib = b
        .and_then(|b| b.cache)
        .or(r.rows.first().and_then(|row| row.io.cache))
        .map(|c| (c.capacity_pages * c.page_size) as f64 / 1048576.0);
    for row in r.rows {
        let fields: Vec<String> = vec![
            cfg.label.clone(),
            engine::collection::STORAGE_BACKEND.into(),
            iostat::filesystem_type(&cfg.work_dir),
            opt(cache_mib, 1),
            cfg.n.to_string(),
            cfg.dim.to_string(),
            cfg.metric.name().into(),
            cfg.data_name(),
            cfg.r.to_string(),
            cfg.alpha.to_string(),
            cfg.l_build.to_string(),
            if cfg.incremental { "incremental" } else { "bulk" }.into(),
            cfg.k.to_string(),
            row.ef.to_string(),
            cfg.queries.to_string(),
            cfg.threads.to_string(),
            cfg.build_threads.to_string(),
            opt(r.build_secs, 4),
            opt(b.and_then(|b| b.cpu_util()), 3),
            mib(b.and_then(|b| b.io).map(|i| i.read_bytes)),
            mib(b.and_then(|b| b.io).map(|i| i.write_bytes)),
            opt(b.and_then(|b| b.page_reads_per_op()), 2),
            opt(b.and_then(|b| b.hit_ratio()), 4),
            opt(b.and_then(|b| b.io_wait_fraction()), 3),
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
            opt(r.exact.map(|e| e.p50), 2),
            opt(r.exact.map(|e| e.qps), 1),
            kib(r.exact.and_then(|_| r.exact_io.dev_read_per_op())),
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
        cfg.data_name(),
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
        "build {} | disk {:.1} MiB | reload {:.1} ms (results identical: {}) | exact baseline {}",
        r.build_secs.map(|s| format!("{s:.2}s")).unwrap_or_else(|| "reused (kept index)".into()),
        r.disk_bytes as f64 / (1024.0 * 1024.0),
        r.reload_ms,
        r.reload_consistent,
        r.exact
            .map(|e| format!("p50 {:.1} us, {:.0} QPS", e.p50, e.qps))
            .unwrap_or_else(|| "not run".into()),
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
    match r.build_io {
        Some(b) => println!("- build:        {}", b.summary("insert")),
        None => println!("- build:        reused (see built_with in the JSON)"),
    }
    if r.exact.is_some() {
        println!("- exact:        {}", r.exact_io.summary("query"));
    }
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

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = raw.split_first() else {
        eprintln!("{USAGE}");
        std::process::exit(2);
    };
    if rest.iter().any(|a| matches!(a.as_str(), "--help" | "-h")) {
        println!("{USAGE}");
        return;
    }
    let result = Args::parse(rest).and_then(|args| {
        let machine = machine_info();
        match cmd.as_str() {
            "run" => RunConfig::from_args(&args).and_then(|cfg| run(&cfg, &machine).map(|_| ())),
            "suite" => suite(&args, &machine),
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
