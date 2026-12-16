# Upload fixes: rerun after `--delete-after-upload`, derive with a stale checksum file, the spreadsheet dry run's collections, GNU binary-mode checksum lines

Four defects in the upload path, fixed in one pull request with one commit each, each with a failing test first.

## 1. A spreadsheet rerun after `--delete-after-upload` (#261)

### Problem

A spreadsheet upload with `--delete-after-upload` and `--joblog` that stopped partway cannot be rerun. `check_groups` (`ia-core/src/upload/batch.rs`, reached through `validate_batch` before any upload) runs `validate_file` on every row's file and refuses the batch when one is missing. The joblog skip set is not consulted. Past validation, `upload_item` would also fail on such a file: it validates every expanded file and stats a file the joblog skips.

### Design

A new public function in `batch.rs`, `set_aside_uploaded(groups, base, skip_set) -> (groups, resumed)`, runs before validation. For each row whose path does not exist (`symlink_metadata` reports `NotFound`), the row's remote key is computed as the upload computes it (the row's `REMOTE_NAME`, `--keep-directories`, `--remote-dir`, through the same key function, with no filesystem access). When the skip set holds `(identifier, key)`, the row is removed from its group and a `resumed` result is made for it (bytes 0, since the file is gone). A group left with no rows is removed. Every other row is left as it is, so a missing file the joblog does not record is still refused by `check_groups` with today's message.

- `upload_groups` calls it first, so `upload_batch`, `upload_groups` and the console run get the rule. The resumed results are added to the run's results (the summary counts them as resumed) and passed to `on_result` (the joblog writer ignores resumed results, as today). A batch whose every row is set aside returns those results and uploads nothing.
- The dashboard (`run_upload_batch_tui`) calls it before `validate_batch`; an item with no rows left is not shown.
- `--no-resume`, or no joblog, gives no skip set: nothing is set aside and the check stays strict.

Directory rows:

- A folder row whose folder still exists is expanded as today; the upload deletes files, not folders, so the folder's remaining files are uploaded and the deleted ones are simply not found by the walk.
- A folder row whose folder holds no files any more is set aside when the skip set records any file of that item. Without this, an item whose only row was a folder that the first run emptied would fail with "no files to upload".
- A folder that no longer exists is refused as a missing file: nothing on disk says it was a folder, so its files' keys cannot be computed and the joblog cannot be checked for them.

Dry run: the console dry run (`run_import_dry_run`) receives the skip set and applies the same rule before its checks, so it accepts exactly the reruns the real run accepts. It lists the rows that remain and prints how many files the joblog records as uploaded that are no longer on disk. Files that still exist and that the joblog records are listed as before (the dry run has never marked them). The `--json` dry run goes through `upload_groups` and gets the rule there.

### Tests

`ia-core/tests/upload_batch.rs`, wiremock:

- two rows, the first file deleted and recorded in the skip set: the batch is accepted, only the second file is PUT, and the first comes back `resumed`;
- the same with the deleted file not in the skip set: refused before any request, naming the file;
- the same with no skip set (`--no-resume`): refused;
- a row whose folder the first run emptied, with the item's file in the skip set: set aside, no request for it;
- every row set aside: no request, all results `resumed`.

`ia-cli` (assert_cmd): the console dry run with a joblog that records the deleted file reports `Validation passed.`.

## 2. A stale `--checksum-file` leaves the run with no derive (#258)

### Problem

`end_of_run` (`ia-core/src/upload/item.rs`) walks the files from the end to find the one that carries `x-archive-queue-derive: 1`. It ends the walk at a file whose listed size differs from the local size, without consulting the md5. `upload_file_with` (`single.rs`) then skips that same file when the md5 that `--checksum-file` gives equals the listed md5. The two decisions use different evidence; the chosen file makes no request, and the run queues no derive.

### Design

`end_of_run` decides each file exactly as `upload_file_with` will: when `--checksum-file` gives an md5 for the key, that md5 is compared with the listed md5 and decides the file, whatever the sizes. The size comparison remains only as the shortcut that spares hashing a file with no checksum-file entry, where it cannot disagree with the md5 the upload computes. A file `end_of_run` records as a skip is reported skipped without another check, as today, so exactly one request carries derive 1 whenever any file is uploaded.

The checksum file is taken as given, as everywhere else in the upload; whether a stale entry should be detected is a separate question and is not changed here.

### Test

`ia-core/tests/upload_derive.rs`, wiremock, the issue's input: `a.txt` listed with another md5, `b.txt` listed with a different size and given the listed md5 by the checksum file. `a.txt` is PUT with derive 1, `b.txt` is skipped, exactly one PUT.

## 3. The spreadsheet dry run does not check a collection given with `-m` (#259)

### Problem

`run_import_dry_run` (`ia-cli/src/commands/upload.rs`) checks the collections of the spreadsheet rows only. The real run checks the collections of the metadata it sends: the rows merged with `-m`, with `test_collection` under `--test-item`.

### Design

A public function in `batch.rs`, `check_batch_collections(client, groups, base)`, gathers the distinct collections of each item's sent metadata (`sent_metadata`, the function `check_item_metadata` already uses) and checks them with `check_collections`, unless `--no-collection-check`. The dry run calls it in place of its own loop, so it reports the same `CollectionNotFound` error the real run reports.

### Test

`ia-cli/tests`, assert_cmd with wiremock: a row with `identifier` and `file` only, `-m mediatype:texts -m collection:nosuchcoll --dry-run`, the collection's metadata answered `{}`: the dry run fails with the collection-not-found error and requests the collection's metadata.

## 4. GNU binary-mode checksum lines keep the `*` (#235)

### Problem

`try_parse_gnu` and `try_parse_gnu_multi` (`ia-core/src/upload/checksum.rs`) split the line at the first whitespace and trim the rest, so `<hash> *a.pdf` (`md5sum -b`) is read under the name `*a.pdf`.

### Design

In the GNU format the hash is followed by one separator and a mode character: a space for text mode, `*` for binary mode. After the separator, a leading `*` is the binary flag and is dropped; otherwise the rest is trimmed as today, which reads text mode (`<hash>  *name`, a name that really starts with `*`) and the one-space form that some tools write. BSD lines are untouched. Both parsers share one helper so they cannot diverge.

### Tests

`ia-core/tests/review_sweep_checksums.rs`, the three tests the issue describes (upload parser, verify parser, and `verify_item` with `match_names` reporting `Verified`), plus: a text-mode line naming `*star.pdf` keeps the `*`; a BSD line is unchanged.

## Documentation

- `docs/usage.md`, "Resuming uploads": a file the joblog records as uploaded need not be on disk; `--no-resume` requires every file.
- `docs/bulk-upload.md`, "If it stops": the same, in one sentence, since the guide does not otherwise mention `--delete-after-upload`.
- `docs/usage.md`, `ia-cli verify`: `md5sum -b` output is read.

## Review findings and resolution

A review of the full diff found no defect in the four fixes as designed, and these points, each resolved in a follow-up commit:

- The help text and `docs/usage.md` said a rerun does not need the deleted files without limiting it to `--spreadsheet`. An upload of named files still requires every file to exist; the text now says so.
- One deleted file on two rows gave two `resumed` results; it now gives one.
- A deleted file that two rows give two different `REMOTE_NAME` values was set aside under one of them, so the refusal of two names for one file no longer ran. Such a row is now left in place and refused as before.
- A link to an empty folder was set aside; it is now left in place, so it is refused as a link.
- Whether an item has files in the joblog was found by a scan of the whole skip set for each item; the identifiers are now collected once.
- A batch whose every upload failed returned its results instead of the first error once a row was set aside; the set-aside results are now left out of that test, so the error is returned as before.
- Resumed results were passed to `on_result` before validation; they are now passed after it.
- The console run counted items for its header before the set-aside; it now sets aside first and counts the items left.

Not changed: GNU lines escaped with a leading `\` (a name with a backslash or newline) are still not read; that was so before this change.
