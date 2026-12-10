# Benchmark results: `20261209-205558-indexes`

```
suite: indexes
date: 2026-12-09T20:55:58+05:30
git: c7dbe81 (working tree has changes)
kernel: 7.3.7-gentoo-dist
SIZES: 100M
BACKENDS: mmap buffered direct-io io-uring io-uring-direct-io
BUILD_BACKEND: io-uring-direct-io
BUDGETS: 16G
BUILD_MEM: 16G
RUNS: 1
QUERIES: 10000
EF: 16,32,64,128
K: 10
THREADS: 16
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
traffic    over 5s: read 0.00 MiB/s, write 0.59 MiB/s, device busy 0.6 %
top writers among your processes (bytes dirtied in 5s):
      0.00 MiB  pid 2981     java
```

**Skipped (not enough memory under the budget):** 100M_build (memory)

