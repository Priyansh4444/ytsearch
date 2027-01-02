# Builder performance

## Fast path

```bash
# 1. Release binaries. `.` is the working tree.
scripts/perf/reader-build.sh master "$HOME/.cache/ytsearch-build-perf/raw-base"
scripts/perf/reader-build.sh . "$HOME/.cache/ytsearch-build-perf/raw-head"

# 2. Noise floor, then the comparison. Ratios are B/A.
CORPUS=$HOME/.cache/ytsearch-build-perf/corpus \
  scripts/perf/build-ab.sh "$HOME/.cache/ytsearch-build-perf/raw-head" \
  "$HOME/.cache/ytsearch-build-perf/raw-head" 5
CORPUS=$HOME/.cache/ytsearch-build-perf/corpus \
  scripts/perf/build-ab.sh "$HOME/.cache/ytsearch-build-perf/raw-base" \
  "$HOME/.cache/ytsearch-build-perf/raw-head" 5

# 3. Reader parity on the two generated indexes. mismatches=0 is required.
CORPUS=$HOME/.cache/ytsearch-build-perf/corpus \
  scripts/perf/build-diff.sh "$HOME/.cache/ytsearch-build-perf/raw-base" \
  "$HOME/.cache/ytsearch-build-perf/raw-head" 400
```

`build-ab.sh` writes a 320,000-line synthetic corpus when `CORPUS` is missing.
Keep binaries and work directories under `$HOME/.cache`, not `/tmp`.

Judge a builder change by interleaved medians of wall time, CPU, peak RSS,
allocation counts and `index_bytes`. Schema 11 output must stay byte-identical
unless the change is a format revision.

## Traps

- **A count pass that fully decodes posting shards is not free.** The header
  needs the term count, and each position file stores one offset per field
  before its payload. Decoding every shard into owned strings just to learn
  that count doubled spool reads and was the largest allocation source on a
  320,000-line release build (2027-01-02).
- **`perf` on this class of VM.** `perf_event_paranoid=2` rejects kernel
  events. Use `cycles:u` and `--user-callchains`. Some guests also report
  `cycles:u` as unsupported; wall time, `/usr/bin/time` CPU and an allocation
  interposer still work.
- **Do not rewrite document-store compression to chase builder CPU.** zstd is
  about a third of build time, and changing it changes schema 11 bytes.
- **Publication rebuilds from corpus lines.** `youtube-raw-search build` is
  the offline path; `build_publication_candidate` uses the same
  `build_index_from_lines`.

## Facts

Measured 2027-01-02 on a 4-vCPU cloud VM, release build, 4,000 videos × 80
moments (320,000 lines, 336 MB JSONL):

- Ingest chunking and JSON serialize of 4,000 videos was about 1.1 s. Index
  build was about 9 s, so the builder dominates.
- Master peak RSS was about 67 MB. Heaptrack peak heap was 52 MB. The build
  allocated about 50 million times, 3.9 GB in total.
- CPU children: document-store `push` 31%, `write_postings` 23%,
  `read_posting_shard` 21% (called twice), `token_counts` 15%.
- Heaptrack: 19.9 million allocations from `read_spool_posting`, half in the
  term-count pass and half in the write pass; 19.1 million from
  `token_counts`.
- After decoding each posting shard once and reusing spool record buffers,
  interleaved medians on the same corpus were 9.69 s to 8.37 s, 49.96 million
  allocations to 30.06 million, and identical 54,153,784-byte indexes. A/A
  elapsed noise was 1.009. Head heaptrack peak heap was 51.39 MB against
  master's 52.05 MB.

Measured 2027-01-02 on a Fly performance-8x machine with the production base corpus
and mutation store (9.89M lines), two alternating runs each: decoding each
posting shard once took the posting stage from 67 to 69 s down to 41 to 49 s, and the
whole build from 303 to 308 s down to 257 to 290 s. All 15 files were the same.
