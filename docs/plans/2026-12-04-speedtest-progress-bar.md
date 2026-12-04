# `ia speedtest`: the shared progress bar

## Problem

While a direction runs, `ia speedtest` clears the terminal line and writes
`download: 12 MB` by hand (`ia-cli/src/commands/speedtest.rs`). On a real
terminal it flickers, has no bar and no colour, and looks unlike every other
transfer the tool shows.

## Change

Use the progress bar that `ia download` and `ia upload` use
(`ia-cli/src/output.rs`): the same template, colours and bar characters,
drawn by `indicatif` on stderr.

- `output.rs`: the per-item bar style is built in one function,
  `item_bar_style()`, used by `make_progress_bar`, `BatchDisplay` and the new
  display. No second template.
- `output.rs`: `SpeedtestDisplay`, one bar for the run. Its length is the
  bytes requested so far in the current direction, its position the bytes
  moved, and its message the direction and the time it has run, for example
  `(download, 12s)`. When the direction changes the bar starts again from 0.
  `finish()` clears it before the result lines are printed.
- `ia-core::speedtest`: the progress callback needs the bytes requested so
  far to give the bar a length. It now receives a `SpeedtestProgress`
  (`#[non_exhaustive]`: `direction`, `bytes`, `requested`) instead of
  `(Direction, u64)`. This changes the public signature of `speedtest()`,
  which was released in 0.33.0; the struct keeps later additions
  non-breaking.
- As for `ia download` and `ia upload`, nothing is drawn with `--json` or
  `-q` (the display is not created), and `indicatif` draws nothing when
  stderr is not a terminal.

The result lines (`Server:`, `Download:`, `Upload:`) and the `--json`
output do not change.

## Tests

- `ia-core`: the callback's `requested` is never less than `bytes`, never
  decreases within a direction, and ends at the direction's `total_bytes`.
- `ia-cli` unit: the display's bar follows the callback (length, position,
  message) and restarts at a new direction.
- `ia-cli` integration: a run with stderr not a terminal writes no progress
  text or escape sequences to stderr.

## Not in this change

The report of `interrupted` on a run where no Ctrl-C was pressed is
investigated separately; its cause is not established.
