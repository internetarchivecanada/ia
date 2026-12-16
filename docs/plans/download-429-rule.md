# Per-file download retries under the 429 rule (#226)

## Problem

The per-file download retries resend a request answered `429` with the
`5xx` answers, under `-R/--retries`, waiting
`retry::wait_before_retry`: the server's `Retry-After` as given, or the
standard schedule's draw. So `Retry-After: 0` resends at once, and a
`Retry-After` of an hour is slept through in full. Every other `429` in
ia-cli follows `retry::RateLimitRetry` (`docs/usage.md`, "Rate limiting
(429)"): at least 1 s, no header means 1 s plus the schedule's draw, and a
`Retry-After` over 10 minutes is not waited out.

The two retry sites:

- `download::with_retries` (`ia-core/src/download/mod.rs`): a whole file,
  and every attempt of a file, including the first request of a split
  download. Zip listings and members (`download/zip.rs`) share it.
- `parallel::Budget::after_failed_request`
  (`ia-core/src/download/parallel.rs`): one stream's range request in a
  split-range download.

## Change

One function in `download/mod.rs` decides the wait for both sites, from
the error, the schedule and the retry number:

- A `429` (`IaError::Http { status: 429, .. }` or `IaError::RateLimited`):
  `retry::rate_limit_wait` on the site's own schedule, the function
  `RateLimitRetry::next_wait` and `ai/client.rs` use. A positive
  `Retry-After` is the wait, at least 1 s; none, or `0`, is 1 s plus the
  schedule's draw.
- A `429` whose `Retry-After` is over 10 minutes: no wait and no resend.
  The file fails at once with `IaError::RateLimited { retry_after }`
  (`rate limited (retry after Ns)`, `--json` code `rate_limited`), on both
  paths alike. A split-range download keeps its `.part` and journal as it
  does for any other failure, so the next run resumes it.
- Anything else retryable (a `5xx`, a dropped connection, a short body, a
  checksum mismatch): `retry::wait_before_retry`, as now.

## Settled by consistency

**Budget: a `429` keeps sharing `--retries` with the `5xx` answers.** Two
sites already retried a `429` together with `5xx` under one count when the
rule was introduced (#228): the LLM client (5) and the self-updater (3).
#228 kept that count and changed only the wait (`ai/client.rs` calls
`rate_limit_wait` inside its shared loop). Sites whose `429` count is its
own (`tasks submit --max-retries`, the metadata and account batches) had a
`429`-only budget before #228 too. The download retries are of the first
kind: `--retries` is documented as the count for every retryable failure,
so it stays the count, and no new flag is added.

**Connection budget: a `429` keeps halving it.** The rule says how long to
wait before a resend; it does not say how many requests may be in flight.
Where #228 met concurrency it kept the command's own reaction:
`metadata export` still halves its concurrency on a `429`, and the batch
commands still pause every worker. The download's own reaction is the
per-datanode halving in `ServerSlots::report`, which also backs the
operations contract of at most 6 connections per datanode pair. It is
unchanged.

## Not settled here

A `Retry-After` over 10 minutes fails one file. #228 stops a whole batch
in that case, so that the items not yet sent are not each sent once and
answered `429`. A download run has no such stop: with many files on the
same datanode, each later file sends one request and fails, one after
another (the datanode's budget has dropped to 1). Before this change each
of them waited the full `Retry-After` instead. A run stop for downloads
needs the CLI's reporting and job log of files not sent, outside this
change; it is a follow-up issue unless asked for here.

## Tests (before the change, failing on main)

Each test checks the waits from the request side, with lower bounds only
(a sleep can run long, never short), and no fixed sleep in the test.

- Whole file, `429` with `Retry-After: 0`: the resend comes at least 1 s
  later (on main it is at once).
- Whole file, `429` with `Retry-After: 3601`: one request, the file fails
  with `RateLimited { retry_after: 3601 }` within a 30 s timeout (on main
  it sleeps an hour; the timeout fails the test).
- Split-range download, the same two cases on one range.
- Unit tests of the wait function: a `5xx` with `Retry-After: 0` still
  resends at once, a `429` without a header waits 1 to 2 s on the first
  resend.

The two `Retry-After: 0` tests each wait the 1 s floor for real: the
floor is what they check.

## Docs

`docs/usage.md`: the download "Retries" paragraph, "Retry waits" and
"Rate limiting (429)" (the table gains the download rows; the "Not under
this rule" line keeps only the IA-S3 upload retries). `ia-cli download`
help text for `-R/--retries`.

## Not verified

How archive.org sets `Retry-After` on a `429` to a download was not
probed: a `429` cannot be provoked safely.
