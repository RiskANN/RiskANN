#!/usr/bin/env bash
# bench-suite.sh: runs the BIGANN backend comparison. Called by the Makefile
# at the repository root; every setting comes from the environment (see the
# Makefile for defaults and descriptions).
#
#   bench-suite.sh binaries         build riskann-bench once per backend
#   bench-suite.sh data             check dataset files, extract ground truth
#   bench-suite.sh all              build missing indexes, then search runs
#   bench-suite.sh search           search runs on kept indexes only
#   bench-suite.sh builds           every backend builds its own index (compared)
#   bench-suite.sh report [DIR]     report for one results directory
#
# Results: $RESULTS_ROOT/<date-time>/ with bench/ (riskann-bench JSON and
# summary.csv), env/ (bench-env.sh records: cgroup peak memory, own and
# foreign disk I/O, 1 s samples), logs/, meta.txt and report.md.

set -euo pipefail

: "${DATA:?}" "${BASE:?}" "${QUERY_FILE:?}" "${WORK:?}" "${RESULTS_ROOT:?}" "${ENV_SCRIPT:?}"
: "${SIZES:?}" "${BACKENDS:?}" "${BUILD_BACKEND:?}" "${BUDGETS:?}" "${BUILD_MEM:?}"
: "${RUNS:=1}" "${QUERIES:=10000}" "${EF:=16,32,64,128}" "${K:=10}" "${THREADS:=16}"
: "${WARMUP:=1}" "${EXACT_QUERIES:=10}" "${R:=32}" "${KEEP_INDEXES:=fit}"
: "${BUILD_THREADS:=0}" "${PROGRESS_SECS:=60}"

ROOT=$(cd "$(dirname "$0")/.." && pwd)
DIM=128              # BIGANN
GRAPH_BYTES=$((R * 4))
# Engine memory per vector besides the cache: id maps (124 B) plus the
# transient of reading metadata.json on open; measured peak 208 B at 10M.
OPEN_BYTES=210

say() { echo "[suite $(date +%H:%M:%S)] $*" | tee -a "${SUITE_LOG:-/dev/null}" >&2; }
die() { say "ERROR: $*"; exit 1; }

bin_of() { echo "$ROOT/target/bench/$1/release/riskann-bench"; }
features_of() {
    case $1 in
        mmap) echo mmap ;; buffered) echo buffered ;; direct-io) echo direct-io ;;
        io-uring) echo io-uring ;; io-uring-direct-io) echo io-uring,direct-io ;;
        *) die "unknown backend $1 (mmap buffered direct-io io-uring io-uring-direct-io)" ;;
    esac
}

count_of() {  # 50M -> 50000000
    case $1 in
        *M) echo $(( ${1%M} * 1000000 )) ;; *K) echo $(( ${1%K} * 1000 )) ;;
        *) die "size $1: use e.g. 1M, 50M or 100K" ;;
    esac
}

bytes_of() {  # 16G -> bytes
    case $1 in
        *G) echo $(( ${1%G} << 30 )) ;; *M) echo $(( ${1%M} << 20 )) ;;
        *) die "budget $1: use e.g. 16G or 512M" ;;
    esac
}

index_bytes() { echo $(( $(count_of "$1") * (DIM * 4 + GRAPH_BYTES) )); }
index_dir() { echo "$WORK/suite-bigann-$1"; }

# Ground truth for the first N vectors: big-ann file if present, else TEXMEX.
gt_args() {
    local s=$1
    if [ -f "$DATA/bigann-$s" ]; then
        echo "--gt $DATA/bigann-$s"
    elif [ -f "$DATA/gnd/idx_$s.ivecs" ]; then
        echo "--gt $DATA/gnd/idx_$s.ivecs --gt-dist $DATA/gnd/dis_$s.fvecs"
    else
        return 1
    fi
}

# Bytes of the ground-truth file(s) of a size (the bench loads them whole).
gt_bytes() {
    local f total=0
    for f in $(gt_args "$1" | tr ' ' '\n' | grep '^/'); do
        total=$(( total + $(stat -c %s "$f") ))
    done
    echo "$total"
}

# Memory the bench needs besides the page cache: id maps and the transient
# of opening the index, ground truth, queries, 256 MiB for code and buffers.
fixed_bytes() {
    echo $(( $(count_of "$1") * OPEN_BYTES + $(gt_bytes "$1") + QUERIES * DIM * 4 + (256 << 20) ))
}

# Fails (message on stderr) if a size cannot run under a memory limit at all:
# its ids and fixed overhead leave less than 256 MiB for caching.
fits_budget() {
    local size=$1 mem=$2 fixed
    fixed=$(fixed_bytes "$size")
    if [ $(( fixed + (256 << 20) )) -gt "$mem" ]; then
        say "SKIP $size under $(( mem >> 20 )) MiB: the engine needs ~$(( fixed >> 20 )) MiB for ids and fixed overhead alone (210 B per vector, open item 4)"
        return 1
    fi
}

# Page-cache budget for the file backends under a memory limit: the limit
# minus everything else the bench holds, so that the direct-io backends can
# use the same memory as mmap's page cache. Capped at 1.1 x the index; at
# least 64 MiB.
cache_mb_for() {
    local size=$1 mem=$2 cache idx
    cache=$(( mem - $(fixed_bytes "$size") ))
    idx=$(index_bytes "$size")
    [ "$cache" -gt $(( idx + idx / 10 )) ] && cache=$(( idx + idx / 10 ))
    cache=$(( cache >> 20 ))
    [ "$cache" -lt 64 ] && cache=64
    echo "$cache"
}

free_bytes() { df -B1 --output=avail "$WORK" | tail -1 | tr -d ' '; }

# Makes room for a new index of `size`, deleting other kept suite indexes
# (largest first) when KEEP_INDEXES=fit.
ensure_space() {
    local size=$1 need victim
    need=$(( $(index_bytes "$size") * 102 / 100 + (2 << 30) ))
    while [ "$(free_bytes)" -lt "$need" ]; do
        [ "$KEEP_INDEXES" = fit ] || die "not enough disk for $size ($((need >> 30)) GiB needed); KEEP_INDEXES=$KEEP_INDEXES"
        victim=$( (du -s --block-size=1 "$WORK"/suite-bigann-* 2>/dev/null || true) | (grep -v "suite-bigann-$size\$" || true) | sort -rn | head -1 | cut -f2)
        [ -n "$victim" ] || die "not enough disk for $size ($((need >> 30)) GiB needed, $(( $(free_bytes) >> 30 )) GiB free) and no other kept index to delete"
        say "deleting kept index $victim to make room for $size"
        rm -rf "$victim"
    done
}

new_results() {
    RES="$RESULTS_ROOT/$(date +%Y%m%d-%H%M%S)-$1"
    mkdir -p "$RES/bench" "$RES/env" "$RES/logs"
    SUITE_LOG="$RES/suite.log"
    {
        echo "suite: $1"
        echo "date: $(date -Is)"
        echo "git: $(git -C "$ROOT" rev-parse --short HEAD) $(git -C "$ROOT" status --porcelain | grep -q . && echo '(working tree has changes)')"
        echo "kernel: $(uname -r)"
        for v in SIZES BACKENDS BUILD_BACKEND BUDGETS BUILD_MEM RUNS QUERIES EF K THREADS WARMUP EXACT_QUERIES R KEEP_INDEXES BUILD_THREADS BASE QUERY_FILE WORK; do
            echo "$v: ${!v}"
        done
    } > "$RES/meta.txt"
    # Run the rest from copies of the scripts in the results directory, so
    # editing or updating the checkout during a long run cannot affect it
    # (bash reads scripts while running them).
    mkdir -p "$RES/scripts"
    cp "$ENV_SCRIPT" "$RES/scripts/bench-env.sh"
    cp "$ROOT/scripts/bench-report.py" "$RES/scripts/bench-report.py"
    ENV_SCRIPT="$RES/scripts/bench-env.sh"
    REPORT_SCRIPT="$RES/scripts/bench-report.py"
    "$ENV_SCRIPT" check > "$RES/env-check.txt" 2>&1 || true
    ln -sfn "$(basename "$RES")" "$RESULTS_ROOT/latest"
    say "results in $RES"
}

setup_env() {
    local max m
    max=$(bytes_of "$BUILD_MEM")
    for m in $BUDGETS; do
        [ "$(bytes_of "$m")" -gt "$max" ] && max=$(bytes_of "$m")
    done
    RISKANN_BENCH_MEM=$(( max >> 20 ))M RISKANN_BENCH_WORK="$WORK" "$ENV_SCRIPT" setup > "$RES/env-setup.txt" 2>&1 ||
        die "bench-env setup failed: $(tail -3 "$RES/env-setup.txt")"
}

FAILURES=0

# run_bench LABEL MEM BACKEND ARGS...: one riskann-bench run under bench-env.
run_bench() {
    local label=$1 mem=$2 backend=$3
    shift 3
    local log="$RES/logs/$label.log" t0=$SECONDS rc=0
    say "start $label (backend $backend, memory $mem)"
    # Full output to the log; the interesting lines to the terminal.
    set +e
    RISKANN_BENCH_RUN_MEM=$mem RISKANN_BENCH_WORK="$WORK" \
        "$ENV_SCRIPT" run --out "$RES/env" --label "$label" -- \
        "$(bin_of "$backend")" run "$@" --out "$RES/bench" --label "$label" --work-dir "$WORK" 2>&1 |
        tee "$log" |
        grep --line-buffered -E ' build: |built in|recall@|cold search|exact search vs|error|bench-env: [0-9]|WARNING|reusing'
    rc=${PIPESTATUS[0]}
    set -e
    if grep -q '^error:' "$log" || ! grep -q 'bench-env: wrote' "$log"; then
        rc=1
    fi
    if [ "$rc" -ne 0 ]; then
        FAILURES=$((FAILURES + 1))
        echo "$label" >> "$RES/failures.txt"
        say "FAILED $label after $((SECONDS - t0)) s (see $log)"
        return 1
    fi
    say "done $label in $((SECONDS - t0)) s"
}

data_args() {  # size -> common dataset arguments
    local s=$1 gt
    gt=$(gt_args "$s") || die "no ground truth for $s (run make data)"
    echo "--base $BASE --n $(count_of "$s") --query-file $QUERY_FILE --queries $QUERIES --k $K --r $R $gt"
}

# Builds the size's index with BUILD_BACKEND under BUILD_MEM unless kept;
# either way checks it and exact search against the ground truth.
build_index() {
    local s=$1 dir cache
    dir=$(index_dir "$s")
    fits_budget "$s" "$(bytes_of "$BUILD_MEM")" || { echo "${s}_build (memory)" >> "$RES/skipped.txt"; return 1; }
    [ -d "$dir" ] || ensure_space "$s"
    cache=$(cache_mb_for "$s" "$(bytes_of "$BUILD_MEM")")
    # shellcheck disable=SC2046
    run_bench "${s}_build_${BUILD_BACKEND}" "$BUILD_MEM" "$BUILD_BACKEND" \
        $(data_args "$s") --index "$dir" --build-only yes --exact-queries "$EXACT_QUERIES" \
        --cache-mb "$cache" --build-threads "$BUILD_THREADS" --progress-secs "$PROGRESS_SECS"
}

search_size() {
    local s=$1 dir mem cache rep backend
    dir=$(index_dir "$s")
    [ -d "$dir" ] || { say "no kept index for $s; skipping its searches (run make or make indexes)"; FAILURES=$((FAILURES + 1)); return 0; }
    for mem in $BUDGETS; do
        fits_budget "$s" "$(bytes_of "$mem")" || { echo "${s}_${mem} (memory)" >> "$RES/skipped.txt"; continue; }
        cache=$(cache_mb_for "$s" "$(bytes_of "$mem")")
        for rep in $(seq 1 "$RUNS"); do
            for backend in $BACKENDS; do
                "$ENV_SCRIPT" drop-cache "$dir/vectors.bin" "$dir/graph.bin"
                # shellcheck disable=SC2046
                run_bench "${s}_${backend}_${mem}_r${rep}" "$mem" "$backend" \
                    $(data_args "$s") --index "$dir" --ef "$EF" --threads "$THREADS" --warmup "$WARMUP" \
                    --exact-queries 0 --cache-mb "$cache" || true
            done
        done
    done
}

builds_size() {
    local s=$1 mem backend dir cache
    mem=${BUDGETS%% *}
    fits_budget "$s" "$(bytes_of "$mem")" || { echo "${s}_builds_${mem} (memory)" >> "$RES/skipped.txt"; return 0; }
    cache=$(cache_mb_for "$s" "$(bytes_of "$mem")")
    for backend in $BACKENDS; do
        dir="$WORK/suite-build-$s-$backend"
        rm -rf "$dir"
        ensure_space "$s"
        # shellcheck disable=SC2046
        run_bench "${s}_build_${backend}_${mem}" "$mem" "$backend" \
            $(data_args "$s") --index "$dir" --build-only yes --exact-queries 0 \
            --cache-mb "$cache" --build-threads "$BUILD_THREADS" --progress-secs "$PROGRESS_SECS" || true
        rm -rf "$dir"
    done
}

check_inputs() {
    local b s
    for b in $BACKENDS $BUILD_BACKEND; do
        [ -x "$(bin_of "$b")" ] || die "missing $(bin_of "$b"): run make binaries"
    done
    [ -f "$BASE" ] || die "missing base file $BASE"
    [ -f "$QUERY_FILE" ] || die "missing query file $QUERY_FILE"
    for s in $SIZES; do gt_args "$s" > /dev/null || die "no ground truth for $s in $DATA (run make data)"; done
    mkdir -p "$WORK" "$RESULTS_ROOT"
}

finish() {
    "$ENV_SCRIPT" teardown > /dev/null 2>&1 || true
    python3 -I "${REPORT_SCRIPT:-$ROOT/scripts/bench-report.py}" "$RES" > /dev/null || say "report failed"
    [ -f "$RES/skipped.txt" ] && say "skipped (not enough memory): $(tr '\n' ' ' < "$RES/skipped.txt")"
    say "report: $RES/report.md"
    if [ "$FAILURES" -gt 0 ]; then
        say "$FAILURES run(s) failed: $RES/failures.txt"
        exit 1
    fi
    say "all runs finished"
}

main() {
cmd=${1:-}
case $cmd in
    binaries)
        for b in $(echo "$BACKENDS $BUILD_BACKEND" | tr ' ' '\n' | sort -u); do
            say "building riskann-bench for $b"
            CARGO_TARGET_DIR="$ROOT/target/bench/$b" cargo build -q --release --manifest-path "$ROOT/Cargo.toml" \
                -p engine --bin riskann-bench --no-default-features --features "$(features_of "$b")"
        done
        ;;
    data)
        [ -f "$BASE" ] || die "missing $BASE (see make download)"
        for s in $SIZES; do
            if gt_args "$s" > /dev/null; then say "ground truth for $s: $(gt_args "$s")"; continue; fi
            [ -f "$DATA/bigann_gnd.tar.gz" ] || die "no ground truth for $s and no $DATA/bigann_gnd.tar.gz"
            say "extracting TEXMEX ground truth for $s"
            tar -xzf "$DATA/bigann_gnd.tar.gz" -C "$DATA" "gnd/idx_$s.ivecs" "gnd/dis_$s.fvecs"
        done
        ;;
    all | search | builds)
        check_inputs
        new_results "$cmd"
        setup_env
        for s in $SIZES; do
            case $cmd in
                all) build_index "$s" && search_size "$s" || say "skipping searches of $s: its build failed" ;;
                search) search_size "$s" ;;
                builds) builds_size "$s" ;;
            esac
        done
        finish
        ;;
    indexes)
        check_inputs
        new_results indexes
        setup_env
        for s in $SIZES; do build_index "$s" || true; done
        finish
        ;;
    report)
        python3 -I "$ROOT/scripts/bench-report.py" "${2:-$RESULTS_ROOT/latest}"
        ;;
    *)
        sed -n '2,16p' "$0"
        exit 2
        ;;
esac
}

# Parsed completely before it runs: edits to this file cannot affect a run.
{ main "$@"; exit $?; }
