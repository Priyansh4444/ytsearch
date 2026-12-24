#!/usr/bin/env bash
# usage: raw-generation-rollback.sh <keep|restore> <state-directory>
#
# Makes a change of index schema reversible. A reader keeps only one previous
# generation, so two publications after the change nothing on the volume opens
# in the release before it.
#
#   keep     Before the new release: puts the active generation aside, as hard
#            links, where publication never cleans up.
#   restore  Before going back to the old release: makes that generation the
#            active one. Every mutation stays in the store, and the old release's
#            next publication includes those made since.
#
# Pause publication for `restore`, then deploy the old release: the running
# reader serves what it has open until it stops. Both can be run again after an
# interruption at any point. Runs on the reader's Machine; see
# docs/index-format.md.
set -euo pipefail

usage='usage: raw-generation-rollback.sh <keep|restore> <state-directory>'
action=${1:?$usage}
state=$(cd -- "${2:?$usage}" && pwd)
active="$state/active-generation.json"
kept="$state/kept-generation"
work="$state/work/remote-publication"

fail() {
  printf 'raw-generation-rollback: %s\n' "$1" >&2
  exit 1
}

# The reader writes this file as {"sequence":N,"directory":"generations/N"}.
active_directory() {
  local directory
  directory=$(sed -nE 's/.*"directory" *: *"(generations\/[0-9]{20})".*/\1/p' "$active")
  [ -n "$directory" ] || fail "cannot read $active"
  printf '%s\n' "$directory"
}

# Copies a generation as hard links; it appears under its name only complete.
link_generation() { # from to
  rm -rf -- "$2.partial"
  mkdir -p -- "$(dirname -- "$2")"
  cp -al -- "$1" "$2.partial"
  mv -T -- "$2.partial" "$2"
}

case "$action" in
  keep)
    [ -f "$active" ] || fail 'the base index is active: there is nothing to keep'
    [ ! -e "$kept" ] || fail "$kept exists; remove it to keep another generation"
    name=$(basename -- "$(active_directory)")
    [ -f "$state/generations/$name/manifest.json" ] || fail "generation $name is missing"
    rm -rf -- "$kept.new"
    link_generation "$state/generations/$name" "$kept.new/$name"
    mv -T -- "$kept.new" "$kept"
    sync -f -- "$state"
    printf 'kept generation %s\n' "$name"
    ;;
  restore)
    name=$(find "$kept" -mindepth 1 -maxdepth 1 -type d -printf '%f\n' 2>/dev/null || true)
    [[ "$name" =~ ^[0-9]{20}$ ]] || fail "$kept does not hold one generation"
    # The old release cannot read a job of a newer format. A job is derived from
    # the mutation store, so nothing is lost with it.
    rm -f -- "$work/job.json"
    rm -rf -- "$work/jobs"
    if [ ! -e "$state/generations/$name" ]; then
      link_generation "$kept/$name" "$state/generations/$name"
    fi
    printf '{"sequence":%d,"directory":"generations/%s"}\n' "$((10#$name))" "$name" \
      >"$active.restore"
    chown --reference="$state" -- "$active.restore"
    sync -f -- "$state"
    mv -T -- "$active.restore" "$active"
    # The old release publishes the same sequences again, and refuses a
    # directory of the same name that it did not build.
    for newer in "$state"/generations/*/; do
      newer=$(basename -- "$newer")
      if [[ "$newer" =~ ^[0-9]{20}$ ]] && ((10#$newer > 10#$name)); then
        mkdir -p -- "$state/rolled-back"
        rm -rf -- "$state/rolled-back/$newer"
        mv -T -- "$state/generations/$newer" "$state/rolled-back/$newer"
      fi
    done
    sync -f -- "$state"
    printf 'restored generation %s\n' "$name"
    ;;
  *) fail "$usage" ;;
esac
