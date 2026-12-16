//! Checksum files in the GNU binary-mode format (`<hash> *<name>`, as
//! `md5sum -b` writes them): the `*` is the mode flag, not part of the
//! name, for `upload --checksum-file` and for `verify --checksum-file`
//! (#235).

use ia_core::upload::checksum::{parse_checksums, parse_checksums_multi};
use ia_core::verify::{verify_item, VerifyInput, VerifyOpts, VerifyStatus};
use ia_core::{IaClient, IaConfig};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const EMPTY_MD5: &str = "d41d8cd98f00b204e9800998ecf8427e";

fn keys<V>(map: &std::collections::HashMap<String, V>) -> Vec<String> {
    let mut keys: Vec<String> = map.keys().cloned().collect();
    keys.sort();
    keys
}

#[test]
fn binary_mode_marker_is_not_part_of_the_name_upload() {
    let map = parse_checksums(&format!("{EMPTY_MD5} *a.pdf\n"));
    assert_eq!(keys(&map), ["a.pdf"], "keys parsed from `md5sum -b` output");
    assert_eq!(map["a.pdf"], EMPTY_MD5);
}

#[test]
fn binary_mode_marker_is_not_part_of_the_name_verify() {
    let map = parse_checksums_multi(&format!("{EMPTY_MD5} *a.pdf\n"), None);
    assert_eq!(keys(&map), ["a.pdf"], "keys parsed from `md5sum -b` output");
}

#[test]
fn a_name_starting_with_a_star_in_text_mode_keeps_it() {
    // Text mode: the hash, a space, the mode flag (a space), the name.
    let line = format!("{EMPTY_MD5}  *star.pdf\n");
    assert_eq!(keys(&parse_checksums(&line)), ["*star.pdf"]);
    assert_eq!(keys(&parse_checksums_multi(&line, None)), ["*star.pdf"]);
}

#[test]
fn a_binary_mode_name_starting_with_a_star_keeps_its_own_star() {
    let line = format!("{EMPTY_MD5} **star.pdf\n");
    assert_eq!(keys(&parse_checksums(&line)), ["*star.pdf"]);
    assert_eq!(keys(&parse_checksums_multi(&line, None)), ["*star.pdf"]);
}

#[test]
fn text_mode_and_one_space_lines_are_unchanged() {
    let content = format!("{EMPTY_MD5}  a.pdf\n{EMPTY_MD5} b.pdf\n");
    assert_eq!(keys(&parse_checksums(&content)), ["a.pdf", "b.pdf"]);
    assert_eq!(
        keys(&parse_checksums_multi(&content, None)),
        ["a.pdf", "b.pdf"]
    );
}

#[test]
fn a_bare_star_names_no_file() {
    let line = format!("{EMPTY_MD5} *\n");
    assert!(parse_checksums(&line).is_empty());
    assert!(parse_checksums_multi(&line, None).is_empty());
}

#[test]
fn bsd_lines_are_unchanged() {
    let content = format!("MD5 (*a.pdf) = {EMPTY_MD5}\n");
    assert_eq!(keys(&parse_checksums(&content)), ["*a.pdf"]);
    assert_eq!(keys(&parse_checksums_multi(&content, None)), ["*a.pdf"]);
}

#[tokio::test]
async fn binary_mode_checksum_file_match_names_reports_verified() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "test-item"},
            "files": [{
                "name": "a.pdf",
                "source": "original",
                "md5": EMPTY_MD5,
                "size": "0"
            }]
        })))
        .mount(&server)
        .await;
    let mut config = IaConfig::default();
    config.general.host = server.uri().strip_prefix("http://").unwrap().to_string();
    config.general.secure = false;
    let client = IaClient::from_config_no_retry(config).unwrap();

    // As `ia-cli verify --checksum-file` builds its inputs.
    let inputs: Vec<VerifyInput> = parse_checksums_multi(&format!("{EMPTY_MD5} *a.pdf\n"), None)
        .into_iter()
        .map(|(filename, entry)| VerifyInput::Hash {
            filename,
            hash: entry.hash,
        })
        .collect();
    let opts = VerifyOpts {
        match_names: true,
        ..VerifyOpts::default()
    };
    let results = verify_item(&client, "test-item", &inputs, &opts)
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].local_file, "a.pdf", "{:?}", results[0]);
    assert_eq!(
        results[0].status,
        VerifyStatus::Verified,
        "{:?}",
        results[0]
    );
}
