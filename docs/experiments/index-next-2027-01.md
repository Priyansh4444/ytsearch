# Index next: what would lower the hosting bill (2027-01-01)

Research and a prototype for a cheaper index that returns the same results.
Everything under "Measured" was run on 2027-01-01 on a throwaway Fly Machine
against a copy of production's index. Nothing was deployed.

## Recommendation

1. **Let the reader sleep.** Searches fell in 3% of ten-minute slots last
   month. Reader sleep (#157) is built and bills the reader only while it is
   awake: about $1.76 a month instead of $17.62 if it is up a tenth of the
   time. No index change saves more.
2. **What blocks sleep is memory, and this PR removes the block.** Fly
   suspends only Machines without swap, and the live reader's swap fills
   because its heap grows and is never given back. The prototype in
   `crates/youtube_raw_search/src/heap.rs` (one allocator arena and a trim
   every five seconds, 100 lines) holds the heap at 69 MB where master settles
   at 194 MB, with identical responses on 1,330 of 1,330 requests and no
   measurable CPU cost. Deploy it with schema 10, which is already merged and
   cuts the index pages a search workload touches from 1,095 MB to 772 MB.
3. **Do not build a search path without a Machine.** Measured below: a search
   reads 12 MB at the median and up to 116 MB from today's files, in 123 to
   406 range requests. A layout made for range reads gets that to 7 MB and 21
   requests at the median, but its cached root is 142 MB, over a Worker's
   128 MB before any query runs, and a broad search needs 240 to 400 MB of
   working memory. Exact counts for broad terms need every matching line, so
   they cannot be had without reading 20 to 29 MB. Once the reader sleeps it
   costs under $2 a month, so there is almost nothing left for this to save.
4. **After that the bill is storage and the worker, not search.** Volumes
   ($8), the queue worker ($6), snapshots ($5) and the API ($2.50) stay as
   they are. A hundredfold cut is not reachable while any of them exists; see
   [Cost](#cost).

A 1 GB reader is possible for keyword search once schema 10 is live, but at a
tenth of the time awake it saves only another $0.71 a month, and hybrid
search's sidecar (618 MB of private memory on the live reader) does not fit in
it.

## The three questions

### 1. What uses the reader's RAM, and is 1 GB enough?

| Part of the 2 GB Machine | Size | Source |
| --- | --- | --- |
| Kernel and init | about 0.1 GB | estimate; the 8 GB lab Machine reports 7,944 MB |
| Hybrid sidecar, private memory | 618 MB: Qdrant 285 MB, the embedding process 333 MB | coordinator, live, two hours after a restart |
| Reader heap | 320 MB before a restart on 2027-01-01, 49 MB two hours after it | coordinator, live |
| Reader heap in the lab | 28 MB at start, 194 MB after 2,660 searches, 350 to 400 MB for an instant during a broad search | measured |
| Index pages in the page cache | 745 MB live. A varied workload touches 1,095 MB on schema 9 and 772 MB on schema 10 | coordinator; measured |

The sidecar holds most of the private memory, and the reader's heap is the
part that grows. With 512 MB of swap in use, the parts no longer fit in 2 GB,
so uncached searches read from the volume. Hybrid search is opt-in; keyword
search is the default.

Which index files the 1,330 requests touched, in MB (file size in brackets):

| File | Schema 9 | Schema 10 |
| --- | --- | --- |
| `documents.blocks` | 290 (1,037) | 209 (412) |
| `postings.bin` | 272 (364) | 179 (241) |
| `documents.meta` | 235 (235) | 94 (94) |
| `positions.bin` | 127 (168) | 126 (168) |
| `bitmaps.bin` | 65 (70) | 65 (70) |
| `accelerators.bin` | 32 (33) | 32 (33) |
| `positions.full.bin` | 25 (28) | 25 (28) |
| `fuzzy.bin`, `lexicon.bin`, `plan-bounds.bin` | 35 (49) | 35 (49) |
| `bigrams.text.bin` | 7 (290) | 7 (290) |
| **Total** | **1,095** | **772** |

`bigrams.text.bin` is the third largest file and almost never read, so
compressing it would save disk and no memory.

**No amount of RAM keeps every search under 200 ms.** With unlimited memory,
14 to 26 of the 1,330 requests took longer, up to 1.3 s. The slowest are
quoted phrases of very common words (`"to the"`, `"and to to"`, `"this is a"`)
and are limited by CPU. That is the subject of #162 and #169, not of memory.

Leaving that tail aside, the smallest memory limit for the reader and its page
cache together:

| Reader | Limit where p95 stays under 200 ms | At 640 MB |
| --- | --- | --- |
| Production release, schema 9 | above 896 MB (p95 241 to 264 ms there) | not run |
| Master, schema 10 | 768 MB (p95 132 to 167 ms) | p50 57 to 80 ms, p95 282 to 303 ms |
| Master with the heap bound, schema 10 | 640 MB (p95 182 to 187 ms) | p50 28 ms |

A 1 GB Machine leaves the reader about 900 MB, so **1 GB works for keyword
search once schema 10 is live**, with or without the heap bound; the bound adds
about 125 MB of margin. A 512 MB Machine does not work: at a 512 MB limit p50
was 103 ms and p95 was 497 ms.

What has to change for 1 GB: schema 10 deployed; the sidecar moved off the
reader or switched off; swap removed; and the release gate rerun at that size,
because activation briefly holds two generations (not measured here).

### 2. Which designs get there?

See [Options](#options) and [A search path with no Machine](#a-search-path-with-no-machine).
In short: finishing schema 10 and bounding the heap get a keyword reader into
1 GB. The rest either save disk, which costs $0.15 per GB a month, or CPU,
which is not what the bill is made of.

### 3. Most dollars per unit of risk

1. Reader sleep, unblocked by the heap bound: about $15.86 a month at a tenth
   of the time awake, estimated. Sleep is built and tested (#157). The heap
   bound changes no file and no result and is undone by deploying the previous
   image.
2. Schema 10: no dollars by itself once the reader sleeps, but it is what
   keeps searches fast in less memory, and so what lets the swap go. It has a
   rehearsed migration and rollback.

## Measured

### Setup

- Fly Machine `performance-4x` (4 dedicated AMD EPYC vCPUs, 8 GB), sjc, image
  `rust:1-bookworm` (glibc 2.36, the same as the production image's
  `debian:bookworm-slim`), kernel 6.12.
- Data: a volume made from snapshot `vs_vyAB8MmO2Y8YC3vOqVmNjaZ9` of the
  reader's volume. Generation 24579, schema 9: 9,874,203 lines, 50,793 videos,
  76 creators, 333,489 terms.
- The Machine ran from 08:56 to 11:24 UTC. The app and its volume were
  destroyed afterwards.
- Readers, each built in its own checkout and target directory:
  `reader-prod` is 79e4124, the release production runs. `reader-master` is
  5952366. `reader-proto` is master plus this PR.
- Schema 10 index: `reader-master reencode <generation> /data/lab/index10`.
  It took 390 s and passed its own check that every line, posting and position
  is equal. Result: 1,466 MB against 2,475 MB.
- Requests (`all.txt`, 1,330 lines): the 330 in
  `scripts/perf/reader-requests.txt`, then 1,000 made by
  [`genqueries.py`](index-next-2027-01/genqueries.py) from the text of real
  hits: random spans of one to four words; 70% relevance, 10% newest, 10% second
  page, 10% quoted. Seed 20270101.
- Each run ([`memrun.sh`](index-next-2027-01/memrun.sh)): one reader in its own
  memory cgroup, which counts its page cache; page cache dropped first; volume
  reads capped at 32 MiB/s and 8,000 IOPS, which is what Fly gives a
  `shared-cpu-4x` ([Fly Volumes](https://fly.io/docs/volumes/overview/));
  `RAW_SEARCH_MAX_CONCURRENT_SEARCHES=2`; one client; every request once per
  pass. "First" is the pass right after start, "again" the pass after it.
  Times are what the client saw, in ms.

```bash
# On the lab Machine, with this directory's scripts in /data/lab.
S9=/data/generations/00000000000000024579 S10=/data/lab/index10
bash memrun.sh prod-s9-896    bin/reader-prod   $S9  896 all.txt 2
bash memrun.sh master-s10-896 bin/reader-master $S10 896 all.txt 2
bash memrun.sh proto-640      bin/reader-proto  $S10 640 all.txt 2
python3 -I parity.py out/prod-s9-unlimited/drive.json out/master-s10-unlimited/drive.json
```

### Latency against memory

`>200` is how many of the 1,330 requests took longer than 200 ms. Peak is the
cgroup's highest usage, heap and page cache together.

| Reader and index | Limit | p50 first / again | p95 | p99 | Max | >200 | Peak |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Production, schema 9 | none | 18.3 / 13.2 | 70 / 59 | 295 / 263 | 1,038 | 24 / 22 | 1,772 MB |
| Production, schema 9 | 896 MB | 43.7 / 58.0 | 241 / 264 | 410 / 433 | 1,062 | 94 / 134 | limit |
| Production, schema 9 | 768 MB | 90.6 | 402 | 675 | 7,522 | 260 | limit |
| Master, schema 9 | none | 17.7 / 11.9 | 81 / 68 | 329 / 306 | 1,337 | 26 / 24 | 1,770 MB |
| Master, schema 10 | none | 14.4 / 10.3 | 65 / 62 | 217 / 201 | 1,167 | 21 / 14 | 1,354 MB |
| Master, schema 10 | 896 MB | 17.9 / 16.5 | 92 / 93 | 219 / 204 | 1,155 | 25 / 16 | limit |
| Master, schema 10 | 768 MB | 21.7 / 23.0 | 132 / 167 | 279 / 295 | 1,157 | 32 / 35 | limit |
| Master, schema 10 | 768 MB, repeated | 25.3 / 27.5 | 150 / 161 | 292 / 302 | 1,318 | 42 / 47 | limit |
| Master, schema 10 | 640 MB | 64.3 / 79.7 | 282 / 303 | 510 / 503 | 1,881 | 138 / 166 | limit |
| Master, schema 10 | 640 MB, repeated | 57.0 / 77.9 | 283 / 302 | 508 / 502 | 1,555 | 119 / 174 | limit |
| Master, schema 10 | 512 MB | 103 / 118 | 497 / 607 | 740 / 894 | 2,951 | 381 / 493 | limit |
| Master, schema 10 | 384 MB | 190 | 816 | 1,295 | 3,738 | 409 of 912 | limit |
| Prototype, schema 10 | none | 18.7 / 13.8 | 82 / 75 | 253 / 239 | 1,077 | 23 / 21 | 1,257 MB |
| Prototype, schema 10 | 896 MB | 16.6 / 15.3 | 84 / 70 | 241 / 212 | 1,162 | 22 / 21 | limit |
| Prototype, schema 10 | 768 MB | 23.0 / 21.7 | 105 / 106 | 275 / 261 | 1,270 | 27 / 27 | limit |
| Prototype, schema 10 | 640 MB | 27.6 / 27.8 | 187 / 182 | 385 / 324 | 1,727 | 58 / 47 | limit |

The 384 MB pass was stopped after 240 s with 418 requests not sent. The two
768 MB and two 640 MB master runs are the same command run twice, an hour
apart; they show how far a run moves by itself.

Identical master runs without a limit varied by about 10% in total time
(33.7, 35.8 and 38.4 s for the first pass), so differences of that size between
rows are not findings.

Startup (checksum every file, then warm) took 78 s for schema 9 and 46 s for
schema 10 under the volume cap.

### Same results

| Comparison | Requests | Different |
| --- | --- | --- |
| Production on schema 9 against master on schema 10 (`parity.py`) | 1,330 | 0 |
| Production on schema 9 against master on schema 9 | 1,330 | 0 |
| Master against prototype, schema 10 (`parity.py`) | 1,330 | 0 |
| Production on schema 9 against the prototype as committed, schema 10 | 1,330 | 0 |
| Master against prototype, `reader-ab.sh` on all 1,330 requests, 2 runs | 1,330 | 0 |
| Master against prototype, `scripts/perf/reader-ab.sh`, 5 runs | 330 | 0 |
| Master against master at 896, 768 and 640 MB | 1,330 each | 0 |

Responses are compared after removing `search_time_ms` and `search_cutoff`,
as `scripts/perf/reader-drive.ts` does.

### The heap

Reader heap (`RssAnon`) on schema 10, no memory limit, sampled five times a
second. "Time" is the total for the first pass against master's 38.4 s in the
same batch.

| Allocator setting | At start | After 2,660 searches | 12 s idle | Peak | Time |
| --- | --- | --- | --- | --- | --- |
| Default (master) | 28 MB | 194 MB | 196 MB | 352 to 399 MB | 38.4 s |
| `MALLOC_ARENA_MAX=1` | 27 MB | 72 MB | not run | 292 MB | 39.8 s |
| `MALLOC_ARENA_MAX=2` | 27 MB | 147 MB | not run | 354 MB | 39.9 s |
| `MALLOC_MMAP_THRESHOLD_=131072` | 27 MB | 50 MB | not run | 248 MB | 52.1 s |
| `MALLOC_TRIM_THRESHOLD_=131072` | 27 MB | 50 MB | not run | 242 MB | 50.4 s |
| Arenas 2 and mmap threshold 1 MiB | 27 MB | 50 MB | not run | 246 MB | 49.9 s |
| **Prototype: one arena, trim every 5 s** | 27 MB | 69 MB | 47 MB | 240 to 282 MB | 40.5 s |
| The prototype as committed, run last | 27 MB | 69 MB | 47 MB | 260 MB | 36.1 s |

The committed code differs from the measured prototype only by lint fixes, so
it was rebuilt and run once more: the same heap, 1,330 of 1,330 responses equal
to master's and to the production release's, and a total time inside master's
own range.

Negative result: a fixed mmap or trim threshold gets the lowest heap but every
search then faults its buffers in again, 30 to 36% more time. Two arenas are
not enough. One arena plus a periodic trim costs little and is what the
prototype does.

What the prototype costs:

| Check | Master | Prototype | Ratio |
| --- | --- | --- | --- |
| `reader-ab.sh`, 330 requests, 5 runs, cycles | 171.5 billion | 172.6 billion | 1.006 |
| The same, instructions | 404.0 billion | 404.7 billion | 1.002 |
| The same with master on both sides, 3 runs, cycles | | | 0.989 |
| `reader-drive.ts`, 330 requests, 3 runs, sum of medians | 6,883 ms | 7,337 ms | 1.066 |
| `reader-drive.ts` p50 / p90 / p99 | 8.9 / 33.1 / 232 ms | 9.2 / 36.8 / 258 ms | |
| Two clients at once, 1,000 requests each, wall time | 31.9 s | 33.3 s | 1.045 |
| The same, p50 / p95 / p99 | 19.5 / 76 / 169 ms | 20.6 / 84 / 183 ms | |

The same comparison on all 1,330 requests, 2 runs (`REQUESTS=/data/lab/all.txt`):

| Pair | Wall ratio | Cycles ratio | Instructions ratio | Different |
| --- | --- | --- | --- | --- |
| Master, master | 1.005 | 0.987 | 0.999 | 0 |
| Master, prototype | 1.019 | 0.999 | 1.001 | 0 |

So the CPU cost is inside the noise of the interleaved comparison (cycles
within 1.3% either way), and wall time is 2 to 7% more when measured
directly. Under a memory limit
the prototype is faster, because the page cache gets the memory back: at 640 MB
p50 went from 57 to 80 ms down to 28 ms.

```bash
# In the master checkout on the lab Machine.
RAW_INDEX=/data/lab/index10 scripts/perf/reader-ab.sh /data/lab/bin/reader-master /data/lab/bin/reader-master 3
RAW_INDEX=/data/lab/index10 scripts/perf/reader-ab.sh /data/lab/bin/reader-master /data/lab/bin/reader-proto 5
bun scripts/perf/reader-drive.ts scripts/perf/reader-requests.txt 3 18130
```

## Cost

Prices from [Fly's pricing page](https://fly.io/docs/about/pricing/), read on
2027-01-01: a shared vCPU is $0.0000008465 a second and comes with 256 MB; RAM
beyond that is $0.000002316 per GB a second; sjc costs 1.1923 times the listed
price; a month is 30 days. That gives $2.62 per shared vCPU and $7.16 per extra
GB a month in sjc. A stopped or suspended Machine is billed only for its root
file system, $0.15 per GB a month. Volumes are $0.15 per GB a month and
snapshots $0.08 per GB after the first 10 GB.

These are list prices and assumptions, not an invoice. The $39 total and its
parts other than the reader are the owner's earlier estimate.

**How long the reader would be awake.** Measured by the coordinator for the
last 30 days: 1,010 searches, 167 of them from browsers, in 132 of 4,320
ten-minute slots (3%) and 98 of 720 hours (14%). The reader stays up ten
minutes after a visit, and also while the indexer has work. So 3% is the
floor and 14% a loose ceiling; the table uses 10%.

| Design | Reader a month | Whole bill | Results | Work left |
| --- | --- | --- | --- | --- |
| (a) Today: always on, 2 GB, schema 9 | $17.62 | about $39 | | |
| (b) Reader sleep (#157) on today's index | $1.76 (from $0.53 at 3% to $2.47 at 14%) | about $23 | identical | remove swap, which is not safe while the heap grows |
| (c) Schema 10 and the heap bound, then sleep, 2 GB | $1.76 | about $23 | identical | deploy both; then (b) is safe |
| (c) with a 1 GB reader, keyword search only | $1.05 | about $22 | identical; no hybrid on the reader | move or switch off the sidecar |
| (d) Search in a Worker over R2, no reader for search | $0, or $5 if the account is not on Workers Paid | about $21 to $26 | broad counts change, see below | a new engine, months |
| (e) A Machine that stops when idle, index on R2 | as (c) while awake | about $22 | identical | the same engine reading by range; slower when cold |

In (d) and (e) a Machine or something else must still hold the mutation store
and accept publications, which the reader does today, so the reader's 20 GB
volume ($3) does not simply disappear.

[R2](https://developers.cloudflare.com/r2/pricing/) is free up to 10 GB and 10
million reads a month, and
[Workers Paid](https://developers.cloudflare.com/workers/platform/pricing/) is
$5 a month with 30 million CPU milliseconds; 1,010 searches a month use a
small part of either. [Tigris](https://www.tigrisdata.com/docs/pricing/) is
$0.02 per GB.

**What a hundredfold cut would take.** After (c) the bill is about $22:
volumes $8, the queue worker $6, snapshots $5, the API $2.50 and the reader
under $2. None of those is search. Getting under $1 means no Fly volume at
all, so the mutation store, the queue and the index would all have to live in
object storage or a Cloudflare database, and indexing would have to run
somewhere that is not billed by the hour. That is a different product
architecture, not an index format. The next steps that are in reach, by
estimate: let the API sleep behind Fly's proxy ($2), and shrink the volumes
and what the snapshots store ($5 to $8, which needs the owner's decision on
backups).

| Smaller change | Saves a month | Basis |
| --- | --- | --- |
| Reader volume 20 GB to 10 GB | $1.50 | list price; a volume cannot shrink, so it means a new volume and a copy of the mutation store |
| Two shared vCPUs instead of four | $0.17 at 10% awake | list price; CPU test not run |
| Publication without rehashing (4.4 GB at 17 MB/s, about 4.3 minutes) | under $1.30 | the worker costs about $0.022 an hour ($6 for 277 hours); at most 720 publications a month |
| Segment-based publication | $2 to $4 | a guess: most of the worker's $6 is rebuilding |

## A search path with no Machine

The design asked about: an immutable index on object storage, read by range,
with a small cached root, queried from a Cloudflare Worker (WebAssembly,
128 MB) or from a small Machine that stops when idle.

### What one search reads

Measured on the real index with [`touch.py`](index-next-2027-01/touch.py): the
reader runs alone in a memory cgroup with read-ahead off; before each request
its file pages are evicted; afterwards `mincore` shows which 4 KiB pages of
each file the search brought back. A range is a stretch of touched pages;
stretches less than 64 KiB apart count as one request. 440 requests: the 330
committed ones, 20 stopword-heavy (`the`, `to the`, `"this is the"`,
`"and to to"` and so on) and 90 quoted phrases of two to five words from real
transcripts.

```bash
# On the lab Machine, as root, with nothing else reading the index.
bash touchrun.sh                                   # writes out/touch10.jsonl and out/touch9.jsonl
python3 -I touchsum.py out/touch10.jsonl           # today's layout
python3 -I proposed.py /data/lab/index10 out/touch10.jsonl   # proposed layout and latency estimate
python3 -I rootsize.py /data/lab/index10           # the cached root
```

Today's layout, schema 10, all files:

| Requests | MB read: p50 | p95 | worst | Range requests: p50 | p95 | worst |
| --- | --- | --- | --- | --- | --- | --- |
| Committed 330 | 10.6 | 81.3 | 103.0 | 130 | 359 | 404 |
| Stopword-heavy 20 | 74.6 | 116.4 | 116.4 | 258 | 359 | 359 |
| Quoted phrases 90 | 21.4 | 107.1 | 112.7 | 76 | 322 | 406 |
| All 440 | 12.0 | 96.4 | 116.4 | 123 | 359 | 406 |
| All 440, production release on schema 9 | 89.4 | 262.8 | 277.6 | 164 | 1,009 | 1,181 |

The live format is far worse to read by range than schema 10: its per-line
records are 24 bytes instead of 8, and the production release reads one for
every match where master reads a byte (`moments.rs`, #155).

Range requests leave out the five small files a reader would keep whole
(`lexicon.bin`, `fuzzy.bin`, `accelerators.bin`, `plan-bounds.bin`,
`bigrams.title.bin`); a search reads 0.4 MB of those at the median and 6.6 MB
at worst. Without merging nearby stretches the counts are 603 at the median
and 4,265 at worst. The worst request is `"this is the"`: 116 MB.

Where the bytes are, all 440 requests (MB at p50 / p95 / worst):
`documents.meta` 8.7 / 79 / 89; `postings.bin` 0.9 / 12 / 18; `positions.bin`
0.2 / 8.3 / 12; `bitmaps.bin` 0 / 6.2 / 7.4; `fuzzy.bin` 0.1 / 4.2 / 6.3;
`documents.blocks` 0.2 / 0.6 / 1.1. The per-line records dominate: a broad
search reads the video and start time of every line it matches, and the worst
case reads nearly the whole 94 MB file.

Dependent round trips, from reading the code rather than from a trace: with
nothing cached, a word's lookup is a binary search of about 18 steps in
`lexicon.bin`, each a round trip. With the small files cached there are three
levels that cannot be fetched together, because each needs the one before:
posting and position lists; then the per-line records of the matches; then the
text of the hits on the page. A search that finds fewer than five results
tries again with fewer words, typo candidates or a split compound, which adds
one level each time, so the worst case is five or six. Inside a level, seeking
within a long list by its skip table is itself dependent: each block read
decides the next.

### The layout I would propose

Keep in the root everything a search needs for every matching line, and store
each word's lists as one extent that is fetched whole. Then a search is two
levels: the extents of its words, then the text of its hits.

| Requests | MB read: p50 | p95 | worst | Range requests: p50 | p95 | worst |
| --- | --- | --- | --- | --- | --- | --- |
| Committed 330 | 2.8 | 22.6 | 24.0 | 22 | 104 | 183 |
| Stopword-heavy 20 | 19.9 | 23.7 | 23.7 | 23 | 24 | 24 |
| Quoted phrases 90 | 11.8 | 20.9 | 28.6 | 7 | 25 | 26 |
| All 440 | 7.5 | 22.8 | 28.6 | 21 | 77 | 183 |

These are computed by [`proposed.py`](index-next-2027-01/proposed.py), not
measured on a built index: the whole posting, frequency and position lists of
the query's words from the lexicon, plus the text blocks the real search
touched. Typo and compound candidates are not counted, so the true figures are
somewhat higher. Round trips: two, plus one for each retry with fewer words.
[`lists.py`](index-next-2027-01/lists.py) prints the lists alone: 10.7 MB at
the median of the 154 distinct queries, 22.5 MB at p95 and 28.3 MB at worst.

It reads less than today's layout because the per-line records are no longer
fetched, but it can never read less than the whole lists of its words: "the"
is in 5,014,961 of 9,874,203 lines.

### The cached root

What the root must hold, in today's encodings
([`rootsize.py`](index-next-2027-01/rootsize.py)):

| Part | MB |
| --- | --- |
| Terms and list extents (`lexicon.bin`) | 16.5 |
| Typo index (`fuzzy.bin`) | 16.3 |
| Block maxima (`accelerators.bin`) | 34.3 |
| Plan bounds (`plan-bounds.bin`) | 19.0 |
| Videos, channels, title pairs | 14.2 |
| Offset tables of both position files, pair table | 12.1 |
| Text block table | 9.9 |
| Tokens per line, one byte each | 9.9 |
| Moment spans per line, one byte each | 9.9 |
| **Total** | **141.9** |

The five largest parts compress from 99.3 MB to 43.0 MB with zlib for
transfer, but they are searched in place, so memory holds the full size.

- **Worker, 128 MB:** does not fit. The root alone is over the limit, which
  [counts WebAssembly memory](https://developers.cloudflare.com/workers/platform/limits/).
  On top of it a broad search holds 20 to 29 MB of fetched lists and, in
  today's engine, 240 to 400 MB of match lists. Fitting would take a two-level
  root (one more round trip per word), block maxima fetched per word, and an
  engine rewritten to rank in bounded memory.
- **256 MB Machine:** does not fit: about 200 MB is usable and a broad search's
  working memory alone exceeds it.
- **512 MB Machine:** fits the root. With the whole index on a local volume
  instead, the reader at a 512 MB limit measured p50 103 ms and p95 497 ms.

### Latency from those counts

Assumptions, which are not measurements: 40 ms for each dependent round trip
to object storage, 100 MB a second once a response is flowing, and six
requests at a time, which is
[the Workers limit](https://developers.cloudflare.com/workers/platform/limits/).
Cloudflare publishes no latency for range reads from a Worker, and the
third-party figures found disagree by an order of magnitude
([Tigris's comparison](https://www.tigrisdata.com/docs/overview/benchmarks/cloudflare-r2/)
reports 5 ms for its own small reads and 606 ms for R2's). The 40 ms sits
between them and should be measured before anyone relies on it.

| Fetch time only, root already cached | p50 | p95 | worst |
| --- | --- | --- | --- |
| Today's layout read by range | 1,266 ms | 2,687 ms | 3,108 ms |
| Proposed layout | 241 ms | 627 ms | 1,439 ms |
| For comparison: today's reader, warm, whole request | 10 to 14 ms | 62 to 65 ms | about 1,100 ms |
| For comparison: master on schema 10, every page cold from the local volume | 224 ms | 1,856 ms | 3,473 ms |
| For comparison: production release on schema 9, every page cold | 1,295 ms | 4,717 ms | 12,274 ms |

The two cold rows are measured, whole requests with read-ahead off. They are
also what the first searches cost after a reader boots cold, for example when
Fly discards a suspended Machine's snapshot.

To the first two rows add the search's own CPU: 10 to 20 ms natively for a
typical search and 0.5 to 1.3 s for stopword phrases, and more in
WebAssembly, which was not measured. A cold start adds the root: 142 MB, or
about 85 MB if only the five largest parts compress, is 0.85 s at the assumed
rate before the first byte of a list is read. "Warm" for a Worker means only that the root is still in
memory; every list is fetched again for every search unless it is cached too,
and the memory for that is what the Worker does not have.

A suspended reader, by contrast, resumed in 0.7 to 3.3 s on the canary
(`docs/operations/reader-sleep.md`) and then answers from memory in 10 to
20 ms, and a page visit wakes it before the visitor types.

### What could not stay identical

- **Exact counts for broad terms.** `found`, the number of videos and the
  number of moments are exact today because the engine visits every match.
  Over object storage that means fetching the whole lists, 20 to 29 MB for a
  stopword query. Reading less, by pruning on block maxima, makes those
  counts estimates. That would be a deliberate change to the API's answers.
- **Sorting by date or views** over a broad match needs every match for the
  same reason, and so does the newest-first order for low-signal queries such
  as `I`.
- **Retries** (fewer words, typos, split compounds) stay identical but each
  costs a further round trip.
- **Hybrid search** needs the embedding model and the vector index, which a
  Worker cannot hold.

Top results for selective queries can stay identical: they need only the
lists of their words and the text of their hits.

### Verdict

Not worth building. It would replace a reader that, once it sleeps, costs
under $2 a month, with a new engine that is slower on every search, changes
counts for broad queries, cannot run in a Worker without a second rewrite for
memory, and still leaves a Machine or a database holding the mutation store.
The saving is at most the $1 to $2 the sleeping reader costs.

The format is worth writing down anyway, because a range-readable generation
is also what a cheaper durable copy would look like: a generation kept in
object storage could be rebuilt onto a fresh volume without a snapshot.

### Format for a range-readable generation (proposed, not built)

Written so that a reader in Rust or Blood needs nothing but this section and
the stream encodings of schema 10, which `engine/postings.rs`,
`engine/byte_column.rs` and `engine/document_store.rs` define and which do not
change. All integers are unsigned and little-endian. A varint is LEB128 of at
most 32 bits. Offsets are from the start of the object they point into. A
generation is a set of objects under `generations/<sequence>/`; none is ever
rewritten.

`root` (held whole by a reader):

| Offset | Bytes | Field |
| --- | --- | --- |
| 0 | 8 | magic `RAWRROOT` |
| 8 | 4 | version, 1 |
| 12 | 4 | section count `n` |
| 16 | 32 | BLAKE3 of every byte from offset 48 to the end |
| 48 | 24 × `n` | sections: kind `u32`, zero `u32`, offset `u64`, length `u64`, ascending by kind |

A reader rejects a root whose digest, version or section bounds are wrong, and
ignores no section: an unknown kind is an error.

| Kind | Section | Layout |
| --- | --- | --- |
| 1 | Counts | lines `u32`, videos `u32`, terms `u32`, text blocks `u32`, lines per block `u32`, mean tokens per line `f32`, largest view, like and comment counts `u64` each |
| 2 | Objects | per object: name length `u16`, name, length `u64`, BLAKE3 32 bytes |
| 3 | Term groups | terms in byte order, 16 to a group. Per group: offset `u32` into section 4. A lookup binary-searches the groups' first terms |
| 4 | Terms | per group: the first term as length `u16` and bytes, then for each later term shared-prefix length varint, suffix length varint, suffix. After each term its record (below) |
| 5 | Tokens per line | the byte column of `engine/byte_column.rs`, one entry a line |
| 6 | Moment spans | one byte a line, as `engine/moments.rs` plans them |
| 7 | Videos | per video: first line `u32`, line count `u32`, published seconds `i64`, views, likes, comments `u64` each, then offsets `u32` into a string area for ID, creator ID, handle and title. A video whose lines are not one run is listed once per run |
| 8 | Text blocks | per block: offset `u64` into `lines`, compressed length `u32`, length `u32` |
| 9 | Text dictionary | the zstd dictionary of `documents.blocks` |
| 10 | Block maxima | as `accelerators.bin`, with each block's byte offset inside its extent added, so a reader may fetch part of a long list |
| 11 | Typo index | as `fuzzy.bin` |
| 12 | Plan bounds | as `plan-bounds.bin` |
| 13 | Pairs | per ordered pair of terms: key `u64` (left term in the high half), offset `u64` into `pairs`, length `u32`, count `u32`, ascending by key |
| 14 | Channels | the bytes of `channels.json` |

A term's record is 48 bytes: for text and then for titles, offset `u64` into
`lists`, ID-stream length `u32`, frequency-stream length `u32`,
position-stream length `u32`; then lines containing the term `u32` and videos
whose title contains it `u32`. The three streams of one field are adjacent in
that order, and a term's title extent follows its text extent, so one range
covers a word.

The other objects:

- `lists`: the extents, in term order, with no header. Integrity comes from
  the object's digest in section 2, checked once when the generation is
  published, not on each read.
- `pairs`: the posting bytes of `bigrams.text.bin`, in key order.
- `lines`: the compressed blocks of `documents.blocks`, in order. Each line's
  start time moves into its block's line header as a varint, so showing a hit
  needs no other object.
- `bitmaps`: unchanged, and optional: a reader that fetches whole extents
  does not need it.

The start time and video of a line are then never fetched for ranking: the
video comes from section 7 and the moment spans from section 6. That is what
removes the 79 MB of per-line records from the read path.

## Options

| Option | Verdict | Why |
| --- | --- | --- |
| Finish schema 10 | **Do** | Measured above: 41% less disk, 30% fewer index pages touched, and a reader that is nearly as fast in 896 MB as today's is with unlimited memory. Already merged, with a rehearsed migration. |
| Bound the reader's heap | **Do** (this PR) | 125 MB less memory that cannot be paged out, identical results, under 1% CPU. |
| Better text compression, separating cold text | Done by schema 10 | Text already lives apart from ranking data and uses a trained zstd dictionary ([zstd on small data](https://github.com/facebook/zstd#the-case-for-small-data-compression)). `document_store.rs` notes level 12 saves 6% more, 26 MB of disk, at three times the build time. |
| Block-max pruning | Keep going in #162 and #169, for latency | The index already stores block maxima (`accelerators.bin`, `plan-bounds.bin`), the idea of [Ding and Suel](https://research.engineering.nyu.edu/~suel/papers/bmw.pdf). It is the only option here that touches the searches over 200 ms. It saves no RAM. It could allow two vCPUs instead of four ($1.65 a month), which was not tested. #169's zero-score fix should land before #162. |
| Elias-Fano or Roaring postings | Reject for now | Partitioned Elias-Fano is smaller than byte-aligned codes ([Ottaviano and Venturini](https://doi.org/10.1145/2600428.2609615), [Pibiri and Venturini's survey](https://arxiv.org/abs/1908.10598), [Vigna](https://arxiv.org/abs/1206.4300)). But postings are 179 MB of the pages touched; even a third off is 60 MB, which crosses no Fly size step, and it rewrites the hottest loop, whose speed `reader-performance.md` found is set by branch prediction. [Roaring](https://arxiv.org/abs/1603.06549) suits sets used as filters; `bitmaps.bin` is 70 MB and holds only frequent terms, where a plain bitmap is already the dense case. |
| Decoded-block cache (#163) | Works against this goal | It adds 32 MB of heap for about 9% less time. On a Machine sized by memory that is the wrong trade. |
| Immutable segments with merges | Separate project | It would make publication cost follow the change instead of the corpus. It needs corpus-wide statistics kept across segments for scores to stay equal, deletes for replaced videos, a merge policy, and every query path reading several segments. That is most of the engine, and the bill it attacks is the worker's $6. Do it when 71-minute freshness is the problem. |
| Cheaper publication without segments | Small, safe steps | The 17 MB/s is Fly's volume cap for a `shared-cpu-2x` (16 MiB/s), not BLAKE3. So the cost is bytes read: schema 10 cuts them 41%, and hashing while writing would remove the second read. The reader already shares unchanged files between generations by hard link: 13 of the 15 files of generations 24571 and 24579 on the snapshot are the same inodes. |
| Cold files on Tigris or R2 | Reject | Measured in [A search path with no Machine](#a-search-path-with-no-machine). [Tigris](https://www.tigrisdata.com/docs/pricing/) is $0.02 and [R2](https://developers.cloudflare.com/r2/pricing/) $0.015 per GB a month; the whole index is 1.5 GB, so it saves cents, and each cold read becomes a network request. [Quickwit](https://quickwit.io/docs/overview/architecture) shows the design works for large log indexes that accept slower first reads. |
| Tantivy | Reject for this goal | [Tantivy](https://github.com/quickwit-oss/tantivy/blob/main/ARCHITECTURE.md) has what this engine lacks, segments and merges, and it is well tested. It maps its files into memory as this engine does, so it would not need less RAM. Ranking here (proximity, ordered pairs, moments per video, compound recovery, the typo rules) would have to be rebuilt as custom scorers, and results could not stay identical, so the 152 judged queries would have to be scored again. Weeks of work for no saving on the bill. |

## Migration and rollback

**Schema 10.** Follow [index format](../index-format.md): `keep`, deploy the
reader, deploy the worker, let one publication finish, compare searches. Going
back is `restore`, then the old reader and worker.

**Heap bound.** It changes no file and no protocol.

1. Merge after CI. It applies only to `serve` and `serve-mutable`; builds are
   untouched.
2. Run the release gate on the canary and compare `RssAnon` with the current
   reader after the same requests. Expect it to settle near 70 MB instead of
   190 MB in `serve` mode; `serve-mutable` has more in it and was not measured.
3. Ship it with the next reader release.

To try the arena limit alone, without this code, set `MALLOC_ARENA_MAX=1` on
the Machine. To go back, deploy the previous reader image.

**Sleep.** After schema 10 and the heap bound have served for a week and the
reader's `RssAnon` has stayed level: remove `init.swap_size_mb`, then follow
"Turn it on" in [reader sleep](../operations/reader-sleep.md). To go back, set
`SEARCH_SCHEDULE_MODE` to `always_on`.

**1 GB.** Only after schema 10 has served for a week: move or switch off the
sidecar, remove `init.swap_size_mb`, set the Machine to 1 GB, and run the
release gate through one activation before relying on it. Going back is one
Machine update to 2 GB.

## Not verified

- Production was off limits. The live figures (sidecar 618 MB, reader heap 320
  and 49 MB, 745 MB of file pages, the traffic counts) are the coordinator's.
  The lab ran `serve`, not `serve-mutable`, so it had no mutation store, admin
  routes or publication, and whether the live heap's growth is the same arena
  retention was inferred from the lab, not observed in production.
- Nothing about object storage was run: no bucket, no Worker, no WebAssembly
  build. Bytes and ranges per search are measured on local files; the layout
  figures are computed from the lexicon; latency is arithmetic on an assumed
  40 ms a round trip and 100 MB a second.
- Dependent round trips were counted by reading the code, not traced.
- The proposed format is a specification only. No writer or reader exists.
- How long the reader would really be awake under `on_demand` was not
  measured; 10% is between the 3% of slots with a search and the 14% of hours
  with one.
- Activation on a 1 GB Machine, when two generations are open, was not run.
  The earlier schema-10 canary exceeded its memory threshold and this work did
  not find out why.
- The lab had dedicated vCPUs. Shared vCPUs throttle once their burst is
  spent, so the CPU-bound tail would be slower in production. Two vCPUs were
  not tested.
- The memory limit was a cgroup on an 8 GB Machine, not a Machine of that
  size. The 900 MB available on a 1 GB Machine is an estimate.
- The 1,000 generated queries come from text near the benchmark's hits. They
  are harsher than real traffic, 41 searches a day, in how much of the index
  they touch, and may be milder in other ways.
- `scripts/raw-schema-differential.sh` was not run: it needs user systemd
  units, which the lab image does not have. `parity.py` compares the same
  responses at the reader.
- How much of a generation changes when one video is added was not measured;
  the snapshot held two generations with equal index files.
- On the lab Machine `cargo fmt --check`, `scripts/check-rust-lints.py` and
  `cargo test -p youtube_raw_search` passed (235 passed, 9 ignored).
  `bun run check:precommit` and `bun run check` were not run there; CI runs
  them.
- The heap test in `heap.rs` reads the process's own `RssAnon`. Another test
  allocating tens of megabytes at the same moment could make it fail.
- Dollar figures are list prices and the stated assumptions, not an invoice.
