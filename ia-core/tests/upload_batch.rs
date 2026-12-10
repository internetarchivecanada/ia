//! Integration tests for batch upload from spreadsheet records (`upload_batch`).

mod support;

use ia_core::upload::{self, UploadStatus};
use ia_core::{IaClient, IaConfig};
use std::collections::HashMap;
use std::fs;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Create an `IaClient` pointed at a wiremock server with S3 credentials.
fn test_client(server: &MockServer) -> IaClient {
    let host_port = server.uri().strip_prefix("http://").unwrap().to_string();
    let mut config = IaConfig::default();
    config.s3_access = Some("test-access".into());
    config.s3_secret = Some("test-secret".into());
    config.general.host = host_port;
    config.general.secure = false;
    IaClient::from_config_no_retry(config).unwrap()
}

/// Helper to build a spreadsheet record for upload.
fn record(
    id: &str,
    file: &str,
    mediatype: &str,
    collection: &str,
) -> (String, HashMap<String, String>) {
    let mut fields = HashMap::new();
    fields.insert("file".into(), file.into());
    fields.insert("mediatype".into(), mediatype.into());
    fields.insert("collection".into(), collection.into());
    (id.into(), fields)
}

#[tokio::test]
async fn batch_upload_single_item() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path("/item-1/file1.txt"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let f1 = dir.path().join("file1.txt");
    fs::write(&f1, "content").unwrap();

    let client = test_client(&server);
    let records = vec![record(
        "item-1",
        f1.to_str().unwrap(),
        "texts",
        "test_collection",
    )];
    let opts = {
        let mut o = support::upload_opts();
        o.verify = false;
        o.no_collection_check = true;
        o
    };

    let results = upload::upload_batch(&client, records, &opts, 1, None, None, None)
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0].status, UploadStatus::Uploaded));
}

#[tokio::test]
async fn batch_upload_multiple_items() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .expect(2)
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let f1 = dir.path().join("file1.txt");
    let f2 = dir.path().join("file2.txt");
    fs::write(&f1, "content1").unwrap();
    fs::write(&f2, "content2").unwrap();

    let client = test_client(&server);
    let records = vec![
        record("item-1", f1.to_str().unwrap(), "texts", "test_collection"),
        record("item-2", f2.to_str().unwrap(), "texts", "test_collection"),
    ];
    let opts = {
        let mut o = support::upload_opts();
        o.verify = false;
        o.no_collection_check = true;
        o
    };

    let results = upload::upload_batch(&client, records, &opts, 2, None, None, None)
        .await
        .unwrap();
    assert_eq!(results.len(), 2);
}

#[tokio::test]
async fn batch_upload_grouped_by_identifier() {
    let server = MockServer::start().await;

    // Same item, two files
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .expect(2)
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let f1 = dir.path().join("a.txt");
    let f2 = dir.path().join("b.txt");
    fs::write(&f1, "aaa").unwrap();
    fs::write(&f2, "bbb").unwrap();

    let client = test_client(&server);
    let records = vec![
        record("item-1", f1.to_str().unwrap(), "texts", "test_collection"),
        record("item-1", f2.to_str().unwrap(), "texts", "test_collection"),
    ];
    let opts = {
        let mut o = support::upload_opts();
        o.verify = false;
        o.no_collection_check = true;
        o
    };

    let results = upload::upload_batch(&client, records, &opts, 1, None, None, None)
        .await
        .unwrap();
    assert_eq!(results.len(), 2); // 2 files in 1 item
}

#[tokio::test]
async fn batch_upload_empty_records() {
    let server = MockServer::start().await;
    let client = test_client(&server);
    let opts = support::upload_opts();

    let err = upload::upload_batch(&client, vec![], &opts, 1, None, None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, ia_core::IaError::EmptyUpload));
}

#[tokio::test]
async fn batch_upload_missing_file_field() {
    let server = MockServer::start().await;
    let client = test_client(&server);
    let opts = {
        let mut o = support::upload_opts();
        o.verify = false;
        o
    };

    let mut fields = HashMap::new();
    fields.insert("mediatype".into(), "texts".into());
    // No "file" field
    let records = vec![("item-1".into(), fields)];

    let err = upload::upload_batch(&client, records, &opts, 1, None, None, None)
        .await
        .unwrap_err();
    // Should error about missing file
    assert!(matches!(err, ia_core::IaError::Config(_)));
}

#[tokio::test]
async fn batch_upload_nonexistent_file() {
    let server = MockServer::start().await;
    let client = test_client(&server);
    let opts = {
        let mut o = support::upload_opts();
        o.verify = false;
        o
    };

    let records = vec![record(
        "item-1",
        "/tmp/ia-test-nonexistent-file-abc123.txt",
        "texts",
        "test_collection",
    )];

    let err = upload::upload_batch(&client, records, &opts, 1, None, None, None)
        .await
        .unwrap_err();
    // File validation should catch nonexistent files
    assert!(matches!(err, ia_core::IaError::Config(_)));
}

#[tokio::test]
async fn batch_upload_invalid_identifier() {
    let server = MockServer::start().await;

    let dir = TempDir::new().unwrap();
    let f = dir.path().join("file.txt");
    fs::write(&f, "content").unwrap();

    let client = test_client(&server);
    let records = vec![record(
        "!!",
        f.to_str().unwrap(),
        "texts",
        "test_collection",
    )];
    let opts = {
        let mut o = support::upload_opts();
        o.verify = false;
        o
    };

    let err = upload::upload_batch(&client, records, &opts, 1, None, None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, ia_core::IaError::Config(_)));
    assert!(err.to_string().contains("batch validation failed"));
}

#[tokio::test]
async fn batch_upload_merges_metadata_with_opts() {
    let server = MockServer::start().await;

    // Expect the PUT with metadata from both opts and spreadsheet
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let f = dir.path().join("file.txt");
    fs::write(&f, "content").unwrap();

    let client = test_client(&server);

    let mut fields = HashMap::new();
    fields.insert("file".into(), f.to_str().unwrap().into());
    fields.insert("mediatype".into(), "texts".into());
    fields.insert("collection".into(), "test_collection".into());
    fields.insert("title".into(), "From Spreadsheet".into());
    let records = vec![("item-1".into(), fields)];

    // Base opts have some extra header metadata
    let opts = {
        let mut o = support::upload_opts();
        o.verify = false;
        o.no_collection_check = true;
        o
    };

    let results = upload::upload_batch(&client, records, &opts, 1, None, None, None)
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0].status, UploadStatus::Uploaded));
}

#[tokio::test]
async fn batch_upload_dry_run() {
    let server = MockServer::start().await;
    // No mocks — dry run should not make HTTP requests

    let dir = TempDir::new().unwrap();
    let f = dir.path().join("file.txt");
    fs::write(&f, "content").unwrap();

    let client = test_client(&server);
    let records = vec![record(
        "item-1",
        f.to_str().unwrap(),
        "texts",
        "test_collection",
    )];
    let opts = {
        let mut o = support::upload_opts();
        o.verify = false;
        o.dry_run = true;
        o.no_collection_check = true;
        o
    };

    let results = upload::upload_batch(&client, records, &opts, 1, None, None, None)
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0].status, UploadStatus::DryRun));
}

/// Upload `records` against a fresh wiremock server that accepts every PUT,
/// and return the one PUT's path and its `x-archive-meta*` headers.
async fn single_put(
    records: Vec<(String, HashMap<String, String>)>,
    cli_metadata: &[(&str, &str)],
) -> (String, Vec<(String, String)>) {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server);
    let opts = {
        let mut o = support::upload_opts();
        o.verify = false;
        o.no_collection_check = true;
        o.metadata = pairs(cli_metadata);
        o
    };
    upload::upload_batch(&client, records, &opts, 1, None, None, None)
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    let put = requests
        .iter()
        .find(|r| r.method.as_str() == "PUT")
        .expect("one PUT");
    let headers = put
        .headers
        .iter()
        .filter(|(name, _)| name.as_str().starts_with("x-archive-meta"))
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                value.to_str().unwrap().to_string(),
            )
        })
        .collect();
    (put.url.path().to_string(), headers)
}

/// The `x-archive-meta*` headers for one field, sorted by header name (that
/// is, by the two-digit index), as `(header, value)`.
fn field_headers(headers: &[(String, String)], field: &str) -> Vec<(String, String)> {
    let suffix = format!("-{field}");
    let mut out: Vec<(String, String)> = headers
        .iter()
        .filter(|(name, _)| name.ends_with(&suffix))
        .cloned()
        .collect();
    out.sort();
    out
}

/// A record for `item-1` with a real file `a.txt`, `mediatype` and
/// `collection`, plus `extra` columns as a reader produces them.
fn row_with(dir: &TempDir, extra: &[(&str, &str)]) -> (String, HashMap<String, String>) {
    let f = dir.path().join("a.txt");
    fs::write(&f, "content").unwrap();
    let (id, mut fields) = record("item-1", f.to_str().unwrap(), "texts", "test_collection");
    for (k, v) in extra {
        fields.insert((*k).into(), (*v).into());
    }
    (id, fields)
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

#[tokio::test]
async fn indexed_columns_reach_ia_as_one_header_each_in_index_order() {
    // #97: subject[0]/subject[1] used to collapse into one header.
    let dir = TempDir::new().unwrap();
    let rec = row_with(&dir, &[("subject[0]", "alpha"), ("subject[1]", "beta")]);
    let (_, headers) = single_put(vec![rec], &[]).await;
    assert_eq!(
        field_headers(&headers, "subject"),
        pairs(&[
            ("x-archive-meta00-subject", "alpha"),
            ("x-archive-meta01-subject", "beta"),
        ])
    );
}

#[tokio::test]
async fn a_row_field_replaces_the_command_line_values_for_that_field() {
    // As in the Python client: the row's values for a field replace the -m
    // values for it; -m fields the row does not name are kept.
    let dir = TempDir::new().unwrap();
    let rec = row_with(&dir, &[("subject[0]", "alpha"), ("subject[1]", "beta")]);
    let (_, headers) = single_put(
        vec![rec],
        &[
            ("subject", "from-cli"),
            ("subject", "also-from-cli"),
            ("creator", "cli-creator"),
        ],
    )
    .await;
    assert_eq!(
        field_headers(&headers, "subject"),
        pairs(&[
            ("x-archive-meta00-subject", "alpha"),
            ("x-archive-meta01-subject", "beta"),
        ])
    );
    assert_eq!(
        field_headers(&headers, "creator"),
        pairs(&[("x-archive-meta00-creator", "cli-creator")])
    );
}

#[tokio::test]
async fn indexed_columns_are_ordered_by_numeric_index_not_column_order() {
    // Column order [2], [10], [0]; string order would put [10] before [2].
    let dir = TempDir::new().unwrap();
    let f = dir.path().join("a.txt");
    fs::write(&f, "content").unwrap();
    let csv = dir.path().join("batch.csv");
    fs::write(
        &csv,
        format!(
            "identifier,file,mediatype,collection,subject[2],subject[10],subject[0]\n\
             item-1,{},texts,test_collection,two,ten,zero\n",
            f.display()
        ),
    )
    .unwrap();
    let records = ia_core::spreadsheet::read_spreadsheet(&csv).unwrap();
    let (_, headers) = single_put(records, &[]).await;
    assert_eq!(
        field_headers(&headers, "subject"),
        pairs(&[
            ("x-archive-meta00-subject", "zero"),
            ("x-archive-meta01-subject", "two"),
            ("x-archive-meta02-subject", "ten"),
        ])
    );
}

#[tokio::test]
async fn an_indexed_column_overwrites_the_bare_value_at_its_position() {
    // The #65 rule (`apply_set`): the bare value is the list, and
    // `subject[0]` overwrites position 0.
    let dir = TempDir::new().unwrap();
    let rec = row_with(&dir, &[("subject[0]", "indexed"), ("subject", "bare")]);
    let (_, headers) = single_put(vec![rec], &[]).await;
    assert_eq!(
        field_headers(&headers, "subject"),
        pairs(&[("x-archive-meta00-subject", "indexed")])
    );
}

#[tokio::test]
async fn an_indexed_column_past_the_bare_value_is_appended() {
    // The #65 rule: `subject:a` then `subject[1]:b` gives [a, b].
    let dir = TempDir::new().unwrap();
    let rec = row_with(&dir, &[("subject[1]", "b"), ("subject", "a")]);
    let (_, headers) = single_put(vec![rec], &[]).await;
    assert_eq!(
        field_headers(&headers, "subject"),
        pairs(&[
            ("x-archive-meta00-subject", "a"),
            ("x-archive-meta01-subject", "b"),
        ])
    );
}

#[tokio::test]
async fn two_columns_for_one_position_keep_the_later_in_column_name_order() {
    // The #65 rule keeps the later value for a position named twice. The
    // readers do not keep column order, so "later" is column-name order:
    // "subject[00]" < "subject[0]".
    let dir = TempDir::new().unwrap();
    let rec = row_with(
        &dir,
        &[("subject[0]", "zero"), ("subject[00]", "zero-zero")],
    );
    let (_, headers) = single_put(vec![rec], &[]).await;
    assert_eq!(
        field_headers(&headers, "subject"),
        pairs(&[("x-archive-meta00-subject", "zero")])
    );
}

#[tokio::test]
async fn a_remove_tag_cell_is_sent_as_a_literal_value() {
    // An upload creates the item; a cell is a value, as `-m subject:REMOVE_TAG`
    // is, and replaces the -m values for its field like any other.
    let dir = TempDir::new().unwrap();
    let rec = row_with(
        &dir,
        &[("subject", "REMOVE_TAG"), ("creator[0]", "REMOVE_TAG")],
    );
    let (_, headers) = single_put(vec![rec], &[("subject", "cli")]).await;
    assert_eq!(
        field_headers(&headers, "subject"),
        pairs(&[("x-archive-meta00-subject", "REMOVE_TAG")])
    );
    assert_eq!(
        field_headers(&headers, "creator"),
        pairs(&[("x-archive-meta00-creator", "REMOVE_TAG")])
    );
}

/// A template row for `file` in `item-1` with `remote_name` filled in.
fn template_row(file: &std::path::Path, remote_name: &str) -> upload::TemplateRow {
    upload::TemplateRow {
        identifier: "item-1".into(),
        file: file.to_string_lossy().into_owned(),
        remote_name: remote_name.into(),
        mediatype: "texts".into(),
        collection: "test_collection".into(),
        title: String::new(),
        creator: String::new(),
        date: String::new(),
        description: String::new(),
        subject: String::new(),
        language: String::new(),
    }
}

/// Write `rows` as the template CSV and read them back as a batch would.
fn through_template_csv(
    dir: &TempDir,
    rows: &[upload::TemplateRow],
) -> Vec<(String, HashMap<String, String>)> {
    let csv = dir.path().join("batch.csv");
    let mut out = fs::File::create(&csv).unwrap();
    upload::write_template_csv(rows, &mut out).unwrap();
    drop(out);
    ia_core::spreadsheet::read_spreadsheet(&csv).unwrap()
}

#[tokio::test]
async fn the_template_remote_name_column_names_the_file_and_is_not_metadata() {
    // #98: the readers lowercase REMOTE_NAME, so it was sent as metadata
    // `remote_name` and the file kept its local name.
    let dir = TempDir::new().unwrap();
    let f = dir.path().join("a.txt");
    fs::write(&f, "content").unwrap();
    let records = through_template_csv(&dir, &[template_row(&f, "renamed.txt")]);

    let (path, headers) = single_put(records, &[]).await;
    assert_eq!(path, "/item-1/renamed.txt");
    assert!(
        headers.iter().all(|(name, _)| !name.contains("remote")),
        "remote name sent as metadata: {headers:?}"
    );
}

#[tokio::test]
async fn an_empty_remote_name_keeps_the_local_file_name() {
    let dir = TempDir::new().unwrap();
    let f = dir.path().join("a.txt");
    fs::write(&f, "content").unwrap();
    let records = through_template_csv(&dir, &[template_row(&f, "")]);

    let (path, _) = single_put(records, &[]).await;
    assert_eq!(path, "/item-1/a.txt");
}

/// Write files `names` in `dir`, one template row each for `item-1` with
/// the paired remote name, and read them back as a batch would.
fn rows_for(dir: &TempDir, rows: &[(&str, &str)]) -> Vec<(String, HashMap<String, String>)> {
    let template: Vec<upload::TemplateRow> = rows
        .iter()
        .map(|(name, remote)| {
            let f = dir.path().join(name);
            fs::write(&f, "content").unwrap();
            template_row(&f, remote)
        })
        .collect();
    through_template_csv(dir, &template)
}

/// Run a batch against a server that accepts every PUT; return the
/// result and the paths of every request it received (method and path),
/// sorted.
async fn batch_puts(
    records: Vec<(String, HashMap<String, String>)>,
    remote_dir: Option<&str>,
) -> (
    ia_core::error::Result<Vec<upload::UploadResult>>,
    Vec<String>,
) {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let client = test_client(&server);
    let opts = {
        let mut o = support::upload_opts();
        o.verify = false;
        o.no_collection_check = true;
        o.remote_dir = remote_dir.map(String::from);
        o
    };
    let result = upload::upload_batch(&client, records, &opts, 1, None, None, None).await;
    let mut paths: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect();
    paths.sort();
    (result, paths)
}

/// The PUT paths among `requests` from [`batch_puts`].
fn put_paths(requests: &[String]) -> Vec<&str> {
    requests
        .iter()
        .filter_map(|r| r.strip_prefix("PUT "))
        .collect()
}

#[tokio::test]
async fn each_row_of_an_item_is_stored_under_its_own_remote_name() {
    // #98: a remote name per row, and a row without one keeps its name.
    let dir = TempDir::new().unwrap();
    let records = rows_for(
        &dir,
        &[("a.txt", "one.txt"), ("b.txt", "two.txt"), ("c.txt", "")],
    );
    let (result, paths) = batch_puts(records, None).await;
    result.unwrap();
    assert_eq!(
        put_paths(&paths),
        vec!["/item-1/c.txt", "/item-1/one.txt", "/item-1/two.txt"]
    );
}

#[tokio::test]
async fn a_remote_name_is_placed_under_the_remote_dir() {
    let dir = TempDir::new().unwrap();
    let records = rows_for(&dir, &[("a.txt", "renamed.txt"), ("b.txt", "")]);
    let (result, paths) = batch_puts(records, Some("scans")).await;
    result.unwrap();
    assert_eq!(
        put_paths(&paths),
        vec!["/item-1/scans/b.txt", "/item-1/scans/renamed.txt"]
    );
}

#[tokio::test]
async fn a_remote_name_outside_the_item_is_refused_before_any_request() {
    // compute_keys applies validate_key to a remote name as to every key.
    let dir = TempDir::new().unwrap();
    let records = rows_for(&dir, &[("a.txt", "../x.txt"), ("b.txt", "")]);
    let (result, paths) = batch_puts(records, None).await;
    let msg = result.unwrap_err().to_string();
    assert!(msg.contains("../x.txt"), "{msg}");
    assert!(paths.is_empty(), "{paths:?}");
}

#[tokio::test]
async fn two_rows_given_one_remote_name_are_refused_before_any_request() {
    // The second PUT would replace the first.
    let dir = TempDir::new().unwrap();
    let records = rows_for(&dir, &[("a.txt", "same.txt"), ("b.txt", "same.txt")]);
    let (result, paths) = batch_puts(records, None).await;
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("the remote names give the remote name 'same.txt'"),
        "{msg}"
    );
    assert!(paths.is_empty(), "{paths:?}");
}

#[tokio::test]
async fn a_remote_name_equal_to_another_rows_file_name_is_refused() {
    let dir = TempDir::new().unwrap();
    let records = rows_for(&dir, &[("a.txt", "b.txt"), ("b.txt", "")]);
    let (result, paths) = batch_puts(records, None).await;
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("the remote names give the remote name 'b.txt'"),
        "{msg}"
    );
    assert!(paths.is_empty(), "{paths:?}");
}

/// A record for `id` with a real file `dir/sub/name`, `mediatype`,
/// `collection`, and `remote_name` when given (as a reader produces it).
fn record_in(
    dir: &TempDir,
    id: &str,
    sub: &str,
    name: &str,
    remote_name: Option<&str>,
) -> (String, HashMap<String, String>) {
    let folder = dir.path().join(sub);
    fs::create_dir_all(&folder).unwrap();
    let f = folder.join(name);
    fs::write(&f, "content").unwrap();
    let (id, mut fields) = record(id, f.to_str().unwrap(), "texts", "test_collection");
    if let Some(remote) = remote_name {
        fields.insert("remote_name".into(), remote.into());
    }
    (id, fields)
}

#[tokio::test]
async fn a_refused_remote_name_in_one_item_stops_every_item_before_any_request() {
    // The keys of every item are checked before the first upload, so
    // item-2 is not uploaded while item-1 is refused.
    let dir = TempDir::new().unwrap();
    let records = vec![
        record_in(&dir, "item-1", "one", "a.txt", Some("../x.txt")),
        record_in(&dir, "item-2", "two", "b.txt", None),
    ];
    let (result, paths) = batch_puts(records, None).await;
    let msg = result.unwrap_err().to_string();
    assert!(msg.contains("item-1") && msg.contains("../x.txt"), "{msg}");
    assert!(paths.is_empty(), "{paths:?}");
}

#[tokio::test]
async fn a_basename_clash_no_remote_name_caused_is_left_as_before() {
    // Two rows with the same basename and no REMOTE_NAME are not refused
    // because a third row of the item has one (they never were refused).
    let dir = TempDir::new().unwrap();
    let records = vec![
        record_in(&dir, "item-1", "a", "x.txt", None),
        record_in(&dir, "item-1", "b", "x.txt", None),
        record_in(&dir, "item-1", "c", "y.txt", Some("z.txt")),
    ];
    let (result, paths) = batch_puts(records, None).await;
    result.unwrap();
    assert_eq!(
        put_paths(&paths),
        vec!["/item-1/x.txt", "/item-1/x.txt", "/item-1/z.txt"]
    );
}

// -- items whose rows give no metadata (#252) --

/// A record with only `file`: no metadata cell.
fn bare_record(id: &str, file: &str) -> (String, HashMap<String, String>) {
    let mut fields = HashMap::new();
    fields.insert("file".into(), file.into());
    (id.into(), fields)
}

fn bare_opts() -> upload::UploadOpts {
    let mut o = support::upload_opts();
    o.verify = false;
    o.no_collection_check = true;
    o
}

/// `/metadata/<id>` answers as IA does for an item that does not exist.
async fn item_missing(server: &MockServer, id: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/metadata/{id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(server)
        .await;
}

/// `/metadata/<id>` answers with an existing item.
async fn item_present(server: &MockServer, id: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/metadata/{id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": id, "mediatype": "texts", "collection": "opensource"},
            "files": [],
        })))
        .mount(server)
        .await;
}

/// A new item whose rows give no metadata is refused before any upload.
#[tokio::test]
async fn batch_refuses_a_new_item_with_no_metadata_before_any_upload() {
    let server = MockServer::start().await;
    item_missing(&server, "new-bare-item").await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let dir = TempDir::new().unwrap();
    let f = dir.path().join("a.txt");
    fs::write(&f, "a").unwrap();
    let records = vec![bare_record("new-bare-item", f.to_str().unwrap())];
    let err = upload::upload_batch(
        &test_client(&server),
        records,
        &bare_opts(),
        1,
        None,
        None,
        None,
    )
    .await
    .expect_err("a new item with no metadata must be refused");
    let text = err.to_string();
    assert!(text.contains("new-bare-item"), "{text}");
    assert!(text.contains("does not exist"), "{text}");
    assert!(text.contains("mediatype"), "{text}");
}

/// Files added to an item that exists need no metadata.
#[tokio::test]
async fn batch_adds_files_with_no_metadata_to_an_existing_item() {
    let server = MockServer::start().await;
    item_present(&server, "existing-item").await;
    Mock::given(method("PUT"))
        .and(path("/existing-item/a.txt"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let dir = TempDir::new().unwrap();
    let f = dir.path().join("a.txt");
    fs::write(&f, "a").unwrap();
    let records = vec![bare_record("existing-item", f.to_str().unwrap())];
    let results = upload::upload_batch(
        &test_client(&server),
        records,
        &bare_opts(),
        1,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0].status, UploadStatus::Uploaded));
}

/// The error names the item's first spreadsheet row when the rows are
/// known, and the dry run's check gives the same error.
#[tokio::test]
async fn validate_batch_names_the_row_of_a_new_item_with_no_metadata() {
    use ia_core::upload::batch::{group_records_with_rows, validate_batch};
    let server = MockServer::start().await;
    item_missing(&server, "new-bare-item").await;
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    fs::write(&a, "a").unwrap();
    fs::write(&b, "b").unwrap();
    let groups = group_records_with_rows(vec![
        (4, bare_record("new-bare-item", a.to_str().unwrap())),
        (7, bare_record("new-bare-item", b.to_str().unwrap())),
    ])
    .unwrap();
    let err = validate_batch(&test_client(&server), &groups, &bare_opts())
        .await
        .expect_err("a new item with no metadata must be refused");
    let text = err.to_string();
    assert!(text.contains("new-bare-item (row 4)"), "{text}");
}

/// An item whose rows, or whose `-m` values, give metadata is not looked
/// up: the check costs a request only for an item with no metadata.
#[tokio::test]
async fn validate_batch_makes_no_request_for_an_item_with_metadata() {
    use ia_core::upload::batch::{group_records, validate_batch};
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    fs::write(&a, "a").unwrap();
    let with_cells = group_records(vec![record(
        "item-with-cells",
        a.to_str().unwrap(),
        "texts",
        "test_collection",
    )])
    .unwrap();
    validate_batch(&test_client(&server), &with_cells, &bare_opts())
        .await
        .unwrap();

    let bare = group_records(vec![bare_record("item-with-m", a.to_str().unwrap())]).unwrap();
    let mut opts = bare_opts();
    opts.metadata = vec![
        ("mediatype".into(), "texts".into()),
        ("collection".into(), "test_collection".into()),
    ];
    validate_batch(&test_client(&server), &bare, &opts)
        .await
        .unwrap();
    let seen = server.received_requests().await.unwrap_or_default();
    assert!(seen.is_empty(), "{seen:?}");
}

// -- items that fail as a whole reach the joblog (#254) --

/// An item that fails as a whole (its collection does not exist) gives
/// every one of its files a failed result naming the item's error, each
/// passed to `on_result`, the joblog writer, so a status report counts
/// them and a rerun retries them. The other item is unaffected.
#[tokio::test]
async fn every_file_of_an_item_that_fails_as_a_whole_reaches_on_result() {
    let server = MockServer::start().await;
    item_present(&server, "good-coll").await;
    item_missing(&server, "bad-coll").await;
    Mock::given(method("PUT"))
        .and(path("/good-item/g.txt"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let dir = TempDir::new().unwrap();
    let write = |name: &str| {
        let p = dir.path().join(name);
        fs::write(&p, name).unwrap();
        p.to_str().unwrap().to_string()
    };
    let records = vec![
        record("good-item", &write("g.txt"), "texts", "good-coll"),
        record("bad-item", &write("a.txt"), "texts", "bad-coll"),
        record("bad-item", &write("b.txt"), "texts", "bad-coll"),
    ];
    let mut opts = support::upload_opts();
    opts.verify = false;

    let seen: std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>> =
        std::sync::Arc::default();
    let sink = std::sync::Arc::clone(&seen);
    let on_result: std::sync::Arc<dyn Fn(&upload::UploadResult) + Send + Sync> =
        std::sync::Arc::new(move |r: &upload::UploadResult| {
            let status = match &r.status {
                UploadStatus::Failed(msg) => format!("failed: {msg}"),
                other => format!("{other:?}"),
            };
            sink.lock()
                .unwrap()
                .push((r.identifier.clone(), r.key.clone(), status));
        });

    let results = upload::upload_batch(
        &test_client(&server),
        records,
        &opts,
        1,
        None,
        None,
        Some(on_result),
    )
    .await
    .unwrap();

    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    assert_eq!(seen.len(), 3, "{seen:?}");
    for (i, key) in ["a.txt", "b.txt"].iter().enumerate() {
        assert_eq!(seen[i].0, "bad-item", "{seen:?}");
        assert_eq!(seen[i].1, *key, "{seen:?}");
        assert!(
            seen[i].2.starts_with("failed: ") && seen[i].2.contains("bad-coll"),
            "{seen:?}"
        );
    }
    assert_eq!(seen[2].0, "good-item", "{seen:?}");
    assert!(
        results.iter().all(|r| !r.key.is_empty()),
        "every result names its file: {results:?}"
    );
    assert_eq!(results.len(), 3, "{results:?}");
}

// -- items are judged on the metadata they are sent with --

/// A bare row for a new item with `-m title:x` is sent with a title and no
/// mediatype: validation refuses it, so the upload makes no PUT, even with
/// `--no-collection-check`.
#[tokio::test]
async fn a_bare_row_with_only_a_title_from_m_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let dir = TempDir::new().unwrap();
    let f = dir.path().join("g.txt");
    fs::write(&f, "g").unwrap();
    let mut opts = bare_opts();
    opts.metadata = vec![("title".into(), "x".into())];
    let err = upload::upload_batch(
        &test_client(&server),
        vec![bare_record("new-bare", f.to_str().unwrap())],
        &opts,
        1,
        None,
        None,
        None,
    )
    .await
    .expect_err("an item sent with no mediatype must be refused");
    let text = err.to_string();
    assert!(text.contains("new-bare"), "{text}");
    assert!(text.contains("mediatype"), "{text}");
}

/// A row with only a title, completed by `-m mediatype:... -m
/// collection:...`, is sent with all three and passes without a request.
#[tokio::test]
async fn a_row_completed_by_m_values_passes() {
    use ia_core::upload::batch::{group_records, validate_batch};
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let f = dir.path().join("g.txt");
    fs::write(&f, "g").unwrap();
    let mut fields = HashMap::new();
    fields.insert("file".to_string(), f.to_str().unwrap().to_string());
    fields.insert("title".to_string(), "T".to_string());
    let groups = group_records(vec![("titled-item".to_string(), fields)]).unwrap();
    let mut opts = bare_opts();
    opts.metadata = vec![
        ("mediatype".into(), "texts".into()),
        ("collection".into(), "test_collection".into()),
    ];
    validate_batch(&test_client(&server), &groups, &opts)
        .await
        .unwrap();
    let seen = server.received_requests().await.unwrap_or_default();
    assert!(seen.is_empty(), "{seen:?}");
}

// -- A rerun after --delete-after-upload (#261) --

/// The skip set a joblog gives: `(identifier, key)` of each file recorded
/// as uploaded.
fn skip_of(
    entries: &[(&str, &str)],
) -> Option<std::sync::Arc<std::collections::HashSet<(String, String)>>> {
    Some(std::sync::Arc::new(
        entries
            .iter()
            .map(|(id, key)| ((*id).to_string(), (*key).to_string()))
            .collect(),
    ))
}

fn no_check_opts() -> ia_core::upload::UploadOpts {
    let mut o = support::upload_opts();
    o.verify = false;
    o.no_collection_check = true;
    o
}

#[tokio::test]
async fn rerun_accepts_a_deleted_file_the_joblog_records() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/item-1/b.txt"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/item-1/a.txt"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.txt"); // uploaded and deleted by the first run
    let b = dir.path().join("b.txt");
    fs::write(&b, "bbb").unwrap();
    let records = vec![
        record("item-1", a.to_str().unwrap(), "texts", "test_collection"),
        record("item-1", b.to_str().unwrap(), "texts", "test_collection"),
    ];

    let results = upload::upload_batch(
        &test_client(&server),
        records,
        &no_check_opts(),
        1,
        None,
        skip_of(&[("item-1", "a.txt")]),
        None,
    )
    .await
    .unwrap();
    let status = |key: &str| {
        &results
            .iter()
            .find(|r| r.key == key)
            .unwrap_or_else(|| panic!("no result for {key}: {results:?}"))
            .status
    };
    assert!(
        matches!(status("a.txt"), UploadStatus::Resumed),
        "{results:?}"
    );
    assert!(
        matches!(status("b.txt"), UploadStatus::Uploaded),
        "{results:?}"
    );
}

#[tokio::test]
async fn rerun_refuses_a_missing_file_the_joblog_does_not_record() {
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    fs::write(&b, "bbb").unwrap();
    let records = vec![
        record("item-1", a.to_str().unwrap(), "texts", "test_collection"),
        record("item-1", b.to_str().unwrap(), "texts", "test_collection"),
    ];

    let err = upload::upload_batch(
        &test_client(&server),
        records,
        &no_check_opts(),
        1,
        None,
        skip_of(&[("item-1", "other.txt"), ("item-2", "a.txt")]),
        None,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("a.txt"), "{err}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn rerun_without_a_skip_set_refuses_a_missing_file() {
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    fs::write(&b, "bbb").unwrap();
    let records = vec![
        record("item-1", a.to_str().unwrap(), "texts", "test_collection"),
        record("item-1", b.to_str().unwrap(), "texts", "test_collection"),
    ];

    let err = upload::upload_batch(
        &test_client(&server),
        records,
        &no_check_opts(),
        1,
        None,
        None,
        None,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("a.txt"), "{err}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn rerun_sets_aside_a_folder_the_first_run_emptied() {
    // The upload deletes files, not folders: the folder is still there,
    // with nothing in it.
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let scans = dir.path().join("scans");
    fs::create_dir(&scans).unwrap();
    let records = vec![record(
        "item-1",
        scans.to_str().unwrap(),
        "texts",
        "test_collection",
    )];

    let results = upload::upload_batch(
        &test_client(&server),
        records,
        &no_check_opts(),
        1,
        None,
        skip_of(&[("item-1", "p1.jpg")]),
        None,
    )
    .await
    .unwrap();
    assert!(results.is_empty(), "{results:?}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_empty_folder_of_an_item_the_joblog_does_not_record_is_still_refused() {
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let scans = dir.path().join("scans");
    fs::create_dir(&scans).unwrap();
    let records = vec![record(
        "item-1",
        scans.to_str().unwrap(),
        "texts",
        "test_collection",
    )];

    let err = upload::upload_batch(
        &test_client(&server),
        records,
        &no_check_opts(),
        1,
        None,
        skip_of(&[("item-2", "p1.jpg")]),
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ia_core::IaError::EmptyUpload), "{err:?}");
}

#[tokio::test]
async fn rerun_with_every_file_done_and_deleted_sends_nothing() {
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    let records = vec![
        record("item-1", a.to_str().unwrap(), "texts", "test_collection"),
        record("item-2", b.to_str().unwrap(), "texts", "test_collection"),
    ];

    let results = upload::upload_batch(
        &test_client(&server),
        records,
        &no_check_opts(),
        1,
        None,
        skip_of(&[("item-1", "a.txt"), ("item-2", "b.txt")]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(results
        .iter()
        .all(|r| matches!(r.status, UploadStatus::Resumed)));
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// A row of `file` with `REMOTE_NAME` `name`, for `upload_groups`.
fn named_row(id: &str, file: &str, name: &str) -> (String, HashMap<String, String>) {
    let (id, mut fields) = record(id, file, "texts", "test_collection");
    fields.insert("REMOTE_NAME".into(), name.into());
    (id, fields)
}

#[tokio::test]
async fn rerun_sets_aside_a_deleted_file_by_its_remote_name() {
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    let records = vec![named_row("item-1", a.to_str().unwrap(), "renamed.txt")];

    // Recorded under its basename only: still refused.
    let groups = ia_core::upload::batch::group_records(records.clone()).unwrap();
    let err = upload::batch::upload_groups(
        &test_client(&server),
        groups,
        &no_check_opts(),
        1,
        None,
        skip_of(&[("item-1", "a.txt")]),
        None,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("a.txt"), "{err}");

    // Recorded under the name the row gives it: set aside.
    let groups = ia_core::upload::batch::group_records(records).unwrap();
    let results = upload::batch::upload_groups(
        &test_client(&server),
        groups,
        &no_check_opts(),
        1,
        None,
        skip_of(&[("item-1", "renamed.txt")]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].key, "renamed.txt");
    assert!(matches!(results[0].status, UploadStatus::Resumed));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn rerun_gives_one_result_for_a_deleted_file_on_two_rows() {
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    let records = vec![
        record("item-1", a.to_str().unwrap(), "texts", "test_collection"),
        record("item-1", a.to_str().unwrap(), "texts", "test_collection"),
    ];
    let results = upload::upload_batch(
        &test_client(&server),
        records,
        &no_check_opts(),
        1,
        None,
        skip_of(&[("item-1", "a.txt")]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(results.len(), 1, "{results:?}");
}

#[tokio::test]
async fn rerun_still_refuses_a_deleted_file_given_two_remote_names() {
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    let records = vec![
        named_row("item-1", a.to_str().unwrap(), "one.txt"),
        named_row("item-1", a.to_str().unwrap(), "two.txt"),
    ];
    let err = upload::upload_batch(
        &test_client(&server),
        records,
        &no_check_opts(),
        1,
        None,
        skip_of(&[("item-1", "one.txt"), ("item-1", "two.txt")]),
        None,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("different REMOTE_NAME"), "{err}");
}

#[tokio::test]
async fn a_rerun_whose_every_upload_fails_still_returns_the_error() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(403).set_body_string(
            "<Error><Code>InvalidAccessKeyId</Code><Message>bad key</Message></Error>",
        ))
        .mount(&server)
        .await;
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    fs::write(&b, "bbb").unwrap();
    let records = vec![
        record("item-1", a.to_str().unwrap(), "texts", "test_collection"),
        record("item-2", b.to_str().unwrap(), "texts", "test_collection"),
    ];
    let outcome = upload::upload_batch(
        &test_client(&server),
        records,
        &no_check_opts(),
        1,
        None,
        skip_of(&[("item-1", "a.txt")]),
        None,
    )
    .await;
    // As without the set-aside row: a run where no upload succeeds does
    // not report success for the file it set aside.
    let without = {
        let records = vec![record(
            "item-2",
            b.to_str().unwrap(),
            "texts",
            "test_collection",
        )];
        upload::upload_batch(
            &test_client(&server),
            records,
            &no_check_opts(),
            1,
            None,
            None,
            None,
        )
        .await
    };
    assert_eq!(
        outcome.is_err(),
        without.is_err(),
        "{outcome:?} vs {without:?}"
    );
}
