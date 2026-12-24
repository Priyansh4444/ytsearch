#!/usr/bin/env bash
# usage: rehearse-schema-migration.sh <old-bin-dir> <new-bin-dir>
#
# Takes one state directory through a change of index schema with the release
# binaries themselves (youtube-raw-search and ytsearch from each release), and
# checks after every step that no search changed and no mutation was lost. The
# steps are the ones it prints.
#
# Uses a small corpus it writes itself, loopback ports 18130 and up, and a
# temporary directory. It takes under a minute and touches nothing else.
set -euo pipefail

old=$(realpath "${1:?usage: rehearse-schema-migration.sh <old-bin-dir> <new-bin-dir>}")
new=$(realpath "${2:?usage: rehearse-schema-migration.sh <old-bin-dir> <new-bin-dir>}")
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/ytsearch-migration.XXXXXX")
state="$work/state"
key=local-rehearsal-admin-key-24-bytes
port=18130
reader=''

stop_reader() {
  [ -z "$reader" ] || { kill -9 "$reader" 2>/dev/null || true; wait "$reader" 2>/dev/null || true; }
  reader=''
}
trap 'stop_reader; rm -rf -- "$work"' EXIT
trap 'exit 130' INT TERM

fail() {
  printf 'FAILED: %s\n' "$1" >&2
  tail -5 "$work/reader.log" >&2 || true
  exit 1
}
step() { printf '%s\n' "$1"; }

# Lines of a video as an indexer sends them. Words repeat across videos, so
# searches match several, and the text of a line is found in its neighbours.
lines() { # video creator count
  jq -cn --arg video "$1" --arg creator "$2" --argjson count "$3" '
    ("the index holds every spoken word of a video compiler memory search
      engine rust river mountain signal light music number theory" | [splits("\\s+")]) as $words
    | ($video | explode | add) as $seed
    | [range($count) as $line
       | [range(8) as $at | $words[($seed * 7 + $line * 5 + $at * $at * 3) % ($words | length)]]
       | join(" ")] as $text
    | range($count) as $line
    | {id: "\($video)-\($line)", youtuber_id: $creator, youtuber_handle: "@\($creator)",
       youtuber_name: $creator, channel_id: "UC\($creator)", video_id: $video,
       title: "About \($words[$seed % ($words | length)]) \($video)", text: $text[$line],
       prev_text: (if $line > 0 then $text[$line - 1] else "" end),
       next_text: $text[$line + 1], sequence: $line,
       t_start_ms: ($line * 4000), t_end_ms: ($line * 4000 + 3900 + $line % 7),
       duration: ($count * 4000), thumbnail: "https://example.invalid/\($video).jpg",
       published_at: "2026-01-0\($seed % 9 + 1)T00:00:00Z",
       published_at_timestamp: (1767225600 + ($seed % 9) * 86400), uploader_id: $creator}
    | if .next_text == null then del(.next_text) else . end
    | if $line == 0 then .view_count = $seed * 10 else . end'
}
channel() { # creator videos lines
  jq -cn --arg creator "$1" --argjson videos "$2" --argjson lines "$3" '
    {id: $creator, handle: "@\($creator)", name: $creator, channel_id: "UC\($creator)",
     uploads_playlist: null, public_video_count: $videos, indexed_video_count: $videos,
     indexed_chunk_count: $lines}'
}

start_reader() { # bin-dir
  stop_reader
  port=$((port + 1))
  RAW_SEARCH_BIND="127.0.0.1:$port" RAW_SEARCH_INDEX_PATH="$work/base-index" \
    RAW_SEARCH_BASE_CHUNKS_GZIP="$work/chunks.jsonl.gz" \
    RAW_SEARCH_BASE_CHANNELS_GZIP="$work/channels.jsonl.gz" \
    RAW_SEARCH_STATE_DIRECTORY="$state" RAW_SEARCH_API_KEY="$key" \
    RAW_SEARCH_ADMIN_API_KEY="$key" \
    "$1/youtube-raw-search" serve-mutable >"$work/reader.log" 2>&1 &
  reader=$!
  for _ in $(seq 200); do
    curl -fsS "http://127.0.0.1:$port/health" >/dev/null 2>&1 && return
    kill -0 "$reader" 2>/dev/null || break
    sleep 0.1
  done
  return 1
}
publish() { # bin-dir
  RAW_SEARCH_API_URL="http://127.0.0.1:$port" RAW_SEARCH_ADMIN_API_KEY="$key" \
    RAW_SEARCH_BASE_CHUNKS_GZIP="$work/chunks.jsonl.gz" \
    RAW_SEARCH_BASE_CHANNELS_GZIP="$work/channels.jsonl.gz" \
    RAW_PUBLICATION_WORK_DIRECTORY="$work/builder" RAW_PUBLICATION_MIN_FREE_BYTES=1 \
    "$1/ytsearch" publish >"$work/publish.log" 2>&1
}
admin() { # method path [body]
  curl -fsS -X "$1" -H "x-raw-admin-key: $key" -H 'content-type: application/json' \
    ${3:+--data-binary "$3"} "http://127.0.0.1:$port/admin/$2"
}
add_video() { # video creator lines
  admin PUT "videos/$1" "$(lines "$1" "$2" "$3" | jq -cs --arg key "$1-$3" \
    '{publication_api_version: 1, idempotency_key: $key, chunks: .}')" >/dev/null
  admin PUT "channels/$2" "$(channel "$2" 1 "$3" | jq -c --arg key "$2-$1-$3" \
    '{publication_api_version: 1, idempotency_key: $key, document: .}')" >/dev/null
}

# Every response to the benchmark's kinds of search, without its timings.
answers() {
  local query sort
  for query in the 'river mountain' '"memory search"' '"the index holds"' compilr \
    'signal light music' about newest every; do
    for sort in '' published_at_timestamp:desc view_count:desc; do
      curl -fsS -G -H "x-raw-search-key: $key" --data-urlencode "q=$query" \
        ${sort:+-d "sort_by=$sort"} \
        -d 'query_by=text,title&query_by_weights=4,6&text_match_type=sum_score' \
        -d 'prioritize_exact_match=true&prioritize_token_position=true' \
        -d 'group_by=video_id&group_limit=3&limit=21&highlight_fields=text,title' \
        "http://127.0.0.1:$port/collections/youtube_transcript_chunks/documents/search" \
        | jq -cS 'del(.. | .search_time_ms?, .search_cutoff?)' || fail "search: $query"
    done
  done
}
catalog_lines() { admin GET active/catalog | jq -c '[.. | .indexed_chunk_count? // empty] | add'; }
schema() { jq -r .schema_version "$state/$(jq -r .directory "$state/active-generation.json")/manifest.json"; }
same_answers() { # file what
  answers >"$work/now"
  [ "$(wc -l <"$work/now")" -eq 27 ] || fail "$2: missing answers"
  grep -q '"found":[1-9]' "$work/now" || fail "$2: no search found anything"
  cmp -s "$1" "$work/now" || fail "$2: a search answers differently"
}
expect() { [ "$1" = "$2" ] || fail "$3: expected $2, got $1"; }

mkdir -p "$state"
for video in base-one base-two base-three; do lines "$video" first 60; done >"$work/chunks.jsonl"
channel first 3 180 >"$work/channels.jsonl"
gzip -k "$work/chunks.jsonl" "$work/channels.jsonl"
"$old/youtube-raw-search" build "$work/chunks.jsonl" "$work/channels.jsonl" "$work/base-index" >/dev/null 2>&1

step '1 the old release publishes'
start_reader "$old" || fail 'old reader'
add_video one second 50
publish "$old" || fail "$(cat "$work/publish.log")"
old_schema=$(schema)
answers >"$work/one"
"$root/scripts/raw-generation-rollback.sh" keep "$state"

step '2 the new release serves the old generation'
start_reader "$new" || fail 'new reader on the old schema'
expect "$(schema)" "$old_schema" 'active schema'
same_answers "$work/one" 'after the upgrade'

step '3 a worker refuses a reader of the other release before it builds'
add_video two third 40
if publish "$old"; then fail 'the old worker published to the new reader'; fi
grep -q 'deploy matching reader and worker' "$work/publish.log" || fail "$(cat "$work/publish.log")"
start_reader "$old" || fail 'old reader'
if publish "$new"; then fail 'the new worker published to the old reader'; fi
grep -q 'deploy matching reader and worker' "$work/publish.log" || fail "$(cat "$work/publish.log")"
# Left behind for the new release: a job that the reader retires, and the build
# of it, which the worker verified but could not upload.
admin POST publications/prepare '{"publication_api_version":1}' >/dev/null || fail 'prepare'
job=$(jq -r .job_id "$state/work/remote-publication/job.json")
rm -r "$state/work/remote-publication/jobs/$job/generation"
touch "$state/work/remote-publication/jobs/$job/generation"
if publish "$old"; then fail 'the upload was meant to fail'; fi
[ -f "$work/builder/$job/verified-build.json" ] || fail 'no verified build was left behind'

step '4 the new release publishes over it'
start_reader "$new" || fail 'new reader with an old job'
publish "$new" || fail "$(cat "$work/publish.log")"
[ ! -e "$work/builder/$job" ] || fail 'the old build still takes space'
new_schema=$(schema)
[ "$new_schema" != "$old_schema" ] || fail 'both releases publish the same schema'
answers >"$work/two"
if cmp -s "$work/one" "$work/two"; then fail 'the new video is not searchable'; fi

step '5 the second publication leaves only the new schema'
add_video three fourth 70
publish "$new" || fail "$(cat "$work/publish.log")"
answers >"$work/three"
if jq -r .schema_version "$state"/generations/*/manifest.json | grep -qx "$old_schema"; then
  fail 'an old generation is still in generations'
fi
if start_reader "$old"; then fail 'the old reader opened the new schema'; fi

step '6 the new release restarts from disk, and in the middle of a publication'
start_reader "$new" || fail 'new reader'
same_answers "$work/three" 'after a restart'
add_video four fifth 30
admin POST publications/prepare '{"publication_api_version":1}' >/dev/null || fail 'prepare'
start_reader "$new" || fail 'new reader with its own job'
same_answers "$work/three" 'with a build under way'
publish "$new" || fail "$(cat "$work/publish.log")"
answers >"$work/four"

step '7 rollback, interrupted and run again'
"$root/scripts/raw-generation-rollback.sh" restore "$state" >/dev/null
"$root/scripts/raw-generation-rollback.sh" restore "$state"
start_reader "$old" || fail 'old reader after the rollback'
expect "$(schema)" "$old_schema" 'restored schema'
same_answers "$work/one" 'after the rollback'

step '8 the old release publishes every mutation made since, with the same answers'
publish "$old" || fail "$(cat "$work/publish.log")"
expect "$(schema)" "$old_schema" 'republished schema'
same_answers "$work/four" 'the same mutations in the old schema'
expect "$(catalog_lines)" $((180 + 50 + 40 + 70 + 30)) 'lines after the rollback'

step '9 the new release takes over again'
start_reader "$new" || fail 'new reader after the rollback'
same_answers "$work/four" 'after the second upgrade'
add_video one second 50
add_video five sixth 20
publish "$new" || fail "$(cat "$work/publish.log")"
expect "$(schema)" "$new_schema" 'final schema'
expect "$(catalog_lines)" $((180 + 50 + 40 + 70 + 30 + 20)) 'lines at the end'

printf 'schema %s to %s: every step passed\n' "$old_schema" "$new_schema"
