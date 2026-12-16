//! Zip member listing and download from archive.org.
//!
//! archive.org serves a browsable HTML view of ZIP file contents at
//! `/download/{identifier}/{zip_filename}/`. Individual members can be
//! downloaded directly, and JP2 images can be converted to JPEG on the fly
//! by appending `&ext=jpg`.

use tracing::debug;

use super::DownloadOpts;
use crate::client::IaClient;
use crate::error::{IaError, Result};
use crate::upload::s3_error::unescape_xml_text;

/// GET `url` and read its whole body, `what` naming it in the log. With
/// `opts`, the request goes over the HTTP/1.1 download transport and holds a
/// connection slot (see [`DownloadOpts::server_slots`]) until the body is
/// read, like any download; without, it takes no slot.
///
/// A retryable failure (a `429`, a `5xx`, a connection failure or a body
/// that drops) is sent again under the per-file download retry
/// ([`super::with_retries`]): up to [`DownloadOpts::retries`] times, or the
/// default options' count without `opts`, after the server's `Retry-After`
/// or the standard schedule.
async fn fetch_body(
    client: &IaClient,
    url: &str,
    opts: Option<&DownloadOpts>,
    what: &str,
) -> Result<Vec<u8>> {
    let retries = opts.map_or(super::DEFAULT_RETRIES, |opts| opts.retries);
    super::with_retries(
        client,
        what,
        retries,
        // A zip listing or member is one request, not a run: a 429 over
        // the cap fails it without stopping anything else.
        None,
        || fetch_body_once(client, url, opts, what),
        std::ops::ControlFlow::Continue,
    )
    .await
}

/// One attempt of [`fetch_body`].
async fn fetch_body_once(
    client: &IaClient,
    url: &str,
    opts: Option<&DownloadOpts>,
    what: &str,
) -> Result<Vec<u8>> {
    // count_views=false → inject cnt=0 so zip listings/members don't
    // increment the public view counter for the parent item.
    let (response, slot) = match opts {
        Some(opts) => {
            super::fetch_response_via(
                client.range_http(),
                client,
                url,
                None,
                false,
                Some(opts),
                None,
            )
            .await?
        }
        None => (super::fetch_response(client, url, None, false).await?, None),
    };
    let body = response.bytes().await.map_err(|e| {
        debug!(error = %e, "failed to read {what}");
        // A body that drops is a network failure, retried like one.
        IaError::Network(reqwest_middleware::Error::Reqwest(e))
    });
    // The body is read: the connection is closed and its slot goes back.
    drop(slot);
    Ok(body?.to_vec())
}

/// A single entry within a ZIP file on archive.org.
#[derive(Debug, Clone)]
pub struct ZipEntry {
    /// Path within the zip (e.g., "itemname_jp2/itemname_0001.jp2").
    pub path: String,
    /// File size in bytes, if available.
    pub size: Option<u64>,
    /// Last modified timestamp string, if available.
    pub modified: Option<String>,
}

/// List the contents of a ZIP file on archive.org by parsing the HTML zip view.
///
/// Fetches the HTML directory listing at `/download/{identifier}/{zip_filename}/`
/// and parses the table rows to extract file entries.
///
/// Takes no connection slot; [`list_zip_contents_with`] does.
pub async fn list_zip_contents(
    client: &IaClient,
    identifier: &str,
    zip_filename: &str,
) -> Result<Vec<ZipEntry>> {
    list_zip(client, identifier, zip_filename, None).await
}

/// [`list_zip_contents`], holding a connection slot of `opts` on the
/// datanode that serves the listing, like any download.
pub async fn list_zip_contents_with(
    client: &IaClient,
    identifier: &str,
    zip_filename: &str,
    opts: &DownloadOpts,
) -> Result<Vec<ZipEntry>> {
    list_zip(client, identifier, zip_filename, Some(opts)).await
}

async fn list_zip(
    client: &IaClient,
    identifier: &str,
    zip_filename: &str,
    opts: Option<&DownloadOpts>,
) -> Result<Vec<ZipEntry>> {
    // Trailing `/` is required: without it archive.org redirects to the raw
    // binary zip download; with it, the redirect goes to the HTML directory
    // listing page (view_archive.php) that we parse for file entries.
    let url = client.url(&format!(
        "/download/{}/{}/",
        identifier,
        urlencoding::encode(zip_filename),
    ));

    debug!(identifier, zip_filename, "listing zip contents");

    // fetch_response_via (through fetch_body) sends the auth headers and
    // follows redirects keeping them (reqwest strips Authorization on
    // redirect by default).
    let body = fetch_body(client, &url, opts, "zip listing body").await?;
    let html = String::from_utf8_lossy(&body);

    Ok(parse_zip_listing_html(&html))
}

/// Download a single file from within a ZIP on archive.org.
///
/// Uses `fetch_response` internally for auth headers, redirect following with
/// auth preservation, SSRF guard, and HTML error page stripping.
///
/// Takes no connection slot; [`download_zip_member_with`] does.
pub async fn download_zip_member(
    client: &IaClient,
    identifier: &str,
    zip_filename: &str,
    member_path: &str,
) -> Result<Vec<u8>> {
    zip_member(client, identifier, zip_filename, member_path, None).await
}

/// [`download_zip_member`], holding a connection slot of `opts` on the
/// datanode that serves the member, like any download. With
/// [`DownloadOpts::for_item`], the slot comes from the item's pair.
pub async fn download_zip_member_with(
    client: &IaClient,
    identifier: &str,
    zip_filename: &str,
    member_path: &str,
    opts: &DownloadOpts,
) -> Result<Vec<u8>> {
    zip_member(client, identifier, zip_filename, member_path, Some(opts)).await
}

async fn zip_member(
    client: &IaClient,
    identifier: &str,
    zip_filename: &str,
    member_path: &str,
    opts: Option<&DownloadOpts>,
) -> Result<Vec<u8>> {
    let url = build_zip_member_url(client, identifier, zip_filename, member_path);

    debug!(
        identifier,
        zip_filename, member_path, "downloading zip member"
    );

    fetch_body(client, &url, opts, "zip member body").await
}

/// Download a ZIP member and convert to another format (e.g., JP2 → JPEG).
///
/// Uses archive.org's on-the-fly conversion by appending `&ext=jpg` (or
/// similar) to the download URL.
///
/// Uses `fetch_response` internally for auth headers, redirect following with
/// auth preservation, SSRF guard, and HTML error page stripping.
///
/// Takes no connection slot; [`download_zip_member_converted_with`] does.
pub async fn download_zip_member_converted(
    client: &IaClient,
    identifier: &str,
    zip_filename: &str,
    member_path: &str,
    ext: &str,
) -> Result<Vec<u8>> {
    zip_member_converted(client, identifier, zip_filename, member_path, ext, None).await
}

/// [`download_zip_member_converted`], holding a connection slot of `opts`
/// on the datanode that serves the member, like any download.
pub async fn download_zip_member_converted_with(
    client: &IaClient,
    identifier: &str,
    zip_filename: &str,
    member_path: &str,
    ext: &str,
    opts: &DownloadOpts,
) -> Result<Vec<u8>> {
    zip_member_converted(
        client,
        identifier,
        zip_filename,
        member_path,
        ext,
        Some(opts),
    )
    .await
}

async fn zip_member_converted(
    client: &IaClient,
    identifier: &str,
    zip_filename: &str,
    member_path: &str,
    ext: &str,
    opts: Option<&DownloadOpts>,
) -> Result<Vec<u8>> {
    let base_url = build_zip_member_url(client, identifier, zip_filename, member_path);
    let url = format!("{base_url}&ext={ext}");

    debug!(
        identifier,
        zip_filename, member_path, ext, "downloading converted zip member"
    );

    fetch_body(client, &url, opts, "converted zip member body").await
}

/// Find the best JP2 zip file for an item.
///
/// Prefers `{identifier}_jp2.zip` over `{identifier}_raw_jp2.zip`.
/// Returns `None` if no JP2 zip is found.
pub fn find_jp2_zip(identifier: &str, files: &[crate::types::FileMetadata]) -> Option<String> {
    let preferred = format!("{identifier}_jp2.zip");
    let fallback = format!("{identifier}_raw_jp2.zip");

    if files.iter().any(|f| f.name == preferred) {
        return Some(preferred);
    }
    if files.iter().any(|f| f.name == fallback) {
        return Some(fallback);
    }

    // Fall back to any file ending in _jp2.zip
    files
        .iter()
        .find(|f| f.name.ends_with("_jp2.zip"))
        .map(|f| f.name.clone())
}

/// Build the download URL for a zip member.
pub(crate) fn build_zip_member_url(
    client: &IaClient,
    identifier: &str,
    zip_filename: &str,
    member_path: &str,
) -> String {
    let encoded_member = member_path
        .split('/')
        .map(|seg| urlencoding::encode(seg))
        .collect::<Vec<_>>()
        .join("/");

    client.url(&format!(
        "/download/{}/{}/{}",
        identifier,
        urlencoding::encode(zip_filename),
        encoded_member,
    ))
}

/// Parse the HTML zip listing page into `ZipEntry` structs.
///
/// The archive.org zip view (`view_archive.php`) renders a table with rows
/// containing links to files. Real HTML uses unclosed `<td>` tags:
///
/// ```text
/// <tr><td><a href="//archive.org/download/id/zip/path%2Ffile.jp2">path/file.jp2</a>
///     <td id="jpg"><a href="...&ext=jpg">jpg</a>
///     <td>2026-03-24 20:30<td id="size">105368</tr>
/// ```
///
/// We only match lines starting with `<tr>` to avoid picking up navigation
/// links (`#maincontent`, external URLs) that appear elsewhere in the page.
///
/// The link text is the member's path with HTML character references
/// (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&#039;`) that are decoded here, so
/// [`ZipEntry::path`] is the real name and can be passed to
/// [`download_zip_member`].
pub(crate) fn parse_zip_listing_html(html: &str) -> Vec<ZipEntry> {
    let mut entries = Vec::new();

    for line in html.lines() {
        let trimmed = line.trim();

        // Only process table rows — skip navigation/header links outside <tr>.
        if !trimmed.starts_with("<tr>") {
            continue;
        }

        // Look for the first <a href="..."> in the row (the file link).
        if let Some(start) = trimmed.find("<a href=\"") {
            let after_href = &trimmed[start + 9..];
            if let Some(end_quote) = after_href.find('"') {
                let href = &after_href[..end_quote];

                // Skip parent directory links and non-file links
                if href.ends_with('/') || href == ".." || href == "." {
                    continue;
                }

                // Extract the displayed text (filename/path)
                if let Some(tag_close) = after_href.find('>') {
                    let after_tag = &after_href[tag_close + 1..];
                    if let Some(end_a) = after_tag.find("</a>") {
                        let display_name = after_tag[..end_a].trim();
                        if !display_name.is_empty() {
                            let (size, modified) = parse_table_cells(after_tag);
                            entries.push(ZipEntry {
                                // The link text is HTML: `a&b.jp2` is sent
                                // as `a&amp;b.jp2`.
                                path: unescape_xml_text(display_name),
                                size,
                                modified,
                            });
                        }
                    }
                }
            }
        }
    }

    entries
}

/// Extract size and modified date from the table cells after the file link.
///
/// Real archive.org HTML uses unclosed `<td>` tags with `id` attributes to
/// identify cell types. Positional parsing doesn't work because the cells
/// lack `</td>` closing tags, so we match by `id` attribute instead:
///
/// - `<td id="size">` → file size in bytes
/// - Plain `<td>` with digit content → modified date
/// - `<td id="jpg">` → jpg conversion link (skipped)
fn parse_table_cells(after_link: &str) -> (Option<u64>, Option<String>) {
    let mut size = None;
    let mut modified = None;

    let mut remaining = after_link;

    while let Some(td_start) = remaining.find("<td") {
        let td_tag = &remaining[td_start..];

        // Find the end of the opening tag
        let Some(tag_end) = td_tag.find('>') else {
            break;
        };
        let tag_header = &td_tag[..tag_end];
        let after_tag = &td_tag[tag_end + 1..];

        // Cell content runs until the next `<` (next tag boundary).
        // This handles both closed (`</td>`) and unclosed `<td>` styles.
        let content_end = after_tag.find('<').unwrap_or(after_tag.len());
        let cell_text = after_tag[..content_end].trim();

        if tag_header.contains("id=\"size\"") {
            // Size cell: parse as u64, stripping any comma separators.
            if let Ok(s) = cell_text.replace(',', "").parse::<u64>() {
                size = Some(s);
            }
        } else if !tag_header.contains("id=") && !cell_text.is_empty() && cell_text != "-" {
            // Plain <td> without id — likely the modified date if it has digits.
            if cell_text.chars().any(|c| c.is_ascii_digit()) {
                modified = Some(cell_text.to_string());
            }
        }

        remaining = &td_tag[tag_end + 1..];
    }

    (size, modified)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_zip_url_has_trailing_slash() {
        let config = crate::config::IaConfig::default();
        let client = crate::IaClient::from_config(config).unwrap();
        let url = client.url(&format!(
            "/download/{}/{}/",
            "test-item",
            urlencoding::encode("test_jp2.zip"),
        ));
        assert!(
            url.ends_with('/'),
            "zip listing URL must end with / to get HTML listing instead of binary download"
        );
    }

    /// Test with realistic archive.org HTML (unclosed `<td>` tags, `id` attributes).
    #[test]
    fn parse_zip_listing_real_html() {
        // This matches the actual format served by archive.org's view_archive.php.
        // Uses r##"..."## because HTML contains `"#` (e.g., href="#maincontent").
        let html = r##"
<a href="#maincontent" class="hidden-for-screen-readers">Skip to main content</a>
<p><a href="https://change.org/LetReadersRead">Ask the publishers</a></p>
<table>
<tr><td><a href="//archive.org/download/item/item_jp2.zip/item_jp2%2Fitem_0000.jp2">item_jp2/item_0000.jp2</a><td id="jpg"><a href="//archive.org/download/item/item_jp2.zip/item_jp2%2Fitem_0000.jp2&ext=jpg">jpg</a><td>2026-03-24 20:30<td id="size">105368</tr>
<tr><td><a href="//archive.org/download/item/item_jp2.zip/item_jp2%2Fitem_0001.jp2">item_jp2/item_0001.jp2</a><td id="jpg"><a href="//archive.org/download/item/item_jp2.zip/item_jp2%2Fitem_0001.jp2&ext=jpg">jpg</a><td>2026-03-24 20:31<td id="size">234567</tr>
<tr><td><a href="//archive.org/download/item/item_jp2.zip/item_jp2%2Fitem_0002.jp2">item_jp2/item_0002.jp2</a><td id="jpg"><a href="//archive.org/download/item/item_jp2.zip/item_jp2%2Fitem_0002.jp2&ext=jpg">jpg</a><td>2026-03-24 20:31<td id="size">345678</tr>
</table>
        "##;

        let entries = parse_zip_listing_html(html);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].path, "item_jp2/item_0000.jp2");
        assert_eq!(entries[1].path, "item_jp2/item_0001.jp2");
        assert_eq!(entries[2].path, "item_jp2/item_0002.jp2");
        // Verify size and modified are parsed from unclosed <td> tags
        assert_eq!(entries[0].size, Some(105368));
        assert_eq!(entries[0].modified, Some("2026-03-24 20:30".to_string()));
        assert_eq!(entries[2].size, Some(345678));
    }

    #[test]
    fn parse_zip_listing_skips_navigation_links() {
        // Navigation/header links outside <tr> rows must not be picked up.
        let html = r##"
<a href="#maincontent">Skip to main content</a>
<a href="https://change.org/LetReadersRead">change.org</a>
<tr><td><a href="//archive.org/download/item/zip/item_jp2%2Ffile.jp2">item_jp2/file.jp2</a><td>2026-01-01<td id="size">999</tr>
        "##;

        let entries = parse_zip_listing_html(html);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "item_jp2/file.jp2");
    }

    #[test]
    fn parse_zip_listing_skips_directory_links() {
        let html = r#"
<tr><td><a href="/download/item/item_jp2.zip/">../</a></tr>
<tr><td><a href="/download/item/item_jp2.zip/item_jp2/">item_jp2/</a></tr>
<tr><td><a href="/download/item/item_jp2.zip/item_jp2/file.jp2">item_jp2/file.jp2</a><td>2024-01-01<td id="size">100</tr>
        "#;

        let entries = parse_zip_listing_html(html);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "item_jp2/file.jp2");
    }

    #[test]
    fn parse_zip_listing_empty_html() {
        let entries = parse_zip_listing_html("");
        assert!(entries.is_empty());
    }

    /// Legacy HTML with `</td>` closing tags should still work.
    #[test]
    fn parse_zip_listing_closed_td_tags() {
        let html = r#"
<tr><td><a href="/download/item/zip/file.jp2">file.jp2</a></td><td>2024-01-01</td><td id="size">12345</td></tr>
        "#;

        let entries = parse_zip_listing_html(html);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "file.jp2");
        assert_eq!(entries[0].size, Some(12345));
        assert_eq!(entries[0].modified, Some("2024-01-01".to_string()));
    }

    /// One listing row for `name_html` (the link text as the zip view
    /// sends it), parsed; returns the single entry's path.
    fn parse_one_name(name_html: &str) -> String {
        let html = format!(
            r#"<tr><td><a href="//archive.org/download/item/item.zip/x">{name_html}</a><td>2026-01-01 00:00<td id="size">5</tr>"#
        );
        let entries = parse_zip_listing_html(&html);
        assert_eq!(entries.len(), 1, "{html}");
        assert_eq!(entries[0].size, Some(5));
        entries[0].path.clone()
    }

    /// #117: the link text is HTML; its character references are decoded so
    /// the path is the member's real name.
    #[test]
    fn parse_zip_listing_decodes_ampersand_and_angle_brackets() {
        assert_eq!(parse_one_name("a&amp;b &lt;c&gt;.jp2"), "a&b <c>.jp2");
    }

    #[test]
    fn parse_zip_listing_decodes_quotes() {
        assert_eq!(
            parse_one_name("&quot;q&quot; it&#039;s &apos;x&apos; &#39;y&#x27;.jp2"),
            "\"q\" it's 'x' 'y'.jp2"
        );
    }

    #[test]
    fn parse_zip_listing_decodes_once() {
        // A member literally named `a&amp;b.jp2` is sent as `a&amp;amp;b.jp2`.
        assert_eq!(parse_one_name("a&amp;amp;b.jp2"), "a&amp;b.jp2");
    }

    #[test]
    fn parse_zip_listing_plain_name_unchanged() {
        assert_eq!(
            parse_one_name("dir/plain name_01 (v2).jp2"),
            "dir/plain name_01 (v2).jp2"
        );
    }

    /// #117: a listed name with escaped characters downloads the member it
    /// names: the request path is the real name, percent-encoded.
    #[tokio::test]
    async fn listed_name_with_entities_downloads_that_member() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/item/item.zip/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<tr><td><a href="//archive.org/download/item/item.zip/a%26b%20%3Cc%3E.jp2">a&amp;b &lt;c&gt;.jp2</a><td>2026-01-01 00:00<td id="size">5</tr>"#,
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"bytes".to_vec()))
            .mount(&server)
            .await;

        let client = crate::IaClient::from_config(mock_config(&server.uri())).unwrap();
        let entries = list_zip_contents(&client, "item", "item.zip")
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "a&b <c>.jp2");

        let bytes = download_zip_member(&client, "item", "item.zip", &entries[0].path)
            .await
            .unwrap();
        assert_eq!(bytes, b"bytes");

        let requests = server.received_requests().await.unwrap();
        let member_paths: Vec<&str> = requests
            .iter()
            .map(|r| r.url.path())
            .filter(|p| !p.ends_with('/'))
            .collect();
        assert_eq!(
            member_paths,
            ["/download/item/item.zip/a%26b%20%3Cc%3E.jp2"]
        );
    }

    #[test]
    fn find_jp2_zip_preferred() {
        use std::collections::HashMap;
        let files = vec![
            crate::types::FileMetadata {
                name: "item_jp2.zip".to_string(),
                source: None,
                format: None,
                md5: None,
                size: None,
                mtime: None,
                sha1: None,
                crc32: None,
                original: None,
                rotation: None,
                extra: HashMap::new(),
            },
            crate::types::FileMetadata {
                name: "item_raw_jp2.zip".to_string(),
                source: None,
                format: None,
                md5: None,
                size: None,
                mtime: None,
                sha1: None,
                crc32: None,
                original: None,
                rotation: None,
                extra: HashMap::new(),
            },
        ];
        assert_eq!(
            find_jp2_zip("item", &files),
            Some("item_jp2.zip".to_string())
        );
    }

    #[test]
    fn find_jp2_zip_fallback_to_raw() {
        use std::collections::HashMap;
        let files = vec![crate::types::FileMetadata {
            name: "item_raw_jp2.zip".to_string(),
            source: None,
            format: None,
            md5: None,
            size: None,
            mtime: None,
            sha1: None,
            crc32: None,
            original: None,
            rotation: None,
            extra: HashMap::new(),
        }];
        assert_eq!(
            find_jp2_zip("item", &files),
            Some("item_raw_jp2.zip".to_string())
        );
    }

    #[test]
    fn find_jp2_zip_none() {
        use std::collections::HashMap;
        let files = vec![crate::types::FileMetadata {
            name: "item_meta.xml".to_string(),
            source: None,
            format: None,
            md5: None,
            size: None,
            mtime: None,
            sha1: None,
            crc32: None,
            original: None,
            rotation: None,
            extra: HashMap::new(),
        }];
        assert_eq!(find_jp2_zip("item", &files), None);
    }

    fn mock_config(server_uri: &str) -> crate::config::IaConfig {
        let mut config = crate::config::IaConfig::default();
        let host = server_uri
            .strip_prefix("http://")
            .or_else(|| server_uri.strip_prefix("https://"))
            .unwrap_or(server_uri);
        config.general.host = host.to_string();
        config.general.secure = false;
        config
    }

    /// Zip directory listing must send `cnt=0` to suppress view-counting.
    #[tokio::test]
    async fn list_zip_contents_sends_cnt_zero() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/item.zip/"))
            .and(query_param("cnt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<tr><td><a href="/download/test-item/item.zip/file.txt">file.txt</a><td>2024<td id="size">10</tr>"#,
            ))
            .mount(&server)
            .await;

        let client = crate::IaClient::from_config(mock_config(&server.uri())).unwrap();
        let entries = list_zip_contents(&client, "test-item", "item.zip")
            .await
            .expect("list_zip_contents should succeed when cnt=0 is sent");
        assert_eq!(entries.len(), 1);
    }

    /// `download_zip_member_converted` builds URLs with IA's `&ext=` quirk
    /// (no preceding `?`). Verify `cnt=0` is still sent as a proper query
    /// parameter and the `&ext=` segment is preserved in the path.
    #[tokio::test]
    async fn download_zip_member_converted_sends_cnt_zero() {
        use wiremock::matchers::{method, query_param, query_param_is_missing};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            // wiremock decodes the request path; the `&ext=jpg` lives in the
            // path (not the query) because of IA's quirky URL form, so the
            // matched path includes it verbatim.
            .and(wiremock::matchers::path(
                "/download/item/zip.zip/page.jp2&ext=jpg",
            ))
            .and(query_param("cnt", "0"))
            // `ext` must NOT appear as a query parameter — it stays in the path.
            .and(query_param_is_missing("ext"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0xff, 0xd8]))
            .mount(&server)
            .await;

        let client = crate::IaClient::from_config(mock_config(&server.uri())).unwrap();
        let bytes = download_zip_member_converted(&client, "item", "zip.zip", "page.jp2", "jpg")
            .await
            .expect("converted zip member download should succeed with cnt=0");
        assert_eq!(bytes, vec![0xff, 0xd8]);
    }

    // -- Retries (#272) --

    /// Mount `status` (with `Retry-After: 1` when `retry_after`) once at
    /// `at`, then 200 with `body`; both expected once.
    async fn mount_flaky(
        server: &wiremock::MockServer,
        at: &str,
        status: u16,
        retry_after: bool,
        body: &[u8],
    ) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        let mut first = ResponseTemplate::new(status);
        if retry_after {
            first = first.insert_header("Retry-After", "1");
        }
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(first)
            .up_to_n_times(1)
            .expect(1)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
            .expect(1)
            .mount(server)
            .await;
    }

    const LISTING: &str = r#"<tr><td><a href="/download/it/it_jp2.zip/it_jp2/p1.jp2">p1.jp2</a><td>2024<td id="size">10</tr>"#;

    /// The sweep's case: a listing answered 503 with `Retry-After: 1`, then
    /// 200, is sent again after the server's wait and succeeds.
    #[tokio::test]
    async fn zip_listing_is_retried_after_503_with_retry_after() {
        let server = wiremock::MockServer::start().await;
        mount_flaky(
            &server,
            "/download/it/it_jp2.zip/",
            503,
            true,
            LISTING.as_bytes(),
        )
        .await;
        let client = crate::IaClient::from_config(mock_config(&server.uri())).unwrap();
        let started = std::time::Instant::now();
        let entries = list_zip_contents_with(&client, "it", "it_jp2.zip", &DownloadOpts::default())
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(1),
            "Retry-After: 1 was not waited for"
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn zip_member_is_retried_after_503() {
        let server = wiremock::MockServer::start().await;
        mount_flaky(
            &server,
            "/download/it/it_jp2.zip/it_jp2/p1.jp2",
            503,
            false,
            b"jp2",
        )
        .await;
        let client = crate::IaClient::from_config(mock_config(&server.uri())).unwrap();
        let bytes = download_zip_member_with(
            &client,
            "it",
            "it_jp2.zip",
            "it_jp2/p1.jp2",
            &DownloadOpts::default(),
        )
        .await
        .unwrap();
        assert_eq!(bytes, b"jp2");
        server.verify().await;
    }

    /// Without options (no slot), a 429 is retried too.
    #[tokio::test]
    async fn zip_member_without_options_is_retried_after_429() {
        let server = wiremock::MockServer::start().await;
        mount_flaky(
            &server,
            "/download/it/it_jp2.zip/it_jp2/p1.jp2",
            429,
            true,
            b"jp2",
        )
        .await;
        let client = crate::IaClient::from_config(mock_config(&server.uri())).unwrap();
        let bytes = download_zip_member(&client, "it", "it_jp2.zip", "it_jp2/p1.jp2")
            .await
            .unwrap();
        assert_eq!(bytes, b"jp2");
        server.verify().await;
    }

    /// `--retries` bounds the resends; a 404 is not sent again.
    #[tokio::test]
    async fn zip_member_retries_are_bounded_and_404_is_not_retried() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/it/it_jp2.zip/it_jp2/p1.jp2"))
            .respond_with(ResponseTemplate::new(503))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/download/it/it_jp2.zip/it_jp2/p2.jp2"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let client = crate::IaClient::from_config(mock_config(&server.uri())).unwrap();
        let opts = DownloadOpts {
            retries: 1,
            ..Default::default()
        };
        let busy =
            download_zip_member_with(&client, "it", "it_jp2.zip", "it_jp2/p1.jp2", &opts).await;
        assert!(
            matches!(busy, Err(IaError::Http { status: 503, .. })),
            "{busy:?}"
        );
        let missing =
            download_zip_member_with(&client, "it", "it_jp2.zip", "it_jp2/p2.jp2", &opts).await;
        assert!(
            matches!(missing, Err(IaError::Http { status: 404, .. })),
            "{missing:?}"
        );
        server.verify().await;
    }

    /// A body that drops before its `Content-Length` is read again.
    #[tokio::test]
    async fn zip_member_body_that_drops_is_retried() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for complete in [false, true] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let mut head = Vec::new();
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).await.unwrap();
                    assert!(n > 0, "client closed before sending its request");
                    head.extend_from_slice(&buf[..n]);
                }
                let body: &[u8] = if complete { b"0123456789" } else { b"012" };
                let reply = "HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\n";
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.write_all(body).await;
                let _ = stream.flush().await;
            }
        });
        let mut config = crate::config::IaConfig::default();
        config.general.host = format!("127.0.0.1:{port}");
        config.general.secure = false;
        let client = crate::IaClient::from_config(config).unwrap();
        // A regression fails here instead of hanging the suite.
        let bytes = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            download_zip_member_with(
                &client,
                "it",
                "it_jp2.zip",
                "it_jp2/p1.jp2",
                &DownloadOpts::default(),
            ),
        )
        .await
        .expect("zip member download hung")
        .unwrap();
        assert_eq!(bytes, b"0123456789");
        tokio::time::timeout(std::time::Duration::from_secs(30), server)
            .await
            .expect("the test server did not see the retry")
            .unwrap();
    }
}
