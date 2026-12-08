//! `ia-cli download --dry-run --joblog` and the real run that follows with the
//! same job log (issue #206).

use std::fs;

use assert_cmd::Command;
use serde_json::json;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const BODY: &[u8] = b"sixteen bytes!!!";

fn ia_cmd() -> Command {
    let mut cmd = assert_cmd::cargo_bin_cmd!("ia-cli");
    cmd.env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY")
        .env(
            "IA_CACHE_DIR",
            std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("ia-cache"),
        );
    cmd
}

#[tokio::test]
async fn a_dry_run_joblog_does_not_mark_files_done_for_the_real_run() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/metadata/dry-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "metadata": {"identifier": "dry-item", "mediatype": "data"},
            "files": [{
                "name": "a.txt",
                "source": "original",
                "size": BODY.len().to_string(),
                "mtime": "1700000000"
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/download/dry-item/a.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(BODY))
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    let work = TempDir::new().unwrap();
    let out = work.path().join("out");
    let joblog = work.path().join("jobs.jsonl");
    let run = |extra: &[&str]| {
        let mut args = vec![
            "--insecure",
            "-H",
            &host,
            "download",
            "dry-item",
            "--joblog",
            joblog.to_str().unwrap(),
            "--destdir",
            out.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        ia_cmd().args(&args).output().unwrap()
    };

    // 1. Preview with a job log.
    let dry = run(&["--dry-run"]);
    assert!(dry.status.success(), "dry run: {dry:?}");
    let log_after_dry = fs::read_to_string(&joblog).unwrap_or_default();

    // 2. The real run with the same job log.
    let real = run(&[]);
    let downloads = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().starts_with("/download/"))
        .count();

    let stderr = String::from_utf8_lossy(&real.stderr);
    assert!(
        out.join("dry-item/a.txt").exists() && downloads == 1,
        "the real run downloaded nothing (download requests: {downloads}, exit status: {:?}).\n\
         job log after the dry run:\n{log_after_dry}\nstderr of the real run:\n{stderr}",
        real.status.code(),
    );
    assert!(real.status.success(), "{real:?}");
}

/// Mount the metadata and download routes for `item` with one file `a.txt`.
async fn mount_item(server: &MockServer, item: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/metadata/{item}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "metadata": {"identifier": item, "mediatype": "data"},
            "files": [{
                "name": "a.txt",
                "source": "original",
                "size": BODY.len().to_string(),
                "mtime": "1700000000"
            }]
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/download/{item}/a.txt")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(BODY))
        .mount(server)
        .await;
}

/// Run `ia-cli download <item> --joblog <joblog> --destdir <out>` against `server`.
fn run_download(
    server: &MockServer,
    item: &str,
    joblog: &std::path::Path,
    out: &std::path::Path,
    extra: &[&str],
) -> std::process::Output {
    let host = server.uri().replace("http://", "");
    let mut args = vec![
        "--insecure".to_string(),
        "-H".to_string(),
        host,
        "download".to_string(),
        item.to_string(),
        "--joblog".to_string(),
        joblog.to_str().unwrap().to_string(),
        "--destdir".to_string(),
        out.to_str().unwrap().to_string(),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    ia_cmd().args(&args).output().unwrap()
}

/// Requests whose path starts with `prefix`.
async fn requests_to(server: &MockServer, prefix: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().starts_with(prefix))
        .count()
}

/// A dry run writes no job log entries and does not create the file, like
/// the dry runs of `tasks submit`, `account` and `collection create`.
#[tokio::test]
async fn a_dry_run_writes_no_joblog() {
    let server = MockServer::start().await;
    mount_item(&server, "dry-item").await;
    let work = TempDir::new().unwrap();
    let joblog = work.path().join("jobs.jsonl");
    let out = work.path().join("out");

    let dry = run_download(&server, "dry-item", &joblog, &out, &["--dry-run"]);
    assert!(dry.status.success(), "{dry:?}");
    assert!(
        !joblog.exists(),
        "dry run wrote the job log:\n{}",
        fs::read_to_string(&joblog).unwrap_or_default()
    );
    assert_eq!(requests_to(&server, "/download/").await, 0);
}

/// A job log holding the bare `skipped` entry that `ia-cli download --dry-run`
/// wrote up to 0.32.0: the real run downloads the file, and records it `ok`.
#[tokio::test]
async fn a_dry_run_entry_from_0_32_0_does_not_stop_the_real_run() {
    let server = MockServer::start().await;
    mount_item(&server, "old-item").await;
    let work = TempDir::new().unwrap();
    let joblog = work.path().join("jobs.jsonl");
    let out = work.path().join("out");
    fs::write(
        &joblog,
        "{\"ts\":\"2026-11-30T22:56:45Z\",\"op\":\"download\",\"item\":\"old-item\",\"file\":\"a.txt\",\"status\":\"skipped\"}\n",
    )
    .unwrap();

    let real = run_download(&server, "old-item", &joblog, &out, &[]);
    assert!(real.status.success(), "{real:?}");
    assert_eq!(fs::read(out.join("old-item/a.txt")).unwrap(), BODY);
    assert_eq!(requests_to(&server, "/download/").await, 1);
    let log = fs::read_to_string(&joblog).unwrap();
    assert!(
        log.lines()
            .last()
            .is_some_and(|l| l.contains("\"status\":\"ok\"")),
        "{log}"
    );
}

/// A file already on disk is recorded `skipped` with `bytes`, which resume
/// counts as done: the next run sends no request for the item.
#[tokio::test]
async fn a_file_found_on_disk_is_done_for_the_next_run() {
    let server = MockServer::start().await;
    mount_item(&server, "disk-item").await;
    let work = TempDir::new().unwrap();
    let joblog = work.path().join("jobs.jsonl");
    let out = work.path().join("out");

    // The file arrives through a run with another job log, then a run
    // with this one finds it on disk.
    let first = run_download(
        &server,
        "disk-item",
        &work.path().join("none.jsonl"),
        &out,
        &[],
    );
    assert!(first.status.success(), "{first:?}");
    fs::remove_file(work.path().join("none.jsonl")).unwrap();
    let second = run_download(&server, "disk-item", &joblog, &out, &[]);
    assert!(second.status.success(), "{second:?}");
    assert_eq!(requests_to(&server, "/download/").await, 1);
    let log = fs::read_to_string(&joblog).unwrap();
    assert!(
        log.contains("\"status\":\"skipped\"") && log.contains("\"bytes\":0"),
        "{log}"
    );

    let metadata_before = requests_to(&server, "/metadata/").await;
    let third = run_download(&server, "disk-item", &joblog, &out, &[]);
    assert!(third.status.success(), "{third:?}");
    assert_eq!(requests_to(&server, "/metadata/").await, metadata_before);
    assert_eq!(requests_to(&server, "/download/").await, 1);
}
