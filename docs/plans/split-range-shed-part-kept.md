# A part handed back by a shed range stream is never left unfetched (#204)

## Cause

In a split-range download (`ia-core/src/download/parallel.rs`), a range stream
asked to give way when its server's connection budget drops lowers the file's
count of running streams at the moment it decides (`Shared::sheds`, lines
847-856), but puts its unfinished part back on the queue only after it has
awaited `Shared::record` (flush, `sync_data`, journal write; `fetch_part`,
lines 1367-1383). A stream that finds the queue empty ends at once (`stream`,
lines 1156-1161). If the file's other stream finishes its own part during that
await, it finds the queue empty and ends; the shed stream then puts its part
on a queue that no stream reads, `run_streams` returns `Ok`, and `download`
finishes the `.part` as the whole file. Nothing after `run_streams` checks
that every part was fetched: the length check only catches a missing last
part, and the md5 check only runs when the metadata has an md5 and
verification is on.

## Every way a part can leave a stream

| Path | Where | What happens to the part | Ends the file |
|---|---|---|---|
| Shed before the body is read | `fetch_part`, `sheds` then `give_back` with no await between | back on the queue | no; another stream counted in `active` is running |
| Shed while the body is read | `fetch_part`, tick branch, `Ended::Shed`, `record` awaited before `give_back` | back on the queue, possibly after every other stream ended | **no; the bug** |
| Shed with the part complete | `Ended::Shed` with `done == len` | complete, nothing to give back | no |
| Retry or stall budget spent, permanent error | `after_failed_request`, `Ended::Stalled`, `?` on I/O | kept in the journal | yes, `Err` from `run_streams` |
| Another stream failed (stop signal) | `Flow::Stopped` | kept in the journal | yes, the first failure is the result |
| Cancellation (the download future dropped) | any await | kept in the journal | yes, nothing finishes |
| Budget drop | `SlotGuard::take_shed`, read in `sheds` | as for the two shed rows | |
| Budget rise | slots only; no stream is added to a running file | none | |

Only the second row can lose a part.

## Fix

1. A stream that finds the queue empty lowers `active` under the queue lock
   (`Shared::next_part_or_end`), so ending and the queue being empty are one
   step.
2. A shed stream hands its part back with `Shared::hand_back`, under the same
   lock: if another stream is still counted in `active`, the part goes on the
   queue and the stream ends, as now; if none is (every other stream ended
   while this one recorded its progress), the part is not handed back, the
   stream counts itself again and goes on fetching the rest of the part
   itself, with a new request through its server's slots, which honour the
   lowered budget.
3. The shed before the body is read uses `hand_back` too, so there is one way
   to give a part back.

`active` keeps its meaning: the streams still taking parts. The rule that a
file always keeps one stream is unchanged.

## Completeness check

After `run_streams` returns `Ok`, `download` takes the journal back from the
shared state and calls `check_complete`, which fails with
`IaError::ResumeFailed` naming the byte ranges of every part the journal does
not record as complete. The `.part` and the journal are kept, so a later run
resumes and fetches only those parts. `ResumeFailed` is retryable, so the
per-file retry loop makes that next run at once, from the journal. The check runs before the length check
and before the journal is removed, so no missing part can reach `finish_part`
whatever the cause, with or without an md5.

## Tests

- `a_stream_shed_while_the_other_finishes_leaves_no_part_unfetched` (from the
  issue): a test-only hook (`#[cfg(test)]`, a no-op for every other file)
  holds a shed stream in the gap between `sheds` and the hand-back until the
  other stream has ended. Fails on `main`; passes with the fix.
- `check_complete_names_every_unfinished_part`: a journal with unfinished
  parts fails the check with their ranges; a complete one passes.
- `twelve_zip_members_on_one_pair_open_six_connections_and_keep_none`: run
  200 times to look for the 7-connection failure seen once on 2026-11-30.

## The 7-connection failure

The loop failed 4 of 200 runs (7, 7, 9 and 7 connections). The test's gauge
(`keep_alive_node`) counted a connection from the server's accept until the
server's own task read the client's close, so a socket the client had
already closed still counted if that task had not run when the next
connection was accepted. The test was wrong, not the code: with the highest
count taken at each accept over the sockets whose client has not closed them
(no FIN or reset in the kernel, seen with a non-blocking peek), the test
passed 600 of 600 runs. The count of connections left open at the end is
unchanged.
