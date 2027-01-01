# Index format

The files of a Raw generation, why schemas 10 and 11 are laid out as they are,
and how production moves to them and back. Code: `crates/youtube_raw_search/src/format.rs`
and the modules named below.

## Schema 10

Schema 10 holds the same facts as schema 9 in fewer bytes. Ranking, snippets and
counts do not change; a difference between the two is a bug.

Measured on a copy of production's index (9,869,612 lines, 76 creators,
2026-12-22):

| File | Schema 9 | Schema 10 | What changed |
| --- | --- | --- | --- |
| `documents.blocks` | 1,087 MB | 432 MB | A line repeats its video's fields and both neighbours' text. Only a video's first line is kept whole; the rest keep their text and duration. zstd uses a dictionary trained on the first blocks. |
| `postings.bin` | 381 MB | 252 MB | Seven postings in eight occur once, so a bit says so and only the rest store a frequency. |
| `documents.meta` | 247 MB | 99 MB | Lines per block is fixed, so a line needs no location. Token counts have a column of their own, a byte each: 9 bytes a line instead of 24. |
| `videos.json` | 90 MB | 13 MB | A video's lines are stored as runs, not as a list of IDs. |
| The other ten | 670 MB | 670 MB | `positions.bin` has one byte per posting and lists the few that need more. |
| **Total** | **2,475 MB** | **1,466 MB** | **251 to 148 bytes per line, 41% smaller** |

The byte layouts are documented where they are read:
`engine/document_store.rs`, `engine/postings.rs`, `engine/byte_column.rs` and
`engine/video_documents.rs`.

Two rules keep the smaller form safe:

- **The writer checks every line.** It rebuilds each shortened line exactly as a
  reader will and keeps the line whole when the result differs. An unusual line
  costs space, never correctness.
- **IDs are stored apart from frequencies.** A scan skips far more postings than
  it scores. Folding a frequency flag into the ID distance used 11% more cycles,
  from mispredicted branches.

Server time for 330 benchmark requests, old release on schema 9 against the new
one on schema 10, on a Fly machine with production's CPU: p50 11.0 to 11.5 ms,
p90 50.9 to 38.8, p99 310 to 286, CPU 1.01x. Rebuilding the lines of a page
costs about 0.5 ms, and phrases of only very common words take 10 to 20% longer.

The new reader is slower on an older schema (CPU 1.24x on schema 9), because it
keeps only a plain decoder for it. That lasts from the reader's deploy until the
next publication, and after a rollback of the data alone.

## Schema 11

Schema 11 is schema 10 with a smaller `bigrams.text.bin` and `bigrams.title.bin`.
The other twelve files are byte for byte the same.

These two files list, for every pair of common words, the lines or titles where
the pair is adjacent and the position where it first ends. Schema 10 wrote a
distance and a position per posting as varints: at least two bytes, when the
position needs five bits. Schema 11 stores each list as an
[Elias-Fano](https://arxiv.org/abs/1206.4300) list whose fixed-width fields hold
an ID's low bits and its position together. `engine/pair_list.rs` documents the
bytes.

A search looks these lists up for the lines it has already matched, so it now
passes 64 bits of list at a time instead of decoding every posting before the one
it wants. Elias-Fano was rejected for `postings.bin`
([research](https://github.com/Priyansh4444/ytsearch/pull/175)) because that
rewrites the loop every search runs; no such loop reads these files.

Measured on a copy of production's index (9,874,203 lines, 2027-01-01), each
converted from the same schema-9 generation:

| File | Schema 10 | Schema 11 |
| --- | --- | --- |
| `bigrams.text.bin` (278,777 pairs, 113,391,091 postings) | 304.3 MB | 250.8 MB |
| `bigrams.title.bin` (25,657 pairs, 126,085 postings) | 0.97 MB | 0.93 MB |
| The other twelve and the manifest | 1,161.2 MB | 1,161.2 MB |
| **Total** | **1,466.5 MB** | **1,413.0 MB (3.6% smaller)** |

Priced on the same index and left alone, because each one changes what a scoring
loop reads (estimates, not built):

| Change | Would save |
| --- | --- |
| First positions in 6 bits instead of 8 (`positions.bin`). Five bits save no more: 1.4% of positions are above 30 and would have to be listed. | 43 MB |
| A line's video and start in 32 bits plus a base per 32 lines (`documents.meta`). The 50,793 videos make 51,151 runs of lines, so some blocks need the wide form. | about 38 MB |
| Checkpoints without the three numbers a schema-10 reader can derive (`accelerators.bin`) | about 15 MB |

## Proof

| Claim | Check |
| --- | --- |
| Every line, term, posting, position, word pair and bitmap is equal | `youtube-raw-search reencode <index> <new-index>` converts an index, reads both back and fails on any difference. Passed on production's index: 173,008,556 postings into schema 10 and 173,093,652 into schema 11. |
| Searches are equal | `RAW_INDEX=<schema-9> RAW_INDEX_B=<schema-10> scripts/perf/reader-ab.sh <old-reader> <new-reader>`: 330 of 330 responses identical. Schema 10 against 11: 1,910 of 1,910, with creator filters, typos, empty results, and quoted and unquoted stopwords among them. `scripts/raw-schema-differential.sh` compares through the API. |
| Older generations still open | `schema_ten.rs` reads a schema-9 index written by that release (`crates/youtube_raw_search/tests/fixtures/schema-9`), and a schema-10 index with its bigram files |
| Damaged files fail instead of panicking or lying | `engine/postings.rs` and `engine/pair_list.rs` tests change every byte or bit of a list; startup verifies every checksum |
| The migration below, forward and back | `scripts/rehearse-schema-migration.sh <old-bin-dir> <new-bin-dir>` runs both releases' binaries over one state directory |

## Migration

Nothing converts an index in production. Every publication builds a whole
generation from the mutation store, so the first one after the rollout has the
new schema. `reencode` is a proof tool.

Production still serves schema 9 (2027-01-01). Releasing this code moves it
straight to schema 11; the steps and the way back are the same from 9 and from
10, and both were rehearsed. Where this section says schema 10, read the schema
of the release being deployed.

Order: run `keep`, deploy the reader, deploy the queue worker, let one
publication finish, compare searches.

```bash
# Before the new reader is deployed. The image does not contain the script, so
# send it along. `restore` below works the same way.
flyctl ssh console --app ytsearch-raw-production --machine d89303da029328 --command \
  "bash -c 'base64 -d <<<$(base64 -w0 scripts/raw-generation-rollback.sh) | bash -s -- keep \$RAW_SEARCH_STATE_DIRECTORY'"
```

Before rollout, record the current and candidate reader and worker image
digests, the active generation and its schema, the retained generation from
`keep`, and the time of the last successful publication. Verify the backup
with the old reader in the migration rehearsal. The reduced index size is
an on-disk measurement, not a memory measurement.

Keep the reader at its present size and retain its current swap configuration
through the first schema-10 activation: activation holds two generations open.
Use the [publication release gate](operations/raw-publication-release.md) on an
isolated production-sized corpus with the exact candidate reader and builder
overlays. Record activation RSS, cgroup memory (including swap accounting),
OOM events and disk high-water usage in addition to search parity. A passing
self-host image build is not evidence for the production overlay.

After promoting the verified reader image, follow the release guide's hybrid
configuration check: keep any temporary config-permission workaround until the
fixed overlay is active, and then verify the returned search mode is hybrid,
not just HTTP success. Confirm a new publication finishes and the active
generation advances before treating the migration as complete.

### Every state it can meet

"Rehearsed" is a numbered step of the rehearsal; "test" is a Rust test.

| State when the new release starts | What happens | Checked |
| --- | --- | --- |
| Active generation is schema 6, 7, 9 or 10 | It serves unchanged until the next publication | rehearsed 2 |
| Nothing new to publish | Schema 9 keeps serving; `prepare` answers with a conflict | by reading |
| No active generation, only the base index in the image (schema 6) | The base serves; the first publication is schema 10 | by reading; rehearsed 1 does it with the old release |
| New reader, old worker | The worker stops before it builds: `deploy matching reader and worker`. Mutations wait. | rehearsed 3 |
| Old reader, new worker | The same | rehearsed 3 |
| A job of the old format was left behind | It is retired. Its snapshot came from the store, so nothing is lost. | rehearsed 4 |
| A build of the old format was left on the worker, verified or not | The worker removes it before it checks for free space. Nothing else would, and the 4.4 GB would keep every later build below the 8 GB it needs. | rehearsed 4, test |
| The reader restarts during a build | The active generation serves and the build is started again | rehearsed 6 |
| It stopped after moving a generation into place, before activating it | The retry finds the files there, checks them and activates them | test |
| The same, but the retry was built by another release | The unserved directory is replaced | test |
| The worker stops while adding accelerators | Nothing was uploaded; the next pass builds again | by reading |
| Upload is damaged | Refused before activation; the active generation stays | test |
| Second schema-10 publication | The last schema-9 generation is deleted. Only `kept-generation` can still go back. | rehearsed 5 |
| Active generation does not open | The reader does not start. It never falls back to the base index, which would silently lose newer videos. | rehearsed 5 |

Disk: the first schema-10 generation shares almost no files with the one before
it, so the volume briefly holds both, and `kept-generation` holds 2.4 GB until it
is deleted. Production used 11 of 20 GB (2026-12-22).

### Going back

The old release opens neither a schema-10 generation nor a schema-10 job, so
redeploying it is not enough.

1. Pause publication (stop the queue worker).
2. On the reader's Machine, run
   `scripts/raw-generation-rollback.sh restore "$RAW_SEARCH_STATE_DIRECTORY"`.
   The running reader keeps serving what it has open.
3. Deploy the old reader, then the old worker. The old worker does not remove a
   schema-10 build left under `RAW_PUBLICATION_WORK_DIRECTORY`; delete it by hand
   if one is there. Searches answer as of `keep` until the next publication,
   which includes every mutation made since (rehearsed 7 and 8).

Search readiness and publication freshness are separate rollback checks.
A rollback worker built before the 2026-12-23 publication transport fix may
again stop uploads after 30 seconds without progress, even while the old
reader serves searches. Verify that the recovered worker actually publishes
and the active generation advances. Rehearse any transport backport with
the old schema before using it as a rollback artifact. Do not retire the kept
generation solely on a green search health check.

`restore` can be run again after an interruption at any point. It moves newer
generations to `rolled-back/` instead of deleting them. The new release can take
over again afterwards (rehearsed 9).

### Afterwards

Once schema 10 has served for a week, with successful publications and the
rollback checks documented above verified, delete `kept-generation` and
`rolled-back`. Once the base index in the image is rebuilt as schema 10, delete
the readers for schemas 6 to 9.
