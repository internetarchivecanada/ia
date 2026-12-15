# Download fixes: item files on working paths, resume range start, zip retries

Three bugs in `ia-core/src/download/`, fixed in one pull request: #270, #271, #272.

## #270: an item file named `<name>.part` or `<name>.md5-mismatch`

A download of `<name>` writes to `<name>.part`, resumes from whatever is there, and keeps a copy that fails its md5 check at `<name>.md5-mismatch`, removing that copy once a later attempt verifies. When the item itself holds a file with one of those names, the download of `<name>` truncates, renames, overwrites or removes it, and both files are reported as downloaded.

Rule (after two reviews): when the item's metadata lists another file whose name is `<name>.part` or `<name>.md5-mismatch` (compared as the letter-case check of #115 compares names), the decision is made once per file, by its first attempt that passes the skip checks and before anything is written, so its own retries never see what an earlier attempt left. Every listed file under a case-folded name is compared, and any match refuses; a file listed with neither size nor md5 matches anything at the path. `<name>` is refused if that file is also selected in this run, or if a regular file is already on disk at that working path whose size matches the listed size and whose md5 matches the listed md5 (or the listing has no md5). A file there of another size or md5 cannot be the listed file: it is what an interrupted download of `<name>` left, and `<name>` resumes from it as on main. An earlier download of the item's `<name>.part` itself would sit at that path, while a partial of it would be at `<name>.part.part`, so size and md5 are what tell the two apart. The refusal applies in `download_file` after the skip checks, so a `<name>` already complete on disk is skipped as before. The message says to download `<name>` on its own into another `--destdir`.

The one case where this can still lose data: an earlier run downloaded the item's `<name>.part` when it had another size or md5 (the item was changed since). That copy no longer matches the listing, so `<name>` resumes from it. Main does the same in every case.

Why refuse `<name>` and not the other file: only `<name>`'s download touches the other file's path. Refusing the other file would leave a copy already on disk exposed.

Concurrent downloads: both selected means `<name>` is refused and never starts, so the race described in #270 (the rename of `a.bin.part` replacing the partial file `a.bin` is writing) cannot happen. A test runs both files with several permits and checks both outcomes.

`<name>.part.json` is already handled: a journal that does not parse is `Loaded::Foreign`, never touched, and the file goes on one stream (`docs/usage.md`, "Connections").

## #271: a 206 for another range on resume

On the single-stream path a 206 is checked only for its `Content-Range` total. A 206 whose `Content-Range` does not start at the offset asked for (the `.part` length on the first request, the bytes on disk on a re-request), or that has no parseable `Content-Range`, is now not written: it is the retryable `ResumeFailed`, naming what was asked and what was answered, as the parallel-range path treats an answer for another range. On the first request the per-file retry loop sends it again; on a re-request after a body error, stall or shed, the attempt ends with that error, the `.part` kept as written so far, and the per-file loop resends from the bytes on disk.

## #272: zip listings and members are sent once

`zip::fetch_body` sends one request. It now runs under the same per-attempt retry the per-file download loop uses: a retryable error (`429`, `5xx`, a connection failure) is sent again up to `DownloadOpts::retries` times (the default options' 5 when no options are given), after the server's `Retry-After` or the standard schedule (`retry::wait_before_retry`). To avoid a second loop, the per-file loop's attempt-and-wait skeleton is moved into one function in `download/mod.rs`, used by both; the per-file loop keeps its md5-twice and disk-full stops through a hook on each error. Behaviour of the per-file loop is unchanged (issue #226, its `429` handling, stays out of scope). A body-read error becomes `IaError::Network` (retryable) instead of `Http { status: 0 }` (permanent).

## Tests (written first, failing on main)

- #270: `a.bin.part` then `a.bin`, one permit: `a.bin.part` downloaded with its own bytes, `a.bin` refused; the same with several permits; `a.bin.md5-mismatch` with `a.bin`; `a.bin.part` on disk from an earlier run and only `a.bin` selected: refused, the file left alone.
- #271: the 206 for `bytes 7-11/12` to `bytes=6-`, then a correct answer: the file completes as `hello world!` with `--no-verify`; always the wrong range: the file fails and the `.part` still holds `hello `; the same on a re-request after a dropped stream.
- #272: listing and member answered `503` with `Retry-After: 1` once, then `200`: both succeed after two requests; a body that drops once is retried.

## Docs

`docs/usage.md`: the refusal (beside the letter-case rule), the range-start check (beside the `Content-Range` total check), and zip retries under "Retries".
