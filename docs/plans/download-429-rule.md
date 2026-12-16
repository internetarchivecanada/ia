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
  (`rate limited (retry after Ns)`; in `--json`, a failed file's code
  stays `download_failed`), on both paths alike, and the run stops (below).
  A split-range download keeps its `.part` and journal as it does for any
  other failure, so the next run resumes it.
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

## The run stops on a `Retry-After` over the cap

A `Retry-After` over 10 minutes fails the file at once. Without more, each
later file on the same datanode would then send one request and fail, one
after another (the datanode's budget has dropped to 1), where before the
change each waited the full `Retry-After`. That is the burst #228 removed
from the batch commands by stopping the batch. A download run stops the
same way.

**Scope: the whole run, not the datanode pair that answered.** By
consistency with #228: the batch commands stop the whole batch on one
item's over-cap `429`, and send nothing further to any endpoint. The
per-datanode scope belongs to the connection budget, which reacts to every
`429` and `5xx`; the stop answers a different question, whether to keep
sending at all after the server asked for a long pause. How archive.org
scopes a long `Retry-After` (one datanode, the client, the account) is not
known; `/download/` requests also pass through archive.org itself before
the redirect, and the item metadata reads go to archive.org too. Stopping
only one pair would keep sending to archive.org for the other items.

How:

- `DownloadOpts::stop`, a `rate_limit::RateLimiter` shared by every clone
  of the options, as `server_slots` is. The CLI makes one per run and puts
  it in every item's options.
- Set by an over-cap `429` on a file (`with_retries`), on a range stream
  (`Budget::after_failed_request`, at once, so the file's other streams
  send nothing more), and on an item's metadata read (`download_item`, and
  the disk-pool path's own read, both through `download::read_item_metadata`, whose 429 waits also end on the stop).
- Checked before every download request and redirect hop, after the slot
  is taken (`fetch_response_via`), before each attempt of a file
  (`with_retries`), before an item starts (`download_item`, and the CLI's
  per-item futures), and on the identifier stream, which ends without
  asking the search for another page. Retry waits wake on it.
- A file the stop kept from being sent or from finishing ends in
  `IaError::Interrupted`; it has no result and is counted in
  `ItemDownloadResult::files_stopped` (a new public field). Its `.part`
  stays. Requests already sent finish.
- Job log: the file that got the `429` is recorded as failed. Files not
  sent have no entry. `joblog::items_fully_downloaded` counts an item done
  when every file it has entries for is done, so an item with some files
  recorded and some stopped gets an item entry after them (error,
  `stopped: N file(s) not downloaded after a 429; run again to continue`),
  and a rerun with the same `--joblog` downloads the rest. An item none of
  whose files was recorded gets nothing.
- Output: `batch_stop::report_batch_stop`, as #228 (with `--json`, the
  `rate_limited` error with `retry_after`), then the usual summary, exit 1.
  The item's `--json` line carries `files_stopped` when it is not zero.
  An item none of whose files finished is not reported. The dashboard
  marks items not started `not sent: the run was stopped`, does not count
  them as failed, and prints the same message after it closes.
- Zip listings and members are single requests: an over-cap `429` fails
  them without a stop.

An over-cap `429` is checked before the `--retries` budget on both paths,
so with `-R 0` or a spent budget it still fails as `rate limited` and
stops the run.

## Tests (before the change, failing on main)

Each test checks the waits from the request side, with lower bounds only
(a sleep can run long, never short), and no fixed sleep in the test.

- Whole file, `429` with `Retry-After: 0`: the resend comes at least 1 s
  later (on main it is at once).
- Whole file, `429` with `Retry-After: 3601`: one request, the file fails
  with `rate limited (retry after 3601s)` within a 30 s timeout (on main
  it sleeps an hour; the timeout fails the test).
- Split-range download, the same two cases on one range.
- Unit tests of the wait function: a `5xx` with `Retry-After: 0` still
  resends at once, a `429` without a header waits 1 to 2 s on the first
  resend.
- The stop, each failing with the stop calls removed: an item's other
  files are not sent (`ia-core`), an item's metadata read stops the run, a
  range stops the run and keeps `.part` and `.part.json`; and through the
  CLI with `-j 1` against a server answering every download `429
  Retry-After: 3601`: a batch from `--itemlist` sends one download and no
  further metadata read, writes only the failed file and the item entry to
  the job log, exits 1 with the message; the same with `--json`; one item;
  and a `--search` run reads no search page after the stop.

The two `Retry-After: 0` tests each wait the 1 s floor for real: the
floor is what they check.

## Docs

`docs/usage.md`: the download "Retries", "Connections" and split-range
paragraphs, "Retry waits" and "Rate limiting (429)" (the table gains the
download row, the batch stop lists download and describes it, the "Not
under this rule" line keeps only the IA-S3 upload retries). `ia-cli
download` help text: `-R/--retries` and the command's long help.

## Not verified

How archive.org sets `Retry-After` on a `429` to a download was not
probed: a `429` cannot be provoked safely.
