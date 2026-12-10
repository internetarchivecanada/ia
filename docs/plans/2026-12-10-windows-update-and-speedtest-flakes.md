# The two Windows test failures left open in #264

## `update::tests::two_updates_at_once_leave_a_whole_binary`

Run 48185846163, attempt 1, Windows:

```
cannot update C:\…\.tmpPwHggO\ia (through C:\…\.tmpPwHggO\.ia-update-7620-20-884024400):
Access is denied. (os error 5)
```

The message wraps any I/O error from `replace_binary`, so it does not say
which call failed.

**What each run touches.** The test runs four updates of one binary at once.
Each run writes its download to a temporary name of its own
(`.ia-update-<pid>-<n>-<nanos>`), and checks write access with another name
of its own. On Windows, `replace_binary` then:

1. removes `ia.old.exe` (errors ignored);
2. renames `ia` to `ia.old.exe`, replacing whatever is there;
3. renames its temporary file to `ia`;
4. removes `ia.old.exe` (errors ignored).

`ia` is only ever renamed, never deleted. `ia.old.exe` is the one name that
every run both deletes and renames onto.

**Which call returned error 5: not proven.** Two Windows rules fit, and
the log cannot tell them apart:

- A file marked for deletion stays until its last handle closes, and
  opening it meanwhile fails with ERROR_ACCESS_DENIED (Microsoft's
  documentation of `DeleteFileW`). Every run deletes `ia.old.exe` and
  renames onto it, so one run's rename can meet another's deletion. Recent
  Windows versions remove the name at once on NTFS, which would close this
  window on the CI runner; that has not been checked.
- Replacing a file that another handle holds open fails with the same
  error under the older rename rules. Every run renames `ia` away and
  renames onto `ia`; another run, or a virus scanner reading the new file,
  can hold it.

The fix below removes the first. If the second is the cause, the test can
still fail; each step's error now names the step, so a later failure shows
which.

**What a user would see.** Two `ia-cli update` runs at once on Windows can
fail with "Access is denied". Worse, the shared name lets one run destroy the
copy another run relies on to undo a failed step:

- Run A moves the old binary to `ia.old.exe` and moves its new binary in.
- Run B moves A's new binary to `ia.old.exe` (step 2).
- Run A, finishing, removes `ia.old.exe` (step 4): A's new binary, which B
  was keeping.
- If B's step 3 now fails (for example with the error above), B renames
  `ia.old.exe` back to `ia` to undo, finds nothing, and `ia` is gone.

Likewise run B's step 1 removes the old binary run A has just moved aside;
if A's step 3 then fails, A cannot put it back. **Fault in the shipped
code**, shown by a test on every platform (below). Whether it is what
failed on CI is the open point above.

**Fix.** Each run moves the binary aside to a name of its own
(`.ia-update-old-<pid>-<n>-<nanos>`, beside it), so no run deletes or
replaces a name another run uses, and its undo always finds its own copy.
After a successful replace the run removes its own copy. When that fails
because the copy is the running program (Windows does not delete a running
executable), it is renamed to `ia.old.exe`, as before, so leftovers do not
pile up; the next update removes `ia.old.exe` first, as today. Errors on
`ia.old.exe` are ignored: it is never used to undo anything. Each failed
step's error now says which step failed, and a failed undo says where the
old binary is.

**Test that fails for this reason.** The Windows steps move into a function
compiled on every platform, `replace_moving_aside(source, target, backup)`,
and the backup name into `backup_path_for(target)`. A test moves the binary
aside the way run A's step 2 does, runs a whole second replace as run B, and
checks run A's copy is still there. With the shared name it is removed by
B's step 1; with names of their own it stays. This runs on every platform.
`two_updates_at_once_leave_a_whole_binary` is unchanged.

## `json_has_both_directions_and_the_totals`

Run 48206309544, attempt 2, Windows: `total_bytes` 502,250,000, the test
server's recorded sizes 500,250,000.

**What the numbers establish.**

- Each direction's budget is 500,000,000 bytes. On a fast loopback every run
  asks 250,000, 2,000,000, 16,000,000, 128,000,000 and 353,750,000 bytes in
  each direction, 1,000,000,000 in all (checked locally).
- 502,250,000 is one direction in full (500,000,000) and the other's first
  two requests (250,000 and 2,000,000) with nothing after them. The server
  recorded the 250,000 but not the 2,000,000.
- The server records a size before it answers, so the 2,000,000-byte
  request got no answer: it failed or was cut off.
- After a failed request the client sends the same size again unless the
  direction's transfer time has reached 14 s. No second 2,000,000-byte
  request was counted, so this one ran for at least about 14 s. Cut-off is
  ruled out: it happens at 30 s, and the test binary finished in 21.86 s.
  The same binary takes 0.5 to 1 s in passing Windows runs (eight runs
  checked).

So one 2 MB request to the loopback server stalled for roughly 14 to 21 s,
then failed with a transport error, and the server never saw it in full.

**Not established:** which direction it was, and why it stalled. A stall of
about 21 s is the time Windows takes by default to give up on a connection
attempt that gets no answer, which would mean the server never accepted the
connection. But the report keeps no error text for a failed request when the
direction already has a rate, and the test server discards its own errors,
so neither side of the log shows it. Whether the fault is in the test server
or in the client cannot be told from this run.

**Diagnostic (test output only).** The test server records, for every
connection it accepts, the request line and how its handling ended (answered,
or the I/O error), and the assertion prints that list with the report, which
since #265 is already printed. A request missing from the list was never
accepted; one present with an error shows which side stopped. Nothing else
changes; #264 stays open for this test.
