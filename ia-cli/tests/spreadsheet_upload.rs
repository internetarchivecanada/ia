//! Spreadsheet uploads as a beginner meets them: the template written in
//! the format its file name asks for, spreadsheets saved by Excel, Numbers,
//! LibreOffice or Google Sheets, and the dry run catching what the upload
//! would refuse. Every test is local: the config points at a host that
//! refuses connections, and dry runs pass `--no-collection-check`.

use assert_cmd::Command;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::{NamedTempFile, TempDir};

/// The binary with a config whose host refuses connections and no keys.
fn ia_cli(config: &NamedTempFile) -> Command {
    let mut cmd = assert_cmd::cargo_bin_cmd!("ia-cli");
    cmd.arg("--config-file")
        .arg(config.path())
        .env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY")
        .env(
            "IA_CACHE_DIR",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/ia-cache"),
        );
    cmd
}

fn config() -> NamedTempFile {
    let f = NamedTempFile::new().unwrap();
    fs::write(f.path(), "[general]\nhost = 127.0.0.1:1\n").unwrap();
    f
}

/// A folder with one file to make a template from.
fn scans() -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("letter-1.pdf"), "abc").unwrap();
    dir
}

/// Run `ia-cli upload template <scans> <args...>`; returns (success, stderr).
fn template(dir: &Path, args: &[&str]) -> (bool, String) {
    let cfg = config();
    let out = ia_cli(&cfg)
        .args(["upload", "template"])
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

// ─── Template format follows the -o extension (#247) ─────────────────────────

#[test]
fn template_to_an_xlsx_file_writes_a_workbook() {
    let scans = scans();
    let out = TempDir::new().unwrap();
    let path: PathBuf = out.path().join("batch.xlsx");
    let (ok, stderr) = template(scans.path(), &["-o", path_str(&path)]);
    assert!(ok, "{stderr}");

    let bytes = fs::read(&path).unwrap();
    assert!(bytes.starts_with(b"PK"), "not an xlsx (zip) file");
    let records = ia_core::spreadsheet::read_spreadsheet(&path).unwrap();
    assert_eq!(records.len(), 0, "the template's identifiers are empty");
}

#[test]
fn template_extension_is_matched_in_any_case() {
    let scans = scans();
    let out = TempDir::new().unwrap();
    let path = out.path().join("BATCH.XLSX");
    let (ok, stderr) = template(scans.path(), &["-o", path_str(&path)]);
    assert!(ok, "{stderr}");
    assert!(fs::read(&path).unwrap().starts_with(b"PK"));
}

#[test]
fn template_to_a_tsv_file_writes_tabs() {
    let scans = scans();
    let out = TempDir::new().unwrap();
    let path = out.path().join("batch.tsv");
    let (ok, stderr) = template(scans.path(), &["-o", path_str(&path)]);
    assert!(ok, "{stderr}");
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.starts_with("identifier\tfile\tREMOTE_NAME\t"),
        "{text}"
    );
}

#[test]
fn template_to_a_csv_file_still_writes_csv() {
    let scans = scans();
    let out = TempDir::new().unwrap();
    let path = out.path().join("batch.csv");
    let (ok, stderr) = template(scans.path(), &["-o", path_str(&path)]);
    assert!(ok, "{stderr}");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("identifier,file,REMOTE_NAME,"), "{text}");
}

#[test]
fn template_refuses_an_extension_it_cannot_write_and_lists_the_ones_it_can() {
    let scans = scans();
    let out = TempDir::new().unwrap();
    for name in ["batch.ods", "batch.txt", "batch"] {
        let path = out.path().join(name);
        let (ok, stderr) = template(scans.path(), &["-o", path_str(&path)]);
        assert!(!ok, "{name}: must fail");
        assert!(
            stderr.contains(".csv") && stderr.contains(".tsv") && stderr.contains(".xlsx"),
            "{name}: {stderr}"
        );
        assert!(!path.exists(), "{name}: nothing must be written");
    }
}

#[test]
fn template_refuses_a_format_that_disagrees_with_the_extension() {
    let scans = scans();
    let out = TempDir::new().unwrap();
    let path = out.path().join("batch.xlsx");
    let (ok, stderr) = template(scans.path(), &["-o", path_str(&path), "--format", "csv"]);
    assert!(!ok, "must fail");
    assert!(
        stderr.contains("--format csv") && stderr.contains(".xlsx"),
        "{stderr}"
    );
    assert!(!path.exists());
}

#[test]
fn template_format_that_agrees_with_the_extension_is_accepted() {
    let scans = scans();
    let out = TempDir::new().unwrap();
    let path = out.path().join("batch.xlsx");
    let (ok, stderr) = template(scans.path(), &["-o", path_str(&path), "--format", "xlsx"]);
    assert!(ok, "{stderr}");
}

// ─── Column names the upload cannot send (#250) ──────────────────────────────

/// A folder with `letter-1.pdf` and a `batch.csv` whose header row is
/// `header` and whose one data row is `row`, where `{file}` stands for the
/// path of `letter-1.pdf`.
fn sheet(header: &str, row: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("letter-1.pdf");
    fs::write(&file, "abc").unwrap();
    let path = dir.path().join("batch.csv");
    let row = row.replace("{file}", path_str(&file));
    fs::write(&path, format!("{header}\n{row}\n")).unwrap();
    (dir, path)
}

/// `ia-cli upload --spreadsheet <sheet> --dry-run --no-collection-check`;
/// returns (success, stderr).
fn dry_run(sheet: &Path) -> (bool, String) {
    let cfg = config();
    let out = ia_cli(&cfg)
        .args(["upload", "--spreadsheet", path_str(sheet)])
        .args(["--dry-run", "--no-collection-check"])
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn dry_run_refuses_a_column_name_with_a_space() {
    let (_dir, path) = sheet(
        "identifier,file,mediatype,collection,Call Number",
        "acme-1,{file},texts,opensource,MS 12",
    );
    let (ok, stderr) = dry_run(&path);
    assert!(!ok, "must fail: {stderr}");
    assert!(stderr.contains("'call number'"), "{stderr}");
    assert!(stderr.contains("letters"), "{stderr}");
    assert!(!stderr.contains("Validation passed"), "{stderr}");
}

#[test]
fn dry_run_refuses_a_bad_indexed_column_by_its_field_name() {
    let (_dir, path) = sheet(
        "identifier,file,mediatype,collection,sub ject[0]",
        "acme-1,{file},texts,opensource,x",
    );
    let (ok, stderr) = dry_run(&path);
    assert!(!ok, "must fail: {stderr}");
    assert!(stderr.contains("'sub ject[0]'"), "{stderr}");
}

#[test]
fn dry_run_accepts_indexed_and_underscored_columns() {
    let (_dir, path) = sheet(
        "identifier,file,mediatype,collection,subject[0],subject[1],call_number,REMOTE_NAME",
        "acme-1,{file},texts,opensource,a,b,MS-12,renamed.pdf",
    );
    let (ok, stderr) = dry_run(&path);
    assert!(ok, "{stderr}");
    assert!(stderr.contains("call_number"), "{stderr}");
}

#[test]
fn dry_run_refuses_a_value_under_a_blank_header() {
    let (_dir, path) = sheet(
        "identifier,file,mediatype,collection,,title",
        "acme-1,{file},texts,opensource,stray,T",
    );
    let (ok, stderr) = dry_run(&path);
    assert!(!ok, "must fail: {stderr}");
    assert!(stderr.contains("column 5 (E)"), "{stderr}");
}

/// The real run refuses the column before sending any request, also for
/// an item that has no value in it.
#[tokio::test(flavor = "multi_thread")]
async fn upload_refuses_a_bad_column_name_before_any_request() {
    let server = wiremock::MockServer::start().await;
    let host = server.uri().replace("http://", "");
    let cfg = NamedTempFile::new().unwrap();
    fs::write(
        cfg.path(),
        format!(
            "[general]\nhost = {host}\nsecure = false\n\n[s3]\naccess = test-access\nsecret = test-secret\n"
        ),
    )
    .unwrap();
    let (_dir, path) = sheet(
        "identifier,file,mediatype,collection,Call Number",
        "acme-1,{file},texts,opensource,\nacme-2,{file},texts,opensource,MS 12",
    );

    let out = ia_cli(&cfg)
        .args([
            "--insecure",
            "-H",
            &host,
            "upload",
            "--spreadsheet",
            path_str(&path),
        ])
        .args(["--no-collection-check", "--no-verify", "--clobber"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "must fail: {stderr}");
    assert!(stderr.contains("'call number'"), "{stderr}");
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "no request may be sent"
    );
}

// ─── Two rows of one item with one remote name (#251) ────────────────────────

/// A folder with `a/scan.tif` and `b/scan.tif` and a `batch.csv` of
/// `rows` under the header `identifier,file,REMOTE_NAME,mediatype,collection`,
/// where `{a}` and `{b}` stand for the two files' paths.
fn two_scans(rows: &[&str]) -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    for sub in ["a", "b"] {
        fs::create_dir(dir.path().join(sub)).unwrap();
        fs::write(dir.path().join(sub).join("scan.tif"), sub).unwrap();
    }
    let a = dir.path().join("a").join("scan.tif");
    let b = dir.path().join("b").join("scan.tif");
    let mut text = String::from("identifier,file,REMOTE_NAME,mediatype,collection\n");
    for row in rows {
        text.push_str(
            &row.replace("{a}", path_str(&a))
                .replace("{b}", path_str(&b)),
        );
        text.push('\n');
    }
    let path = dir.path().join("batch.csv");
    fs::write(&path, text).unwrap();
    (dir, path)
}

#[test]
fn dry_run_refuses_two_files_of_one_item_with_one_name() {
    let (_dir, path) = two_scans(&[
        "acme-1,{a},,texts,opensource",
        "acme-2,{a},,texts,opensource",
        "acme-1,{b},,,",
    ]);
    let (ok, stderr) = dry_run(&path);
    assert!(!ok, "must fail: {stderr}");
    assert!(stderr.contains("acme-1: rows 2 and 4"), "{stderr}");
    assert!(stderr.contains("'scan.tif'"), "{stderr}");
    assert!(stderr.contains("REMOTE_NAME"), "{stderr}");
    assert!(!stderr.contains("acme-2"), "{stderr}");
}

#[test]
fn dry_run_accepts_one_name_in_two_items() {
    let (_dir, path) = two_scans(&[
        "acme-1,{a},,texts,opensource",
        "acme-2,{b},,texts,opensource",
    ]);
    let (ok, stderr) = dry_run(&path);
    assert!(ok, "{stderr}");
}

#[test]
fn dry_run_accepts_two_files_of_one_item_renamed_apart() {
    let (_dir, path) = two_scans(&["acme-1,{a},,texts,opensource", "acme-1,{b},scan-b.tif,,"]);
    let (ok, stderr) = dry_run(&path);
    assert!(ok, "{stderr}");
}

// ─── Review fixes ────────────────────────────────────────────────────────────

#[test]
fn dry_run_refuses_a_folder_row_whose_file_meets_another_rows_name() {
    let (dir, _) = two_scans(&[]);
    let a_folder = dir.path().join("a");
    let path = dir.path().join("batch.csv");
    fs::write(
        &path,
        format!(
            "identifier,file,REMOTE_NAME,mediatype,collection\n\
             acme-1,{},,texts,opensource\nacme-1,{},,,\n",
            path_str(&a_folder),
            path_str(&dir.path().join("b").join("scan.tif")),
        ),
    )
    .unwrap();
    let (ok, stderr) = dry_run(&path);
    assert!(!ok, "must fail: {stderr}");
    assert!(stderr.contains("acme-1: rows 2 and 3"), "{stderr}");
}

#[test]
fn dry_run_reports_a_missing_file_once_not_as_a_clash() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("batch.csv");
    fs::write(
        &path,
        "identifier,file,mediatype,collection\nacme-1,gone.pdf,texts,opensource\nacme-1,./gone.pdf,,\n",
    )
    .unwrap();
    let (ok, stderr) = dry_run(&path);
    assert!(!ok, "must fail: {stderr}");
    assert!(!stderr.contains("both upload"), "{stderr}");
}

#[test]
fn template_json_still_refuses_an_output_name_it_cannot_write() {
    let scans = scans();
    let out = TempDir::new().unwrap();
    let path = out.path().join("batch.txt");
    let (ok, stderr) = template(scans.path(), &["-o", path_str(&path), "--json"]);
    assert!(!ok, "must fail: {stderr}");
    assert!(stderr.contains(".xlsx"), "{stderr}");
}

#[test]
fn dry_run_refuses_one_folder_row_holding_two_files_of_one_name() {
    let (dir, _) = two_scans(&[]);
    let path = dir.path().join("batch.csv");
    fs::write(
        &path,
        format!(
            "identifier,file,REMOTE_NAME,mediatype,collection\nacme-1,{},,texts,opensource\n",
            path_str(dir.path())
        ),
    )
    .unwrap();
    let (ok, stderr) = dry_run(&path);
    assert!(!ok, "must fail: {stderr}");
    assert!(stderr.contains("acme-1: row 2 names a folder"), "{stderr}");
    assert!(stderr.contains("rows of their own"), "{stderr}");
    assert!(!stderr.contains("rows 2 and 2"), "{stderr}");
}

// ─── A rerun after --delete-after-upload (#261) ──────────────────────────────

/// A spreadsheet of two rows of one item, whose first file the first run
/// uploaded and deleted, and a joblog recording it when `logged`.
fn deleted_first_file(logged: bool) -> (TempDir, PathBuf, PathBuf) {
    let dir = TempDir::new().unwrap();
    let gone = dir.path().join("letter-1.pdf");
    let here = dir.path().join("letter-2.pdf");
    fs::write(&here, "abc").unwrap();
    let sheet = dir.path().join("batch.csv");
    fs::write(
        &sheet,
        format!(
            "identifier,file,mediatype,collection\n\
             acme-letters,{},texts,opensource\n\
             acme-letters,{},texts,opensource\n",
            path_str(&gone),
            path_str(&here)
        ),
    )
    .unwrap();
    let log = dir.path().join("upload.jsonl");
    let file = if logged { "letter-1.pdf" } else { "other.pdf" };
    fs::write(
        &log,
        format!(
            "{{\"ts\":\"2026-12-01T00:00:00Z\",\"op\":\"upload\",\"item\":\"acme-letters\",\
             \"file\":\"{file}\",\"status\":\"ok\",\"bytes\":3,\"elapsed_ms\":1}}\n"
        ),
    )
    .unwrap();
    (dir, sheet, log)
}

fn dry_run_with_joblog(sheet: &Path, log: &Path, extra: &[&str]) -> (bool, String) {
    let cfg = config();
    let out = ia_cli(&cfg)
        .args(["--joblog", path_str(log)])
        .args(["upload", "--spreadsheet", path_str(sheet)])
        .args(["--dry-run", "--no-collection-check"])
        .args(extra)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn dry_run_accepts_a_deleted_file_the_joblog_records() {
    let (_dir, sheet, log) = deleted_first_file(true);
    let (ok, stderr) = dry_run_with_joblog(&sheet, &log, &[]);
    assert!(ok, "{stderr}");
    assert!(stderr.contains("Validation passed."), "{stderr}");
    assert!(stderr.contains("letter-2.pdf"), "{stderr}");
    assert!(stderr.contains("1 file the joblog records"), "{stderr}");
}

#[test]
fn dry_run_refuses_a_deleted_file_the_joblog_does_not_record() {
    let (_dir, sheet, log) = deleted_first_file(false);
    let (ok, stderr) = dry_run_with_joblog(&sheet, &log, &[]);
    assert!(!ok, "{stderr}");
    assert!(stderr.contains("letter-1.pdf"), "{stderr}");
}

#[test]
fn dry_run_with_no_resume_refuses_a_deleted_file() {
    let (_dir, sheet, log) = deleted_first_file(true);
    let (ok, stderr) = dry_run_with_joblog(&sheet, &log, &["--no-resume"]);
    assert!(!ok, "{stderr}");
    assert!(stderr.contains("letter-1.pdf"), "{stderr}");
}

// ─── The dry run checks a collection given with -m (#259) ────────────────────

/// A row with `identifier` and `file` only, run with
/// `-m mediatype:texts -m collection:nosuchcoll --dry-run`: the dry run asks
/// for the collection the upload would send, which the server reports
/// missing, and refuses as the real run does.
#[tokio::test(flavor = "multi_thread")]
async fn dry_run_checks_a_collection_given_with_m() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    let server = wiremock::MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/metadata/nosuchcoll"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;
    let host = server.uri().replace("http://", "");
    let cfg = NamedTempFile::new().unwrap();
    fs::write(
        cfg.path(),
        format!("[general]\nhost = {host}\nsecure = false\n"),
    )
    .unwrap();
    let (_dir, sheet) = sheet("identifier,file", "acme-1,{file}");

    let out = ia_cli(&cfg)
        .args(["--insecure", "-H", &host, "upload", "--spreadsheet"])
        .arg(path_str(&sheet))
        .args([
            "-m",
            "mediatype:texts",
            "-m",
            "collection:nosuchcoll",
            "--dry-run",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "must fail: {stderr}");
    assert!(stderr.contains("nosuchcoll"), "{stderr}");
    assert!(!stderr.contains("Validation passed."), "{stderr}");
}
