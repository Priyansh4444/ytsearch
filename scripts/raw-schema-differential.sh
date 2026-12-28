#!/usr/bin/env bash
# usage: raw-schema-differential.sh <--fixture|replay.tsv> <index-a> <index-b> <out-dir>
#
# --fixture uses the checked-in benchmark workload, without accessing Axiom.
# A historical TSV may still supply query, creator, sort and page as its first
# four columns. Both modes check relevance, newest and views on pages 1-2 for
# each query/creator pair. Historical input also retains its explicit cases.
# Timing fields are the only ones allowed to differ. Exits non-zero on any
# difference, unsuccessful transport/HTTP response, malformed response or empty workload.
# RAW_DIFF_STARTUP_TIMEOUT_SECONDS and RAW_DIFF_REQUEST_TIMEOUT_SECONDS bound waits.
# Binaries default to target/release; override with RAW_SEARCH_BIN and API_BIN.
# The readers use a local-only key and bind to loopback.
# Requires flock and the user's private runtime directory; one run per user.
set -euo pipefail

input=${1:?usage: raw-schema-differential.sh <--fixture|replay.tsv> <index-a> <index-b> <out-dir>}
index_a=${2:?missing index-a}
index_b=${3:?missing index-b}
out=${4:?missing out-dir}
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
reader_bin=${RAW_SEARCH_BIN:-$root/target/release/youtube-raw-search}
api_bin=${API_BIN:-$root/target/release/youtube-api}
key=local-schema-differential
startup_timeout=${RAW_DIFF_STARTUP_TIMEOUT_SECONDS:-120}
request_timeout=${RAW_DIFF_REQUEST_TIMEOUT_SECONDS:-60}
for timeout in "$startup_timeout" "$request_timeout"; do
  if [[ ! "$timeout" =~ ^[1-9][0-9]{0,5}$ ]]; then
    echo "Timeouts must be positive integer seconds (at most 999999)" >&2
    exit 1
  fi
done
# Fixed user-systemd units and ports are shared even across output directories.
# Keep the lock file in the user's private runtime directory; never unlink it
# (a second process could otherwise lock a different inode). The shell holds
# the open descriptor through the EXIT trap's final service cleanup.
runtime_dir=${XDG_RUNTIME_DIR:-/run/user/$EUID}
if [[ ! -d "$runtime_dir" || ! -O "$runtime_dir" || -L "$runtime_dir" ||
      "$(stat -c %a -- "$runtime_dir")" != 700 ]]; then
  echo "Schema differential requires a private user runtime directory (mode 0700)" >&2
  exit 1
fi
if ! command -v flock >/dev/null; then
  echo "Schema differential requires flock" >&2
  exit 1
fi
exec {lock_fd}>>"$runtime_dir/ytsearch-raw-schema-differential.lock"
if flock -n -E 75 "$lock_fd"; then
  :
else
  lock_status=$?
  if [[ "$lock_status" -eq 75 ]]; then
    echo "A schema differential run is already active for this user" >&2
  else
    echo "Could not lock schema differential runner" >&2
  fi
  exit "$lock_status"
fi
mkdir -p "$out"

# Generate and validate cases before touching any systemd units. The unit
# separator preserves empty creator fields when Bash reads the cases below.
mode=replay
if [[ "$input" == --fixture ]]; then
  mode=fixture
  input="$root/scripts/benchmark-search-cases.tsv"
fi
if [[ "$input" -ef "$out/cases" || "$input" -ef "$out/summary" ]]; then
  echo "Workload input must differ from generated output files" >&2
  exit 1
fi
rm -f -- "$out/summary"
if ! LC_ALL=C awk -F '\t' -v mode="$mode" '
  BEGIN { OFS = sprintf("%c", 31) }
  { sub(/\r$/, "") }
  /^[[:space:]]*$/ { next }
  mode == "fixture" && /^[[:space:]]*#/ { next }
  {
    if (mode == "fixture") {
      q = $2; creator = $3
      if (NF < 2 || NF > 3 || $1 == "") bad = 1
    } else {
      q = $1; creator = $2
      if (NF < 4 || $3 == "" || $4 !~ /^[1-9][0-9]*$/) bad = 1
    }
    if (bad || q !~ /[^[:space:]]/ || index($0, OFS)) {
      printf "Invalid %s workload at line %d\n", mode, NR > "/dev/stderr"
      exit 1
    }
    if (mode == "replay") print q, creator, $3, $4
    for (page = 1; page <= 2; page++) {
      print q, creator, "relevance", page
      print q, creator, "published_desc", page
      print q, creator, "views_desc", page
    }
  }
' <"$input" | LC_ALL=C sort -u >"$out/cases"; then
  exit 1
fi
if [[ ! -s "$out/cases" ]]; then
  echo "No search cases in $input" >&2
  exit 1
fi

units=(rawdiffreadera rawdiffreaderb rawdiffapia rawdiffapib)
stop_units() {
  systemctl --user stop "${units[@]}" 2>/dev/null || true
  systemctl --user reset-failed "${units[@]}" 2>/dev/null || true
}
trap stop_units EXIT
trap 'exit 130' INT TERM
stop_units

wait_ready() {
  local url=$1 deadline=$((SECONDS + startup_timeout))
  until curl -fsS --max-time 2 "$url" >/dev/null 2>&1; do
    if (( SECONDS >= deadline )); then
      echo "Timed out waiting for $url; see service logs in $out" >&2
      return 1
    fi
    sleep 0.5
  done
}

start_pair() { # reader-unit reader-bind index api-unit api-addr
  systemd-run --user --unit="$1" --setenv=RAW_SEARCH_BIND="$2" \
    --setenv=RAW_SEARCH_API_KEY="$key" \
    -p StandardOutput=file:"$out/$1.log" -p StandardError=file:"$out/$1.log" \
    "$reader_bin" serve "$3" >/dev/null
  wait_ready "http://$2/health"
  systemd-run --user --unit="$4" --setenv=RAW_SEARCH_API_URL="http://$2" \
    --setenv=RAW_SEARCH_API_KEY="$key" --setenv=YTSEARCH_API_ADDR="$5" \
    --setenv=YTSEARCH_SEARCH_RATE_LIMIT_PER_MINUTE=0 \
    --setenv=YTSEARCH_ENGAGEMENT_SORTS=true \
    -p StandardOutput=file:"$out/$4.log" -p StandardError=file:"$out/$4.log" \
    "$api_bin" >/dev/null
  wait_ready "http://$5/api/health"
}
start_pair rawdiffreadera '[::1]:18118' "$index_a" rawdiffapia 127.0.0.1:18210
start_pair rawdiffreaderb '[::1]:18119' "$index_b" rawdiffapib 127.0.0.1:18211

# Parse exactly one JSON response with the expected search-result envelope.
# Do not substitute raw response text on parse failure: two equal errors do
# not constitute parity.
normalize_response() {
  jq -ceSs '
    if length != 1 then error("expected one JSON response") else .[0] end |
    if type == "object" and (.videos | type == "array") and
       (.total_videos | type == "number") and (.total_moments | type == "number")
    then del(.. | .time_to_first_result_ms?, .search_time_ms?)
    else error("invalid search response")
    end
  '
}
cases=0 identical=0 different=0 failed=0 invalid=0 transport=0
record_issue() {
  jq -nc --arg q "$q" --arg creator "$creator" --arg sort "$sort" --arg page "$page" \
    --arg reason "$1" '{q:$q,creator:$creator,sort:$sort,page:$page,reason:$reason}' \
    >>"$out/differences.jsonl"
}
: >"$out/differences.jsonl"
while IFS=$'\x1f' read -r q creator sort page; do
  cases=$((cases + 1))
  args=(-sS -G --max-time "$request_timeout" --data-urlencode "q=$q" --data-urlencode "sort=$sort" --data-urlencode "page=$page")
  [ -n "$creator" ] && args+=(--data-urlencode "youtuber=$creator")
  if ! response_a=$(curl "${args[@]}" -w '\n%{http_code}' http://127.0.0.1:18210/api/search) ||
     ! response_b=$(curl "${args[@]}" -w '\n%{http_code}' http://127.0.0.1:18211/api/search); then
    transport=$((transport + 1))
    record_issue transport
    continue
  fi
  status_a=${response_a##*$'\n'} status_b=${response_b##*$'\n'}
  if [[ "$status_a" != 200 || "$status_b" != 200 ]]; then
    failed=$((failed + 1))
    record_issue non200
    continue
  fi
  if ! body_a=$(printf '%s\n' "${response_a%$'\n'*}" | normalize_response 2>/dev/null) ||
     ! body_b=$(printf '%s\n' "${response_b%$'\n'*}" | normalize_response 2>/dev/null); then
    invalid=$((invalid + 1))
    record_issue invalid_response
    continue
  fi
  if [[ "$body_a" == "$body_b" ]]; then
    identical=$((identical + 1))
  else
    different=$((different + 1))
    if [ "$different" -le 5 ]; then
      printf '%s\n' "$body_a" | jq -S . >"$out/a-$different.json" 2>/dev/null || true
      printf '%s\n' "$body_b" | jq -S . >"$out/b-$different.json" 2>/dev/null || true
    fi
    record_issue different
  fi
done <"$out/cases"

echo "cases=$cases identical=$identical different=$different non200=$failed invalid=$invalid transport=$transport" | tee "$out/summary"
[[ "$cases" -gt 0 && "$identical" -eq "$cases" ]]
