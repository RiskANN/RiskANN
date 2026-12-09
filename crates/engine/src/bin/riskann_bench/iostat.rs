//! Per-phase I/O and CPU accounting for `riskann-bench` (Linux `/proc`).
//!
//! Each phase is bracketed by two [`Snapshot`]s; [`PhaseIo`] is the
//! difference, normalised per operation (insert or query).
//!
//! Sources and caveats:
//! * `/proc/self/io`: `read_bytes`/`write_bytes` are bytes the process
//!   caused the block layer to fetch/send (device I/O; page-cache hits are
//!   not counted). `syscr`/`syscw` count read/write-family syscalls;
//!   io_uring operations do not appear there.
//! * CPU time: `utime + stime` of the whole process from `/proc/self/stat`,
//!   which includes threads that already exited (the parallel build's
//!   workers). Resolution is one clock tick (10 ms), so utilisation is only
//!   reported for phases of at least `MIN_CPU_PHASE_SECS`; 1.0 = one core,
//!   so a parallel phase can exceed 1.
//! * Cache counters come from the storage backend's own page cache
//!   (`Collection::storage_cache_stats`); `None` for the mmap backend.

use engine::CacheStats;
use engine::collection::Collection;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone, Copy, Default)]
pub struct ProcIo {
    pub rchar: u64,
    pub wchar: u64,
    pub syscr: u64,
    pub syscw: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
}

fn proc_io() -> Option<ProcIo> {
    let text = std::fs::read_to_string("/proc/self/io").ok()?;
    let mut io = ProcIo::default();
    for line in text.lines() {
        let (k, v) = line.split_once(':')?;
        let v: u64 = v.trim().parse().ok()?;
        match k {
            "rchar" => io.rchar = v,
            "wchar" => io.wchar = v,
            "syscr" => io.syscr = v,
            "syscw" => io.syscw = v,
            "read_bytes" => io.read_bytes = v,
            "write_bytes" => io.write_bytes = v,
            _ => {}
        }
    }
    Some(io)
}

/// Process CPU time (user + system) in nanoseconds, including threads that
/// have already exited, from `/proc/self/stat` (`utime`, `stime`; clock ticks
/// of `USER_HZ` = 100 on Linux).
fn cpu_ns() -> Option<u64> {
    const NS_PER_TICK: u64 = 1_000_000_000 / 100;
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Fields after the command name, which is in parentheses and may contain
    // spaces: index 0 is field 3 (`state`), so `utime` (14) is 11.
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) * NS_PER_TICK)
}

pub struct Snapshot {
    at: Instant,
    io: Option<ProcIo>,
    cpu_ns: Option<u64>,
    cache: Option<CacheStats>,
}

impl Snapshot {
    /// `collection` supplies cache counters; pass `None` when no collection
    /// is open (counters then start from zero for the next one).
    pub fn take(collection: Option<&Collection>) -> Self {
        Self {
            at: Instant::now(),
            io: proc_io(),
            cpu_ns: cpu_ns(),
            cache: collection.and_then(|c| c.storage_cache_stats().ok().flatten()),
        }
    }
}

/// Cache counter differences over a phase, plus end-of-phase gauges.
#[derive(Debug, Clone, Copy, Default)]
pub struct CacheDelta {
    pub hits: u64,
    pub misses: u64,
    pub prefetched: u64,
    pub prefetch_batches: u64,
    pub pages_read: u64,
    pub pages_written: u64,
    pub write_ios: u64,
    pub evictions: u64,
    pub read_wait_us: u64,
    pub write_wait_us: u64,
    pub resident_pages: usize,
    pub capacity_pages: usize,
    pub page_size: usize,
    pub shards: usize,
    /// Page-buffer memory held by the cache at the end of the phase.
    pub buffer_bytes: usize,
}

impl CacheDelta {
    pub fn hit_ratio(&self) -> Option<f64> {
        let total = self.hits + self.misses;
        (total > 0).then(|| self.hits as f64 / total as f64)
    }
}

/// Shortest phase for which CPU utilisation is reported.
pub const MIN_CPU_PHASE_SECS: f64 = 0.5;

pub struct PhaseIo {
    pub wall_secs: f64,
    pub ops: u64,
    pub io: Option<ProcIo>,
    pub cpu_secs: Option<f64>,
    pub cache: Option<CacheDelta>,
}

/// Difference between two snapshots of one phase that performed `ops`
/// operations (inserts or queries).
pub fn delta(a: &Snapshot, b: &Snapshot, ops: u64) -> PhaseIo {
    let io = match (a.io, b.io) {
        (Some(a), Some(b)) => Some(ProcIo {
            rchar: b.rchar.saturating_sub(a.rchar),
            wchar: b.wchar.saturating_sub(a.wchar),
            syscr: b.syscr.saturating_sub(a.syscr),
            syscw: b.syscw.saturating_sub(a.syscw),
            read_bytes: b.read_bytes.saturating_sub(a.read_bytes),
            write_bytes: b.write_bytes.saturating_sub(a.write_bytes),
        }),
        _ => None,
    };
    let cache = b.cache.map(|end| {
        let start = a.cache.unwrap_or_default();
        CacheDelta {
            hits: end.hits.saturating_sub(start.hits),
            misses: end.misses.saturating_sub(start.misses),
            prefetched: end.prefetched.saturating_sub(start.prefetched),
            prefetch_batches: end.prefetch_batches.saturating_sub(start.prefetch_batches),
            pages_read: end.pages_read.saturating_sub(start.pages_read),
            pages_written: end.pages_written.saturating_sub(start.pages_written),
            write_ios: end.write_ios.saturating_sub(start.write_ios),
            evictions: end.evictions.saturating_sub(start.evictions),
            read_wait_us: end.read_wait_us.saturating_sub(start.read_wait_us),
            write_wait_us: end.write_wait_us.saturating_sub(start.write_wait_us),
            resident_pages: end.resident_pages,
            capacity_pages: end.capacity_pages,
            page_size: end.page_size,
            shards: end.shards,
            buffer_bytes: end.buffer_bytes,
        }
    });
    PhaseIo {
        wall_secs: b.at.duration_since(a.at).as_secs_f64(),
        ops,
        io,
        cpu_secs: match (a.cpu_ns, b.cpu_ns) {
            (Some(a), Some(b)) => Some(b.saturating_sub(a) as f64 / 1e9),
            _ => None,
        },
        cache,
    }
}

impl PhaseIo {
    fn per_op(&self, v: f64) -> f64 {
        v / self.ops.max(1) as f64
    }

    /// CPU time / wall time (1.0 = one core fully busy). `None` for phases
    /// shorter than [`MIN_CPU_PHASE_SECS`], where tick resolution dominates.
    pub fn cpu_util(&self) -> Option<f64> {
        if self.wall_secs < MIN_CPU_PHASE_SECS {
            return None;
        }
        self.cpu_secs.map(|c| c / self.wall_secs)
    }

    pub fn dev_read_per_op(&self) -> Option<f64> {
        self.io.map(|io| self.per_op(io.read_bytes as f64))
    }

    pub fn page_reads_per_op(&self) -> Option<f64> {
        self.cache.map(|c| self.per_op(c.pages_read as f64))
    }

    pub fn hit_ratio(&self) -> Option<f64> {
        self.cache.and_then(|c| c.hit_ratio())
    }

    /// Fraction of wall time spent waiting on cache reads and writes.
    pub fn io_wait_fraction(&self) -> Option<f64> {
        self.cache
            .map(|c| (c.read_wait_us + c.write_wait_us) as f64 / 1e6 / self.wall_secs.max(1e-9))
    }

    pub fn to_json(&self) -> Value {
        let io = self.io.map(|io| {
            json!({
                "device_read_bytes": io.read_bytes,
                "device_write_bytes": io.write_bytes,
                "device_read_bytes_per_op": self.per_op(io.read_bytes as f64),
                "device_write_bytes_per_op": self.per_op(io.write_bytes as f64),
                "read_syscalls": io.syscr,
                "write_syscalls": io.syscw,
                "read_syscalls_per_op": self.per_op(io.syscr as f64),
                "write_syscalls_per_op": self.per_op(io.syscw as f64),
                "bytes_requested_by_read_syscalls": io.rchar,
                "bytes_passed_to_write_syscalls": io.wchar,
            })
        });
        let cache = self.cache.map(|c| {
            json!({
                "hit_ratio": c.hit_ratio(),
                "hits": c.hits,
                "misses": c.misses,
                "pages_read": c.pages_read,
                "pages_read_per_op": self.per_op(c.pages_read as f64),
                "prefetched_pages": c.prefetched,
                "prefetch_batches": c.prefetch_batches,
                "mean_prefetch_batch": (c.prefetch_batches > 0).then(|| c.prefetched as f64 / c.prefetch_batches as f64),
                "pages_written": c.pages_written,
                "write_ios": c.write_ios,
                "evictions": c.evictions,
                "read_wait_secs": c.read_wait_us as f64 / 1e6,
                "write_wait_secs": c.write_wait_us as f64 / 1e6,
                "io_wait_fraction": self.io_wait_fraction(),
                "resident_pages_at_end": c.resident_pages,
                "resident_bytes_at_end": c.resident_pages * c.page_size,
                "buffer_bytes_at_end": c.buffer_bytes,
            })
        });
        json!({
            "wall_secs": self.wall_secs,
            "ops": self.ops,
            "cpu_secs": self.cpu_secs,
            "cpu_utilization": self.cpu_util(),
            "proc_io": io,
            "cache": cache,
        })
    }

    /// One human-readable line for the console table.
    pub fn summary(&self, op: &str) -> String {
        let mut parts = vec![format!("{:.2}s", self.wall_secs)];
        if let Some(u) = self.cpu_util() {
            parts.push(format!("CPU {:.0}% of a core ({:.1} cores)", u * 100.0, u));
        }
        if let Some(io) = self.io {
            parts.push(format!(
                "device read {} ({}/{op}), write {}",
                bytes(io.read_bytes as f64),
                bytes(self.per_op(io.read_bytes as f64)),
                bytes(io.write_bytes as f64)
            ));
        }
        if let Some(c) = self.cache {
            parts.push(format!(
                "cache hit {} | {:.1} page reads/{op}",
                c.hit_ratio().map(|h| format!("{:.1}%", h * 100.0)).unwrap_or_else(|| "n/a".into()),
                self.per_op(c.pages_read as f64)
            ));
            if c.prefetch_batches > 0 {
                parts.push(format!("prefetch batch {:.1}", c.prefetched as f64 / c.prefetch_batches as f64));
            }
            if let Some(w) = self.io_wait_fraction() {
                parts.push(format!("I/O wait {:.0}% of wall", w * 100.0));
            }
        }
        parts.join(" | ")
    }
}

pub fn bytes(b: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{v:.0} {}", UNITS[i]) } else { format!("{v:.1} {}", UNITS[i]) }
}

/// Filesystem holding `dir`, from `/proc/self/mountinfo`:
/// `(fstype, source, mount point, mount options)`.
fn filesystem_of(dir: &Path) -> Option<(String, String, String, String)> {
    let dir = dir.canonicalize().ok()?;
    let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let unescape = |s: &str| s.replace("\\040", " ").replace("\\011", "\t").replace("\\134", "\\");
    let mut best: Option<(usize, (String, String, String, String))> = None;
    for line in text.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let pre: Vec<&str> = pre.split(' ').collect();
        let post: Vec<&str> = post.split(' ').collect();
        let (Some(mount), Some(opts), Some(fstype), Some(source)) = (pre.get(4), pre.get(5), post.first(), post.get(1))
        else {
            continue;
        };
        let mount = unescape(mount);
        if dir.starts_with(&mount) && best.as_ref().is_none_or(|(len, _)| mount.len() >= *len) {
            let super_opts = post.get(2).copied().unwrap_or("");
            best = Some((
                mount.len(),
                (fstype.to_string(), source.to_string(), mount, format!("{opts},{super_opts}")),
            ));
        }
    }
    best.map(|(_, fs)| fs)
}

/// Storage settings and environment of a run, recorded in every result.
pub fn storage_context(work_dir: &Path) -> Value {
    let env = |k: &str| std::env::var(k).ok();
    let fs = filesystem_of(work_dir);
    json!({
        "backend": engine::collection::STORAGE_BACKEND,
        "kernel_page_cache_bypassed": engine::collection::STORAGE_BACKEND.contains("direct-io"),
        "env": {
            "RISKANN_CACHE_MB": env("RISKANN_CACHE_MB"),
            "RISKANN_CACHE_PAGE_BYTES": env("RISKANN_CACHE_PAGE_BYTES"),
            "RISKANN_URING_QUEUE_DEPTH": env("RISKANN_URING_QUEUE_DEPTH"),
            "RISKANN_URING_BATCH_SIZE": env("RISKANN_URING_BATCH_SIZE"),
        },
        "work_dir_filesystem": fs.map(|(fstype, source, mount, options)| json!({
            "type": fstype, "source": source, "mount_point": mount, "options": options,
        })),
    })
}

/// Cache geometry as JSON (from any snapshot of an open collection).
pub fn cache_config_json(c: &CacheDelta) -> Value {
    json!({
        "page_size": c.page_size,
        "capacity_pages": c.capacity_pages,
        "capacity_bytes": c.capacity_pages * c.page_size,
        "shards": c.shards,
    })
}

pub fn filesystem_type(work_dir: &Path) -> String {
    filesystem_of(work_dir).map(|f| f.0).unwrap_or_default()
}
