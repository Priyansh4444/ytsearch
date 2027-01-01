#!/usr/bin/env bash
# usage: memrun.sh <label> <binary> <index> <limit-mb|0> <requests> <passes> [ENV=VALUE ...]
# Lab script: expects this directory copied to /data/lab on a throwaway Machine, as root.
# Starts one reader in its own cgroup-v1 memory group (page cache included),
# from a dropped page cache, replays the requests and records latency and memory.
set -euo pipefail
label=$1 binary=$2 index=$3 limit=$4 requests=$5 passes=$6; shift 6
out=/data/lab/out/$label; mkdir -p "$out"
group=/sys/fs/cgroup/memory/lab-$label
mkdir -p "$group"
if [ "$limit" != 0 ]; then echo $((limit * 1024 * 1024)) > "$group/memory.limit_in_bytes"; fi
# Fly caps a volume by Machine size; shared-cpu-4x gets 8,000 IOPS and 32 MiB/s.
# THROTTLE=0 leaves the lab machine's own cap (performance-4x: 16,000 and 64 MiB/s).
io=/sys/fs/cgroup/blkio/lab-$label; mkdir -p "$io"
device=$(lsblk -no MAJ:MIN "$(findmnt -no SOURCE /data)" | head -1 | tr -d ' ')
if [ "${THROTTLE:-1}" != 0 ]; then
  echo "$device $((32 * 1024 * 1024))" > "$io/blkio.throttle.read_bps_device"
  echo "$device 8000" > "$io/blkio.throttle.read_iops_device"
fi
sync; echo 3 > /proc/sys/vm/drop_caches
port=18200
( echo $BASHPID > "$group/cgroup.procs"; echo $BASHPID > "$io/cgroup.procs"
  exec env "$@" RAW_SEARCH_BIND="[::1]:$port" RAW_SEARCH_API_KEY=perf-local RAW_SEARCH_MAX_CONCURRENT_SEARCHES=2 \
    "$binary" serve "$index" > "$out/reader.log" 2>&1 ) &
pid=$!
started=$SECONDS
until grep -q 'warmed raw generation' "$out/reader.log"; do
  if ! kill -0 $pid 2>/dev/null || [ $((SECONDS - started)) -gt 900 ]; then echo "$label: reader failed"; tail -3 "$out/reader.log"; exit 1; fi
  sleep 0.5
done
echo "$label warm_seconds=$((SECONDS - started))"
sleep 2
snapshot() { # name
  { grep -E '^(VmRSS|VmHWM|RssAnon|RssFile|RssShmem|VmSwap)' /proc/$pid/status
    grep -E '^(cache|rss|mapped_file|inactive_file|active_file|pgmajfault|pgfault) ' "$group/memory.stat"
    echo "cgroup_usage $(cat "$group/memory.usage_in_bytes")"; echo "cgroup_max_usage $(cat "$group/memory.max_usage_in_bytes")"
    echo "cgroup_failcnt $(cat "$group/memory.failcnt")"; grep -E 'oom_kill ' "$group/memory.oom_control" || true; } > "$out/mem-$1.txt"
}
snapshot start
( while kill -0 $pid 2>/dev/null; do awk '/^RssAnon/ {print $2}' /proc/$pid/status 2>/dev/null; sleep 0.2; done > "$out/anon-samples.txt" ) &
sampler=$!
echo 1 > /proc/$pid/clear_refs
python3 -I /data/lab/drive.py $port "$requests" "$passes" "$out/drive.json" "$label" | tee "$out/drive.txt"
snapshot end
sleep 12
awk '/^RssAnon/ {print $2}' /proc/$pid/status > "$out/anon-idle.txt"
python3 -I /data/lab/smaps.py $pid > "$out/smaps.txt" || true
kill $pid 2>/dev/null || true; wait $pid 2>/dev/null || true; wait $sampler 2>/dev/null || true
echo "$label anon_kb: start=$(awk '/^RssAnon/ {print $2}' "$out/mem-start.txt") end=$(awk '/^RssAnon/ {print $2}' "$out/mem-end.txt") sampled_peak=$(sort -n "$out/anon-samples.txt" | tail -1) idle_12s=$(cat "$out/anon-idle.txt") samples=$(wc -l < "$out/anon-samples.txt")"
rmdir "$group" "$io" 2>/dev/null || true
awk '{printf "%s=%s ", $1, $2} END {print ""}' "$out/mem-end.txt" | sed "s/^/$label mem: /"
