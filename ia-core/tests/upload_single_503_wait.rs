//! Review sweep 2026-11-30: the wait before re-sending a single PUT that
//! was answered 503 without `Retry-After`.

use std::io::Write;
use std::time::{Duration, Instant};

use ia_core::upload::{self, UploadOpts};
use ia_core::{IaClient, IaConfig};
use tempfile::NamedTempFile;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn test_client(server: &MockServer) -> IaClient {
    let host_port = server.uri().strip_prefix("http://").unwrap().to_string();
    let mut config = IaConfig::default();
    config.s3_access = Some("test-access".into());
    config.s3_secret = Some("test-secret".into());
    config.general.host = host_port;
    config.general.secure = false;
    IaClient::from_config_no_retry(config).unwrap()
}

/// Upload one small file to a server that answers every PUT with `status`
/// (no `Retry-After`) and whose `check_limit` always reports the rate
/// limit clear. Three retries, the standard schedule with 1 s bounds.
/// Returns the PUTs received and the time the upload took.
async fn always(status: u16, body: &str) -> (usize, Duration) {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/test-item/file.txt"))
        .respond_with(ResponseTemplate::new(status).set_body_string(body))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(query_param("check_limit", "1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"{"bucket":"test-item","over_limit":0}"#),
        )
        .mount(&server)
        .await;

    let mut f = NamedTempFile::new().unwrap();
    f.write_all(b"data").unwrap();
    let mut opts = UploadOpts::default();
    opts.verify = false;
    opts.checksum = false;
    opts.retries = 3;
    opts.retry_min_delay = Duration::from_secs(1);
    opts.retry_max_delay = Duration::from_secs(1);

    let started = Instant::now();
    let _ = upload::upload_file(
        &test_client(&server),
        "test-item",
        f.path(),
        "file.txt",
        &opts,
        true,
        true,
        None,
        None,
    )
    .await;
    let took = started.elapsed();
    let puts = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "PUT")
        .count();
    (puts, took)
}

/// docs/usage.md ("Retries"): the wait before each retry is the standard
/// schedule's, or what `Retry-After` says; after a 503 the upload also polls
/// `check_limit`. With full jitter on 1 s bounds, three waits come to about
/// 1.5 s; all three under 100 ms has a chance of about 1 in 6000.
#[tokio::test]
async fn a_503_without_retry_after_waits_the_standard_schedule_before_each_retry() {
    let (puts_500, took_500) = always(500, "<Error><Code>InternalError</Code></Error>").await;
    let (puts_503, took_503) = always(503, "Please reduce your request rate.").await;

    assert_eq!(puts_500, 4, "500: the first PUT and three retries");
    assert_eq!(puts_503, 4, "503: the first PUT and three retries");
    assert!(
        took_503 >= Duration::from_millis(100),
        "four PUTs answered 503 took {took_503:?}: re-sent with no wait once check_limit \
         reported clear (four PUTs answered 500 took {took_500:?})"
    );
}
