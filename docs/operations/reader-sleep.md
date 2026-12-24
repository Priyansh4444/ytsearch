# Reader sleep

The Raw reader's RAM is most of the Fly bill, and nobody searches for most of the
day. With `SEARCH_SCHEDULE_MODE=on_demand` in `wrangler.jsonc`, the Worker suspends
the reader when nobody needs it and resumes it, memory intact, when somebody
arrives. `always_on` keeps today's behaviour.

## Who wakes it

| Event | Wakes the reader |
| --- | --- |
| Somebody opens a page (`Sec-Fetch-Dest: document`, not a prefetch) | yes |
| Somebody returns to a page that stayed open (`POST /api/visits`) | yes |
| A search, transcript or shared moment | yes |
| The indexer finds work (`READER_WAKE_URL`) | yes |
| Polls: availability, index status, creator list | no |
| An hourly indexer run that finds nothing to do | no |

A page wakes the reader while the visitor is still reading it. In measurements on
the canary (2026-12-22), the first search finished 1.6, 1.6, 1.7 and 3.3 seconds
after the wake call. A search on an awake reader never waits for any of this.

## Who decides

`ReaderLease` (`worker/reader-lease.ts`), a single Durable Object, makes every
wake and suspend. Each case below has a test in `worker/reader-lease.test.ts`.

| State or event | Result |
| --- | --- |
| Visit while awake | Holds the reader up for ten more minutes |
| Several visits while asleep | One start call, shared |
| Visit while Fly is suspending it | Waits for `suspended`, then starts it |
| Visit during the last check before a suspend | The suspend is called off |
| Indexer or a second reader running, or a request in progress | Stays up |
| `/health` missing or without `idle_seconds` | Stays up |
| Fly refuses the suspend | Stays up; tried again at the next cron tick |
| The object restarts at any point | `asleep` is stored before the suspend call, so the next visit starts it |
| Reader `stopped`: crash, lost snapshot, deploy | Started at the next cron tick, before anybody waits |
| Reader suspended by hand | Started if somebody visited in the last ten minutes |
| A search answers 502 or 504 | The lease is checked against Fly at once |

The API waits up to eight seconds for a resuming reader
(`crates/youtube_search_client/src/waking.rs`). It remembers the reader's address,
because Fly drops a suspended Machine from private DNS and restores the name 2 to
10 seconds after a resume.

## Limits

- Fly may discard a snapshot: on every deploy, on a host migration, or during its
  own maintenance. The next start is then a cold boot, and searches fail until the
  index is warm. The cron starts a `stopped` reader, but a lost snapshot of a
  `suspended` one shows only when somebody wakes it.
- Fly suspends only Machines with at most 2 GB of memory and **no swap**. On
  2026-12-22 the live reader still had 512 MB of swap, and over a week it filled.
  Free memory fell from 1,100 MB after a restart to about zero nine days later.
  Without swap, the kernel stops the hybrid-search sidecar first and keyword search
  continues. Find that growth before you remove the swap.

## Turn it on

Deploy in this order. Each step works with the old version of the next one.

1. Release the reader. `/health` must report `idle_seconds`. Remove
   `init.swap_size_mb` from the Machine config in the same release.
2. Deploy the API, which waits for a resuming reader.
3. Reconcile the indexer (`scripts/fly-run-queue-indexers.sh`), which sets
   `READER_WAKE_URL`.
4. Set `SEARCH_SCHEDULE_MODE` to `on_demand` and deploy the Worker.

Then leave the site alone for fifteen minutes. The Worker logs `reader_suspended`,
and `scripts/check-staging-machines.sh` still passes. Open the site and search. The
Worker logs `reader_woken` with `wake_ms`.

To turn it off, set `SEARCH_SCHEDULE_MODE` back to `always_on` and deploy the
Worker. Its next cron tick starts a sleeping reader. Do not use `wrangler rollback`
past the version that created the Durable Object; Cloudflare refuses it.

## Work on the reader

Wake it before `flyctl ssh`, a release or any direct request, and repeat this
within ten minutes. A running canary also keeps it up.

```bash
curl -X POST https://search.pronsh.dev/api/visits
```
