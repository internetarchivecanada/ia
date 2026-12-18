use assert_cmd::Command;
use predicates::prelude::*;
use serde_json;
use std::fs;
use std::io::Write;
use tempfile::NamedTempFile;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn ia_cmd() -> Command {
    assert_cmd::cargo_bin_cmd!("ia-cli")
}

fn ia_with_config(config: &NamedTempFile) -> Command {
    let mut cmd = assert_cmd::cargo_bin_cmd!("ia-cli");
    cmd.arg("--config-file")
        .arg(config.path())
        .env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY");
    cmd
}

fn empty_config() -> NamedTempFile {
    let f = NamedTempFile::new().unwrap();
    fs::write(f.path(), "[general]\nhost = 127.0.0.1:1\n").unwrap();
    f
}

// ─── Argument validation ─────────────────────────────────────────────────────

#[test]
fn verify_no_args_errors() {
    let cfg = empty_config();
    ia_with_config(&cfg)
        .arg("verify")
        .assert()
        .failure()
        .stderr(predicate::str::contains("required"));
}

#[test]
fn verify_identifier_only_errors() {
    let cfg = empty_config();
    ia_with_config(&cfg)
        .args(["verify", "my-item"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("required"));
}

#[test]
fn verify_alias_ve_works() {
    let cfg = empty_config();
    ia_with_config(&cfg)
        .args(["ve", "my-item"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("required"));
}

#[test]
fn verify_invalid_checksum_type_errors() {
    let cfg = empty_config();
    ia_with_config(&cfg)
        .args(["verify", "my-item", "file.txt", "--checksum-type", "sha512"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unknown algorithm"));
}

#[test]
fn verify_spreadsheet_conflicts_with_identifier() {
    let cfg = empty_config();
    let mut spreadsheet = NamedTempFile::new().unwrap();
    writeln!(spreadsheet, "identifier,file").unwrap();
    ia_with_config(&cfg)
        .args([
            "verify",
            "my-item",
            "--spreadsheet",
            spreadsheet.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
}

#[test]
fn verify_checksum_file_satisfies_file_requirement() {
    // --checksum-file should satisfy the "files required" constraint
    // (will fail for other reasons like missing credentials, but NOT for missing files arg)
    let cfg = empty_config();
    let mut checksum_file = NamedTempFile::new().unwrap();
    writeln!(checksum_file, "d41d8cd98f00b204e9800998ecf8427e  file.txt").unwrap();
    ia_with_config(&cfg)
        .args([
            "verify",
            "my-item",
            "--checksum-file",
            checksum_file.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        // Should fail because of credentials, not because of missing files
        .stderr(predicate::str::contains("required").not());
}

#[test]
fn verify_nonexistent_file_errors() {
    let cfg = empty_config();
    ia_with_config(&cfg)
        .args([
            "verify",
            "my-item",
            "/tmp/ia-test-nonexistent-file-12345.txt",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not found").or(predicate::str::contains("No such file")));
}

// ─── Spreadsheet validation ──────────────────────────────────────────────────

#[test]
fn verify_spreadsheet_missing_identifier_column_errors() {
    let cfg = empty_config();
    let mut spreadsheet = NamedTempFile::with_suffix(".csv").unwrap();
    writeln!(spreadsheet, "file,md5").unwrap();
    writeln!(spreadsheet, "test.txt,abc123").unwrap();
    ia_with_config(&cfg)
        .args([
            "verify",
            "--spreadsheet",
            spreadsheet.path().to_str().unwrap(),
        ])
        .assert()
        .failure();
}

#[test]
fn verify_spreadsheet_missing_file_column_errors() {
    let cfg = empty_config();
    let mut spreadsheet = NamedTempFile::with_suffix(".csv").unwrap();
    writeln!(spreadsheet, "identifier,md5").unwrap();
    writeln!(spreadsheet, "test-item,abc123").unwrap();
    ia_with_config(&cfg)
        .args([
            "verify",
            "--spreadsheet",
            spreadsheet.path().to_str().unwrap(),
        ])
        .assert()
        .failure();
}

// ─── Wiremock integration tests ─────────────────────────────────────────────

#[tokio::test]
async fn verify_all_files_verified_exit_0() {
    let server = MockServer::start().await;

    // Create temp file with known content
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("hello.txt");
    fs::write(&file_path, b"hello").unwrap();

    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [{
                "name": "hello.txt",
                "source": "original",
                "md5": "5d41402abc4b2a76b9719d911017c592",
                "sha1": "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d",
                "crc32": "3610a686",
                "size": "5"
            }]
        })))
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    ia_cmd()
        .args(["--insecure", "-H", &host, "verify", "test-item"])
        .arg(file_path.to_str().unwrap())
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .assert()
        .success();
}

#[tokio::test]
async fn verify_directory_recursive() {
    let server = MockServer::start().await;

    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(dir.path().join("a.txt"), b"hello").unwrap();
    fs::write(sub.join("b.txt"), b"hello").unwrap();

    // Both files have same content, same MD5
    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [{
                "name": "a.txt",
                "md5": "5d41402abc4b2a76b9719d911017c592",
                "size": "5"
            }, {
                "name": "b.txt",
                "md5": "5d41402abc4b2a76b9719d911017c592",
                "size": "5"
            }]
        })))
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    // Verify the entire directory (should recurse into sub/)
    ia_cmd()
        .args(["--insecure", "-H", &host, "verify", "test-item"])
        .arg(dir.path().to_str().unwrap())
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .assert()
        .success();
}

#[tokio::test]
async fn verify_missing_file_exit_1() {
    let server = MockServer::start().await;

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("hello.txt");
    fs::write(&file_path, b"hello").unwrap();

    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [{
                "name": "other.txt",
                "md5": "different_hash",
                "size": "100"
            }]
        })))
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    ia_cmd()
        .args(["--insecure", "-H", &host, "verify", "test-item"])
        .arg(file_path.to_str().unwrap())
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .assert()
        .failure();
}

#[tokio::test]
async fn verify_json_output_format() {
    let server = MockServer::start().await;

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("hello.txt");
    fs::write(&file_path, b"hello").unwrap();

    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [{
                "name": "hello.txt",
                "md5": "5d41402abc4b2a76b9719d911017c592",
                "size": "5"
            }]
        })))
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    let output = ia_cmd()
        .args(["--insecure", "-H", &host, "verify", "test-item", "--json"])
        .arg(file_path.to_str().unwrap())
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"status\":\"verified\""));
    assert!(stdout.contains("\"identifier\":\"test-item\""));
    assert!(stdout.contains("\"local_file\":\"hello.txt\""));
}

#[tokio::test]
async fn verify_quiet_no_output() {
    let server = MockServer::start().await;

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("hello.txt");
    fs::write(&file_path, b"hello").unwrap();

    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [{
                "name": "hello.txt",
                "md5": "5d41402abc4b2a76b9719d911017c592",
                "size": "5"
            }]
        })))
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    let output = ia_cmd()
        .args(["--insecure", "-H", &host, "-q", "verify", "test-item"])
        .arg(file_path.to_str().unwrap())
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(output.stdout.is_empty());
}

#[tokio::test]
async fn verify_checksum_file_no_local_files() {
    let server = MockServer::start().await;

    let mut checksum_file = NamedTempFile::new().unwrap();
    // MD5 of "hello" = 5d41402abc4b2a76b9719d911017c592
    writeln!(checksum_file, "5d41402abc4b2a76b9719d911017c592  hello.txt").unwrap();

    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [{
                "name": "hello.txt",
                "md5": "5d41402abc4b2a76b9719d911017c592",
                "size": "5"
            }]
        })))
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    ia_cmd()
        .args([
            "--insecure",
            "-H",
            &host,
            "verify",
            "test-item",
            "--checksum-file",
            checksum_file.path().to_str().unwrap(),
        ])
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .assert()
        .success();
}

#[tokio::test]
async fn verify_sha1_checksum_type() {
    let server = MockServer::start().await;

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("hello.txt");
    fs::write(&file_path, b"hello").unwrap();

    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [{
                "name": "hello.txt",
                "md5": "5d41402abc4b2a76b9719d911017c592",
                "sha1": "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d",
                "size": "5"
            }]
        })))
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    ia_cmd()
        .args([
            "--insecure",
            "-H",
            &host,
            "verify",
            "test-item",
            "--checksum-type",
            "sha1",
        ])
        .arg(file_path.to_str().unwrap())
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .assert()
        .success();
}

#[tokio::test]
async fn verify_match_names_mismatch_exit_1() {
    let server = MockServer::start().await;

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("hello.txt");
    fs::write(&file_path, b"hello").unwrap();

    // Remote has same hash but different name — --match-names should fail
    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [{
                "name": "renamed.txt",
                "md5": "5d41402abc4b2a76b9719d911017c592",
                "size": "5"
            }]
        })))
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    // Without --match-names: should succeed (hash matches)
    ia_cmd()
        .args(["--insecure", "-H", &host, "verify", "test-item"])
        .arg(file_path.to_str().unwrap())
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .assert()
        .success();

    // With --match-names: should fail (name doesn't match)
    ia_cmd()
        .args([
            "--insecure",
            "-H",
            &host,
            "verify",
            "test-item",
            "--match-names",
        ])
        .arg(file_path.to_str().unwrap())
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .assert()
        .failure();
}

#[tokio::test]
async fn verify_glob_filters_remote_files() {
    let server = MockServer::start().await;

    let hash = "d41d8cd98f00b204e9800998ecf8427e";
    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [
                {
                    "name": "file.txt",
                    "md5": hash,
                    "size": "100"
                },
                {
                    "name": "file.pdf",
                    "md5": hash,
                    "size": "100"
                }
            ]
        })))
        .mount(&server)
        .await;

    let mut checksum_file = NamedTempFile::new().unwrap();
    writeln!(checksum_file, "{}  local.txt", hash).unwrap();

    let host = server.uri().replace("http://", "");

    // With --glob '*.pdf': should only match against file.pdf
    let output = ia_cmd()
        .args([
            "--insecure",
            "-H",
            &host,
            "verify",
            "test-item",
            "--checksum-file",
            checksum_file.path().to_str().unwrap(),
            "--glob",
            "*.pdf",
            "--json",
        ])
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    // Should match file.pdf (passes glob filter)
    assert!(stdout.contains("\"remote_key\":\"file.pdf\""));
}

#[tokio::test]
async fn verify_metadata_fetch_error_exit_1() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(500).set_body_string("Internal Server Error"))
        .mount(&server)
        .await;

    let mut checksum_file = NamedTempFile::new().unwrap();
    writeln!(checksum_file, "d41d8cd98f00b204e9800998ecf8427e  file.txt").unwrap();

    let host = server.uri().replace("http://", "");
    ia_cmd()
        .args([
            "--insecure",
            "-H",
            &host,
            "verify",
            "test-item",
            "--checksum-file",
            checksum_file.path().to_str().unwrap(),
        ])
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .assert()
        .failure();
}

#[tokio::test]
async fn verify_source_filter_original_only() {
    let server = MockServer::start().await;

    let hash = "d41d8cd98f00b204e9800998ecf8427e";
    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [
                {
                    "name": "file.txt",
                    "source": "original",
                    "md5": hash,
                    "size": "100"
                },
                {
                    "name": "file_thumb.txt",
                    "source": "derivative",
                    "md5": hash,
                    "size": "50"
                }
            ]
        })))
        .mount(&server)
        .await;

    let mut checksum_file = NamedTempFile::new().unwrap();
    writeln!(checksum_file, "{}  local.txt", hash).unwrap();

    let host = server.uri().replace("http://", "");
    let output = ia_cmd()
        .args([
            "--insecure",
            "-H",
            &host,
            "verify",
            "test-item",
            "--checksum-file",
            checksum_file.path().to_str().unwrap(),
            "--source",
            "original",
            "--json",
        ])
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    // Should match file.txt (original), not file_thumb.txt (derivative)
    assert!(stdout.contains("\"remote_key\":\"file.txt\""));
}

#[tokio::test]
async fn verify_spreadsheet_with_hash_column_e2e() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [{
                "name": "file.txt",
                "md5": "abc123",
                "size": "100"
            }]
        })))
        .mount(&server)
        .await;

    let mut spreadsheet = NamedTempFile::with_suffix(".csv").unwrap();
    writeln!(spreadsheet, "identifier,file,md5").unwrap();
    writeln!(spreadsheet, "test-item,file.txt,abc123").unwrap();

    let host = server.uri().replace("http://", "");
    ia_cmd()
        .args([
            "--insecure",
            "-H",
            &host,
            "verify",
            "--spreadsheet",
            spreadsheet.path().to_str().unwrap(),
            "--json",
        ])
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .assert()
        .success();
}

/// Digests written in uppercase hex (`CertUtil`, `Get-FileHash`) verify
/// against IA's lowercase digests, from a checksum file and from a
/// spreadsheet column (#99).
#[tokio::test]
async fn verify_uppercase_digests_e2e() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [{
                "name": "file.txt",
                "md5": "5d41402abc4b2a76b9719d911017c592",
                "size": "5"
            }]
        })))
        .mount(&server)
        .await;

    let mut checksum_file = NamedTempFile::new().unwrap();
    writeln!(checksum_file, "5D41402ABC4B2A76B9719D911017C592  file.txt").unwrap();

    let mut spreadsheet = NamedTempFile::with_suffix(".csv").unwrap();
    writeln!(spreadsheet, "identifier,file,md5").unwrap();
    writeln!(
        spreadsheet,
        "test-item,file.txt,5D41402ABC4B2A76B9719D911017C592"
    )
    .unwrap();

    let host = server.uri().replace("http://", "");
    for match_names in [false, true] {
        let mut checksum_cmd = ia_cmd();
        checksum_cmd.args([
            "--insecure",
            "-H",
            &host,
            "verify",
            "test-item",
            "--checksum-file",
            checksum_file.path().to_str().unwrap(),
            "--json",
        ]);
        let mut spreadsheet_cmd = ia_cmd();
        spreadsheet_cmd.args([
            "--insecure",
            "-H",
            &host,
            "verify",
            "--spreadsheet",
            spreadsheet.path().to_str().unwrap(),
            "--json",
        ]);
        for cmd in [&mut checksum_cmd, &mut spreadsheet_cmd] {
            if match_names {
                cmd.arg("--match-names");
            }
            cmd.env("IA_S3_ACCESS", "test")
                .env("IA_S3_SECRET", "test")
                .assert()
                .success()
                .stdout(predicate::str::contains("\"status\":\"verified\""));
        }
    }
}

// ─── An item that cannot be read does not hide the others (#293) ─────────────

/// Mount `/metadata/good` with `file.txt` (md5 `abc123`) and
/// `/metadata/<id>` answering 403 for each of `failing`.
async fn mount_good_and_failing(server: &MockServer, failing: &[&str]) {
    Mock::given(method("GET"))
        .and(path("/metadata/good"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "good"},
            "files": [{"name": "file.txt", "md5": "abc123", "size": "100"}]
        })))
        .mount(server)
        .await;
    for id in failing {
        Mock::given(method("GET"))
            .and(path(format!("/metadata/{id}")))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(server)
            .await;
    }
}

/// A spreadsheet of `(identifier, file)` rows, each with md5 `abc123`.
fn md5_sheet(rows: &[(&str, &str)]) -> NamedTempFile {
    let mut sheet = NamedTempFile::with_suffix(".csv").unwrap();
    writeln!(sheet, "identifier,file,md5").unwrap();
    for (id, file) in rows {
        writeln!(sheet, "{id},{file},abc123").unwrap();
    }
    sheet
}

/// `ia-cli verify --spreadsheet <sheet>` against `server`, plus `extra`.
fn verify_sheet(
    server: &MockServer,
    sheet: &NamedTempFile,
    extra: &[&str],
) -> std::process::Output {
    let host = server.uri().replace("http://", "");
    ia_cmd()
        .args([
            "--insecure",
            "-H",
            &host,
            "verify",
            "--spreadsheet",
            sheet.path().to_str().unwrap(),
        ])
        .args(extra)
        .env("IA_S3_ACCESS", "test")
        .env("IA_S3_SECRET", "test")
        .output()
        .unwrap()
}

#[tokio::test]
async fn verify_spreadsheet_item_error_keeps_other_results_json() {
    let server = MockServer::start().await;
    mount_good_and_failing(&server, &["bad"]).await;
    let sheet = md5_sheet(&[("bad", "a.txt"), ("bad", "b.txt"), ("good", "file.txt")]);

    let out = verify_sheet(&server, &sheet, &["--json"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stdout.contains("\"identifier\":\"good\"") && stdout.contains("\"status\":\"verified\""),
        "good's verified line missing from stdout: {stdout:?}; stderr: {stderr}"
    );
    let errors: Vec<serde_json::Value> = stderr
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|v: &serde_json::Value| v["identifier"] == "bad")
        .collect();
    assert_eq!(errors.len(), 2, "one error per row of bad: {stderr}");
    for e in &errors {
        assert_eq!(e["status"], "error");
        assert!(e["detail"].as_str().is_some_and(|d| !d.is_empty()));
    }
    assert_eq!(errors[0]["local_file"], "a.txt");
    assert_eq!(errors[1]["local_file"], "b.txt");
}

#[tokio::test]
async fn verify_spreadsheet_item_error_keeps_other_results_plain_in_order() {
    let server = MockServer::start().await;
    mount_good_and_failing(&server, &["bad"]).await;
    let sheet = md5_sheet(&[("bad", "a.txt"), ("good", "file.txt")]);

    let out = verify_sheet(&server, &sheet, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    // Each item's block starts with its identifier and its file count.
    let bad = stderr.find("bad  (1 files)").expect("bad reported");
    let good = stderr.find("good  (1 files)").expect("good reported");
    assert!(bad < good, "spreadsheet order kept: {stderr}");
    assert!(
        stderr.contains("Verified 2 items, 2 files"),
        "summary: {stderr}"
    );
    assert!(stderr.contains("1 verified"), "summary: {stderr}");
    assert!(stderr.contains("1 errors"), "summary: {stderr}");
}

#[tokio::test]
async fn verify_spreadsheet_every_item_failing_reports_every_row() {
    let server = MockServer::start().await;
    mount_good_and_failing(&server, &["bad1", "bad2"]).await;
    let sheet = md5_sheet(&[("bad1", "a.txt"), ("bad2", "b.txt")]);

    let out = verify_sheet(&server, &sheet, &["--json"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    let ids: Vec<String> = stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["status"] == "error")
        .filter_map(|v| v["identifier"].as_str().map(str::to_string))
        .collect();
    assert_eq!(ids, ["bad1", "bad2"], "stderr: {stderr}");
}

/// With `-q` the per-file lines are dropped, but an item that could not be
/// verified is still named on stderr with the reason; `-qq` prints nothing.
/// The exit code is 1 at both levels.
#[tokio::test]
async fn verify_spreadsheet_item_error_is_shown_at_q_and_dropped_at_qq() {
    let server = MockServer::start().await;
    mount_good_and_failing(&server, &["bad"]).await;
    let sheet = md5_sheet(&[("bad", "a.txt"), ("good", "file.txt")]);

    let out = verify_sheet(&server, &sheet, &["-q"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("error: bad: could not verify the item: HTTP error 403"),
        "-q must still name the failed item: {stderr:?}"
    );
    assert!(
        !stderr.contains("good"),
        "-q drops the other results: {stderr:?}"
    );

    let out = verify_sheet(&server, &sheet, &["-qq"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        out.stderr.is_empty(),
        "-qq is silent: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
}
