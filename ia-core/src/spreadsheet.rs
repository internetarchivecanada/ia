use crate::error::{IaError, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::Path;

/// A single record from a spreadsheet: (identifier, field_name → value).
pub type SpreadsheetRecord = (String, HashMap<String, String>);

/// A record with the row it was read from, as a spreadsheet program
/// numbers rows: the header row is row 1 (of a workbook's first sheet; a
/// sheet whose first rows are empty starts later). In JSONL the row is the
/// line number.
pub type NumberedRecord = (usize, SpreadsheetRecord);

/// Read a spreadsheet file and return records.
/// Format auto-detected by file extension: .csv, .tsv, .xlsx, .ods, .jsonl
///
/// Header names are trimmed and compared lowercased, JSONL keys are
/// compared lowercased, `identifier` included. Values are trimmed, and a
/// blank value is no value. A CSV, TSV, XLSX or ODS row with a blank
/// identifier is skipped. A CSV or TSV file must be UTF-8 (a byte-order
/// mark is allowed); a `.csv` whose header row has an `identifier` column
/// only when split at `;` is read with `;` between cells. In XLSX, XLS and ODS only the first sheet is
/// read; a date cell reads as `YYYY-MM-DD` (`YYYY-MM-DD HH:MM:SS` when its
/// time is not midnight), and a whole number without a decimal point.
///
/// JSONL values are read by type: a string is the value; a number or a
/// boolean is the value as written in the file (`1.50` stays `1.50`, `1e3`
/// stays `1e3`); `null` is no value; an array of strings gives one value
/// per element, under the keys `key[0]`, `key[1]`, … that indexed columns
/// use.
///
/// # Errors
///
/// [`IaError::InvalidArgument`] listing every problem in the file: a header
/// given twice (blank headers aside), a missing `identifier` column, a
/// value in a column with no name (a blank header cell, or past the end of
/// the header row; named by column number and letter), and in
/// JSONL a line that is not a JSON object, has no string identifier, gives
/// a key twice, or holds a value of another type (an object, an array
/// holding anything but strings, or an array under an indexed key). Plus
/// the read and parse errors of the file.
pub fn read_spreadsheet(path: &Path) -> Result<Vec<SpreadsheetRecord>> {
    Ok(unnumbered(read_records(path, Scope::AllFields)?))
}

/// [`read_spreadsheet`], with each record's row number, for messages that
/// point the user at a row.
///
/// # Errors
///
/// As [`read_spreadsheet`].
pub fn read_spreadsheet_rows(path: &Path) -> Result<Vec<NumberedRecord>> {
    read_records(path, Scope::AllFields)
}

fn unnumbered(records: Vec<NumberedRecord>) -> Vec<SpreadsheetRecord> {
    records.into_iter().map(|(_, record)| record).collect()
}

/// [`read_spreadsheet`] for a command that reads only some named columns
/// (`tasks submit`, `verify`): a value in a column with no name is left
/// out instead of refused, since nothing would read it.
///
/// # Errors
///
/// As [`read_spreadsheet`], without the refusal of a value in a column
/// with no name.
pub fn read_spreadsheet_ignoring_unnamed_columns(path: &Path) -> Result<Vec<SpreadsheetRecord>> {
    Ok(unnumbered(read_records(
        path,
        Scope::AllFieldsIgnoringUnnamed,
    )?))
}

/// Read back a spreadsheet this tool wrote with [`write_spreadsheet`], such
/// as an `ia-cli metadata export` file being resumed, keeping the case of
/// header names and JSONL keys.
///
/// Item metadata keys are case-sensitive on IA, and an export writes each
/// key in the case IA returned, so `Title` and `title` are two columns. The
/// file is rewritten from what is read here, so lowercasing would rename
/// `Title` to `title` and then refuse the file as soon as a new row brings
/// `Title` back. Every other rule of [`read_spreadsheet`] applies; the
/// `identifier` header is still matched in any case. Do not use this for
/// input a person wrote: there, `Title` and `title` are the same field.
///
/// # Errors
///
/// As [`read_spreadsheet`], with a header refused only when it is given
/// twice in the same case.
pub fn read_exported_spreadsheet(path: &Path) -> Result<Vec<SpreadsheetRecord>> {
    Ok(unnumbered(read_records(path, Scope::AllFieldsKeepCase)?))
}

/// What a read checks and returns.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Every field, with every rule of [`read_spreadsheet`].
    AllFields,
    /// Every field, keeping the case of names, for
    /// [`read_exported_spreadsheet`].
    AllFieldsKeepCase,
    /// Every named field; a value in a column with no name is left out,
    /// for [`read_spreadsheet_ignoring_unnamed_columns`].
    AllFieldsIgnoringUnnamed,
    /// The identifier only: other fields are neither checked nor returned,
    /// for [`read_identifiers_from_file`].
    IdentifierOnly,
}

impl Scope {
    /// The name a header or JSONL key is compared and stored under: trimmed
    /// headers lowercased, or kept as written for
    /// [`Scope::AllFieldsKeepCase`]. `identifier` in any case is always
    /// `identifier`.
    fn name(self, raw: &str) -> String {
        if self == Scope::AllFieldsKeepCase && !raw.eq_ignore_ascii_case("identifier") {
            raw.to_string()
        } else {
            raw.to_lowercase()
        }
    }
}

fn read_records(path: &Path, scope: Scope) -> Result<Vec<NumberedRecord>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    match ext.as_str() {
        "csv" => read_csv(path, b',', scope),
        "tsv" => read_csv(path, b'\t', scope),
        "xlsx" | "ods" | "xls" => read_calamine(path, scope),
        "jsonl" | "ndjson" => read_jsonl(path, scope),
        other => Err(IaError::Config(format!(
            "unsupported spreadsheet format: .{other} (supported: .csv, .tsv, .xlsx, .xls, .ods, .jsonl)"
        ))),
    }
}

/// The error for the problems found in a file, one per line.
fn problems_error(problems: &[String]) -> IaError {
    IaError::InvalidArgument(format!(
        "spreadsheet has problems:\n  {}",
        problems.join("\n  ")
    ))
}

/// Refuse a header given twice. Rows are keyed by header, so one of the two
/// cells would be lost. Blank headers are not compared: a trailing
/// delimiter in the header row gives them.
fn check_headers(headers: &[String], scope: Scope) -> Result<()> {
    let mut seen = HashSet::new();
    let mut repeated = BTreeSet::new();
    for header in headers {
        if header.is_empty() || (scope == Scope::IdentifierOnly && header != "identifier") {
            continue;
        }
        if !seen.insert(header.as_str()) {
            repeated.insert(header.as_str());
        }
    }
    if repeated.is_empty() {
        return Ok(());
    }
    let problems: Vec<String> = repeated
        .into_iter()
        .map(|h| {
            if h == "identifier" || h.contains('[') || scope == Scope::AllFieldsKeepCase {
                format!("header '{h}' is given more than once")
            } else {
                format!(
                    "header '{h}' is given more than once \
                     (headers are case-insensitive; write several values as '{h}[0]', '{h}[1]')"
                )
            }
        })
        .collect();
    Err(problems_error(&problems))
}

/// What to do about a file that is not UTF-8, for the refusals of
/// [`csv_text`].
const SAVE_AS_UTF8: &str = "In Excel, save it again choosing the file type \
    \"CSV UTF-8 (Comma delimited)\", or save it as an Excel workbook (.xlsx).";

/// The text of a CSV or TSV file, without a UTF-8 byte-order mark.
///
/// The whole file must be UTF-8. A file in another encoding, such as
/// Excel's plain "CSV (Comma delimited)" with an accented letter, or its
/// UTF-16 "Unicode Text", is refused with advice on how to save it; no
/// other encoding is guessed.
fn csv_text<'a>(path: &Path, data: &'a [u8]) -> Result<&'a str> {
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    if data.starts_with(&[0xFF, 0xFE]) || data.starts_with(&[0xFE, 0xFF]) {
        return Err(IaError::InvalidArgument(format!(
            "{name} is saved as UTF-16 text (Excel's \"Unicode Text\"), which cannot be read. \
             {SAVE_AS_UTF8}"
        )));
    }
    let data = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data);
    std::str::from_utf8(data).map_err(|e| {
        let line = data[..e.valid_up_to()]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1;
        IaError::InvalidArgument(format!(
            "{name} is not saved as UTF-8 text: line {line} has a character in another \
             encoding. {SAVE_AS_UTF8}"
        ))
    })
}

/// Whether the first record of `text`, read with `delimiter`, has an
/// `identifier` cell (trimmed, in any case).
fn header_has_identifier(text: &str, delimiter: u8) -> bool {
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .flexible(true)
        .has_headers(false)
        .from_reader(text.as_bytes());
    match reader.records().next() {
        Some(Ok(header)) => header
            .iter()
            .any(|h| h.trim().eq_ignore_ascii_case("identifier")),
        _ => false,
    }
}

fn read_csv(path: &Path, delimiter: u8, scope: Scope) -> Result<Vec<NumberedRecord>> {
    let data = std::fs::read(path)?;
    let text = csv_text(path, &data)?;

    // Excel in many locales saves .csv with `;` between cells. Such a file
    // is read with `;` only when its header row is unambiguous: no
    // `identifier` column when read with commas, one when read with
    // semicolons. A comma-separated file with an `identifier` column is
    // always read with commas, so semicolons inside its cells keep their
    // meaning.
    let delimiter = if delimiter == b','
        && !header_has_identifier(text, b',')
        && header_has_identifier(text, b';')
    {
        b';'
    } else {
        delimiter
    };

    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .flexible(true)
        .from_reader(text.as_bytes());

    let header_record = reader.headers()?.clone();
    let headers: Vec<String> = header_record.iter().map(|h| scope.name(h.trim())).collect();
    check_headers(&headers, scope)?;
    // Line breaks inside quoted cells of the records read so far: a
    // spreadsheet program shows such a record as one row, and counts a
    // blank line (which the parser skips) as a row.
    let mut breaks_in_cells = line_breaks(&header_record);

    let id_col = headers
        .iter()
        .position(|h| h == "identifier")
        .ok_or_else(|| {
            IaError::InvalidArgument("spreadsheet must have an 'identifier' column".into())
        })?;

    let mut records = Vec::new();
    let mut unnamed = Unnamed::default();
    // The line feeds in `text[..counted_to]`.
    let mut counted_to = 0;
    let mut newlines_before = 0;
    for (n, result) in reader.records().enumerate() {
        let row = result?;
        // The row a spreadsheet program shows the record on: the lines
        // before it, blank ones included, less the line breaks inside
        // earlier cells. The parser's position can be the start of the
        // blank lines it skipped, so those are stepped over here.
        let row_no = row
            .position()
            .and_then(|p| usize::try_from(p.byte()).ok())
            .map_or(n + 2, |start| {
                let rest = text.as_bytes().get(start..).unwrap_or_default();
                let skipped = rest
                    .iter()
                    .take_while(|b| matches!(b, b'\r' | b'\n'))
                    .filter(|&&b| b == b'\n')
                    .count();
                // Records arrive in increasing byte order, so only the
                // bytes since the previous record are counted.
                let start = start.min(text.len());
                if start > counted_to {
                    newlines_before += newlines_in(&text.as_bytes()[counted_to..start]);
                    counted_to = start;
                }
                (newlines_before + skipped + 1).saturating_sub(breaks_in_cells)
            });
        breaks_in_cells += line_breaks(&row);
        let identifier = row.get(id_col).unwrap_or("").trim().to_string();
        if identifier.is_empty() {
            continue;
        }
        let cells = row.iter().map(|v| v.trim().to_string()).enumerate();
        let fields = row_fields(&headers, id_col, scope, cells, row_no, 0, &mut unnamed);
        records.push((row_no, (identifier, fields)));
    }

    unnamed.check()?;
    Ok(records)
}

/// The line feeds in `bytes`: the one count [`read_csv`] numbers its rows
/// with. Under test it also tallies the bytes it was given (see
/// `newline_scan`), so a test can show the work grows with the file, not
/// its square.
fn newlines_in(bytes: &[u8]) -> usize {
    #[cfg(test)]
    newline_scan::add(bytes.len());
    bytes.iter().filter(|&&b| b == b'\n').count()
}

/// Test-only tally of the bytes [`newlines_in`] examined.
#[cfg(test)]
mod newline_scan {
    use std::cell::Cell;

    thread_local! {
        static SCANNED: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn add(n: usize) {
        SCANNED.with(|c| c.set(c.get() + n));
    }

    /// The bytes tallied on this thread since the last call.
    pub(super) fn take() -> usize {
        SCANNED.with(|c| c.replace(0))
    }
}

/// The line breaks inside the cells of a CSV record.
fn line_breaks(record: &csv::StringRecord) -> usize {
    record.iter().map(|cell| cell.matches('\n').count()).sum()
}

/// A row's fields: each non-blank cell under its header. A non-blank cell
/// in a column with no name (a blank header cell, or past the end of the
/// header row) is noted in `unnamed` instead. `cells` are (index in the
/// row, trimmed text); `first_column` is the 0-based sheet column of
/// index 0. Identifier-only reads return no fields and note nothing.
fn row_fields(
    headers: &[String],
    id_col: usize,
    scope: Scope,
    cells: impl Iterator<Item = (usize, String)>,
    row_no: usize,
    first_column: usize,
    unnamed: &mut Unnamed,
) -> HashMap<String, String> {
    let mut fields = HashMap::new();
    if scope == Scope::IdentifierOnly {
        return fields;
    }
    for (i, value) in cells {
        if i == id_col || value.is_empty() {
            continue;
        }
        match headers.get(i) {
            Some(header) if !header.is_empty() => {
                fields.insert(header.clone(), value);
            }
            _ if scope == Scope::AllFieldsIgnoringUnnamed => {}
            _ => unnamed.note(first_column + i + 1, row_no),
        }
    }
    fields
}

/// Columns with no name that hold a value: 1-based column number → the
/// first row with a value in it.
#[derive(Default)]
struct Unnamed(BTreeMap<usize, usize>);

impl Unnamed {
    fn note(&mut self, column: usize, row: usize) {
        self.0.entry(column).or_insert(row);
    }

    /// Refuse the file if any column with no name holds a value. Such a
    /// value would be sent under an empty name, which the upload refuses,
    /// or, past the end of a CSV header row, dropped without a word.
    fn check(self) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let problems: Vec<String> = self
            .0
            .into_iter()
            .map(|(column, row)| {
                format!(
                    "column {column} ({}) has no name in the header row, but row {row} has a \
                     value in it; give the column a name, or clear its cells",
                    column_letters(column)
                )
            })
            .collect();
        Err(problems_error(&problems))
    }
}

/// A 1-based column number as spreadsheet programs label it: 1 is `A`, 27
/// is `AA`.
fn column_letters(mut n: usize) -> String {
    let mut letters = Vec::new();
    while n > 0 {
        let rem = (n - 1) % 26;
        letters.push(char::from(b'A' + rem as u8));
        n = (n - 1) / 26;
    }
    letters.iter().rev().collect()
}

fn read_calamine(path: &Path, scope: Scope) -> Result<Vec<NumberedRecord>> {
    use calamine::{open_workbook_auto, DataType, Reader};

    let mut workbook = open_workbook_auto(path)
        .map_err(|e| IaError::Config(format!("failed to open spreadsheet: {e}")))?;

    let sheet_name = workbook
        .sheet_names()
        .first()
        .cloned()
        .ok_or_else(|| IaError::Config("spreadsheet has no sheets".into()))?;

    let range = workbook
        .worksheet_range(&sheet_name)
        .map_err(|e| IaError::Config(format!("failed to read sheet: {e}")))?;

    // A sheet's used range can start below row 1 or right of column A.
    let (first_row, first_column) = range
        .start()
        .map_or((0, 0), |(r, c)| (r as usize, c as usize));
    let mut rows = range.rows();

    // First row = headers
    let header_row = rows
        .next()
        .ok_or_else(|| IaError::Config("spreadsheet is empty".into()))?;
    let headers: Vec<String> = header_row
        .iter()
        .map(|cell| scope.name(cell_text(cell).trim()))
        .collect();
    check_headers(&headers, scope)?;

    let id_col = headers
        .iter()
        .position(|h| h == "identifier")
        .ok_or_else(|| {
            IaError::InvalidArgument("spreadsheet must have an 'identifier' column".into())
        })?;

    let mut records = Vec::new();
    let mut unnamed = Unnamed::default();
    for (n, row) in rows.enumerate() {
        // The header row is first_row + 1, counted from 1.
        let row_no = first_row + n + 2;
        let identifier = row
            .get(id_col)
            .map(|c| cell_text(c).trim().to_string())
            .unwrap_or_default();
        if identifier.is_empty() {
            continue;
        }
        let cells = row
            .iter()
            .enumerate()
            .filter(|(_, cell)| !cell.is_empty())
            .map(|(i, cell)| (i, cell_text(cell).trim().to_string()));
        let fields = row_fields(
            &headers,
            id_col,
            scope,
            cells,
            row_no,
            first_column,
            &mut unnamed,
        );
        records.push((row_no, (identifier, fields)));
    }

    unnamed.check()?;
    Ok(records)
}

/// The text a workbook cell is read as.
///
/// A date cell is stored as a number (Excel's serial date) or, in ODS, as
/// ISO 8601 text; either reads as `YYYY-MM-DD`, with ` HH:MM:SS` added
/// when the time is not midnight. A time with no date reads as
/// `HH:MM:SS`, and so does a duration (hours past 24 kept). Milliseconds
/// are dropped. Every other cell reads as its
/// `Display` text: a whole number has no decimal point (`1985`).
fn cell_text(cell: &calamine::Data) -> String {
    use calamine::Data;
    match cell {
        Data::DateTime(dt) if dt.is_duration() => {
            duration_text(dt.as_f64() * 86_400.0).unwrap_or_else(|| dt.to_string())
        }
        Data::DateTime(dt) if dt.as_f64() >= 0.0 => {
            let (year, month, day, hour, min, sec, _) = dt.to_ymd_hms_milli();
            let time = format!("{hour:02}:{min:02}:{sec:02}");
            // A serial below 1 is a time of day with no date, in either
            // date system (1900 or 1904), as Excel treats it.
            if dt.as_f64() < 1.0 {
                time
            } else if time == "00:00:00" {
                format!("{year:04}-{month:02}-{day:02}")
            } else {
                format!("{year:04}-{month:02}-{day:02} {time}")
            }
        }
        Data::DateTimeIso(text) => iso_date_text(text),
        Data::DurationIso(text) => iso_duration_seconds(text)
            .and_then(duration_text)
            .unwrap_or_else(|| text.clone()),
        other => other.to_string(),
    }
}

/// `HH:MM:SS` for a length of time in seconds (hours past 24 kept, as a
/// `[h]:mm:ss` cell shows them); `None` if it is negative or not finite.
fn duration_text(seconds: f64) -> Option<String> {
    if !(0.0..=1e12).contains(&seconds) {
        return None;
    }
    // Whole seconds, milliseconds dropped; rounded to milliseconds first so
    // 13:29:59.9999… from floating point reads as 13:30:00. Bounded above,
    // so the cast is exact.
    let total = ((seconds * 1000.0).round() / 1000.0).floor() as u64;
    Some(format!(
        "{:02}:{:02}:{:02}",
        total / 3600,
        total / 60 % 60,
        total % 60
    ))
}

/// Seconds in an ISO 8601 time duration of the form ODS uses for a time
/// cell, `PT13H30M00S`; `None` for any other form.
fn iso_duration_seconds(text: &str) -> Option<f64> {
    let mut rest = text.strip_prefix("PT")?;
    let mut seconds = 0.0;
    for (unit, scale) in [('H', 3600.0), ('M', 60.0), ('S', 1.0)] {
        if let Some((number, after)) = rest.split_once(unit) {
            seconds += number.parse::<f64>().ok()? * scale;
            rest = after;
        }
    }
    rest.is_empty().then_some(seconds)
}

/// The text of an ISO 8601 date or date-time cell, in the shape
/// [`cell_text`] gives serial dates: `T` becomes a space, fractional
/// seconds are dropped, and a midnight time is dropped.
fn iso_date_text(text: &str) -> String {
    let Some((date, time)) = text.split_once('T') else {
        return text.to_string();
    };
    let time = time.split_once('.').map_or(time, |(whole, _)| whole);
    if time.is_empty() || time == "00:00:00" || time == "00:00" {
        date.to_string()
    } else {
        format!("{date} {time}")
    }
}

/// Read JSONL by value type; see [`read_spreadsheet`]. Every problem in the
/// file is collected and reported together.
fn read_jsonl(path: &Path, scope: Scope) -> Result<Vec<NumberedRecord>> {
    use serde_json::value::RawValue;
    use serde_json::Value;

    let content = std::fs::read_to_string(path)?;
    let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
    let mut records = Vec::new();
    let mut problems = Vec::new();

    for (n, line) in content.lines().enumerate() {
        let line_no = n + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Each value is kept as its raw JSON text, so a number is sent as
        // written (`1.50`, `1e3`), not as serde_json would print it.
        let raw = match serde_json::from_str::<BTreeMap<String, Box<RawValue>>>(line) {
            Ok(raw) => raw,
            Err(e) => {
                problems.push(match serde_json::from_str::<Value>(line) {
                    Ok(_) => format!("line {line_no}: not a JSON object"),
                    Err(_) => format!("line {line_no}: not valid JSON: {e}"),
                });
                continue;
            }
        };
        let object: Vec<(&String, Json)> = raw
            .iter()
            .map(|(key, text)| (key, Json::of(text)))
            .collect();

        let id_values: Vec<&Json> = object
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("identifier"))
            .map(|(_, v)| v)
            .collect();
        let identifier = match id_values.as_slice() {
            [Json::String(id)] if !id.trim().is_empty() => id.trim().to_string(),
            [] | [Json::Null] | [Json::String(_)] => {
                problems.push(format!("line {line_no}: no identifier"));
                continue;
            }
            [Json::BadString] => {
                problems.push(format!("line {line_no}: identifier {BAD_STRING}"));
                continue;
            }
            [other] => {
                problems.push(format!(
                    "line {line_no}: identifier must be a string (got {})",
                    match other {
                        Json::Strings(_) | Json::OtherArray => "an array",
                        other => other.kind(),
                    }
                ));
                continue;
            }
            _ => {
                problems.push(format!(
                    "line {line_no}: identifier is given more than once (keys are case-insensitive)"
                ));
                continue;
            }
        };
        if scope == Scope::IdentifierOnly {
            records.push((line_no, (identifier, HashMap::new())));
            continue;
        }

        let mut fields = HashMap::new();
        let mut keys_seen = HashSet::new();
        let mut put = |key: String, value: &str, problems: &mut Vec<String>| {
            let value = value.trim();
            if value.is_empty() {
                return;
            }
            if fields.insert(key.clone(), value.to_string()).is_some() {
                problems.push(format!("line {line_no}: {key} is given more than once"));
            }
        };
        for (key, value) in &object {
            let key = scope.name(key);
            if key == "identifier" {
                continue;
            }
            if !keys_seen.insert(key.clone()) {
                problems.push(format!(
                    "line {line_no}: {key} is given more than once (keys are case-insensitive)"
                ));
                continue;
            }
            let indexed = key.contains('[');
            match value {
                Json::Null => {}
                Json::BadString => problems.push(format!("line {line_no}: {key} {BAD_STRING}")),
                Json::String(v) | Json::Scalar(v) => put(key, v, &mut problems),
                Json::Strings(items) if !indexed => {
                    for (i, item) in items.iter().enumerate() {
                        put(format!("{key}[{i}]"), item, &mut problems);
                    }
                }
                other => problems.push(format!(
                    "line {line_no}: {key} must be {} (got {})",
                    if indexed {
                        "a string, a number, a boolean, or null"
                    } else {
                        "a string, a number, a boolean, an array of strings, or null"
                    },
                    match other {
                        Json::Strings(_) | Json::OtherArray if indexed => "an array",
                        other => other.kind(),
                    }
                )),
            }
        }
        records.push((line_no, (identifier, fields)));
    }

    if problems.is_empty() {
        Ok(records)
    } else {
        Err(problems_error(&problems))
    }
}

/// The problem text for [`Json::BadString`], after the key.
const BAD_STRING: &str = "is not a valid string (it holds an unpaired \\u surrogate escape)";

/// A JSONL value, classified from its raw text. The line has already
/// parsed, so the text is valid JSON and its first character names its
/// kind. Only strings are parsed again: a number keeps the text it was
/// written with (`1.50`, `1e3`, `1e400`), and an object or an array holding
/// anything but strings is refused without being parsed, however deep.
enum Json {
    Null,
    String(String),
    /// A number or boolean, as written.
    Scalar(String),
    /// An array of strings (an empty array included).
    Strings(Vec<String>),
    /// An array holding anything but strings.
    OtherArray,
    /// A string, or an array element, that is valid JSON but not valid
    /// text: an unpaired surrogate escape such as `\ud800`. serde_json
    /// accepts one when it skips a raw value and refuses it in a `String`.
    BadString,
    Object,
}

impl Json {
    fn of(raw: &serde_json::value::RawValue) -> Json {
        use serde_json::value::RawValue;
        let text = raw.get().trim();
        match text.as_bytes().first() {
            Some(b'n') => Json::Null,
            Some(b'"') => serde_json::from_str(text).map_or(Json::BadString, Json::String),
            Some(b'{') => Json::Object,
            Some(b'[') => match serde_json::from_str::<Vec<&RawValue>>(text) {
                Ok(items) => {
                    let mut strings = Vec::with_capacity(items.len());
                    for item in items {
                        if !item.get().trim_start().starts_with('"') {
                            return Json::OtherArray;
                        }
                        match Json::of(item) {
                            Json::String(s) => strings.push(s),
                            _ => return Json::BadString,
                        }
                    }
                    Json::Strings(strings)
                }
                Err(_) => Json::OtherArray,
            },
            _ => Json::Scalar(text.to_string()),
        }
    }

    /// The value's kind, for an error message.
    fn kind(&self) -> &'static str {
        match self {
            Json::Null => "null",
            Json::String(_) => "a string",
            Json::Scalar(t) if t == "true" || t == "false" => "a boolean",
            Json::Scalar(_) => "a number",
            Json::Strings(_) => "an array of strings",
            Json::OtherArray => "an array that holds more than strings",
            Json::Object => "an object",
            Json::BadString => "a string that is not valid",
        }
    }
}

/// Merge bracket-indexed columns into JSON arrays.
///
/// Spreadsheets may use `subject[0]`, `subject[1]`, etc. to represent
/// multi-value fields. This function groups them into a single field with
/// a JSON array value, sorted by index.
///
/// - Non-indexed columns pass through as scalar JSON strings.
/// - Columns with an op-prefix (containing `:`) are never treated as indexed.
/// - A single indexed value (e.g. only `subject[0]`) becomes a scalar, not
///   a one-element array (matches export behavior).
/// - Entries whose value is `REMOVE_TAG` are filtered out; if all entries for
///   a field are `REMOVE_TAG`, the field emits `REMOVE_TAG` as a sentinel.
pub fn merge_indexed_columns(fields: &HashMap<String, String>) -> Vec<(String, serde_json::Value)> {
    use crate::metadata::write::{parse_indexed_key, REMOVE_TAG};
    use serde_json::json;

    let mut resolved: Vec<(String, serde_json::Value)> = Vec::new();
    let mut indexed: HashMap<String, Vec<(usize, String)>> = HashMap::new();

    for (col_name, value) in fields {
        // Only bare columns (no op-prefix) can be indexed
        if !col_name.contains(':') {
            if let Some((base_field, idx)) = parse_indexed_key(col_name) {
                indexed
                    .entry(base_field)
                    .or_default()
                    .push((idx, value.clone()));
                continue;
            }
        }
        resolved.push((col_name.clone(), json!(value)));
    }

    // Append merged indexed fields as array values.
    // - Single index (e.g. only subject[0]) → bare scalar (same as unindexed)
    // - REMOVE_TAG entries are filtered out; if all are REMOVE_TAG, remove field
    for (base_field, mut entries) in indexed {
        entries.sort_by_key(|(idx, _)| *idx);
        let values: Vec<serde_json::Value> = entries
            .into_iter()
            .filter(|(_, v)| v != REMOVE_TAG)
            .map(|(_, v)| json!(v))
            .collect();
        match values.len() {
            0 => {
                // All entries were REMOVE_TAG → delete the field
                resolved.push((base_field, json!(REMOVE_TAG)));
            }
            1 => {
                // Single value → bare scalar (matches export of single-element arrays)
                resolved.push((base_field, values.into_iter().next().unwrap()));
            }
            _ => {
                resolved.push((base_field, serde_json::Value::Array(values)));
            }
        }
    }

    resolved
}

/// File extensions recognized as structured spreadsheet formats.
const SPREADSHEET_EXTENSIONS: &[&str] = &["csv", "tsv", "xlsx", "ods", "xls", "jsonl", "ndjson"];

/// Read identifiers from a file. Spreadsheet formats (.csv, .tsv, .xlsx, .ods,
/// .jsonl) are parsed and the `identifier` column is extracted, with the
/// identifier rules of [`read_spreadsheet`]; other columns are not read, so
/// their values may be of any type. Unrecognized
/// extensions (including no extension) are read as plain text — one identifier
/// per line, skipping blanks and `#` comments. Duplicate identifiers are removed
/// (preserving first occurrence order).
pub fn read_identifiers_from_file(path: &Path) -> Result<Vec<String>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let ids: Vec<String> = if SPREADSHEET_EXTENSIONS.contains(&ext.as_str()) {
        let records = read_records(path, Scope::IdentifierOnly)?;
        records.into_iter().map(|(_, (id, _))| id).collect()
    } else {
        // Plain text: one identifier per line
        let content = std::fs::read_to_string(path)?;
        content
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect()
    };

    // Deduplicate preserving order
    let mut seen = std::collections::HashSet::new();
    Ok(ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect())
}

/// Write records to a spreadsheet file.
/// Format auto-detected by file extension: .csv, .tsv, .xlsx, .jsonl
pub fn write_spreadsheet(path: &Path, records: &[SpreadsheetRecord]) -> Result<()> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    match ext.as_str() {
        "csv" => write_csv(path, records, b','),
        "tsv" => write_csv(path, records, b'\t'),
        "xlsx" => write_xlsx(path, records),
        "jsonl" | "ndjson" => write_jsonl_file(path, records),
        "ods" | "xls" => Err(IaError::Config(format!(
            "export to .{ext} is not supported (import reads .{ext}, but export only writes .csv, .tsv, .xlsx, .jsonl)"
        ))),
        other => Err(IaError::Config(format!(
            "unsupported export format: .{other} (supported: .csv, .tsv, .xlsx, .jsonl)"
        ))),
    }
}

/// Collect all unique field names across records in sorted order.
fn collect_field_names(records: &[SpreadsheetRecord]) -> Vec<String> {
    let mut names = BTreeSet::new();
    for (_, fields) in records {
        for key in fields.keys() {
            names.insert(key.clone());
        }
    }
    names.into_iter().collect()
}

fn write_csv(path: &Path, records: &[SpreadsheetRecord], delimiter: u8) -> Result<()> {
    let field_names = collect_field_names(records);

    let mut writer = csv::WriterBuilder::new()
        .delimiter(delimiter)
        .from_path(path)
        .map_err(std::io::Error::other)?;

    // Header row: identifier + field names
    let mut header = vec!["identifier".to_string()];
    header.extend(field_names.iter().cloned());
    writer
        .write_record(&header)
        .map_err(std::io::Error::other)?;

    // Data rows
    for (identifier, fields) in records {
        let mut row = vec![identifier.clone()];
        for name in &field_names {
            row.push(fields.get(name).cloned().unwrap_or_default());
        }
        writer.write_record(&row).map_err(std::io::Error::other)?;
    }

    writer.flush()?;

    Ok(())
}

fn write_xlsx(path: &Path, records: &[SpreadsheetRecord]) -> Result<()> {
    use rust_xlsxwriter::Workbook;

    let field_names = collect_field_names(records);

    // XLSX columns are u16 (max 65536). Validate upfront.
    let total_cols = field_names.len() + 1; // +1 for identifier column
    if total_cols > u16::MAX as usize {
        return Err(IaError::Config(format!(
            "too many columns for XLSX format: {total_cols} (max {})",
            u16::MAX
        )));
    }

    let mut workbook = Workbook::new();
    let worksheet = workbook.add_worksheet();

    // Header row
    worksheet
        .write_string(0, 0, "identifier")
        .map_err(std::io::Error::other)?;
    for (col, name) in field_names.iter().enumerate() {
        let col_idx = u16::try_from(col + 1).map_err(std::io::Error::other)?;
        worksheet
            .write_string(0, col_idx, name)
            .map_err(std::io::Error::other)?;
    }

    // Data rows
    for (row_idx, (identifier, fields)) in records.iter().enumerate() {
        let row = u32::try_from(row_idx + 1).map_err(std::io::Error::other)?;
        worksheet
            .write_string(row, 0, identifier)
            .map_err(std::io::Error::other)?;
        for (col_idx, name) in field_names.iter().enumerate() {
            let col = u16::try_from(col_idx + 1).map_err(std::io::Error::other)?;
            let value = fields.get(name).cloned().unwrap_or_default();
            worksheet
                .write_string(row, col, &value)
                .map_err(std::io::Error::other)?;
        }
    }

    workbook.save(path).map_err(std::io::Error::other)?;

    Ok(())
}

fn write_jsonl_file(path: &Path, records: &[SpreadsheetRecord]) -> Result<()> {
    let mut file = std::fs::File::create(path)?;

    for (identifier, fields) in records {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "identifier".to_string(),
            serde_json::Value::String(identifier.clone()),
        );
        for (key, value) in fields {
            obj.insert(key.clone(), serde_json::Value::String(value.clone()));
        }
        let line = serde_json::to_string(&serde_json::Value::Object(obj))?;
        writeln!(file, "{line}")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_identifier_column_is_invalid_argument() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("noid.csv");
        std::fs::write(&path, "title,creator\nfoo,bar\n").unwrap();

        let err = read_spreadsheet(&path).expect_err("missing identifier column must error");
        assert!(
            matches!(err, IaError::InvalidArgument(_)),
            "expected InvalidArgument, got: {err:?}"
        );
    }

    #[test]
    fn read_csv() {
        let csv =
            "identifier,title,date\nnasa,NASA Images,2024-01-01\nmars,Mars Rover,2024-06-01\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.csv");
        std::fs::write(&path, csv).unwrap();

        let records = read_spreadsheet(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].0, "nasa");
        assert_eq!(records[0].1.get("title").unwrap(), "NASA Images");
        assert_eq!(records[1].0, "mars");
    }

    #[test]
    fn read_csv_with_bom() {
        let csv = "\u{FEFF}identifier,title\nnasa,NASA\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bom.csv");
        std::fs::write(&path, csv).unwrap();

        let records = read_spreadsheet(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, "nasa");
    }

    #[test]
    fn read_csv_skips_empty_identifier() {
        let csv = "identifier,title\nnasa,NASA\n,Empty\n\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.csv");
        std::fs::write(&path, csv).unwrap();

        let records = read_spreadsheet(&path).unwrap();
        assert_eq!(records.len(), 1);
    }

    #[test]
    fn read_csv_skips_empty_values() {
        let csv = "identifier,title,date\nnasa,NASA,\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.csv");
        std::fs::write(&path, csv).unwrap();

        let records = read_spreadsheet(&path).unwrap();
        assert!(records[0].1.get("date").is_none()); // empty → skipped
    }

    #[test]
    fn read_tsv() {
        let tsv = "identifier\ttitle\nnasa\tNASA Images\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.tsv");
        std::fs::write(&path, tsv).unwrap();

        let records = read_spreadsheet(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].1.get("title").unwrap(), "NASA Images");
    }

    #[test]
    fn read_jsonl() {
        let jsonl = r#"{"identifier":"nasa","title":"NASA","date":"2024"}
{"identifier":"mars","title":"Mars"}
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        std::fs::write(&path, jsonl).unwrap();

        let records = read_spreadsheet(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].0, "nasa");
        assert_eq!(records[0].1.get("title").unwrap(), "NASA");
    }

    /// Each record comes with its row as a spreadsheet program shows it
    /// (header row 1); rows skipped for a blank identifier and blank lines
    /// still count.
    #[test]
    fn read_spreadsheet_rows_counts_skipped_rows_and_blank_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rows.csv");
        std::fs::write(&path, "identifier,title\nnasa,NASA\n,Empty\n\nmars,Mars\n").unwrap();
        let rows: Vec<(usize, String)> = read_spreadsheet_rows(&path)
            .unwrap()
            .into_iter()
            .map(|(row, (id, _))| (row, id))
            .collect();
        assert_eq!(rows, [(2, "nasa".to_string()), (5, "mars".to_string())]);
    }

    /// A quoted cell spanning lines is one row, in a CRLF file too.
    #[test]
    fn read_spreadsheet_rows_counts_a_multi_line_cell_as_one_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multi.csv");
        std::fs::write(
            &path,
            "identifier,description\r\nalpha,\"line one\r\nline two\nline three\"\r\n\r\nbeta,x\r\n",
        )
        .unwrap();
        let rows: Vec<(usize, String)> = read_spreadsheet_rows(&path)
            .unwrap()
            .into_iter()
            .map(|(row, (id, _))| (row, id))
            .collect();
        assert_eq!(rows, [(2, "alpha".to_string()), (4, "beta".to_string())]);
    }

    /// Blank lines, CRLF endings, a byte-order mark and a quoted cell with
    /// two line breaks together: each record keeps the row a spreadsheet
    /// program shows it on.
    #[test]
    fn read_spreadsheet_rows_combines_blank_lines_crlf_and_multi_line_cells() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.csv");
        std::fs::write(
            &path,
            "\u{FEFF}identifier,description\r\n\
             a,x\r\n\
             \r\n\
             \r\n\
             b,\"one\r\ntwo\nthree\"\r\n\
             ,skipped\r\n\
             \n\
             c,\"four\nfive\"\n\
             d,y\r\n",
        )
        .unwrap();
        let rows: Vec<(usize, String)> = read_spreadsheet_rows(&path)
            .unwrap()
            .into_iter()
            .map(|(row, (id, _))| (row, id))
            .collect();
        assert_eq!(
            rows,
            [
                (2, "a".to_string()),
                (5, "b".to_string()),
                (8, "c".to_string()),
                (9, "d".to_string()),
            ]
        );
    }

    /// Numbering the rows looks at each byte of the file a bounded number
    /// of times in all, not once per record: the work for a large file
    /// grows with its size, not its square. Counted, not timed.
    #[test]
    fn read_csv_numbers_rows_in_one_pass_over_the_file() {
        let rows = 20_000;
        let mut text = String::from("identifier,title\n");
        for i in 0..rows {
            text.push_str(&format!("item{i},Title {i}\n"));
            if i % 1000 == 0 {
                text.push('\n');
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "big.csv", &text);
        newline_scan::take();
        let records = read_spreadsheet_rows(&path).unwrap();
        let scanned = newline_scan::take();
        assert_eq!(records.len(), rows);
        assert_eq!(records[0].0, 2);
        // 20 000 records plus the 20 blank lines, header on row 1.
        assert_eq!(records[rows - 1].0, rows + 20 + 1);
        // Every byte before the last record is examined, and none twice:
        // a count that skips the tally reads 0, a quadratic one billions.
        let last_record = "item19999,Title 19999\n".len();
        assert!(
            (text.len() - last_record..=text.len()).contains(&scanned),
            "numbering {rows} rows examined {scanned} bytes of a {}-byte file; \
             expected each byte before the last record once",
            text.len()
        );
    }

    /// In JSONL the row is the line.
    #[test]
    fn read_spreadsheet_rows_numbers_jsonl_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rows.jsonl");
        std::fs::write(&path, "{\"identifier\":\"a\"}\n\n{\"identifier\":\"b\"}\n").unwrap();
        let rows: Vec<(usize, String)> = read_spreadsheet_rows(&path)
            .unwrap()
            .into_iter()
            .map(|(row, (id, _))| (row, id))
            .collect();
        assert_eq!(rows, [(1, "a".to_string()), (3, "b".to_string())]);
    }

    #[test]
    fn read_jsonl_skips_empty_lines() {
        let jsonl = "{\"identifier\":\"nasa\",\"title\":\"NASA\"}\n\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        std::fs::write(&path, jsonl).unwrap();

        let records = read_spreadsheet(&path).unwrap();
        assert_eq!(records.len(), 1);
    }

    #[test]
    fn unknown_extension_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.xyz");
        std::fs::write(&path, "data").unwrap();
        assert!(read_spreadsheet(&path).is_err());
    }

    #[test]
    fn write_and_read_csv() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.csv");
        let records = vec![
            ("nasa".to_string(), {
                let mut m = HashMap::new();
                m.insert("title".to_string(), "NASA Images".to_string());
                m.insert("date".to_string(), "2024-01-01".to_string());
                m
            }),
            ("mars".to_string(), {
                let mut m = HashMap::new();
                m.insert("title".to_string(), "Mars Rover".to_string());
                m
            }),
        ];

        write_spreadsheet(&path, &records).unwrap();
        let read_back = read_spreadsheet(&path).unwrap();
        assert_eq!(read_back.len(), 2);
        assert_eq!(read_back[0].0, "nasa");
        assert_eq!(read_back[0].1.get("title").unwrap(), "NASA Images");
        assert_eq!(read_back[1].0, "mars");
        assert_eq!(read_back[1].1.get("title").unwrap(), "Mars Rover");
    }

    #[test]
    fn write_and_read_tsv() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.tsv");
        let records = vec![("item1".to_string(), {
            let mut m = HashMap::new();
            m.insert("title".to_string(), "Test".to_string());
            m
        })];

        write_spreadsheet(&path, &records).unwrap();
        let read_back = read_spreadsheet(&path).unwrap();
        assert_eq!(read_back.len(), 1);
        assert_eq!(read_back[0].1.get("title").unwrap(), "Test");
    }

    #[test]
    fn write_and_read_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.jsonl");
        let records = vec![("nasa".to_string(), {
            let mut m = HashMap::new();
            m.insert("title".to_string(), "NASA".to_string());
            m
        })];

        write_spreadsheet(&path, &records).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let line: serde_json::Value = serde_json::from_str(content.trim()).unwrap();
        assert_eq!(line["identifier"], "nasa");
        assert_eq!(line["title"], "NASA");
    }

    #[test]
    fn write_and_read_xlsx() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.xlsx");
        let records = vec![("nasa".to_string(), {
            let mut m = HashMap::new();
            m.insert("title".to_string(), "NASA".to_string());
            m
        })];

        write_spreadsheet(&path, &records).unwrap();
        let read_back = read_spreadsheet(&path).unwrap();
        assert_eq!(read_back.len(), 1);
        assert_eq!(read_back[0].0, "nasa");
    }

    #[test]
    fn write_csv_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("round.csv");
        let original = vec![
            ("a".to_string(), {
                let mut m = HashMap::new();
                m.insert("x".to_string(), "1".to_string());
                m.insert("y".to_string(), "2".to_string());
                m
            }),
            ("b".to_string(), {
                let mut m = HashMap::new();
                m.insert("x".to_string(), "3".to_string());
                m
            }),
        ];

        write_spreadsheet(&path, &original).unwrap();
        let read_back = read_spreadsheet(&path).unwrap();

        assert_eq!(read_back.len(), 2);
        assert_eq!(read_back[0].0, "a");
        assert_eq!(read_back[0].1.get("x").unwrap(), "1");
        assert_eq!(read_back[0].1.get("y").unwrap(), "2");
        assert_eq!(read_back[1].0, "b");
        assert_eq!(read_back[1].1.get("x").unwrap(), "3");
        assert!(read_back[1].1.get("y").is_none());
    }

    #[test]
    fn write_ods_gives_read_only_hint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.ods");
        let records = vec![];
        let err = write_spreadsheet(&path, &records).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("import reads .ods"),
            "error should hint that ODS is read-only: {msg}"
        );
    }

    #[test]
    fn write_unknown_format_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.parquet");
        let records = vec![];
        let err = write_spreadsheet(&path, &records).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("unsupported export format"),
            "error should say unsupported: {msg}"
        );
    }

    // -- merge_indexed_columns tests --

    #[test]
    fn merge_indexed_columns_combines_into_array() {
        let fields: HashMap<String, String> = [
            ("title".into(), "Apollo 11".into()),
            ("subject[0]".into(), "science".into()),
            ("subject[1]".into(), "nasa".into()),
            ("description".into(), "Moon landing".into()),
        ]
        .into_iter()
        .collect();
        let merged = merge_indexed_columns(&fields);
        // 3 entries: title, description, and subject (merged)
        assert_eq!(merged.len(), 3);
        // Find each by field name since HashMap order is non-deterministic
        let subject = merged.iter().find(|(k, _)| k == "subject").unwrap();
        assert_eq!(subject.1, serde_json::json!(["science", "nasa"]));
        let title = merged.iter().find(|(k, _)| k == "title").unwrap();
        assert_eq!(title.1, serde_json::json!("Apollo 11"));
        let desc = merged.iter().find(|(k, _)| k == "description").unwrap();
        assert_eq!(desc.1, serde_json::json!("Moon landing"));
    }

    #[test]
    fn merge_indexed_columns_sorts_by_index() {
        let fields: HashMap<String, String> = [
            ("subject[2]".into(), "history".into()),
            ("subject[0]".into(), "science".into()),
            ("subject[1]".into(), "nasa".into()),
        ]
        .into_iter()
        .collect();
        let merged = merge_indexed_columns(&fields);
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0],
            (
                "subject".into(),
                serde_json::json!(["science", "nasa", "history"])
            )
        );
    }

    #[test]
    fn merge_indexed_columns_preserves_prefixed_columns() {
        let fields: HashMap<String, String> = [
            ("append:subject".into(), "new-tag".into()),
            ("title".into(), "Test".into()),
        ]
        .into_iter()
        .collect();
        let merged = merge_indexed_columns(&fields);
        assert_eq!(merged.len(), 2);
        assert!(merged
            .iter()
            .any(|(k, v)| k == "append:subject" && v == &serde_json::json!("new-tag")));
        assert!(merged
            .iter()
            .any(|(k, v)| k == "title" && v == &serde_json::json!("Test")));
    }

    #[test]
    fn merge_indexed_columns_single_index_becomes_scalar() {
        // Single indexed column treated as bare field (matches export behavior)
        let fields: HashMap<String, String> = [("subject[0]".into(), "science".into())]
            .into_iter()
            .collect();
        let merged = merge_indexed_columns(&fields);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0], ("subject".into(), serde_json::json!("science")));
    }

    #[test]
    fn merge_indexed_columns_remove_tag_filters_entries() {
        let fields: HashMap<String, String> = [
            ("subject[0]".into(), "science".into()),
            ("subject[1]".into(), "REMOVE_TAG".into()),
            ("subject[2]".into(), "nasa".into()),
        ]
        .into_iter()
        .collect();
        let merged = merge_indexed_columns(&fields);
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0],
            ("subject".into(), serde_json::json!(["science", "nasa"]))
        );
    }

    #[test]
    fn merge_indexed_columns_all_remove_tag_deletes_field() {
        let fields: HashMap<String, String> = [
            ("subject[0]".into(), "REMOVE_TAG".into()),
            ("subject[1]".into(), "REMOVE_TAG".into()),
        ]
        .into_iter()
        .collect();
        let merged = merge_indexed_columns(&fields);
        assert_eq!(merged.len(), 1);
        // Emits REMOVE_TAG sentinel so MetadataOp::Set removes the field
        assert_eq!(
            merged[0],
            ("subject".into(), serde_json::json!("REMOVE_TAG"))
        );
    }

    // -- read_identifiers_from_file tests --

    #[test]
    fn read_identifiers_from_csv() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("items.csv");
        std::fs::write(&path, "identifier,title\nnasa,NASA\nmars,Mars\n").unwrap();

        let ids = read_identifiers_from_file(&path).unwrap();
        assert_eq!(ids, vec!["nasa", "mars"]);
    }

    #[test]
    fn read_identifiers_from_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("items.jsonl");
        std::fs::write(
            &path,
            "{\"identifier\":\"nasa\"}\n{\"identifier\":\"mars\"}\n",
        )
        .unwrap();

        let ids = read_identifiers_from_file(&path).unwrap();
        assert_eq!(ids, vec!["nasa", "mars"]);
    }

    #[test]
    fn read_identifiers_from_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ids.txt");
        std::fs::write(&path, "nasa\nmars\n# comment\n\napollo\n").unwrap();

        let ids = read_identifiers_from_file(&path).unwrap();
        assert_eq!(ids, vec!["nasa", "mars", "apollo"]);
    }

    #[test]
    fn read_identifiers_from_extensionless_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("myids");
        std::fs::write(&path, "nasa\nmars\n").unwrap();

        let ids = read_identifiers_from_file(&path).unwrap();
        assert_eq!(ids, vec!["nasa", "mars"]);
    }

    #[test]
    fn read_identifiers_from_tsv() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("items.tsv");
        std::fs::write(&path, "identifier\ttitle\nnasa\tNASA\n").unwrap();

        let ids = read_identifiers_from_file(&path).unwrap();
        assert_eq!(ids, vec!["nasa"]);
    }

    #[test]
    fn read_identifiers_file_not_found() {
        let path = std::path::Path::new("/nonexistent/file.csv");
        assert!(read_identifiers_from_file(path).is_err());
    }

    #[test]
    fn read_identifiers_deduplicates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dupes.txt");
        std::fs::write(&path, "nasa\nmars\nnasa\n").unwrap();

        let ids = read_identifiers_from_file(&path).unwrap();
        assert_eq!(ids, vec!["nasa", "mars"]);
    }

    // -- value types, identifier key and repeated headers (#154) --

    fn file(dir: &tempfile::TempDir, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    /// The reader's error for `content`, which must be InvalidArgument.
    fn refusal(name: &str, content: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let err = read_spreadsheet(&file(&dir, name, content)).expect_err("must be refused");
        assert!(
            matches!(err, IaError::InvalidArgument(_)),
            "expected InvalidArgument, got: {err:?}"
        );
        err.to_string()
    }

    fn read(name: &str, content: &str) -> Vec<SpreadsheetRecord> {
        let dir = tempfile::tempdir().unwrap();
        read_spreadsheet(&file(&dir, name, content)).unwrap()
    }

    #[test]
    fn jsonl_null_is_no_value() {
        let records = read(
            "a.jsonl",
            r#"{"identifier":"a","collection":null,"title":"T"}"#,
        );
        assert_eq!(records.len(), 1);
        assert!(!records[0].1.contains_key("collection"), "{records:?}");
        assert_eq!(records[0].1.get("title").unwrap(), "T");
    }

    #[test]
    fn jsonl_string_array_gives_indexed_values() {
        let records = read("a.jsonl", r#"{"identifier":"a","Subject":["x"," y "]}"#);
        let fields = &records[0].1;
        assert_eq!(fields.get("subject[0]").unwrap(), "x");
        assert_eq!(fields.get("subject[1]").unwrap(), "y");
        assert!(!fields.contains_key("subject"), "{fields:?}");
    }

    #[test]
    fn jsonl_strings_are_trimmed_and_blank_is_no_value() {
        let records = read(
            "a.jsonl",
            r#"{"identifier":" a ","title":" T ","date":"  "}"#,
        );
        assert_eq!(records[0].0, "a");
        assert_eq!(records[0].1.get("title").unwrap(), "T");
        assert!(!records[0].1.contains_key("date"));
    }

    #[test]
    fn jsonl_numbers_and_booleans_are_sent_as_written() {
        let records = read(
            "a.jsonl",
            r#"{"identifier":"a","year":1999,"price":1.50,"count":1e3,"priority":-5,"big":123456789012345678901234567890,"public":true,"draft":false,"subject[0]":7,"huge":1e400}"#,
        );
        let fields = &records[0].1;
        for (key, want) in [
            ("year", "1999"),
            ("price", "1.50"),
            ("count", "1e3"),
            ("priority", "-5"),
            ("big", "123456789012345678901234567890"),
            ("public", "true"),
            ("draft", "false"),
            ("subject[0]", "7"),
            ("huge", "1e400"),
        ] {
            assert_eq!(
                fields.get(key).map(String::as_str),
                Some(want),
                "{key}: {fields:?}"
            );
        }
    }

    #[test]
    fn jsonl_key_repeated_in_the_same_case_keeps_its_last_value() {
        let records = read("a.jsonl", r#"{"identifier":"a","x":"1","x":2}"#);
        assert_eq!(records[0].1.get("x").unwrap(), "2");
    }

    #[test]
    fn jsonl_out_of_range_number_as_identifier_is_refused() {
        let msg = refusal("a.jsonl", r#"{"identifier":1e400}"#);
        assert!(
            msg.contains("line 1: identifier must be a string (got a number)"),
            "{msg}"
        );
        assert!(!msg.contains("no identifier"), "{msg}");
    }

    #[test]
    fn jsonl_containers_holding_an_out_of_range_number_are_refused() {
        let deep = format!("{}\"x\"{}", "[".repeat(200), "]".repeat(200));
        let msg = refusal(
            "a.jsonl",
            &format!(
                "{{\"identifier\":\"a\",\"subject\":[\"x\",1e400]}}\n\
                 {{\"identifier\":\"b\",\"extra\":{{\"k\":1e400}}}}\n\
                 {{\"identifier\":\"c\",\"deep\":{deep}}}\n"
            ),
        );
        for want in [
            "line 1: subject must be",
            "(got an array that holds more than strings)",
            "line 2: extra must be",
            "(got an object)",
            "line 3: deep must be",
        ] {
            assert!(msg.contains(want), "missing {want:?} in: {msg}");
        }
    }

    #[test]
    fn jsonl_unpaired_surrogate_escape_is_refused() {
        let msg = refusal(
            "a.jsonl",
            "{\"identifier\":\"a\",\"title\":\"\\ud800\"}\n\
             {\"identifier\":\"b\",\"subject\":[\"x\",\"\\ud800\"]}\n\
             {\"identifier\":\"\\ud800\"}\n",
        );
        for want in [
            "line 1: title is not a valid string",
            "line 2: subject is not a valid string",
            "line 3: identifier is not a valid string",
        ] {
            assert!(msg.contains(want), "missing {want:?} in: {msg}");
        }
        assert!(!msg.contains("no identifier"), "{msg}");
    }

    #[test]
    fn jsonl_array_of_numbers_is_refused() {
        let msg = refusal("a.jsonl", r#"{"identifier":"a","subject":[1,2]}"#);
        assert!(
            msg.contains("line 1: subject must be a string, a number, a boolean, an array of strings, or null (got an array that holds more than strings)"),
            "{msg}"
        );
    }

    #[test]
    fn csv_repeated_indexed_header_gives_no_index_hint() {
        let msg = refusal("a.csv", "identifier,subject[0],subject[0]\na,x,y\n");
        assert!(
            msg.contains("header 'subject[0]' is given more than once"),
            "{msg}"
        );
        assert!(!msg.contains("subject[0][0]"), "{msg}");
    }

    #[test]
    fn jsonl_objects_and_mixed_arrays_are_refused_together() {
        let msg = refusal(
            "a.jsonl",
            "{\"identifier\":\"c\",\"extra\":{\"k\":\"v\"}}\n\
             {\"identifier\":\"d\",\"subject\":[\"x\",1]}\n\
             {\"identifier\":\"e\",\"subject[0]\":{}}\n",
        );
        for want in [
            "line 1: extra must be a string, a number, a boolean, an array of strings, or null (got an object)",
            "line 2: subject must be",
            "(got an array that holds more than strings)",
            "line 3: subject[0] must be a string, a number, a boolean, or null (got an object)",
        ] {
            assert!(msg.contains(want), "missing {want:?} in: {msg}");
        }
    }

    #[test]
    fn jsonl_array_under_an_indexed_key_is_refused() {
        let msg = refusal("a.jsonl", r#"{"identifier":"a","subject[0]":["x"]}"#);
        assert!(
            msg.contains(
                "line 1: subject[0] must be a string, a number, a boolean, or null (got an array)"
            ),
            "{msg}"
        );
    }

    #[test]
    fn jsonl_identifier_key_is_case_insensitive() {
        let records = read("a.jsonl", r#"{"Identifier":"a","title":"T"}"#);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, "a");
        assert!(!records[0].1.contains_key("identifier"));
    }

    #[test]
    fn jsonl_line_without_a_string_identifier_is_refused() {
        let msg = refusal(
            "a.jsonl",
            "{\"identifier\":7,\"title\":\"T\"}\n\
             {\"title\":\"no id\"}\n\
             {\"identifier\":\"  \"}\n\
             {\"identifier\":\"a\",\"IDENTIFIER\":\"b\"}\n\
             \n\
             [1,2]\n\
             {not json\n",
        );
        for want in [
            "line 1: identifier must be a string (got a number)",
            "line 2: no identifier",
            "line 3: no identifier",
            "line 4: identifier is given more than once",
            "line 6: not a JSON object",
            "line 7: not valid JSON",
        ] {
            assert!(msg.contains(want), "missing {want:?} in: {msg}");
        }
    }

    #[test]
    fn jsonl_key_given_twice_in_different_case_is_refused() {
        let msg = refusal("a.jsonl", r#"{"identifier":"a","title":"x","Title":"y"}"#);
        assert!(
            msg.contains("line 1: title is given more than once"),
            "{msg}"
        );
    }

    #[test]
    fn csv_repeated_header_is_refused() {
        let msg = refusal("a.csv", "identifier,title,Title \na,x,y\n");
        assert!(msg.contains("'title'"), "{msg}");
        assert!(msg.contains("more than once"), "{msg}");
        assert!(
            msg.contains("title[0]"),
            "should name the indexed form: {msg}"
        );
    }

    #[test]
    fn tsv_repeated_identifier_header_is_refused() {
        let msg = refusal("a.tsv", "identifier\tIdentifier\na\tb\n");
        assert!(msg.contains("'identifier'"), "{msg}");
    }

    #[test]
    fn csv_blank_headers_are_not_compared() {
        let records = read("a.csv", "identifier,title,,\na,T,,\n");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].1.get("title").unwrap(), "T");
    }

    #[test]
    fn xlsx_repeated_header_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.xlsx");
        let mut workbook = rust_xlsxwriter::Workbook::new();
        let sheet = workbook.add_worksheet();
        for (col, text) in ["identifier", "subject", "SUBJECT"].iter().enumerate() {
            sheet.write_string(0, col as u16, *text).unwrap();
            sheet.write_string(1, col as u16, "v").unwrap();
        }
        workbook.save(&path).unwrap();

        let err = read_spreadsheet(&path).expect_err("must be refused");
        assert!(matches!(err, IaError::InvalidArgument(_)), "{err:?}");
        assert!(err.to_string().contains("'subject'"), "{err}");
    }

    #[test]
    fn identifiers_from_jsonl_ignore_other_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(
            &dir,
            "ids.jsonl",
            "{\"Identifier\":\"a\",\"downloads\":12}\n{\"identifier\":\"b\",\"x\":true}\n",
        );
        assert_eq!(read_identifiers_from_file(&path).unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn identifiers_from_jsonl_still_need_an_identifier() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "ids.jsonl", "{\"identifier\":3}\n");
        let err = read_identifiers_from_file(&path).expect_err("must be refused");
        assert!(
            err.to_string()
                .contains("line 1: identifier must be a string"),
            "{err}"
        );
    }

    #[test]
    fn jsonl_identifier_array_is_called_an_array() {
        let msg = refusal("a.jsonl", r#"{"identifier":["a"]}"#);
        assert!(
            msg.contains("line 1: identifier must be a string (got an array)"),
            "{msg}"
        );
    }

    #[test]
    fn identifiers_from_csv_refuse_a_repeated_identifier_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "ids.csv", "identifier,Identifier\na,b\n");
        let err = read_identifiers_from_file(&path).expect_err("must be refused");
        assert!(err.to_string().contains("'identifier'"), "{err}");
    }

    #[test]
    fn exported_read_keeps_the_case_of_headers() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(
            &dir,
            "out.csv",
            "Identifier,Title,title\na,Upper,lower\nb,B,\n",
        );
        let records = read_exported_spreadsheet(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].0, "a");
        assert_eq!(records[0].1.get("Title").unwrap(), "Upper");
        assert_eq!(records[0].1.get("title").unwrap(), "lower");
        assert_eq!(records[1].1.get("Title").unwrap(), "B");
        assert!(!records[1].1.contains_key("title"));
    }

    #[test]
    fn exported_read_refuses_a_header_repeated_in_the_same_case() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "out.csv", "identifier,Title,Title\na,x,y\n");
        let err = read_exported_spreadsheet(&path).expect_err("must be refused");
        assert!(matches!(err, IaError::InvalidArgument(_)), "{err:?}");
        assert!(
            err.to_string()
                .contains("header 'Title' is given more than once"),
            "{err}"
        );
    }

    #[test]
    fn exported_read_keeps_the_case_of_jsonl_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(
            &dir,
            "out.jsonl",
            r#"{"IDENTIFIER":"a","Title":"Upper","title":"lower"}"#,
        );
        let records = read_exported_spreadsheet(&path).unwrap();
        assert_eq!(records[0].0, "a");
        assert_eq!(records[0].1.get("Title").unwrap(), "Upper");
        assert_eq!(records[0].1.get("title").unwrap(), "lower");
        assert_eq!(records[0].1.len(), 2);
    }

    #[test]
    fn identifiers_from_csv_ignore_repeated_other_headers() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "ids.csv", "identifier,title,title\na,x,y\n");
        assert_eq!(read_identifiers_from_file(&path).unwrap(), vec!["a"]);
    }

    // -- date and number cells in workbooks (#246) --

    /// An .xlsx with a header row and one data row of `cells`, each a
    /// number written with the given number format ("" for none).
    fn xlsx_with_numbers(
        dir: &tempfile::TempDir,
        cells: &[(&str, f64, &str)],
    ) -> std::path::PathBuf {
        let path = dir.path().join("dates.xlsx");
        let mut workbook = rust_xlsxwriter::Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.write_string(0, 0, "identifier").unwrap();
        sheet.write_string(1, 0, "item-1").unwrap();
        for (i, (header, value, format)) in cells.iter().enumerate() {
            let col = u16::try_from(i + 1).unwrap();
            sheet.write_string(0, col, *header).unwrap();
            if format.is_empty() {
                sheet.write_number(1, col, *value).unwrap();
            } else {
                let format = rust_xlsxwriter::Format::new().set_num_format(*format);
                sheet
                    .write_number_with_format(1, col, *value, &format)
                    .unwrap();
            }
        }
        workbook.save(&path).unwrap();
        path
    }

    #[test]
    fn xlsx_date_cells_read_as_dates() {
        let dir = tempfile::tempdir().unwrap();
        let path = xlsx_with_numbers(
            &dir,
            &[
                // 1985-05-01 is serial 31168 in the 1900 date system.
                ("date", 31168.0, "yyyy-mm-dd"),
                ("shown_us_style", 31168.0, "m/d/yy"),
                ("midnight", 31168.0, "yyyy-mm-dd hh:mm:ss"),
                ("afternoon", 31168.5625, "yyyy-mm-dd hh:mm"),
                ("time_only", 0.5625, "hh:mm"),
            ],
        );
        let records = read_spreadsheet(&path).unwrap();
        let fields = &records[0].1;
        assert_eq!(fields["date"], "1985-05-01");
        assert_eq!(fields["shown_us_style"], "1985-05-01");
        assert_eq!(fields["midnight"], "1985-05-01");
        assert_eq!(fields["afternoon"], "1985-05-01 13:30:00");
        assert_eq!(fields["time_only"], "13:30:00");
    }

    #[test]
    fn xlsx_whole_numbers_read_without_a_decimal_point() {
        let dir = tempfile::tempdir().unwrap();
        let path = xlsx_with_numbers(
            &dir,
            &[
                ("year", 1985.0, ""),
                ("count", 12.0, "0.00"),
                ("ratio", 1.5, ""),
            ],
        );
        let records = read_spreadsheet(&path).unwrap();
        let fields = &records[0].1;
        assert_eq!(fields["year"], "1985");
        assert_eq!(fields["count"], "12");
        assert_eq!(fields["ratio"], "1.5");
    }

    #[test]
    fn iso_date_text_from_ods_reads_as_a_date() {
        assert_eq!(iso_date_text("1985-05-01"), "1985-05-01");
        assert_eq!(iso_date_text("1985-05-01T00:00:00"), "1985-05-01");
        assert_eq!(iso_date_text("1985-05-01T00:00:00.000"), "1985-05-01");
        assert_eq!(iso_date_text("1985-05-01T13:30:00"), "1985-05-01 13:30:00");
        assert_eq!(
            iso_date_text("1985-05-01T13:30:00.250"),
            "1985-05-01 13:30:00"
        );
    }

    // -- CSV as spreadsheet programs save it (#248, #249) --

    fn read_bytes(name: &str, bytes: &[u8]) -> Result<Vec<SpreadsheetRecord>> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        read_spreadsheet(&path)
    }

    #[test]
    fn semicolon_separated_csv_is_read_with_semicolons() {
        let records = read(
            "a.csv",
            "identifier;file;title\nitem-1;a.pdf;Hello, world\nitem-2;b.pdf;\"x;y\"\n",
        );
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].0, "item-1");
        assert_eq!(records[0].1["file"], "a.pdf");
        assert_eq!(records[0].1["title"], "Hello, world");
        assert_eq!(records[1].1["title"], "x;y");
    }

    #[test]
    fn semicolon_separated_csv_with_a_byte_order_mark_is_read() {
        let records = read("a.csv", "\u{feff}identifier;title\r\nitem-1;T\r\n");
        assert_eq!(records[0].0, "item-1");
        assert_eq!(records[0].1["title"], "T");
    }

    #[test]
    fn comma_separated_csv_with_semicolons_in_cells_keeps_its_meaning() {
        let records = read("a.csv", "identifier,title\nitem-1,a;b\nitem-2;x,c\n");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].1["title"], "a;b");
        assert_eq!(records[1].0, "item-2;x");
    }

    #[test]
    fn comma_header_with_a_semicolon_in_a_quoted_name_stays_comma_separated() {
        let records = read("a.csv", "identifier,\"a;b\"\nitem-1,v\n");
        assert_eq!(records[0].1["a;b"], "v");
    }

    #[test]
    fn semicolon_separated_identifiers_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "ids.csv", "identifier;title\na;x\nb;y\n");
        assert_eq!(read_identifiers_from_file(&path).unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn tsv_is_never_read_with_semicolons() {
        let err = refusal("a.tsv", "identifier;title\nitem-1;T\n");
        assert!(err.contains("'identifier' column"), "{err}");
    }

    #[test]
    fn csv_in_a_legacy_encoding_is_refused_with_advice() {
        // Excel's plain "CSV (Comma delimited)" on Windows: é is 0xE9.
        let err = read_bytes("batch.csv", b"identifier,title\nitem-1,Caf\xe9\n")
            .expect_err("must be refused");
        assert!(matches!(err, IaError::InvalidArgument(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("batch.csv is not saved as UTF-8"), "{text}");
        assert!(text.contains("line 2"), "{text}");
        assert!(text.contains("CSV UTF-8"), "{text}");
        assert!(text.contains(".xlsx"), "{text}");
    }

    #[test]
    fn csv_in_utf16_is_refused_with_advice() {
        // Excel's "Unicode Text": UTF-16 little-endian with a byte-order mark.
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "identifier\ttitle\r\nitem-1\tT\r\n".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        for name in ["batch.csv", "batch.tsv"] {
            let err = read_bytes(name, &bytes).expect_err("must be refused");
            assert!(matches!(err, IaError::InvalidArgument(_)), "{err:?}");
            let text = err.to_string();
            assert!(text.contains("UTF-16"), "{text}");
            assert!(text.contains("CSV UTF-8"), "{text}");
        }
    }

    // -- values in columns with no name (#250) --

    #[test]
    fn csv_value_under_a_blank_header_is_refused_naming_the_column_and_row() {
        let err = refusal(
            "a.csv",
            "identifier,title,,x\nitem-1,T,,v\nitem-2,T,oops,v\n",
        );
        assert!(err.contains("column 3 (C)"), "{err}");
        assert!(err.contains("row 3"), "{err}");
    }

    #[test]
    fn csv_value_past_the_end_of_the_header_row_is_refused() {
        let err = refusal("a.csv", "identifier,title\nitem-1,T,extra\n");
        assert!(err.contains("column 3 (C)"), "{err}");
        assert!(err.contains("row 2"), "{err}");
    }

    #[test]
    fn csv_blank_cells_past_the_end_of_the_header_row_are_fine() {
        let records = read("a.csv", "identifier,title\nitem-1,T,,\n");
        assert_eq!(records[0].1.len(), 1);
    }

    #[test]
    fn xlsx_value_under_a_blank_header_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.xlsx");
        let mut workbook = rust_xlsxwriter::Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.write_string(0, 0, "identifier").unwrap();
        sheet.write_string(0, 1, "title").unwrap();
        sheet.write_string(0, 3, "creator").unwrap();
        sheet.write_string(1, 0, "item-1").unwrap();
        sheet.write_string(1, 2, "stray").unwrap();
        workbook.save(&path).unwrap();

        let err = read_spreadsheet(&path).expect_err("must be refused");
        assert!(matches!(err, IaError::InvalidArgument(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("column 3 (C)"), "{text}");
        assert!(text.contains("row 2"), "{text}");
    }

    #[test]
    fn identifiers_ignore_values_under_a_blank_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "ids.csv", "identifier,,\na,x,y\n");
        assert_eq!(read_identifiers_from_file(&path).unwrap(), vec!["a"]);
    }

    #[test]
    fn column_letters_count_like_a_spreadsheet() {
        assert_eq!(column_letters(1), "A");
        assert_eq!(column_letters(26), "Z");
        assert_eq!(column_letters(27), "AA");
        assert_eq!(column_letters(52), "AZ");
        assert_eq!(column_letters(703), "AAA");
    }

    // -- .xls and .ods read like .csv --

    /// A fixture from `ia-core/tests/fixtures`, written by
    /// `make_spreadsheet_fixtures.py` there.
    fn fixture(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    #[test]
    fn xls_and_ods_of_the_guide_sheet_read_like_the_csv() {
        let csv = read_spreadsheet_rows(&fixture("bulk-upload-example.csv")).unwrap();
        assert_eq!(csv.len(), 3);
        assert_eq!(csv[0].1 .1["date"], "1920");
        assert_eq!(csv[2].1 .1["date"], "1985-05-01");
        for name in ["bulk-upload-example.xls", "bulk-upload-example.ods"] {
            let records = read_spreadsheet_rows(&fixture(name)).unwrap();
            assert_eq!(records, csv, "{name} must read as the .csv does");
        }
    }

    // -- review fixes: row numbers, times, durations, 1904 --

    #[test]
    fn csv_row_numbers_count_blank_lines_and_not_line_breaks_in_cells() {
        let err = refusal("a.csv", "identifier,title\n\nitem-1,T,extra\n");
        assert!(err.contains("row 3"), "{err}");
        let err = refusal(
            "a.csv",
            "identifier,title\nitem-1,\"two\nlines\"\nitem-2,T,extra\n",
        );
        assert!(err.contains("row 3"), "{err}");
    }

    #[test]
    fn time_and_duration_cells_read_as_hours_minutes_seconds() {
        use calamine::{
            Data, ExcelDateTime,
            ExcelDateTimeType::{DateTime, TimeDelta},
        };
        let time = Data::DateTime(ExcelDateTime::new(0.5625, DateTime, false));
        assert_eq!(cell_text(&time), "13:30:00");
        let duration = Data::DateTime(ExcelDateTime::new(1.5, TimeDelta, false));
        assert_eq!(cell_text(&duration), "36:00:00");
        assert_eq!(
            cell_text(&Data::DurationIso("PT13H30M00S".into())),
            "13:30:00"
        );
        assert_eq!(
            cell_text(&Data::DurationIso("PT1H2M3.5S".into())),
            "01:02:03"
        );
        assert_eq!(cell_text(&Data::DurationIso("P1D".into())), "P1D");
    }

    #[test]
    fn a_1904_workbook_reads_times_and_dates_like_a_1900_one() {
        use calamine::{Data, ExcelDateTime, ExcelDateTimeType::DateTime};
        let time = Data::DateTime(ExcelDateTime::new(0.5625, DateTime, true));
        assert_eq!(cell_text(&time), "13:30:00");
        let date = Data::DateTime(ExcelDateTime::new(29706.0, DateTime, true));
        assert_eq!(cell_text(&date), "1985-05-01");
    }

    #[test]
    fn unnamed_columns_are_left_out_by_the_ignoring_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(
            &dir,
            "a.csv",
            "identifier,cmd,,x\nitem-1,derive.php,stray,\n",
        );
        let records = read_spreadsheet_ignoring_unnamed_columns(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].1.len(), 1, "{:?}", records[0].1);
        assert_eq!(records[0].1["cmd"], "derive.php");
        let past_end = file(&dir, "b.csv", "identifier,cmd\nitem-1,derive.php,stray\n");
        assert_eq!(
            read_spreadsheet_ignoring_unnamed_columns(&past_end)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn unsupported_format_message_lists_xls() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_spreadsheet(&file(&dir, "a.txt", "x"))
            .unwrap_err()
            .to_string();
        assert!(err.contains(".xls,"), "{err}");
    }
}
