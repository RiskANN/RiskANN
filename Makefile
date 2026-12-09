# RiskANN backend benchmark on BIGANN. The work is done by
# scripts/bench-suite.sh; machine-specific defaults are in
# scripts/hw-ryzen7435hs-micron512/bench.mk (the maintainer's laptop).
#
#   make                 build missing indexes, then search every size with
#                        every backend under every memory budget
#   make search          search runs only, on kept indexes (repeat this to
#                        measure run-to-run variation)
#   make indexes         build missing indexes only
#   make builds          every backend builds its own index (build comparison;
#                        expensive)
#   make report          report for the latest results directory
#   make variation       compare every results directory (mean, spread)
#   make final           the published run: 20M and 50M, budgets 16G and 8G,
#                        ef_search up to 256, 2000 queries, 3 runs each
#   make smoke           quick end-to-end check on 1M vectors (minutes)
#   make binaries        build riskann-bench for every backend
#   make data            check the dataset files, extract ground truth
#   make env-check       CPU policy and disk traffic of other programs
#   make status          kept indexes, free disk, cgroup
#   make clean-indexes   delete the kept indexes (rebuilding them takes hours)
#
# Every setting can be overridden on the command line, e.g.
#   make SIZES=50M BUDGETS="16G 4G" RUNS=3
#
# Results: $(RESULTS_ROOT)/<date-time>-<target>/ (report.md, bench/, env/,
# logs/, meta.txt); $(RESULTS_ROOT)/latest points at the newest.

HW ?= scripts/hw-ryzen7435hs-micron512
include $(HW)/bench.mk

# Dataset sizes (BIGANN prefixes; ground truth from big-ann or TEXMEX).
# 100M needs ~20 GiB just to open (ids, 210 B per vector) until open item 4
# is done; the suite skips sizes and budgets that cannot fit.
SIZES ?= 50M
# Backends searched; their binaries are target/bench/<backend>/.
BACKENDS ?= mmap buffered direct-io io-uring io-uring-direct-io
# Backend that builds the index for `make` / `make indexes`.
BUILD_BACKEND ?= io-uring-direct-io
# Memory budgets for the search runs (cgroup memory.max, swap off). The file
# backends get a page cache of budget - id maps - headroom.
BUDGETS ?= 16G
# Memory for building with BUILD_BACKEND: generous, since `make` builds once
# and compares searches; `make builds` uses the first budget instead.
BUILD_MEM ?= 22G
# Repetitions of every search run within one `make`.
RUNS ?= 1
QUERIES ?= 10000
EF ?= 16,32,64,128
K ?= 10
# Threads for the batch-throughput pass (all queries once, split across them).
THREADS ?= 16
WARMUP ?= 1
# Exact-search queries that check each index against the ground truth.
EXACT_QUERIES ?= 10
R ?= 32
BUILD_THREADS ?= 0
PROGRESS_SECS ?= 60
# fit: delete other kept indexes when the disk is too full for a build;
# all: never delete (fail instead).
KEEP_INDEXES ?= fit

export DATA BASE QUERY_FILE WORK RESULTS_ROOT ENV_SCRIPT SIZES BACKENDS BUILD_BACKEND \
	BUDGETS BUILD_MEM RUNS QUERIES EF K THREADS WARMUP EXACT_QUERIES R BUILD_THREADS \
	PROGRESS_SECS KEEP_INDEXES

SUITE = scripts/bench-suite.sh

# The run whose results are published (see AGENTS.md, "Benchmark suite").
# 50M under 8G is skipped by the pre-flight (its ids alone need ~10 GiB).
FINAL_SIZES ?= 20M 50M
FINAL_BUDGETS ?= 16G 8G
FINAL_QUERIES ?= 2000
FINAL_RUNS ?= 3
FINAL_EF ?= 16,32,64,128,256

.PHONY: all bench final search indexes builds report variation smoke binaries data env-check status clean-indexes

all: bench

bench: binaries data
	$(SUITE) all

search: binaries data
	$(SUITE) search

indexes: binaries data
	$(SUITE) indexes

builds: binaries data
	$(SUITE) builds

report:
	$(SUITE) report

variation:
	python3 -I scripts/bench-report.py --variation $(RESULTS_ROOT)

final:
	$(MAKE) bench SIZES="$(FINAL_SIZES)" BUDGETS="$(FINAL_BUDGETS)" QUERIES=$(FINAL_QUERIES) \
		RUNS=$(FINAL_RUNS) EF=$(FINAL_EF)

smoke:
	$(MAKE) bench SIZES=1M BUDGETS="16G 1G" QUERIES=1000 EF=32,64 THREADS=4 EXACT_QUERIES=20 PROGRESS_SECS=10

binaries:
	$(SUITE) binaries

data:
	$(SUITE) data

env-check:
	$(ENV_SCRIPT) check

status:
	@echo "kept indexes in $(WORK):"; du -sh $(WORK)/suite-* 2>/dev/null || echo "  none"
	@df -h $(WORK) | tail -1 | awk '{print "free disk: " $$4}'
	@$(ENV_SCRIPT) status

clean-indexes:
	rm -rf $(WORK)/suite-bigann-* $(WORK)/suite-build-*
