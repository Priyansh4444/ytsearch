# Search quality

## Contract

Best-match ranking, not mandatory all-term matching. Low-signal queries use
newest-for-filter ordering. Stopwords must not dominate snippets. Results group
multiple timestamp hits into video cards; `SearchSort` lives in `youtube_api`.

## Diagnosing compact-query release failures

If `scripts/check-raw-search-engine.sh` fails on typo overlap, compare
`blackhole`, `"blackhole"`, `black hole` and `blackhloe` on the same generation.
The check requires eight shared videos in the first ten and the compact
query's lead video in each typo's first three.

On production generation 24234, both compact and quoted searches returned
five videos. The spaced query returned 386 and the typo returned 334. Five
ordinary results stopped both typo correction and compound recovery. An older
schema-9 fixture returned 317 for the compact query and missed this boundary.

Five ordinary results still stop fuzzy expansion. With five to nine videos,
an unfiltered search grouped by video can also match an unambiguous split
when at least ten distinct videos contain the two words in order and adjacent.
Both parts must have at least three characters. The posting and proximity
limits still apply. Quoted searches stay literal.

## Dropping words when a search finds too little

Raw matches a query as a conjunction of its words. When that finds fewer than
five chunks it keeps a subset of the words (`terms_retention_order` in
`crates/youtube_raw_search/src/engine.rs`):

- A query with a common word (in at least 1% of transcript chunks and at least
  1,000 of them, such as "why", "does", "think") keeps its **rarest** words and
  drops the most common first. Questions put the topic last ("why he dropped
  prisma"), and dropping from the right kept the filler.
- A word that is in no transcript is dropped before any other. Keeping it made
  every smaller query fail, which cost typos half their hits.
- A query of only uncommon words keeps its **leading** words as before. Its
  words rarely share a chunk, the rarest least, so rarest-first stopped at one
  incidental word; on a held-out set it lost 5 of 20 keyword searches.
- Common means transcript frequency. Counting title matches called "game"
  filler and lost another keyword search.

This only runs when the full conjunction is too small. "who is dan abramov"
still finds 7 videos against 69 for "dan abramov", because seven chunks say all
four words; `mode=hybrid` rewrites the question for that case. Applying the
rewrite to every lexical search cost exact quotes that begin with "did" or "is"
(8-word quotes 99.0% to 97.0%), so it stays in hybrid.

Measured on a local index of all 8.1M archived chunks (69 channels), replaying
201 random moments (3 per creator) with generated queries; first 12 results,
right video first, 95% bootstrap intervals in the PR:

| Query | Before | After |
| --- | --: | --: |
| 8 or 4 exact words, three rare words | unchanged | unchanged (identical top 12 on all 603) |
| One letter wrong | 43.3% | 81.6% |
| Question | 0.5% | 11.1% |
| Question and creator filter | 6.4% | 27.7% |
| "The part where…" | 0.5% | 13.8% |

On 40 held-out moments with queries written by another model, keyword searches
held at 13 of 20 and questions went from 0 of 20 to 8 of 20. Gemma graded the top
three results of changed queries: the top result was on topic 3% to 9% of the
time before and 31% to 39% after for questions, and 41% to 76% for typos. Latency
was unchanged (median 70 ms, p99 under 650 ms, sequential).

To repeat it, build an index from the archive with `youtube-raw-search build`,
serve a baseline and a patched build, and replay one query set against both.

## Verification

After relevance changes, exercise low-signal, stopword and creator-filtered queries:

```bash
curl -fsS 'https://ytsearch-api-raw-production.fly.dev/api/search?q=fable%20on%20high&youtuber=%40t3dotgg&per_page=10' | jq '.videos[0:5] | map({title,published_at,title_highlight,hit_count:(.hits|length), first:.hits[0].text_highlight})'
curl -fsS 'https://ytsearch-api-raw-production.fly.dev/api/search?q=I&youtuber=%40t3dotgg&per_page=10' | jq '.videos[0:5] | map({title,published_at})'
```

`I` should return Theo's most recent indexed uploads first. `fable on high`
should put `A proper guide to Fable 5` near the top with relevant snippets.
Use `scripts/raw-schema-differential.sh` before shipping an
[index-format](../index-format.md) change;
use the [API differential](api-changes.md) for response-preserving API changes.

For ranking changes beyond these spot checks, the
[use-case evaluation](../experiments/semantic/ranking-eval-2026-10-17.md) scores
152 judged queries (quotes, paraphrases, questions, typos, vague and topic
queries) with `scripts/semantic-eval.py`. Lexical currently scores 0.97 MRR@10 on
exact quotes but 0.04 on questions; keep the quote score when changing lexical.
