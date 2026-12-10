# Benchmark results: `20261209-200311-all`

```
suite: all
date: 2026-12-09T20:03:12+05:30
git: b941858 (working tree has changes)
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
traffic    over 5s: read 0.57 MiB/s, write 11.77 MiB/s, device busy 7.1 %
top writers among your processes (bytes dirtied in 5s):
      0.02 MiB  pid 1889136  steamwebhelper
bench-env: other programs use the disk (> 1 MiB/s): close them before measuring
```

## Builds and ground-truth checks

| size | backend | memory | build | avg degree | index MiB | peak RSS MiB | cgroup peak MiB | dev read MiB | dev write MiB | source read MiB | CPU cores | exact vs GT | ground truth | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 1M | io-uring-direct-io | 22G | 0:07:38 | 31.3 | 620 | 956 | 1040 | 223 | 743 | 122 | 6.8 | 1.0000 (20 q) | idx_1M.ivecs | 0.68 |

`exact vs GT`: exact search on the first queries compared with the ground-truth file (1.0 means the reader, ids and metric agree).

## Search: 1M vectors, memory budget 16G

Queries 1000, k 10, search threads for concurrent QPS 4, warm-up passes 1; cache budget of the file backends 671 MiB.

**Note:** the whole index (620 MiB) fits in this 16G budget, so mmap and the page-cached backends can keep it in memory: for them this measures in-memory behaviour, not disk reads (check `dev read KiB/query`).

### ef_search 32

| backend | runs | Recall@k (ties) | strict | p50 µs | p99 µs | QPS 1 thread | QPS N threads | page reads/query | dev read KiB/query | visited | cold p50 µs | peak RSS MiB | cgroup peak MiB | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mmap | 1 | 0.8857 | 0.8857 | 378.7 | 601.7 | 2625 | 10689 |  | 0.0 | 897 | 632.0 | 895 | 897 | 0.00 |
| buffered | 1 | 0.8857 | 0.8857 | 1052.6 | 1689.3 | 957 | 3681 | 0.0 | 0.0 | 897 | 2129.8 | 867 | 1480 | 1.11 |
| direct-io | 1 | 0.8857 | 0.8857 | 1053.0 | 1761.3 | 952 | 3816 | 0.0 | 0.0 | 897 | 5496.3 | 862 | 865 | 0.21 |
| io-uring | 1 | 0.8857 | 0.8857 | 626.8 | 998.5 | 1603 | 4215 | 0.0 | 0.0 | 897 | 2079.7 | 865 | 1479 | 0.21 |
| io-uring-direct-io | 1 | 0.8857 | 0.8857 | 1041.0 | 1669.2 | 972 | 3760 | 0.0 | 0.0 | 897 | 5115.1 | 862 | 865 | 0.47 |

### ef_search 64

| backend | runs | Recall@k (ties) | strict | p50 µs | p99 µs | QPS 1 thread | QPS N threads | page reads/query | dev read KiB/query | visited | cold p50 µs | peak RSS MiB | cgroup peak MiB | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mmap | 1 | 0.9402 | 0.9402 | 635.8 | 898.8 | 1603 | 6894 |  | 0.0 | 1426 | 632.0 | 895 | 897 | 0.00 |
| buffered | 1 | 0.9402 | 0.9402 | 1843.9 | 2598.1 | 555 | 2154 | 0.0 | 0.0 | 1426 | 2129.8 | 867 | 1480 | 1.11 |
| direct-io | 1 | 0.9402 | 0.9402 | 1811.1 | 2524.0 | 570 | 2320 | 0.0 | 0.0 | 1426 | 5496.3 | 862 | 865 | 0.21 |
| io-uring | 1 | 0.9402 | 0.9402 | 1054.5 | 1474.5 | 974 | 2540 | 0.0 | 0.0 | 1426 | 2079.7 | 865 | 1479 | 0.21 |
| io-uring-direct-io | 1 | 0.9402 | 0.9402 | 1810.5 | 2744.7 | 565 | 2289 | 0.0 | 0.0 | 1426 | 5115.1 | 862 | 865 | 0.47 |

With several runs a value shows `mean ±CV`. Recall must be identical across backends (same index); a difference means a bug. Foreign MiB/s is disk traffic from other programs during the run.

## Search: 1M vectors, memory budget 1G

Queries 1000, k 10, search threads for concurrent QPS 4, warm-up passes 1; cache budget of the file backends 256 MiB.

**Note:** the whole index (620 MiB) fits in this 1G budget, so mmap and the page-cached backends can keep it in memory: for them this measures in-memory behaviour, not disk reads (check `dev read KiB/query`).

### ef_search 32

| backend | runs | Recall@k (ties) | strict | p50 µs | p99 µs | QPS 1 thread | QPS N threads | page reads/query | dev read KiB/query | visited | cold p50 µs | peak RSS MiB | cgroup peak MiB | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mmap | 1 | 0.8857 | 0.8857 | 635.3 | 1040.6 | 1576 | 7408 |  | 0.0 | 897 | 560.2 | 895 | 897 | 0.05 |
| buffered | 1 | 0.8857 | 0.8857 | 14300.6 | 31660.6 | 68 | 396 | 378.1 | 551.7 | 897 | 29820.1 | 517 | 1024 | 0.23 |
| direct-io | 1 | 0.8857 | 0.8857 | 77117.3 | 426819.3 | 10 | 41 | 378.1 | 1512.5 | 897 | 138801.6 | 498 | 499 | 0.24 |
| io-uring | 1 | 0.8857 | 0.8857 | 12147.6 | 26543.2 | 80 | 422 | 378.1 | 550.5 | 897 | 33513.0 | 515 | 1024 | 0.21 |
| io-uring-direct-io | 1 | 0.8857 | 0.8857 | 27270.8 | 130008.9 | 24 | 157 | 378.1 | 1512.5 | 897 | 49265.7 | 496 | 498 | 0.26 |

### ef_search 64

| backend | runs | Recall@k (ties) | strict | p50 µs | p99 µs | QPS 1 thread | QPS N threads | page reads/query | dev read KiB/query | visited | cold p50 µs | peak RSS MiB | cgroup peak MiB | foreign MiB/s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mmap | 1 | 0.9402 | 0.9402 | 1080.4 | 1510.6 | 950 | 4230 |  | 0.0 | 1426 | 560.2 | 895 | 897 | 0.05 |
| buffered | 1 | 0.9402 | 0.9402 | 32254.1 | 138804.3 | 25 | 168 | 648.2 | 1718.1 | 1426 | 29820.1 | 517 | 1024 | 0.23 |
| direct-io | 1 | 0.9402 | 0.9402 | 132358.9 | 680454.5 | 6 | 24 | 648.2 | 2592.8 | 1426 | 138801.6 | 498 | 499 | 0.24 |
| io-uring | 1 | 0.9402 | 0.9402 | 29982.9 | 97685.4 | 28 | 219 | 648.2 | 1488.5 | 1426 | 33513.0 | 515 | 1024 | 0.21 |
| io-uring-direct-io | 1 | 0.9402 | 0.9402 | 47794.1 | 207096.0 | 16 | 92 | 648.2 | 2592.8 | 1426 | 49265.7 | 496 | 498 | 0.26 |

With several runs a value shows `mean ±CV`. Recall must be identical across backends (same index); a difference means a bug. Foreign MiB/s is disk traffic from other programs during the run.

