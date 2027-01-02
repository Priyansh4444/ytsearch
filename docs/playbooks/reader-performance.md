# Reader performance

## Fast path

```bash
# 1. Build the two versions to compare (any git ref, or . for the working tree).
scripts/perf/reader-build.sh master /tmp/reader-base
scripts/perf/reader-build.sh . /tmp/reader-head

# 2. Noise floor: the same binary on both sides. Ratios far from 1.000 mean
#    the machine is too noisy to judge small changes.
scripts/perf/reader-ab.sh /tmp/reader-head /tmp/reader-head 3

# 3. The comparison. `parity: mismatches=0` is required for a pure performance
#    change; any mismatch prints the request path and fails the script.
scripts/perf/reader-ab.sh /tmp/reader-base /tmp/reader-head 5

# 4. Where the time goes, and what one hot function waits on.
scripts/perf/reader-profile.sh /tmp/reader-head 'TextAlternativeCursor>::advance_to'

# Call stacks (who calls the hot function):
scripts/perf/reader-build.sh --frame-pointers . /tmp/reader-fp
scripts/perf/reader-profile.sh /tmp/reader-fp
perf report -i <printed dir>/perf.data --no-children -g caller --symbol-filter=search_document
```

All scripts serve the full-size index from the main checkout
(`.search-experiment/raw-index-schema9-accel-test`; override with `RAW_INDEX`)
and replay `scripts/perf/reader-requests.txt`, the 330 reader requests the
benchmark cases produce through the real API. After changing
`scripts/benchmark-search-cases.tsv` or how `youtube_search_client` builds
reader URLs, regenerate that file with `scripts/perf/reader-capture-requests.sh`.

To compare two index formats, set `RAW_INDEX_B=<dir>` for the second reader.

Judge changes by `cycles` and `instructions` from `reader-ab.sh`, not wall
time: with both readers pinned to the P-cores, an A/A run agrees within about
1% on counters but varies about 4% on wall time.

## Reading a profile

- One instruction holding most of a function's samples, right after a load
  (`mov (%reg,...)`, `cmp %reg,(...)`), is a cache miss. The fix is fewer or
  earlier loads (prefetch, a smaller structure, arithmetic instead of a search),
  not fewer instructions.
- Stores to `self` fields inside a decode loop (`mov %r15,0x40(%rsi)`) mean
  LLVM could not keep the state in registers, usually because an error path in
  the loop allocates. Copy the fields into locals and write them back once at
  the exit (see `TextAlternativeCursor::advance_to`).
- `call` to a small accessor in a hot loop, returning `Result` through the
  stack: mark it `#[inline]`.

## Traps

- **Direct Raw requests bypass creator aliases.** The benchmark corpus stores
  `@t3dotgg`. Production stored `@theo` on 2026-12-21. Check the handle on a
  known video in the target index and compare both spellings through the
  public API. An empty scoped Raw result can mean the handle differs. Keep
  the original run. For a separate timing run, use temporary `CASES_FILE`
  and `CONTRACT_FILE` copies with only that handle changed. Preserve the
  expected IDs and snippet tokens, and report remaining ranking differences.
- **The API caches responses.** The API asks the reader for
  `use_cache=true&cache_ttl=60`, and repeated `/api/search` calls are served from
  that cache in under 5 ms. Benchmark the reader directly with the captured
  requests (header `x-raw-search-key`), as the scripts do.
- **`time_to_first_result_ms` is rounded** to whole milliseconds; time requests
  on the client instead.
- **DWARF call graphs stop at the leaf** in this crate (`perf --call-graph
  dwarf`); build with `--frame-pointers` and use `--call-graph fp` (`-g`).
- **User-only profiling with `perf_event_paranoid=2`** needs both user-space
  events (`-e cycles:u`) and user-only callchains (`--user-callchains`).
  `reader-profile.sh` also limits the ring buffer to `-m 128` to fit the
  unprivileged locked-memory budget. No system permission change is needed.
- **Hybrid-CPU counters are multiplexed** when one `perf stat` asks for both
  `cpu_core/` and `cpu_atom/` events; the ratios then disagree by 3% even for
  identical binaries. Pinning readers to one core type avoids it, and
  `reader-ab.sh` warns when it happens.
- **`_mm_prefetch` is `unsafe`** on this toolchain (it carries an `sse` target
  feature) even though SSE is baseline on x86-64 and a prefetch cannot fault.
- **Seek targets usually ascend, but not always.** Any search that resumes from
  the previous position must validate the hint and fall back (see
  `gallop_partition_point`).
- **Parallel worktrees share `/tmp` and ports.** With several agents working
  at once, binaries and `PERF_TARGET_DIR` under `/tmp` were deleted mid-session
  (2026-10-04), so keep them in a private directory such as
  `~/.cache/<name>/`. `reader-ab.sh` always binds ports 18120/18122,
  `api-diff.sh` 18140-18142, and the Playwright e2e step 4174. A second
  concurrent run fails to warm, or fails with `ERR_CONNECTION_REFUSED`; rerun
  it rather than debugging the change.

## Facts

Measured 2027-01-01 on a Fly performance-4x machine, moving loops to Blood 0.0.30
(9.87M documents in schema 10, 1,330 requests, all responses equal):

- A call into a Blood library costs about 20 ns: every export runs `setjmp` and
  enters and leaves its runtime. Port loops that take a whole batch. Counting
  moments for a quarter of all videos per call took 0.79x the time of the Rust
  loop (median of 160 broad queries) and 1.5% fewer cycles over all requests.
- The algorithm gave that, not the language: the same loop in Rust also took
  0.79x. Loading 64 bits from the current position removes the branch at
  word boundaries.
- Skipping through posting lists did not pay. Alone, a Blood loop reading eight
  distances at a time was 1.3 to 2.4 times faster on a mix of walks. In the
  reader, two walks in three end within three postings. Calling it after four
  postings cost 2% more CPU, and after sixteen it was level, so it was dropped.

Measured 2027-01-02 on a Fly performance-8x machine, building a generation from the
base corpus and the production mutation store (9.89M lines), three runs each:

- Writing the pair indexes in `blood/pairs` took 16 to 18 s instead of 71 to 74 s,
  and the whole build about 259 s instead of 306 s (two pairs of runs in a fair
  order). Every file was byte for byte the same. The build writes 7.8 GB instead
  of 11.4 GB. Peak memory did not change; another stage sets it.
- Most of it should be the algorithm, which was not timed in Rust: a pair is a
  12-byte record of numbers, not two strings, and records are sorted in batches
  instead of collected in hash maps of split shards.
- A profile of 330 searches had no loop left that takes a batch. The largest
  share, 15%, is `TextAlternativeCursor::advance_to`, which moves a few postings
  at a time.

Measured 2027-01-02 on the cloud lab VM, parsing queries in `blood/query`
(schema-9 fixture, 559 lines; 823 reader requests, all bodies equal):

- Query and filter parsing run once or twice per search. The Blood parser took
  about 14.0 µs for a batch of six queries and four filters, against 6.8 µs for
  the Rust parser it replaced. Whole-search latency on that fixture stayed
  within noise. The extra work is Unicode-table walks plus packing tokens
  across the FFI boundary, not the ~20 ns call itself.
- The stripped reader grew by 194 KB, mostly the Unicode 16 tables that keep
  Blood 0.0.30 aligned with Rust `char` methods.

Measured 2026-12-22 while designing [schema 10](../index-format.md), on the full
index:

- Decoding a posting list is limited by branch prediction, not by bytes read. A
  frequency flag inside the ID distance added 187 million mispredictions (11%
  more cycles). Making it branchless was still 6 to 8% slower, because each
  posting then waits for the one before. Separate ID and frequency streams won.
- A cursor must stay in registers: inline the hot path, and pass the cursor by
  value to the cold one.
- Measure on production's CPU. A laptop showed schema 10 level with schema 9; a
  Fly machine showed it 9% slower. Scoring waited for each line's token count,
  read from a 118 MB table. A 10 MB column of its own fits the L3 cache and won
  nearly all of it back.
- Loading a 112 KB zstd dictionary costs 0.4 ms, mostly in page faults. Keep
  decompressors in a pool instead of making one per request.

Measured 2026-12-22 on the Fly canary (shared-cpu-4x, 2 GiB, the 8.1M-document
schema-9 index), 330 requests, three readers interleaved, all responses equal:
CPU 0.72x, p50 10.8 to 7.1 ms, p90 41 to 22 ms, p99 unchanged at 54 ms (broad
phrases such as `this is the end`); two copies of the baseline differed by 2%.
The changes:

- Broad totals count moments from one byte per document (`moments.rs`, 8 MB,
  about 60 ms to plan) instead of a 24-byte record per match. Alone: CPU 0.90x.
- A split pair such as `youknow` scores its shorter posting list and probes the
  longer one at those documents, instead of scoring both lists in full.
- Title probes find a video's targets by document range, without sorting them.
- Field sorts select the page boundary instead of sorting every matched video.

Fat LTO with one codegen unit gave nothing on top (CPU 0.903x against 0.896x),
so the release profile stays as it is. Shared vCPUs throttle once their burst
credit is spent, which inflated some queries 4x; interleave readers and compare
ratios within one run, never times between runs.

Measured 2026-12-18: a quoted query proves which term has the shortest match
list, decodes that list, and probes the others at the surviving documents.
Schema-9 checkpoints are used only when they are already resident and the
targets are sparser than one posting block (128). On a 40,000-document
schema-9 index, `"the design manual"` kept the same response checksum.
Retained posting memory went from 531,600 bytes to 1,200 bytes (heap 532,864
to 1,248 bytes; RSS about 944 KB to 4 KB). Warm search time went from 270 µs
to 27 µs. A borrowed JSONL parse of 4,000 lines took 817 µs and the owned
tree took 1,391 µs. Index build spends the rest of its time after that parse.

Measured 2026-11-16 administrative I/O: a production Tokio worker blocked in
SQLite `pread64` while health requests queued. Bulk mutation summaries need a
covering index because their scalar columns follow large chunk BLOBs; completed
startup checks use a partial missing-summary index. Keep synchronous admin reads
off HTTP workers. Initial index construction still needs a one-time scan. See
[the diagnosis and proof](../performance/admin-io-2026-11-16.md).

Measured 2026-11-16 follow-up: keep `MomentCounter` timestamp-order debug state
out of release builds. Counter slots shrink 24 → 16 bytes on x86-64; three
full-reader comparisons preserved all responses and showed small, order-sensitive
cycle gains. Title-token reuse and a lower document-validation cutoff did not
clear control drift and were reverted. See the
[query-workload record](../performance/query-workload-2026-11-16.md).

Measured 2026-11-16: inlining `DocumentTable::document` removed accessor calls
and allowed callers to omit unused fields. Two full-reader trials matched all
330 responses and used 1.07–1.13% fewer instructions, with 1.63–1.83% fewer
cycles. A cold multibyte-varint split regressed and was reverted. See the
[measurement record](../performance/document-inlining-2026-11-16.md).

Measured 2026-10-17: `DocumentTable::document` retained two checked helper calls
despite the fixed 24-byte record. One complete range check plus direct LE fields
removed them without unsafe code. Five full-reader trials matched all 330
responses and used 2.31% fewer instructions at the median. See the
[assembly and measurement record](../performance/document-decoding-2026-10-17.md).

Measured 2026-10-01 to 2026-10-03:

- Production reader (`ytsearch-raw-production`): AMD EPYC, 4 vCPUs, x86-64-v3
  (AVX2, BMI2, FMA, MOVBE, POPCNT, LZCNT, F16C); no AVX-512. Resident memory
  about 430 MB, of which about 315 MB is anonymous.
- Index: 8,142,650 documents across 32,822 videos. 32,488 videos (99%) have
  contiguous document IDs; video index order follows document order.
- Profile after PR #43 (share of reader CPU): broad-scan document loop
  (`analyze_broad_plans` closure) 26%, `TextAlternativeCursor::advance_to` 12%,
  `StreamingTermPlan::seek` 11%, `TitlePlanCursor::advance_to` 8%,
  `StreamingTermPlan::take_current` 5%.
- Tried without measurable gain (2026-10-04; cycles 0.998, noise 0.4%):
  prefetching metadata in `decode_text_postings` (scoring 16 postings behind
  decoding), prefetching title targets in `decode_targeted_titles`, and
  prefetching both cache lines of a straddling record. Postings visit documents in
  ascending order with small gaps, which the hardware prefetcher already
  follows.

## JavaScript

- V8 bytecode for one function:
  `node --print-bytecode --print-bytecode-filter=<function> file.js`. Copy the
  function into a standalone file with stubbed DOM globals.
- DOM costs only show in a browser. Measure in Chromium through Playwright's
  `page.evaluate`, with real inputs. The `textarea.innerHTML` entity decoder
  cost 48 µs per snippet there, but looked free in Node.
