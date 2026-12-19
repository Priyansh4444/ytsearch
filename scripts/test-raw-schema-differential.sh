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
  printf '{"results":[]}\n200'
fi
MOCK
chmod +x "$tmp/bin/"*

diff_script="$script_dir/raw-schema-differential.sh"
printf '# no cases\n\n' >"$tmp/empty"
printf 'query\t\tbroken\n' >"$tmp/invalid"
for input in "$tmp/empty" "$tmp/invalid"; do
  if bash "$diff_script" "$input" index-a index-b "$tmp/out"; then
    echo "Expected invalid workload to fail: $input" >&2
    exit 1
  fi
done
[[ ! -e "$DIFF_TEST_CALLS" ]]

# A final line without LF and a blank creator must preserve the explicit page.
printf 'hello\t\tpublished_desc\t3' >"$tmp/history"
bash "$diff_script" "$tmp/history" index-a index-b "$tmp/history-out"
grep -Fx 'cases=7 identical=7 different=0 non200=0' "$tmp/history-out/summary"
grep -F 'q=hello --data-urlencode sort=published_desc --data-urlencode page=3' "$DIFF_TEST_ARGS"
if grep -Fq 'youtuber=' "$DIFF_TEST_ARGS"; then
  echo 'Unexpected creator filter for an unscoped case' >&2
  exit 1
fi

: >"$DIFF_TEST_ARGS"
bash "$diff_script" --fixture index-a index-b "$tmp/fixture-out"
grep -Fx 'cases=330 identical=330 different=0 non200=0' "$tmp/fixture-out/summary"
grep -Fq 'q=curspr --data-urlencode sort=views_desc --data-urlencode page=2 --data-urlencode youtuber=@cursor_ai' "$DIFF_TEST_ARGS"
grep -Fq 'q=react --data-urlencode sort=relevance --data-urlencode page=1 -w ' "$DIFF_TEST_ARGS"
