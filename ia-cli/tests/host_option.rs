//! The global `-H`/`--host` option reaches `ia-cli config login`, `check`,
//! `whoami` and `ia-cli search fts` (#236).
//!
//! Hermetic: the config file names a closed loopback port (`127.0.0.1:1`)
//! for both `host` and `fts_host`, so a request that ignores `--host` fails
//! locally instead of reaching archive.org. `--host` names a wiremock server.
//! Credentials are fake and the config file and `HOME` are temporary.

use std::path::PathBuf;

use serde_json::json;
use tempfile::TempDir;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CLOSED: &str = "127.0.0.1:1";

/// A temporary directory holding `ia.ini` that points every host at a
/// closed port. `secure` is written as given.
fn config_dir(secure: bool) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let ini = dir.path().join("ia.ini");
    std::fs::write(
        &ini,
        format!(
            "[general]\nhost = {CLOSED}\nfts_host = {CLOSED}\nsecure = {secure}\n\n\
             [s3]\naccess = fakeaccess\nsecret = fakesecret\n"
        ),
    )
    .unwrap();
    (dir, ini)
}

fn host_of(server: &MockServer) -> String {
    server.uri().replace("http://", "")
}

fn run(dir: &TempDir, ini: &PathBuf, args: &[&str]) -> std::process::Output {
    let mut full = vec!["--config-file", ini.to_str().unwrap()];
    full.extend_from_slice(args);
    assert_cmd::cargo_bin_cmd!("ia-cli")
        .env("HOME", dir.path())
        .env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY")
        .env_remove("IA_CONFIG_FILE")
        .args(&full)
        .output()
        .unwrap()
}

async fn mount_whoami(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/services/user.php"))
        .and(query_param("op", "whoami"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "value": {"username": "user@example.com", "screenname": "testuser", "itemname": "@testuser"}
        })))
        .expect(1)
        .mount(server)
        .await;
}

fn assert_success(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn config_login_sends_to_the_host_option() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/services/xauthn/"))
        .and(query_param("op", "login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "values": {
                "s3": {"access": "newaccess", "secret": "newsecret"},
                "cookies": {"logged-in-user": "u@example.com", "logged-in-sig": "sig"},
                "screenname": "tester"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (dir, ini) = config_dir(false);
    let host = host_of(&server);

    let output = run(
        &dir,
        &ini,
        &[
            "-H",
            &host,
            "config",
            "login",
            "-u",
            "u@example.com",
            "-p",
            "pw",
        ],
    );
    assert_success(&output);
    // The host given on the command line is not written to the config file.
    let written = std::fs::read_to_string(&ini).unwrap();
    assert!(written.contains(CLOSED), "{written}");
    assert!(!written.contains(&host), "{written}");
}

#[tokio::test]
async fn config_check_sends_to_the_host_option() {
    let server = MockServer::start().await;
    mount_whoami(&server).await;
    let (dir, ini) = config_dir(false);

    let output = run(&dir, &ini, &["-H", &host_of(&server), "config", "check"]);
    assert_success(&output);
}

#[tokio::test]
async fn config_whoami_sends_to_the_host_option() {
    let server = MockServer::start().await;
    mount_whoami(&server).await;
    let (dir, ini) = config_dir(false);

    let output = run(
        &dir,
        &ini,
        &["--host", &host_of(&server), "config", "whoami"],
    );
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("testuser"));
}

/// `--insecure` reaches the `config` requests too: the file says
/// `secure = true` and the mock server speaks plain http.
#[tokio::test]
async fn config_check_honours_insecure() {
    let server = MockServer::start().await;
    mount_whoami(&server).await;
    let (dir, ini) = config_dir(true);

    let output = run(
        &dir,
        &ini,
        &["-i", "-H", &host_of(&server), "config", "check"],
    );
    assert_success(&output);
}

/// `config show` sends no request and keeps printing the file's host.
#[test]
fn config_show_prints_the_file_host_not_the_option() {
    let (dir, ini) = config_dir(false);
    let output = run(
        &dir,
        &ini,
        &["-H", "example.invalid", "config", "show", "--json"],
    );
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(CLOSED), "{stdout}");
    assert!(!stdout.contains("example.invalid"), "{stdout}");
}

#[tokio::test]
async fn search_fts_sends_to_the_host_option() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/ia-pub-fts-api"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": {"total": 1, "hits": [{
                "_id": "someitem|0000",
                "fields": {"identifier": ["someitem"]}
            }]},
            "_scroll_id": ""
        })))
        .expect(1..)
        .mount(&server)
        .await;
    let (dir, ini) = config_dir(false);

    let output = run(
        &dir,
        &ini,
        &[
            "-H",
            &host_of(&server),
            "search",
            "fts",
            "computer",
            "--itemlist",
        ],
    );
    assert_success(&output);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "someitem\n");
}

/// `-H` given after the subcommand reaches the request too.
#[tokio::test]
async fn host_option_after_the_subcommand_is_honoured() {
    let server = MockServer::start().await;
    mount_whoami(&server).await;
    let (dir, ini) = config_dir(false);

    let output = run(&dir, &ini, &["config", "check", "-H", &host_of(&server)]);
    assert_success(&output);
}

async fn mount_login_expecting_none(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/services/xauthn/"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(server)
        .await;
}

/// A login that would go over plain http to a host that is not a loopback
/// address is refused before any request: the password must not go in the
/// clear. `host_for(port)` gives the `-H` value for the mock's port.
async fn assert_login_refused(secure: bool, extra: &[&str], host_for: fn(u16) -> String) {
    let server = MockServer::start().await;
    mount_login_expecting_none(&server).await;
    let (dir, ini) = config_dir(secure);
    let host = host_for(server.address().port());
    let mut args: Vec<&str> = extra.to_vec();
    args.extend([
        "-H",
        &host,
        "config",
        "login",
        "-u",
        "u@example.com",
        "-p",
        "pw",
    ]);

    let output = run(&dir, &ini, &args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("password"), "{stderr}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// `-i` with a host that is not a loopback address.
#[tokio::test]
async fn config_login_refuses_insecure_for_a_non_loopback_host() {
    assert_login_refused(true, &["-i"], |port| format!("0.0.0.0:{port}")).await;
}

/// `secure = false` in the config file, no `-i`: the effective scheme is
/// judged, not the flag.
#[tokio::test]
async fn config_login_refuses_plain_http_from_the_config_file() {
    assert_login_refused(false, &[], |port| format!("0.0.0.0:{port}")).await;
}

/// A host string with user information names another host than its first
/// word: `localhost:x@0.0.0.0:<port>` sends to 0.0.0.0, with an
/// `Authorization: Basic` header. Refused.
#[tokio::test]
async fn config_login_refuses_a_host_with_user_information() {
    assert_login_refused(true, &["-i"], |port| format!("localhost:x@0.0.0.0:{port}")).await;
}

/// `search fts --num-found` follows `-H` too.
#[tokio::test]
async fn search_fts_num_found_sends_to_the_host_option() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ia-pub-fts-api"))
        .and(query_param("q", "!L computer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": {"total": 42, "hits": []}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (dir, ini) = config_dir(false);

    let output = run(
        &dir,
        &ini,
        &[
            "-H",
            &host_of(&server),
            "search",
            "fts",
            "computer",
            "--num-found",
        ],
    );
    assert_success(&output);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n");
}
