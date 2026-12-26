#!/usr/bin/env bash
set -euo pipefail
script_dir=$(cd -- "$(dirname -- "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
mkdir "$tmp/bin"
export DIFF_TEST_CALLS="$tmp/calls"
export DIFF_TEST_ARGS="$tmp/args"
export PATH="$tmp/bin:$PATH"
cat >"$tmp/bin/systemctl" <<'MOCK'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$DIFF_TEST_CALLS"
MOCK
cp "$tmp/bin/systemctl" "$tmp/bin/systemd-run"
cat >"$tmp/bin/curl" <<'MOCK'
#!/usr/bin/env bash
if [[ "$*" == */api/search ]]; then
  printf '%s\n' "$*" >>"$DIFF_TEST_ARGS"
  valid='{"videos":[],"total_videos":0,"total_moments":0}'
  case "${DIFF_TEST_MODE:-valid}" in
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
