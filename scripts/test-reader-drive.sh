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
  const { port, searchParams } = new URL(url);
  const grouped = searchParams.get("group_by") === "video_id";
  const hits = grouped ? "grouped_hits" : "hits";
  if (process.env.READER_MOCK_MODE === "no-fetch") {
    throw new Error("invalid workload reached fetch");
  }
  const count = (counts.get(port) ?? 0) + 1;
  counts.set(port, count);
  // Warmup is call 1; the first timed pair differs, the last agrees.
  const differs = process.env.READER_MOCK_MODE === "early-diff" && port === "18122" && count === 2;
  const result = { found: differs ? 1 : 0, [hits]: [], search_time_ms: count * Number(port) };
  switch (process.env.READER_MOCK_MODE) {
    case "error-body": return new Response(JSON.stringify({ message: "synthetic failure" }));
    case "late-error":
      if (count === 2) return new Response(JSON.stringify({ message: "synthetic failure" }));
      break;
    case "negative": result.found = -1; break;
    case "fractional": result.found = 1.5; break;
    case "string-count": result.found = "0"; break;
    case "missing-hits": delete result[hits]; break;
    case "wrong-hits":
      delete result[hits];
      result[grouped ? "hits" : "grouped_hits"] = [];
      break;
    case "null-hits": result[hits] = null; break;
    case "past-end": result.found = 12; break;
    case "nonempty":
      result.found = 1;
      result[hits] = grouped
        ? [{ group_key: ["video"], found: 1, hits: [{ document: { id: "1" } }] }]
        : [{ document: { id: "1" } }];
      break;
  }
  return new Response(JSON.stringify(result));
};
MOCK
driver="$script_dir/perf/reader-drive.ts"
printf '/synthetic-search\n' >"$tmp/requests"
printf '/synthetic-search?group_by=video_id\n' >"$tmp/grouped"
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

# A valid zero-hit response, nonempty response, or page past its last hit
# is acceptable in either search mode. The count need not match page size.
for workload in "$tmp/requests" "$tmp/grouped"; do
  for mode in timing past-end nonempty; do
    READER_MOCK_MODE="$mode" run_driver "$workload" 2 18120 18122 >"$tmp/valid"
    grep -Fx 'parity: requests=1 mismatches=0' "$tmp/valid"
  done
  for mode in error-body late-error negative fractional string-count missing-hits wrong-hits null-hits; do
    status=0
    READER_MOCK_MODE="$mode" run_driver "$workload" 2 18120 18122 >"$tmp/bad-response" 2>&1 || status=$?
    [[ "$status" -ne 0 ]]
    grep -Fq 'invalid search response' "$tmp/bad-response"
    ! grep -q '^parity:' "$tmp/bad-response"
  done
done
# Single-reader mode should not report timings for an error response either.
status=0
READER_MOCK_MODE=error-body run_driver "$tmp/requests" 2 18120 >"$tmp/bad-single" 2>&1 || status=$?
[[ "$status" -ne 0 ]]
grep -Fq 'invalid search response' "$tmp/bad-single"
! grep -q '^requests=' "$tmp/bad-single"
