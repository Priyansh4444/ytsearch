# Indexing gaps

## Fast path

1. Capture public creator counts without changing the writer:

   ```bash
   curl -fsS https://ytsearch-api-raw-production.fly.dev/api/youtubers > /tmp/ytsearch-creators.json
   jq '[.channels[] | {handle,indexed_video_count,public_video_count,gap:(.public_video_count-.indexed_video_count)}] | sort_by(-.gap)' /tmp/ytsearch-creators.json
   ```

2. On the already running queue worker, capture classified outcomes:

   ```bash
   ytsearch failure-report /var/lib/ytsearch/transcript-cache --transcript-failure-retry-seconds 21600 > /tmp/ytsearch-failures.json
   jq '{total_records,unattributed_records,totals,by_creator}' /tmp/ytsearch-failures.json
   ```

3. Join `.channels[].id` to `.by_creator` for a diagnostic summary, or report a
   combined production capture by video ID:

   ```bash
   python3 scripts/report-video-gaps.py /tmp/ytsearch-production-capture.json > /tmp/ytsearch-video-gaps.json
   ```

   The report input combines `catalog`, `discoveries`, `failures` and optional
   selected worker `state` in one JSON object; it makes no network calls. It
   includes every captured creator and marks missing or stale evidence. For
   completeness, use `scripts/check-raw-creator-reconciliation.sh` after one
   full-list run and its publication. Read its errors: the checker intentionally
   rejects stale manifests, unpublished mutations and unclassified IDs.

4. If `unknown` dominates, inspect a bounded sample of the matching creator's
   `.failures/*.failed` JSON reasons. Read only ledger files; never print process
   environment, API credentials or cookie contents. Classify the actual errors
   before retrying a large batch. Keep `update`, `JOBS=1` and `CHANNEL_JOBS=1`.

## Traps

- Raw channel deletion is staged. A profile upsert replaces its pending tombstone,
  and `ChannelOnly` drops a previous cascade. Check merged counts before the final
  upsert; preserve acknowledged `rewipe` scope during empty-run cleanup, while
  update cleanup stays profile-only. Verify through publication and search;
  a mock that deletes chunks immediately cannot prove this behavior.
- A public/discovered count includes discoverable members-only and paid videos.
  Their metadata can be visible while captions require access. These are access
  restrictions (`private`), not a broken transcript parser or ordinary retries.
- The cloud indexer has Python 3 but no `curl`. Use Python `urllib.request`
  for remote HTTP diagnostics; never print credential-bearing environment or
  headers. Its short idle timeout can stop the Machine during separate SSH
  steps, so capture selected evidence in one bounded command.
- `no_captions` means no usable English caption track. With a preflight-ready
  `--transcribe-missing` runtime, these records reopen for captions first, then
  audio inference. A validated final transcript cache also reopens the video
  without requiring an ASR runtime. Private, members-only, paid, deleted,
  bot-challenged and rate-limited outcomes retain their access/cooldown policy.
- Cloud indexer images contain checksum-verified Cohere Transcribe 2 Nano and
  CrispASR, a whisper.cpp fork with the same arguments. Each chunk peaks at
  555 MB: 215 MB of its own, and the model file, which stays mapped from disk so
  the kernel can reclaim it. Measure memory again before changing the
  quantization. CrispASR copies and rearranges Q8_0 and Q4_K weights, so Q8_0
  peaks at 1 GB and holds 697 MB, and Q4_K holds 480 MB. Keep `WHISPER_THREADS=1`
  on the worker: its CPU is throttled to about an eighth of a core, and a second
  thread spends part of that waiting for the first. The model returns one block
  per chunk with timed words, which the indexer splits into caption-length lines.
  It also invents sentences for some audio without speech, so chunks with low
  average token confidence are dropped. `TRANSCRIBE_MISSING=1` enables the same arguments for queue,
  daily catalog and idle gap repair. `TRANSCRIPTION_BUDGET_SECONDS=480` is an
  aggregate active-work budget per CLI invocation, shared across all catalog
  creators; caption/cache processing continues when it runs out. `transcription`
  operational failures remain retryable, and budget deferrals do not increment
  attempts. A completed inference with no usable speech is `no_speech`, a terminal
  outcome which a newly supplied validated cache can still recover.
- Completed ASR chunks, including silence, checkpoint under
  `TRANSCRIPTION_CACHE_DIR` (default `$TRANSCRIPT_CACHE_DIR/.transcription`).
  A later pass resumes them. The work cache retains at most 1.5 GB of completed
  audio files; a full work cache allows existing videos to resume before new
  downloads. Final transcripts commit atomically to `$TRANSCRIPT_CACHE_DIR/<id>.json`
  only after every chunk completes; successful commits remove intermediate audio.
- whisper.cpp can decode a final segment beyond the supplied audio window. Clip
  segments to their intersection with actual audio, discard padding-only segments,
  and reject reversed or unordered ranges. The real canary produced both
  `29520..30020` and `29600..30600` on 30-second chunks. A one-frame tolerance
  handled the first case but failed the next; clipping handles the underlying boundary.
- Keep the invocation budget below `VIDEO_TIMEOUT_SECONDS`. Source clones share
  a serialized inference slot, and cancellation consumes elapsed active budget.
  Do not give every video a new budget inside a catalog process.
- Failure ledger totals are not the current gap total: records can refer to IDs
  no longer discovered or already indexed. Never subtract aggregate ledger
  counts from the public gap and call the difference unexplained. Compare IDs
  against a generation-pinned snapshot and current discovery instead.
- `.failed` files include legacy plain-text records. Parsing every file as JSON
  aborts on the first legacy record. The `failure-report` command handles both.
- The canonical list and live approved creators can differ. A strict canonical
  reconciliation reports those extra profiles; do not delete approved creators
  merely to make it pass. Ensure ongoing refresh covers approved creators too.
- A stopped queue worker can be healthy while idle. Waking it does not force a
  daily run whose persisted schedule is not due.

## Facts

- 2026-10-15: public API exposed 69 creators, 41,399 indexed videos and 42,427
  discovered videos (1,028 visible gaps). The checked-in canonical list had 62
  creators. Snapshot counts are diagnostic, not a completed reconciliation.
- The captured failure report contained 970 `no_captions` records. HealthyGamerGG
  had 108 `unknown` records, all members-only; CommonLuke had five and
  LiveOverflow/Vimjoyer one each. Two Vsauce failures required payment.
- One Google for Developers failure was a JSON3 caption event with integer
  `-10` where the parser required `u32`. Signed event times, clipping negative
  starts at zero while preserving the end, prevent one event from discarding
  the whole transcript.

- The “daily update” command name does not imply a 24-hour production cadence.
  The full catalog sweep intentionally runs every three days under
  `scripts/check-fly-cost-config.sh`; upload notifications and daily gap repair
  cover the interval. Preserve that cost cap when forcing a one-off full repair.
- The cloud image has no `ps` or `curl`. Inspect selected `/proc` fields with
  Python instead of installing diagnostic packages on a production Machine.
- Newer Fly CLI versions can panic in `ssh.selectContainer` against classic
  Machines. Use `flyctl ssh console --no-container --machine <id>` to select
  the VM explicitly. `--container app` does not work on these Machines.
- Complete discovery includes `/videos`, `/streams` and `/shorts`. Omitting
  Shorts excluded 888 Google for Developers IDs on 2026-10-16, of which 84
  were not already indexed. Merge and deduplicate all three tabs; if any tab
  fails, use the uploads-playlist fallback rather than accepting a partial set.
- CLI exit 70 means typed backend unavailability (connection/timeout/service),
  distinct from YouTube blocking (69) and completed per-video gaps (75).
  Queue requests retain 70 with the short acknowledgement retry (300 seconds),
  rather than marking them permanently failed. A catalog containing backend
  unavailability is incomplete and must not advance its completion marker.
  Preserve these statuses through legacy requests without a target backend.

- [Cloud fallback verification, 2026-10-16](../transcription-fallback-verification-2026-10-16.md) records the real captionless-video canary, budget resume, durable import, publication, search and cache-reuse evidence.
- On shared CPUs, inference can exceed the two-minute ffmpeg/ffprobe helper
  timeout. Five production records exposed that mismatch with the shared
  480-second budget. Give inference the remaining invocation budget; keep
  cancellation, checkpoint resume and bounded helper commands. The virtual-time
  regression crosses the former deadline without waiting two real minutes.
- Speech-free inference is terminal work, not resumable work. Remove its audio
  and checkpoints after every chunk completes, or terminal videos eventually
  fill the bounded work cache and prevent new downloads.
- Publication and the transcription cache share the queue worker volume. The
  10 GB volume fell to 7.45 GB free once the bounded ASR cache reached 1.53 GB;
  publication requires 8 GB free and therefore prevented all later repair work.
  On 2026-10-17 the worker volume grew to 12 GB and publication passed the gate.
  Provision 12 GB for this worker, retain the 8 GB reserve and preserve partial
  transcripts. The empty publication-only builder can remain at 10 GB.
