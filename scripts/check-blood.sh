#!/usr/bin/env bash
set -euo pipefail

# Checks, tests and builds the Blood packages, then runs each binary once.

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
if ! command -v blood >/dev/null; then
  echo "missing Blood: export PATH=\"\$(scripts/setup-blood.sh):\$PATH\"" >&2
  exit 1
fi
out="$ROOT/target/blood"
mkdir -p "$out"
cd "$ROOT/blood"
blood check
blood lint
blood test
# The generic CPU target runs on any x86-64 Fly host.
BLOOD_CPU=generic blood build ytsearch.profile.main -o "$out/ytsearch-profile"
"$out/ytsearch-profile" --pid "$$" \
  | jq -e --argjson pid "$$" '.pid == $pid and .process_kib.VmRSS > 0' >/dev/null
"$out/ytsearch-profile" --binary "$out/ytsearch-profile" | jq -e '.instructions > 0' >/dev/null
echo "blood_packages=ok"
