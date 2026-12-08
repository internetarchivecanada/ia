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
