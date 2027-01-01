#!/usr/bin/env bash
set -euo pipefail
script_dir=$(cd -- "$(dirname -- "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
mkdir "$tmp/bin"
mkdir -m 700 "$tmp/runtime"
export XDG_RUNTIME_DIR="$tmp/runtime"
export DIFF_TEST_STARTED="$tmp/started"
export DIFF_TEST_RELEASE="$tmp/release"
export DIFF_TEST_CLEANUP_STARTED="$tmp/cleanup-started"
export DIFF_TEST_CLEANUP_RELEASE="$tmp/cleanup-release"
export DIFF_TEST_CALLS="$tmp/calls"
export DIFF_TEST_ARGS="$tmp/args"
export PATH="$tmp/bin:$PATH"
cat >"$tmp/bin/systemctl" <<'MOCK'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$DIFF_TEST_CALLS"
if [[ "${DIFF_TEST_MODE:-valid}" == hold && "$*" == "--user stop "* && -e "$DIFF_TEST_RELEASE" ]]; then
  touch "$DIFF_TEST_CLEANUP_STARTED"
  for ((i=0; i<200; i++)); do
    [[ -e "$DIFF_TEST_CLEANUP_RELEASE" ]] && break
    sleep 0.05
  done
  [[ -e "$DIFF_TEST_CLEANUP_RELEASE" ]]
fi
MOCK
cp "$tmp/bin/systemctl" "$tmp/bin/systemd-run"
cat >"$tmp/bin/curl" <<'MOCK'
#!/usr/bin/env bash
if [[ "$*" == */api/search ]]; then
  printf '%s\n' "$*" >>"$DIFF_TEST_ARGS"
  valid='{"videos":[],"total_videos":0,"total_moments":0}'
  case "${DIFF_TEST_MODE:-valid}" in
    hold)
      if [[ ! -e "$DIFF_TEST_STARTED" ]]; then
        touch "$DIFF_TEST_STARTED"
        for ((i=0; i<200; i++)); do
          [[ -e "$DIFF_TEST_RELEASE" ]] && break
          sleep 0.05
        done
        [[ -e "$DIFF_TEST_RELEASE" ]] || exit 28
      fi
      printf '%s\n200' "$valid" ;;
    valid) printf '%s\n200' "$valid" ;;
    timing)
      if [[ "$*" == *18210/api/search ]]; then
        printf '{"videos":[],"total_videos":0,"total_moments":0,"time_to_first_result_ms":42}\n200'
      else
        printf '{"time_to_first_result_ms":12,"total_moments":0,"total_videos":0,"videos":[]}\n200'
      fi ;;
    malformed) printf 'not-json\n200' ;;
    empty) printf '\n200' ;;
    wrong-shape) printf '{}\n200' ;;
    multi) printf '%s\n%s\n200' "$valid" "$valid" ;;
    non200) printf '%s\n503' "$valid" ;;
    transport) exit 28 ;;
    mismatch)
      if [[ "$*" == *18210/api/search ]]; then
        printf '%s\n200' "$valid"
      else
        printf '{"videos":[],"total_videos":1,"total_moments":0}\n200'
      fi ;;
  esac
elif [[ "${DIFF_TEST_MODE:-valid}" == health-fail ]]; then
  exit 7
fi
MOCK
chmod +x "$tmp/bin/"*

diff_script="$script_dir/raw-schema-differential.sh"
# Refuse a runtime directory that is not private before touching units.
mkdir -m 755 "$tmp/not-private"
if XDG_RUNTIME_DIR="$tmp/not-private" bash "$diff_script" --fixture index-a index-b "$tmp/insecure-out"; then
  echo 'Expected non-private runtime directory to fail' >&2
  exit 1
fi
[[ ! -e "$DIFF_TEST_CALLS" && ! -e "$tmp/insecure-out" ]]
printf ' \n\n' >"$tmp/empty"
printf 'query\t\tbroken\n' >"$tmp/invalid"
for input in "$tmp/empty" "$tmp/invalid"; do
  if bash "$diff_script" "$input" index-a index-b "$tmp/out"; then
    echo "Expected invalid workload to fail: $input" >&2
    exit 1
  fi
done
[[ ! -e "$DIFF_TEST_CALLS" ]]

# Replay rows are searches even when they start with a hash. Preserve the
# explicit page, blank creator and final line without LF.
printf '#include\t\trelevance\t1\nhello\t\tpublished_desc\t3' >"$tmp/history"
bash "$diff_script" "$tmp/history" index-a index-b "$tmp/history-out"
grep -Fx 'cases=13 identical=13 different=0 non200=0 invalid=0 transport=0' "$tmp/history-out/summary"
grep -Fq 'q=#include --data-urlencode sort=relevance --data-urlencode page=1' "$DIFF_TEST_ARGS"
grep -F 'q=hello --data-urlencode sort=published_desc --data-urlencode page=3' "$DIFF_TEST_ARGS"
if grep -Fq 'youtuber=' "$DIFF_TEST_ARGS"; then
  echo 'Unexpected creator filter for an unscoped case' >&2
  exit 1
fi

: >"$DIFF_TEST_ARGS"
bash "$diff_script" --fixture index-a index-b "$tmp/fixture-out"
grep -Fx 'cases=330 identical=330 different=0 non200=0 invalid=0 transport=0' "$tmp/fixture-out/summary"
grep -Fq 'q=curspr --data-urlencode sort=views_desc --data-urlencode page=2 --data-urlencode youtuber=@cursor_ai' "$DIFF_TEST_ARGS"
grep -Fq 'q=react --data-urlencode sort=relevance --data-urlencode page=1 -w ' "$DIFF_TEST_ARGS"

# Equal error bodies must fail rather than count as identical responses.
printf 'fixture\t\trelevance\t1\n' >"$tmp/one-case"
for mode in malformed empty wrong-shape multi non200 transport mismatch; do
  if DIFF_TEST_MODE="$mode" bash "$diff_script" "$tmp/one-case" index-a index-b "$tmp/result-$mode"; then
    echo "Expected $mode to fail parity" >&2
    exit 1
  fi
  case "$mode" in
    malformed|empty|wrong-shape|multi) expected='different=0 non200=0 invalid=6 transport=0' ;;
    non200) expected='different=0 non200=6 invalid=0 transport=0' ;;
    transport) expected='different=0 non200=0 invalid=0 transport=6' ;;
    mismatch) expected='different=6 non200=0 invalid=0 transport=0' ;;
  esac
  grep -Fx "cases=6 identical=0 $expected" "$tmp/result-$mode/summary"
  [[ "$(wc -l <"$tmp/result-$mode/differences.jsonl")" -eq 6 ]]
done
DIFF_TEST_MODE=timing bash "$diff_script" "$tmp/one-case" index-a index-b "$tmp/timing"
grep -Fx 'cases=6 identical=6 different=0 non200=0 invalid=0 transport=0' "$tmp/timing/summary"

# Unavailable services must not hang or leave a prior successful summary.
mkdir "$tmp/health-fail"
printf 'old success\n' >"$tmp/health-fail/summary"
if DIFF_TEST_MODE=health-fail RAW_DIFF_STARTUP_TIMEOUT_SECONDS=1 \
    bash "$diff_script" "$tmp/one-case" index-a index-b "$tmp/health-fail"; then
  echo 'Expected unavailable reader to fail startup' >&2
  exit 1
fi
[[ ! -e "$tmp/health-fail/summary" ]]

# Different output directories still use the same fixed units and ports.
# Pause one invocation after startup; a second must fail before it touches
# output files or sends any commands to systemd. The first remains healthy.
DIFF_TEST_MODE=hold bash "$diff_script" "$tmp/one-case" index-a index-b "$tmp/parallel-first" &
first_pid=$!
for ((i=0; i<200; i++)); do
  [[ -e "$DIFF_TEST_STARTED" ]] && break
  sleep 0.05
done
[[ -e "$DIFF_TEST_STARTED" ]]
cp "$DIFF_TEST_CALLS" "$tmp/calls-before"
if bash "$diff_script" "$tmp/one-case" index-a index-b "$tmp/parallel-second" \
    >"$tmp/parallel-second.log" 2>&1; then
  echo 'Expected parallel invocation to fail' >&2
  exit 1
fi
grep -F 'A schema differential run is already active' "$tmp/parallel-second.log"
cmp "$tmp/calls-before" "$DIFF_TEST_CALLS"
[[ ! -e "$tmp/parallel-second" ]]
touch "$DIFF_TEST_RELEASE"
# The lock must remain held while the EXIT trap stops the fixed units.
for ((i=0; i<200; i++)); do
  [[ -e "$DIFF_TEST_CLEANUP_STARTED" ]] && break
  sleep 0.05
done
[[ -e "$DIFF_TEST_CLEANUP_STARTED" ]]
cp "$DIFF_TEST_CALLS" "$tmp/calls-before"
if bash "$diff_script" "$tmp/one-case" index-a index-b "$tmp/parallel-cleanup" \
    >"$tmp/parallel-cleanup.log" 2>&1; then
  echo 'Expected invocation during cleanup to fail' >&2
  exit 1
fi
grep -F 'A schema differential run is already active' "$tmp/parallel-cleanup.log"
cmp "$tmp/calls-before" "$DIFF_TEST_CALLS"
[[ ! -e "$tmp/parallel-cleanup" ]]
touch "$DIFF_TEST_CLEANUP_RELEASE"
wait "$first_pid"
grep -Fx 'cases=6 identical=6 different=0 non200=0 invalid=0 transport=0' "$tmp/parallel-first/summary"

# A successful invocation releases its lock; prior negative cases also
# implicitly verify release after errors (including failed health checks).
bash "$diff_script" "$tmp/one-case" index-a index-b "$tmp/parallel-after"
grep -Fx 'cases=6 identical=6 different=0 non200=0 invalid=0 transport=0' "$tmp/parallel-after/summary"

# SIGTERM during a request must still run cleanup and release the lock.
rm "$DIFF_TEST_STARTED" "$DIFF_TEST_RELEASE"
DIFF_TEST_MODE=hold bash "$diff_script" "$tmp/one-case" index-a index-b "$tmp/interrupted" &
first_pid=$!
for ((i=0; i<200; i++)); do
  [[ -e "$DIFF_TEST_STARTED" ]] && break
  sleep 0.05
done
[[ -e "$DIFF_TEST_STARTED" ]]
kill -TERM "$first_pid"
touch "$DIFF_TEST_RELEASE"
status=0
wait "$first_pid" || status=$?
[[ "$status" -eq 130 ]]
[[ ! -e "$tmp/interrupted/summary" ]]
bash "$diff_script" "$tmp/one-case" index-a index-b "$tmp/after-interrupt"
grep -Fx 'cases=6 identical=6 different=0 non200=0 invalid=0 transport=0' "$tmp/after-interrupt/summary"
