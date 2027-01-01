#!/usr/bin/env bash
set -euo pipefail

# Checks, tests and builds the Blood packages, then runs each binary once.

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
compiler="$("$ROOT/scripts/setup-blood.sh")/blood"
out="$ROOT/target/blood"
mkdir -p "$out"
cd "$ROOT/blood"
"$compiler" check
"$compiler" lint
"$compiler" test
# The generic CPU target runs on any x86-64 Fly host.
BLOOD_CPU=generic "$compiler" build ytsearch.profile.main -o "$out/ytsearch-profile"
"$out/ytsearch-profile" --pid "$$" \
  | jq -e --argjson pid "$$" '.pid == $pid and .process_kib.VmRSS > 0' >/dev/null
"$out/ytsearch-profile" --binary "$out/ytsearch-profile" | jq -e '.instructions > 0' >/dev/null
echo "blood_packages=ok"
