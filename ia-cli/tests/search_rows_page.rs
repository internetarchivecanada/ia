//! `ia-cli search QUERY -p rows=N` / `-p page=N` use the paged search
//! (`GET /advancedsearch.php`), as the Python tool does, instead of sending
//! `rows` to the scrape endpoint, which refuses it with a 400 (issue #241).
//!
//! Hermetic: every request goes to a wiremock server.

use std::fs;

use assert_cmd::Command;
use serde_json::json;
use tempfile::NamedTempFile;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn empty_config() -> NamedTempFile {
    let f = NamedTempFile::new().unwrap();
    fs::write(f.path(), "[general]\nhost = 127.0.0.1:1\n").unwrap();
    f
}

fn ia(server: &MockServer, config: &NamedTempFile) -> Command {
    let mut cmd = assert_cmd::cargo_bin_cmd!("ia-cli");
    cmd.arg("--config-file")
        .arg(config.path())
        .env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY")
        .args(["--insecure", "-H", &server.uri().replace("http://", "")]);
    cmd
}

/// Scrape answers 400 to `rows`, as the live endpoint does; the test fails if
/// the command sends anything there.
async fn mount_scrape_refusing_rows(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/services/search/v1/scrape"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "invalid request parameter rows.",
            "errorType": "InvalidArgumentException"
        })))
        .expect(0)
        .mount(server)
        .await;
}

#[tokio::test]
async fn rows_goes_to_the_paged_search_with_the_other_parameters() {
    let server = MockServer::start().await;
    mount_scrape_refusing_rows(&server).await;
    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .and(query_param("q", "all:1"))
        .and(query_param("rows", "1"))
        .and(query_param("page", "1"))
        .and(query_param("service", "metadata__dark"))
        .and(query_param("scope", "dark"))
        .and(query_param("output", "json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "response": {"numFound": 5, "start": 0, "docs": [{"identifier": "dark-item"}]}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let cfg = empty_config();
    let out = ia(&server, &cfg)
        .args([
            "search",
            "all:1",
            "-p",
            "service=metadata__dark",
            "-p",
            "scope=dark",
            "-p",
            "rows=1",
            "--json",
        ])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines, vec![json!({"identifier": "dark-item"})]);
}

#[tokio::test]
async fn page_and_rows_select_that_page() {
    let server = MockServer::start().await;
    mount_scrape_refusing_rows(&server).await;
    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .and(query_param("rows", "1"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "response": {"numFound": 5, "start": 1, "docs": [{"identifier": "second"}]}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let cfg = empty_config();
    let out = ia(&server, &cfg)
        .args([
            "search",
            "nasa",
            "-p",
            "page=2",
            "-p",
            "rows=1",
            "--itemlist",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "second\n");
}

#[tokio::test]
async fn page_without_rows_sends_no_rows() {
    let server = MockServer::start().await;
    mount_scrape_refusing_rows(&server).await;
    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .and(query_param("page", "3"))
        .and(query_param_is_missing("rows"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "response": {"numFound": 2, "start": 0, "docs": [{"identifier": "a"}, {"identifier": "b"}]}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let cfg = empty_config();
    let out = ia(&server, &cfg)
        .args(["search", "nasa", "-p", "page=3", "--itemlist"])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "a\nb\n");
}

#[tokio::test]
async fn rows_with_num_found_counts_with_the_paged_search() {
    let server = MockServer::start().await;
    mount_scrape_refusing_rows(&server).await;
    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .and(query_param("scope", "all"))
        .and(query_param("rows", "0"))
        .and(query_param_is_missing("page"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "response": {"numFound": 623992, "start": 0, "docs": []}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let cfg = empty_config();
    let out = ia(&server, &cfg)
        .args([
            "search",
            "nasa",
            "-p",
            "scope=all",
            "-p",
            "rows=1",
            "--num-found",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "623992\n");

    // The count asks for no documents: `rows=0` only, not the page's `rows=1`.
    let requests = server.received_requests().await.unwrap();
    let query = requests[0].url.query().unwrap_or_default().to_string();
    assert_eq!(
        query.matches("rows=").count(),
        1,
        "rows sent twice: {query}"
    );
}

/// Without `rows` or `page` the bare form still posts to scrape.
#[tokio::test]
async fn without_rows_or_page_the_bare_form_still_scrapes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/services/search/v1/scrape"))
        .and(query_param("scope", "all"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{"identifier": "scraped"}],
            "total": 1
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let cfg = empty_config();
    let out = ia(&server, &cfg)
        .args(["search", "nasa", "-p", "scope=all", "--itemlist"])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "scraped\n");
}

/// `-f` and `-s` go to the paged search as `fl[]` (with `identifier` added,
/// which the server otherwise leaves out) and `sort[]`.
#[tokio::test]
async fn fields_and_sort_go_with_the_paged_search() {
    let server = MockServer::start().await;
    mount_scrape_refusing_rows(&server).await;
    Mock::given(method("GET"))
        .and(path("/advancedsearch.php"))
        .and(query_param("fl[]", "title,identifier"))
        .and(query_param("sort[]", "downloads desc"))
        .and(query_param("rows", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "response": {"numFound": 9, "start": 0, "docs": [
                {"identifier": "a", "title": "A"},
                {"identifier": "b", "title": "B"}
            ]}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let cfg = empty_config();
    let out = ia(&server, &cfg)
        .args([
            "search",
            "nasa",
            "-p",
            "rows=2",
            "-f",
            "title",
            "-s",
            "downloads desc",
            "--itemlist",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "a\nb\n");
}
