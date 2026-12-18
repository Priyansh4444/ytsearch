#!/usr/bin/env sh
# Builds a base ref and the working tree, serves both, and runs
# scripts/perf-trace.ts against them. Needs Chromium (bunx playwright install
# chromium, or PLAYWRIGHT_CHROMIUM_PATH) and python3 for the static servers.
#
#   scripts/perf-trace.sh                 # origin/master against the working tree
#   scripts/perf-trace.sh my-branch       # any ref against the working tree
#   SCENARIOS=swarm ROUNDS=5 scripts/perf-trace.sh
set -eu

base_ref="${1:-origin/master}"
before_port="${PERF_TRACE_BEFORE_PORT:-4301}"
after_port="${PERF_TRACE_AFTER_PORT:-4302}"
root="$(git rev-parse --show-toplevel)"
work="$(mktemp -d)"
pids=""

cleanup() {
  for pid in $pids; do
    kill "$pid" 2>/dev/null || true
  done
  git -C "$root" worktree remove --force "$work/base-src" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

cd "$root"
git worktree add --quiet --detach "$work/base-src" "$base_ref"
# The base shares this checkout's packages; a lockfile change is measured
# against the working tree's dependencies on both sides.
ln -s "$root/node_modules" "$work/base-src/node_modules"
(cd "$work/base-src" && node ./node_modules/vite/bin/vite.js build --logLevel warn --emptyOutDir --outDir "$work/before")
node ./node_modules/vite/bin/vite.js build --logLevel warn --emptyOutDir --outDir "$work/after"

python3 -m http.server --bind 127.0.0.1 --directory "$work/before" "$before_port" >/dev/null 2>&1 &
pids="$pids $!"
python3 -m http.server --bind 127.0.0.1 --directory "$work/after" "$after_port" >/dev/null 2>&1 &
pids="$pids $!"
for port in "$before_port" "$after_port"; do
  ready=0
  for _ in $(seq 1 100); do
    if curl --fail --silent --max-time 1 "http://127.0.0.1:$port/" >/dev/null; then
      ready=1
      break
    fi
    sleep 0.1
  done
  if [ "$ready" -ne 1 ]; then
    echo "static server on port $port did not start" >&2
    exit 1
  fi
done

bun scripts/perf-trace.ts "before=http://127.0.0.1:$before_port" "after=http://127.0.0.1:$after_port"
