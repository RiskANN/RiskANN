# Benchmark results: `20261209-210812-all`

```
suite: all
date: 2026-12-09T21:08:12+05:30
git: f520dfe (working tree has changes)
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
traffic    over 5s: read 0.01 MiB/s, write 0.00 MiB/s, device busy 1.1 %
top writers among your processes (bytes dirtied in 5s):
      0.02 MiB  pid 1889136  steamwebhelper
      0.01 MiB  pid 2218     syncthing
```

## Builds and ground-truth checks

| size | backend | memory | build | avg degree | index MiB | peak RSS MiB | cgroup peak MiB | dev read MiB | dev write MiB | source read MiB | CPU cores | exact vs GT | ground truth | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 1M | io-uring-direct-io | 22G | reused | 31.3 | 620 | 861 | 863 |  |  | 122 |  | 1.0000 (20 q) | idx_1M.ivecs | 0.01 |

`exact vs GT`: exact search on the first queries compared with the ground-truth file (1.0 means the reader, ids and metric agree).

## Search: 1M vectors, memory budget 16G

Queries 1000, k 10, search threads for concurrent QPS 4, warm-up passes 1; cache budget of the file backends 671 MiB.

**Note:** the whole index (620 MiB) fits in this 16G budget, so mmap and the page-cached backends can keep it in memory: for them this measures in-memory behaviour, not disk reads (check `dev read KiB/query`).

### ef_search 32

| backend | runs | Recall@k (ties) | strict | p50 µs | p99 µs | p99.9 µs | QPS 1 thread | QPS N threads | page reads/query | dev read KiB/query | visited | cold p50 µs | peak RSS MiB | cgroup peak MiB | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mmap | 1 | 0.8857 | 0.8857 | 270.2 | 455.1 | 616.1 | 3650 | 15031 |  | 0.0 | 897 | 460.4 | 895 | 898 | 0.63 |
| buffered | 1 | 0.8857 | 0.8857 | 505.3 | 800.2 | 994.1 | 1989 | 6668 | 0.0 | 0.0 | 897 | 988.5 | 868 | 1480 | 0.05 |
| direct-io | 1 | 0.8857 | 0.8857 | 499.3 | 811.6 | 1057.4 | 1995 | 7169 | 0.0 | 0.0 | 897 | 3227.9 | 862 | 864 | 0.26 |
| io-uring | 1 | 0.8857 | 0.8857 | 512.1 | 798.8 | 1019.3 | 1964 | 7114 | 0.0 | 0.0 | 897 | 979.0 | 866 | 1479 | 0.56 |
| io-uring-direct-io | 1 | 0.8857 | 0.8857 | 523.3 | 858.1 | 1055.3 | 1909 | 6583 | 0.0 | 0.0 | 897 | 3049.2 | 863 | 865 | 0.31 |

### ef_search 64

| backend | runs | Recall@k (ties) | strict | p50 µs | p99 µs | p99.9 µs | QPS 1 thread | QPS N threads | page reads/query | dev read KiB/query | visited | cold p50 µs | peak RSS MiB | cgroup peak MiB | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mmap | 1 | 0.9402 | 0.9402 | 445.7 | 667.0 | 798.6 | 2261 | 9132 |  | 0.0 | 1426 | 460.4 | 895 | 898 | 0.63 |
| buffered | 1 | 0.9402 | 0.9402 | 848.9 | 1247.7 | 1585.8 | 1197 | 4168 | 0.0 | 0.0 | 1426 | 988.5 | 868 | 1480 | 0.05 |
| direct-io | 1 | 0.9402 | 0.9402 | 834.3 | 1261.0 | 1525.5 | 1219 | 4357 | 0.0 | 0.0 | 1426 | 3227.9 | 862 | 864 | 0.26 |
| io-uring | 1 | 0.9402 | 0.9402 | 830.9 | 1215.2 | 1451.3 | 1226 | 4315 | 0.0 | 0.0 | 1426 | 979.0 | 866 | 1479 | 0.56 |
| io-uring-direct-io | 1 | 0.9402 | 0.9402 | 851.7 | 1285.1 | 1598.4 | 1183 | 4127 | 0.0 | 0.0 | 1426 | 3049.2 | 863 | 865 | 0.31 |

### At a recall target

Smallest swept `ef_search` whose mean Recall@k (ties) reaches the target (no interpolation); QPS N threads is batch throughput (all queries once, split across the threads).

| target | backend | ef_search | Recall@k | QPS 1 thread | QPS N threads | p50 µs | p99.9 µs | page reads/query |
|---|---|---|---|---|---|---|---|---|
| 0.90 | mmap | 64 | 0.9402 | 2261 | 9132 | 445.7 | 798.6 |  |
| 0.90 | buffered | 64 | 0.9402 | 1197 | 4168 | 848.9 | 1585.8 | 0.0 |
| 0.90 | direct-io | 64 | 0.9402 | 1219 | 4357 | 834.3 | 1525.5 | 0.0 |
| 0.90 | io-uring | 64 | 0.9402 | 1226 | 4315 | 830.9 | 1451.3 | 0.0 |
| 0.90 | io-uring-direct-io | 64 | 0.9402 | 1183 | 4127 | 851.7 | 1598.4 | 0.0 |
| 0.95 | mmap | not reached |  |  |  |  |  |  |
| 0.95 | buffered | not reached |  |  |  |  |  |  |
| 0.95 | direct-io | not reached |  |  |  |  |  |  |
| 0.95 | io-uring | not reached |  |  |  |  |  |  |
| 0.95 | io-uring-direct-io | not reached |  |  |  |  |  |  |

With several runs a value shows `mean ±CV`. Recall must be identical across backends (same index); a difference means a bug. Foreign MiB/s is disk traffic from other programs during the run.

## Search: 1M vectors, memory budget 1G

Queries 1000, k 10, search threads for concurrent QPS 4, warm-up passes 1; cache budget of the file backends 490 MiB.

**Note:** the whole index (620 MiB) fits in this 1G budget, so mmap and the page-cached backends can keep it in memory: for them this measures in-memory behaviour, not disk reads (check `dev read KiB/query`).

### ef_search 32

| backend | runs | Recall@k (ties) | strict | p50 µs | p99 µs | p99.9 µs | QPS 1 thread | QPS N threads | page reads/query | dev read KiB/query | visited | cold p50 µs | peak RSS MiB | cgroup peak MiB | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mmap | 1 | 0.8857 | 0.8857 | 261.3 | 419.6 | 533.6 | 3802 | 14667 |  | 0.0 | 897 | 444.1 | 895 | 897 | 0.00 |
| buffered | 1 | 0.8857 | 0.8857 | 5004.1 | 16237.9 | 25203.1 | 174 | 998 | 75.6 | 246.9 | 897 | 17751.5 | 755 | 1024 | 0.31 |
| direct-io | 1 | 0.8857 | 0.8857 | 12100.8 | 23701.4 | 28213.4 | 82 | 297 | 75.6 | 302.3 | 897 | 21977.7 | 737 | 739 | 0.19 |
| io-uring | 1 | 0.8857 | 0.8857 | 4806.3 | 11860.7 | 16434.0 | 189 | 651 | 75.6 | 292.4 | 897 | 14351.1 | 754 | 1024 | 0.20 |
| io-uring-direct-io | 1 | 0.8857 | 0.8857 | 8784.1 | 14525.9 | 18588.0 | 114 | 421 | 75.6 | 302.3 | 897 | 16272.7 | 738 | 739 | 0.29 |

### ef_search 64

| backend | runs | Recall@k (ties) | strict | p50 µs | p99 µs | p99.9 µs | QPS 1 thread | QPS N threads | page reads/query | dev read KiB/query | visited | cold p50 µs | peak RSS MiB | cgroup peak MiB | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mmap | 1 | 0.9402 | 0.9402 | 444.9 | 681.2 | 952.3 | 2264 | 9182 |  | 0.0 | 1426 | 444.1 | 895 | 897 | 0.00 |
| buffered | 1 | 0.9402 | 0.9402 | 16635.7 | 27934.1 | 31057.2 | 60 | 206 | 133.1 | 609.5 | 1426 | 17751.5 | 755 | 1024 | 0.31 |
| direct-io | 1 | 0.9402 | 0.9402 | 21518.9 | 33912.2 | 40717.1 | 47 | 182 | 133.1 | 532.5 | 1426 | 21977.7 | 737 | 739 | 0.19 |
| io-uring | 1 | 0.9402 | 0.9402 | 13299.8 | 20665.3 | 25081.5 | 76 | 244 | 133.1 | 649.6 | 1426 | 14351.1 | 754 | 1024 | 0.20 |
| io-uring-direct-io | 1 | 0.9402 | 0.9402 | 16038.5 | 22714.6 | 25038.2 | 63 | 245 | 133.1 | 532.5 | 1426 | 16272.7 | 738 | 739 | 0.29 |

### At a recall target

Smallest swept `ef_search` whose mean Recall@k (ties) reaches the target (no interpolation); QPS N threads is batch throughput (all queries once, split across the threads).

| target | backend | ef_search | Recall@k | QPS 1 thread | QPS N threads | p50 µs | p99.9 µs | page reads/query |
|---|---|---|---|---|---|---|---|---|
| 0.90 | mmap | 64 | 0.9402 | 2264 | 9182 | 444.9 | 952.3 |  |
| 0.90 | buffered | 64 | 0.9402 | 60 | 206 | 16635.7 | 31057.2 | 133.1 |
| 0.90 | direct-io | 64 | 0.9402 | 47 | 182 | 21518.9 | 40717.1 | 133.1 |
| 0.90 | io-uring | 64 | 0.9402 | 76 | 244 | 13299.8 | 25081.5 | 133.1 |
| 0.90 | io-uring-direct-io | 64 | 0.9402 | 63 | 245 | 16038.5 | 25038.2 | 133.1 |
| 0.95 | mmap | not reached |  |  |  |  |  |  |
| 0.95 | buffered | not reached |  |  |  |  |  |  |
| 0.95 | direct-io | not reached |  |  |  |  |  |  |
| 0.95 | io-uring | not reached |  |  |  |  |  |  |
| 0.95 | io-uring-direct-io | not reached |  |  |  |  |  |  |

With several runs a value shows `mean ±CV`. Recall must be identical across backends (same index); a difference means a bug. Foreign MiB/s is disk traffic from other programs during the run.

