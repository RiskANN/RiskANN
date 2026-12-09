#!/usr/bin/env bash
# bench-env.sh: benchmark environment for ONE machine, the maintainer's laptop.
#
#   CPU     AMD Ryzen 7 7435HS, 8 cores / 16 threads (SMT pairs 0-1, 2-3, ...)
#   RAM     24 GiB, zram swap (~23 GiB)
#   Disk    Micron MTFDKCD512QFM 512 GB NVMe (nvme0n1), btrfs on /,
#           mounted compress=zstd:4,discard=async
#   OS      Gentoo, OpenRC (no systemd), cgroup v2 unified at /sys/fs/cgroup,
#           user in group `cgroup` (may create cgroups without root)
#
# On another machine, copy this directory and change the settings block.
#
# What it does
#   setup     Create the cgroup (memory limit, swap off) and the work
#             directory (btrfs compression off), then run `check`.
#   check     Report CPU frequency policy, power, swap, mount options, and
#             disk traffic from other programs over 5 s (with the top
#             writers among your own processes).
#   run       Run one command inside a fresh child cgroup and record, next
#             to the bench output: the cgroup's peak memory and memory
#             events, its own disk I/O (io.stat), the whole device's I/O
#             (/sys/block/<dev>/stat), and the difference ("foreign" I/O
#             from other programs). A 1 s time series is kept in /dev/shm
#             during the run, so recording does not use the disk under test.
#   status    Show the cgroup and its limits.
#   drop-cache FILE...  Evict the files' pages from the kernel page cache
#             (posix_fadvise DONTNEED; no root needed), so the next run
#             does not start with a cache left by the previous one.
#   teardown  Remove the cgroup (and the /dev/shm scratch files).
#
# Usage
#   scripts/hw-ryzen7435hs-micron512/bench-env.sh setup
#   scripts/hw-ryzen7435hs-micron512/bench-env.sh run --out bench_results/x -- \
#       target/release/riskann-bench run ... --work-dir ~/.work/riskann-work --out bench_results/x
#   scripts/hw-ryzen7435hs-micron512/bench-env.sh teardown
#
# Settings can be overridden with the environment variables below.

set -euo pipefail

# ---- settings for this machine --------------------------------------------
DEVICE=${RISKANN_BENCH_DEVICE:-nvme0n1}             # block device under test
MEM_LIMIT=${RISKANN_BENCH_MEM:-16G}                 # RAM budget for the run
CGROUP=${RISKANN_BENCH_CGROUP:-/sys/fs/cgroup/riskann}
WORK_DIR=${RISKANN_BENCH_WORK:-$HOME/.work/riskann-work}  # collections go here
CPUS=${RISKANN_BENCH_CPUS:-}                        # e.g. "2-15"; empty = no pinning
RUN_MEM=${RISKANN_BENCH_RUN_MEM:-}                  # per-run memory.max (<= MEM_LIMIT); empty = MEM_LIMIT
SAMPLE_SECS=${RISKANN_BENCH_SAMPLE_SECS:-1}
SCRATCH=/dev/shm/riskann-bench-env                  # RAM-backed, not the disk under test
FOREIGN_WARN_MIBS=${RISKANN_BENCH_FOREIGN_WARN_MIBS:-1}  # warn above this foreign MiB/s
# ---------------------------------------------------------------------------

die() { echo "bench-env: $*" >&2; exit 1; }
note() { echo "bench-env: $*" >&2; }

devstat() {  # prints: read_sectors write_sectors read_ios write_ios busy_ms
    local rio rm rs rt wio wm ws wt inflight busy rest
    read -r rio rm rs rt wio wm ws wt inflight busy rest < "/sys/block/$DEVICE/stat"
    echo "$rs $ws $rio $wio $busy"
}

majmin() { cat "/sys/block/$DEVICE/dev"; }

iostat_of() {  # cgroup dir -> "rbytes wbytes rios wios" for $DEVICE (0s if none yet)
    local mm line r=0 w=0 ri=0 wi=0 kv
    mm=$(majmin)
    line=$(grep "^$mm " "$1/io.stat" 2>/dev/null || true)
    for kv in $line; do
        case $kv in
            rbytes=*) r=${kv#*=} ;; wbytes=*) w=${kv#*=} ;;
            rios=*) ri=${kv#*=} ;; wios=*) wi=${kv#*=} ;;
        esac
    done
    echo "$r $w $ri $wi"
}

event_of() { awk -v k="$2" '$1==k {print $2; f=1} END {if (!f) print 0}' "$1/memory.events"; }

to_bytes() {  # 16G / 512M / plain bytes
    local v=$1
    case $v in
        *G) echo $(( ${v%G} << 30 )) ;; *M) echo $(( ${v%M} << 20 )) ;;
        *K) echo $(( ${v%K} << 10 )) ;; *) echo "$v" ;;
    esac
}

readf() { cat "$1" 2>/dev/null || echo "n/a"; }

env_json() {  # environment facts as a JSON object body (no braces)
    local cpu0=/sys/devices/system/cpu/cpu0/cpufreq
    printf '"kernel": "%s", ' "$(uname -r)"
    printf '"cpu_model": "%s", ' "$(awk -F': ' '/model name/ {print $2; exit}' /proc/cpuinfo)"
    printf '"governor": "%s", ' "$(readf $cpu0/scaling_governor)"
    printf '"energy_performance_preference": "%s", ' "$(readf $cpu0/energy_performance_preference)"
    printf '"boost": "%s", ' "$(readf /sys/devices/system/cpu/cpufreq/boost)"
    printf '"ac_online": "%s", ' "$(cat /sys/class/power_supply/AC*/online 2>/dev/null | head -1 || echo n/a)"
    printf '"swap_devices": %s, ' "$(($(wc -l < /proc/swaps) - 1))"
    printf '"io_scheduler": "%s", ' "$(readf /sys/block/$DEVICE/queue/scheduler)"
    printf '"device_model": "%s", ' "$(readf /sys/block/$DEVICE/device/model | sed 's/ *$//')"
    printf '"work_dir": "%s", ' "$WORK_DIR"
    printf '"work_dir_mount_options": "%s", ' "$(findmnt -no OPTIONS --target "$WORK_DIR" 2>/dev/null || echo n/a)"
    printf '"work_dir_attrs": "%s", ' "$(lsattr -d "$WORK_DIR" 2>/dev/null | awk '{print $1}' || echo n/a)"
    printf '"cpus_pinned": "%s"' "${CPUS:-none}"
}

cmd_check() {
    local cpu0=/sys/devices/system/cpu/cpu0/cpufreq
    echo "CPU        $(awk -F': ' '/model name/ {print $2; exit}' /proc/cpuinfo), $(nproc) logical CPUs"
    echo "governor   $(readf $cpu0/scaling_governor), EPP $(readf $cpu0/energy_performance_preference), boost $(readf /sys/devices/system/cpu/cpufreq/boost)"
    echo "AC power   $(cat /sys/class/power_supply/AC*/online 2>/dev/null | head -1 || echo n/a)"
    echo "swap       $(($(wc -l < /proc/swaps) - 1)) device(s); runs set memory.swap.max=0"
    echo "device     $DEVICE ($(readf /sys/block/$DEVICE/device/model | sed 's/ *$//')), scheduler $(readf /sys/block/$DEVICE/queue/scheduler)"
    if [ -d "$WORK_DIR" ]; then
        echo "work dir   $WORK_DIR [$(lsattr -d "$WORK_DIR" | awk '{print $1}')] on $(findmnt -no FSTYPE,OPTIONS --target "$WORK_DIR")"
    else
        echo "work dir   $WORK_DIR (missing: run setup)"
    fi
    [ "$(readf $cpu0/energy_performance_preference)" = performance ] ||
        note "EPP is not 'performance': clock speed varies with load (see AGENTS.md, bench environment)"

    # Disk traffic from everything on the machine for 5 s, plus own top writers.
    local a b secs=5
    a=$(devstat)
    declare -A w0
    local p v
    for p in /proc/[0-9]*; do
        v=$(awk '/^write_bytes/ {print $2}' "$p/io" 2>/dev/null) && w0[${p#/proc/}]=$v
    done
    sleep $secs
    b=$(devstat)
    set -- $a $b
    local rmib wmib busy
    rmib=$(awk -v x="$1" -v y="$6" -v s=$secs 'BEGIN {printf "%.2f", (y-x)*512/1048576/s}')
    wmib=$(awk -v x="$2" -v y="$7" -v s=$secs 'BEGIN {printf "%.2f", (y-x)*512/1048576/s}')
    busy=$(awk -v x="$5" -v y="${10}" -v s=$secs 'BEGIN {printf "%.1f", (y-x)/(s*10)}')
    echo "traffic    over ${secs}s: read $rmib MiB/s, write $wmib MiB/s, device busy $busy %"
    echo "top writers among your processes (bytes dirtied in ${secs}s):"
    for p in "${!w0[@]}"; do
        v=$(awk '/^write_bytes/ {print $2}' "/proc/$p/io" 2>/dev/null) || continue
        if [ $((v - w0[$p])) -gt 0 ]; then echo "$((v - w0[$p])) $p $(cat "/proc/$p/comm" 2>/dev/null)"; fi
    done | sort -rn | head -5 | awk '{printf "  %8.2f MiB  pid %-8s %s\n", $1/1048576, $2, $3}'
    awk -v w="$wmib" -v r="$rmib" -v t="$FOREIGN_WARN_MIBS" 'BEGIN {exit !(w+r > t)}' &&
        note "other programs use the disk (> $FOREIGN_WARN_MIBS MiB/s): close them before measuring"
    return 0
}

cmd_setup() {
    grep -q ' /sys/fs/cgroup cgroup2 ' /proc/mounts || die "cgroup v2 is not mounted at /sys/fs/cgroup"
    grep -qw memory /sys/fs/cgroup/cgroup.subtree_control || die "memory controller not enabled at the root"
    mkdir -p "$CGROUP" || die "cannot create $CGROUP (need write access to /sys/fs/cgroup)"
    echo "+memory +io +cpuset" > "$CGROUP/cgroup.subtree_control"
    to_bytes "$MEM_LIMIT" > "$CGROUP/memory.max"
    echo 0 > "$CGROUP/memory.swap.max"
    mkdir -p "$WORK_DIR" "$SCRATCH"
    # btrfs compresses buffered/mmap writes but not O_DIRECT ones, which skews
    # backend comparisons; +m turns compression off for new files here.
    if [ "$(findmnt -no FSTYPE --target "$WORK_DIR")" = btrfs ]; then
        chattr +m "$WORK_DIR" || note "could not disable compression on $WORK_DIR"
    fi
    echo "cgroup     $CGROUP: memory.max $(cat "$CGROUP/memory.max"), memory.swap.max $(cat "$CGROUP/memory.swap.max")"
    cmd_check
}

cmd_status() {
    if [ ! -d "$CGROUP" ]; then echo "no cgroup at $CGROUP (run setup)"; return 0; fi
    echo "cgroup $CGROUP: memory.max $(cat "$CGROUP/memory.max"), swap.max $(cat "$CGROUP/memory.swap.max"), memory.current $(cat "$CGROUP/memory.current")"
    local c
    for c in "$CGROUP"/run-*; do [ -d "$c" ] && echo "  child $(basename "$c"): procs $(wc -l < "$c/cgroup.procs")"; done
    return 0
}

cmd_drop_cache() {
    [ $# -gt 0 ] || die "drop-cache needs files"
    python3 -I - "$@" <<'PY'
import os, sys
for path in sys.argv[1:]:
    try:
        fd = os.open(path, os.O_RDONLY)
        try:
            os.fsync(fd)  # dirty pages cannot be dropped
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        finally:
            os.close(fd)
    except OSError as e:
        print(f"bench-env: drop-cache {path}: {e}", file=sys.stderr)
PY
}

cmd_teardown() {
    local c
    if [ -d "$CGROUP" ]; then
        for c in "$CGROUP"/run-*; do
            [ -d "$c" ] || continue
            [ -s "$c/cgroup.procs" ] && die "$c still has processes: $(tr '\n' ' ' < "$c/cgroup.procs")"
            rmdir "$c"
        done
        rmdir "$CGROUP"
        echo "removed $CGROUP"
    fi
    rm -rf "$SCRATCH"
    echo "work dir $WORK_DIR kept (delete it yourself if you no longer need the collections)"
}

sampler() {  # child dir, csv path
    local child=$1 csv=$2 t0 now d io mem
    t0=$(date +%s.%N)
    echo "t_secs,dev_read_bytes,dev_write_bytes,dev_busy_ms,cg_read_bytes,cg_write_bytes,cg_memory_bytes" > "$csv"
    while :; do
        now=$(date +%s.%N)
        d=$(devstat); io=$(iostat_of "$child"); mem=$(cat "$child/memory.current" 2>/dev/null || echo 0)
        set -- $d $io
        echo "$(awk -v a="$now" -v b="$t0" 'BEGIN {printf "%.2f", a-b}'),$(($1*512)),$(($2*512)),$5,$6,$7,$mem" >> "$csv"
        sleep "$SAMPLE_SECS"
    done
}

cmd_run() {
    local out=bench_results label=run
    while [ $# -gt 0 ]; do
        case $1 in
            --out) out=$2; shift 2 ;;
            --label) label=$2; shift 2 ;;
            --) shift; break ;;
            *) die "unknown run option $1 (usage: run [--out DIR] [--label NAME] -- COMMAND...)" ;;
        esac
    done
    [ $# -gt 0 ] || die "run needs a command after --"
    [ -d "$CGROUP" ] || die "no cgroup at $CGROUP: run setup first"
    mkdir -p "$out" "$SCRATCH"

    local stamp child csv cmdline
    cmdline=$(printf '%s ' "$@" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' -e 's/ $//')
    stamp=$(date +%Y%m%dT%H%M%S)
    child="$CGROUP/run-$stamp-$$"
    csv="$SCRATCH/$label-$stamp.csv"
    mkdir "$child"
    if [ -n "$CPUS" ]; then echo "$CPUS" > "$child/cpuset.cpus"; fi
    if [ -n "$RUN_MEM" ]; then
        to_bytes "$RUN_MEM" > "$child/memory.max"
        echo 0 > "$child/memory.swap.max"
    fi

    local sampler_pid=
    cleanup() {
        if [ -n "$sampler_pid" ]; then
            kill "$sampler_pid" 2>/dev/null || true
            wait "$sampler_pid" 2>/dev/null || true
        fi
        sampler_pid=
        return 0
    }
    trap cleanup EXIT INT TERM

    local d0 t0 rc
    d0=$(devstat); t0=$(date +%s.%N)
    sampler "$child" "$csv" &
    sampler_pid=$!
    set +e
    bash -c 'echo $$ > "$1/cgroup.procs" && shift && exec "$@"' _ "$child" "$@"
    rc=$?
    set -e
    local t1 d1 io peak
    t1=$(date +%s.%N); d1=$(devstat); io=$(iostat_of "$child")
    peak=$(cat "$child/memory.peak")
    local run_max
    run_max=$(sed 's/^max$/null/' "$child/memory.max")
    local ev_max ev_oom ev_kill ev_high cpu_us
    ev_max=$(event_of "$child" max); ev_oom=$(event_of "$child" oom)
    ev_kill=$(event_of "$child" oom_kill); ev_high=$(event_of "$child" high)
    cpu_us=$(awk '$1=="usage_usec" {print $2}' "$child/cpu.stat")
    cleanup
    trap - EXIT INT TERM

    set -- $d0 $d1 $io
    local dr=$((($6 - $1) * 512)) dw=$((($7 - $2) * 512)) dri=$(($8 - $3)) dwi=$(($9 - $4)) busy=$((${10} - $5))
    local cr=${11} cw=${12} cri=${13} cwi=${14}
    local wall fr fw
    wall=$(awk -v a="$t1" -v b="$t0" 'BEGIN {printf "%.3f", a-b}')
    fr=$((dr > cr ? dr - cr : 0)); fw=$((dw > cw ? dw - cw : 0))

    local json="$out/env-$label-$stamp.json"
    cp "$csv" "$out/" && rm -f "$csv"
    cat > "$json" <<EOF
{
  "label": "$label",
  "command": "$cmdline",
  "started": "$stamp",
  "wall_secs": $wall,
  "exit_code": $rc,
  "cgroup": {
    "memory_max_bytes": $(cat "$CGROUP/memory.max" | sed 's/^max$/null/'),
    "run_memory_max_bytes": ${run_max:-null},
    "memory_swap_max": "$(cat "$CGROUP/memory.swap.max")",
    "memory_peak_bytes": $peak,
    "memory_events": {"max": $ev_max, "high": $ev_high, "oom": $ev_oom, "oom_kill": $ev_kill},
    "cpu_usage_secs": $(awk -v u="$cpu_us" 'BEGIN {printf "%.3f", u/1e6}'),
    "io": {"read_bytes": $cr, "write_bytes": $cw, "read_ios": $cri, "write_ios": $cwi}
  },
  "device": {
    "name": "$DEVICE",
    "read_bytes": $dr, "write_bytes": $dw, "read_ios": $dri, "write_ios": $dwi,
    "busy_ms": $busy,
    "utilization": $(awk -v b="$busy" -v w="$wall" 'BEGIN {printf "%.4f", (w > 0 ? b/(w*1000) : 0)}')
  },
  "foreign": {
    "read_bytes": $fr, "write_bytes": $fw,
    "mib_per_sec": $(awk -v r="$fr" -v w="$fw" -v s="$wall" 'BEGIN {printf "%.3f", (s > 0 ? (r+w)/1048576/s : 0)}')
  },
  "samples_csv": "$(basename "$csv")",
  "environment": { $(env_json) }
}
EOF
    rmdir "$child" 2>/dev/null || note "child cgroup $child not removed yet (teardown removes it)"

    awk -v p="$peak" -v cr="$cr" -v cw="$cw" -v fr="$fr" -v fw="$fw" -v w="$wall" -v m="$ev_max" -v k="$ev_kill" 'BEGIN {
        printf "bench-env: %.1f s, cgroup peak %.0f MiB, own I/O read %.1f MiB write %.1f MiB, foreign read %.1f MiB write %.1f MiB (%.2f MiB/s)\n",
            w, p/1048576, cr/1048576, cw/1048576, fr/1048576, fw/1048576, (w > 0 ? (fr+fw)/1048576/w : 0)
        if (m > 0) printf "bench-env: memory limit reached %d times (reclaim under the limit)\n", m
        if (k > 0) printf "bench-env: OOM kills: %d\n", k
    }' >&2
    awk -v fr="$fr" -v fw="$fw" -v s="$wall" -v t="$FOREIGN_WARN_MIBS" 'BEGIN {exit !(s > 0 && (fr+fw)/1048576/s > t)}' &&
        note "WARNING: foreign disk traffic above $FOREIGN_WARN_MIBS MiB/s during the run; repeat it on a quiet machine"
    echo "bench-env: wrote $json" >&2
    return $rc
}

# Parsed completely before it runs: edits to this file cannot affect a run.
{
case ${1:-} in
    setup) cmd_setup ;;
    check) cmd_check ;;
    status) cmd_status ;;
    teardown) cmd_teardown ;;
    run) shift; cmd_run "$@" ;;
    drop-cache) shift; cmd_drop_cache "$@" ;;
    *) sed -n '2,40p' "$0"; exit 2 ;;
esac
exit $?
}
