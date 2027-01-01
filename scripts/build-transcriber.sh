#!/usr/bin/env sh
set -eu

# One pinned CPU runtime and model for both indexer images. Run in a Debian
# bookworm build stage with curl and ca-certificates. CrispASR is a whisper.cpp
# fork with the same arguments. Its release archive is used as is because the
# source build compiles every model family it supports.
destination="${1:-/opt/ytsearch-asr}"
runtime_version=v0.8.61
runtime_sha256=f1ada06d9b60820d5367df9b1b4f53aca3197000c2228821a9faa93cc8de474b
model_revision=e6ea048e799a67d0d41085ccb48d72f34a6aaecb
model=cohere-transcribe-2-nano-q5_k.gguf
# Also the file's Git LFS object:
# https://huggingface.co/api/models/cstr/cohere-transcribe-2.0-nano-GGUF/tree/e6ea048e799a67d0d41085ccb48d72f34a6aaecb
model_sha256=3382370e11f8bc6bf69e98873af20fc8fdb04f30bdc57521640f740405f5acbe
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
trap 'exit 130' INT TERM

curl --fail --location --retry 3 --max-time 300 \
  "https://github.com/CrispStrobe/CrispASR/releases/download/$runtime_version/crispasr-linux-x86_64.tar.gz" \
  --output "$work/runtime.tar.gz"
printf '%s  %s\n' "$runtime_sha256" "$work/runtime.tar.gz" | sha256sum --check
tar -xzf "$work/runtime.tar.gz" -C "$work"
runtime="$work/crispasr-linux-x86_64"

install -d "$destination/bin" "$destination/share"
# The program finds its libraries in its own directory.
install -m 0755 "$runtime/crispasr" "$runtime"/lib*.so* "$destination/bin/"
install -m 0644 "$runtime/LICENSE" "$destination/share/crispasr-LICENSE"
install -m 0644 "$runtime/THIRD_PARTY_NOTICES.txt" "$destination/share/crispasr-THIRD_PARTY_NOTICES"
install -m 0644 /usr/share/common-licenses/Apache-2.0 "$destination/share/model-LICENSE"
curl --fail --location --retry 3 --max-time 600 \
  "https://huggingface.co/cstr/cohere-transcribe-2.0-nano-GGUF/resolve/$model_revision/$model" \
  --output "$destination/share/$model"
printf '%s  %s\n' "$model_sha256" "$destination/share/$model" | sha256sum --check
chmod 0644 "$destination/share/$model"
printf 'crispasr=%s\nruntime_sha256=%s\nmodel_revision=%s\nmodel_sha256=%s\n' \
  "$runtime_version" "$runtime_sha256" "$model_revision" "$model_sha256" \
  > "$destination/share/provenance"
"$destination/bin/crispasr" --help >/dev/null 2>&1
