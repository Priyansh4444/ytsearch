#!/usr/bin/env bash
set -euo pipefail
script_dir=$(cd -- "$(dirname -- "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT

# Preload synthetic fetch responses, never contacting a running reader.
# Bun is used in CI. Node >= 22.18 can run the same test in a local checkout.
runtime=${READER_TEST_RUNTIME:-bun}
case "$runtime" in
  bun) preload=--preload ;;
  node) preload=--import ;;
  *) echo 'READER_TEST_RUNTIME must be bun or node' >&2; exit 2 ;;
esac
cat >"$tmp/mock.mjs" <<'MOCK'
const counts = new Map();
globalThis.fetch = async (url) => {
  const { port } = new URL(url);
  if (process.env.READER_MOCK_MODE === "no-fetch") {
    throw new Error("invalid workload reached fetch");
  }
  const count = (counts.get(port) ?? 0) + 1;
  counts.set(port, count);
  // Warmup is call 1; the first timed pair differs, the last agrees.
  const differs = process.env.READER_MOCK_MODE === "early-diff" && port === "18122" && count === 2;
  return new Response(JSON.stringify({
    found: differs ? 1 : 0,
    search_time_ms: count * Number(port),
  }));
};
MOCK
driver="$script_dir/perf/reader-drive.ts"
printf '/synthetic-search\n' >"$tmp/requests"
printf ' \n\n' >"$tmp/empty"
run_driver() {
  "$runtime" "$preload" "$tmp/mock.mjs" "$driver" "$@"
}

# Timing-only differences retain parity and ordinary single-reader output.
READER_MOCK_MODE=timing run_driver "$tmp/requests" 2 18120 18122 >"$tmp/pass"
grep -Fx 'parity: requests=1 mismatches=0' "$tmp/pass"
READER_MOCK_MODE=timing run_driver "$tmp/requests" 2 18120 >"$tmp/single"
grep -Eq '^requests=1 sum_ms=' "$tmp/single"

status=0
READER_MOCK_MODE=early-diff run_driver "$tmp/requests" 2 18120 18122 >"$tmp/fail" 2>&1 || status=$?
[[ "$status" -eq 1 ]]
grep -Fx 'parity: requests=1 mismatches=1' "$tmp/fail"

expect_invalid() {
  local expected=$1 status=0
  shift
  READER_MOCK_MODE=no-fetch run_driver "$@" >"$tmp/invalid" 2>&1 || status=$?
  [[ "$status" -eq 2 ]]
  grep -Fq "$expected" "$tmp/invalid"
  ! grep -q 'invalid workload reached fetch' "$tmp/invalid"
}
for runs in 0 -1 1.5 NaN Infinity; do
  expect_invalid 'runs must be a positive integer' "$tmp/requests" "$runs" 18120 18122
done
expect_invalid 'request workload is empty' "$tmp/empty" 2 18120 18122
expect_invalid 'ports must be distinct' "$tmp/requests" 2 18120 18120
expect_invalid 'ports must be distinct' "$tmp/requests" 2 0 18122
expect_invalid 'ports must be distinct' "$tmp/requests" 2 18120 65536
