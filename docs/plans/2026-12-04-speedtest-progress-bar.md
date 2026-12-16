# `ia-cli speedtest`: a progress bar per direction

## Problem

While a direction runs, `ia-cli speedtest` cleared the terminal line and
wrote `download: 12 MB` by hand: no bar, no colour, unlike every other
transfer the tool shows.

A first version used the byte bar of `ia-cli download` with the bytes
requested so far as its length. Tested against archive.org, it was
confusing: a direction is a ramp of requests, each up to eight times the
last, so the bar fell back each time a larger request started and gave no
sense of how far along the direction was.

## Change

One bar per direction that only moves forward:

- The line starts with the direction (`Download`, `Upload`).
- The bar fills with the time the direction has run against the transfer
  time its requests are sized to fill, `ia_core::speedtest::TARGET`
  (15 s, now public). If the last request runs past it, the bar stays full
  until the direction ends.
- Beside it: the bytes moved in the direction, the rate over the last two
  seconds, and the elapsed time, in decimal units (MB, MB/s) as in the
  result lines.
- When upload starts, the download bar stays on screen, finished and full,
  above the upload bar. Both are cleared before the result lines.
- The bar uses the shared width, bar characters and colours of
  `ia-cli/src/output.rs` (`BAR_WIDTH`, `PROGRESS_CHARS`, `cyan/dim`). The
  per-item template of the download and upload displays is now built in
  one place (`item_bar_template`, `item_bar_style`).
- As for `ia-cli download` and `ia-cli upload`, nothing is drawn with
  `--json` or `-q`, and indicatif draws nothing when stderr is not a
  terminal.

The progress callback of `ia_core::speedtest::speedtest` is unchanged:
time comes from the caller's clock. The result lines and `--json` output
do not change.

## Tests

- The bar moves forward with time across requests, is full past the
  target, and a new direction finishes the old bar and starts a second one.
- The message is in decimal units.
- Both templates parse.
- A run with stderr not a terminal writes nothing to stderr.

## Not in this change

The report of `interrupted` on a run where no Ctrl-C was pressed: by the
code it follows a SIGINT received by the process; its source in that run
is not established.
