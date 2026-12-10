# Benchmark results: `20261209-205848-search`

```
suite: search
date: 2026-12-09T20:58:48+05:30
git: c7dbe81 (working tree has changes)
kernel: 7.3.7-gentoo-dist
SIZES: 1M
BACKENDS: mmap io-uring-direct-io
BUILD_BACKEND: io-uring-direct-io
BUDGETS: 1G
BUILD_MEM: 22G
RUNS: 1
QUERIES: 1000
EF: 32
K: 10
THREADS: 4
WARMUP: 1
EXACT_QUERIES: 10
R: 32
KEEP_INDEXES: fit
BUILD_THREADS: 0
BASE: /home/xeo/.work/riskann-data/bigann/base.1B.u8bin.first100M
QUERY_FILE: /home/xeo/.work/riskann-data/bigann/query.public.10K.u8bin
WORK: /home/xeo/.work/riskann-work
```

Environment check before the runs:

```
CPU        AMD Ryzen 7 7435HS, 16 logical CPUs
governor   powersave, EPP power, boost 1
AC power   1
swap       1 device(s); runs set memory.swap.max=0
device     nvme0n1 (Micron MTFDKCD512QFM-1BD1AABLA), scheduler [none] mq-deadline kyber bfq 
work dir   /home/xeo/.work/riskann-work [---------------------m] on btrfs rw,noatime,compress=zstd:4,ssd,discard=async,space_cache=v2,subvolid=256,subvol=/@
bench-env: EPP is not 'performance': clock speed varies with load (see AGENTS.md, bench environment)
traffic    over 5s: read 0.00 MiB/s, write 1.32 MiB/s, device busy 0.9 %
top writers among your processes (bytes dirtied in 5s):
      0.18 MiB  pid 88255    vesktop.bin
      0.02 MiB  pid 1889136  steamwebhelper
bench-env: other programs use the disk (> 1 MiB/s): close them before measuring
```

## Search: 1M vectors, memory budget 1G

Queries 1000, k 10, search threads for concurrent QPS 4, warm-up passes 1; cache budget of the file backends 490 MiB.

**Note:** the whole index (620 MiB) fits in this 1G budget, so mmap and the page-cached backends can keep it in memory: for them this measures in-memory behaviour, not disk reads (check `dev read KiB/query`).

### ef_search 32

| backend | runs | Recall@k (ties) | strict | p50 µs | p99 µs | QPS 1 thread | QPS N threads | page reads/query | dev read KiB/query | visited | cold p50 µs | peak RSS MiB | cgroup peak MiB | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mmap | 1 | 0.8857 | 0.8857 | 269.0 | 417.2 | 3673 | 14167 |  | 0.0 | 897 | 453.0 | 896 | 897 | 0.19 |
| io-uring-direct-io | 1 | 0.8857 | 0.8857 | 9217.6 | 15788.0 | 108 | 396 | 75.6 | 302.3 | 897 | 16872.4 | 737 | 739 | 0.21 |

With several runs a value shows `mean ±CV`. Recall must be identical across backends (same index); a difference means a bug. Foreign MiB/s is disk traffic from other programs during the run.

