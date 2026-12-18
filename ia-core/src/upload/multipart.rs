//! Multipart upload support for IA S3.
//!
//! Implements the S3 multipart upload protocol:
//! - Initiate: POST /{id}/{key}?uploads → UploadId
//! - Upload part: PUT /{id}/{key}?partNumber={N}&uploadId={ID} → ETag
//! - Complete: POST /{id}/{key}?uploadId={ID} with XML manifest
//! - Resume: GET /{id}?uploads → list, GET /{id}/{key}?uploadId={ID} → parts
//! - Abort: DELETE /{id}/{key}?uploadId={ID}
//! - Cleanup: GET /{id}?uploads (list all), then abort
//!
//! Both listings follow S3 pagination (`IsTruncated` and the next marker).

use super::retry::{
    send_once_with_retry, send_read_with_retry, send_with_retry, Once, Replay, S3Failure,
    S3RetryCtx,
};
use super::stall_watch::bytes_chunks;
use crate::error::{IaError, Result};
use crate::upload::checksum::FileHashes;
use crate::upload::types::{MultipartUploadInfo, PartInfo};
use crate::IaClient;
use bytes::Bytes;

/// Default part size: 100 MiB.
pub const DEFAULT_PART_SIZE: u64 = 100 * 1024 * 1024;

/// The default multipart cutoff: with [`Multipart::Auto`](crate::upload::Multipart::Auto)
/// a file larger than this is a multipart upload from its first attempt,
/// and a file of this size or less is a single PUT. 100 MiB, the part size.
pub const MULTIPART_CUTOFF: u64 = DEFAULT_PART_SIZE;

// ── XML parsing helpers ─────────────────────────────────────────────────────
//
// S3 returns XML for multipart operations. We use simple string matching
// (shared with s3_error.rs) since the XML shapes are well-defined. Every
// field is decoded by `extract_xml_field`, so a listed key compares equal
// to the local name it was escaped from.

use super::s3_error::extract_xml_field;

/// Extract all occurrences of `<Tag>...</Tag>` blocks.
fn extract_xml_blocks<'a>(body: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut blocks = Vec::new();
    let mut search_from = 0;
    while let Some(start) = body[search_from..].find(&open) {
        let abs_start = search_from + start;
        let content_start = abs_start + open.len();
        if let Some(end) = body[content_start..].find(&close) {
            let abs_end = content_start + end + close.len();
            blocks.push(&body[abs_start..abs_end]);
            search_from = abs_end;
        } else {
            break;
        }
    }
    blocks
}

/// Parse the UploadId from an InitiateMultipartUpload response.
///
/// Example XML:
/// ```xml
/// <InitiateMultipartUploadResult>
///   <Bucket>my-item</Bucket>
///   <Key>file.zip</Key>
///   <UploadId>abc123</UploadId>
/// </InitiateMultipartUploadResult>
/// ```
pub fn parse_initiate_response(body: &str) -> Option<String> {
    extract_xml_field(body, "UploadId")
}

/// Parse the list of in-progress multipart uploads for an item.
///
/// Example XML:
/// ```xml
/// <ListMultipartUploadsResult>
///   <Upload>
///     <Key>file.zip</Key>
///     <UploadId>abc123</UploadId>
///     <Initiated>2026-03-06T12:00:00.000Z</Initiated>
///   </Upload>
/// </ListMultipartUploadsResult>
/// ```
pub fn parse_list_uploads_response(body: &str) -> Vec<MultipartUploadInfo> {
    extract_xml_blocks(body, "Upload")
        .into_iter()
        .filter_map(|block| {
            let key = extract_xml_field(block, "Key")?;
            let upload_id = extract_xml_field(block, "UploadId")?;
            let initiated = extract_xml_field(block, "Initiated").unwrap_or_default();
            Some(MultipartUploadInfo {
                key,
                upload_id,
                initiated,
            })
        })
        .collect()
}

/// Parse the list of completed parts for a multipart upload.
///
/// Example XML:
/// ```xml
/// <ListPartsResult>
///   <Part>
///     <PartNumber>1</PartNumber>
///     <ETag>"abc123"</ETag>
///     <Size>104857600</Size>
///   </Part>
/// </ListPartsResult>
/// ```
pub fn parse_list_parts_response(body: &str) -> Vec<PartInfo> {
    extract_xml_blocks(body, "Part")
        .into_iter()
        .filter_map(|block| {
            let part_number: u32 = extract_xml_field(block, "PartNumber")?.parse().ok()?;
            let etag = extract_xml_field(block, "ETag")?;
            let size: u64 = extract_xml_field(block, "Size")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            Some(PartInfo {
                part_number,
                etag,
                size,
            })
        })
        .collect()
}

/// Build the XML manifest for CompleteMultipartUpload.
///
/// Output:
/// ```xml
/// <CompleteMultipartUpload>
///   <Part><PartNumber>1</PartNumber><ETag>"abc"</ETag></Part>
///   <Part><PartNumber>2</PartNumber><ETag>"def"</ETag></Part>
/// </CompleteMultipartUpload>
/// ```
pub fn build_complete_manifest(parts: &[(u32, String)]) -> String {
    let mut xml = String::from("<CompleteMultipartUpload>");
    for (num, etag) in parts {
        // Minimal XML escaping for ETags (defense-in-depth; S3 ETags are
        // always hex strings, but we guard against unexpected characters).
        let safe_etag = etag
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        xml.push_str(&format!(
            "<Part><PartNumber>{num}</PartNumber><ETag>{safe_etag}</ETag></Part>"
        ));
    }
    xml.push_str("</CompleteMultipartUpload>");
    xml
}

use super::{build_s3_item_url, build_s3_url};

// ── S3 operations ───────────────────────────────────────────────────────

/// Initiate a multipart upload. Returns the server-assigned upload ID.
///
/// `POST /{identifier}/{key}?uploads`
///
/// `extra_headers` allows callers to attach metadata (`x-archive-meta*`),
/// `x-archive-auto-make-bucket`, `x-archive-queue-derive`,
/// `x-archive-keep-old-version`, and other item-level headers to the
/// initiate request. IA S3 only accepts metadata at item creation time, so
/// the metadata headers must be sent here. Send the same list to
/// [`complete_upload`]: IA takes the derive decision from the completion
/// request, and a header on both requests reaches IA on whichever one
/// reads it.
///
/// Retries per the shared IA-S3 policy with the default budget. Callers that
/// need a configurable budget go through `upload_file_multipart`.
pub async fn initiate_upload(
    client: &IaClient,
    identifier: &str,
    key: &str,
    extra_headers: &[(String, String)],
) -> Result<String> {
    initiate_upload_with_retry(client, &default_ctx(identifier, key), extra_headers)
        .await
        .map(|(id, _attempts)| id)
}

/// Begin a multipart upload, retrying per the shared IA-S3 policy.
///
/// Retrying is correct here: IA answers throttling with 503 `SlowDown`, which
/// means the request was refused and no upload was created. The cost of not
/// retrying is that `--multipart` fails outright on IA's most common
/// response, while a plain upload survives it.
pub(crate) async fn initiate_upload_with_retry(
    client: &IaClient,
    ctx: &S3RetryCtx<'_>,
    extra_headers: &[(String, String)],
) -> Result<(String, u32)> {
    initiate_upload_counted(client, ctx, extra_headers)
        .await
        .map_err(IaError::from)
}

/// [`initiate_upload_with_retry`], with the attempts made kept on failure
/// too, for the upload's retry count (#290).
async fn initiate_upload_counted(
    client: &IaClient,
    ctx: &S3RetryCtx<'_>,
    extra_headers: &[(String, String)],
) -> std::result::Result<(String, u32), S3Failure> {
    let (access, secret) = client.require_auth().map_err(|e| S3Failure::plain(e, 0))?;
    let (identifier, key) = (ctx.identifier, ctx.key);
    let url = format!(
        "{}?uploads",
        build_s3_url(client, identifier, key).map_err(|e| S3Failure::plain(e, 0))?
    );

    let (body, attempts) = send_read_with_retry(ctx, "initiate multipart", |_watch| {
        let mut req = client
            .upload_http()
            .post(&url)
            .header("Authorization", format!("LOW {access}:{secret}"))
            .header("Content-Length", "0");
        // Values as bytes: since `http` 1.6 a `&str` value is refused when
        // it holds non-ASCII, which a custom header may.
        for (k, v) in extra_headers {
            req = req.header(k.as_str(), v.as_bytes().to_vec());
        }
        req.send()
    })
    .await?;

    let id = parse_initiate_response(&body).ok_or_else(|| {
        S3Failure::plain(
            IaError::UploadFailed {
                identifier: identifier.into(),
                key: key.into(),
                message: "initiate response missing UploadId".into(),
                status: None,
            },
            attempts,
        )
    })?;
    Ok((id, attempts))
}

/// Upload a single part. Returns the ETag for the completion manifest: the
/// quoted hex MD5 after the body was sent as sent.
///
/// `PUT /{identifier}/{key}?partNumber={N}&uploadId={ID}`
///
/// The part carries `Content-MD5`, which IA checks on receipt: a part whose
/// bytes arrive changed is refused with `BadDigest` instead of being found
/// at completion. IA's completion check then compares each manifest entry
/// against the part it holds, and an accepted completion is the upload's
/// verification. That only means something when the manifest carries what
/// was sent, so the local MD5 is always used; the `ETag` header IA returns
/// (the part's md5, observed 2026-10-05) is not echoed back, and one that
/// differs is logged at debug.
///
/// Retries per the shared IA-S3 policy with the default budget. Callers that
/// need a configurable budget, or no `Content-MD5` (`--no-verify`), go
/// through `upload_file_multipart`.
pub async fn upload_part(
    client: &IaClient,
    identifier: &str,
    key: &str,
    upload_id: &str,
    part_number: u32,
    body: Vec<u8>,
) -> Result<String> {
    let body = Bytes::from(body);
    let ctx = S3RetryCtx {
        total_bytes: body.len() as u64,
        ..default_ctx(identifier, key)
    };
    upload_part_with_retry(client, &ctx, upload_id, part_number, body, true)
        .await
        .map(|(etag, _attempts)| etag)
        .map_err(IaError::from)
}

/// Upload one part, retrying per the shared IA-S3 policy.
///
/// The body is a `Bytes` so that rebuilding the request on each attempt is a
/// refcount bump, not a copy of the part. Holding the part across the backoff
/// is deliberate: re-reading it from disk would cost an I/O round trip on
/// every attempt, including the common single-attempt case, and the caller
/// already has the buffer in hand.
///
/// `content_md5` sends the part's md5 as `Content-MD5` so IA checks the
/// bytes on receipt; the part loop passes `opts.verify`, so `--no-verify`
/// skips the header here as on a single PUT.
///
/// Returns the [`S3Failure`] rather than a flattened error so the part loop
/// can tell a permanent refusal (the S3 code) from a spent budget (the
/// attempt count) and word its message accordingly.
pub(crate) async fn upload_part_with_retry(
    client: &IaClient,
    ctx: &S3RetryCtx<'_>,
    upload_id: &str,
    part_number: u32,
    body: Bytes,
    content_md5: bool,
) -> std::result::Result<(String, u32), S3Failure> {
    let (access, secret) = client.require_auth().map_err(|e| S3Failure {
        error: Box::new(e),
        code: None,
        attempts: 0,
    })?;
    let object_url = build_s3_url(client, ctx.identifier, ctx.key).map_err(|e| S3Failure {
        error: Box::new(e),
        code: None,
        attempts: 0,
    })?;
    let url = format!(
        "{}?partNumber={}&uploadId={}",
        object_url,
        part_number,
        urlencoding::encode(upload_id),
    );
    let content_length = body.len();
    let digest = {
        use md5::{Digest, Md5};
        Md5::digest(&body)
    };
    let local_md5 = format!("\"{}\"", super::checksum::to_hex(&digest));
    let md5_b64 = content_md5.then(|| super::single::base64_encode(&digest));

    // The part goes out as a watched stream of 64 KiB slices (no copy), so a
    // server that stops reading is caught by the stall detector. The
    // explicit Content-Length keeps the transfer unchunked, as IA requires.
    let sent = send_with_retry(ctx, &format!("upload part {part_number}"), |watch| {
        let stream = watch.wrap(bytes_chunks(body.clone()), content_length as u64);
        let mut req = client
            .upload_http()
            .put(&url)
            .header("Authorization", format!("LOW {access}:{secret}"))
            .header("Content-Length", content_length.to_string());
        if let Some(b64) = &md5_b64 {
            req = req.header("Content-MD5", b64.as_str());
        }
        req.body(reqwest::Body::wrap_stream(stream)).send()
    })
    .await?;

    // The manifest carries the MD5 of what was sent, never a value IA gave
    // back: IA's completion check compares the manifest against the part it
    // holds, which proves nothing if the manifest echoes IA's own value.
    if let Some(server_etag) = sent
        .response
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
    {
        if !server_etag.eq_ignore_ascii_case(&local_md5) {
            tracing::debug!(
                identifier = ctx.identifier,
                key = ctx.key,
                part = part_number,
                server_etag,
                local_md5,
                "part PUT returned an ETag that differs from the local md5"
            );
        }
    }
    Ok((local_md5, sent.attempts))
}

/// Complete a multipart upload by sending the manifest.
///
/// `POST /{identifier}/{key}?uploadId={ID}` with XML body
///
/// `extra_headers` is the same item-level header list that went on the
/// initiate request (see [`initiate_upload`]). The completion request
/// creates the task that writes the object, and that is where IA reads
/// `x-archive-queue-derive` and `x-archive-keep-old-version`; a completion
/// without `x-archive-queue-derive: 0` queues a derive whatever the initiate
/// request said (#62). A `Content-Type` or `Content-Length` in the list is
/// left out here: they describe the object, and this request's body is the
/// manifest.
///
/// Retries per the shared IA-S3 policy with the default budget. Callers that
/// need a configurable budget go through `upload_file_multipart`.
///
/// This function knows only the part ETags, not the file, so it cannot
/// check what the item holds: a `NoSuchUpload` answer is always returned
/// as an error, even on a retry where an earlier attempt may have applied.
/// `upload_file_multipart` checks the item's md5 in that case.
///
/// A completion whose answer was lost is sent again only when the tasks API
/// shows no task completing this upload id: IA queues one per accepted
/// completion, and a second one for the same upload id fails and blocks the
/// item. When the tasks API cannot answer, this fails without sending again.
pub async fn complete_upload(
    client: &IaClient,
    identifier: &str,
    key: &str,
    upload_id: &str,
    parts: &[(u32, String)],
    extra_headers: &[(String, String)],
) -> Result<()> {
    complete_upload_with_retry(
        client,
        &default_ctx(identifier, key),
        upload_id,
        parts,
        extra_headers,
        None,
    )
    .await
    .map(|_attempts| ())
}

/// Finish a multipart upload, retrying per the shared IA-S3 policy.
///
/// Handles the one case where a retry changes the meaning of the answer. If
/// the completion applied and only the response was lost, the next attempt
/// gets `NoSuchUpload`, because a completed upload is no longer in progress.
/// Treating that as failure is wrong twice over: the upload succeeded, and
/// the caller's recovery is to re-upload the whole file, since
/// `list_uploads` cannot see a completed upload either.
///
/// `NoSuchUpload` is only evidence of that on a later attempt. On the first
/// attempt it means what it says — unknown or already-aborted upload id — and
/// is surfaced. On a later attempt it is success only when `local` is given
/// and the item lists `key` with the local file's size and md5 (#205).
///
/// On IA, though, the upload id goes away only when the completion task
/// runs: the POST only queues it, and until the task runs IA accepts
/// another completion of the same upload id and queues a second task. That
/// task fails, because the first already joined the parts, and its red row
/// blocks the item's later tasks (reported by IA staff on 2026-12-04). So
/// after an attempt whose outcome is unknown (no answer, a transport error,
/// a retryable answer other than a throttle), the completion is sent again
/// only when the tasks API shows no task completing this upload id
/// ([`completion_task_id`]). With such a task the upload is complete; when
/// the tasks API cannot answer, the completion fails without being sent
/// again and the upload stays on IA, to be resumed by a rerun.
pub(crate) async fn complete_upload_with_retry(
    client: &IaClient,
    ctx: &S3RetryCtx<'_>,
    upload_id: &str,
    parts: &[(u32, String)],
    extra_headers: &[(String, String)],
    local: Option<LocalContent<'_>>,
) -> Result<u32> {
    complete_upload_counted(client, ctx, upload_id, parts, extra_headers, local)
        .await
        .map_err(IaError::from)
}

/// [`complete_upload_with_retry`], with the attempts made kept on failure
/// too, for the upload's retry count (#290).
async fn complete_upload_counted(
    client: &IaClient,
    ctx: &S3RetryCtx<'_>,
    upload_id: &str,
    parts: &[(u32, String)],
    extra_headers: &[(String, String)],
    local: Option<LocalContent<'_>>,
) -> std::result::Result<u32, S3Failure> {
    let (access, secret) = client.require_auth().map_err(|e| S3Failure::plain(e, 0))?;
    let (identifier, key) = (ctx.identifier, ctx.key);
    let url = format!(
        "{}?uploadId={}",
        build_s3_url(client, identifier, key).map_err(|e| S3Failure::plain(e, 0))?,
        urlencoding::encode(upload_id),
    );

    let manifest = build_complete_manifest(parts);
    let check = move || completion_replay(client, identifier, upload_id);
    let result = send_once_with_retry(ctx, "complete multipart", check, |_watch| {
        let mut req = client
            .upload_http()
            .post(&url)
            .header("Authorization", format!("LOW {access}:{secret}"))
            .header("Content-Type", "application/xml")
            .header("Content-Length", manifest.len().to_string());
        for (k, v) in extra_headers {
            // The body here is the manifest, not the object. A custom
            // Content-Type or Content-Length describes the object and would
            // be appended as a second value next to the manifest's own.
            if k.eq_ignore_ascii_case("content-type") || k.eq_ignore_ascii_case("content-length") {
                continue;
            }
            // As bytes, as on the initiate request.
            req = req.header(k.as_str(), v.as_bytes().to_vec());
        }
        req.body(manifest.clone()).send()
    })
    .await;

    match result {
        Ok(Once::Answered(sent)) => Ok(sent.attempts),
        Ok(Once::AppliedEarlier { attempts }) => Ok(attempts),
        // NoSuchUpload after a retry may mean an earlier attempt applied and
        // only its response was lost: a completed upload is no longer in
        // progress. The retry alone does not prove that: a 503 SlowDown means
        // the earlier attempt was not applied, and a dropped connection
        // leaves it unknown. So ask the item whether it holds this content
        // before calling this a success.
        Err(f) if f.code.as_deref() == Some("NoSuchUpload") && f.attempts > 1 => {
            let landed = match local {
                Some(local) => object_landed(client, identifier, key, local).await,
                None => false,
            };
            if landed {
                tracing::debug!(
                    identifier,
                    key,
                    %upload_id,
                    attempts = f.attempts,
                    "completion applied on an earlier attempt; the item holds this content"
                );
                Ok(f.attempts)
            } else {
                tracing::warn!(
                    identifier,
                    key,
                    %upload_id,
                    attempts = f.attempts,
                    "upload id is gone and the item does not show this content; reporting the completion as failed"
                );
                Err(f)
            }
        }
        Err(f) => Err(f),
    }
}

/// How many of an item's tasks the completion check reads: the newest, in
/// each of the active (catalog) and finished (history) lists. A completion
/// queued a moment ago is among them.
const TASKS_LOOKBACK: u32 = 200;

/// The id of a task of `identifier` that completes multipart upload
/// `upload_id`, queued, running, failed or finished, or `None` when the
/// item's newest tasks have none: an IA-S3 completion queues a task whose
/// `args` carry `complete_multipart_upload_id`.
///
/// A `429` is resent under the crate's 429 rule
/// ([`crate::retry::RateLimitRetry`], [`crate::retry::RATE_LIMIT_RETRIES`]
/// resends, no wait above [`crate::retry::RATE_LIMIT_MAX_WAIT`]); the
/// client's own retries cover the rest. Any failure to read the list,
/// including a `429` the rule gives up on, is an error: the callers then
/// neither complete the upload nor resume it, since either could queue a
/// second completion task.
pub(crate) async fn completion_task_id(
    client: &IaClient,
    identifier: &str,
    upload_id: &str,
) -> Result<Option<u64>> {
    let query = crate::tasks::TasksQuery {
        identifier: Some(identifier.to_string()),
        catalog: Some(true),
        history: Some(true),
        summary: Some(false),
        limit: Some(TASKS_LOOKBACK),
        ..Default::default()
    };
    let value = crate::retry::retry_rate_limited(
        crate::retry::RateLimitRetry::new(crate::retry::RATE_LIMIT_RETRIES),
        || crate::tasks::get_tasks_json(client, &query),
        |_, _| {},
    )
    .await?;
    let lists: Vec<&Vec<serde_json::Value>> = ["catalog", "history"]
        .into_iter()
        .filter_map(|list| value.get(list).and_then(serde_json::Value::as_array))
        .collect();
    // An answer with neither list says nothing about the completion.
    if lists.is_empty() {
        return Err(IaError::Http {
            status: 200,
            message: "the tasks API answer had neither a catalog nor a history list".into(),
            retry_after: None,
        });
    }
    let tasks = lists.into_iter().flatten();
    for task in tasks {
        let id = task
            .get("args")
            .and_then(|args| args.get("complete_multipart_upload_id"))
            .and_then(serde_json::Value::as_str);
        if id == Some(upload_id) {
            let task_id = task.get("task_id").and_then(serde_json::Value::as_u64);
            return Ok(Some(task_id.unwrap_or_default()));
        }
    }
    Ok(None)
}

/// The completion's replay check (see [`complete_upload_with_retry`]).
async fn completion_replay(client: &IaClient, identifier: &str, upload_id: &str) -> Replay {
    match completion_task_id(client, identifier, upload_id).await {
        Ok(Some(task_id)) => {
            tracing::info!(
                identifier,
                %upload_id,
                task_id,
                "IA already queued the completion task of this upload"
            );
            Replay::Applied
        }
        Ok(None) => Replay::Send,
        Err(e) => Replay::Unknown(format!(
            "the completion was not sent again, because the tasks API could not say whether \
             IA had already queued it ({e}), and a second completion of one upload fails on \
             IA and blocks the item. The upload is kept; rerun to resume it"
        )),
    }
}

/// The local file a completion is for, as evidence for [`object_landed`].
///
/// There is no md5 field: the file is hashed when the evidence is needed. A
/// md5 the caller holds may come from `--checksums`, which is a claim about
/// the file that nothing on the multipart path checks (the part md5s come
/// from the bytes sent), and the file may have changed since it was hashed.
/// This path is rare, so the extra read costs little.
#[derive(Clone, Copy)]
pub(crate) struct LocalContent<'a> {
    /// The local file.
    pub(crate) path: &'a Path,
    /// The local file's size.
    pub(crate) size: u64,
}

/// Whether the item's metadata lists `key` with the local file's size and
/// md5, that is, whether the item holds this content.
///
/// Used only to disambiguate a `NoSuchUpload` after a retried completion.
/// Name and size alone are not enough: an older file of the same name and
/// size with other content would pass (#205). Every case without that
/// evidence counts as "not there" — a failed metadata fetch, a listing
/// without an md5, a local file that cannot be hashed — and the caller then
/// reports the completion as failed, which is the conservative outcome.
async fn object_landed(
    client: &IaClient,
    identifier: &str,
    key: &str,
    local: LocalContent<'_>,
) -> bool {
    let item = match client.get_item(identifier).await {
        Ok(item) => item,
        Err(e) => {
            tracing::debug!(identifier, key, error = %e, "could not fetch item metadata to confirm completion");
            return false;
        }
    };
    let Some(listed) = item.files.iter().find(|f| f.name == key) else {
        tracing::debug!(identifier, key, "the item does not list the file");
        return false;
    };
    if listed.size != Some(local.size) {
        tracing::debug!(identifier, key, listed = ?listed.size, local = local.size, "the item lists the file at another size");
        return false;
    }
    let Some(listed_md5) = listed.md5.as_deref() else {
        tracing::debug!(identifier, key, "the item lists the file without an md5");
        return false;
    };
    let local_md5 = match super::checksum::compute_file_md5_async(local.path).await {
        Ok(md5) => md5,
        Err(e) => {
            tracing::debug!(identifier, key, error = %e, "could not hash the local file to confirm completion");
            return false;
        }
    };
    let same = listed_md5.eq_ignore_ascii_case(&local_md5);
    if !same {
        tracing::debug!(
            identifier,
            key,
            listed_md5,
            local_md5,
            "the item holds other content under this name"
        );
    }
    same
}

/// Abort a multipart upload.
///
/// `DELETE /{identifier}/{key}?uploadId={ID}`
pub async fn abort_upload(
    client: &IaClient,
    identifier: &str,
    key: &str,
    upload_id: &str,
) -> Result<()> {
    abort_upload_with_ctx(client, &default_ctx(identifier, key), upload_id).await
}

/// Abort a multipart upload with the caller's retry budget.
pub(crate) async fn abort_upload_with_ctx(
    client: &IaClient,
    ctx: &S3RetryCtx<'_>,
    upload_id: &str,
) -> Result<()> {
    let (access, secret) = client.require_auth()?;
    let url = format!(
        "{}?uploadId={}",
        build_s3_url(client, ctx.identifier, ctx.key)?,
        urlencoding::encode(upload_id),
    );

    let result = send_with_retry(ctx, "abort multipart", |_watch| {
        client
            .upload_http()
            .delete(&url)
            .header("Authorization", format!("LOW {access}:{secret}"))
            .send()
    })
    .await;
    match result {
        Ok(_) => Ok(()),
        // Already gone (completed, expired, or aborted by another run). The
        // caller wanted it gone; `ia-cli upload cleanup --abort-all` must not
        // stop at the first upload that no longer exists.
        Err(f) if f.code.as_deref() == Some("NoSuchUpload") => {
            tracing::debug!(
                identifier = ctx.identifier,
                key = ctx.key,
                %upload_id,
                "multipart upload already gone; nothing to abort"
            );
            Ok(())
        }
        Err(f) => Err(*f.error),
    }
}

/// Retry context for the public S3 wrappers, which take no caller-supplied
/// budget: `initiate_upload`, `upload_part`, `complete_upload`,
/// `abort_upload`, `list_uploads` and `list_parts`.
///
/// These carry no progress of their own, but they must not silently lose the
/// retries they had while the middleware was doing it for them. The wrappers
/// are consumed outside this workspace, where a signature that still
/// compiles would otherwise hide the loss. Inside `upload_file_multipart`
/// every call uses the caller's `--retries` and backoff bounds instead.
fn default_ctx<'a>(identifier: &'a str, key: &'a str) -> S3RetryCtx<'a> {
    S3RetryCtx {
        identifier,
        key,
        retries: DEFAULT_RETRIES,
        backoff: super::retry::backoff_policy(
            DEFAULT_RETRY_MIN_DELAY,
            DEFAULT_RETRY_MAX_DELAY,
            DEFAULT_RETRIES,
        ),
        bytes_sent: 0,
        total_bytes: 0,
        progress: None,
    }
}

/// Matches the attempt count the retry middleware used to give these calls.
const DEFAULT_RETRIES: u32 = 3;
const DEFAULT_RETRY_MIN_DELAY: std::time::Duration = std::time::Duration::from_secs(1);
const DEFAULT_RETRY_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

/// List all in-progress multipart uploads for an item.
///
/// `GET /{identifier}?uploads`
///
/// Returns an empty list when the item does not exist yet (`NoSuchBucket`),
/// so callers can fall through to a fresh initiate on a new item.
pub async fn list_uploads(client: &IaClient, identifier: &str) -> Result<Vec<MultipartUploadInfo>> {
    list_uploads_with_ctx(client, &default_ctx(identifier, "")).await
}

/// Whether a listing page says more follows, and the marker for the next
/// request: `<IsTruncated>true</IsTruncated>` plus the named marker
/// element. S3 pages at 1000 entries; whether IA does is unknown, so the
/// protocol is followed either way. A page that is truncated but gives no
/// marker ends the walk with what was read rather than asking for the same
/// page again.
fn next_page_marker(body: &str, marker_tag: &str) -> Option<String> {
    let truncated =
        extract_xml_field(body, "IsTruncated").is_some_and(|t| t.eq_ignore_ascii_case("true"));
    if !truncated {
        return None;
    }
    extract_xml_field(body, marker_tag).filter(|m| !m.is_empty())
}

/// List in-progress uploads with the caller's retry budget, following
/// pagination (`key-marker` and `upload-id-marker`).
pub(crate) async fn list_uploads_with_ctx(
    client: &IaClient,
    ctx: &S3RetryCtx<'_>,
) -> Result<Vec<MultipartUploadInfo>> {
    let identifier = ctx.identifier;
    let (access, secret) = client.require_auth()?;
    let base = format!("{}?uploads", build_s3_item_url(client, identifier));

    let mut uploads = Vec::new();
    let mut marker: Option<(String, String)> = None;
    loop {
        let url = match &marker {
            Some((key, id)) => format!(
                "{base}&key-marker={}&upload-id-marker={}",
                urlencoding::encode(key),
                urlencoding::encode(id)
            ),
            None => base.clone(),
        };
        let result = send_read_with_retry(ctx, "list multipart uploads", |_watch| {
            client
                .upload_http()
                .get(&url)
                .header("Authorization", format!("LOW {access}:{secret}"))
                .send()
        })
        .await;

        let body = match result {
            Ok((body, _attempts)) => body,
            // A brand-new item has no bucket yet, so there is nothing in
            // progress to list. Treat that as an empty result; the initiate
            // POST that follows carries x-archive-auto-make-bucket and
            // creates the item.
            Err(f) if f.code.as_deref() == Some("NoSuchBucket") => {
                tracing::debug!(
                    identifier,
                    "item does not exist yet; no multipart uploads to resume"
                );
                return Ok(Vec::new());
            }
            Err(f) => return Err(*f.error),
        };
        uploads.extend(parse_list_uploads_response(&body));
        let next_key = next_page_marker(&body, "NextKeyMarker");
        let next_id = next_page_marker(&body, "NextUploadIdMarker");
        match (next_key, next_id) {
            // A marker equal to the one just sent would fetch the same
            // page forever; stop with what was read.
            (Some(key), Some(id)) if marker.as_ref() != Some(&(key.clone(), id.clone())) => {
                marker = Some((key, id))
            }
            _ => return Ok(uploads),
        }
    }
}

/// List completed parts for a multipart upload.
///
/// `GET /{identifier}/{key}?uploadId={ID}`
pub async fn list_parts(
    client: &IaClient,
    identifier: &str,
    key: &str,
    upload_id: &str,
) -> Result<Vec<PartInfo>> {
    list_parts_with_ctx(client, &default_ctx(identifier, key), upload_id).await
}

/// List completed parts with the caller's retry budget, following
/// pagination (`part-number-marker`).
pub(crate) async fn list_parts_with_ctx(
    client: &IaClient,
    ctx: &S3RetryCtx<'_>,
    upload_id: &str,
) -> Result<Vec<PartInfo>> {
    let (access, secret) = client.require_auth()?;
    let base = format!(
        "{}?uploadId={}",
        build_s3_url(client, ctx.identifier, ctx.key)?,
        urlencoding::encode(upload_id),
    );

    let mut parts = Vec::new();
    let mut marker: Option<String> = None;
    loop {
        let url = match &marker {
            Some(m) => format!("{base}&part-number-marker={}", urlencoding::encode(m)),
            None => base.clone(),
        };
        let (body, _attempts) = send_read_with_retry(ctx, "list parts", |_watch| {
            client
                .upload_http()
                .get(&url)
                .header("Authorization", format!("LOW {access}:{secret}"))
                .send()
        })
        .await?;
        parts.extend(parse_list_parts_response(&body));
        match next_page_marker(&body, "NextPartNumberMarker") {
            // A marker equal to the one just sent would fetch the same
            // page forever; stop with what was read.
            Some(m) if marker.as_deref() != Some(m.as_str()) => marker = Some(m),
            _ => return Ok(parts),
        }
    }
}

// ── Full multipart upload ───────────────────────────────────────────────

use crate::upload::types::{
    UploadOpts, UploadProgress, UploadProgressStatus, UploadResult, UploadStatus,
};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Upload a file using the S3 multipart protocol.
///
/// Flow: check for resume → initiate (if fresh) → split into parts → upload
/// each part with retry → complete.
///
/// A part that fails for good, whether IA refused it or its retry budget
/// ran out, does not abort the upload: the parts IA already holds stay, the
/// error names the upload ID, a rerun resumes from those parts, and
/// `ia-cli upload cleanup` discards them (#18). Killing the process never
/// aborted, so the two paths now behave alike.
///
/// `part_size` controls the split size. Use [`DEFAULT_PART_SIZE`] for production.
/// A smaller value can be passed for testing.
///
/// `is_first_file` / `is_last_file` / `size_hint` control the same IA S3
/// headers as the single-PUT path (`x-archive-auto-make-bucket`,
/// `x-archive-queue-derive`, `x-archive-keep-old-version`,
/// `x-archive-size-hint`, the metadata headers, the custom headers), sent
/// on both the initiate POST and the completion POST.
///
/// `hashes` is the file's md5 and per-part md5s at `part_size` when the
/// caller already read the file (`upload_file` does, for the skip check);
/// `None` when it did not (`--clobber --no-verify`). With hashes whose
/// `parts` is empty (a md5 from `--checksums`), a resume check hashes the
/// file itself. The whole-file md5, when known, becomes `UploadResult.md5`.
#[allow(clippy::too_many_arguments)]
pub async fn upload_file_multipart(
    client: &IaClient,
    identifier: &str,
    file: &Path,
    key: &str,
    opts: &UploadOpts,
    part_size: u64,
    is_first_file: bool,
    is_last_file: bool,
    size_hint: Option<u64>,
    progress: Option<Arc<dyn Fn(UploadProgress) + Send + Sync>>,
    hashes: Option<&FileHashes>,
) -> Result<UploadResult> {
    upload_file_multipart_counted(
        client,
        identifier,
        file,
        key,
        opts,
        part_size,
        is_first_file,
        is_last_file,
        size_hint,
        progress,
        hashes,
        &AtomicU32::new(0),
    )
    .await
}

/// [`upload_file_multipart`], keeping `retries_spent` at the re-sends made
/// so far across the upload's requests, so a caller that gets an error
/// still knows how many there were (#290). The count is the re-sends of
/// the initiate request, the parts and the completion request, as on
/// success, including those of the request that failed. The listings read
/// to decide on a resume are not counted, on success or failure.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn upload_file_multipart_counted(
    client: &IaClient,
    identifier: &str,
    file: &Path,
    key: &str,
    opts: &UploadOpts,
    part_size: u64,
    is_first_file: bool,
    is_last_file: bool,
    size_hint: Option<u64>,
    progress: Option<Arc<dyn Fn(UploadProgress) + Send + Sync>>,
    hashes: Option<&FileHashes>,
    retries_spent: &AtomicU32,
) -> Result<UploadResult> {
    if part_size == 0 {
        return Err(IaError::UploadFailed {
            identifier: identifier.into(),
            key: key.into(),
            message: "part_size must be greater than 0".into(),
            status: None,
        });
    }

    let start = Instant::now();
    let file_size = tokio::fs::metadata(file).await?.len();
    let control_ctx = S3RetryCtx {
        identifier,
        key,
        retries: opts.retries,
        backoff: opts.backoff(),
        bytes_sent: 0,
        total_bytes: file_size,
        progress: progress.clone(),
    };

    // Dry run: report what would happen without contacting the server
    if opts.dry_run {
        return Ok(UploadResult {
            identifier: identifier.into(),
            key: key.into(),
            status: UploadStatus::DryRun,
            bytes: file_size,
            md5: hashes.map(|h| h.md5.clone()),
            elapsed_ms: start.elapsed().as_millis() as u64,
            retries: 0,
        });
    }

    // Report verifying phase
    if let Some(ref cb) = progress {
        cb(UploadProgress {
            identifier: identifier.into(),
            key: key.into(),
            bytes_sent: 0,
            total_bytes: file_size,
            status: UploadProgressStatus::Verifying,
        });
    }

    // One upload of this key to this item at a time on this machine, from
    // the resume check to the completion: two runs that resumed one upload
    // would both complete it (see key_lock).
    let s3_url = build_s3_url(client, identifier, key)?;
    let _lock =
        super::key_lock::lock_upload(opts.lock_dir.as_deref(), &s3_url, identifier, key).await;

    // Try to resume an existing upload whose parts match this file.
    let part_md5s = hashes
        .filter(|h| !h.parts.is_empty())
        .map(|h| h.parts.as_slice());
    let (upload_id, existing_parts) =
        try_resume(client, &control_ctx, file, file_size, part_size, part_md5s).await?;

    // The item-level headers, under the single PUT's rules. The single PUT
    // sends them all on its one request; a multipart upload sends the same
    // list on the initiate request and on the completion request, so a
    // header reaches IA on whichever of the two reads it. IA takes the
    // derive decision from the completion request (#62).
    let item_headers = {
        use crate::upload::headers::encode_metadata_headers;
        let mut hdrs = Vec::new();

        // Metadata headers (first file only, same as single-PUT path)
        if is_first_file && !opts.metadata.is_empty() {
            hdrs.extend(encode_metadata_headers(&opts.metadata)?);
        }

        // x-archive-auto-make-bucket (first file only)
        if is_first_file && !opts.no_auto_make_bucket {
            hdrs.push(("x-archive-auto-make-bucket".to_string(), "1".to_string()));
        }

        // x-archive-size-hint (first file only, caller provides), unless
        // the custom headers set it
        if let Some(hint) = size_hint.filter(|_| !opts.sets_header("x-archive-size-hint")) {
            hdrs.push(("x-archive-size-hint".to_string(), hint.to_string()));
        }

        // x-archive-keep-old-version: 1 unless no_backup
        if !opts.no_backup {
            hdrs.push(("x-archive-keep-old-version".to_string(), "1".to_string()));
        }

        // x-archive-queue-derive: only 1 on last file (unless no_derive)
        if opts.no_derive || !is_last_file {
            hdrs.push(("x-archive-queue-derive".to_string(), "0".to_string()));
        } else {
            hdrs.push(("x-archive-queue-derive".to_string(), "1".to_string()));
        }

        // Custom headers from opts
        hdrs.extend(opts.headers.iter().cloned());

        hdrs
    };

    // Retries across every request of this upload, for UploadResult.
    let mut total_retries = 0u32;

    let (upload_id, mut completed_parts) = match upload_id {
        Some(id) => {
            tracing::info!(
                identifier,
                key,
                upload_id = %id,
                existing_parts = existing_parts.len(),
                "resuming multipart upload"
            );
            let parts: Vec<(u32, String)> = existing_parts
                .into_iter()
                .map(|p| (p.part_number, p.etag))
                .collect();
            (id, parts)
        }
        None => {
            let (id, attempts) = initiate_upload_counted(client, &control_ctx, &item_headers)
                .await
                .map_err(|f| {
                    retries_spent.store(f.attempts.saturating_sub(1), Ordering::Relaxed);
                    IaError::from(f)
                })?;
            total_retries += attempts.saturating_sub(1);
            retries_spent.store(total_retries, Ordering::Relaxed);
            tracing::debug!(identifier, key, upload_id = %id, "initiated multipart upload");
            (id, Vec::new())
        }
    };

    // Compute part boundaries
    let part_count = file_size.div_ceil(part_size).max(1) as u32;

    // Upload each part
    for part_num in 1..=part_count {
        // Skip already-completed parts (resume)
        if completed_parts.iter().any(|(n, _)| *n == part_num) {
            continue;
        }

        let offset = (part_num as u64 - 1) * part_size;
        let this_part_size = std::cmp::min(part_size, file_size - offset) as usize;

        // Report progress
        if let Some(ref cb) = progress {
            cb(UploadProgress {
                identifier: identifier.into(),
                key: key.into(),
                bytes_sent: offset,
                total_bytes: file_size,
                status: UploadProgressStatus::Uploading,
            });
        }

        // Retry lives in upload_part_with_retry, which uses the same policy
        // as every other IA-S3 request. This loop owns orchestration only:
        // progress, accounting, and the message when a part is lost.
        let data = read_file_range(file, offset, this_part_size).await?;
        tracing::debug!(
            identifier,
            key,
            part = part_num,
            of = part_count,
            bytes = this_part_size,
            "uploading part"
        );
        let ctx = S3RetryCtx {
            identifier,
            key,
            retries: opts.retries,
            backoff: opts.backoff(),
            bytes_sent: offset,
            total_bytes: file_size,
            progress: progress.clone(),
        };
        let etag = match upload_part_with_retry(
            client,
            &ctx,
            &upload_id,
            part_num,
            Bytes::from(data),
            opts.verify,
        )
        .await
        {
            Ok((etag, attempts)) => {
                // attempts counts the first try, so retries is one fewer.
                total_retries += attempts.saturating_sub(1);
                retries_spent.store(total_retries, Ordering::Relaxed);
                tracing::debug!(identifier, key, part = part_num, %etag, "part uploaded");
                etag
            }
            Err(failure) => {
                retries_spent.store(
                    total_retries + failure.attempts.saturating_sub(1),
                    Ordering::Relaxed,
                );
                // Not aborted: an abort would delete every part IA holds,
                // which is what multipart exists to avoid. The error says
                // where the upload stands and both ways forward (#18).
                let kept = KeptUpload {
                    identifier,
                    key,
                    upload_id: &upload_id,
                    part_num,
                    part_count,
                    parts_on_ia: completed_parts.len(),
                };
                let err = kept.describe(failure);
                tracing::warn!(
                    identifier,
                    key,
                    %upload_id,
                    part = part_num,
                    parts_on_ia = completed_parts.len(),
                    "multipart part failed; upload kept on IA for resume or cleanup"
                );
                return Err(err);
            }
        };

        completed_parts.push((part_num, etag));
    }

    // Sort parts by number — required by S3 CompleteMultipartUpload.
    // When resuming, existing parts may be non-contiguous (e.g. parts 1,3
    // done, part 2 uploaded now) leaving completed_parts out of order.
    completed_parts.sort_by_key(|(num, _)| *num);

    // Complete the multipart upload, with the same item-level headers as
    // the initiate request.
    // Every byte has been sent by now; a backoff here must say so.
    let completion_ctx = S3RetryCtx {
        bytes_sent: file_size,
        ..control_ctx
    };
    let completion_attempts = complete_upload_counted(
        client,
        &completion_ctx,
        &upload_id,
        &completed_parts,
        &item_headers,
        Some(LocalContent {
            path: file,
            size: file_size,
        }),
    )
    .await
    .map_err(|f| {
        retries_spent.store(
            total_retries + f.attempts.saturating_sub(1),
            Ordering::Relaxed,
        );
        IaError::from(f)
    })?;
    total_retries += completion_attempts.saturating_sub(1);
    retries_spent.store(total_retries, Ordering::Relaxed);

    // IA compared every part's md5 from the manifest with the part it holds
    // before answering 2xx, so the completion is the upload.
    if let Some(ref cb) = progress {
        cb(UploadProgress {
            identifier: identifier.into(),
            key: key.into(),
            bytes_sent: file_size,
            total_bytes: file_size,
            status: UploadProgressStatus::Complete,
        });
    }

    if opts.delete_after_upload {
        if let Err(e) = tokio::fs::remove_file(file).await {
            tracing::warn!("failed to delete {} after upload: {e}", file.display());
        }
    }

    Ok(UploadResult {
        identifier: identifier.into(),
        key: key.into(),
        status: UploadStatus::Uploaded,
        bytes: file_size,
        md5: hashes.map(|h| h.md5.clone()),
        elapsed_ms: start.elapsed().as_millis() as u64,
        retries: total_retries,
    })
}

/// What the user needs to know when a part fails for good and the upload is
/// left on IA: which part, why, the upload ID, how many parts IA holds, and
/// the two ways forward.
struct KeptUpload<'a> {
    identifier: &'a str,
    key: &'a str,
    upload_id: &'a str,
    part_num: u32,
    part_count: u32,
    parts_on_ia: usize,
}

impl KeptUpload<'_> {
    /// The error for a part failure. Two wordings, chosen on the S3 code:
    /// a permanent refusal (`AccessDenied`, `InvalidAccessKeyId`,
    /// `MissingContentLength`, ...) says "refused by IA" and asks the user to
    /// fix the cause before rerunning; a spent budget says how many attempts were
    /// made. Both carry the upload ID and name `ia-cli upload cleanup ... --abort`.
    ///
    /// An `UploadFailed` is reworded as above; an `UploadStalled` (#38,
    /// #40) as "part N of M stalled K times (no bytes were sent for W s)"
    /// or "(no answer came within R s after the request was sent)". Anything
    /// else the part request produced, in practice IA's spam rejection
    /// (`SpamDetected`), is fatal for the whole item and passes through
    /// unchanged so the item loop still stops on it.
    fn describe(&self, failure: S3Failure) -> IaError {
        let refused = failure
            .code
            .as_deref()
            .is_some_and(|code| !super::s3_error::is_retryable_code(code));
        let (status, detail) = match *failure.error {
            IaError::UploadFailed {
                status, message, ..
            } => (
                status,
                Self::detail(&message, self.part_num, failure.attempts),
            ),
            IaError::UploadStalled {
                window_secs,
                stalls,
                response_secs,
                unanswered,
                ..
            } => {
                let kept = self.kept_sentence();
                let detail =
                    crate::error::stall_detail(stalls, unanswered, window_secs, response_secs);
                // Attempts can exceed stalls when an earlier attempt failed
                // some other way; say so, as the UploadFailed arm does.
                let attempts = if failure.attempts > 1 {
                    format!(", after {} attempts", failure.attempts)
                } else {
                    String::new()
                };
                return IaError::UploadFailed {
                    identifier: self.identifier.into(),
                    key: self.key.into(),
                    message: format!(
                        "part {} of {} stalled {stalls} {} ({detail}{attempts}): \
                         multipart upload {} {kept}; rerun the same command to resume, or discard it \
                         with: ia-cli upload cleanup {} {} --abort",
                        self.part_num,
                        self.part_count,
                        if stalls == 1 { "time" } else { "times" },
                        self.upload_id,
                        self.identifier,
                        shell_word(self.key)
                    ),
                    status: None,
                };
            }
            other => return other,
        };
        let kept = self.kept_sentence();
        let what = if refused {
            format!(
                "part {} of {} refused by IA ({detail})",
                self.part_num, self.part_count
            )
        } else if failure.attempts > 1 {
            format!(
                "part {} of {} failed after {} attempts ({detail})",
                self.part_num, self.part_count, failure.attempts
            )
        } else {
            format!(
                "part {} of {} failed ({detail})",
                self.part_num, self.part_count
            )
        };
        let fix = if refused { "fix the cause and " } else { "" };
        IaError::UploadFailed {
            identifier: self.identifier.into(),
            key: self.key.into(),
            message: format!(
                "{what}: multipart upload {} {kept}; {fix}rerun the same command to resume, \
                 or discard it with: ia-cli upload cleanup {} {} --abort",
                self.upload_id,
                self.identifier,
                shell_word(self.key)
            ),
            status,
        }
    }

    /// "is kept with N parts on IA", or "is kept on IA with no parts yet".
    fn kept_sentence(&self) -> String {
        match self.parts_on_ia {
            0 => "is kept on IA with no parts yet".to_string(),
            1 => "is kept with 1 part on IA".to_string(),
            n => format!("is kept with {n} parts on IA"),
        }
    }

    /// The failure's own text without the wrapping `send_with_retry` adds
    /// (the "upload part N failed: " or "upload part N: " prefix and the
    /// "(after N attempts)" suffix), since the message built here says
    /// both in its own words.
    fn detail(message: &str, part_num: u32, attempts: u32) -> String {
        let mut text = message;
        for prefix in [
            format!("upload part {part_num} failed: "),
            format!("upload part {part_num}: "),
        ] {
            if let Some(rest) = text.strip_prefix(prefix.as_str()) {
                text = rest;
            }
        }
        let suffix = format!(" (after {attempts} attempts)");
        text.strip_suffix(suffix.as_str())
            .unwrap_or(text)
            .to_string()
    }
}

/// `word` as it can be pasted into a shell: as is when it is a plain word,
/// in single quotes when it holds whitespace or quote characters (a remote
/// key may, with `--remote-dir` or `--keep-directories`).
fn shell_word(word: &str) -> String {
    if word
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '\'' | '"' | '\\' | '$' | '`'))
    {
        format!("'{}'", word.replace('\'', "'\\''"))
    } else {
        word.to_string()
    }
}

/// Read a range of bytes from a file.
async fn read_file_range(file: &Path, offset: u64, len: usize) -> Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut f = tokio::fs::File::open(file).await?;
    f.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf).await?;
    Ok(buf)
}

/// Find an in-progress upload for this key whose parts match the local file,
/// and return it with those parts.
///
/// Candidates are the item's unfinished uploads for `ctx.key`, newest first
/// by their `Initiated` time (ties and missing times keep the listing's
/// reverse order, S3 listing chronologically). Each candidate's parts are
/// checked with [`validate_parts`] against the local file's size and the
/// md5 of each local range; the first candidate that validates is resumed.
/// One that does not is left in place (an abort would be #18's mistake
/// again) and reported at warn with its upload ID, so `ia-cli upload cleanup`
/// can discard it. With no valid candidate, `None`: the caller initiates a
/// fresh upload.
///
/// A valid candidate that holds every part of the file may have been
/// completed already (IA lists it until the completion task runs), so it
/// is resumed only when the tasks API shows no completion task for it
/// ([`completion_task_id`]); with one, it is skipped with a warning and a
/// fresh upload starts; when the tasks API cannot answer, the file fails
/// and nothing is sent. A candidate missing parts (of the file as it is
/// now) was completed only if the file grew since: it is checked the same
/// way, but resumed when the tasks API cannot answer. A candidate with no
/// parts is resumed with no check.
///
/// The local part md5s are `part_md5s` when the caller already read the
/// file; otherwise they come from one read here
/// ([`super::checksum::hash_file_and_parts`]), done only when there is a
/// candidate to check.
async fn try_resume(
    client: &IaClient,
    ctx: &S3RetryCtx<'_>,
    file: &Path,
    file_size: u64,
    part_size: u64,
    part_md5s: Option<&[String]>,
) -> Result<(Option<String>, Vec<PartInfo>)> {
    let uploads = list_uploads_with_ctx(client, ctx).await?;
    let mut candidates: Vec<&MultipartUploadInfo> =
        uploads.iter().rev().filter(|u| u.key == ctx.key).collect();
    // ISO 8601 timestamps sort as strings; the sort is stable.
    candidates.sort_by(|a, b| b.initiated.cmp(&a.initiated));
    if candidates.is_empty() {
        return Ok((None, Vec::new()));
    }

    let hashed;
    let local: &[String] = match part_md5s {
        Some(md5s) => md5s,
        None => {
            hashed = super::checksum::hash_file_and_parts_async(file, part_size).await?;
            &hashed.parts
        }
    };
    let part_count = file_size.div_ceil(part_size).max(1);
    for info in candidates {
        let parts = list_parts_with_ctx(client, ctx, &info.upload_id).await?;
        if let Err(reason) = validate_parts(&parts, file_size, part_size, local) {
            tracing::warn!(
                identifier = ctx.identifier,
                key = ctx.key,
                upload_id = %info.upload_id,
                "not resuming multipart upload {}: {reason}; it is left on IA, discard it \
                 with: ia-cli upload cleanup {} {} --abort",
                info.upload_id,
                ctx.identifier,
                shell_word(ctx.key)
            );
            continue;
        }
        // A candidate with no parts cannot have been completed.
        if parts.is_empty() {
            return Ok((Some(info.upload_id.clone()), parts));
        }
        // validate_parts allows each part number once, within the file's
        // count, so fewer parts than the count is a partial upload of the
        // file as it is now. ia-cli completes an upload only once every part
        // is on IA, so a partial one was completed only if the file grew
        // after its upload: the check is asked, but best effort.
        let full = parts.len() as u64 >= part_count;
        // A completed upload stays listed until IA runs its completion task,
        // and completing it again queues a second task, which fails and
        // blocks the item. A run soon after one that completed this upload,
        // or one that waited for it (key_lock), would do just that.
        match completion_task_id(client, ctx.identifier, &info.upload_id).await {
            Ok(None) => return Ok((Some(info.upload_id.clone()), parts)),
            Ok(Some(task_id)) => tracing::warn!(
                identifier = ctx.identifier,
                key = ctx.key,
                upload_id = %info.upload_id,
                task_id,
                "not resuming multipart upload {}: IA already queued its completion \
                 (task {task_id}), and completing it again would fail on IA; uploading \
                 the whole file again as a new upload",
                info.upload_id
            ),
            // A partial candidate is resumed when the tasks API cannot
            // answer, as before the check existed: failing every rerun
            // during an outage would be worse than the rare grown file.
            Err(e) if !full => {
                tracing::warn!(
                    identifier = ctx.identifier,
                    key = ctx.key,
                    upload_id = %info.upload_id,
                    "resuming multipart upload {}, which is missing parts, without knowing \
                     whether IA queued a completion for it: the tasks API could not say \
                     ({e})",
                    info.upload_id
                );
                return Ok((Some(info.upload_id.clone()), parts));
            }
            Err(e) => {
                return Err(IaError::UploadFailed {
                    identifier: ctx.identifier.into(),
                    key: ctx.key.into(),
                    message: format!(
                        "multipart upload {id} has every part of this file on IA and may \
                         already be completing, but the tasks API could not say whether IA \
                         queued its completion ({e}). It was not resumed and nothing was \
                         sent, because completing an upload twice fails on IA and blocks \
                         the item. Rerun once the tasks API answers; `ia-cli tasks {item}` \
                         lists the item's tasks. If it never answers (keys that cannot \
                         read this item's tasks), first check that the item does not list \
                         the file, then discard the upload with: ia-cli upload cleanup {item} \
                         {key} --abort",
                        id = info.upload_id,
                        item = ctx.identifier,
                        key = shell_word(ctx.key),
                    ),
                    status: None,
                });
            }
        }
    }
    Ok((None, Vec::new()))
}

/// Whether every part IA lists for an upload matches the local file.
///
/// For each part: its number must be within the file's part count at
/// `part_size`; its size, when the listing gave one (0 means it did not),
/// must be the expected size of that part (`part_size`, or what is left of
/// the file for the last part); and its ETag, quotes stripped and case
/// ignored, must equal the md5 of the local range (`local[n - 1]`). A part
/// number listed twice is a mismatch. `Err` names the first offending part
/// and why.
fn validate_parts(
    parts: &[PartInfo],
    file_size: u64,
    part_size: u64,
    local: &[String],
) -> std::result::Result<(), String> {
    let part_count = file_size.div_ceil(part_size).max(1);
    let mut seen = std::collections::HashSet::new();
    for part in parts {
        let n = part.part_number;
        if n == 0 || u64::from(n) > part_count {
            return Err(format!(
                "part {n} is outside this file's {part_count} parts of {part_size} bytes"
            ));
        }
        if !seen.insert(n) {
            return Err(format!("part {n} is listed twice"));
        }
        let offset = u64::from(n - 1) * part_size;
        let expected = part_size.min(file_size - offset);
        if part.size != 0 && part.size != expected {
            return Err(format!(
                "part {n} is {} bytes on IA but {expected} bytes locally",
                part.size
            ));
        }
        let etag = part.etag.trim().trim_matches('"').to_ascii_lowercase();
        match local.get((n - 1) as usize) {
            Some(md5) if *md5 == etag => {}
            _ => {
                return Err(format!(
                    "part {n} has ETag {etag} on IA but the local range's md5 differs"
                ))
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- extract_xml_field --

    #[test]
    fn extract_field_basic() {
        let xml = "<Root><UploadId>abc123</UploadId></Root>";
        assert_eq!(extract_xml_field(xml, "UploadId").unwrap(), "abc123");
    }

    #[test]
    fn extract_field_with_whitespace() {
        let xml = "<Root>\n  <UploadId> abc123 </UploadId>\n</Root>";
        assert_eq!(extract_xml_field(xml, "UploadId").unwrap(), "abc123");
    }

    #[test]
    fn extract_field_missing() {
        let xml = "<Root><Other>value</Other></Root>";
        assert!(extract_xml_field(xml, "UploadId").is_none());
    }

    #[test]
    fn extract_field_decodes_entities() {
        let xml = "<Root><Key>a&amp;b&lt;c&gt;&quot;d&apos;&#38;&#x26;.bin</Key></Root>";
        assert_eq!(extract_xml_field(xml, "Key").unwrap(), "a&b<c>\"d'&&.bin");
    }

    // -- extract_xml_blocks --

    #[test]
    fn extract_blocks_multiple() {
        let xml = "<Root><Item>a</Item><Item>b</Item><Item>c</Item></Root>";
        let blocks = extract_xml_blocks(xml, "Item");
        assert_eq!(blocks.len(), 3);
        assert!(blocks[0].contains("a"));
        assert!(blocks[2].contains("c"));
    }

    #[test]
    fn extract_blocks_none() {
        let xml = "<Root><Other>a</Other></Root>";
        let blocks = extract_xml_blocks(xml, "Item");
        assert!(blocks.is_empty());
    }

    // -- parse_initiate_response --

    #[test]
    fn parse_initiate_success() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<InitiateMultipartUploadResult>
  <Bucket>my-item</Bucket>
  <Key>file.zip</Key>
  <UploadId>VXBsb2FkIElEIGZvciBlbG</UploadId>
</InitiateMultipartUploadResult>"#;
        assert_eq!(
            parse_initiate_response(xml).unwrap(),
            "VXBsb2FkIElEIGZvciBlbG"
        );
    }

    #[test]
    fn parse_initiate_decodes_the_upload_id() {
        let xml = "<InitiateMultipartUploadResult><UploadId>id&amp;1</UploadId>\
                   </InitiateMultipartUploadResult>";
        assert_eq!(parse_initiate_response(xml).unwrap(), "id&1");
    }

    #[test]
    fn parse_initiate_not_xml() {
        assert!(parse_initiate_response("not xml").is_none());
    }

    // -- parse_list_uploads_response --

    #[test]
    fn parse_list_uploads_multiple() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListMultipartUploadsResult>
  <Bucket>my-item</Bucket>
  <Upload>
    <Key>file1.zip</Key>
    <UploadId>upload-1</UploadId>
    <Initiated>2026-03-06T12:00:00.000Z</Initiated>
  </Upload>
  <Upload>
    <Key>file2.zip</Key>
    <UploadId>upload-2</UploadId>
    <Initiated>2026-03-06T13:00:00.000Z</Initiated>
  </Upload>
</ListMultipartUploadsResult>"#;
        let uploads = parse_list_uploads_response(xml);
        assert_eq!(uploads.len(), 2);
        assert_eq!(uploads[0].key, "file1.zip");
        assert_eq!(uploads[0].upload_id, "upload-1");
        assert_eq!(uploads[1].key, "file2.zip");
    }

    /// IA-S3 escapes the listed text; each field comes back as the real
    /// text, so `a&amp;b.bin` compares equal to the local name `a&b.bin`.
    #[test]
    fn parse_list_uploads_decodes_every_field() {
        let xml = r#"<ListMultipartUploadsResult>
  <Upload>
    <Key>a&amp;b.bin</Key>
    <UploadId>id&amp;1</UploadId>
    <Initiated>2026-03-06T12:00:00&#46;000Z</Initiated>
  </Upload>
  <Upload>
    <Key>&lt;x&gt; &quot;y&quot; &apos;z&apos; caf&#233; caf&#xE9;.bin</Key>
    <UploadId>id-2</UploadId>
  </Upload>
</ListMultipartUploadsResult>"#;
        let uploads = parse_list_uploads_response(xml);
        assert_eq!(uploads.len(), 2);
        assert_eq!(uploads[0].key, "a&b.bin");
        assert_eq!(uploads[0].upload_id, "id&1");
        assert_eq!(uploads[0].initiated, "2026-03-06T12:00:00.000Z");
        assert_eq!(uploads[1].key, r#"<x> "y" 'z' café café.bin"#);
    }

    #[test]
    fn parse_list_uploads_empty() {
        let xml = r#"<ListMultipartUploadsResult>
  <Bucket>my-item</Bucket>
</ListMultipartUploadsResult>"#;
        let uploads = parse_list_uploads_response(xml);
        assert!(uploads.is_empty());
    }

    // -- parse_list_parts_response --

    #[test]
    fn parse_list_parts_multiple() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListPartsResult>
  <Bucket>my-item</Bucket>
  <Key>file.zip</Key>
  <UploadId>abc123</UploadId>
  <Part>
    <PartNumber>1</PartNumber>
    <ETag>"etag1"</ETag>
    <Size>104857600</Size>
  </Part>
  <Part>
    <PartNumber>2</PartNumber>
    <ETag>"etag2"</ETag>
    <Size>52428800</Size>
  </Part>
</ListPartsResult>"#;
        let parts = parse_list_parts_response(xml);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].part_number, 1);
        assert_eq!(parts[0].etag, "\"etag1\"");
        assert_eq!(parts[0].size, 104857600);
        assert_eq!(parts[1].part_number, 2);
        assert_eq!(parts[1].size, 52428800);
    }

    /// An ETag listed with escaped quotes, as S3 writes it, decodes to the
    /// quoted form `validate_parts` strips.
    #[test]
    fn parse_list_parts_decodes_the_etag() {
        let xml = "<ListPartsResult><Part><PartNumber>1</PartNumber>\
                   <ETag>&quot;etag1&quot;</ETag><Size>10</Size></Part></ListPartsResult>";
        let parts = parse_list_parts_response(xml);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].etag, "\"etag1\"");
    }

    #[test]
    fn next_page_marker_is_decoded() {
        let xml = "<ListMultipartUploadsResult><IsTruncated>true</IsTruncated>\
                   <NextKeyMarker>a&amp;b.bin</NextKeyMarker></ListMultipartUploadsResult>";
        assert_eq!(
            next_page_marker(xml, "NextKeyMarker").as_deref(),
            Some("a&b.bin")
        );
    }

    #[test]
    fn parse_list_parts_empty() {
        let xml = "<ListPartsResult></ListPartsResult>";
        assert!(parse_list_parts_response(xml).is_empty());
    }

    // -- build_complete_manifest --

    #[test]
    fn build_manifest_single_part() {
        let parts = vec![(1, "\"etag1\"".to_string())];
        let xml = build_complete_manifest(&parts);
        assert_eq!(
            xml,
            "<CompleteMultipartUpload>\
             <Part><PartNumber>1</PartNumber><ETag>\"etag1\"</ETag></Part>\
             </CompleteMultipartUpload>"
        );
    }

    #[test]
    fn build_manifest_multiple_parts() {
        let parts = vec![
            (1, "\"etag1\"".to_string()),
            (2, "\"etag2\"".to_string()),
            (3, "\"etag3\"".to_string()),
        ];
        let xml = build_complete_manifest(&parts);
        assert!(xml.starts_with("<CompleteMultipartUpload>"));
        assert!(xml.ends_with("</CompleteMultipartUpload>"));
        assert!(xml.contains("<PartNumber>2</PartNumber>"));
        assert_eq!(xml.matches("<Part>").count(), 3);
    }

    // -- constants --

    #[test]
    fn default_part_size_is_100mib() {
        assert_eq!(DEFAULT_PART_SIZE, 100 * 1024 * 1024);
    }

    // -- KeptUpload::describe: the message for a part that failed for good --

    fn kept<'a>(
        part_num: u32,
        part_count: u32,
        parts_on_ia: usize,
        key: &'a str,
    ) -> KeptUpload<'a> {
        KeptUpload {
            identifier: "item",
            key,
            upload_id: "mp-1",
            part_num,
            part_count,
            parts_on_ia,
        }
    }

    fn failure(message: &str, status: Option<u16>, code: Option<&str>, attempts: u32) -> S3Failure {
        S3Failure {
            error: Box::new(IaError::UploadFailed {
                identifier: "item".into(),
                key: "f.bin".into(),
                message: message.into(),
                status,
            }),
            code: code.map(str::to_string),
            attempts,
        }
    }

    #[test]
    fn describe_transport_failure_past_the_budget() {
        let err = kept(2, 3, 1, "f.bin").describe(failure(
            "upload part 2: connection reset by peer (after 3 attempts)",
            None,
            None,
            3,
        ));
        let msg = err.to_string();
        assert!(
            msg.contains("part 2 of 3 failed after 3 attempts (connection reset by peer): "),
            "{msg}"
        );
        assert!(msg.contains("multipart upload mp-1 is kept with 1 part on IA; rerun the same command to resume, or discard it with: ia-cli upload cleanup item f.bin --abort"), "{msg}");
        assert!(!msg.contains("fix the cause"), "{msg}");
    }

    #[test]
    fn describe_single_attempt_has_no_attempt_count() {
        let err = kept(1, 1, 0, "f.bin").describe(failure(
            "upload part 1 failed: SlowDown: Please reduce your request rate.",
            Some(503),
            Some("SlowDown"),
            1,
        ));
        let msg = err.to_string();
        assert!(
            msg.contains("part 1 of 1 failed (SlowDown: Please reduce your request rate.): "),
            "{msg}"
        );
        assert!(!msg.contains("after 1 attempts"), "{msg}");
    }

    #[test]
    fn describe_with_no_parts_on_ia_says_so() {
        let err = kept(1, 4, 0, "f.bin").describe(failure(
            "upload part 1 failed: InternalError: boom (after 11 attempts)",
            Some(500),
            Some("InternalError"),
            11,
        ));
        let msg = err.to_string();
        assert!(msg.contains("is kept on IA with no parts yet;"), "{msg}");
        assert!(!msg.contains("0 parts"), "{msg}");
    }

    #[test]
    fn describe_refusal_asks_to_fix_the_cause_and_quotes_an_awkward_key() {
        let err = kept(3, 7, 2, "dir/my file.bin").describe(failure(
            "upload part 3 failed: AccessDenied: Access Denied",
            Some(403),
            Some("AccessDenied"),
            1,
        ));
        let msg = err.to_string();
        assert!(
            msg.contains("part 3 of 7 refused by IA (AccessDenied: Access Denied): "),
            "{msg}"
        );
        assert!(
            msg.contains("kept with 2 parts on IA; fix the cause and rerun"),
            "{msg}"
        );
        assert!(
            msg.ends_with("ia-cli upload cleanup item 'dir/my file.bin' --abort"),
            "{msg}"
        );
        assert!(matches!(
            err,
            IaError::UploadFailed {
                status: Some(403),
                ..
            }
        ));
    }

    /// A stalled part is a failed part: the upload is kept on IA and the
    /// message carries the stall detail plus both ways forward.
    #[test]
    fn describe_stalled_part_is_a_kept_upload() {
        let stalled = S3Failure {
            error: Box::new(IaError::UploadStalled {
                identifier: "item".into(),
                key: "f.bin".into(),
                window_secs: 60,
                stalls: 2,
                response_secs: 120,
                unanswered: 0,
            }),
            code: None,
            attempts: 3,
        };
        let err = kept(2, 3, 1, "f.bin").describe(stalled);
        let msg = err.to_string();
        assert!(
            msg.contains(
                "part 2 of 3 stalled 2 times (no bytes were sent for 60 s, after 3 attempts): "
            ),
            "{msg}"
        );
        assert!(msg.contains("multipart upload mp-1 is kept with 1 part on IA; rerun the same command to resume, or discard it with: ia-cli upload cleanup item f.bin --abort"), "{msg}");
        assert!(
            matches!(err, IaError::UploadFailed { status: None, .. }),
            "{err:?}"
        );
    }

    /// A part whose body IA read but never answered (#40) is a stalled
    /// part with the response-wait detail.
    #[test]
    fn describe_unanswered_part_is_a_kept_upload() {
        let unanswered = S3Failure {
            error: Box::new(IaError::UploadStalled {
                identifier: "item".into(),
                key: "f.bin".into(),
                window_secs: 60,
                stalls: 11,
                response_secs: 120,
                unanswered: 11,
            }),
            code: None,
            attempts: 11,
        };
        let err = kept(2, 3, 1, "f.bin").describe(unanswered);
        let msg = err.to_string();
        assert!(
            msg.contains(
                "part 2 of 3 stalled 11 times (no answer came within 120 s after the request was sent, after 11 attempts): "
            ),
            "{msg}"
        );
        assert!(
            msg.contains("multipart upload mp-1 is kept with 1 part on IA"),
            "{msg}"
        );
    }

    #[test]
    fn describe_passes_other_errors_through_unchanged() {
        let spam = S3Failure {
            error: Box::new(IaError::SpamDetected {
                identifier: "item".into(),
            }),
            code: None,
            attempts: 1,
        };
        assert!(matches!(
            kept(2, 2, 1, "f.bin").describe(spam),
            IaError::SpamDetected { .. }
        ));
    }

    // -- validate_parts: a listed part is reused only when it matches --

    fn part(n: u32, etag: &str, size: u64) -> PartInfo {
        PartInfo {
            part_number: n,
            etag: etag.to_string(),
            size,
        }
    }

    fn local() -> Vec<String> {
        vec!["aa".repeat(16), "bb".repeat(16), "cc".repeat(16)]
    }

    #[test]
    fn validate_parts_accepts_matching_parts() {
        let parts = [
            part(1, &format!("\"{}\"", "aa".repeat(16)), 10),
            part(3, &"cc".repeat(16), 5),
        ];
        assert_eq!(validate_parts(&parts, 25, 10, &local()), Ok(()));
    }

    #[test]
    fn validate_parts_ignores_etag_quotes_and_case() {
        let parts = [part(2, &format!("\"{}\"", "BB".repeat(16)), 10)];
        assert_eq!(validate_parts(&parts, 25, 10, &local()), Ok(()));
    }

    #[test]
    fn validate_parts_rejects_a_wrong_md5() {
        let parts = [part(1, &"dd".repeat(16), 10)];
        let reason = validate_parts(&parts, 25, 10, &local()).unwrap_err();
        assert!(
            reason.contains("part 1") && reason.contains("md5"),
            "{reason}"
        );
    }

    #[test]
    fn validate_parts_rejects_a_wrong_size() {
        let parts = [part(1, &"aa".repeat(16), 9)];
        let reason = validate_parts(&parts, 25, 10, &local()).unwrap_err();
        assert!(
            reason.contains("part 1") && reason.contains("9 bytes"),
            "{reason}"
        );
        // The last part is shorter; its expected size is what is left.
        let parts = [part(3, &"cc".repeat(16), 10)];
        assert!(validate_parts(&parts, 25, 10, &local()).is_err());
    }

    #[test]
    fn validate_parts_rejects_an_out_of_range_part_number() {
        assert!(validate_parts(&[part(0, &"aa".repeat(16), 10)], 25, 10, &local()).is_err());
        assert!(validate_parts(&[part(4, &"aa".repeat(16), 10)], 25, 10, &local()).is_err());
    }

    #[test]
    fn validate_parts_rejects_a_duplicate_part_number() {
        let parts = [part(1, &"aa".repeat(16), 10), part(1, &"aa".repeat(16), 10)];
        let reason = validate_parts(&parts, 25, 10, &local()).unwrap_err();
        assert!(reason.contains("twice"), "{reason}");
    }

    #[test]
    fn validate_parts_rejects_a_part_from_a_different_part_size() {
        // A 15-byte part can only come from an upload made with another part
        // size; at 10 bytes per part it is wrong by size.
        let parts = [part(1, &"aa".repeat(16), 15)];
        assert!(validate_parts(&parts, 25, 10, &local()).is_err());
    }

    #[test]
    fn validate_parts_handles_an_empty_file() {
        const EMPTY: &str = "d41d8cd98f00b204e9800998ecf8427e";
        let local = vec![EMPTY.to_string()];
        assert_eq!(validate_parts(&[part(1, EMPTY, 0)], 0, 10, &local), Ok(()));
        // With an expected size of 0, a listed size of 5 is a real mismatch,
        // not "size not given".
        assert!(validate_parts(&[part(1, EMPTY, 5)], 0, 10, &local).is_err());
    }

    #[test]
    fn validate_parts_rejects_a_composite_etag() {
        let parts = [part(1, "\"abc-3\"", 10)];
        let reason = validate_parts(&parts, 25, 10, &local()).unwrap_err();
        assert!(reason.contains("ETag abc-3"), "{reason}");
    }

    #[test]
    fn validate_parts_treats_a_missing_size_as_not_given() {
        let parts = [part(1, &"aa".repeat(16), 0)];
        assert_eq!(validate_parts(&parts, 25, 10, &local()), Ok(()));
    }

    // -- answer bound for requests without a body (#60) --

    /// A client with S3 keys pointed at a loopback listener.
    fn loopback_client(addr: std::net::SocketAddr) -> IaClient {
        let mut config = crate::IaConfig::default();
        config.s3_access = Some("test-access".into());
        config.s3_secret = Some("test-secret".into());
        config.general.host = addr.to_string();
        config.general.secure = false;
        IaClient::from_config(config).unwrap()
    }

    /// The initiate request to a server that accepts and never answers: it
    /// is abandoned after the response wait and re-sent, and past the
    /// budget fails as stalled.
    #[tokio::test]
    async fn an_unanswered_initiate_is_retried_then_fails_as_stalled() {
        use crate::upload::stall_watch::test_support::{shrink_policy, silent_listener};
        let _policy = shrink_policy();
        let (addr, connections) = silent_listener().await;
        let client = loopback_client(addr);
        let mut ctx = default_ctx("item", "big.bin");
        ctx.retries = 1;
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            initiate_upload_with_retry(&client, &ctx, &[]),
        )
        .await
        .expect("the unanswered initiates must be judged within the wait")
        .expect_err("an unanswered initiate must fail once the retries are spent");
        assert!(
            matches!(
                err,
                IaError::UploadStalled {
                    stalls: 2,
                    unanswered: 2,
                    response_secs: 4,
                    ..
                }
            ),
            "got {err:?}"
        );
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A server that answers every connection with `answers[n]` for its
    /// n-th connection (the last one repeats): `(head_and_body_start,
    /// then_close)`. With `then_close` false the connection is held open
    /// with nothing more sent, so a body promised by Content-Length never
    /// arrives; with it true the connection is closed, so the body read
    /// fails. Returns its address and a counter of connections.
    async fn scripted_answers(
        answers: Vec<(&'static [u8], bool)>,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = connections.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (answer, close) = answers[n.min(answers.len() - 1)];
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let mut seen = Vec::new();
                    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => seen.extend_from_slice(&buf[..n]),
                        }
                    }
                    let _ = stream.write_all(answer).await;
                    if close {
                        let _ = stream.shutdown().await;
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    drop(stream);
                });
            }
        });
        (addr, connections)
    }

    /// Headers promising 1000 bytes, then the start of a body.
    const SILENT_BODY: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n<Result>";

    async fn assert_body_stall_spends_retries<Fut, T>(call: impl FnOnce(IaClient) -> Fut)
    where
        Fut: std::future::Future<Output = Result<T>>,
        T: std::fmt::Debug,
    {
        use crate::upload::stall_watch::test_support::shrink_policy;
        let _policy = shrink_policy();
        let (addr, connections) = scripted_answers(vec![(SILENT_BODY, false)]).await;
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            call(loopback_client(addr)),
        )
        .await
        .expect("a silent body must be abandoned within the shrunk response wait")
        .expect_err("a request whose body never arrives must fail once the retries are spent");
        let text = err.to_string();
        assert!(text.contains("did not arrive within"), "got {text}");
        assert!(text.contains("after 2 attempts"), "got {text}");
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// The resume listing to a server that sends the answer's headers and
    /// then goes silent mid-body: each body gets the response wait, the
    /// request is re-sent once (retries 1), then fails instead of hanging
    /// the upload (#181: every file over the default cutoff lists first).
    #[tokio::test]
    async fn a_listing_whose_body_never_arrives_is_re_sent_then_fails() {
        assert_body_stall_spends_retries(|client| async move {
            let mut ctx = default_ctx("item", "big.bin");
            ctx.retries = 1;
            list_uploads_with_ctx(&client, &ctx).await
        })
        .await;
    }

    /// The same for the initiate request.
    #[tokio::test]
    async fn an_initiate_whose_body_never_arrives_is_re_sent_then_fails() {
        assert_body_stall_spends_retries(|client| async move {
            let mut ctx = default_ctx("item", "big.bin");
            ctx.retries = 1;
            initiate_upload_with_retry(&client, &ctx, &[]).await
        })
        .await;
    }

    /// The same for the listing of an upload's parts.
    #[tokio::test]
    async fn a_parts_listing_whose_body_never_arrives_is_re_sent_then_fails() {
        assert_body_stall_spends_retries(|client| async move {
            let mut ctx = default_ctx("item", "big.bin");
            ctx.retries = 1;
            list_parts_with_ctx(&client, &ctx, "up-1").await
        })
        .await;
    }

    /// After a body retry, the attempts already made count: one stalled
    /// body, then 500s until the budget (retries 3, so 4 attempts) is spent;
    /// the error names all 4 attempts and 4 connections were made.
    #[tokio::test]
    async fn attempts_after_a_body_retry_count_toward_the_budget() {
        use crate::upload::stall_watch::test_support::shrink_policy;
        let _policy = shrink_policy();
        const ERR: &[u8] =
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (addr, connections) = scripted_answers(vec![(SILENT_BODY, false), (ERR, true)]).await;
        let client = loopback_client(addr);
        let mut ctx = default_ctx("item", "big.bin");
        ctx.retries = 3;
        ctx.backoff = crate::upload::retry::backoff_policy(
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(2),
            3,
        );
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            list_uploads_with_ctx(&client, &ctx),
        )
        .await
        .expect("the retries must not hang")
        .expect_err("500s past the budget must fail");
        let text = err.to_string();
        assert!(text.contains("after 4 attempts"), "got {text}");
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    /// A listing whose body is cut off mid-read (the connection closes) is
    /// not taken for an empty listing: it is retried, and the next answer's
    /// upload is found.
    #[tokio::test]
    async fn a_listing_cut_off_mid_body_is_retried_not_read_as_empty() {
        let body = "<ListMultipartUploadsResult><Upload><Key>big.bin</Key>\
                    <UploadId>kept-1</UploadId></Upload></ListMultipartUploadsResult>";
        let full: &'static [u8] = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
            .into_boxed_slice(),
        );
        let (addr, connections) = scripted_answers(vec![(SILENT_BODY, true), (full, true)]).await;
        let client = loopback_client(addr);
        let mut ctx = default_ctx("item", "big.bin");
        ctx.retries = 1;
        ctx.backoff = crate::upload::retry::backoff_policy(
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(2),
            1,
        );
        let uploads = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            list_uploads_with_ctx(&client, &ctx),
        )
        .await
        .expect("the retry must not hang")
        .expect("the second answer is a whole listing");
        assert_eq!(uploads.len(), 1, "{uploads:?}");
        assert_eq!(uploads[0].upload_id, "kept-1");
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A multipart upload to a server that never answers fails as stalled
    /// at its first request, the resume listing, once `--retries` is spent.
    #[tokio::test]
    async fn a_multipart_upload_to_a_silent_server_fails_as_stalled() {
        use crate::upload::stall_watch::test_support::{shrink_policy, silent_listener};
        use std::io::Write;
        let _policy = shrink_policy();
        let (addr, connections) = silent_listener().await;
        let client = loopback_client(addr);
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(b"aaaaabbbbbccccc").unwrap();
        let locks = tempfile::tempdir().unwrap();
        let opts = UploadOpts {
            retries: 1,
            lock_dir: Some(locks.path().to_path_buf()),
            ..UploadOpts::default()
        };
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            upload_file_multipart(
                &client,
                "item",
                f.path(),
                "big.bin",
                &opts,
                10,
                true,
                true,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("the unanswered listings must be judged within the wait")
        .expect_err("the upload must fail once the retries are spent");
        assert!(
            matches!(
                err,
                IaError::UploadStalled {
                    stalls: 2,
                    unanswered: 2,
                    ..
                }
            ),
            "got {err:?}"
        );
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    // -- one completion task per upload id --

    /// An HTTP 200 answer with `body`, closing the connection.
    fn http_ok(body: &str) -> &'static [u8] {
        Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
            .into_boxed_slice(),
        )
    }

    /// The tasks API listing `tasks` (JSON array text) as active.
    fn tasks_answer(tasks: &str) -> &'static [u8] {
        http_ok(&format!(
            r#"{{"success":true,"value":{{"catalog":{tasks},"history":[]}}}}"#
        ))
    }

    /// A queued task completing `up-1`, in the shape of tasks 5785853925 and
    /// 5785853929 (read 2026-12-07): every `args` value a string.
    const UP_1_QUEUED: &str = r#"[{"task_id":5785853925,"identifier":"item","cmd":"archive.php",
        "args":{"comment":"s3-put-complete-multipart","complete_multipart_upload_id":"up-1",
        "complete_multipart_upload_filename":"big.bin","dir":"/1/items/item",
        "from_url":"https://s3.us.archive.org/item/big.bin","no_derive":"0",
        "update_mode":"1"}}]"#;

    /// No answer at all: the connection is closed once the request is read.
    const CLOSE: &[u8] = b"";

    /// Complete `up-1` of `item/big.bin` against `addr`, with retries 3 and
    /// millisecond waits.
    async fn complete_up_1(addr: std::net::SocketAddr) -> Result<u32> {
        let client = loopback_client(addr);
        let mut ctx = default_ctx("item", "big.bin");
        ctx.retries = 3;
        ctx.backoff = crate::upload::retry::backoff_policy(
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(2),
            3,
        );
        let parts = [(1, "etag1".to_string())];
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            complete_upload_with_retry(&client, &ctx, "up-1", &parts, &[], None),
        )
        .await
        .expect("the completion must not hang")
    }

    /// The connection closes after the completion was sent, before any
    /// answer: IA may have queued the task. The tasks API shows it, so the
    /// completion is not sent again (two connections: the POST, the GET).
    #[tokio::test]
    async fn a_completion_cut_off_before_its_answer_is_not_resent_when_its_task_is_queued() {
        let answers = vec![(CLOSE, true), (tasks_answer(UP_1_QUEUED), true)];
        let (addr, connections) = scripted_answers(answers).await;
        let attempts = complete_up_1(addr).await.expect("the task is queued");
        assert_eq!(attempts, 1);
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// The same cut-off completion with no task for it: it is sent again,
    /// and the second POST is answered.
    #[tokio::test]
    async fn a_completion_cut_off_before_its_answer_is_resent_when_no_task_is_queued() {
        let answers = vec![
            (CLOSE, true),
            (tasks_answer("[]"), true),
            (http_ok(""), true),
        ];
        let (addr, connections) = scripted_answers(answers).await;
        let attempts = complete_up_1(addr)
            .await
            .expect("the second POST completes it");
        assert_eq!(attempts, 2);
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// A completion IA never answers within the response wait: the tasks API
    /// shows its task, so it is not sent again.
    #[tokio::test]
    async fn an_unanswered_completion_is_not_resent_when_its_task_is_queued() {
        use crate::upload::stall_watch::test_support::shrink_policy;
        let _policy = shrink_policy();
        let answers = vec![(CLOSE, false), (tasks_answer(UP_1_QUEUED), true)];
        let (addr, connections) = scripted_answers(answers).await;
        let attempts = complete_up_1(addr).await.expect("the task is queued");
        assert_eq!(attempts, 1);
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    // -- the completion check under the 429 rule --

    /// A `429` from the tasks API, asking for `retry_after` seconds.
    fn tasks_429(retry_after: u64) -> &'static [u8] {
        Box::leak(
            format!(
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {retry_after}\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .into_bytes()
            .into_boxed_slice(),
        )
    }

    /// A tasks API `429` with a short `Retry-After` is waited out under the
    /// crate's 429 rule, and the check then sees the queued task: the
    /// completion is not sent again.
    #[tokio::test]
    async fn a_throttled_completion_check_is_waited_out_then_answers() {
        let answers = vec![
            (CLOSE, true),
            (tasks_429(1), true),
            (tasks_answer(UP_1_QUEUED), true),
        ];
        let (addr, connections) = scripted_answers(answers).await;
        let started = std::time::Instant::now();
        let attempts = complete_up_1(addr).await.expect("the task is queued");
        assert_eq!(attempts, 1);
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(1),
            "the Retry-After was not waited"
        );
    }

    /// A tasks API `429` asking for more than the 429 rule's cap
    /// (`RATE_LIMIT_MAX_WAIT`) is not waited out: the check cannot answer,
    /// so the completion fails at once without being sent again, and the
    /// error names the throttle.
    #[tokio::test]
    async fn a_completion_check_throttled_past_the_cap_fails_without_resending() {
        let over = crate::retry::RATE_LIMIT_MAX_WAIT.as_secs() + 1;
        let answers = vec![(CLOSE, true), (tasks_429(over), true), (http_ok(""), true)];
        let (addr, connections) = scripted_answers(answers).await;
        let err = complete_up_1(addr)
            .await
            .expect_err("an unknown outcome is not a completed upload");
        let text = err.to_string();
        assert!(text.contains("not sent again"), "{text}");
        assert!(text.contains("rate limited"), "{text}");
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A tasks API answer with neither an active nor a finished list says
    /// nothing about the completion: the check cannot answer, so the
    /// completion is not sent again.
    #[tokio::test]
    async fn a_tasks_answer_without_task_lists_is_not_read_as_no_task() {
        let answers = vec![
            (CLOSE, true),
            (
                http_ok(r#"{"success":true,"value":{"summary":{"queued":0}}}"#),
                true,
            ),
            (http_ok(""), true),
        ];
        let (addr, connections) = scripted_answers(answers).await;
        let err = complete_up_1(addr)
            .await
            .expect_err("an answer without task lists is not an answer");
        let text = err.to_string();
        assert!(text.contains("not sent again"), "{text}");
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    // -- the upload lock --

    /// `upload_file_multipart` holds the upload lock of its target: while
    /// another holder has it, the upload sends nothing; once it is
    /// released, the upload goes on and completes.
    #[tokio::test]
    async fn upload_file_multipart_waits_for_the_upload_lock() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/test-item"))
            .and(query_param("uploads", ""))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("<ListMultipartUploadsResult></ListMultipartUploadsResult>"),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/test-item/data.bin"))
            .and(query_param("uploads", ""))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "<InitiateMultipartUploadResult><UploadId>lk-1</UploadId></InitiateMultipartUploadResult>",
            ))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/test-item/data.bin"))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"etag1\""))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/test-item/data.bin"))
            .and(query_param("uploadId", "lk-1"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let addr: std::net::SocketAddr = server.address().to_owned();
        let client = loopback_client(addr);
        let locks = tempfile::tempdir().unwrap();
        let s3_url = build_s3_url(&client, "test-item", "data.bin").unwrap();
        let lock_path = locks
            .path()
            .join(super::super::key_lock::lock_name(&s3_url));
        std::fs::create_dir_all(locks.path()).unwrap();
        let held = std::fs::File::create(&lock_path).unwrap();
        fs4::FileExt::lock(&held).unwrap();

        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, b"hello world").unwrap();
        let mut opts = UploadOpts::default();
        opts.verify = false;
        opts.retries = 1;
        opts.retry_min_delay = std::time::Duration::from_millis(1);
        opts.retry_max_delay = std::time::Duration::from_millis(2);
        opts.lock_dir = Some(locks.path().to_path_buf());
        let path = file.path().to_path_buf();
        let upload = tokio::spawn(async move {
            upload_file_multipart(
                &client,
                "test-item",
                &path,
                "data.bin",
                &opts,
                1024,
                true,
                true,
                None,
                None,
                None,
            )
            .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let seen = server.received_requests().await.unwrap_or_default();
        assert!(
            seen.is_empty() && !upload.is_finished(),
            "the upload went on without the lock: {} requests",
            seen.len()
        );

        fs4::FileExt::unlock(&held).unwrap();
        drop(held);
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), upload)
            .await
            .expect("the upload goes on once the lock is released")
            .unwrap()
            .expect("the upload completes");
        assert!(matches!(result.status, UploadStatus::Uploaded));
        server.verify().await;
    }

    // -- error answers whose body never arrives (#233) --

    /// A 503 promising a 1000-byte body that never comes.
    const HELD_503: &[u8] =
        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 1000\r\n\r\n<Error>";

    /// The same with a 500.
    const HELD_500: &[u8] =
        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 1000\r\n\r\n<Error>";

    /// A part PUT answered with an error whose body never arrives is
    /// abandoned after the response wait and re-sent, spending a retry; past
    /// the budget it fails, naming the wait.
    #[tokio::test]
    async fn a_part_put_whose_error_body_never_arrives_is_re_sent_then_fails() {
        use crate::upload::stall_watch::test_support::shrink_policy;
        let _policy = shrink_policy();
        let (addr, connections) = scripted_answers(vec![(HELD_503, false)]).await;
        let client = loopback_client(addr);
        let mut ctx = default_ctx("item", "big.bin");
        ctx.retries = 1;
        ctx.backoff = crate::upload::retry::backoff_policy(
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(2),
            1,
        );
        let failure = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            upload_part_with_retry(&client, &ctx, "up-1", 1, Bytes::from_static(b"part"), false),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "part PUT still waiting after 30 s on a 503 whose body never arrives; \
                 connections: {}",
                connections.load(std::sync::atomic::Ordering::SeqCst)
            )
        })
        .expect_err(
            "a part PUT whose error body never arrives must fail once the retries are spent",
        );
        let text = failure.error.to_string();
        assert!(text.contains("did not arrive within 4 s"), "got {text}");
        assert!(text.contains("after 2 attempts"), "got {text}");
        assert_eq!(failure.attempts, 2);
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A completion answered with an error whose body never arrives may
    /// have been applied, so its replay check is asked before it is sent
    /// again (the tasks API shows no task: it is sent again); past the
    /// budget it fails, naming the wait. Three connections: the POST, the
    /// tasks GET, the POST again.
    #[tokio::test]
    async fn a_completion_whose_error_body_never_arrives_is_re_sent_then_fails() {
        use crate::upload::stall_watch::test_support::shrink_policy;
        let _policy = shrink_policy();
        let answers = vec![
            (HELD_503, false),
            (tasks_answer("[]"), true),
            (HELD_503, false),
        ];
        let (addr, connections) = scripted_answers(answers).await;
        let client = loopback_client(addr);
        let mut ctx = default_ctx("item", "big.bin");
        ctx.retries = 1;
        ctx.backoff = crate::upload::retry::backoff_policy(
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(2),
            1,
        );
        let parts = [(1, "etag1".to_string())];
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            complete_upload_with_retry(&client, &ctx, "up-1", &parts, &[], None),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "completion still waiting after 30 s on a 503 whose body never arrives; \
                 connections: {}",
                connections.load(std::sync::atomic::Ordering::SeqCst)
            )
        })
        .expect_err(
            "a completion whose error body never arrives must fail once the retries are spent",
        );
        let text = err.to_string();
        assert!(text.contains("did not arrive within 4 s"), "got {text}");
        assert!(text.contains("after 2 attempts"), "got {text}");
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// A single PUT answered with an error whose body never arrives is
    /// re-sent once (retries 1), then fails, naming the wait.
    #[tokio::test]
    async fn a_single_put_whose_error_body_never_arrives_is_re_sent_then_fails() {
        use crate::upload::stall_watch::test_support::shrink_policy;
        use std::io::Write;
        for (answer, status) in [(HELD_500, "500"), (HELD_503, "503")] {
            let _policy = shrink_policy();
            let (addr, connections) = scripted_answers(vec![(answer, false)]).await;
            let client = loopback_client(addr);
            let mut f = tempfile::NamedTempFile::new().unwrap();
            f.write_all(b"small file").unwrap();
            let opts = UploadOpts {
                retries: 1,
                checksum: false,
                verify: false,
                ..UploadOpts::default()
            };
            let err = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                crate::upload::single::upload_file(
                    &client,
                    "item",
                    f.path(),
                    "small.txt",
                    &opts,
                    true,
                    true,
                    None,
                    None,
                ),
            )
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "single PUT still waiting after 30 s on a {status} whose body never \
                     arrives; connections: {}",
                    connections.load(std::sync::atomic::Ordering::SeqCst)
                )
            })
            .expect_err("a single PUT whose error body never arrives must fail");
            let text = err.to_string();
            assert!(text.contains(&format!("HTTP {status}")), "got {text}");
            assert!(text.contains("did not arrive within 4 s"), "got {text}");
            assert!(text.contains("after 2 attempts"), "got {text}");
            assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
        }
    }

    /// A `Retry-After` longer than the response wait is honoured before
    /// the re-send of a request whose error body never arrived: with a 4 s
    /// wait and `Retry-After: 7`, the re-send waits 3 s more, so two
    /// attempts take at least 11 s.
    #[tokio::test]
    async fn a_body_timeout_re_send_waits_out_a_longer_retry_after() {
        use crate::upload::stall_watch::test_support::shrink_policy;
        let _policy = shrink_policy();
        const HELD_503_RETRY_AFTER: &[u8] =
            b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 7\r\n\
              Content-Length: 1000\r\n\r\n<Error>";
        let (addr, connections) = scripted_answers(vec![(HELD_503_RETRY_AFTER, false)]).await;
        let client = loopback_client(addr);
        let mut ctx = default_ctx("item", "big.bin");
        ctx.retries = 1;
        ctx.backoff = crate::upload::retry::backoff_policy(
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(2),
            1,
        );
        let started = std::time::Instant::now();
        let failure = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            upload_part_with_retry(&client, &ctx, "up-1", 1, Bytes::from_static(b"part"), false),
        )
        .await
        .expect("the re-send must not hang")
        .expect_err("the retries are spent");
        assert_eq!(failure.attempts, 2);
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(11),
            "the Retry-After was not waited out: {:?}",
            started.elapsed()
        );
    }
}
