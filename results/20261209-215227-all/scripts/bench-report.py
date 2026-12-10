#!/usr/bin/env python3
"""Report for a bench-suite results directory, or variation across several.

    bench-report.py RESULTS_DIR            writes RESULTS_DIR/report.md, prints it
    bench-report.py --variation ROOT       compares every results dir under ROOT
                                           (writes ROOT/variation.md, prints it)

Reads riskann-bench JSON (bench/*.json) and bench-env records (env/env-*.json).
Labels written by bench-suite.sh: SIZE_build_BACKEND[_MEM] for builds and
SIZE_BACKEND_MEM_rN for search runs. Standard library only.
"""

import json
import math
import re
import statistics
import sys
from pathlib import Path

SEARCH = re.compile(r"^(?P<size>\d+[MK])_(?P<backend>[a-z-]+)_(?P<mem>\d+[GM])_r(?P<rep>\d+)$")
BUILD = re.compile(r"^(?P<size>\d+[MK])_build_(?P<backend>[a-z-]+?)(?:_(?P<mem>\d+[GM]))?$")
BACKEND_ORDER = ["mmap", "buffered", "direct-io", "io-uring", "io-uring-direct-io"]


def size_key(s):
    return int(s[:-1]) * (1_000_000 if s.endswith("M") else 1000)


def mem_key(m):
    return int(m[:-1]) * (1024 if m.endswith("G") else 1)


def backend_key(b):
    return BACKEND_ORDER.index(b) if b in BACKEND_ORDER else len(BACKEND_ORDER)


def load(res):
    bench = {}
    for p in sorted((res / "bench").glob("*.json")):
        try:
            d = json.loads(p.read_text())
        except (OSError, json.JSONDecodeError):
            continue
        bench[d.get("label", p.stem)] = d
    env = {}
    for p in sorted((res / "env").glob("env-*.json")):
        try:
            d = json.loads(p.read_text())
        except (OSError, json.JSONDecodeError):
            continue
        env[d.get("label")] = d
    return bench, env


def mib(b):
    return "" if b is None else f"{b / 1048576:.0f}"


def num(x, fmt="{:.1f}"):
    if x is None or (isinstance(x, float) and math.isnan(x)):
        return ""
    return fmt.format(x)


def secs(s):
    if s is None:
        return ""
    s = int(s)
    return f"{s // 3600}:{s // 60 % 60:02d}:{s % 60:02d}"


def table(headers, rows):
    out = ["| " + " | ".join(headers) + " |", "|" + "---|" * len(headers)]
    out += ["| " + " | ".join(str(c) for c in r) + " |" for r in rows]
    return "\n".join(out)


def foreign_rate(e):
    return None if e is None else e.get("foreign", {}).get("mib_per_sec")


def cache_val(io, key):
    c = (io or {}).get("cache") or {}
    return c.get(key)


def dev_read_kib_per_op(io):
    p = (io or {}).get("proc_io") or {}
    v = p.get("device_read_bytes_per_op")
    return None if v is None else v / 1024


def run_memory(m, e):
    """Memory budget of a run: from its label, else from the cgroup record."""
    if m["mem"]:
        return m["mem"]
    limit = (e or {}).get("cgroup", {}).get("run_memory_max_bytes")
    return f"{limit / 2**30:.0f}G" if limit else ""


def mean_of(vals):
    vals = [v for v in vals if v is not None]
    return statistics.fmean(vals) if vals else None


def target_table(by_backend, efs, targets=(0.90, 0.95)):
    """Per backend and recall target: the smallest ef_search whose mean
    Recall@k (ties) reaches the target, with its throughput and latency."""
    rows = []
    for target in targets:
        for backend in sorted(by_backend, key=backend_key):
            hit = None
            for ef in efs:
                pts = [s for _, d in by_backend[backend] for s in d.get("sweep", []) if s["ef_search"] == ef]
                if pts and mean_of(s.get("recall_at_k") for s in pts) >= target:
                    hit = (ef, pts)
                    break
            if hit is None:
                rows.append([f"{target:.2f}", backend, "not reached", "", "", "", "", "", ""])
                continue
            ef, pts = hit
            rows.append([
                f"{target:.2f}", backend, ef,
                num(mean_of(s.get("recall_at_k") for s in pts), "{:.4f}"),
                num(mean_of(s.get("qps_single_thread") for s in pts), "{:.0f}"),
                num(mean_of(s.get("qps_concurrent") for s in pts), "{:.0f}"),
                num(mean_of(s["latency_us"]["p50"] for s in pts)),
                num(mean_of(s["latency_us"].get("p999") for s in pts)),
                num(mean_of(cache_val(s.get("io"), "pages_read_per_op") for s in pts), "{:.1f}"),
            ])
    return ["### At a recall target", "",
            "Smallest swept `ef_search` whose mean Recall@k (ties) reaches the target (no interpolation); "
            "QPS N threads is batch throughput (all queries once, split across the threads).", "",
            table(["target", "backend", "ef_search", "Recall@k", "QPS 1 thread", "QPS N threads", "p50 µs",
                   "p99.9 µs", "page reads/query"], rows), ""]


def report(res):
    bench, env = load(res)
    lines = [f"# Benchmark results: `{res.name}`", ""]
    meta = res / "meta.txt"
    if meta.exists():
        lines += ["```", meta.read_text().strip(), "```", ""]
    check = res / "env-check.txt"
    if check.exists():
        lines += ["Environment check before the runs:", "", "```", check.read_text().strip(), "```", ""]
    skipped = res / "skipped.txt"
    if skipped.exists():
        lines += ["**Skipped (not enough memory under the budget):** " + "; ".join(skipped.read_text().strip().splitlines()), ""]
    failures = res / "failures.txt"
    if failures.exists():
        lines += ["**Failed runs:** " + ", ".join(failures.read_text().split()), ""]

    builds = []
    searches = {}
    for label, d in bench.items():
        m = BUILD.match(label)
        if m:
            builds.append((m, d))
            continue
        m = SEARCH.match(label)
        if m:
            searches.setdefault((m["size"], m["mem"]), []).append((m, d))

    if builds:
        lines += ["## Builds and ground-truth checks", ""]
        rows = []
        for m, d in sorted(builds, key=lambda x: (size_key(x[0]["size"]), backend_key(x[0]["backend"]))):
            e = env.get(d["label"])
            b = (d.get("io") or {}).get("build") or {}
            ex = d.get("exact_baseline") or {}
            ds = d.get("dataset", {})
            gt = ds.get("ground_truth")
            built = d.get("built_with") or {}
            rows.append([
                m["size"], m["backend"], run_memory(m, e),
                "reused" if d.get("build_reused") else secs(d.get("build_secs")),
                num(d.get("avg_out_degree")),
                mib(d.get("disk_bytes")),
                mib((d.get("peak_rss_kb") or 0) * 1024),
                mib((e or {}).get("cgroup", {}).get("memory_peak_bytes")),
                mib((b.get("proc_io") or {}).get("device_read_bytes")),
                mib((b.get("proc_io") or {}).get("device_write_bytes")),
                mib(built.get("source_read_bytes")),
                num(b.get("cpu_utilization"), "{:.1f}"),
                f'{ex.get("recall_vs_ground_truth_file"):.4f} ({ex.get("queries")} q)' if ex.get("recall_vs_ground_truth_file") is not None else "",
                Path(gt).name if gt else "exact search",
                num(foreign_rate(e), "{:.2f}"),
            ])
        lines += [table(
            ["size", "backend", "memory", "build", "avg degree", "index MiB", "peak RSS MiB", "cgroup peak MiB",
             "dev read MiB", "dev write MiB", "source read MiB", "CPU cores", "exact vs GT", "ground truth", "foreign MiB/s"],
            rows), "",
            "`exact vs GT`: exact search on the first queries compared with the ground-truth file (1.0 means the reader, ids and metric agree).",
            ""]

    for (size, mem), runs in sorted(searches.items(), key=lambda x: (size_key(x[0][0]), -mem_key(x[0][1]))):
        lines += [f"## Search: {size} vectors, memory budget {mem}", ""]
        d0 = runs[0][1]
        lines += [f"Queries {d0['dataset'].get('queries')}, k {d0.get('k')}, search threads for concurrent QPS {d0.get('threads')}, "
                  f"warm-up passes {d0.get('warmup_passes')}; cache budget of the file backends "
                  f"{mib(((d0.get('io') or {}).get('cache_config') or {}).get('capacity_bytes')) or 'see JSON'} MiB.", ""]
        index_bytes = d0.get("disk_bytes") or 0
        if index_bytes and index_bytes < mem_key(mem) * 2**20:
            lines += [f"**Note:** the whole index ({mib(index_bytes)} MiB) fits in this {mem} budget, so mmap and the "
                      "page-cached backends can keep it in memory: for them this measures in-memory behaviour, not disk "
                      "reads (check `dev read KiB/query`).", ""]
        efs = sorted({s["ef_search"] for _, d in runs for s in d.get("sweep", [])})
        by_backend = {}
        for m, d in runs:
            by_backend.setdefault(m["backend"], []).append((m, d))
        for ef in efs:
            rows = []
            for backend in sorted(by_backend, key=backend_key):
                reps = by_backend[backend]
                pts = []
                for m, d in reps:
                    s = next((x for x in d.get("sweep", []) if x["ef_search"] == ef), None)
                    if s:
                        pts.append((m, d, s))
                if not pts:
                    continue

                def agg(f, fmt="{:.1f}"):
                    vals = [v for v in (f(p) for p in pts) if v is not None]
                    if not vals:
                        return ""
                    mean = statistics.fmean(vals)
                    if len(vals) > 1:
                        sd = statistics.stdev(vals)
                        return fmt.format(mean) + f" ±{100 * sd / mean:.0f}%" if mean else fmt.format(mean)
                    return fmt.format(mean)

                rows.append([
                    backend, len(pts),
                    agg(lambda p: p[2].get("recall_at_k"), "{:.4f}"),
                    agg(lambda p: p[2].get("recall_at_k_strict"), "{:.4f}"),
                    agg(lambda p: p[2]["latency_us"]["p50"]),
                    agg(lambda p: p[2]["latency_us"]["p99"]),
                    agg(lambda p: p[2]["latency_us"].get("p999")),
                    agg(lambda p: p[2].get("qps_single_thread"), "{:.0f}"),
                    agg(lambda p: p[2].get("qps_concurrent"), "{:.0f}"),
                    agg(lambda p: cache_val(p[2].get("io"), "pages_read_per_op"), "{:.1f}"),
                    agg(lambda p: dev_read_kib_per_op(p[2].get("io")), "{:.1f}"),
                    agg(lambda p: p[2].get("avg_visited_nodes"), "{:.0f}"),
                    agg(lambda p: ((p[1].get("io") or {}).get("cold_search") or {}).get("latency_us", {}).get("p50")),
                    agg(lambda p: (p[1].get("peak_rss_kb") or 0) / 1024, "{:.0f}"),
                    agg(lambda p: (env.get(p[1]["label"]) or {}).get("cgroup", {}).get("memory_peak_bytes", 0) / 1048576, "{:.0f}"),
                    agg(lambda p: foreign_rate(env.get(p[1]["label"])), "{:.2f}"),
                ])
            lines += [f"### ef_search {ef}", "", table(
                ["backend", "runs", "Recall@k (ties)", "strict", "p50 µs", "p99 µs", "p99.9 µs", "QPS 1 thread", "QPS N threads",
                 "page reads/query", "dev read KiB/query", "visited", "cold p50 µs", "peak RSS MiB", "cgroup peak MiB",
                 "foreign MiB/s"], rows), ""]
        lines += target_table(by_backend, efs)
        lines += ["With several runs a value shows `mean ±CV`. Recall must be identical across backends (same index); "
                  "a difference means a bug. Foreign MiB/s is disk traffic from other programs during the run.", ""]

    text = "\n".join(lines) + "\n"
    (res / "report.md").write_text(text)
    return text


def variation(root):
    groups = {}
    for res in sorted(p for p in root.iterdir() if p.is_dir() and not p.is_symlink() and (p / "bench").is_dir()):
        bench, _ = load(res)
        for label, d in bench.items():
            m = SEARCH.match(label)
            if not m:
                continue
            for s in d.get("sweep", []):
                key = (m["size"], m["mem"], m["backend"], s["ef_search"])
                groups.setdefault(key, []).append((res.name, s))
    lines = [f"# Variation across result directories in `{root}`", "",
             "Each search configuration over every run found (mean, standard deviation as % of the mean, min–max).", ""]
    rows = []
    for (size, mem, backend, ef), pts in sorted(groups.items(), key=lambda x: (size_key(x[0][0]), -mem_key(x[0][1]), backend_key(x[0][2]), x[0][3])):
        def stat(vals, fmt):
            vals = [v for v in vals if v is not None]
            if not vals:
                return ""
            mean = statistics.fmean(vals)
            cv = 100 * statistics.stdev(vals) / mean if len(vals) > 1 and mean else 0.0
            return f"{fmt.format(mean)} ±{cv:.1f}% ({fmt.format(min(vals))}–{fmt.format(max(vals))})"
        recalls = {round(s.get("recall_at_k") or 0, 6) for _, s in pts}
        rows.append([size, mem, backend, ef, len(pts), len({r for r, _ in pts}),
                     stat([s["latency_us"]["p50"] for _, s in pts], "{:.0f}"),
                     stat([s["latency_us"]["p99"] for _, s in pts], "{:.0f}"),
                     stat([s["latency_us"].get("p999") for _, s in pts], "{:.0f}"),
                     stat([s.get("qps_single_thread") for _, s in pts], "{:.0f}"),
                     stat([s.get("qps_concurrent") for _, s in pts], "{:.0f}"),
                     "same" if len(recalls) == 1 else f"DIFFERS {sorted(recalls)}"])
    lines += [table(["size", "memory", "backend", "ef", "runs", "result dirs", "p50 µs", "p99 µs", "p99.9 µs", "QPS 1 thread",
                     "QPS N threads", "recall"], rows), ""]
    text = "\n".join(lines) + "\n"
    (root / "variation.md").write_text(text)
    return text


def main(argv):
    if len(argv) == 3 and argv[1] == "--variation":
        print(variation(Path(argv[2])))
    elif len(argv) == 2:
        print(report(Path(argv[1]).resolve()))
    else:
        print(__doc__)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
