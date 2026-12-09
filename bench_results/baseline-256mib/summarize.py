# Prints per-configuration tables from <dir>/<backend>/summary.csv.
# usage: python3 summarize.py bench_results/baseline-256mib [ef_search=64]
import csv, sys, os, collections
root = sys.argv[1]
backends = ["mmap", "buffered", "direct-io", "io-uring", "io-uring+direct-io"]
rows = collections.defaultdict(dict)   # (config) -> backend -> {ef: row}
for b in backends:
    p = os.path.join(root, b, "summary.csv")
    if not os.path.exists(p):
        continue
    for r in csv.DictReader(open(p)):
        cfg = (int(r["n"]), int(r["dim"]), r["metric"].lower())
        rows[cfg].setdefault(b, {})[int(r["ef_search"])] = r
def f(x, d=1):
    try: return f"{float(x):.{d}f}"
    except: return "–"
EF = int(sys.argv[2]) if len(sys.argv) > 2 else 64
for cfg in sorted(rows):
    n, dim, metric = cfg
    print(f"\n### n={n:,} dim={dim} {metric}  (ef_search={EF} for search columns)\n")
    print("| backend | build s | build CPU cores | Recall@10 | p50 µs | p99 µs | QPS (1 thread) | cold p50 µs | exact QPS | peak RSS MiB |")
    print("|---|---|---|---|---|---|---|---|---|---|")
    for b in backends:
        e = rows[cfg].get(b, {}).get(EF)
        if not e: continue
        print(f"| {b} | {f(e['build_secs'],2)} | {f(e['build_cpu_util'],1)} | {f(e['recall_at_k'],3)} | {f(e['p50_us'],0)} | {f(e['p99_us'],0)} | {f(e['qps_single'],0)} | {f(e['cold_p50_us'],0)} | {f(e['exact_qps'],0)} | {f(int(e['peak_rss_kb'])/1024,0)} |")
