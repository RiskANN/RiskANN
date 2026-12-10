# Benchmark results: `20261209-205620-all`

```
suite: all
date: 2026-12-09T20:56:20+05:30
git: c7dbe81 (working tree has changes)
kernel: 7.3.7-gentoo-dist
SIZES: 1M
BACKENDS: mmap buffered direct-io io-uring io-uring-direct-io
BUILD_BACKEND: io-uring-direct-io
BUDGETS: 16G 1G
BUILD_MEM: 22G
RUNS: 1
QUERIES: 1000
EF: 32,64
K: 10
THREADS: 4
WARMUP: 1
EXACT_QUERIES: 20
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
traffic    over 5s: read 0.00 MiB/s, write 0.00 MiB/s, device busy 0.0 %
top writers among your processes (bytes dirtied in 5s):
      0.01 MiB  pid 1889136  steamwebhelper
```

**Skipped (not enough memory under the budget):** 1M_1G (memory)

## Builds and ground-truth checks

| size | backend | memory | build | avg degree | index MiB | peak RSS MiB | cgroup peak MiB | dev read MiB | dev write MiB | source read MiB | CPU cores | exact vs GT | ground truth | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 1M | io-uring-direct-io | 22G | reused | 31.3 | 620 | 862 | 864 |  |  | 122 |  | 1.0000 (20 q) | idx_1M.ivecs | 0.42 |

`exact vs GT`: exact search on the first queries compared with the ground-truth file (1.0 means the reader, ids and metric agree).

## Search: 1M vectors, memory budget 16G

Queries 1000, k 10, search threads for concurrent QPS 4, warm-up passes 1; cache budget of the file backends 671 MiB.

**Note:** the whole index (620 MiB) fits in this 16G budget, so mmap and the page-cached backends can keep it in memory: for them this measures in-memory behaviour, not disk reads (check `dev read KiB/query`).

### ef_search 32

| backend | runs | Recall@k (ties) | strict | p50 µs | p99 µs | p99.9 µs | QPS 1 thread | QPS N threads | page reads/query | dev read KiB/query | visited | cold p50 µs | peak RSS MiB | cgroup peak MiB | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mmap | 1 | 0.8857 | 0.8857 | 271.2 | 428.7 |  | 3674 | 14167 |  | 0.0 | 897 | 459.3 | 895 | 897 | 0.01 |
| buffered | 1 | 0.8857 | 0.8857 | 509.1 | 819.0 |  | 1965 | 6388 | 0.0 | 0.0 | 897 | 988.2 | 866 | 1478 | 0.45 |
| direct-io | 1 | 0.8857 | 0.8857 | 483.1 | 773.0 |  | 2073 | 6851 | 0.0 | 0.0 | 897 | 3323.7 | 863 | 864 | 0.21 |
| io-uring | 1 | 0.8857 | 0.8857 | 501.2 | 865.0 |  | 1976 | 6852 | 0.0 | 0.0 | 897 | 1056.5 | 865 | 1479 | 0.03 |
| io-uring-direct-io | 1 | 0.8857 | 0.8857 | 485.8 | 786.6 |  | 2055 | 6504 | 0.0 | 0.0 | 897 | 3140.8 | 863 | 865 | 0.32 |

### ef_search 64

| backend | runs | Recall@k (ties) | strict | p50 µs | p99 µs | p99.9 µs | QPS 1 thread | QPS N threads | page reads/query | dev read KiB/query | visited | cold p50 µs | peak RSS MiB | cgroup peak MiB | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mmap | 1 | 0.9402 | 0.9402 | 452.7 | 668.2 |  | 2246 | 8705 |  | 0.0 | 1426 | 459.3 | 895 | 897 | 0.01 |
| buffered | 1 | 0.9402 | 0.9402 | 864.3 | 1256.1 |  | 1172 | 3864 | 0.0 | 0.0 | 1426 | 988.2 | 866 | 1478 | 0.45 |
| direct-io | 1 | 0.9402 | 0.9402 | 827.2 | 1213.3 |  | 1234 | 4104 | 0.0 | 0.0 | 1426 | 3323.7 | 863 | 864 | 0.21 |
| io-uring | 1 | 0.9402 | 0.9402 | 838.0 | 1245.6 |  | 1212 | 4134 | 0.0 | 0.0 | 1426 | 1056.5 | 865 | 1479 | 0.03 |
| io-uring-direct-io | 1 | 0.9402 | 0.9402 | 846.4 | 1204.3 |  | 1210 | 3939 | 0.0 | 0.0 | 1426 | 3140.8 | 863 | 865 | 0.32 |

### At a recall target

Smallest swept `ef_search` whose mean Recall@k (ties) reaches the target (no interpolation); QPS N threads is batch throughput (all queries once, split across the threads).

| target | backend | ef_search | Recall@k | QPS 1 thread | QPS N threads | p50 µs | p99.9 µs | page reads/query |
|---|---|---|---|---|---|---|---|---|
| 0.90 | mmap | 64 | 0.9402 | 2246 | 8705 | 452.7 |  |  |
| 0.90 | buffered | 64 | 0.9402 | 1172 | 3864 | 864.3 |  | 0.0 |
| 0.90 | direct-io | 64 | 0.9402 | 1234 | 4104 | 827.2 |  | 0.0 |
| 0.90 | io-uring | 64 | 0.9402 | 1212 | 4134 | 838.0 |  | 0.0 |
| 0.90 | io-uring-direct-io | 64 | 0.9402 | 1210 | 3939 | 846.4 |  | 0.0 |
| 0.95 | mmap | not reached |  |  |  |  |  |  |
| 0.95 | buffered | not reached |  |  |  |  |  |  |
| 0.95 | direct-io | not reached |  |  |  |  |  |  |
| 0.95 | io-uring | not reached |  |  |  |  |  |  |
| 0.95 | io-uring-direct-io | not reached |  |  |  |  |  |  |

With several runs a value shows `mean ±CV`. Recall must be identical across backends (same index); a difference means a bug. Foreign MiB/s is disk traffic from other programs during the run.

