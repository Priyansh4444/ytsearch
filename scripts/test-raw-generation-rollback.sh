#!/usr/bin/env bash
# The file operations of raw-generation-rollback.sh, without a reader.
# rehearse-schema-migration.sh runs it between two releases.
set -euo pipefail

script="$(cd -- "$(dirname -- "$0")" && pwd)/raw-generation-rollback.sh"
state=$(mktemp -d)
trap 'rm -rf -- "$state"' EXIT

fail() {
  printf 'raw generation rollback: %s\n' "$1" >&2
  exit 1
}
name() { printf '%020d' "$1"; }
generation() { # sequence content
  mkdir -p "$state/generations/$(name "$1")"
  printf '%s\n' "$2" >"$state/generations/$(name "$1")/manifest.json"
}
activate() {
  printf '{"sequence":%d,"directory":"generations/%s"}\n' "$1" "$(name "$1")" \
    >"$state/active-generation.json"
}
refuses() { if "$script" "$1" "$state" >/dev/null 2>&1; then fail "$2"; fi; }

refuses keep 'kept a generation when none is active'
refuses restore 'restored without a kept generation'

generation 7 old
activate 7
"$script" keep "$state" >/dev/null
refuses keep 'replaced the kept generation'

# Two publications later the reader has deleted generation 7.
rm -rf "$state/generations/$(name 7)"
generation 8 new
generation 9 newer
activate 9
mkdir -p "$state/work/remote-publication/jobs/job"
touch "$state/work/remote-publication/job.json"

restored() {
  [ "$(cat "$state/active-generation.json")" = \
    "{\"sequence\":7,\"directory\":\"generations/$(name 7)\"}" ] || fail "$1: wrong active generation"
  [ "$(ls "$state/generations")" = "$(name 7)" ] || fail "$1: another generation remains"
  [ "$(cat "$state/generations/$(name 7)/manifest.json")" = old ] || fail "$1: wrong content"
  [ "$(ls "$state/rolled-back")" = "$(name 8)"$'\n'"$(name 9)" ] || fail "$1: a generation was lost"
  [ ! -e "$state/work/remote-publication/job.json" ] || fail "$1: the newer job remains"
  [ -f "$state/kept-generation/$(name 7)/manifest.json" ] || fail "$1: the kept copy is gone"
}
"$script" restore "$state" >/dev/null
restored 'restore'
"$script" restore "$state" >/dev/null
restored 'second restore'

# Stopped while linking, before anything was activated.
rm -rf "$state/generations/$(name 7)"
mkdir -p "$state/generations/$(name 7).partial"
activate 9
"$script" restore "$state" >/dev/null
restored 'restore after an interruption'

printf 'raw_generation_rollback=ok\n'
