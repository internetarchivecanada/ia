//! `ia-cli download` stops the run when a download answers 429 with a
//! `Retry-After` above the 429 rule's cap (10 minutes), as the batch
//! commands do: the file that got the 429 fails, no further request is
//! sent, files and items not yet sent are not recorded, and the run says
//! why and exits 1.
//!
//! Every test runs with `-j 1`, so one file is in flight at a time, against
//! a server whose downloads all answer 429 with `Retry-After: 3601`: after
//! the first, no download request may be sent. Without the stop, each file
//! of each item was sent and failed in turn.
//!
//! All tests are hermetic: every request goes to a wiremock server.

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ITEMS: usize = 5;
const FILES: usize = 3;

/// Metadata for `item-1` … `item-ITEMS`, each with `FILES` files, and a
/// 429 asking for 3601 s on every download.
async fn server_throttling_downloads() -> MockServer {
    let server = MockServer::start().await;
    for n in 1..=ITEMS {
        let id = format!("item-{n}");
        let files: Vec<_> = (1..=FILES)
            .map(|f| json!({"name": format!("f{f}.txt"), "size": "5", "source": "original"}))
            .collect();
        Mock::given(method("GET"))
            .and(path(format!("/metadata/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "metadata": {"identifier": id},
                "files": files,
            })))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path_regex("^/download/"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3601"))
        .mount(&server)
        .await;
    server
}

/// `ia-cli --config-file <cfg> --insecure -H <host> -j 1 [--joblog <log>]
/// download --destdir <dir>/out <args>`.
fn run(dir: &TempDir, host: &str, joblog: Option<&Path>, args: &[&str]) -> Output {
    let cfg = dir.path().join("ia.ini");
    std::fs::write(&cfg, format!("[general]\nhost = {host}\nsecure = false\n")).unwrap();
    let mut cmd = assert_cmd::cargo_bin_cmd!("ia-cli");
    // The connection slot files go to the test target directory, never to
    // the user's cache.
    cmd.env(
        "IA_CACHE_DIR",
        concat!(env!("CARGO_TARGET_TMPDIR"), "/ia-cache"),
    )
    .env_remove("IA_ACCESS_KEY_ID")
    .env_remove("IA_SECRET_ACCESS_KEY")
    .env_remove("IA_CONFIG_FILE")
    .arg("--config-file")
    .arg(&cfg)
    .args(["--insecure", "-H", host, "-j", "1"]);
    if let Some(log) = joblog {
        cmd.arg("--joblog").arg(log);
    }
    cmd.arg("download")
        .arg("--destdir")
        .arg(dir.path().join("out"))
        .args(args)
        .timeout(Duration::from_secs(60))
        .output()
        .unwrap()
}

fn item_list(dir: &TempDir) -> std::path::PathBuf {
    let path = dir.path().join("items.txt");
    let ids: Vec<String> = (1..=ITEMS).map(|n| format!("item-{n}")).collect();
    std::fs::write(&path, ids.join("\n") + "\n").unwrap();
    path
}

/// The paths of the requests `server` received, in order.
async fn paths(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_string())
        .collect()
}

/// One download request sent, for one of item-1's files (which one goes
/// first is not fixed), and nothing after it: no other file, no other
/// item's metadata, no search page.
async fn assert_one_download(server: &MockServer) {
    let got = paths(server).await;
    let downloads: Vec<_> = got.iter().filter(|p| p.starts_with("/download/")).collect();
    assert_eq!(downloads.len(), 1, "{got:?}");
    assert!(downloads[0].starts_with("/download/item-1/"), "{got:?}");
    assert!(got.last().unwrap().starts_with("/download/"), "{got:?}");
    assert!(
        !got.iter().any(|p| p.starts_with("/metadata/item-2")),
        "{got:?}"
    );
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[tokio::test]
async fn a_batch_stops_after_the_first_over_cap_429() {
    let server = server_throttling_downloads().await;
    let host = server.uri().replace("http://", "");
    let dir = TempDir::new().unwrap();
    let joblog = dir.path().join("job.jsonl");
    let list = item_list(&dir);

    let output = run(
        &dir,
        &host,
        Some(&joblog),
        &["--itemlist", list.to_str().unwrap()],
    );

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("stopped: the server answered 429 asking to wait 3601s"),
        "{}",
        stderr(&output)
    );
    assert_one_download(&server).await;

    // The job log: item-1's failed file (the one that was sent), then the
    // item marked not done; nothing for its other files or any other item.
    let entries = ia_core::joblog::read(&joblog).unwrap();
    let sent = paths(&server)
        .await
        .into_iter()
        .find_map(|p| p.strip_prefix("/download/item-1/").map(str::to_string))
        .unwrap();
    let recorded: Vec<(&str, &str, &str)> = entries
        .iter()
        .map(|e| (e.item.as_str(), e.file.as_str(), e.status.as_str()))
        .collect();
    assert_eq!(
        recorded,
        vec![("item-1", sent.as_str(), "error"), ("item-1", "", "error")],
        "{entries:?}"
    );
    assert!(ia_core::joblog::items_fully_downloaded(&entries, "download").is_empty());
}

#[tokio::test]
async fn a_batch_stop_is_a_json_rate_limited_error() {
    let server = server_throttling_downloads().await;
    let host = server.uri().replace("http://", "");
    let dir = TempDir::new().unwrap();
    let list = item_list(&dir);

    let output = run(
        &dir,
        &host,
        None,
        &["--itemlist", list.to_str().unwrap(), "--json"],
    );

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let error = stderr(&output)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|v| v.get("error").is_some())
        .unwrap_or_else(|| panic!("no JSON error on stderr: {}", stderr(&output)));
    assert_eq!(error["error"]["code"], "rate_limited", "{error}");
    assert_eq!(error["error"]["retry_after"], 3601, "{error}");
    // Only item-1 is reported on stdout, with its stopped files.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let items: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|v| v.get("item").is_some())
        .collect();
    assert_eq!(items.len(), 1, "{stdout}");
    assert_eq!(items[0]["item"], "item-1");
    assert_eq!(items[0]["files_failed"], 1);
    assert_eq!(items[0]["files_stopped"], FILES - 1);
    assert_one_download(&server).await;
}

#[tokio::test]
async fn a_single_item_stops_after_the_first_over_cap_429() {
    let server = server_throttling_downloads().await;
    let host = server.uri().replace("http://", "");
    let dir = TempDir::new().unwrap();

    let output = run(&dir, &host, None, &["item-1"]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("stopped: the server answered 429 asking to wait 3601s"),
        "{}",
        stderr(&output)
    );
    assert_one_download(&server).await;
}

/// A run fed by a search reads no further page once it is stopped.
#[tokio::test]
async fn a_search_run_reads_no_page_after_the_stop() {
    let server = server_throttling_downloads().await;
    // Every page names item-1 and points to a next page.
    Mock::given(method("POST"))
        .and(path("/services/search/v1/scrape"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{"identifier": "item-1"}],
            "count": 1,
            "total": 100,
            "cursor": "next",
        })))
        .mount(&server)
        .await;
    let host = server.uri().replace("http://", "");
    let dir = TempDir::new().unwrap();

    let output = run(&dir, &host, None, &["--search", "collection:x"]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    // The search pages read before item-1 started are all there is.
    assert_one_download(&server).await;
}

/// One item whose metadata read is answered 429 over the cap: the run
/// says why it stopped, as a batch does, and sends no download.
#[tokio::test]
async fn a_single_item_metadata_429_over_the_cap_reports_the_stop() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/metadata/item-1"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3601"))
        .expect(1)
        .mount(&server)
        .await;
    let host = server.uri().replace("http://", "");
    let dir = TempDir::new().unwrap();

    let output = run(&dir, &host, None, &["item-1", "--json"]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let error = stderr(&output)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|v| v.get("error").is_some())
        .unwrap_or_else(|| panic!("no JSON error on stderr: {}", stderr(&output)));
    assert_eq!(error["error"]["code"], "rate_limited", "{error}");
    assert_eq!(error["error"]["retry_after"], 3601, "{error}");
    server.verify().await;
}
