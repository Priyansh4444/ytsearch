#!/usr/bin/env bash
set -euo pipefail

if [[ "$#" -lt 4 || "$#" -gt 5 ]]; then
  printf 'usage: %s BUILD_JSONL PUBLICATION_START_MS PUBLICATION_END_MS CONCURRENCY [strict|record-only]\n' "$0" >&2
  exit 2
fi

input="$1"
publication_started_ms="$2"
publication_ended_ms="$3"
required_concurrency="$4"
contract_policy="${5:-strict}"

case "$contract_policy" in strict|record-only) ;; *) exit 2 ;; esac

if [[ ! -s "$input" ]]; then
  printf 'publication load input is empty: %s\n' "$input" >&2
  exit 1
fi
for value in "$publication_started_ms" "$publication_ended_ms" "$required_concurrency"; do
  [[ "$value" =~ ^[0-9]+$ ]] || {
    printf 'publication load bounds and concurrency must be integers\n' >&2
    exit 2
  }
done
if (( publication_ended_ms < publication_started_ms || required_concurrency < 1 )); then
  printf 'publication load bounds or concurrency are invalid\n' >&2
  exit 2
fi

summary="$(jq -sce --argjson publication_started "$publication_started_ms" \
  --argjson publication_ended "$publication_ended_ms" \
  --argjson required_concurrency "$required_concurrency" \
  --arg contract_policy "$contract_policy" '
  def request_ok: if has("request_ok") then .request_ok else .ok end;
  def nonnegative_integer:
    if type == "number" then . >= 0 and floor == . else false end;
  def valid_row:
    if type == "object" then
      (.worker | nonnegative_integer) and .worker > 0 and
      (.started_ms | nonnegative_integer) and
      (.ended_ms | nonnegative_integer) and
      .started_ms <= .ended_ms
    else false end;
  # Each load_worker issues serial requests. Overlapping positive intervals
  # from one worker cannot prove additional concurrent readers.
  def overlapping_worker:
    sort_by(.started_ms, .ended_ms) |
    reduce .[] as $row
      ({end:null,overlap:false};
        if .end != null and $row.started_ms < .end then
          .overlap = true
        else . end |
        .end = ([.end, $row.ended_ms] | max)) |
    .overlap;
  # Wall-clock samples can overlap within a worker. Union the per-worker
  # intervals before the sweep, so it can contribute at most one active
  # request at any point even with repeated timestamps or duplicate rows.
  def merge_intervals:
    sort_by(.started_ms, .ended_ms) |
    reduce .[] as $row
      ([];
        if length == 0 or $row.started_ms >= .[-1].ended_ms then . + [$row]
        elif $row.ended_ms > .[-1].ended_ms then .[-1].ended_ms = $row.ended_ms
        else . end);
  def interval_coverage:
    sort_by(.started_ms, .ended_ms) |
    reduce .[] as $interval
      ({end:null,total:0};
        if .end == null then
          .end = $interval.ended_ms |
          .total = ($interval.ended_ms - $interval.started_ms)
        elif $interval.started_ms >= .end then
          .end = $interval.ended_ms |
          .total += ($interval.ended_ms - $interval.started_ms)
        elif $interval.ended_ms > .end then
          .total += ($interval.ended_ms - .end) |
          .end = $interval.ended_ms
        else . end) |
    .total;
  [.[] | select(valid_row)] as $rows |
  (length - ($rows | length)) as $invalid_rows |
  # A millisecond clock can give a completed request a zero-length interval.
  # Count it for errors and samples, but never as proof of concurrency.
  ($rows | map(select(.started_ms < .ended_ms))) as $intervals |
  ($intervals | group_by(.worker) | map(select(overlapping_worker)) | length)
    as $overlapping_workers |
  ([$intervals[] |
    select(.started_ms < $publication_ended and .ended_ms > $publication_started) |
    .started_ms = ([.started_ms, $publication_started] | max) |
    .ended_ms = ([.ended_ms, $publication_ended] | min)
  ]) as $publication_rows |
  ($publication_rows | group_by(.worker) | map(merge_intervals) | add // [])
    as $worker_intervals |
  ($worker_intervals | map(
    {time:.started_ms,delta:1},
    {time:.ended_ms,delta:-1}
  ) | sort_by(.time, .delta)) as $events |
  (reduce $events[] as $event
    ({active:0,max_concurrency:0,at:null,required_coverage_ms:0};
      if .at != null and .active >= $required_concurrency then
        .required_coverage_ms += ($event.time - .at)
      else . end |
      .at = $event.time |
      (.active += $event.delta) |
      .max_concurrency = ([.max_concurrency,.active] | max)
    )) as $sweep |
  ([$publication_rows | group_by(.worker)[] |
    interval_coverage
  ] | min // 0) as $minimum_worker_covered_ms |
  {
    samples:($rows | length),
    invalid_rows:$invalid_rows,
    overlapping_workers:$overlapping_workers,
    errors:([$rows[] | select(
      if $contract_policy == "record-only" then (request_ok != true) else (.ok != true) end
    )] | length),
    contract_mismatches:([$rows[] | select(
      request_ok == true and ((.contract_valid // .ok) != true)
    )] | length),
    workers:([$rows[].worker] | unique | length),
    workers_observed_across_publication:([$publication_rows[].worker] | unique | length),
    requests_overlapping_publication:($publication_rows | length),
    peak_in_flight_requests:$sweep.max_concurrency,
    minimum_worker_covered_ms:$minimum_worker_covered_ms,
    required_concurrency_covered_ms:$sweep.required_coverage_ms
  }
' "$input")"

if ! jq -e --argjson required_concurrency "$required_concurrency" '
  .samples >= $required_concurrency and
  .invalid_rows == 0 and
  .errors == 0 and
  .workers == $required_concurrency and
  .workers_observed_across_publication == $required_concurrency and
  .requests_overlapping_publication >= $required_concurrency and
  .peak_in_flight_requests >= $required_concurrency
' <<<"$summary" >/dev/null; then
  printf '%s\n' "$summary"
  printf 'publication load did not prove valid evidence for %s active workers and peak in-flight requests\n' \
    "$required_concurrency" >&2
  exit 1
fi

printf '%s\n' "$summary"
