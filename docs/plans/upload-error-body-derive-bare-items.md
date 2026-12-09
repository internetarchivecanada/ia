# Upload fixes: error bodies, the run's derive, items with no metadata, failed items in the joblog

Four defects in the upload path, fixed in one pull request with one commit each, tests first.

## 1. An error answer whose body never arrives (#233)

### Problem

When IA-S3 answers an upload request with an error status and then sends no body, the upload waits forever. `send_with_retry_from` (`ia-core/src/upload/retry.rs`), used by part PUTs, the completion, the abort and the zero-byte collection PUT, reads the body with `response.text().await.unwrap_or_default()`; the single PUT (`ia-core/src/upload/single.rs`) does the same on its 503 path and its other-error path. The upload transport has no read timeout, and the response wait bounds only the arrival of the headers. `send_read_with_retry` already bounds the body of a success answer for initiate and the listings; error answers are not covered.

### Design

One helper in `retry.rs`, `read_error_body(response) -> Option<String>`, reads an error answer's body within the response wait (`crate::stall::response_wait()`, 120 s). `None` means the body did not arrive in time. A body read that fails (the connection drops mid-body) keeps today's behaviour: the body is taken as empty and the status alone classifies the answer.

- `send_with_retry_from`: a body that does not arrive is handled as an unanswered request is. While the budget lasts, the request is re-sent at once (the response wait has already been spent), after only what is left of a `Retry-After` longer than that wait, spending one of `--retries`; the attempt is marked as one IA may have applied, so the completion asks its replay check before re-sending, as it does after an unanswered attempt. Past the budget the request fails with `UploadFailed`, the status, and a message saying the answer's body did not arrive within N s, with the attempt count.
- `upload_file` (single PUT): the 503 path and the other-error path read the body once, through the helper, before they branch. A body that does not arrive re-sends the file at once while the budget lasts (the same path a stalled send takes) and otherwise fails with `UploadFailed` naming the status and the wait.

The upload transport is left without a read timeout (`ia-core/src/client.rs`): its absence is deliberate (a part PUT's answer may come long after its body is sent, and the response wait bounds that), and the bound above covers every error-body read the issue names. No new request is made.

### Tests (the three from the issue, rebuilt)

In the test module of `ia-core/src/upload/multipart.rs`, with `scripted_answers` (the loopback server that answers with fixed bytes and holds the connection), `shrink_policy` (response wait 4 s), `retries = 1`, a 30 s outer timeout:

- a part PUT answered `503` with `Content-Length: 1000` and no body;
- a completion answered the same way (its replay check is then asked; the tasks API on the same loopback server answers with the same held 503, so the check reports that IA could not be asked, which is the documented outcome, and the call ends);
- a single PUT answered `500` the same way.

Each must end within the timeout, with two connections where the request is re-sent, and an error that names the wait.

## 2. The run's derive when the last file is skipped by its md5 (#234)

### Problem

`upload_item` (`ia-core/src/upload/item.rs`) sends `x-archive-queue-derive: 1` only with the file at `last_upload_idx`, the last file not skipped by the joblog. A file the md5 check skips makes no request, and that check runs only when the file's upload starts (`upload_file`, `single.rs`). When the last file is skipped by its md5, no request of the run queues a derive.

### Design

The derive must ride on an upload request the run makes anyway; no separate derive request is added. So the last file that will really be uploaded has to be known before the uploads start.

Before the uploads, when the md5 check is on (`opts.checksum`, the default; off with `--clobber`), `upload_item` reads the item once (`GET /metadata/<identifier>`, the request `upload_file`'s skip check already makes per file) and walks the files from the end, past the files the joblog skips:

- a file whose key the item does not list, or lists with another size, will be uploaded: it is the last upload, and the walk stops without hashing it;
- otherwise the file is hashed (or its md5 taken from `--checksums`, as `upload_file` does) and compared with the listed md5. A match is a skip, recorded with its md5, and the walk goes on; a mismatch is the last upload.

The files the walk found to be skips are reported as skipped without calling `upload_file`, so they are neither hashed again nor fetched again. `last_upload_idx` is the file the walk stopped at, or `None` when every file is skipped, in which case no request is made and no derive is queued. A missing item, or a failed read, skips nothing at the end; the walk stops at once.

The concurrent path (`file_concurrency > 1`) uploads the file that carries the derive alone, after every file before it has finished, as it does today with the last file: the first file alone, the files between it and the derive file concurrently, then the derive file, then the skipped files after it.

That read is the run's only read of the item's metadata: the md5s it lists are passed to every other file's skip check, so the choice of the derive file and every skip rest on one answer. When the read fails, no file of the run is skipped by its md5 (each is uploaded, as when the item does not exist), so the derive file cannot be skipped afterwards by a later read that succeeds. The alternative, re-reading per file and moving the derive when a later read skips the chosen file, cannot work once earlier files have been sent without it.

Cost: one metadata `GET` per item when the md5 check is on, where the code before made one per file. Hashing: only files at the end whose key and size match the item's listing, which are almost always skips and are not hashed again; a file that matches by name and size but not by md5 is hashed twice (once here, once by `upload_file`).

What this does not cover: a run whose derive-carrying file fails after earlier files were uploaded still queues no derive. That needs a request the code does not make today (a separate derive task) and is left out.

### Tests

Wiremock, in `ia-core/tests/upload_item.rs` and `ia-core/tests/upload_batch.rs`: the item lists `b.txt` with the local md5 and `a.txt` with another.

- `upload_item` with `[a.txt, b.txt]`: `a.txt` is sent with `x-archive-queue-derive: 1`, `b.txt` is skipped, and exactly one request carries `1`.
- every file skipped: no PUT, no derive.
- the same in a `--spreadsheet` run (`upload_batch`).
- a rerun with a joblog skip set (`a.txt` done, `b.txt` new, `c.txt` skipped by md5): `b.txt` carries the derive.
- the concurrent path with four files, the last skipped by md5: the third file carries the derive and exactly one request carries `1`.
- `--no-derive`: no request carries `1`.
- the first metadata read fails and later ones would answer: no file is skipped, and the last carries the derive.
- a run reads the item's metadata once (a new one-file item, a held two-file item).

## 3. A new item with no metadata passes the spreadsheet checks

### Problem

`validate_groups` (`ia-core/src/upload/batch.rs`) checks `mediatype` and `collection` only when the item's rows have at least one metadata cell, and `upload_item` validates metadata only when it is not empty. A spreadsheet row with only `identifier` and `file` passes `ia-cli upload --spreadsheet batch.csv --dry-run` and then uploads, and `x-archive-auto-make-bucket: 1` creates an item with no mediatype, collection or title. The guide (`docs/bulk-upload.md`) warns about this instead of the tool catching it.

### How the runs learn whether an item exists today

They do not. Neither the dry run nor the real run asks before the upload: the real run sends `x-archive-auto-make-bucket: 1` until a file is stored, and the md5 skip check reads `/metadata/<identifier>` per file only to compare md5s. The dry run checks collections (`GET /metadata/<collection>`) and nothing about the items.

### Design

An item with no metadata at all is accepted only when it already exists: adding files to an existing item must keep working.

- Each item is judged on the metadata the upload sends it with: its rows merged with the command line's `-m` values (`ItemGroup::item_opts`) and `--test-item`'s collection. An item sent with any metadata must have `mediatype` and `collection` (a bare row plus `-m title:x` is refused; a row completed by `-m mediatype:... -m collection:...` passes). The check runs after `check_keys` and takes the groups whose sent metadata is empty, and asks for each whether the item exists (`IaClient::item_exists`, `GET /metadata/<identifier>`). An item that does not exist is refused; an item whose existence cannot be learned is refused too, with the error, since uploading would create the bare item if it does not exist. Every refusal is listed together, before any upload, in the `batch validation failed:` form the other checks use.
- Cost: one `GET /metadata/<identifier>` per item whose rows and `-m` give no metadata. None for any other item.
- The error names the identifier and the spreadsheet row of the item's first row: `acme-box1 (row 3): the item does not exist on archive.org and its rows give no metadata; fill in mediatype and collection on row 3`.
- Rows: the readers learn the row number (CSV and TSV: the record's row as a spreadsheet program numbers it, header row 1, one row per record however many lines its quoted cells span, and one per blank line; XLSX/ODS: the sheet row; JSONL: the line). `ia_core::spreadsheet::read_spreadsheet_rows` (added on main by #256, which replaced this branch's own reader change) returns `(row, record)` pairs and `read_spreadsheet` is unchanged; `group_records_with_rows` records each item's first row in a new `ItemGroup::first_row` (`None` from `group_records`, where the rows are not known). `ItemGroup` is `#[non_exhaustive]`, so the field is not a breaking change.
- `upload_batch(records)` keeps its signature and groups and checks as before, now with the new check; `upload_groups` takes groups (with rows), validates them, including the new check, and uploads. `validate_batch` runs all the checks for the dry run and the dashboard. The CLI reads with rows, groups once, and calls `validate_batch` for the dry run and the dashboard and `upload_groups` for the plain run, so each path checks once and `--dry-run` reports the same error the real run would.
- `docs/bulk-upload.md`: the sentences that say the dry run does not catch an item with no metadata are replaced by what it now does.

The same gap exists for `ia-cli upload <identifier> <file>` with no `-m`; that is not the spreadsheet path and is left for an issue.

### Tests

- `validate_batch` (wiremock): a bare group for a missing item (404 / `{}`) is refused naming the identifier and row; a bare group for an existing item passes; a group with metadata makes no metadata request.
- `upload_batch`: a bare group for a missing item makes no PUT and returns the error.
- CLI (`assert_cmd`, wiremock): `ia-cli upload --spreadsheet batch.csv --dry-run` with a bare row for a missing item exits 1 and prints the identifier and row.
- the readers' row numbers: CSV with a blank-identifier row in between, JSONL with a blank line.

## 4. A spreadsheet item that fails as a whole is not in the joblog (#254)

### Problem

`upload_batch` turned an item's error (a collection that does not exist, a spam refusal, a rate-limit check that runs out, missing credentials) into one `Failed` result with an empty key and never passed it to `on_result`, the joblog writer. The item's files were neither attempted nor logged, so `ia-cli status --joblog` reported the run complete and a rerun did not retry them. The dashboard path had the same gap.

### Design

`batch::upload_group` wraps `upload_item` for one group, recording the keys that got a result. When the item fails, each file of the item (`item_files_and_keys`, the files and keys `upload_item` would use) that has no result and that the joblog does not mark done gets a `Failed` result with the item's error as its message, passed to `on_result`. `upload_groups` puts those results in its list in place of the empty-key one; the dashboard calls `upload_group`. No request is added.

### Tests

- `ia-core/tests/upload_batch.rs`: two items, one whose collection does not exist; `on_result` receives a failed result for each of that item's files.
- `ia-cli/tests/upload.rs`: the same through the CLI with `--joblog`; `status --json` counts the failed file.
