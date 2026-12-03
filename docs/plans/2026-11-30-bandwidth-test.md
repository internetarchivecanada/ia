# Bandwidth test command — design plan

Status: plan for review. No code is written until the maintainer has read and decided the
questions at the end.

## Goal

Let a person measure upload and download speed between the machine where their `ia` jobs
run and the Internet Archive's S3 endpoint, `https://s3.us.archive.org/?bw`, from the
command line. IA operations agreed to the test with one hard limit: **1 GB or less of total
upload or download per call.**

The Python `ia` tool (`jjjake/internetarchive`) will get the same command later; the last
sections say what it must match so that both tools report comparable numbers.

## What the endpoint is

Three read-only requests were made on 2026-11-30 at 21:50 UTC, with no credentials and no
cookies. No PUT, POST, DELETE or PATCH was sent. About 5 KB of body was received in total.

### Request 1: the page itself

```
curl -sS -D - -o r1.body --max-time 20 --max-filesize 1048576 -r 0-65535 \
  'https://s3.us.archive.org/?bw'
```

```
HTTP/1.1 200 OK
server: Apache/2.4.41 (Ubuntu)
content-length: 4631
content-security-policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'
content-type: text/html; charset=utf-8
x-concurrency: 1
x-concurrency-limit: 11
connection: close
```

The body is a 4,631-byte HTML page titled "ias3 bandwidth test". It is a browser tool, not
an API description, but its script documents the protocol. What it shows:

| | Download test | Upload test |
|---|---|---|
| Request | `PUT ?bwtest=down&bytes=N`, empty body | `PUT ?bwtest=up`, body of N bytes |
| Answer | N bytes of body | JSON with `bytes` and `time` (the server's count and its clock, in seconds) |
| Client-side size limit in the page | menu up to 20,000 MB; automatic test up to 20e9 per request | `Math.min(size, 1e9)`: at most 1,000,000,000 bytes per request |
| Authorization header | none | none |
| Body content | — | random bytes from `crypto.getRandomValues`, a 1,000,000-byte block repeated |

The page's units are decimal: it states 1 megabyte = 1,000,000 bytes = 8 megabits, and it
prints each rate as megabytes per second and megabits per second.

Its "Test my speed" button runs download then upload, "about 30 seconds". For each
direction it starts at 250,000 bytes and runs requests one after another on one
connection; each next size is `min(n × 8, rate × (15 s − elapsed) × 0.8, max)`, so the
requests grow until they fill about 15 seconds. It reports the rate of the largest request
("trust the biggest test most"). Timing, by the browser clock:

- download: from the response headers to the last body byte;
- upload: from just before the request is sent to the JSON answer. The page prints the
  server's `bytes`/`time` as well, but the automatic result uses the browser clock.

### Requests 2 and 3: GET on the test parameters

```
curl -sS -D - -o g.body --max-time 20 --max-filesize 1048576 \
  'https://s3.us.archive.org/?bwtest=down&bytes=1000'
curl -sS -D - -o g.body --max-time 20 --max-filesize 1048576 \
  'https://s3.us.archive.org/?bwtest=up'
```

Both answered `200 OK`, `content-type: application/xml`, 193 bytes, the anonymous S3
"list all my buckets" answer:

```
<ListAllMyBucketsResult><Owner><ID>OpaqueIDStringGoesHere</ID>…<Buckets /></ListAllMyBucketsResult>
```

with `x-concurrency: 1`, `x-concurrency-limit: 11` and `connection: close`. So the test
parameters are answered only on PUT; a GET falls through to the ordinary S3 service root.
The download test is therefore a PUT too. Neither test was exercised: what the server does
with a PUT, whether it enforces a size limit itself, and how it answers errors are not
known and are listed under "Open questions for operations".

What the headers do show: every answer closes its connection (`connection: close`), so
each test request is a new TCP and TLS connection; and the server reports a concurrency
count and limit (1 and 11 at the time).

## The command

**`ia speedtest`**, a new top-level subcommand, no alias. The name is the one people know
from `speedtest-cli` and Ookla's `speedtest`. It is a rarely typed command, so it takes no
two-letter alias.

```
ia speedtest [--no-download] [--no-upload] [--json]
```

| Flag | Why a user sets it |
|---|---|
| `--no-download` | Their jobs only upload, or the downlink is metered; skip the download half. |
| `--no-upload` | Their jobs only download, or the uplink is metered or slow; skip the upload half. |
| `--json` | Every command has it (AGENTS.md). |

Giving both `--no-download` and `--no-upload` is a usage error from clap
(`conflicts_with`). No reserved short flag (`-c -l -v -i -H -j -q`) is used, and the two new
flags take no short form. The names follow `speedtest-cli`.

No flag sets the size, the duration, the number of connections or the cap. None has a
sentence a user would set it for that the fixed rule does not already serve (see "No flag
without a reason" below).

Global options apply as they do elsewhere. `-H/--host` points the test at another host with
the same mapping as `build_s3_url` in `ia-core/src/upload/mod.rs`: `archive.org` becomes
`s3.us.archive.org`, and any other host is used as given, with the protocol from the
configuration (`IaClient::protocol`). This is how the tests reach the mock server over
plain http. It also means that `-H` with a host that is not an S3 host sends the two PUTs
to that host; whether the command should refuse hosts other than `archive.org` is open
question 9. `-q` suppresses progress; `-v` logs each request.

### What it prints

Progress goes to stderr while the test runs (one line, rewritten, as the page does:
`download: 184 MB`). The result goes to stdout:

```
Server:    s3.us.archive.org
Download:  12.31 MB/s (98.5 Mbit/s), 183,500,000 bytes in 14.91 s, one connection
Upload:     4.12 MB/s (33.0 Mbit/s),  61,000,000 bytes in 14.80 s, one connection
```

The rate is that of the largest completed request (see "The reported number"); the byte
count and time are that request's. Decimal megabytes and megabits, as in the page, so a
person can compare the two directly.

Under `--json`, stdout is one object; progress and decoration are off:

```json
{
  "host": "s3.us.archive.org",
  "connections": 1,
  "interrupted": false,
  "total_bytes": 284500000,
  "download": {
    "bytes_per_second": 12307176.4,
    "bytes": 183500000,
    "seconds": 14.91,
    "cut_off": false,
    "total_bytes": 214250000,
    "requests": [ {"bytes": 250000, "seconds": 0.21, "outcome": "ok"}, … ]
  },
  "upload": {
    "error": {"code": "...", "message": "..."},
    "total_bytes": 70250000,
    "requests": [ … ]
  }
}
```

- `bytes_per_second` is a JSON number with a fraction (`f64` in the struct).
- `total_bytes` counts sizes drawn from the budget (see the 1 GB rule), per direction and
  for the run, so a reader can check the rule.
- A direction that was skipped is absent. A direction that ran and failed is present with
  an `error` object and no rate, so a script can tell the two apart.
- `requests` lists every request with its size, time and outcome (`ok`, `failed`,
  `cut_off`), so a later analysis or a comparison with the Python tool does not depend on
  the "largest request" rule. For upload requests the entry also carries the server's
  `bytes` and `time`.

### Exit codes

0 when every direction that was asked for produced a rate; 1 otherwise (AGENTS.md allows
only 0 and 1). If download succeeds and upload fails, the full report is still printed on
stdout, with the upload `error` inside it; the error also goes to stderr, as
`{"error": {...}}` under `--json` through `IaError::to_json_error`, and the exit code is 1.

## What is measured and how

### Both directions, download first

Download then upload, as the page does, each unless switched off. Download goes first
because it needs no random data and finds an unreachable host fastest.

### Duration and the ramp

Each direction follows the page's automatic test:

1. The first request is 250,000 bytes.
2. Each next request is `min(n × 8, rate × (15 s − elapsed) × 0.8, remaining budget)`,
   where `rate` is the rate of the last request that completed.
3. No new request starts once 14 seconds of transfer time have passed (the page's loop
   condition `15 − elapsed > 1`), or once the remaining budget for the direction is below
   250,000 bytes, so the tail of the budget never produces a request of a few bytes.
4. A failed request (see "Errors") is resent at the same size, clamped to what is left of
   the budget; the ramp does not advance on a failure.

"Elapsed" is **transfer time**: time spent inside requests. Time spent waiting before a
retry is not counted, because the test measures the network, not the queue. A separate
wall-clock cap bounds the whole direction (see "Stalled connection").

The ramp is the warm-up: the small first requests absorb connection setup and TCP slow
start, and the reported number comes from the largest request, which runs for most of the
15 seconds. No separate warm-up request is made.

### The reported number

The reported rate is that of the completed request that moved the most bytes. A request
cut off by the deadline is never preferred to a completed one; it is reported only when no
request in that direction completed, and the output then marks it (`cut_off: true` in JSON,
"cut off at 30 s" in the human output), because a single cut-off request is a valid rate
but a weaker one.

### The 1 GB rule, as code

The agreed limit is 1 GB of total upload or download per call. Until operations say
otherwise (open question 1), this plan takes the strict reading: **one budget of
1,000,000,000 bytes for the whole run, download and upload together.** When both directions
run, each gets half (500,000,000 bytes); when one is switched off, the other gets all of
it. Half is fixed, not handed over: download does not leave its unused share to upload, so
the two directions are measured under the same rule on every run.

A private constant in `ia-core`:

```
/// The most bytes one speed test moves, download and upload together,
/// counted as requested sizes with failed and cut-off requests included.
/// The limit agreed with IA operations for this test.
const MAX_BYTES_PER_RUN: u64 = 1_000_000_000;
```

It is enforced by a budget that every request draws from before it is sent:

- before each request, the size is `budget.take(wanted)`, which returns
  `min(wanted, remaining)` and subtracts it; a request is never sent with a size that was
  not taken from the budget;
- a retry is a new request and draws again; a failed or cut-off request does not refund
  its size;
- the download reader stops after the number of bytes it asked for: if the server sends
  more, the response is dropped and the request counts as failed, so the client never
  receives more than it budgeted whatever the server does. A body shorter than asked for
  (an early end, or a `Content-Length` that does not match the request) is also a failed
  request, and its full requested size stays counted;
- the upload body is exactly the size taken, sent with an explicit `Content-Length` header
  (IA-S3 does not accept chunked bodies; AGENTS.md). `reqwest::Body::wrap_stream` sends
  chunked unless the header is set, so the code sets it and a test asserts that the
  request has no `Transfer-Encoding`.

The constant is not public, is not read from configuration, and no flag or option field
reaches it. Unit tests drive the ramp with a fake clock and an "infinitely fast" fake rate
and assert that the sum of requested sizes never exceeds the constant, with and without
retries, with one direction and with both.

"1 GB" is read as 1,000,000,000 bytes, the page's own unit and its upload limit, which is
also the stricter of the two readings.

Effect on fast links: 500 MB in 15 seconds is 33.3 MB/s (267 Mbit/s). Above that, the ramp
reaches the budget before 15 seconds and the largest request is shorter; at 1 Gbit/s
(125 MB/s) the ramp of 250,000, 2,000,000, 16,000,000 and 128,000,000 bytes leaves about 354 MB for the last request, which still runs for about 2.8 seconds, long enough for a
stable rate, but the result is less steady than the page's on such links. If operations
allow 1 GB per direction, only the split changes.

### One connection

The test uses one connection at a time, as the page does. Reasons:

- The numbers are then comparable with the page that operations provide, and with the
  Python tool.
- Upload: the 2026-10-30 measurement (`docs/plans/parallel-transfer-measurement-2026-10-30.md`)
  found that parallel multipart parts did not beat one 100 MiB part on that client's
  uplink (4.19 MB/s serial, 4.06 MB/s with four parts). One connection measures what
  `ia upload` gets.
- The server answers with `x-concurrency-limit: 11`. Several connections from every
  user running the test would take a visible share of that, if the limit is for the host
  as a whole (open question 6).

What one connection does not show: in the same measurement, downloads from datanodes ran
at about 5 MB/s on one connection and 3.5× that with eight, and `ia download` uses up to
8 connections per file and 6 per datanode (`MAX_CONNECTIONS_PER_FILE`,
`MAX_CONNECTIONS_PER_SERVER`). Whether the download test is served by the S3 front end or
by a datanode is not known (open question 7). So the download number is the path from the
machine to IA's S3 host on one connection, not a prediction of `ia download` speed. The
output says "one connection", and the documentation says this. Adding a parallel download
run is a decision for the maintainer below.

### Timing points

The same as the page:

- download: from receiving the response headers to the last body byte, by the client's
  monotonic clock (`tokio::time::Instant`);
- upload: from just before the request is sent to receiving the JSON answer, by the
  client clock; the server's `bytes` and `time` are reported beside it, not used for the
  rate.

The two directions are measured differently, as in the page. Each request opens a new
connection (the server closes it after each answer), so the download time leaves out
connection setup and the server's time to first byte, while the upload time includes
connection setup, TLS and the server's answer. Both tilt the result slightly: download a
little high, upload a little low. For the largest request, which runs for seconds, the
difference is a fraction of a second; the per-request list in `--json` makes it visible.
The plan keeps the page's timing points so that the three tools agree.

### Upload body

A 1,000,000-byte block filled once from a small in-tree pseudo-random generator
(splitmix64, about ten lines of `std` code; no crate is added), repeated to the requested
size and streamed with `reqwest::Body::wrap_stream` and an explicit `Content-Length`, so a
large request does not hold its whole body in memory. The data only needs to be
incompressible in case anything on the path compresses; it does not need to be secure
random.

## Credentials and what the upload writes

The page sends no `Authorization` header, so the command sends none, even when keys are
configured. The User-Agent still carries the access key when one is configured, as every
`ia` request does (AGENTS.md); that is attribution, not authentication.

Whether the server accepts the upload without credentials, and whether it stores
anything, could not be checked without a PUT. The upload answer (`bytes`, `time`) and the
`?bwtest=up` query on the service root, with no bucket or key in the path, suggest the
body is counted and discarded and nothing is written to any item. That is open question 4.
If operations require credentials, the command adds the IA-S3 `LOW` header through the
existing `require_auth` path and says so in its error when keys are missing.

## Errors, retries, stalls, Ctrl-C

**Transports.** The download PUT uses the download transport's settings (`range_http`:
HTTP/1.1, 30 s connect, 60 s read timeout, no idle connection kept). The upload PUT uses
the upload transport (`upload_http`: no read timeout, because the read-timeout clock is not
reset by body writes, as the comment on `IaClient::upload_http` explains). Neither goes
through the retry middleware of `IaClient::http`, which would retry with no budget
accounting. Redirects are not followed: the test URL is fixed, and a 3xx answer is an error
naming the `Location`, not retried.

**429, 503 and other 5xx.** A request answered with 429 or 5xx is retried up to twice (three
attempts in all), waiting for `Retry-After` when the answer carries it and otherwise for the
library backoff already used everywhere (`retry::backoff_policy`, `retry::wait_before_retry`).
Each retry draws from the budget again. Other 4xx answers are not retried. The fixed
attempt count follows the "Retry-After everywhere" rule: attempt count is the only knob,
and this command has no reason to expose it.

One exception to that rule, stated as such: a `Retry-After` longer than 60 seconds is not
waited out. `retry::wait_before_retry` waits for any value, which is right for a long upload
or download job; a speed test that waits minutes measures nothing the user asked for. The
direction ends with an error that names the wait, so the user knows when to try again.

Upload retries resend a body to the service root. This plan assumes that is harmless
because no item is named (open question 4). If operations answer that the upload test
stores anything, upload requests are not retried on 5xx.

**Stalled connection.** Fixed rules replace the stall detector, whose 60-second window is
longer than the whole test:

- each direction has a hard deadline of 30 seconds of transfer time (twice the target). A
  request still running at the deadline is cut off; its bytes so far and its elapsed time
  are recorded as a cut-off request (see "The reported number");
- each direction also has a wall-clock cap of 120 seconds, waits included, so that two
  60-second `Retry-After` waits cannot hold one direction for longer;
- if no bytes moved in a direction at all, it fails with "no data moved in 30 s".

The existing transport timeouts still apply (30 s connect on both; 60 s read on the
download transport).

**Ctrl-C.** The library entry point takes a cancellation future. When it resolves, the
in-flight request is dropped, which closes its connection; nothing more is sent; and the
function returns `Ok` with the report built so far and `interrupted: true`, so the caller
keeps the completed requests. The command prints that report, prints "interrupted" on
stderr (or `{"error": {"code": "interrupted", ...}}` under `--json`) and exits 1. The
command passes `tokio::signal::ctrl_c()`, the same signal handling `ia download` and
`ia metadata` use.

## Where the code goes

In **`ia-core`**, as a new module `speedtest` with a small public API, and the command in
`ia-cli/src/commands/speedtest.rs`.

Reasons:

- The 1 GB rule belongs next to the requests. With the ramp, the budget and the constant
  inside `ia-core` behind one entry point that takes no size, `ia-core`'s own speed test
  cannot exceed the cap, whoever calls it: `ia-cli`, the TUI later, or an outside consumer.
  This does not stop a consumer from sending its own PUT through the public
  `IaClient::http()`; no library can. It means `ia-core` never offers a way to do it.
- The upload transport without a read timeout (`upload_http`) is `pub(crate)`. Building
  the test in `ia-cli` would mean making it public or sending a large upload on a
  transport with a read timeout.

Public surface, all new:

```
#[non_exhaustive]
pub enum Direction { Download, Upload }

#[derive(Default)]        // both directions
#[non_exhaustive]
pub struct SpeedtestOpts { pub download: bool, pub upload: bool }
impl SpeedtestOpts {
    pub fn both() -> Self;
    pub fn only(direction: Direction) -> Self;
}

#[non_exhaustive]
pub struct RequestSample { pub bytes: u64, pub seconds: f64, pub outcome: Outcome,
                           pub server_bytes: Option<u64>, pub server_seconds: Option<f64> }
#[non_exhaustive]
pub enum Outcome { Ok, Failed, CutOff }

#[non_exhaustive]
pub struct DirectionReport { pub rate: Option<Rate>, pub total_bytes: u64,
                             pub requests: Vec<RequestSample>, pub error: Option<IaError> }
#[non_exhaustive]
pub struct Rate { pub bytes_per_second: f64, pub bytes: u64, pub seconds: f64,
                  pub cut_off: bool }

#[non_exhaustive]
pub struct SpeedtestReport { pub host: String, pub connections: usize,
                             pub interrupted: bool, pub total_bytes: u64,
                             pub download: Option<DirectionReport>,
                             pub upload: Option<DirectionReport> }

pub async fn speedtest(
    client: &IaClient,
    opts: SpeedtestOpts,
    progress: impl Fn(Direction, u64) + Send + Sync,
    cancel: impl Future<Output = ()> + Send,
) -> Result<SpeedtestReport>
```

`#[non_exhaustive]` lets fields be added later without breaking consumers; because it also
stops outside crates from writing a struct literal, `SpeedtestOpts` has `Default` and the
two constructors. Options with both directions off return `IaError` for invalid input
before any request is sent (the CLI already rules this out in clap). `Err` is for a run
that could not start (bad host, invalid options); a direction that ran and failed is
reported inside its `DirectionReport`.

No automated code path calls the test against live archive.org: it sends PUT requests,
which AGENTS.md forbids for automated code. It is run only by a person.

## Tests

All hermetic, per AGENTS.md: `wiremock` for answers, a loopback listener on 127.0.0.1 for
stalls and malformed bodies. The host setting points the client at the mock over http.

- Download: the mock answers `PUT ?bwtest=down&bytes=N` with N bytes; assert the ramp
  sizes, that the method is PUT with `Content-Length: 0`, and the reported rate.
- Upload: the mock checks that `Content-Length` equals the body received and that there is
  no `Transfer-Encoding`, and answers `{"bytes": N, "time": t}`; assert the report carries
  both clocks.
- Budget: a mock that answers instantly (an "infinitely fast" link), one that fails every
  other request with 503, and the same with one direction switched off; assert the sum of
  requested sizes never exceeds 1,000,000,000, and each direction stays within its share.
  The same property is unit-tested on the pure ramp function without a server, including
  the 250,000-byte floor.
- Wrong body length: the loopback listener sends N + 1 bytes, and in another test N − 1
  bytes then closes; assert each request is recorded as failed, the client read no more
  than N, and the retry draws from the budget again.
- Retries: `Retry-After: 2` on a 429 is waited for and not counted in transfer time;
  `Retry-After: 3600` ends the direction with an error naming the wait; a 404 is not
  retried; a 302 is an error and is not followed.
- Stall: the loopback listener sends headers and then nothing; with the deadline and the
  wall-clock cap shortened through the same `cfg(test)` override pattern as
  `stall::policy`, assert the direction fails with "no data moved" and the other direction
  still runs. A listener that sends slowly past the deadline yields a `cut_off` request,
  reported only when no request completed.
- Cancellation: resolve the cancel future during the second request; assert the report
  holds the first request and `interrupted: true`.
- User-Agent: the mock asserts the header matches the `ia/{version} (…)` form, with the
  access key when configured, and that no `Authorization` header is sent.
- CLI: `assert_cmd` for the `--json` shape (failed direction has `error`, skipped direction
  is absent), `--no-download`, `--no-upload`, both together as a usage error, and exit
  code 1 when one direction fails.

## No flag without a reason

| Candidate | Why it is not a flag |
|---|---|
| Size / `--bytes` | The ramp sizes each request from the measured rate; a fixed size is either too short on a fast link or too long on a slow one. The cap must not be raisable. |
| Duration | 15 s per direction is the page's choice; a longer test changes nothing a user acts on. |
| Connections | One connection is the comparable number (see above). Revisit only with the maintainer's decision below. |
| Retries | The attempt count is fixed at three; a speed test has no long job to protect. |
| Server choice | `-H` already exists for other hosts. |

## What the Python tool must match

So that `ia speedtest` in both tools reports the same number for the same link:

1. The same endpoint and requests: `PUT {s3}/?bwtest=down&bytes=N` with an empty body and
   `Content-Length: 0`; `PUT {s3}/?bwtest=up` with an N-byte body and an explicit
   `Content-Length`, never chunked; no `Authorization` header unless operations say
   otherwise; redirects not followed.
2. The same ramp: first request 250,000 bytes; next `min(n × 8, rate × (15 − elapsed) × 0.8,
   remaining budget)` with the rate of the last completed request; no new request after
   14 seconds of transfer time or when less than 250,000 bytes remain; a failed request
   resent at the same size; download first.
3. The same cap: 1,000,000,000 bytes per run, half to each direction when both run,
   counted as requested sizes including retries, taken before each request; stop reading a
   download at N bytes; a short or long body is a failed request.
4. The same timing points: download from response headers to last byte; upload from just
   before sending to the JSON answer; a monotonic clock (`time.monotonic()`); retry waits
   not counted.
5. The same result: the completed request that moved the most bytes, in decimal units, one
   connection; a cut-off request only when none completed, marked as such.
6. The same `--json` field names as above, so scripts can read either tool.
7. The same retry and time rules: three attempts on 429/5xx, honouring `Retry-After`, giving
   up on a `Retry-After` over 60 seconds; 30 seconds of transfer time and 120 seconds of
   wall time per direction.
8. Its own User-Agent rule (the Python library already sends its standard User-Agent).

Neither tool will match the browser page exactly on fast links. The page allows download
requests up to 20e9 bytes and has no retries and no deadline, so above about 33 MB/s its
largest request runs longer than the tools' and its number can be steadier or higher. On
slower links, where the 15-second ramp ends before the budget does, the three should agree.

## Open questions for operations

1. Does the 1 GB limit apply to each HTTP request, to each direction of one command run, or
   to download and upload together in one run?
2. Does the server itself refuse a `bwtest=down` request for more than 1 GB, or an upload
   body over 1 GB, and with what status code?
3. Does the upload test need an IA-S3 `Authorization` header, and will it ever accept or
   refuse one?
4. Does the upload test write or keep anything on the server, or is the body counted and
   discarded?
5. What status code and headers does the endpoint send when it is busy: 429 or 503, and
   with `Retry-After`?
6. Is `x-concurrency-limit: 11` a limit for this host as a whole or per client, and how
   many test connections from one client at once are acceptable?
7. Is the download test served by the S3 front end itself, or by a datanode behind it, so
   that its rate can be compared with `/download/` speeds?
8. Is `?bw` with `bwtest=down` and `bwtest=up` a stable interface that command-line tools
   may depend on, and is there a contact for changes to it?
9. Should the tools send the test at all when the user's host is not `archive.org`
   (for example a staging S3 host given with `-H`)?

## Decisions for the maintainer

1. **Should the command be `ia speedtest`, with no alias?** Recommendation: yes; the name
   is the familiar one, and a rarely typed command does not need a two-letter alias.
2. **Should the 1 GB cap be one budget for the whole run, split evenly when both directions
   run, until operations answer question 1?** Recommendation: yes; it is the strict reading
   of a hard limit, and widening it later to 1 GB per direction changes only the split.
3. **Should the download test stay at one connection?** Recommendation: yes for the first
   version, for comparability with the page and the Python tool; a parallel download run
   (four connections, within the six-per-server limit, inside the same budget) can be added
   after operations answer questions 6 and 7.
4. **Should the test code live in `ia-core` with a public `speedtest` function?**
   Recommendation: yes, so that `ia-core`'s own test is bounded by the cap for every caller
   and the upload transport stays private.
5. **Should the test send no credentials?** Recommendation: yes, as the page does, until
   operations answer question 3.
6. **Should a `Retry-After` over 60 seconds end the direction instead of waiting, as a named
   exception to the Retry-After rule?** Recommendation: yes; a speed test that waits
   minutes is not measuring the network, and the error tells the user when to try again.
7. **Should `-H` with a host other than `archive.org` be allowed to run the test?**
   Recommendation: yes for now, since it is how the tests and any staging host work; revisit
   with operations' answer to question 9.
8. **Should the README and `docs/usage.md` say that the download number is one connection
   to IA's S3 host, not a prediction of `ia download`?** Recommendation: yes.

## Not verified

- Neither test was run: both need PUT, which was not sent. The protocol above is read from
  the page's script, not observed on the wire.
- The server's size limits, error answers, `Retry-After` behaviour and redirects are
  unknown.
- Whether the server answers `bwtest=down` with a `Content-Length` header is unknown; the
  reader stops at N bytes either way.
- The fast-link figures (33.3 MB/s, about 2.8 seconds at 1 Gbit/s) are arithmetic from the
  ramp formula, not measurements.

## Review findings and their resolution

An independent review of the first draft raised these points; each is resolved above.

| Finding | Resolution |
|---|---|
| Per-direction cap allowed 2 GB per run | One budget for the run, split evenly |
| "Binds every consumer" overstated | Reworded: bounds `ia-core`'s own test; public clients can still send a PUT |
| Upload on a transport with a read timeout; redirects undefined | Upload on `upload_http`; 3xx is an error |
| "Largest" ambiguous for cut-off requests | Ranked by bytes moved among completed requests; cut-off only as a marked fallback |
| Ramp undefined after a failure | Rate of the last completed request; failed request resent at the same size |
| Tiny tail requests | 250,000-byte floor |
| Which clock waits count against | Transfer time for 15 s and 30 s; 120 s wall-clock cap |
| Comparability with the page overstated | Stated where the tools and the page differ |
| Front end vs datanode stated as fact | Marked unknown, tied to open question 7 |
| Failed and skipped directions looked the same in JSON | `error` inside a failed direction; skipped is absent |
| Ctrl-C lost partial results | Cancellation future; partial report returned with `interrupted` |
| Public API gaps | Constructors, `Default`, types defined, `Send + Sync`, both-off rejected, `f64` in JSON |
| Chunked upload body | Explicit `Content-Length`; test asserts no `Transfer-Encoding` |
| Short download body | Failed request, size stays counted |
| Retry-After over 60 s departs from the rule | Named as an exception with the reason |
| Upload retry safety | Tied to open question 4 |
| `-H` and protocol | Protocol from configuration; non-`archive.org` hosts tied to open question 9 |
| Timing points differ by direction | Bias stated; per-request list exposes it |

## Implementation notes

The maintainer accepted every recommendation under "Decisions for the maintainer". The
implementation follows the plan, with these differences, each found in review:

- **A cut-off upload gives no rate.** The client knows only what it handed to the
  connection, which can sit in a send buffer the server never reads; only the server's
  answer says what arrived. A cut-off download still gives a marked partial rate. When no
  upload finished and one was cut off with data going out, the direction fails with an
  error that says the uplink was too slow to measure, or the server stopped reading,
  rather than "no data moved".
- **Timing is stated where users read it.** The help text and `docs/usage.md` say that an
  upload is timed from the start of the request, connection setup included, and a download
  from the response headers, as the browser version times them.
- **`Retry-After: 0`** re-sends at once, under the shared rule in `retry::wait_before_retry`.
  The byte budget and the 120-second wall-clock cap bound how often that can happen.
- **One transport for both directions.** The download PUT and the upload PUT share
  `IaClient::speedtest_http`: HTTP/1.1, a new connection per request, no redirects, and no
  read timeout. The 30-second deadline bounds every request, so the download transport's
  60-second read timeout is not needed.
- **Interruption.** A cancel already pending when a request would start stops the direction
  before anything is taken from the budget; a request in flight when the cancel arrives is
  recorded as cut off, so `total_bytes` always equals the sum of the requests' sizes. A
  direction not started before the cancel is absent from the report.
- **Retries.** Besides `429` and `5xx`, a failed connection and an answer of the wrong
  length are retried, under the same attempt count and `Retry-After` rule. When the
  attempts run out, the direction reports the last failure.
- **Errors.** Two error kinds were added to `IaError`: `SpeedtestFailed` (`speedtest_failed`
  in `--json`) and `Interrupted` (`interrupted`).

The open questions for operations remain open. The code marks each place that depends on
one with a comment naming the question (1, 3, 4, 6 and 9).
