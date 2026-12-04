//! Tests for the bandwidth test. Every request goes to a loopback HTTP/1.1
//! server bound to 127.0.0.1 that answers the way the IA-S3 `?bw` page's
//! script expects the endpoint to answer, and can misbehave on request.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::*;

// ─── Loopback server ─────────────────────────────────────────────────────

/// One request as the server saw it.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body_len: u64,
    /// When the request line arrived.
    at: std::time::Instant,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The `bytes=` of a download request.
    fn down_bytes(&self) -> Option<u64> {
        self.target
            .split_once("bwtest=down&bytes=")
            .and_then(|(_, n)| n.parse().ok())
    }

    fn is_up(&self) -> bool {
        self.target.ends_with("?bwtest=up")
    }

    /// The bytes this request asked the server to move.
    fn requested(&self) -> u64 {
        if self.is_up() {
            self.header("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
        } else {
            self.down_bytes().unwrap_or(0)
        }
    }
}

/// What the server does with one request.
#[derive(Clone, Debug)]
enum Reply {
    /// Answer the request as the endpoint would.
    Normal,
    /// A bodiless answer with this status and these headers.
    Status(u16, Vec<(&'static str, String)>),
    /// A download answer with `extra` bytes more (or fewer) than asked,
    /// with or without a `Content-Length`.
    Download { extra: i64, with_length: bool },
    /// Send `n` bytes of the body (download) or read the body (upload),
    /// then go silent without closing.
    Stall { after: u64 },
    /// Send the download body at this many bytes per second.
    Slow { bytes_per_second: u64 },
    /// Answer an upload with a body that is not JSON.
    NotJson,
    /// Read an upload body at this many bytes per second.
    SlowRead { bytes_per_second: u64 },
}

struct Server {
    addr: std::net::SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn client(&self) -> IaClient {
        client_for(&self.addr.to_string(), None)
    }
}

fn client_for(host: &str, access: Option<&str>) -> IaClient {
    let mut config = crate::IaConfig::default();
    config.general.host = host.to_string();
    config.general.secure = false;
    config.s3_access = access.map(str::to_string);
    config.s3_secret = access.map(|_| "test-secret".to_string());
    IaClient::from_config(config).unwrap()
}

/// Start a server whose answer to the `i`th request (counted from 0) is
/// `script(i, &seen)`.
async fn serve<F>(script: F) -> Server
where
    F: Fn(usize, &Seen) -> Reply + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let count = Arc::new(AtomicUsize::new(0));
    let script = Arc::new(script);
    let seen_c = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let seen = seen_c.clone();
            let script = script.clone();
            let index = count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let _ = handle(stream, index, seen, script.as_ref()).await;
            });
        }
    });
    Server { addr, seen }
}

async fn handle<F>(
    stream: TcpStream,
    index: usize,
    seen: Arc<Mutex<Vec<Seen>>>,
    script: &F,
) -> std::io::Result<()>
where
    F: Fn(usize, &Seen) -> Reply,
{
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let at = std::time::Instant::now();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).await?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut request = Seen {
        method,
        target,
        headers,
        body_len: 0,
        at,
    };
    let reply = script(index, &request);
    let content_length: u64 = request
        .header("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    // An upload that stalls reads nothing and answers nothing.
    if request.is_up() {
        if let Reply::Stall { .. } = reply {
            seen.lock().unwrap().push(request);
            tokio::time::sleep(Duration::from_secs(600)).await;
            return Ok(());
        }
    }

    // Read (and count) the whole body before answering, as a server would.
    let started = std::time::Instant::now();
    let mut left = content_length;
    let mut buf = vec![0u8; 64 * 1024];
    let read_rate = match reply {
        Reply::SlowRead { bytes_per_second } => Some(bytes_per_second),
        _ => None,
    };
    while left > 0 {
        let mut want = buf.len().min(left as usize);
        if let Some(r) = read_rate {
            want = want.min((r / 10).max(1) as usize);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let n = reader.read(&mut buf[..want]).await?;
        if n == 0 {
            break;
        }
        left -= n as u64;
        request.body_len += n as u64;
    }
    let body_len = request.body_len;
    let asked = request.down_bytes().unwrap_or(0);
    let is_up = request.is_up();
    seen.lock().unwrap().push(request);
    let mut stream = reader.into_inner();

    match reply {
        Reply::Status(code, headers) => {
            let mut head = format!("HTTP/1.1 {code} Status\r\ncontent-length: 0\r\n");
            for (k, v) in headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("connection: close\r\n\r\n");
            stream.write_all(head.as_bytes()).await?;
        }
        Reply::NotJson => {
            let body = "<html>not the test</html>";
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await?;
            stream.write_all(body.as_bytes()).await?;
        }
        _ if is_up => {
            let body = format!(
                "{{\"bytes\": {body_len}, \"time\": {:.6}}}",
                started.elapsed().as_secs_f64()
            );
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await?;
            stream.write_all(body.as_bytes()).await?;
        }
        Reply::Normal | Reply::SlowRead { .. } => {
            send_body(&mut stream, asked, asked, true, None).await?
        }
        Reply::Download { extra, with_length } => {
            let n = (asked as i64 + extra).max(0) as u64;
            // A short body declares the full length and then ends early.
            let declared = if extra < 0 { asked } else { n };
            send_body(&mut stream, declared, n, with_length, None).await?
        }
        Reply::Slow { bytes_per_second } => {
            send_body(&mut stream, asked, asked, true, Some(bytes_per_second)).await?
        }
        Reply::Stall { after } => {
            let head =
                format!("HTTP/1.1 200 OK\r\ncontent-length: {asked}\r\nconnection: close\r\n\r\n");
            stream.write_all(head.as_bytes()).await?;
            stream.write_all(&vec![0u8; after as usize]).await?;
            stream.flush().await?;
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
    }
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn send_body(
    stream: &mut TcpStream,
    declared: u64,
    actual: u64,
    with_length: bool,
    rate: Option<u64>,
) -> std::io::Result<()> {
    let mut head = String::from("HTTP/1.1 200 OK\r\n");
    if with_length {
        head.push_str(&format!("content-length: {declared}\r\n"));
    }
    head.push_str("connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    let chunk = vec![0u8; 256 * 1024];
    let mut left = actual;
    while left > 0 {
        let n = (chunk.len() as u64).min(left) as usize;
        let n = match rate {
            Some(r) => n.min((r / 10).max(1) as usize),
            None => n,
        };
        stream.write_all(&chunk[..n]).await?;
        left -= n as u64;
        if rate.is_some() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    Ok(())
}

/// Limits shrunk so a test of the time rules takes seconds, not minutes.
/// The byte cap is not part of `Limits` and cannot be shrunk.
fn short_limits() -> Limits {
    Limits {
        target: Duration::from_millis(1500),
        last_start: Duration::from_millis(1400),
        deadline: Duration::from_secs(2),
        wall_cap: Duration::from_secs(20),
    }
}

async fn run_test(client: &IaClient, opts: SpeedtestOpts, limits: Limits) -> SpeedtestReport {
    run(client, opts, &|_| {}, std::future::pending(), limits)
        .await
        .unwrap()
}

// ─── The 1 GB cap, without a server ──────────────────────────────────────

/// Drive the ramp and the budget as the HTTP loop does, on a link so fast
/// that every request completes in no time, and return the sizes sent.
/// `fail_every` makes every `fail_every`th request fail and be resent.
fn simulate(share: u64, fail_every: Option<usize>) -> Vec<u64> {
    let mut budget = Budget::new(share);
    let mut sizes = Vec::new();
    let mut want = FIRST_REQUEST;
    while let Some(n) = budget.take(want) {
        sizes.push(n);
        if fail_every.is_some_and(|k| sizes.len() % k == 0) {
            want = n; // resent at the same size, from the budget again
            continue;
        }
        want = next_size(n, f64::INFINITY, Duration::ZERO, Limits::FIXED.target);
    }
    sizes
}

#[test]
fn one_direction_moves_at_most_one_gigabyte() {
    let sizes = simulate(share_for(1), None);
    let total: u64 = sizes.iter().sum();
    // Fails if the cap is exceeded by a single byte.
    assert!(total <= 1_000_000_000, "total {total}");
    // On an infinitely fast link the ramp uses all of it, and no more.
    assert_eq!(total, 1_000_000_000);
    assert_eq!(
        sizes,
        vec![250_000, 2_000_000, 16_000_000, 128_000_000, 853_750_000]
    );
}

#[test]
fn both_directions_share_one_gigabyte() {
    assert_eq!(share_for(2), 500_000_000);
    let down: u64 = simulate(share_for(2), None).iter().sum();
    let up: u64 = simulate(share_for(2), None).iter().sum();
    assert!(down + up <= 1_000_000_000, "total {}", down + up);
    assert_eq!(down, 500_000_000);
    assert_eq!(up, 500_000_000);
}

#[test]
fn retries_draw_from_the_budget_and_never_exceed_it() {
    for k in [1, 2, 3] {
        let total: u64 = simulate(share_for(1), Some(k)).iter().sum();
        assert!(total <= 1_000_000_000, "fail_every {k}: total {total}");
    }
}

#[test]
fn budget_refuses_a_request_below_the_floor() {
    let mut budget = Budget::new(600_000);
    assert_eq!(budget.take(400_000), Some(400_000));
    // 200,000 left, below the 250,000-byte floor.
    assert_eq!(budget.take(1), None);
    let mut budget = Budget::new(1_000_000);
    assert_eq!(budget.take(5_000_000), Some(1_000_000));
    assert_eq!(budget.take(250_000), None);
}

#[test]
fn ramp_grows_eightfold_then_fills_the_time_left() {
    let target = Duration::from_secs(15);
    assert_eq!(
        next_size(250_000, f64::INFINITY, Duration::ZERO, target),
        2_000_000
    );
    // 1 MB/s with 10 s left: 0.8 × 10 MB.
    assert_eq!(
        next_size(2_000_000, 1_000_000.0, Duration::from_secs(5), target),
        8_000_000
    );
    // Never below one byte, even with no time left.
    assert_eq!(
        next_size(2_000_000, 1.0, Duration::from_secs(15), target),
        1
    );
}

// ─── Against the loopback server ─────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn full_run_stays_within_one_gigabyte_on_the_wire() {
    // The server answers at loopback speed, so the ramp reaches the cap.
    let server = serve(|_, _| Reply::Normal).await;
    let report = run_test(&server.client(), SpeedtestOpts::both(), Limits::FIXED).await;
    let seen = server.seen();
    let on_wire: u64 = seen.iter().map(Seen::requested).sum();
    // Fails if the run asks the server for a single byte over the cap.
    assert!(on_wire <= 1_000_000_000, "requested {on_wire}");
    assert_eq!(report.total_bytes, on_wire);
    let down = report.download.as_ref().unwrap();
    let up = report.upload.as_ref().unwrap();
    assert!(down.total_bytes <= 500_000_000);
    assert!(up.total_bytes <= 500_000_000);
    assert!(down.rate.is_some() && up.rate.is_some());
    assert!(down.error.is_none() && up.error.is_none(), "{report:?}");
    assert!(report.succeeded());
    // Download first, then upload.
    let first_up = seen.iter().position(Seen::is_up).unwrap();
    assert!(seen[..first_up].iter().all(|s| !s.is_up()));
    assert!(seen[first_up..].iter().all(Seen::is_up));
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_are_puts_with_exact_lengths_and_no_credentials() {
    let server = serve(|_, _| Reply::Normal).await;
    let client = client_for(&server.addr.to_string(), Some("TESTKEY"));
    let report = run_test(&client, SpeedtestOpts::both(), short_limits()).await;
    assert!(report.succeeded(), "{report:?}");
    let seen = server.seen();
    assert_eq!(seen[0].target, "/?bwtest=down&bytes=250000");
    for s in &seen {
        assert_eq!(s.method, "PUT", "{s:?}");
        assert!(s.header("authorization").is_none(), "{s:?}");
        assert!(s.header("transfer-encoding").is_none(), "{s:?}");
        let ua = s.header("user-agent").unwrap();
        assert!(ua.starts_with("ia/"), "{ua}");
        assert!(ua.contains("; TESTKEY)"), "{ua}");
        if s.is_up() {
            assert_eq!(s.requested(), s.body_len, "{s:?}");
        } else {
            assert_eq!(s.header("content-length"), Some("0"), "{s:?}");
        }
    }
    let up = report.upload.unwrap();
    let best = up.rate.unwrap();
    assert!(!best.cut_off);
    // The server's own count travels with each upload sample.
    assert!(up
        .requests
        .iter()
        .all(|r| r.server_bytes == Some(r.requested)));
}

#[tokio::test]
async fn archive_org_maps_to_the_s3_host() {
    let client = client_for("archive.org", None);
    assert_eq!(s3_host(&client), "s3.us.archive.org");
    let client = client_for("127.0.0.1:9", None);
    assert_eq!(s3_host(&client), "127.0.0.1:9");
}

#[tokio::test]
async fn both_directions_off_is_refused_before_any_request() {
    let server = serve(|_, _| Reply::Normal).await;
    let opts = SpeedtestOpts {
        download: false,
        upload: false,
    };
    let err = run(
        &server.client(),
        opts,
        &|_| {},
        std::future::pending(),
        Limits::FIXED,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, IaError::InvalidArgument(_)), "{err:?}");
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn only_upload_runs_only_upload_with_the_whole_budget() {
    let server = serve(|_, _| Reply::Normal).await;
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Upload),
        short_limits(),
    )
    .await;
    assert!(report.download.is_none());
    assert!(report.upload.as_ref().unwrap().rate.is_some());
    assert!(server.seen().iter().all(Seen::is_up));
}

#[tokio::test]
async fn a_body_longer_than_asked_fails_the_request_and_is_not_counted() {
    // No Content-Length, one byte too many, every time.
    let server = serve(|_, _| Reply::Download {
        extra: 1,
        with_length: false,
    })
    .await;
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Download),
        short_limits(),
    )
    .await;
    let down = report.download.unwrap();
    assert!(down.rate.is_none());
    assert!(down.error.is_some());
    assert_eq!(down.requests.len(), ATTEMPTS as usize);
    for r in &down.requests {
        assert_eq!(r.outcome, Outcome::Failed);
        assert!(r.bytes <= r.requested, "{r:?}");
    }
    // Each retry drew the same size from the budget again.
    assert_eq!(down.total_bytes, 3 * FIRST_REQUEST);
}

#[tokio::test]
async fn a_wrong_content_length_fails_the_request() {
    let server = serve(|i, _| {
        if i == 0 {
            Reply::Download {
                extra: 1,
                with_length: true,
            }
        } else {
            Reply::Normal
        }
    })
    .await;
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Download),
        short_limits(),
    )
    .await;
    let down = report.download.unwrap();
    assert_eq!(down.requests[0].outcome, Outcome::Failed);
    assert_eq!(down.requests[1].requested, FIRST_REQUEST);
    assert_eq!(down.requests[1].outcome, Outcome::Ok);
    assert!(down.rate.is_some());
}

#[tokio::test]
async fn a_short_body_fails_the_request_and_is_resent() {
    let server = serve(|i, _| {
        if i == 0 {
            Reply::Download {
                extra: -1,
                with_length: true,
            }
        } else {
            Reply::Normal
        }
    })
    .await;
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Download),
        short_limits(),
    )
    .await;
    let down = report.download.unwrap();
    assert_eq!(down.requests[0].outcome, Outcome::Failed);
    assert_eq!(down.requests[1].requested, FIRST_REQUEST);
    assert_eq!(down.requests[1].outcome, Outcome::Ok);
    assert!(down.rate.is_some());
}

#[tokio::test]
async fn retry_after_is_waited_and_not_counted_as_transfer_time() {
    let server = serve(|i, _| {
        if i == 0 {
            Reply::Status(429, vec![("retry-after", "2".into())])
        } else {
            Reply::Normal
        }
    })
    .await;
    let started = std::time::Instant::now();
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Download),
        short_limits(),
    )
    .await;
    assert!(started.elapsed() >= Duration::from_secs(2));
    let down = report.download.unwrap();
    assert_eq!(down.requests[0].outcome, Outcome::Failed);
    assert_eq!(down.requests[1].outcome, Outcome::Ok);
    // The ramp still ran after the wait: the 2 s wait did not use up the
    // 1.4 s of transfer time.
    assert!(down.requests.len() > 2, "{down:?}");
    assert!(down.rate.is_some());
}

#[tokio::test]
async fn a_long_retry_after_ends_the_direction_with_an_error() {
    let server = serve(|i, s| {
        if s.is_up() || i > 0 {
            Reply::Normal
        } else {
            Reply::Status(503, vec![("retry-after", "3600".into())])
        }
    })
    .await;
    let started = std::time::Instant::now();
    let report = run_test(&server.client(), SpeedtestOpts::both(), short_limits()).await;
    assert!(started.elapsed() < Duration::from_secs(30));
    let down = report.download.as_ref().unwrap();
    let err = down.error.as_ref().unwrap().to_string();
    assert!(err.contains("3600"), "{err}");
    assert!(down.rate.is_none());
    // The other direction still runs, and the run as a whole failed.
    assert!(report.upload.as_ref().unwrap().rate.is_some());
    assert!(!report.succeeded());
}

#[tokio::test]
async fn a_client_error_is_not_retried() {
    let server = serve(|_, _| Reply::Status(404, vec![])).await;
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Download),
        short_limits(),
    )
    .await;
    assert_eq!(server.seen().len(), 1);
    let err = report.download.unwrap().error.unwrap();
    assert!(matches!(err, IaError::Http { status: 404, .. }), "{err:?}");
}

#[tokio::test]
async fn a_redirect_is_an_error_and_is_not_followed() {
    let server = serve(|_, _| {
        Reply::Status(
            302,
            vec![("location", "http://127.0.0.1:9/elsewhere".into())],
        )
    })
    .await;
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Upload),
        short_limits(),
    )
    .await;
    assert_eq!(server.seen().len(), 1);
    let err = report.upload.unwrap().error.unwrap().to_string();
    assert!(err.contains("http://127.0.0.1:9/elsewhere"), "{err}");
}

#[tokio::test]
async fn an_upload_answer_that_is_not_the_test_is_an_error() {
    let server = serve(|_, _| Reply::NotJson).await;
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Upload),
        short_limits(),
    )
    .await;
    assert_eq!(server.seen().len(), 1);
    let up = report.upload.unwrap();
    assert!(up.rate.is_none());
    assert!(up.error.is_some());
}

#[tokio::test]
async fn a_stalled_download_fails_with_no_data_moved_and_upload_still_runs() {
    let server = serve(|_, s| {
        if s.is_up() {
            Reply::Normal
        } else {
            Reply::Stall { after: 0 }
        }
    })
    .await;
    let report = run_test(&server.client(), SpeedtestOpts::both(), short_limits()).await;
    let down = report.download.unwrap();
    let err = down.error.unwrap().to_string();
    assert!(err.contains("no data moved"), "{err}");
    assert!(report.upload.unwrap().rate.is_some());
}

#[tokio::test]
async fn a_stalled_upload_is_cut_off_at_the_deadline() {
    let server = serve(|_, _| Reply::Stall { after: 0 }).await;
    let started = std::time::Instant::now();
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Upload),
        short_limits(),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(10));
    let up = report.upload.unwrap();
    assert_eq!(up.requests.len(), 1);
    assert_eq!(up.requests[0].outcome, Outcome::CutOff);
    // The body sat in a send buffer the server never read: no rate.
    assert_eq!(up.requests[0].bytes, 0);
    assert!(up.rate.is_none());
    let err = up.error.unwrap().to_string();
    assert!(err.contains("server stopped reading"), "{err}");
    // The count is what the client handed over, not what the server got,
    // and the message says so.
    assert!(err.contains("bytes were handed to the connection"), "{err}");
    assert!(!err.contains("bytes were sent"), "{err}");
}

#[tokio::test]
async fn a_cut_off_request_is_the_result_only_when_nothing_completed() {
    // 50 kB/s: the first 250,000-byte request needs 5 s, past the 2 s deadline.
    let server = serve(|_, _| Reply::Slow {
        bytes_per_second: 50_000,
    })
    .await;
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Download),
        short_limits(),
    )
    .await;
    let down = report.download.unwrap();
    assert!(down.error.is_none(), "{down:?}");
    let rate = down.rate.unwrap();
    assert!(rate.cut_off);
    assert!(rate.bytes > 0 && rate.bytes < FIRST_REQUEST);
    assert_eq!(down.requests.last().unwrap().outcome, Outcome::CutOff);
}

#[test]
fn a_completed_request_beats_a_larger_cut_off_one() {
    let samples = vec![
        RequestSample::new(250_000, 250_000, 0.1, Outcome::Ok),
        RequestSample::new(2_000_000, 1_900_000, 1.0, Outcome::CutOff),
    ];
    let rate = best_rate(&samples).unwrap();
    assert!(!rate.cut_off);
    assert_eq!(rate.bytes, 250_000);
    // Among completed requests the one that moved the most wins.
    let samples = vec![
        RequestSample::new(250_000, 250_000, 0.1, Outcome::Ok),
        RequestSample::new(2_000_000, 2_000_000, 0.5, Outcome::Ok),
        RequestSample::new(1_000_000, 1_000_000, 0.1, Outcome::Ok),
    ];
    assert_eq!(best_rate(&samples).unwrap().bytes, 2_000_000);
    assert!((best_rate(&samples).unwrap().bytes_per_second - 4_000_000.0).abs() < 1.0);
}

#[tokio::test]
async fn cancelling_returns_what_completed_and_sends_nothing_more() {
    let notify = Arc::new(tokio::sync::Notify::new());
    let n2 = notify.clone();
    // The second request stalls and tells the test to cancel.
    let server = serve(move |i, _| {
        if i == 0 {
            Reply::Normal
        } else {
            n2.notify_one();
            Reply::Stall { after: 0 }
        }
    })
    .await;
    let cancel = async move { notify.notified().await };
    let report = run(
        &server.client(),
        SpeedtestOpts::both(),
        &|_| {},
        cancel,
        Limits::FIXED,
    )
    .await
    .unwrap();
    assert!(report.interrupted);
    assert!(!report.succeeded());
    assert!(report.upload.is_none());
    let down = report.download.unwrap();
    // The completed request, and the one in flight, recorded as cut off.
    assert_eq!(down.requests.len(), 2);
    assert_eq!(down.requests[0].outcome, Outcome::Ok);
    assert_eq!(down.requests[1].outcome, Outcome::CutOff);
    let requested: u64 = down.requests.iter().map(|r| r.requested).sum();
    assert_eq!(down.total_bytes, requested);
    assert_eq!(report.total_bytes, requested);
    assert_eq!(server.seen().len(), 2);
}

#[tokio::test]
async fn a_cancel_already_pending_sends_nothing() {
    let server = serve(|_, _| Reply::Normal).await;
    let report = run(
        &server.client(),
        SpeedtestOpts::both(),
        &|_| {},
        std::future::ready(()),
        Limits::FIXED,
    )
    .await
    .unwrap();
    assert!(report.interrupted);
    assert!(report.download.is_none() && report.upload.is_none());
    assert_eq!(report.total_bytes, 0);
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn running_out_of_retries_reports_the_last_failure() {
    // Every request fails with a 503 and no Retry-After.
    let server = serve(|_, _| Reply::Status(503, vec![])).await;
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Download),
        short_limits(),
    )
    .await;
    let down = report.download.unwrap();
    assert_eq!(down.requests.len(), ATTEMPTS as usize);
    let err = down.error.unwrap();
    assert!(matches!(err, IaError::Http { status: 503, .. }), "{err:?}");
}

#[tokio::test]
async fn progress_reports_bytes_moved_per_direction() {
    let server = serve(|_, _| Reply::Normal).await;
    let calls = Mutex::new(Vec::new());
    let progress = |p: SpeedtestProgress| calls.lock().unwrap().push((p.direction, p.bytes));
    let report = run(
        &server.client(),
        SpeedtestOpts::both(),
        &progress,
        std::future::pending(),
        short_limits(),
    )
    .await
    .unwrap();
    let calls = calls.into_inner().unwrap();
    let last_down = calls.iter().rfind(|(d, _)| *d == Direction::Download);
    let moved: u64 = report
        .download
        .unwrap()
        .requests
        .iter()
        .map(|r| r.bytes)
        .sum();
    assert_eq!(last_down.map(|(_, n)| *n), Some(moved));
    assert!(calls.iter().any(|(d, _)| *d == Direction::Upload));
}

#[tokio::test]
async fn progress_reports_bytes_requested_per_direction() {
    let server = serve(|_, _| Reply::Normal).await;
    let calls = Mutex::new(Vec::new());
    let progress = |p: SpeedtestProgress| calls.lock().unwrap().push(p);
    let report = run(
        &server.client(),
        SpeedtestOpts::both(),
        &progress,
        std::future::pending(),
        short_limits(),
    )
    .await
    .unwrap();
    let calls = calls.into_inner().unwrap();
    for dir in [report.download.unwrap(), report.upload.unwrap()] {
        let mine: Vec<&SpeedtestProgress> = calls
            .iter()
            .filter(|p| p.direction == dir.direction)
            .collect();
        assert!(!mine.is_empty(), "{:?}", dir.direction);
        for p in &mine {
            assert!(p.bytes <= p.requested, "{p:?}");
        }
        for w in mine.windows(2) {
            assert!(w[0].requested <= w[1].requested, "{:?}", w);
        }
        assert_eq!(mine.last().map(|p| p.requested), Some(dir.total_bytes));
    }
}

#[test]
fn upload_block_is_one_megabyte_and_not_constant() {
    let block = random_block();
    assert_eq!(block.len(), 1_000_000);
    let zeros = block.iter().filter(|b| **b == 0).count();
    assert!(zeros < 10_000, "{zeros} zero bytes");
}

#[tokio::test]
async fn a_slow_uplink_is_reported_as_too_slow_to_measure() {
    // 50 kB/s: the first 250,000-byte upload needs 5 s, past the 2 s deadline.
    let server = serve(|_, _| Reply::SlowRead {
        bytes_per_second: 50_000,
    })
    .await;
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Upload),
        short_limits(),
    )
    .await;
    let up = report.upload.unwrap();
    assert!(up.rate.is_none());
    assert_eq!(up.requests[0].outcome, Outcome::CutOff);
    let err = up.error.unwrap().to_string();
    assert!(err.contains("too slow to measure"), "{err}");
    assert!(!err.contains("no data moved"), "{err}");
}

#[tokio::test]
async fn retry_after_zero_resends_at_once() {
    // Two 429s with `Retry-After: 0`, then a normal answer. The shared rule
    // (`retry::wait_before_retry`) honours 0 as given: no backoff draw.
    let server = serve(|i, _| {
        if i < 2 {
            Reply::Status(429, vec![("retry-after", "0".into())])
        } else {
            Reply::Normal
        }
    })
    .await;
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Download),
        short_limits(),
    )
    .await;
    let seen = server.seen();
    // Without `Retry-After` the standard backoff would wait a uniform draw
    // up to 1 s, then up to 2 s; 500 ms leaves room for a loaded runner.
    for pair in seen[..3].windows(2) {
        let gap = pair[1].at.duration_since(pair[0].at);
        assert!(gap < Duration::from_millis(500), "gap {gap:?}");
    }
    let down = report.download.unwrap();
    assert_eq!(down.requests[0].outcome, Outcome::Failed);
    assert_eq!(down.requests[1].outcome, Outcome::Failed);
    assert_eq!(down.requests[2].outcome, Outcome::Ok);
    // Each resend drew from the budget again.
    assert_eq!(down.requests[2].requested, FIRST_REQUEST);
    assert!(down.rate.is_some());
}

#[tokio::test]
async fn the_wall_cap_ends_retry_waits() {
    // Every answer is a 503 asking for 2 s; the cap is 3 s, so the second
    // wait would cross it.
    let server = serve(|_, _| Reply::Status(503, vec![("retry-after", "2".into())])).await;
    let limits = Limits {
        wall_cap: Duration::from_secs(3),
        ..short_limits()
    };
    let started = std::time::Instant::now();
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Download),
        limits,
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(server.seen().len(), 2);
    let err = report.download.unwrap().error.unwrap().to_string();
    assert!(err.contains("gave up after 3 s"), "{err}");
}

#[tokio::test]
async fn the_wall_cap_cuts_off_a_request_before_the_deadline() {
    // Headers, then nothing; the cap (1 s) comes before the deadline (10 s).
    let server = serve(|_, _| Reply::Stall { after: 0 }).await;
    let limits = Limits {
        deadline: Duration::from_secs(10),
        wall_cap: Duration::from_secs(1),
        ..short_limits()
    };
    let started = std::time::Instant::now();
    let report = run_test(
        &server.client(),
        SpeedtestOpts::only(Direction::Download),
        limits,
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(3));
    let down = report.download.unwrap();
    assert_eq!(down.requests[0].outcome, Outcome::CutOff);
    let err = down.error.unwrap().to_string();
    assert!(err.contains("no result within 1 s"), "{err}");
}
