#!/usr/bin/env bash
# Interleaved release A/B of two index builders on one corpus.
#
#   scripts/perf/build-ab.sh <binary-A> <binary-B> [runs]
#
# Run the same binary as both A and B first: those ratios are the noise floor.
# Prints wall time, CPU, peak RSS, allocation counts and index size. Ratios
# are B/A; below 1 means B is smaller or faster.
set -euo pipefail

if [ $# -lt 2 ]; then
  sed -n '2,10p' "$0" >&2
  exit 2
fi

binary_a=$(realpath "$1")
binary_b=$(realpath "$2")
runs=${3:-5}
root=${BUILD_PERF_DIR:-$HOME/.cache/ytsearch-build-perf}
corpus=${CORPUS:-$root/corpus}
work=${BUILD_AB_WORK:-$root/ab-work}
mkdir -p "$root" "$work"

if [ ! -f "$corpus/chunks.jsonl" ] || [ ! -f "$corpus/channels.jsonl" ]; then
  python3 "$(dirname "$0")/build-corpus.py" "$corpus"
fi

alloc_so=$work/allocount.so
if [ ! -f "$alloc_so" ]; then
  cat >"$work/allocount.c" <<'EOF'
#define _GNU_SOURCE
#include <dlfcn.h>
#include <malloc.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>

static void *(*real_malloc)(size_t);
static void *(*real_calloc)(size_t, size_t);
static void *(*real_realloc)(void *, size_t);
static void (*real_free)(void *);
static atomic_ullong allocs, reallocs, bytes;

static void init(void) {
    if (!real_malloc) {
        real_malloc = dlsym(RTLD_NEXT, "malloc");
        real_calloc = dlsym(RTLD_NEXT, "calloc");
        real_realloc = dlsym(RTLD_NEXT, "realloc");
        real_free = dlsym(RTLD_NEXT, "free");
    }
}

void *malloc(size_t n) {
    init();
    void *p = real_malloc(n);
    if (p) {
        atomic_fetch_add(&allocs, 1);
        atomic_fetch_add(&bytes, n);
    }
    return p;
}

void *calloc(size_t a, size_t b) {
    init();
    void *p = real_calloc(a, b);
    if (p) {
        atomic_fetch_add(&allocs, 1);
        atomic_fetch_add(&bytes, a * b);
    }
    return p;
}

void *realloc(void *old, size_t n) {
    init();
    size_t prev = old ? malloc_usable_size(old) : 0;
    void *p = real_realloc(old, n);
    if (p) {
        atomic_fetch_add(&reallocs, 1);
        if (!old) {
            atomic_fetch_add(&allocs, 1);
            atomic_fetch_add(&bytes, n);
        } else if (n > prev) {
            atomic_fetch_add(&bytes, n - prev);
        }
    }
    return p;
}

void free(void *p) {
    init();
    if (p) real_free(p);
}

__attribute__((destructor))
static void dump(void) {
    const char *path = getenv("ALLOCOUNT_PATH");
    FILE *out = path ? fopen(path, "w") : stderr;
    if (!out) out = stderr;
    fprintf(out, "allocs=%llu reallocs=%llu bytes=%llu\n",
            (unsigned long long)atomic_load(&allocs),
            (unsigned long long)atomic_load(&reallocs),
            (unsigned long long)atomic_load(&bytes));
    if (path && out != stderr) fclose(out);
}
EOF
  cc -shared -fPIC -O2 -o "$alloc_so" "$work/allocount.c" -ldl
fi

time_bin=/usr/bin/time
if [ ! -x "$time_bin" ]; then
  echo "need /usr/bin/time for peak RSS" >&2
  exit 1
fi

measure() {
  local label=$1 binary=$2 index=$3
  rm -rf "$index"
  local time_log=$work/$label.time
  local alloc_log=$work/$label.alloc
  local report=$work/$label.json
  "$time_bin" -f "elapsed=%e user=%U sys=%S rss_kb=%M" -o "$time_log" \
    env ALLOCOUNT_PATH="$alloc_log" LD_PRELOAD="$alloc_so" \
    "$binary" build "$corpus/chunks.jsonl" "$corpus/channels.jsonl" "$index" \
    >"$report"
  local elapsed user sys rss allocs reallocs bytes index_bytes
  elapsed=$(awk -F'elapsed=| user=' '{print $2}' "$time_log")
  user=$(awk -F'user=| sys=' '{print $2}' "$time_log")
  sys=$(awk -F'sys=| rss_kb=' '{print $2}' "$time_log")
  rss=$(awk -F'rss_kb=' '{print $2}' "$time_log")
  allocs=$(awk -F'allocs=| reallocs=' '{print $2}' "$alloc_log")
  reallocs=$(awk -F'reallocs=| bytes=' '{print $2}' "$alloc_log")
  bytes=$(awk -F'bytes=' '{print $2}' "$alloc_log")
  index_bytes=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["index_bytes"])' "$report")
  printf '%s elapsed=%s user=%s sys=%s rss_kb=%s allocs=%s reallocs=%s alloc_bytes=%s index_bytes=%s\n' \
    "$label" "$elapsed" "$user" "$sys" "$rss" "$allocs" "$reallocs" "$bytes" "$index_bytes"
}

field() {
  python3 -c 'import sys
key, line = sys.argv[1], sys.argv[2]
parts = dict(item.split("=", 1) for item in line.split()[1:])
print(parts[key])' "$1" "$2"
}

median() {
  python3 -c 'import sys; xs=sorted(float(x) for x in sys.argv[1:]); value=xs[len(xs)//2]; print(f"{value:.3f}" if value < 1000 else f"{value:.0f}")' "$@"
}

ratio() {
  python3 -c 'import sys; a=float(sys.argv[1]); b=float(sys.argv[2]); print("n/a" if a==0 else f"{b/a:.3f}")' "$1" "$2"
}

a_elapsed=() a_cpu=() a_rss=() a_allocs=() a_bytes=() a_index=()
b_elapsed=() b_cpu=() b_rss=() b_allocs=() b_bytes=() b_index=()

for run in $(seq 1 "$runs"); do
  if [ $((run % 2)) -eq 1 ]; then
    order="a b"
  else
    order="b a"
  fi
  for side in $order; do
    if [ "$side" = a ]; then
      line=$(measure "a$run" "$binary_a" "$work/index-a")
      echo "$line"
      a_elapsed+=("$(field elapsed "$line")")
      a_cpu+=("$(python3 -c 'import sys; print(float(sys.argv[1])+float(sys.argv[2]))' \
        "$(field user "$line")" "$(field sys "$line")")")
      a_rss+=("$(field rss_kb "$line")")
      a_allocs+=("$(field allocs "$line")")
      a_bytes+=("$(field alloc_bytes "$line")")
      a_index+=("$(field index_bytes "$line")")
    else
      line=$(measure "b$run" "$binary_b" "$work/index-b")
      echo "$line"
      b_elapsed+=("$(field elapsed "$line")")
      b_cpu+=("$(python3 -c 'import sys; print(float(sys.argv[1])+float(sys.argv[2]))' \
        "$(field user "$line")" "$(field sys "$line")")")
      b_rss+=("$(field rss_kb "$line")")
      b_allocs+=("$(field allocs "$line")")
      b_bytes+=("$(field alloc_bytes "$line")")
      b_index+=("$(field index_bytes "$line")")
    fi
  done
done

a_elapsed_m=$(median "${a_elapsed[@]}")
b_elapsed_m=$(median "${b_elapsed[@]}")
a_cpu_m=$(median "${a_cpu[@]}")
b_cpu_m=$(median "${b_cpu[@]}")
a_rss_m=$(median "${a_rss[@]}")
b_rss_m=$(median "${b_rss[@]}")
a_allocs_m=$(median "${a_allocs[@]}")
b_allocs_m=$(median "${b_allocs[@]}")
a_bytes_m=$(median "${a_bytes[@]}")
b_bytes_m=$(median "${b_bytes[@]}")
a_index_m=$(median "${a_index[@]}")
b_index_m=$(median "${b_index[@]}")

echo "corpus: $corpus"
echo "median A: elapsed=${a_elapsed_m}s cpu=${a_cpu_m}s rss_kb=${a_rss_m} allocs=${a_allocs_m} alloc_bytes=${a_bytes_m} index_bytes=${a_index_m}"
echo "median B: elapsed=${b_elapsed_m}s cpu=${b_cpu_m}s rss_kb=${b_rss_m} allocs=${b_allocs_m} alloc_bytes=${b_bytes_m} index_bytes=${b_index_m}"
echo "ratio B/A: elapsed=$(ratio "$a_elapsed_m" "$b_elapsed_m") cpu=$(ratio "$a_cpu_m" "$b_cpu_m") rss=$(ratio "$a_rss_m" "$b_rss_m") allocs=$(ratio "$a_allocs_m" "$b_allocs_m") alloc_bytes=$(ratio "$a_bytes_m" "$b_bytes_m") index_bytes=$(ratio "$a_index_m" "$b_index_m")"
