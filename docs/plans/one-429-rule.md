# One rule for HTTP 429

## Problem

The transport retry layer (`ia-core/src/retry.rs`, `LoggingRetryStrategy`)
leaves every 429 to the caller. Each caller handles it its own way:

1. `ia metadata export`, `ia metadata modify` (and `-m` writes) and
   `ia metadata import` resend after a 429 with no attempt limit. A
   `Retry-After: 0` is passed to `RateLimiter::pause_for(0)`, so every
   worker resends at once, without end.
2. These fail on the first 429: `ia tasks list` (and every other read of
   the Tasks API: `tasks log`, `tasks rate-limit`), a single metadata read
   (`metadata::get`, so `ia metadata <id>`, `--exists`, `--formats`, and
   every other caller), the item fetch before a download, `ia config login`
   and the key check. Login also turns the 429 into an `Auth` error and
   loses the `Retry-After` value.
3. `ia tasks submit` and `ia tasks rerun` wait 2 s doubling to 60 s with no
   jitter instead of the standard schedule, and the comment above
   `submit_with_retry` says the transport may also retry a 429, which it
   does not.
4. The metadata read that confirms a retried multipart completion answered
   `NoSuchUpload` (`object_landed` in `ia-core/src/upload/multipart.rs`)
   has no 429 handling: a 429 there reports a finished upload as failed.

## The rule

One type in `ia-core/src/retry.rs`, `RateLimitRetry`, decides every wait
after a 429, and one function, `retry_rate_limited`, runs a request under
it. Batch commands that pause all workers use the same type through
`RateLimiter::retry` (account, metadata modify and import) or directly
(metadata export, which also halves its concurrency).

- **`Retry-After` honoured.** A positive `Retry-After` (seconds or HTTP
  date) is the wait.
- **Floor: 1 s.** No resend sooner than 1 s after a 429, so a
  `Retry-After: 0` cannot spin. This is the floor `ia account` already
  used.
- **Header absent, or 0: the floor plus the standard schedule's draw**
  (`backoff_policy` with `STANDARD_MIN_DELAY` 1 s and `STANDARD_MAX_DELAY`
  60 s, full jitter): 1–2 s for the first resend, 1–3 s for the second.
  Adding the floor instead of raising the draw to it keeps the first wait
  spread out; raised, every client's first draw (at most 1 s) would become
  exactly 1 s. `Retry-After: 0` is treated as no instruction, so a server
  that keeps answering 0 is backed off.
- **Upper bound on one wait: 10 minutes.** A `Retry-After` above that is
  not waited: a single request fails at once with `rate limited (retry
  after Ns)`, naming the wait the server asked for. Resending earlier would
  ignore the server; sleeping longer unattended cannot be told from a hang.
- **A batch stops on it.** In a batch (metadata export, modify, import;
  account; batch tasks submit and rerun) the same answer stops the run
  (`RateLimiter::stop`): the item that got it fails, no further request is
  sent, items not yet sent are not reported or logged (a rerun with the
  same job log picks them up), and the command says why and exits 1.
  Without this, each remaining item would be sent at once and fail the same
  way: one request per item with no pause, which is what the rule exists
  to prevent.
- **Bounded attempts.** Each call site has a budget of resends; past it the
  last `IaError::RateLimited` is returned.

`IaError::RateLimited { retry_after }` keeps its type. Its value is now the
header as sent, 0 when absent, at every producer (the Tasks API and search
already did this; metadata read and write used 30, account used 30 with a
1 s minimum). The consumers read 0 as "use the schedule".

## Budgets

| Path | Before | After |
|---|---|---|
| `tasks submit` (`--max-retries`) | 10 | 10 |
| `tasks rerun` (`--max-retries`) | 3 | 3 |
| search | 3 | 3 |
| `ai` LLM calls | 5 | 5 |
| `update` | 3 | 3 |
| Tasks API reads (list, log, rate-limit check) | 0 | 3 |
| `metadata::get` (single read, download item fetch, multipart completion check, every other caller) | 0 | 3 |
| login, key check | 0 | 3 |
| metadata schema fetch (`ia metadata audit`), the read in `ia metadata modify --dry-run` | 0 | 3 |
| metadata export, modify, import (per item) | unlimited | 10 |
| account lookup, lock (per request) | unlimited | 10 |

Three for a single request matches search and the transport's 5xx budget.
Ten for a batch item matches `tasks submit` and `upload`, the other batch
writers: one item in a long run should survive a longer throttle than an
interactive command. No new flags: none of these is a number a user has a
reason to set.

A worker whose 429 arrives while another worker's pause is running waits
out the rest of that pause and then the rest of its own wait, so no worker
resends sooner than 1 s after its own 429.

The upload dashboard's task poller asks again every 15 s on its own, so it
calls the Tasks API with no resends (`list_tasks_with_rate_limit` with a
budget of 0).

`tasks --wait` polling keeps its own rule (it is waiting for a task, not
retrying a request, and already ends on `--timeout`); it already never
resends at once, since a `Retry-After: 0` waits the poll interval.

## Out of scope

- The IA-S3 upload retry path (single PUT and multipart, 503 SlowDown and
  the 429 it also retries), which keeps `Retry-After: 0` as "resend at
  once" by design, and collection create, which uses it.
- The per-file download GET retries (`download/mod.rs` and
  `download/parallel.rs`), which retry a 429 and a 5xx together under
  `-R/--retries` and halve the server's connection budget. Moving them to
  this rule touches `download/parallel.rs`, which is being changed
  elsewhere; filed as a follow-up.
- `ia speedtest`, which has its own documented rule.
- The `ia ai` collection-config requests (`ai/ia_config.rs`, alpha builds
  only), which still fail on a 429; filed as a follow-up.

## Tests

Hermetic (wiremock). Written first, each failing on main:

1. `ia metadata modify` against a server that always answers 429 with
   `Retry-After: 0` ends with an error after a bounded number of requests,
   none sooner than 1 s after the previous one (on main: unbounded
   requests, no wait).
2. `ia tasks list` and `metadata::get` succeed after one 429 (on main:
   fail).
3. `tasks submit` with no `Retry-After` waits the standard schedule: unit
   tests of `RateLimitRetry` (floor, cap, schedule, budget).
4. `object_landed` confirms a completion after one 429 on its metadata
   read (on main: reports the upload as failed).

## How the real endpoints answer a 429

Not verified. The exact `Retry-After` values archive.org sends on each
endpoint were not probed: several of these endpoints return account data.
