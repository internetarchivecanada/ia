# Tests that fail at random on CI

## Question

Several tests fail at random on CI and pass on a rerun. For each: is the
fault in the test (it depends on timing or on a platform rule) or in the
code that ships?

## Failures on main, from the last 30 runs and the runs before releases

| Test | Platform | Seen | Expected | Runs (attempt) |
|---|---|---|---|---|
| `metadata_modify_sends_no_write_after_the_batch_stopped` (ia-cli) | Linux | 1 GET | 2 | 48151842753 (1), 48202151819 (1), 48638641574 (1), 48196351566 (1, a pull request) |
| `two_servers_with_a_cap_of_six_reach_six_each_and_twelve_in_all` (ia-core) | Windows | (5, 5) open at once | (6, 6) | 48185846163 (2), 48638641574 (1) |
| `connections_above_the_ceiling_use_the_ceiling` (ia-core) | Windows | 7 open at once | 8 | 48206309544 (1), 47187832368 (1) |
| `eight_connections_for_one_file_hold_at_the_default_cap_of_six` (ia-core) | Windows | 5 open at once | 6 | 47187832368 (1) |
| `two_updates_at_once_leave_a_whole_binary` (ia-core) | Windows | "Access is denied" on the rename | success | 48185846163 (1) |
| `json_has_both_directions_and_the_totals` (ia-cli) | Windows | total 502,250,000 | 500,250,000 seen by the server | 48206309544 (2) |

Earlier failures already dealt with: `a_split_file_reuses_its_streams_connections`
("9 TCP connections for 12 parts", Windows) and
`two_processes_reuse_connections_and_stay_within_six_together` (Linux), both
2026-12-03, before #229 changed how those tests count;
`update_to_a_missing_file_in_an_existing_folder_creates_it` (Windows,
2026-11-30), before #210.

## Causes

**Counts of requests open at once (the three `download::parallel` tests,
and the same pattern in six more).** The test server holds each request
300 ms and counts it open until just before its answer. The test asserts
the most open at once equals the cap. That holds only if every request is
sent within 300 ms of the first of its group; on a loaded machine one is
answered before the last is sent, and the count comes out one or two low.
The faults seen are all counts *below* the cap, never above. Reproduced on
macOS with the unchanged test, 16 copies at once: the two-server test
failed 37 times in 200, with (5, 5), (5, 6) and 11 in all among the
results. **Test fault.**

**`metadata_modify_sends_no_write_after_the_batch_stopped`.** With `-j 2`
each item runs in its own task. The mock answers item-1's read with the
429 at once. If that answer arrives and stops the batch before item-2's
task has sent its read, item-2 is correctly never sent (a stopped batch
sends nothing more), and the test sees 1 GET. The 800 ms delay on item-2's
answer orders the other end of the test by time as well. **Test fault.**

**`two_updates_at_once_leave_a_whole_binary`.** Windows only. The Windows
branch of `replace_binary` moves the binary aside to one fixed name
(`ia.old.exe`) shared by every run, removes that name before and after,
and renames into the binary's name. Four runs at once each remove and
rename the same two names. Which of these calls returned "Access is
denied" is not in the log, and Windows was not available to find out.
**Not established**; a fault in the shipped code is likely (two runs at
once share the backup name, so one run can remove the other's backup), but
no test here can show it on macOS or Linux. Not changed.

**`json_has_both_directions_and_the_totals`.** The report's `total_bytes`
counts every request's requested size, failed and cut-off requests
included, by design. The test server records a size only once it has read
the whole request (and, for an upload, its body). The difference, 2,000,000
bytes, is one request of the second size. Either a request failed or was
cut off before the server read it, or it never reached the server; the
assertion does not print the report, so the log cannot say which.
**Not established.** Not fixed; the assertion now prints the report so the
next failure shows which request is missing.

## Changes

- `ia-core/src/download/parallel.rs`: a `Gate` for the test servers. A
  request counted open waits until the expected number are open at once,
  then is held its usual 300 ms. A split file's first request, which the
  client sends alone by design, goes through. Correct code always opens
  the expected number, so the gate always opens; code that opens fewer
  holds the requests until the time limit and the test fails naming the
  most seen; a request beyond the expected number is still counted, as
  before. Used by every test that asserts an exact count: the three that
  failed, and `the_connection_count_is_the_most_connections_open_at_once`,
  `eight_jobs_on_one_server_hold_at_six`,
  `three_servers_reach_six_each_and_no_more_than_jobs_in_all` (-j 24),
  `a_lone_large_file_fills_its_servers_six_connections`,
  `fifty_small_files_run_six_at_a_time_and_none_is_split`,
  `three_large_files_of_one_item_are_each_fetched_whole`.
- `ia-cli/tests/batch_rate_limit_stop.rs`: the test runs against a loopback
  server that orders the events instead of timing them. item-1's 429 goes
  out only after item-2's read has arrived; item-2's answer goes out only
  after the command has printed item-1's failure, which it does after the
  batch has stopped.
- `ia-cli/tests/speedtest.rs`: the total's assertion prints the report.

No code that ships changes.

## Verification

On macOS (8 cores), 16 copies of the test at once:

| Test | Before | After |
|---|---|---|
| `two_servers_with_a_cap_of_six_reach_six_each_and_twelve_in_all` | 37 failures in 200 | 0 in 200, then 0 in 100 |
| `connections_above_the_ceiling_use_the_ceiling` | 0 in 200 | 0 in 200 |
| `eight_connections_for_one_file_hold_at_the_default_cap_of_six` | 0 in 200 | 0 in 200 |
| the six other gated tests | not run | 0 in 200 each |
| `metadata_modify_sends_no_write_after_the_batch_stopped` | 0 in 100 | 0 in 100, twice |

Each changed test still fails for the fault it guards, checked by breaking
the code on purpose: one stream more than the ceiling (`left: 9, right: 8`);
one stream fewer (the gate never opens: "at most 7 of 8 requests open at
once", after 60 s); a write sent after the batch stopped ("a write was
sent").

Linux runs on pull request CI only. The Windows test job runs only on main
after a merge and has no manual trigger, so the Windows results are
confirmed only by the runs on main after this merges.
