# Connection gauges that count what the client holds

## Question

Since 2026-11-30, tests of the connection cap (at most 6 connections to a
datanode pair, across `ia` processes) fail intermittently:

| Test | Seen | Expected |
|---|---|---|
| `twelve_zip_members_on_one_pair_open_six_connections_and_keep_none` (ia-core) | 7, 7, 9, 7 open at once | 6 |
| `a_split_file_reuses_its_streams_connections` (ia-core) | 5 open at once; on Windows 9 connections in all | 6; at most 6 |
| `two_processes_reuse_connections_and_stay_within_six_together` (ia-cli) | 13 connections in all | at most 12 |
| `connections_above_the_ceiling_use_the_ceiling`, `eight_connections_for_one_file_hold_at_the_default_cap_of_six` (ia-core, Windows) | 7, 5 open at once | 8, 6 |

Does the client ever hold more than 6 connections to a pair at once, or do
the tests count something else?

## Findings

Each failure was reproduced by running the test binary repeatedly, 12 to
20 copies at once (the failures need a loaded machine), with temporary
instrumentation that is not part of this change:

- **Kernel check.** At each connection the test server accepts, every
  connection the gauge still counts is peeked (`MSG_PEEK`, non-blocking): a
  read of 0 bytes means the client's FIN has arrived, so the client has
  closed it.
- **Client sampler.** A thread scans the test process's file descriptors
  about every 0.1 ms and counts the sockets whose peer is the test server:
  the sockets the client holds.

### `twelve_zip_members_on_one_pair_open_six_connections_and_keep_none`: the gauge over-counts

5 failures in 200 runs, 3 in 300, 1 in 300, each 7 or 8 against 6. In every
failure, at the moment the gauge counted 7 or 8, only 3 to 6 of those
connections had no FIN pending; the client had already closed the others.
Over 600 runs the kernel check never found more than 6 live connections,
and over 300 runs the client sampler never saw the client hold more than 6.

The cause is in the test server: a connection counts as open until the
server's task for it reads end-of-file. The client closes a socket, frees
the slot, and the next request connects; under load the listener's task can
accept that connection before the closed one's task has run, so for a
moment both are counted.

### `a_split_file_reuses_its_streams_connections`: the system resolver stalls

1 failure in 100 runs, 1 in 300, 3 in 400, 1 in 400: 5 or 3 open at once
against 6.
The client sampler agreed with the gauge (5 and 3): the client held fewer,
not more. A per-connection log showed the missing streams' connections
opening about 5.1 s after the others, after those had finished and gone
idle. Timing the slot resolver (`OneConnection`, which calls
`tokio::net::lookup_host` for `localhost`) showed that in the failing run
one lookup took 5001 ms; it was the only lookup over 1 s in 400 runs. 5 s is
the system resolver's retry timeout. The test depends on how fast the
machine resolves `localhost`.

### `two_processes_reuse_connections_and_stay_within_six_together`: a total, not a concurrent count

The failing line is `gauge.seen() <= 12`, the number of download
connections over the whole run; the CI log of 2026-12-03 shows the message
"13 download connections". The concurrency check, `gauge.most() <= 6`, comes
first and passed in that run. Locally 900 runs (some with 8 CPU-bound
processes beside them) gave 6 to 12 connections in all and never more than 6
at once.

The design does not bound the total at 12. Each process's seats keep their
connection, but a seat can be given up while its process runs: a client
replaced after its connection is not back in the pool within 10 tries 5 ms
apart, a seat idle for 2 s, or a seat released while in use plus idle
already fill the budget (tasks waiting for a slot file count as in use).
Its slot file then goes to the other process or to another task, which opens
a new connection after the old one's close grace. Each such hand-over adds
one connection to the total and none to the number open at once.

### The Windows failures

From the CI log of fef8a93's first attempt: `a_split_file_reuses_its_streams_connections`
failed on "9 TCP connections for 12 parts" (a total, as above), and the two
others counted fewer open at once than expected (7 for 8, 5 for 6). None
counted more than the cap. These
tests were not run on Windows for this plan, so their causes are not
established.

### Conclusion

No evidence of a breach: in every reproduced failure the client held at
most 6 connections to the server at once. The tests count loosely in two
ways (a closed connection counted until the server task runs; a total
compared with a per-process bound the design does not make) and depend on
the system resolver in a third.

Two windows are noted but not changed here. hyper's connection task closes
a socket after the caller has seen the end of the body; the 100 ms close
grace covers that, and two cases go without it:

- **A host given as an IP address** (never a datanode; only a `-H`
  override or a test server). A download's connection is closed with its
  response, and the slot goes back at once.
- **A library caller with in-process slots only** (`ServerSlots::default()`,
  no slot files). A seat retired on release (its connection spent, or in
  use plus idle filling the budget) gives its permit back at once. The next
  task builds a new seat and connects without waiting.

On a multi-threaded runtime the next request can connect in between, for
the length of a task poll. The `ia` CLI uses slot files, and a retired
seat's file stays locked through the grace, so the CLI is not affected.

## Changes

1. **Gauges count a connection until its FIN arrives.** The connection
   gauges in `ia-core/src/download/parallel.rs` (`keep_alive_node`,
   `reuse_server`) and `ia-cli/tests/download_parallel.rs`
   (`keep_alive_server`) keep a duplicate handle of each counted socket.
   When a connection is counted, every counted connection whose client has
   closed it (a non-blocking peek reads 0 bytes, or the socket was reset) is
   counted closed first. A connection the client still holds never has a
   FIN pending, so no live connection is dropped from the count; the count
   still starts at the server's accept, as before.
2. **What the gauge cannot see, tests check directly.** The new gauge
   checks for a FIN when the server accepts the next connection. Suppose
   the client connects a new socket and closes the old one before that
   accept. The client held both for that moment, and the gauge counts one.
   The old gauge counted every such overlap, along with the false ones it
   could not tell apart from them. The client's bound against that overlap
   is the 100 ms close grace, so two new tests check the grace itself:
   - A pair slot moved to the other node connects its new client no sooner
     than `CLOSE_GRACE` after the old connection's last answer
     (`SlotGuard::http`).
   - A retired seat that had a client keeps its slot file locked for at
     least `CLOSE_GRACE` (`retire`). This keeps another process from taking
     the slot meanwhile.
3. **No system resolver in ia-core's tests.** Under `cfg(test)`, the slot
   resolver answers `localhost` with `127.0.0.1` without calling the system
   resolver. The gate (one resolution per client) is unchanged. The ia-cli
   integration tests run the built binary, without `cfg(test)`, so they
   still use the system resolver. The only server they reach by name is
   `keep_alive_server`. Its test checks an upper bound on the number open
   at once and the share of reused requests, and a slow lookup can break
   neither.
4. **The two-process test asserts reuse as the design states it.** "At most
   12 in all" becomes "most download requests share a connection" (the
   criterion in `2026-11-18-download-connection-reuse.md`, test 1): more
   than half of the download requests went over a connection that carried
   another. One connection per file would give none.

## Verification

Each test in the table that fails locally, plus the new grace tests, passes
500 runs in a row under the same load that reproduced the failures. The
first grace test fails when the wait for `CLOSE_GRACE` in `SlotGuard::http`
is removed. The second fails when `retire` unlocks the file at once. Windows and macOS CI run on main only, so this change is not
verified on Windows.
