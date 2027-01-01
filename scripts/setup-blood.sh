#!/usr/bin/env bash
set -euo pipefail

# Installs the Blood compiler that blood/workspace.blood pins and prints the
# directory that holds it. The archive is checked against the digest recorded
# here, never against one it ships with.

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
SHA256=634709a5df3dcea0b6922ad6d48c426cfe92987f1457c4a13e678ab4915cf1ab
version="$(sed -n 's/^ *toolchain: "\([0-9.]*\)"$/\1/p' "$ROOT/blood/workspace.blood")"
if [[ "$version" != 0.0.30 ]]; then
  echo "blood/workspace.blood pins '$version'; update SHA256 and this version together" >&2
  exit 1
fi
if [[ "$(uname -sm)" != "Linux x86_64" ]]; then
  echo "only Linux x86_64 has a recorded digest" >&2
  exit 1
fi
target="${BLOOD_INSTALL_DIR:-$HOME/.blood/toolchains}/v$version"
if [[ ! -x "$target/blood" ]]; then
  # Cargo runs the build scripts that call this at the same time.
  mkdir -p "${target%/*}"
  exec 9> "$target.lock"
  flock 9
fi
if [[ ! -x "$target/blood" ]]; then
  archive="${TMPDIR:-/tmp}/blood-$version-linux-x86_64.tar.gz"
  verified() { echo "$SHA256  $archive" | sha256sum --check --status; }
  if ! verified 2>/dev/null; then
    curl -fsSL --retry 3 -o "$archive" \
      "https://github.com/anomalyco/blood/releases/download/v$version/blood-$version-linux-x86_64.tar.gz"
    verified || { echo "$archive does not match its recorded digest" >&2; exit 1; }
  fi
  mkdir -p "$target.new"
  tar -xzf "$archive" -C "$target.new"
  mv -T "$target.new" "$target"
fi
"$target/blood" --version >&2
printf '%s\n' "$target"
