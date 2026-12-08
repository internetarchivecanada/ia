//! `ia-cli collection create --spreadsheet <FILE>`: many collections from one
//! CSV or JSONL file (#147).
//!
//! All tests are hermetic. Each test writes a config whose host is the
//! wiremock server (or a closed loopback port when no request may be sent),
//! passes it with `--config-file`, and removes the `IA_*` environment
//! variables, so any request can only reach the mock. Servers that must see
//! no request other than the ones a test mounts have a catch-all with
//! `expect(0)`, checked when the server is dropped.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::Value;
use tempfile::{NamedTempFile, TempDir};
use wiremock::matchers::{any, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// ─── Helpers ─────────────────────────────────────────────────────────────────

fn host_of(server: &MockServer) -> String {
    server.uri().replace("http://", "")
}

fn write_config(contents: &str) -> NamedTempFile {
    let f = NamedTempFile::new().unwrap();
    fs::write(f.path(), contents).unwrap();
    f
}

/// A config for `host` over plain HTTP with test S3 keys.
fn config_with_keys(host: &str) -> NamedTempFile {
    write_config(&format!(
        "[general]\nhost = {host}\nsecure = false\n\n[s3]\naccess = test-access\nsecret = test-secret\n"
    ))
}

/// A config with no keys and a host where nothing listens.
fn config_without_keys() -> NamedTempFile {
    write_config("[general]\nhost = 127.0.0.1:1\nsecure = false\n")
}

/// `ia-cli --config-file <cfg> collection create <args>`, run in `dir`.
fn run_create(cfg: &Path, dir: &Path, args: &[&str]) -> Output {
    let mut cmd = assert_cmd::cargo_bin_cmd!("ia-cli");
    cmd.env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY")
        .env_remove("IA_CONFIG_FILE")
        .current_dir(dir)
        .arg("--config-file")
        .arg(cfg)
        .args(["collection", "create"])
        .args(args)
        .write_stdin("")
        .output()
        .unwrap()
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write_file(dir: &TempDir, name: &str, contents: &str) -> PathBuf {
    let p = dir.path().join(name);
    fs::write(&p, contents).unwrap();
    p
}

fn json_lines(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON: {l}: {e}")))
        .collect()
}

/// A create PUT for `identifier` answered with `status`, expected `times`.
async fn mount_create(server: &MockServer, identifier: &str, status: u16, times: u64) {
    Mock::given(method("PUT"))
        .and(path(format!("/{identifier}")))
        .respond_with(
            ResponseTemplate::new(status).set_body_string(if status == 200 {
                String::new()
            } else {
                "<Error><Code>AccessDenied</Code><Message>Access Denied</Message></Error>".into()
            }),
        )
        .expect(times)
        .mount(server)
        .await;
}

/// Any request no other mock matched fails the test. The answer is one the
/// S3 retry policy does not retry, so a stray create PUT fails at once
/// rather than backing off through the whole budget.
async fn mount_unexpected(server: &MockServer) {
    Mock::given(any())
        .respond_with(ResponseTemplate::new(403).set_body_string(
            "<Error><Code>AccessDenied</Code><Message>unexpected request</Message></Error>",
        ))
        .expect(0)
        .with_priority(u8::MAX)
        .mount(server)
        .await;
}

/// The header value a create PUT for `identifier` carried, if any.
async fn header_of(server: &MockServer, identifier: &str, name: &str) -> Option<String> {
    let requests = server.received_requests().await.unwrap_or_default();
    requests
        .iter()
        .find(|r| r.url.path() == format!("/{identifier}"))
        .and_then(|r| r.headers.get(name))
        .map(|v| v.to_str().unwrap().to_string())
}

// ─── Creating ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn csv_creates_one_collection_per_row_with_merged_metadata() {
    let server = MockServer::start().await;
    mount_create(&server, "coll-one", 200, 1).await;
    mount_create(&server, "coll-two", 200, 1).await;
    mount_unexpected(&server).await;
    let cfg = config_with_keys(&host_of(&server));
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "cols.csv",
        "identifier,title,description,collection\n\
         coll-one,First,The first one,\n\
         coll-two,Second,,other-parent\n",
    );

    let out = run_create(
        cfg.path(),
        dir.path(),
        &[
            "--spreadsheet",
            "cols.csv",
            "--collection",
            "shared-parent",
            "-m",
            "hidden:true",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let stdout = stdout_of(&out);
    assert!(stdout.contains("created:") && stdout.contains("/details/coll-one"));
    assert!(stdout.contains("/details/coll-two"));
    assert!(
        stderr_of(&out).contains("2 created, 0 failed"),
        "{}",
        stderr_of(&out)
    );

    let one = |h: &'static str| header_of(&server, "coll-one", h);
    assert_eq!(
        one("x-archive-meta00-collection").await.as_deref(),
        Some("shared-parent")
    );
    assert_eq!(
        one("x-archive-meta00-title").await.as_deref(),
        Some("First")
    );
    assert_eq!(
        one("x-archive-meta00-description").await.as_deref(),
        // A value with spaces is sent percent-encoded inside `uri()`.
        Some("uri(The%20first%20one)")
    );
    assert_eq!(
        one("x-archive-meta00-hidden").await.as_deref(),
        Some("true")
    );
    assert_eq!(
        one("x-archive-meta00-mediatype").await.as_deref(),
        Some("collection")
    );
    assert_eq!(one("x-archive-queue-derive").await.as_deref(), Some("0"));
    assert_eq!(one("x-amz-auto-make-bucket").await.as_deref(), Some("1"));

    let two = |h: &'static str| header_of(&server, "coll-two", h);
    assert_eq!(
        two("x-archive-meta00-collection").await.as_deref(),
        Some("other-parent")
    );
    assert_eq!(two("x-archive-meta01-collection").await, None);
    assert_eq!(two("x-archive-meta00-description").await, None);
}

#[tokio::test]
async fn jsonl_creates_one_collection_per_line() {
    let server = MockServer::start().await;
    mount_create(&server, "jsonl-one", 200, 1).await;
    mount_create(&server, "jsonl-two", 200, 1).await;
    mount_unexpected(&server).await;
    let cfg = config_with_keys(&host_of(&server));
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "cols.jsonl",
        "{\"identifier\":\"jsonl-one\",\"title\":\"One\",\"collection\":\"parent\"}\n\
         {\"identifier\":\"jsonl-two\",\"title\":\"Two\",\"collection\":\"parent\",\"subject\":\"topic\"}\n",
    );

    let out = run_create(cfg.path(), dir.path(), &["--spreadsheet", "cols.jsonl"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    assert_eq!(
        header_of(&server, "jsonl-two", "x-archive-meta00-subject")
            .await
            .as_deref(),
        Some("topic")
    );
    assert_eq!(
        header_of(&server, "jsonl-one", "x-archive-meta00-title")
            .await
            .as_deref(),
        Some("One")
    );
}

#[tokio::test]
async fn image_column_uploads_the_item_image() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/img-coll/img-coll_itemimage.png"))
        .and(header("x-archive-meta00-collection", "parent"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let cfg = config_with_keys(&host_of(&server));
    let dir = TempDir::new().unwrap();
    write_file(&dir, "logo.png", "\u{89}PNG fake");
    write_file(
        &dir,
        "cols.csv",
        "identifier,collection,image\nimg-coll,parent,logo.png\n",
    );

    let out = run_create(cfg.path(), dir.path(), &["--spreadsheet", "cols.csv"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    assert!(stdout_of(&out).contains("/details/img-coll"));
}

#[tokio::test]
async fn a_failed_row_does_not_stop_the_others() {
    let server = MockServer::start().await;
    mount_create(&server, "good-one", 200, 1).await;
    mount_create(&server, "refused", 403, 1).await;
    mount_create(&server, "good-two", 200, 1).await;
    mount_unexpected(&server).await;
    let cfg = config_with_keys(&host_of(&server));
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "cols.csv",
        "identifier\ngood-one\nrefused\ngood-two\n",
    );

    let out = run_create(
        cfg.path(),
        dir.path(),
        &[
            "--spreadsheet",
            "cols.csv",
            "--collection",
            "parent",
            "-j",
            "1",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    let stderr = stderr_of(&out);
    assert!(stderr.contains("error: refused:"), "{stderr}");
    assert!(stderr.contains("2 created, 1 failed"), "{stderr}");
    let stdout = stdout_of(&out);
    assert!(stdout.contains("/details/good-one") && stdout.contains("/details/good-two"));
}

#[tokio::test]
async fn a_throttled_row_is_retried_and_the_run_goes_on() {
    let server = MockServer::start().await;
    // The first create PUT for `throttled` is answered with IA's SlowDown;
    // the retry is answered 200.
    Mock::given(method("PUT"))
        .and(path("/throttled"))
        .respond_with(
            ResponseTemplate::new(503)
                .insert_header("Retry-After", "0")
                .set_body_string(
                    "<Error><Code>SlowDown</Code><Message>Please reduce your request rate.</Message></Error>",
                ),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    mount_create(&server, "throttled", 200, 1).await;
    mount_create(&server, "after-it", 200, 1).await;
    mount_unexpected(&server).await;
    let cfg = config_with_keys(&host_of(&server));
    let dir = TempDir::new().unwrap();
    write_file(&dir, "cols.csv", "identifier\nthrottled\nafter-it\n");

    let out = run_create(
        cfg.path(),
        dir.path(),
        &[
            "--spreadsheet",
            "cols.csv",
            "--collection",
            "parent",
            "-j",
            "1",
        ],
    );
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("/details/throttled") && stdout.contains("/details/after-it"),
        "{stdout}"
    );
}

// ─── Validation ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn every_bad_row_is_reported_and_nothing_is_sent() {
    let server = MockServer::start().await;
    mount_unexpected(&server).await;
    let cfg = config_with_keys(&host_of(&server));
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "cols.csv",
        "identifier,collection,image\n\
         fine-row,parent,\n\
         ab,parent,\n\
         no-parent,,\n\
         dup,parent,\n\
         dup,parent,\n\
         no-image,parent,missing.png\n",
    );

    let out = run_create(cfg.path(), dir.path(), &["--spreadsheet", "cols.csv"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = stderr_of(&out);
    assert!(stderr.contains("batch validation failed"), "{stderr}");
    for needle in [
        "ab",
        "no-parent: no parent collection",
        "dup: on more than one row",
        "no-image: image file not found",
    ] {
        assert!(stderr.contains(needle), "missing {needle:?} in {stderr}");
    }
    assert!(!stderr.contains("fine-row"), "{stderr}");
    assert!(stdout_of(&out).is_empty());
}

#[tokio::test]
async fn validation_error_is_json_on_stderr_with_json() {
    let server = MockServer::start().await;
    mount_unexpected(&server).await;
    let cfg = config_with_keys(&host_of(&server));
    let dir = TempDir::new().unwrap();
    write_file(&dir, "cols.csv", "identifier\nno-parent\n");

    let out = run_create(
        cfg.path(),
        dir.path(),
        &["--spreadsheet", "cols.csv", "--json"],
    );
    assert_eq!(out.status.code(), Some(1));
    let err: Value = serde_json::from_str(stderr_of(&out).trim()).unwrap();
    assert!(err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no-parent: no parent collection"));
    assert!(stdout_of(&out).is_empty());
}

#[test]
fn an_empty_spreadsheet_is_an_error() {
    let cfg = config_without_keys();
    let dir = TempDir::new().unwrap();
    write_file(&dir, "cols.csv", "identifier,collection\n");
    let out = run_create(cfg.path(), dir.path(), &["--spreadsheet", "cols.csv"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr_of(&out).contains("no records"),
        "{}",
        stderr_of(&out)
    );
}

#[test]
fn missing_keys_stop_the_command_before_any_request() {
    let cfg = config_without_keys();
    let dir = TempDir::new().unwrap();
    write_file(&dir, "cols.csv", "identifier,collection\ncoll-one,parent\n");
    let out = run_create(cfg.path(), dir.path(), &["--spreadsheet", "cols.csv"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = stderr_of(&out).to_lowercase();
    assert!(
        stderr.contains("credentials") || stderr.contains("s3"),
        "{stderr}"
    );
    assert!(!stderr.contains("coll-one:"), "{stderr}");
}

// ─── Arguments ───────────────────────────────────────────────────────────────

#[test]
fn identifier_and_spreadsheet_conflict() {
    let cfg = config_without_keys();
    let dir = TempDir::new().unwrap();
    write_file(&dir, "cols.csv", "identifier,collection\nc-one,p\n");
    let out = run_create(
        cfg.path(),
        dir.path(),
        &["one-coll", "--spreadsheet", "cols.csv", "--collection", "p"],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr_of(&out).contains("cannot be used with"));
}

#[test]
fn neither_identifier_nor_spreadsheet_is_a_usage_error() {
    let cfg = config_without_keys();
    let dir = TempDir::new().unwrap();
    let out = run_create(cfg.path(), dir.path(), &["--collection", "p"]);
    assert_eq!(out.status.code(), Some(2));
    let out = run_create(cfg.path(), dir.path(), &["one-coll"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr_of(&out).contains("--collection"));
}

#[test]
fn malformed_metadata_flag_is_a_json_error_with_json() {
    let cfg = config_without_keys();
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "cols.csv",
        "identifier,collection
c-one,p
",
    );
    let out = run_create(
        cfg.path(),
        dir.path(),
        &["--spreadsheet", "cols.csv", "-m", "no-colon", "--json"],
    );
    assert_eq!(out.status.code(), Some(1));
    let err: Value = serde_json::from_str(stderr_of(&out).trim()).unwrap();
    assert!(err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("invalid KEY:VALUE format"));
}

#[test]
fn spreadsheet_does_not_need_collection_flag() {
    let cfg = config_without_keys();
    let dir = TempDir::new().unwrap();
    write_file(&dir, "cols.csv", "identifier,collection\nc-one,p\n");
    let out = run_create(
        cfg.path(),
        dir.path(),
        &["--spreadsheet", "cols.csv", "--dry-run"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
}

// ─── Output ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn json_prints_one_object_per_row() {
    let server = MockServer::start().await;
    mount_create(&server, "json-ok", 200, 1).await;
    mount_create(&server, "json-bad", 403, 1).await;
    mount_unexpected(&server).await;
    let cfg = config_with_keys(&host_of(&server));
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "cols.csv",
        "identifier,collection\njson-ok,p\njson-bad,p\n",
    );

    let out = run_create(
        cfg.path(),
        dir.path(),
        &["--spreadsheet", "cols.csv", "--json"],
    );
    assert_eq!(out.status.code(), Some(1));
    let mut records = json_lines(&stdout_of(&out));
    records.sort_by_key(|r| r["identifier"].as_str().unwrap().to_string());
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["identifier"], "json-bad");
    assert_eq!(records[0]["error"]["code"], "upload_failed");
    assert!(records[0]["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Access"));
    assert_eq!(records[1]["identifier"], "json-ok");
    assert_eq!(records[1]["status"], 200);
    assert!(records[1]["url"]
        .as_str()
        .unwrap()
        .ends_with("/details/json-ok"));
    assert!(!stderr_of(&out).contains("created,"));
}

#[test]
fn dry_run_sends_nothing_and_needs_no_keys() {
    let cfg = config_without_keys();
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "cols.csv",
        "identifier,collection,title\ndry-one,p,One\ndry-two,,Two\n",
    );
    let out = run_create(
        cfg.path(),
        dir.path(),
        &[
            "--spreadsheet",
            "cols.csv",
            "--collection",
            "shared",
            "--dry-run",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let stdout = stdout_of(&out);
    assert!(stdout.contains("dry-run:") && stdout.contains("dry-one"));
    assert!(stdout.contains("dry-two") && stdout.contains("shared"));
    assert!(
        stderr_of(&out).contains("would create 2 collection(s)"),
        "{}",
        stderr_of(&out)
    );
}

#[test]
fn dry_run_json_prints_metadata_per_row() {
    let cfg = config_without_keys();
    let dir = TempDir::new().unwrap();
    write_file(&dir, "cols.csv", "identifier,collection\ndry-json,p\n");
    let out = run_create(
        cfg.path(),
        dir.path(),
        &["--spreadsheet", "cols.csv", "--dry-run", "--json"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let records = json_lines(&stdout_of(&out));
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["identifier"], "dry-json");
    assert_eq!(records[0]["mediatype"], "collection");
    assert_eq!(records[0]["metadata"]["collection"], "p");
}

// ─── Job log ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn joblog_resume_skips_created_rows_and_retries_failed_ones() {
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "cols.csv",
        "identifier,collection\nlog-ok,p\nlog-bad,p\n",
    );
    let log = dir.path().join("create.jsonl");
    let log_arg = log.to_str().unwrap();

    // First run: one created, one refused.
    {
        let server = MockServer::start().await;
        mount_create(&server, "log-ok", 200, 1).await;
        mount_create(&server, "log-bad", 403, 1).await;
        mount_unexpected(&server).await;
        let cfg = config_with_keys(&host_of(&server));
        let out = run_create(
            cfg.path(),
            dir.path(),
            &["--spreadsheet", "cols.csv", "--joblog", log_arg],
        );
        assert_eq!(out.status.code(), Some(1));
    }
    let entries = json_lines(&fs::read_to_string(&log).unwrap());
    assert_eq!(entries.len(), 2);
    for e in &entries {
        assert_eq!(e["op"], "collection-create");
        let want = if e["item"] == "log-ok" { "ok" } else { "error" };
        assert_eq!(e["status"], want, "{e}");
    }

    // Second run: only the failed row is sent.
    {
        let server = MockServer::start().await;
        mount_create(&server, "log-bad", 200, 1).await;
        mount_unexpected(&server).await;
        let cfg = config_with_keys(&host_of(&server));
        let out = run_create(
            cfg.path(),
            dir.path(),
            &["--spreadsheet", "cols.csv", "--joblog", log_arg],
        );
        assert!(out.status.success(), "stderr: {}", stderr_of(&out));
        assert!(
            stderr_of(&out).contains("skipping 1 collection(s) already created"),
            "{}",
            stderr_of(&out)
        );
    }

    // Third run with --no-resume: both rows are sent again.
    {
        let server = MockServer::start().await;
        mount_create(&server, "log-ok", 200, 1).await;
        mount_create(&server, "log-bad", 200, 1).await;
        mount_unexpected(&server).await;
        let cfg = config_with_keys(&host_of(&server));
        let out = run_create(
            cfg.path(),
            dir.path(),
            &[
                "--spreadsheet",
                "cols.csv",
                "--joblog",
                log_arg,
                "--no-resume",
            ],
        );
        assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    }
}

#[tokio::test]
async fn every_row_already_created_exits_zero() {
    let dir = TempDir::new().unwrap();
    write_file(&dir, "cols.csv", "identifier,collection\ndone-row,p\n");
    let log = write_file(
        &dir,
        "create.jsonl",
        "{\"ts\":\"2026-11-12T00:00:00Z\",\"op\":\"collection-create\",\"item\":\"done-row\",\"file\":\"\",\"status\":\"ok\",\"bytes\":0,\"elapsed_ms\":1}\n",
    );
    let server = MockServer::start().await;
    mount_unexpected(&server).await;
    let cfg = config_with_keys(&host_of(&server));
    let out = run_create(
        cfg.path(),
        dir.path(),
        &[
            "--spreadsheet",
            "cols.csv",
            "--joblog",
            log.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
}

// ─── Review of PR 153 ────────────────────────────────────────────────────────

#[tokio::test]
async fn dry_run_with_an_image_sends_no_request() {
    let server = MockServer::start().await;
    mount_unexpected(&server).await;
    let cfg = config_with_keys(&host_of(&server));
    let dir = TempDir::new().unwrap();
    write_file(&dir, "logo.png", "\u{89}PNG fake");
    write_file(
        &dir,
        "cols.csv",
        "identifier,collection,image\nimg-dry,p,logo.png\nimg-dry-2,p,\n",
    );
    let out = run_create(
        cfg.path(),
        dir.path(),
        &[
            "--spreadsheet",
            "cols.csv",
            "--image",
            "logo.png",
            "--dry-run",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
}

#[test]
fn dry_run_json_shows_every_value_of_a_repeated_field() {
    let cfg = config_without_keys();
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "cols.csv",
        "identifier,collection,subject[0],subject[1]\nrep-row,p,first,second\n",
    );
    let out = run_create(
        cfg.path(),
        dir.path(),
        &[
            "--spreadsheet",
            "cols.csv",
            "-m",
            "collection:q",
            "--dry-run",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let records = json_lines(&stdout_of(&out));
    assert_eq!(
        records[0]["metadata"]["subject"],
        serde_json::json!(["first", "second"])
    );
    // The row's collection replaces both command-line parents.
    assert_eq!(records[0]["metadata"]["collection"], "p");
    assert_eq!(records[0]["metadata"]["mediatype"], Value::Null);
}

#[test]
fn single_form_dry_run_json_shows_every_value_of_a_repeated_field() {
    let cfg = config_without_keys();
    let dir = TempDir::new().unwrap();
    let out = run_create(
        cfg.path(),
        dir.path(),
        &[
            "one-coll",
            "--collection",
            "p1",
            "-m",
            "collection:p2",
            "-m",
            "subject:a",
            "--subject",
            "s",
            "--dry-run",
            "--json",
        ],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let records = json_lines(&stdout_of(&out));
    assert_eq!(
        records[0]["metadata"]["collection"],
        serde_json::json!(["p1", "p2"])
    );
    assert_eq!(
        records[0]["metadata"]["subject"],
        serde_json::json!(["s", "a"])
    );
    assert_eq!(records[0]["metadata"]["title"], Value::Null);
    // A user mediatype is dropped before sending, so it is not shown.
    assert_eq!(records[0]["metadata"]["mediatype"], Value::Null);
    assert_eq!(records[0]["mediatype"], "collection");
}

#[tokio::test]
async fn csv_with_bom_quotes_newlines_non_ascii_and_indexed_columns() {
    let server = MockServer::start().await;
    mount_create(&server, "edge-row", 200, 1).await;
    mount_unexpected(&server).await;
    let cfg = config_with_keys(&host_of(&server));
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "cols.csv",
        "\u{feff}Identifier,Collection,Title,Description,subject[0],subject[1]\n\
         edge-row,p,\"Café, Montréal\",\"line one\nline two\",first,second\n",
    );
    let out = run_create(cfg.path(), dir.path(), &["--spreadsheet", "cols.csv"]);
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let h = |name: &'static str| header_of(&server, "edge-row", name);
    assert_eq!(
        h("x-archive-meta00-title").await.as_deref(),
        Some("uri(Caf%C3%A9%2C%20Montr%C3%A9al)")
    );
    assert_eq!(
        h("x-archive-meta00-description").await.as_deref(),
        Some("uri(line%20one%0Aline%20two)")
    );
    assert_eq!(
        h("x-archive-meta00-subject").await.as_deref(),
        Some("first")
    );
    assert_eq!(
        h("x-archive-meta01-subject").await.as_deref(),
        Some("second")
    );
    assert_eq!(h("x-archive-meta00-collection").await.as_deref(), Some("p"));
}

#[tokio::test]
async fn jsonl_null_uses_the_default_parent_and_arrays_repeat() {
    let server = MockServer::start().await;
    mount_create(&server, "series-1", 200, 1).await;
    mount_unexpected(&server).await;
    let cfg = config_with_keys(&host_of(&server));
    let dir = TempDir::new().unwrap();
    write_file(
        &dir,
        "cols.jsonl",
        "{\"identifier\":\"series-1\",\"collection\":null,\"subject\":[\"a\",\"b\"]}\n",
    );
    let out = run_create(
        cfg.path(),
        dir.path(),
        &["--spreadsheet", "cols.jsonl", "--collection", "parent"],
    );
    assert!(out.status.success(), "stderr: {}", stderr_of(&out));
    let h = |name: &'static str| header_of(&server, "series-1", name);
    assert_eq!(
        h("x-archive-meta00-collection").await.as_deref(),
        Some("parent")
    );
    assert_eq!(h("x-archive-meta00-subject").await.as_deref(), Some("a"));
    assert_eq!(h("x-archive-meta01-subject").await.as_deref(), Some("b"));
}

#[test]
fn an_unsupported_extension_names_the_file() {
    let cfg = config_without_keys();
    let dir = TempDir::new().unwrap();
    write_file(&dir, "cols.txt", "identifier,collection\nc-one,p\n");
    let out = run_create(cfg.path(), dir.path(), &["--spreadsheet", "cols.txt"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("failed to read spreadsheet") && stderr.contains("cols.txt"),
        "{stderr}"
    );
}
