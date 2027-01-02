#!/usr/bin/env bash
# Builds one corpus with two builders and compares reader responses.
#
#   scripts/perf/build-diff.sh <binary-A> <binary-B> [queries]
#
# Both indexes are served by binary B, so a mismatch is an index difference.
# Timing fields are ignored. Any mismatch fails the script.
set -euo pipefail

if [ $# -lt 2 ]; then
  sed -n '2,8p' "$0" >&2
  exit 2
fi

binary_a=$(realpath "$1")
binary_b=$(realpath "$2")
queries=${3:-400}
root=${BUILD_PERF_DIR:-$HOME/.cache/ytsearch-build-perf}
corpus=${CORPUS:-$root/corpus}
work=${BUILD_DIFF_WORK:-$root/diff-work}
port_a=${BUILD_DIFF_PORT_A:-18220}
port_b=${BUILD_DIFF_PORT_B:-18222}
mkdir -p "$root" "$work"

if [ ! -f "$corpus/chunks.jsonl" ] || [ ! -f "$corpus/channels.jsonl" ]; then
  python3 "$(dirname "$0")/build-corpus.py" "$corpus"
fi

index_a=$work/index-a
index_b=$work/index-b
rm -rf "$index_a" "$index_b"
"$binary_a" build "$corpus/chunks.jsonl" "$corpus/channels.jsonl" "$index_a" >/dev/null
"$binary_b" build "$corpus/chunks.jsonl" "$corpus/channels.jsonl" "$index_b" >/dev/null

python3 - "$corpus/chunks.jsonl" "$work/requests.txt" "$queries" <<'PY'
import json, sys, urllib.parse
from pathlib import Path

chunks, output, count = Path(sys.argv[1]), Path(sys.argv[2]), int(sys.argv[3])
terms = []
seen = set()
handles = []
with chunks.open(encoding="utf-8") as source:
    for line in source:
        record = json.loads(line)
        handle = record.get("youtuber_handle")
        if handle and handle not in handles:
            handles.append(handle)
        for field in ("title", "text"):
            for token in record.get(field, "").lower().split():
                token = "".join(ch for ch in token if ch.isalnum())
                if token and token not in seen:
                    seen.add(token)
                    terms.append(token)
        if len(terms) >= max(count, 200) and len(handles) >= 8:
            break

base = (
    "/collections/youtube_transcript_chunks/documents/search?"
    "query_by=text%2Ctitle&query_by_weights=4%2C6&text_match_type=sum_score"
    "&prioritize_exact_match=true&prioritize_token_position=true"
    "&typo_tokens_threshold=5&split_join_tokens=always&group_by=video_id"
    "&group_limit=3&offset=0&limit=21&highlight_fields=text%2Ctitle"
    "&include_fields=id%2Cvideo_id%2Ctitle%2Ctext%2Cprev_text%2Cnext_text"
    "%2Cyoutuber_handle%2Cyoutuber_name%2Cthumbnail%2Cpublished_at"
    "%2Cduration%2Ct_start_ms%2Ct_end_ms"
)
requests = []
for index in range(count):
    term = terms[index % len(terms)]
    path = f"{base}&q={urllib.parse.quote(term)}"
    kind = index % 8
    if kind == 1 and index + 1 < len(terms):
        path = f"{base}&q={urllib.parse.quote(term + ' ' + terms[(index + 1) % len(terms)])}"
    elif kind == 2 and index + 1 < len(terms):
        phrase = f'"{term} {terms[(index + 1) % len(terms)]}"'
        path = f"{base}&q={urllib.parse.quote(phrase)}"
    elif kind == 3:
        handle = handles[index % len(handles)]
        path = f"{base}&q={urllib.parse.quote(term)}&filter_by={urllib.parse.quote(f'youtuber_handle:={handle}')}"
    elif kind == 4:
        path = f"{base}&q={urllib.parse.quote(term)}&sort_by=published_at_timestamp%3Adesc"
    elif kind == 5:
        path = f"{base.replace('offset=0', 'offset=20')}&q={urllib.parse.quote(term)}"
    elif kind == 6:
        path = f"{base}&q={urllib.parse.quote(term)}&sort_by=view_count%3Adesc"
    elif kind == 7:
        path = path.replace("group_by=video_id&group_limit=3&", "")
    requests.append(path)

output.write_text("\n".join(requests) + "\n", encoding="utf-8")
print(f"queries={len(requests)} terms={len(terms)} handles={len(handles)}")
PY

pids=()
cleanup() {
  local pid
  for pid in "${pids[@]}"; do
    kill "$pid" 2>/dev/null || true
  done
  wait 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT TERM

start_reader() {
  local index=$1 port=$2 log=$3
  : >"$log"
  RAW_SEARCH_BIND="[::1]:$port" RAW_SEARCH_API_KEY=perf-local \
    "$binary_b" serve "$index" >"$log" 2>&1 &
  pids+=("$!")
  local started=$SECONDS
  until grep -q 'warmed raw generation' "$log"; do
    if ! kill -0 "${pids[-1]}" 2>/dev/null || [ $((SECONDS - started)) -gt 120 ]; then
      echo "reader for $index failed to warm; see $log" >&2
      tail -20 "$log" >&2
      exit 1
    fi
    sleep 0.2
  done
}

start_reader "$index_a" "$port_a" "$work/a.log"
start_reader "$index_b" "$port_b" "$work/b.log"

python3 - "$work/requests.txt" "$port_a" "$port_b" <<'PY'
import hashlib, json, sys, urllib.request

requests = [line.strip() for line in open(sys.argv[1], encoding="utf-8") if line.strip()]
port_a, port_b = sys.argv[2], sys.argv[3]
timing = {"search_time_ms", "search_cutoff"}

def canonical(value):
    if isinstance(value, list):
        return [canonical(item) for item in value]
    if isinstance(value, dict):
        return {key: canonical(value[key]) for key in sorted(value) if key not in timing}
    return value

def fetch(port, path):
    request = urllib.request.Request(
        f"http://[::1]:{port}{path}",
        headers={"x-raw-search-key": "perf-local"},
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            body = json.loads(response.read().decode())
    except Exception as error:
        detail = getattr(error, "read", lambda: b"")()
        raise SystemExit(f"{error} for :{port}{path}: {detail[:400]!r}") from error
    encoded = json.dumps(canonical(body), separators=(",", ":"), sort_keys=True)
    return hashlib.sha256(encoded.encode()).hexdigest(), body

mismatches = 0
for path in requests:
    hash_a, body_a = fetch(port_a, path)
    hash_b, body_b = fetch(port_b, path)
    if hash_a != hash_b:
        mismatches += 1
        print(f"mismatch: {path}", file=sys.stderr)
        print(json.dumps({"a": body_a, "b": body_b})[:2000], file=sys.stderr)

print(f"parity: queries={len(requests)} mismatches={mismatches}")
if mismatches:
    raise SystemExit(1)
PY
