# Spreadsheet formats and dry-run checks: implementation plan

Goal: a spreadsheet filled in with Excel, Numbers, LibreOffice or Google
Sheets and saved as `.csv`, `.tsv`, `.xlsx`, `.xls` or `.ods` gives either a
correct upload or a clear error from `ia-cli upload --spreadsheet <file>
--dry-run`, never a surprise at upload time.

One pull request, one commit per item, each test written and seen failing
before its fix. Files: `ia-core/src/spreadsheet.rs`,
`ia-cli/src/commands/upload.rs`, tests, `docs/bulk-upload.md`, and
`docs/usage.md` where a sentence there becomes false. The upload engine
(`ia-core/src/upload/batch.rs`, `item.rs`, `single.rs`, `retry.rs`) is not
changed.

## 1. Date cells in workbooks

Today `read_calamine` turns every cell into text with `Data`'s `Display`.
A date cell is `Data::DateTime`, whose `Display` prints Excel's serial
number: 1985-05-01 becomes `31168`. ODS dates come as `Data::DateTimeIso`
(`1985-05-01` or `1985-05-01T10:30:00`).

Rule, in one function used for header and data cells:

- `Data::DateTime` that is a date-time (not a duration): the date from
  `ExcelDateTime::to_ymd_hms_milli` (no chrono needed; handles the 1904
  epoch). `YYYY-MM-DD` when the time is midnight, `YYYY-MM-DD HH:MM:SS`
  otherwise. A serial below 1 (a time of day with no date) reads as
  `HH:MM:SS`. Milliseconds are dropped.
- `Data::DateTimeIso`: the same two shapes, from the ISO text (`T`
  becomes a space, a midnight time and fractional seconds are dropped).
- Everything else as today. An integer-valued number cell already reads
  without `.0` (`f64`'s `Display` prints `1985`, not `1985.0`); a test
  pins that.

## 2. Template format from the `-o` extension

`--format` becomes optional. With `-o`, the format is the extension of the
output file (`.csv`, `.tsv`, `.xlsx`, in any case). Any other extension, or
none, is an error that lists the three. `--format` given with `-o` must
agree with the extension, or it is an error naming both. Without `-o` the
template goes to standard output as before, in `--format` (default CSV;
XLSX still needs `-o`).

## 3. CSV files as spreadsheet programs save them

Encoding. The whole file must be UTF-8 (a UTF-8 byte-order mark is
allowed, as today). Otherwise the read is refused before parsing, with a
message that says the file is not saved as UTF-8 text and to save it again
as "CSV UTF-8 (Comma delimited)" in Excel or as `.xlsx`. A file starting
with a UTF-16 byte-order mark (Excel's "Unicode Text") gets the same advice
and says it is UTF-16. No legacy encoding is guessed. The same check
applies to `.tsv`. The error is `IaError::InvalidArgument` (it was
`IaError::Csv`); the existing test that pins the old variant is updated.

Delimiter. A `.csv` is read with commas unless its header row is
unambiguously semicolon-separated:

- the header row read with commas has no `identifier` column, and
- the header row read with semicolons has one.

The header row is the first CSV record, so quoted header cells are handled
by the `csv` parser. A file whose header row has an `identifier` column
when read with commas is always read with commas, so a comma-separated file
with semicolons inside cells keeps its meaning. A file that matches neither
still gets the `identifier` column error.

## 4. Column names the upload cannot send

Two cases, both refused before any upload and in the dry run.

A cell under a column with no name (a blank header cell, or a cell past
the end of the header row) is refused by the reader for full reads
(`read_spreadsheet`, `read_exported_spreadsheet`), naming the column by
number and letter and the first row with a value: `column 3 (C) has no
name in the header row, but row 4 has a value in it`. Identifier-only
reads ignore other columns, as today. Today such a value is either sent
under an empty name (fails at upload) or, past the end of a CSV header
row, dropped without a word.

A column whose name `encode_key` (in `ia-core/src/upload/headers.rs`)
refuses, such as `Call Number`, is refused by a new check in
`ia-cli/src/commands/upload.rs` that runs right after the spreadsheet is
read, before the dry-run, dashboard, JSON and plain upload paths split. It
tests each metadata column name (the field name for an indexed column
`subject[2]`; `file` and `REMOTE_NAME` are not metadata) with the public
`encode_metadata_headers`, so the rule is the one the upload applies, and
names the column and the characters a valid name may use: letters,
digits, `-`, `_`, `.` (and `! # $ % & ' * + ^ ` | ~`, which HTTP header
names also allow).

## 5. Two rows of one item with the same remote name

The reader gains `read_spreadsheet_rows`, which returns each record with
its row number (the header is row 1; a JSONL row is its line number);
`read_spreadsheet` keeps its signature. The new `ia-cli` check computes,
for every row whose `file` is not a directory, the name the file gets in
the item (`REMOTE_NAME`, else the file name without its folder; a
spreadsheet upload sets no remote directory) and refuses two rows of one
item that give two different files one name, naming the item, both rows
and both files. The same file on two rows with one name stays allowed;
two names for one file are already refused by `validate_groups`.

A row whose `file` is a directory expands to every file inside it; two
such files with one name are not checked here, since computing those
names needs the directory walk in `item.rs`, which is outside this change.
The upload refuses the clash only when a `REMOTE_NAME` is involved, as
today.

## 6. `.xls` and `.ods` read like `.csv`

Committed fixture files: `ia-core/tests/fixtures/bulk-upload-example.xls`
and `.ods`, holding the guide's example sheet with a date cell and a
number cell, written by a committed Python script that uses only the
standard library (`make_spreadsheet_fixtures.py`: an OLE2 compound file
with a BIFF8 workbook for `.xls`, a zip of OpenDocument XML for `.ods`).
No spreadsheet program is installed here to write them. A test reads both
and the matching `.csv` and compares the records.

## Guide

`docs/bulk-upload.md` after the code: step 3 says running the template
again overwrites `batch.csv`; step 4 gives the formats that work, "CSV
UTF-8" by name for Excel, the two CSV errors, the date format, that every
extra column becomes public item metadata and the column-name rule, and
that only the first sheet is read; step 4 or 5 says rows with an empty
`identifier` are skipped without a word, so compare the file count; step 8
says `status` counts only the files in the record, so compare `Total
files` with the dry run, and explains the `○ Skipped:` line. Sample
outputs come from the built binary; the dry run is run with
`--no-collection-check`, which only drops the request to archive.org, so no
test sends one.

## Not covered

Files written by real Excel, Numbers, LibreOffice or Google Sheets are not
tested here; the fixtures are written by the script above. Legacy
encodings are refused, never decoded.
