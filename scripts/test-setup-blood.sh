#!/usr/bin/env bash
set -euo pipefail

# Exercise the installer against a local, hashed archive. The fixture changes
# only the pinned digest in a temporary copy; no compiler or network required.
ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT
trap 'exit 130' INT TERM
mkdir -p "$tmp/repo/scripts" "$tmp/repo/blood" "$tmp/bin" "$tmp/payload"
cp "$ROOT/blood/workspace.blood" "$tmp/repo/blood/"
cat > "$tmp/payload/blood" <<'EOF'
#!/usr/bin/env sh
[ "$*" = --version ] || exit 1
printf 'blood fixture\n'
EOF
chmod +x "$tmp/payload/blood"
tar -czf "$tmp/release.tar.gz" -C "$tmp/payload" blood
digest="$(sha256sum < "$tmp/release.tar.gz")"
sed "s/^SHA256=.*/SHA256=${digest%% *}/" "$ROOT/scripts/setup-blood.sh" > "$tmp/repo/scripts/setup-blood.sh"
chmod +x "$tmp/repo/scripts/setup-blood.sh"
cat > "$tmp/bin/curl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
while (( $# )); do
  case "$1" in
    -o) output="$2"; shift 2 ;;
    *) shift ;;
  esac
done
[[ "$(stat -c %a "$(dirname "$output")")" == 700 ]]
printf 'download\n' >> "$FIXTURE_DOWNLOADS"
if [[ "${FIXTURE_CORRUPT:-0}" == 1 ]]; then
  printf 'corrupt archive\n' > "$output"
else
  cp "$FIXTURE_ARCHIVE" "$output"
fi
EOF
chmod +x "$tmp/bin/curl"
export PATH="$tmp/bin:$PATH"
export FIXTURE_ARCHIVE="$tmp/release.tar.gz" FIXTURE_DOWNLOADS="$tmp/downloads"
export TMPDIR="$tmp"
installer="$tmp/repo/scripts/setup-blood.sh"
# A stale shared archive/staging path must never be read or overwritten.
printf 'legacy archive\n' > "$TMPDIR/blood-0.0.30-linux-x86_64.tar.gz"
mkdir -p "$tmp/toolchains/v0.0.30.new"
printf 'stale\n' > "$tmp/toolchains/v0.0.30.new/sentinel"

export BLOOD_INSTALL_DIR="$tmp/toolchains"
"$installer" > "$tmp/one" &
first=$!
"$installer" > "$tmp/two" &
second=$!
wait "$first"
wait "$second"
[[ "$(cat "$tmp/one")" == "$BLOOD_INSTALL_DIR/v0.0.30" ]]
cmp "$tmp/one" "$tmp/two"
[[ "$(wc -l < "$FIXTURE_DOWNLOADS")" == 1 ]]
[[ "$(cat "$TMPDIR/blood-0.0.30-linux-x86_64.tar.gz")" == "legacy archive" ]]
[[ "$(cat "$BLOOD_INSTALL_DIR/v0.0.30.new/sentinel")" == stale ]]
[[ -z "$(find "$BLOOD_INSTALL_DIR" -maxdepth 1 -name '.blood-*' -print -quit)" ]]

# A second root uses a distinct private path even with the same TMPDIR.
BLOOD_INSTALL_DIR="$tmp/other" "$installer" >/dev/null
[[ "$(wc -l < "$FIXTURE_DOWNLOADS")" == 2 ]]
# Cache reuse must not download again.
"$installer" >/dev/null
[[ "$(wc -l < "$FIXTURE_DOWNLOADS")" == 2 ]]

# Digest failure leaves neither an executable install nor a partial directory.
if BLOOD_INSTALL_DIR="$tmp/bad" FIXTURE_CORRUPT=1 "$installer" >/dev/null 2>&1; then
  echo "corrupt Blood archive was accepted" >&2
  exit 1
fi
[[ ! -e "$tmp/bad/v0.0.30" ]]
[[ -z "$(find "$tmp/bad" -maxdepth 1 -name '.blood-*' -print -quit)" ]]
printf 'setup_blood_tests=ok\n'
