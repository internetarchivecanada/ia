use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

use futures::stream::{self, StreamExt};

use crate::error::{IaError, Result};
use crate::fs_util::expand_files;
use crate::identifier::validate_identifier;
use crate::upload::checksum::compute_file_md5_async;
use crate::upload::single::{upload_file_with, RemoteMd5};
use crate::upload::types::{
    UploadOpts, UploadProgress, UploadProgressStatus, UploadResult, UploadStatus,
};
use crate::upload::validate::{validate_file, validate_required_metadata};
use crate::upload::validate_key;
use crate::IaClient;

/// Callback invoked after each file result is produced (for streaming joblog writes).
type OnResultCallback = Arc<dyn Fn(&UploadResult) + Send + Sync>;

/// Upload multiple files to a single IA item.
///
/// Handles:
/// - Identifier and metadata validation
/// - Directory expansion (recursively walk directories)
/// - File-to-key mapping (basename, keep-directories, remote-dir)
/// - Size hint computation
/// - test_item: inject collection:test_collection
/// - Every file sent before one of them is stored gets auto-make-bucket, the
///   item metadata headers and the size hint (any of them may create the item)
/// - The last file that is really uploaded gets queue-derive: files the
///   joblog skips, and files at the end the item already holds with the
///   same md5, are passed over (#234); a run that uploads nothing queues
///   no derive
/// - Sequential upload by default; concurrent middle files when `file_concurrency > 1`
///
/// When `file_concurrency > 1` and there are more than 2 files, the first
/// file and the file that queues the derive upload alone, the files between
/// them concurrently via `buffer_unordered`, and the derive file after all of
/// them. In this mode, results for middle files may be returned in completion
/// order rather than file order.
///
/// # Errors
///
/// Returns `IaError::InvalidIdentifier` if the identifier is malformed.
/// Returns `IaError::MissingRequiredMetadata` if required metadata fields are absent.
/// Returns `IaError::EmptyUpload` if no files remain after expansion and filtering.
/// Returns `IaError::SymlinkSkipped` if a file is a symlink (during validation).
/// Returns `IaError::Auth` if S3 credentials are not configured, after the
/// refusals above and a refused key, and before any file is hashed or any
/// request sent; not for a dry run, nor when `skip_set` holds every file.
/// Propagates any errors from individual `upload_file()` calls.
#[allow(clippy::too_many_arguments)]
pub async fn upload_item(
    client: &IaClient,
    identifier: &str,
    files: &[PathBuf],
    opts: &UploadOpts,
    progress: Option<Arc<dyn Fn(UploadProgress) + Send + Sync>>,
    skip_set: Option<&HashSet<(String, String)>>,
    on_result: Option<OnResultCallback>,
    file_concurrency: usize,
    pause_flag: Option<Arc<AtomicBool>>,
) -> Result<Vec<UploadResult>> {
    // 1. Validate identifier
    validate_identifier(identifier)?;

    // 2. Handle test_item: clone opts and inject collection:test_collection
    let opts = if opts.test_item {
        let mut opts = opts.clone();
        // Remove any existing collection entry, then add test_collection
        opts.metadata.retain(|(k, _)| k != "collection");
        opts.metadata
            .push(("collection".into(), "test_collection".into()));
        opts
    } else {
        opts.clone()
    };

    // 3. Validate required metadata (if metadata is provided)
    if !opts.metadata.is_empty() && !opts.no_collection_check {
        validate_required_metadata(&opts.metadata)?;
    }

    // 4. Expand directories and collect files (see `expand_with_sources`).
    let files_owned = files.to_vec();
    let (expanded, sources) =
        tokio::task::spawn_blocking(move || expand_with_sources(&files_owned))
            .await
            .map_err(|e| IaError::Io(std::io::Error::other(format!("spawn_blocking: {e}"))))??;

    // 5. Check for empty
    if expanded.is_empty() {
        return Err(IaError::EmptyUpload);
    }

    // 6. Validate each file (exists, not symlink)
    for file in &expanded {
        validate_file(file)?;
    }

    // 7. Compute remote keys
    let keys = compute_keys(&expanded, &sources, &opts)?;

    // 7a. Credentials, after the local refusals above and before any file
    //     is hashed or any request sent (#291). Not needed for a dry run,
    //     which sends no upload, nor for a run whose files the job log
    //     skips every one of, which uploads nothing.
    let all_in_job_log = skip_set.is_some_and(|skip| {
        keys.iter()
            .all(|key| skip.contains(&(identifier.to_string(), key.clone())))
    });
    if !opts.dry_run && !all_in_job_log {
        client.require_auth()?;
    }

    // 7b. Check that collections actually exist on archive.org. After the
    //     keys, so that a refused key is refused before any request (#96).
    if !opts.no_collection_check {
        let collections: Vec<&str> = opts
            .metadata
            .iter()
            .filter(|(k, _)| k == "collection")
            .map(|(_, v)| v.as_str())
            .collect();
        if !collections.is_empty() {
            crate::upload::validate::check_collections(client, &collections).await?;
        }
    }

    // 8. Compute total bytes (always needed for progress display).
    //    Do a single stat pass here. The size hint is the caller's value when
    //    given, else this total; none with no_size_hint.
    let file_count = expanded.len();
    let total_bytes: u64 = {
        let paths = expanded.clone();
        tokio::task::spawn_blocking(move || -> u64 {
            paths
                .iter()
                .filter_map(|f| std::fs::metadata(f).ok())
                .map(|m| m.len())
                .sum()
        })
        .await
        // JoinError only fires on panic or runtime shutdown — propagate rather
        // than silently defaulting to 0 so callers notice catastrophic failures.
        .map_err(|e| IaError::Io(std::io::Error::other(format!("spawn_blocking: {e}"))))?
    };
    let size_hint = if opts.no_size_hint {
        None
    } else {
        Some(opts.size_hint.unwrap_or(total_bytes))
    };

    // 9. Emit Enumerated event so consumers know the file list and total size.
    if let Some(ref cb) = progress {
        cb(UploadProgress {
            identifier: identifier.to_string(),
            key: String::new(),
            bytes_sent: 0,
            total_bytes: 0,
            status: UploadProgressStatus::Enumerated {
                files_count: file_count,
                bytes_total: total_bytes,
            },
        });
    }

    // 10. Pre-compute owned identifier for skip-set lookups (avoids repeated
    //     allocations inside the file loop).
    let id_owned = identifier.to_string();

    // 11. The file that queues the derive: the last file that will really
    //     be uploaded, past the files the joblog skips and the files at the
    //     end that the md5 check skips (#234). Those are known now, so they
    //     are reported as skipped without another check.
    let end = end_of_run(client, identifier, &expanded, &keys, &opts, skip_set).await;
    let last_upload_idx = end.last_upload_idx;

    // 12. Upload files
    //
    // Whether the item is known to exist: set when a file of this run is
    // stored. Until then every request is sent as one that may create the
    // item (`x-archive-auto-make-bucket`, the item metadata headers, the size
    // hint), because the item is created by whichever such request IA-S3
    // takes first, and a request without them to an item that does not exist
    // is refused with NoSuchBucket. Sending them to an item that already
    // exists is an ordinary upload to it.
    let item_exists = Arc::new(AtomicBool::new(false));

    // Concurrent path: when file_concurrency > 1 and more than 2 files,
    // upload the first file alone, the files between it and the one that
    // queues the derive concurrently, then that file alone, so that it is
    // sent after every other upload of the run, then the files after it,
    // which are all skipped.
    if file_concurrency > 1 && file_count > 2 {
        let derive_idx = last_upload_idx.unwrap_or(file_count - 1).max(1);
        let mut results = Vec::with_capacity(file_count);

        // Phase 1: Upload first file alone
        results.push(
            upload_one_file(
                client,
                identifier,
                &expanded[0],
                &keys[0],
                &opts,
                &id_owned,
                skip_set,
                0,
                last_upload_idx,
                end.check(0, &keys[0]),
                &item_exists,
                size_hint,
                progress.clone(),
                on_result.clone(),
            )
            .await?,
        );

        // Phase 2: Upload the files before the derive file concurrently
        let middle_range = 1..derive_idx;
        let owned_skip = skip_set.cloned();

        let middle_results: Vec<Result<UploadResult>> = stream::iter(middle_range)
            .map(|i| {
                let client = client.clone();
                let identifier = identifier.to_string();
                let file = expanded[i].clone();
                let key = keys[i].clone();
                let opts = opts.clone();
                let id_owned = id_owned.clone();
                let skip_ref = owned_skip.clone();
                let progress = progress.clone();
                let on_result = on_result.clone();
                let pause = pause_flag.clone();
                let item_exists = Arc::clone(&item_exists);
                let md5_skip = end.check(i, &keys[i]);

                async move {
                    // Wait while paused before starting this file
                    if let Some(ref flag) = pause {
                        while flag.load(Ordering::Relaxed) {
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        }
                    }
                    upload_one_file(
                        &client,
                        &identifier,
                        &file,
                        &key,
                        &opts,
                        &id_owned,
                        skip_ref.as_ref(),
                        i,
                        last_upload_idx,
                        md5_skip,
                        &item_exists,
                        size_hint,
                        progress,
                        on_result,
                    )
                    .await
                }
            })
            .buffer_unordered(file_concurrency)
            .collect()
            .await;

        // Check for fatal errors and collect middle results
        for r in middle_results {
            results.push(r?);
        }

        // Wait while paused before starting last file
        if let Some(ref flag) = pause_flag {
            while flag.load(Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }

        // Phase 3: Upload the derive file alone, then the skipped files
        // after it
        for i in derive_idx..file_count {
            results.push(
                upload_one_file(
                    client,
                    identifier,
                    &expanded[i],
                    &keys[i],
                    &opts,
                    &id_owned,
                    skip_set,
                    i,
                    last_upload_idx,
                    end.check(i, &keys[i]),
                    &item_exists,
                    size_hint,
                    progress.clone(),
                    on_result.clone(),
                )
                .await?,
            );
        }

        return Ok(results);
    }

    // Sequential path (file_concurrency <= 1, or <= 2 files)
    let mut results = Vec::with_capacity(file_count);

    for (i, (file, key)) in expanded.iter().zip(keys.iter()).enumerate() {
        // Wait while paused before starting next file
        if let Some(ref flag) = pause_flag {
            while flag.load(Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }

        results.push(
            upload_one_file(
                client,
                identifier,
                file,
                key,
                &opts,
                &id_owned,
                skip_set,
                i,
                last_upload_idx,
                end.check(i, &keys[i]),
                &item_exists,
                size_hint,
                progress.clone(),
                on_result.clone(),
            )
            .await?,
        );
    }

    Ok(results)
}

/// Upload a single file within an item, handling skip-set checks, error
/// classification, and progress/result callbacks.
///
/// `item_exists` is read once, when this file's upload starts (before any
/// hashing or checksum lookup in `upload_file`): while it is false, the
/// request carries what a request that creates the item needs
/// (`x-archive-auto-make-bucket`, the item metadata headers and `size_hint`).
/// A file that reads false and is stored after another file still sends
/// them, to an item that then exists. It is set when this file is stored.
///
/// Returns `Ok(result)` for uploaded/resumed/skipped/failed files, and `Err`
/// only for fatal errors (Auth, Config, SpamDetected, CheckLimitFailed).
#[allow(clippy::too_many_arguments)]
async fn upload_one_file(
    client: &IaClient,
    identifier: &str,
    file: &Path,
    key: &str,
    opts: &UploadOpts,
    id_owned: &str,
    skip_set: Option<&HashSet<(String, String)>>,
    index: usize,
    last_upload_idx: Option<usize>,
    check: FileCheck,
    item_exists: &AtomicBool,
    size_hint: Option<u64>,
    progress: Option<Arc<dyn Fn(UploadProgress) + Send + Sync>>,
    on_result: Option<OnResultCallback>,
) -> Result<UploadResult> {
    // Resume: skip files already successfully uploaded in a previous run
    if let Some(skip) = skip_set {
        if skip.contains(&(id_owned.to_string(), key.to_string())) {
            let file_size = tokio::fs::metadata(file).await.map_err(|e| {
                IaError::Io(std::io::Error::other(format!(
                    "failed to stat resumed file {}: {e}",
                    file.display()
                )))
            })?;
            let file_size = file_size.len();
            if let Some(ref cb) = progress {
                cb(UploadProgress {
                    identifier: id_owned.to_string(),
                    key: key.to_string(),
                    bytes_sent: file_size,
                    total_bytes: file_size,
                    status: UploadProgressStatus::Resumed,
                });
            }
            let result = UploadResult {
                identifier: id_owned.to_string(),
                key: key.to_string(),
                status: UploadStatus::Resumed,
                bytes: file_size,
                md5: None,
                elapsed_ms: 0,
                retries: 0,
            };
            if let Some(ref cb) = on_result {
                cb(&result);
            }
            return Ok(result);
        }
    }

    // A file at the end of the run that the item already holds with this
    // md5, found before the uploads started (see `end_of_run`).
    let listed = match check {
        FileCheck::Listed(md5) => md5,
        FileCheck::Skip(md5) => {
            let file_size = tokio::fs::metadata(file).await?.len();
            if let Some(ref cb) = progress {
                cb(UploadProgress {
                    identifier: id_owned.to_string(),
                    key: key.to_string(),
                    bytes_sent: file_size,
                    total_bytes: file_size,
                    status: UploadProgressStatus::Skipped,
                });
            }
            let result = UploadResult {
                identifier: id_owned.to_string(),
                key: key.to_string(),
                status: UploadStatus::Skipped,
                bytes: file_size,
                md5: Some(md5),
                elapsed_ms: 0,
                retries: 0,
            };
            if let Some(ref cb) = on_result {
                cb(&result);
            }
            return Ok(result);
        }
    };

    // Until a file of this run is stored, this request may be the one that
    // creates the item.
    let may_create = !item_exists.load(Ordering::SeqCst);
    let is_last = Some(index) == last_upload_idx;
    let hint = size_hint.filter(|_| may_create);

    // This file's own time and re-sends, for a failed result (#290).
    let file_start = Instant::now();
    let retries_spent = AtomicU32::new(0);
    match upload_file_with(
        client,
        identifier,
        file,
        key,
        opts,
        may_create,
        is_last,
        hint,
        progress.clone(),
        RemoteMd5::Listed(listed.as_deref()),
        &retries_spent,
    )
    .await
    {
        Ok(result) => {
            if matches!(result.status, UploadStatus::Uploaded) {
                item_exists.store(true, Ordering::SeqCst);
            }
            if let Some(ref cb) = on_result {
                cb(&result);
            }
            Ok(result)
        }
        Err(
            e @ (IaError::Auth(_)
            | IaError::Config(_)
            | IaError::SpamDetected { .. }
            | IaError::CheckLimitFailed { .. }),
        ) => {
            // Fatal errors — bail immediately
            Err(e)
        }
        Err(e) => {
            // Non-fatal: record failure and continue
            let err_msg = e.to_string();
            tracing::warn!(identifier, key, "file upload failed, continuing: {err_msg}");

            if let Some(ref cb) = progress {
                cb(UploadProgress {
                    identifier: identifier.to_string(),
                    key: key.to_string(),
                    bytes_sent: 0,
                    total_bytes: 0,
                    status: UploadProgressStatus::Failed(err_msg.clone()),
                });
            }

            let file_size = tokio::fs::metadata(file)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            let result = UploadResult {
                identifier: identifier.to_string(),
                key: key.to_string(),
                status: UploadStatus::Failed(err_msg),
                bytes: file_size,
                md5: None,
                elapsed_ms: file_start.elapsed().as_millis() as u64,
                retries: retries_spent.load(Ordering::Relaxed),
            };
            if let Some(ref cb) = on_result {
                cb(&result);
            }
            Ok(result)
        }
    }
}

/// What [`end_of_run`] finds before the uploads start.
#[derive(Debug, Default)]
struct EndOfRun {
    /// The index of the last file that will be uploaded, which queues the
    /// derive; `None` when every file is skipped.
    last_upload_idx: Option<usize>,
    /// The files after it that the item already holds with the local md5,
    /// by index, with that md5.
    md5_skips: HashMap<usize, String>,
    /// The md5 the item lists for each key, from the one read of its
    /// metadata; empty when the md5 check is off or the read failed.
    listed: HashMap<String, String>,
}

impl EndOfRun {
    /// What the upload of file `index` (key `key`) checks against.
    fn check(&self, index: usize, key: &str) -> FileCheck {
        match self.md5_skips.get(&index) {
            Some(md5) => FileCheck::Skip(md5.clone()),
            None => FileCheck::Listed(self.listed.get(key).cloned()),
        }
    }
}

/// How a file's md5 skip is decided, from the run's one read of the item.
#[derive(Debug, Clone)]
enum FileCheck {
    /// Skipped: the item holds this md5 (found by [`end_of_run`]).
    Skip(String),
    /// The md5 the item lists for the file, if any, for `upload_file`'s
    /// check.
    Listed(Option<String>),
}

/// Find the last file of the run that will really be uploaded, the one
/// that carries `x-archive-queue-derive` (#234).
///
/// Files the joblog skips (`skip_set`) are passed over. With the md5 check
/// on (`opts.checksum`), the item is read once and the files are walked
/// from the end: a file whose key the item does not list, or lists without
/// a md5, will be uploaded and ends the walk. Any other file's md5 is
/// taken from `--checksums` when it has an entry there, as `upload_file`
/// does, whatever the sizes (#258); otherwise a file the item lists with
/// another size ends the walk without being hashed, and any other is
/// hashed. When the item holds that md5 the file is recorded as a skip,
/// and the walk goes on. A file that cannot be
/// hashed ends the walk: its upload reports the error. When the item
/// cannot be read (it does not exist yet, or the request fails), nothing
/// at the end is skipped.
///
/// The read is the run's only read of the item's metadata: the md5s it
/// lists are kept for every other file's skip check (see [`FileCheck`]),
/// so the choice of the derive file and every skip rest on one answer.
/// When it fails, no file of the run is skipped by its md5, so the derive
/// file is always uploaded (#234).
///
/// The derive must ride on an upload request the run makes anyway, so the
/// file that carries it has to be known before the uploads start; a file
/// the md5 check skips makes no request.
async fn end_of_run(
    client: &IaClient,
    identifier: &str,
    files: &[PathBuf],
    keys: &[String],
    opts: &UploadOpts,
    skip_set: Option<&HashSet<(String, String)>>,
) -> EndOfRun {
    let mut candidates = (0..files.len()).rev().filter(|&i| {
        skip_set.is_none_or(|skip| !skip.contains(&(identifier.to_string(), keys[i].clone())))
    });
    let mut found = EndOfRun::default();
    if !opts.checksum {
        found.last_upload_idx = candidates.next();
        return found;
    }
    let item = match client.get_item(identifier).await {
        Ok(item) => {
            found.listed = item
                .files
                .iter()
                .filter_map(|f| Some((f.name.clone(), f.md5.clone()?)))
                .collect();
            item
        }
        Err(e) => {
            tracing::debug!("derive placement: metadata fetch failed for {identifier}: {e}");
            found.last_upload_idx = candidates.next();
            return found;
        }
    };
    for i in candidates {
        let Some((remote_md5, remote_size)) = item
            .files
            .iter()
            .find(|f| f.name == keys[i])
            .and_then(|f| Some((f.md5.as_deref()?, f.size)))
        else {
            found.last_upload_idx = Some(i);
            return found;
        };
        // The md5 `upload_file` compares: the checksum file's, taken as
        // given whatever the sizes, so that this choice and the file's own
        // skip check rest on the same evidence (#258). Without one, a size
        // that differs spares the hashing: the md5 computed would differ.
        let local_md5 = match opts.checksum_file.as_ref().and_then(|cs| cs.get(&keys[i])) {
            Some(md5) => Some(md5.clone()),
            None => {
                let local_size = tokio::fs::metadata(&files[i]).await.map(|m| m.len()).ok();
                if remote_size.is_some() && remote_size != local_size {
                    found.last_upload_idx = Some(i);
                    return found;
                }
                compute_file_md5_async(&files[i]).await.ok()
            }
        };
        match local_md5 {
            Some(md5) if md5 == remote_md5 => {
                found.md5_skips.insert(i, md5);
            }
            _ => {
                found.last_upload_idx = Some(i);
                return found;
            }
        }
    }
    found
}

/// Expand the file arguments into files, each paired with the argument it
/// came from. Each argument is expanded on its own so that
/// `keep_directories` can name a file relative to the argument it came
/// from (#96). Sorted by file.
fn expand_with_sources(files: &[PathBuf]) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut pairs = Vec::new();
    for arg in files {
        for file in expand_files(std::slice::from_ref(arg))? {
            pairs.push((file, arg.clone()));
        }
    }
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(pairs.into_iter().unzip())
}

/// The remote keys [`upload_item`] gives `files` with `opts`, computed the
/// same way and with the same refusals, without any request. The batch
/// upload checks every item with it before the first upload, so a key one
/// item would refuse stops the whole batch (#98).
pub(crate) fn item_keys(files: &[PathBuf], opts: &UploadOpts) -> Result<Vec<String>> {
    Ok(item_files_and_keys(files, opts)?
        .into_iter()
        .map(|(_, key)| key)
        .collect())
}

/// Each file [`upload_item`] would upload for `files` with `opts`, with its
/// remote key, in upload order. Makes no request.
pub(crate) fn item_files_and_keys(
    files: &[PathBuf],
    opts: &UploadOpts,
) -> Result<Vec<(PathBuf, String)>> {
    let (expanded, sources) = expand_with_sources(files)?;
    let keys = compute_keys(&expanded, &sources, opts)?;
    Ok(expanded.into_iter().zip(keys).collect())
}

/// The remote key [`upload_item`] gives `file` as an argument of its own
/// with `opts`, computed from the path alone, so that it can be found for
/// a file that is no longer on disk (#261). Of `opts.remote_names` only
/// the entry for `file` is used. `None` when the key would be refused.
pub(crate) fn file_key(file: &Path, opts: &UploadOpts) -> Option<String> {
    let mut opts = opts.clone();
    opts.remote_names.retain(|arg, _| arg == file);
    let file = file.to_path_buf();
    compute_keys(
        std::slice::from_ref(&file),
        std::slice::from_ref(&file),
        &opts,
    )
    .ok()?
    .pop()
}

/// Compute remote S3 keys for each file.
///
/// `sources[i]` is the command-line argument `files[i]` came from: the file
/// itself, or the directory it was found under.
///
/// Rules:
/// - If the file's argument has an entry in `remote_names`: use that name
///   (#98). An entry for an argument that is a directory, or that is not
///   one of the arguments, is refused.
/// - If `remote_name` is set and there is exactly one file: use that name
/// - If `keep_directories`: see [`keep_directories_key`]
/// - Default: use just the filename (basename)
/// - If `remote_dir` is set: prepend `{remote_dir}/` to each key, with
///   leading and trailing `/` trimmed from `remote_dir`
///
/// Every key is checked with `validate_key`, so a key that does not name a
/// file inside the item is refused here, before any request (#96).
fn compute_keys(files: &[PathBuf], sources: &[PathBuf], opts: &UploadOpts) -> Result<Vec<String>> {
    // A name keyed by a path that is not an argument as passed (another
    // spelling of it, or a directory with no files) would be ignored.
    let mut unmatched: Vec<&PathBuf> = opts
        .remote_names
        .keys()
        .filter(|arg| !sources.contains(arg))
        .collect();
    unmatched.sort();
    if let Some(arg) = unmatched.first() {
        return Err(IaError::InvalidArgument(format!(
            "a remote name is given for {}, which is not among the files to upload",
            arg.display(),
        )));
    }

    let mut keys = Vec::with_capacity(files.len());

    for (file, source) in files.iter().zip(sources) {
        let named = opts.remote_names.get(source);
        let key = if let Some(name) = named {
            // A directory argument expands to its files, which one name
            // cannot name.
            if file != source {
                return Err(IaError::InvalidArgument(format!(
                    "the remote name '{name}' is given to the directory {}; a remote name \
                     names one file",
                    source.display(),
                )));
            }
            name.clone()
        } else if let Some(ref remote_name) = opts.remote_name {
            if files.len() == 1 {
                remote_name.clone()
            } else {
                // remote_name only applies to single file; use basename for multi
                file.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.to_string_lossy().into_owned())
            }
        } else if opts.keep_directories {
            keep_directories_key(file, source)
        } else {
            // Default: basename only
            file.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| file.to_string_lossy().into_owned())
        };

        // Prepend remote_dir if set. Surrounding `/` are trimmed so
        // `scans/` and `/scans/` give `scans/a.bin`, not `scans//a.bin`
        // (#100); a value that is only slashes adds no prefix.
        let key = match opts.remote_dir.as_deref().map(|d| d.trim_matches('/')) {
            Some(dir) if !dir.is_empty() => format!("{dir}/{key}"),
            Some(_) | None => key,
        };

        validate_key(&key)?;
        keys.push(key);
    }

    // Keeping only an argument's last name can give two different files one
    // key (`/a/scans` and `/b/scans`), and so can a per-file remote name
    // (two rows named alike, or a name equal to another file's); the second
    // PUT would replace the first. Such a clash is refused. Two basenames
    // that meet with neither option are left as they always were. The same
    // file reached through overlapping arguments is fine.
    if opts.keep_directories || !opts.remote_names.is_empty() {
        let mut seen: std::collections::HashMap<&str, (PathBuf, &PathBuf, bool)> =
            std::collections::HashMap::new();
        for ((key, file), source) in keys.iter().zip(files).zip(sources) {
            let local = normalize(file);
            let named = opts.remote_names.contains_key(source);
            match seen.get(key.as_str()) {
                Some((other, other_file, other_named))
                    if *other != local && (opts.keep_directories || named || *other_named) =>
                {
                    let (cause, advice) = if named || *other_named {
                        (
                            "the remote names give",
                            "give each file its own remote name",
                        )
                    } else {
                        (
                            "--keep-directories gives",
                            "upload them from a common parent directory, or in separate \
                             runs with --remote-dir",
                        )
                    };
                    return Err(IaError::InvalidArgument(format!(
                        "{cause} the remote name '{key}' to both {} and {}; {advice}",
                        other_file.display(),
                        file.display(),
                    )));
                }
                Some(_) => {}
                None => {
                    seen.insert(key, (local, file, named));
                }
            }
        }
    }

    Ok(keys)
}

/// The `--keep-directories` key for `file`, found under the command-line
/// argument `source` (#96).
///
/// Both paths are normalized lexically: `.` is dropped and `name/..` pairs
/// cancel. Then:
/// - a relative argument that does not start with `..` keeps the file's path
///   as given (`./scans/a.pdf` → `scans/a.pdf`);
/// - an absolute argument, or one starting with `..`, keeps only its own last
///   name and what is below it (`../scans` and `/data/scans` both give
///   `scans/a.pdf`);
/// - an argument with no last name (`..`, `/`) keeps only what is below it.
///
/// Components are joined with `/`. The caller validates the result, so a
/// path that cannot be named inside the item is refused, not sent.
fn keep_directories_key(file: &Path, source: &Path) -> String {
    let file = normalize(file);
    let source = normalize(source);
    let below_cwd = source
        .components()
        .all(|c| matches!(c, Component::Normal(_)));
    let base = if below_cwd {
        Path::new("")
    } else if source.file_name().is_some() {
        source.parent().unwrap_or(Path::new(""))
    } else {
        source.as_path()
    };
    // `file` is `source` with names appended, so the prefix always strips;
    // if it ever did not, the full path is kept and validation refuses it.
    let rel = file.strip_prefix(base).unwrap_or(&file);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// `path` with `.` components dropped and each `name/..` pair removed,
/// without touching the filesystem. A `..` directly under the root is
/// dropped (`/..` is `/`); a leading `..` of a relative path is kept.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out: Vec<Component> = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::ParentDir | Component::CurDir) | None => out.push(c),
            },
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => out.push(c),
        }
    }
    out.iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use tempfile::TempDir;

    /// Client for dry-run tests. Dry-run still fetches item metadata for resume
    /// detection, so point it at a port that refuses connections rather than at
    /// archive.org; the code path tolerates the failure.
    fn dry_run_client() -> crate::IaClient {
        let mut config = crate::IaConfig::default();
        config.general.host = "127.0.0.1:1".to_string();
        crate::IaClient::from_config(config).unwrap()
    }

    /// Build opts for resume tests: dry_run + no_collection_check to avoid HTTP.
    fn resume_test_opts() -> UploadOpts {
        UploadOpts {
            dry_run: true,
            no_collection_check: true,
            ..Default::default()
        }
    }

    // -- compute_keys tests --

    #[test]
    fn keys_basename_default() {
        let files = vec![PathBuf::from("/tmp/dir/file.txt")];
        let opts = UploadOpts::default();
        let keys = compute_keys(&files, &files, &opts).unwrap();
        assert_eq!(keys, vec!["file.txt"]);
    }

    #[test]
    fn keys_with_remote_name_single() {
        let files = vec![PathBuf::from("/tmp/dir/file.txt")];
        let opts = UploadOpts {
            remote_name: Some("renamed.txt".into()),
            ..Default::default()
        };
        let keys = compute_keys(&files, &files, &opts).unwrap();
        assert_eq!(keys, vec!["renamed.txt"]);
    }

    #[test]
    fn keys_with_remote_name_multi_uses_basename() {
        let files = vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")];
        let opts = UploadOpts {
            remote_name: Some("renamed.txt".into()),
            ..Default::default()
        };
        let keys = compute_keys(&files, &files, &opts).unwrap();
        assert_eq!(keys, vec!["a.txt", "b.txt"]);
    }

    fn remote_names(pairs: &[(&str, &str)]) -> std::collections::HashMap<PathBuf, String> {
        pairs
            .iter()
            .map(|(file, name)| (PathBuf::from(file), (*name).to_string()))
            .collect()
    }

    #[test]
    fn keys_with_remote_names_per_file() {
        let files = vec![
            PathBuf::from("/tmp/a.txt"),
            PathBuf::from("/tmp/b.txt"),
            PathBuf::from("/tmp/c.txt"),
        ];
        let opts = UploadOpts {
            remote_names: remote_names(&[("/tmp/a.txt", "one.txt"), ("/tmp/b.txt", "two.txt")]),
            ..Default::default()
        };
        let keys = compute_keys(&files, &files, &opts).unwrap();
        assert_eq!(keys, vec!["one.txt", "two.txt", "c.txt"]);
    }

    #[test]
    fn keys_remote_names_take_precedence_over_keep_directories() {
        // a.txt is its own argument; b.txt was found under the argument
        // `scans`, so --keep-directories gives it `scans/b.txt`.
        let files = vec![PathBuf::from("scans/a.txt"), PathBuf::from("scans/b.txt")];
        let sources = vec![PathBuf::from("scans/a.txt"), PathBuf::from("scans")];
        let opts = UploadOpts {
            remote_names: remote_names(&[("scans/a.txt", "one.txt")]),
            keep_directories: true,
            ..Default::default()
        };
        let keys = compute_keys(&files, &sources, &opts).unwrap();
        assert_eq!(keys, vec!["one.txt", "scans/b.txt"]);
    }

    #[test]
    fn keys_remote_names_take_precedence_over_remote_name() {
        let files = vec![PathBuf::from("/tmp/a.txt")];
        let opts = UploadOpts {
            remote_names: remote_names(&[("/tmp/a.txt", "one.txt")]),
            remote_name: Some("ignored.txt".into()),
            ..Default::default()
        };
        let keys = compute_keys(&files, &files, &opts).unwrap();
        assert_eq!(keys, vec!["one.txt"]);
    }

    #[test]
    fn keys_remote_names_take_the_remote_dir_prefix() {
        let files = vec![PathBuf::from("/tmp/a.txt")];
        let opts = UploadOpts {
            remote_names: remote_names(&[("/tmp/a.txt", "one.txt")]),
            remote_dir: Some("/scans/".into()),
            ..Default::default()
        };
        let keys = compute_keys(&files, &files, &opts).unwrap();
        assert_eq!(keys, vec!["scans/one.txt"]);
    }

    #[test]
    fn keys_remote_name_outside_the_item_is_refused() {
        let files = vec![PathBuf::from("/tmp/a.txt")];
        let opts = UploadOpts {
            remote_names: remote_names(&[("/tmp/a.txt", "../x.txt")]),
            ..Default::default()
        };
        assert!(compute_keys(&files, &files, &opts).is_err());
    }

    #[test]
    fn keys_remote_name_for_a_directory_argument_is_refused() {
        let files = vec![PathBuf::from("/tmp/scans/a.txt")];
        let sources = vec![PathBuf::from("/tmp/scans")];
        let opts = UploadOpts {
            remote_names: remote_names(&[("/tmp/scans", "renamed")]),
            ..Default::default()
        };
        let err = compute_keys(&files, &sources, &opts)
            .unwrap_err()
            .to_string();
        assert!(err.contains("directory"), "{err}");
    }

    #[test]
    fn keys_two_files_given_one_key_by_remote_names_are_refused() {
        let files = vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")];
        let opts = UploadOpts {
            remote_names: remote_names(&[("/tmp/a.txt", "b.txt")]),
            ..Default::default()
        };
        let err = compute_keys(&files, &files, &opts).unwrap_err().to_string();
        assert!(
            err.contains("the remote names give the remote name 'b.txt'"),
            "{err}"
        );
    }

    #[test]
    fn keys_basenames_that_meet_with_no_remote_name_involved_are_left_alone() {
        // As without remote names: only a clash a remote name (or
        // --keep-directories) produced is refused.
        let files = vec![
            PathBuf::from("/a/x.txt"),
            PathBuf::from("/b/x.txt"),
            PathBuf::from("/c/y.txt"),
        ];
        let opts = UploadOpts {
            remote_names: remote_names(&[("/c/y.txt", "z.txt")]),
            ..Default::default()
        };
        let keys = compute_keys(&files, &files, &opts).unwrap();
        assert_eq!(keys, vec!["x.txt", "x.txt", "z.txt"]);
    }

    #[test]
    fn keys_remote_name_for_a_path_that_is_not_an_argument_is_refused() {
        // Another spelling of the argument would otherwise be ignored.
        let files = vec![PathBuf::from("a.txt")];
        let opts = UploadOpts {
            remote_names: remote_names(&[("./a.txt", "one.txt")]),
            ..Default::default()
        };
        let err = compute_keys(&files, &files, &opts).unwrap_err().to_string();
        assert!(err.contains("not among the files to upload"), "{err}");
    }

    #[test]
    fn keys_with_remote_dir() {
        let files = vec![PathBuf::from("/tmp/file.txt")];
        let opts = UploadOpts {
            remote_dir: Some("scans".into()),
            ..Default::default()
        };
        let keys = compute_keys(&files, &files, &opts).unwrap();
        assert_eq!(keys, vec!["scans/file.txt"]);
    }

    #[test]
    fn keys_with_remote_dir_trim_surrounding_slashes() {
        let files = vec![PathBuf::from("/tmp/file.txt")];
        for (dir, want) in [
            ("scans/", "scans/file.txt"),
            ("/scans/", "scans/file.txt"),
            ("//scans//", "scans/file.txt"),
            ("/scans/sub/", "scans/sub/file.txt"),
            ("/", "file.txt"),
        ] {
            let opts = UploadOpts {
                remote_dir: Some(dir.into()),
                ..Default::default()
            };
            let keys = compute_keys(&files, &files, &opts).unwrap();
            assert_eq!(keys, vec![want], "--remote-dir {dir}");
        }
    }

    #[test]
    fn keys_keep_directories() {
        let files = vec![PathBuf::from("relative/path/file.txt")];
        let opts = UploadOpts {
            keep_directories: true,
            ..Default::default()
        };
        let keys = compute_keys(&files, &files, &opts).unwrap();
        assert_eq!(keys, vec!["relative/path/file.txt"]);
    }

    /// (file, argument it came from, expected key) for `keep_directories` (#96).
    #[test]
    fn keep_directories_keys_stay_inside_the_item() {
        let cases = [
            // Relative, below the current directory: the path as given.
            ("scans/a.pdf", "scans", "scans/a.pdf"),
            ("./scans/sub/a.pdf", "./scans", "scans/sub/a.pdf"),
            ("./a.pdf", ".", "a.pdf"),
            ("scans/../other/a.pdf", "scans/../other", "other/a.pdf"),
            // Through `..` or absolute: the argument's last name down.
            ("../scans/a.pdf", "../scans", "scans/a.pdf"),
            (
                "../../x/scans/sub/a.pdf",
                "../../x/scans",
                "scans/sub/a.pdf",
            ),
            ("a/../../scans/a.pdf", "a/../../scans", "scans/a.pdf"),
            ("/data/scans/a.pdf", "/data/scans", "scans/a.pdf"),
            ("/data/scans/sub/a.pdf", "/data/scans/", "scans/sub/a.pdf"),
            ("/data/a.pdf", "/data/a.pdf", "a.pdf"),
            ("../a.pdf", "../a.pdf", "a.pdf"),
            // An argument with no last name: only what is below it.
            ("../x/a.pdf", "..", "x/a.pdf"),
            ("../../a.pdf", "../..", "a.pdf"),
            ("/a.pdf", "/", "a.pdf"),
        ];
        let opts = UploadOpts {
            keep_directories: true,
            ..Default::default()
        };
        for (file, source, want) in cases {
            let keys =
                compute_keys(&[PathBuf::from(file)], &[PathBuf::from(source)], &opts).unwrap();
            assert_eq!(keys, vec![want], "file {file}, argument {source}");
        }
    }

    /// Taking only the argument's last name can give two different files the
    /// same key; the second PUT would replace the first. Refused, naming both.
    /// The same file reached through overlapping arguments is not a clash.
    #[test]
    fn keep_directories_refuses_two_files_with_one_key() {
        let opts = UploadOpts {
            keep_directories: true,
            ..Default::default()
        };
        let clashes = [
            (
                ["/a/scans/x.pdf", "/b/scans/x.pdf"],
                ["/a/scans", "/b/scans"],
            ),
            (["../a/x.pdf", "../b/x.pdf"], ["../a/x.pdf", "../b/x.pdf"]),
        ];
        for (files, sources) in clashes {
            let files = files.map(PathBuf::from);
            let sources = sources.map(PathBuf::from);
            let err = compute_keys(&files, &sources, &opts).unwrap_err();
            let msg = err.to_string();
            assert!(matches!(err, IaError::InvalidArgument(_)), "{err:?}");
            assert!(msg.contains(&files[0].display().to_string()), "{msg}");
            assert!(msg.contains(&files[1].display().to_string()), "{msg}");
        }

        let files = [PathBuf::from("./scans/a.pdf"), PathBuf::from("scans/a.pdf")];
        let sources = [PathBuf::from("./scans"), PathBuf::from("scans")];
        let keys = compute_keys(&files, &sources, &opts).unwrap();
        assert_eq!(keys, vec!["scans/a.pdf", "scans/a.pdf"]);
    }

    #[test]
    fn keys_that_leave_the_item_are_refused() {
        let files = vec![PathBuf::from("a.bin")];
        for opts in [
            UploadOpts {
                remote_name: Some("../other/a.bin".into()),
                ..Default::default()
            },
            UploadOpts {
                remote_name: Some("/a.bin".into()),
                ..Default::default()
            },
            UploadOpts {
                remote_dir: Some("../other".into()),
                ..Default::default()
            },
            UploadOpts {
                remote_dir: Some("scans/./sub".into()),
                ..Default::default()
            },
        ] {
            let err = compute_keys(&files, &files, &opts).unwrap_err();
            assert!(matches!(err, IaError::InvalidKey { .. }), "{err:?}");
        }
    }

    #[test]
    fn keys_remote_dir_plus_keep_directories() {
        let files = vec![PathBuf::from("dir/file.txt")];
        let opts = UploadOpts {
            keep_directories: true,
            remote_dir: Some("prefix".into()),
            ..Default::default()
        };
        let keys = compute_keys(&files, &files, &opts).unwrap();
        assert_eq!(keys, vec!["prefix/dir/file.txt"]);
    }

    // -- upload_item resume (skip_set) tests --

    #[tokio::test]
    async fn upload_item_skips_resumed_files() {
        let dir = TempDir::new().unwrap();
        let f1 = dir.path().join("a.txt");
        let f2 = dir.path().join("b.txt");
        fs::write(&f1, "hello").unwrap();
        fs::write(&f2, "world").unwrap();

        let client = dry_run_client();
        let opts = resume_test_opts();

        // Mark a.txt as already uploaded
        let mut skip = HashSet::new();
        skip.insert(("test-item".to_string(), "a.txt".to_string()));

        let results = upload_item(
            &client,
            "test-item",
            &[f1, f2],
            &opts,
            None,
            Some(&skip),
            None,
            1,
            None,
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 2);
        assert!(
            matches!(results[0].status, UploadStatus::Resumed),
            "a.txt should be Resumed, got {:?}",
            results[0].status
        );
        assert_eq!(results[0].key, "a.txt");
        assert_eq!(results[0].bytes, 5); // "hello" = 5 bytes
        assert!(
            matches!(results[1].status, UploadStatus::DryRun),
            "b.txt should be DryRun, got {:?}",
            results[1].status
        );
    }

    #[tokio::test]
    async fn upload_item_all_resumed_no_uploads() {
        let dir = TempDir::new().unwrap();
        let f1 = dir.path().join("a.txt");
        let f2 = dir.path().join("b.txt");
        fs::write(&f1, "aaa").unwrap();
        fs::write(&f2, "bbb").unwrap();

        let client = dry_run_client();
        let opts = resume_test_opts();

        let mut skip = HashSet::new();
        skip.insert(("test-item".to_string(), "a.txt".to_string()));
        skip.insert(("test-item".to_string(), "b.txt".to_string()));

        let results = upload_item(
            &client,
            "test-item",
            &[f1, f2],
            &opts,
            None,
            Some(&skip),
            None,
            1,
            None,
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 2);
        assert!(results
            .iter()
            .all(|r| matches!(r.status, UploadStatus::Resumed)));
    }

    #[tokio::test]
    async fn upload_item_is_first_after_resume() {
        // When file 0 is resumed, file 1 should be treated as is_first=true
        // (gets metadata headers). With dry_run, we just verify no panic and correct results.
        let dir = TempDir::new().unwrap();
        let f1 = dir.path().join("a.txt");
        let f2 = dir.path().join("b.txt");
        let f3 = dir.path().join("c.txt");
        fs::write(&f1, "aaa").unwrap();
        fs::write(&f2, "bbb").unwrap();
        fs::write(&f3, "ccc").unwrap();

        let client = dry_run_client();
        let opts = resume_test_opts();

        // Skip only the first file
        let mut skip = HashSet::new();
        skip.insert(("test-item".to_string(), "a.txt".to_string()));

        let results = upload_item(
            &client,
            "test-item",
            &[f1, f2, f3],
            &opts,
            None,
            Some(&skip),
            None,
            1,
            None,
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 3);
        assert!(matches!(results[0].status, UploadStatus::Resumed));
        // b.txt and c.txt should be DryRun (they actually get processed)
        assert!(matches!(results[1].status, UploadStatus::DryRun));
        assert!(matches!(results[2].status, UploadStatus::DryRun));
    }

    #[tokio::test]
    async fn upload_item_is_last_correct_with_resume() {
        // When the last file is in the skip set, derive should trigger on the
        // last non-resumed file. With dry_run we can't directly observe is_last,
        // but we verify the function completes correctly and produces the right statuses.
        let dir = TempDir::new().unwrap();
        let f1 = dir.path().join("a.txt");
        let f2 = dir.path().join("b.txt");
        let f3 = dir.path().join("c.txt");
        fs::write(&f1, "aaa").unwrap();
        fs::write(&f2, "bbb").unwrap();
        fs::write(&f3, "ccc").unwrap();

        let client = dry_run_client();
        let opts = resume_test_opts();

        // Skip only the last file
        let mut skip = HashSet::new();
        skip.insert(("test-item".to_string(), "c.txt".to_string()));

        let results = upload_item(
            &client,
            "test-item",
            &[f1, f2, f3],
            &opts,
            None,
            Some(&skip),
            None,
            1,
            None,
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 3);
        assert!(matches!(results[0].status, UploadStatus::DryRun));
        assert!(matches!(results[1].status, UploadStatus::DryRun));
        assert!(matches!(results[2].status, UploadStatus::Resumed));
        assert_eq!(results[2].key, "c.txt");
    }

    #[tokio::test]
    async fn upload_item_different_key_not_resumed() {
        // skip_set has a different key — the file should upload normally
        let dir = TempDir::new().unwrap();
        let f = dir.path().join("a.txt");
        fs::write(&f, "hello").unwrap();

        let client = dry_run_client();
        let opts = resume_test_opts();

        // Skip set has a different filename for the same item
        let mut skip = HashSet::new();
        skip.insert(("test-item".to_string(), "other.txt".to_string()));

        let results = upload_item(
            &client,
            "test-item",
            &[f],
            &opts,
            None,
            Some(&skip),
            None,
            1,
            None,
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 1);
        assert!(
            matches!(results[0].status, UploadStatus::DryRun),
            "should not be resumed when key doesn't match"
        );
    }

    #[tokio::test]
    async fn upload_item_same_key_different_item() {
        // skip_set has (other-item, a.txt) — should NOT resume for test-item
        let dir = TempDir::new().unwrap();
        let f = dir.path().join("a.txt");
        fs::write(&f, "data").unwrap();

        let client = dry_run_client();
        let opts = resume_test_opts();

        let mut skip = HashSet::new();
        skip.insert(("other-item".to_string(), "a.txt".to_string()));

        let results = upload_item(
            &client,
            "test-item",
            &[f],
            &opts,
            None,
            Some(&skip),
            None,
            1,
            None,
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 1);
        assert!(
            matches!(results[0].status, UploadStatus::DryRun),
            "should not be resumed when identifier doesn't match"
        );
    }

    // -- concurrent upload tests --

    #[tokio::test]
    async fn upload_item_concurrent_dry_run_all_files_reported() {
        let dir = TempDir::new().unwrap();
        let f1 = dir.path().join("a.txt");
        let f2 = dir.path().join("b.txt");
        let f3 = dir.path().join("c.txt");
        let f4 = dir.path().join("d.txt");
        fs::write(&f1, "aaa").unwrap();
        fs::write(&f2, "bbb").unwrap();
        fs::write(&f3, "ccc").unwrap();
        fs::write(&f4, "ddd").unwrap();

        let client = dry_run_client();
        let opts = resume_test_opts();

        let results = upload_item(
            &client,
            "test-item",
            &[f1, f2, f3, f4],
            &opts,
            None,
            None,
            None,
            2, // concurrent
            None,
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 4);
        assert!(results
            .iter()
            .all(|r| matches!(r.status, UploadStatus::DryRun)));
    }

    #[tokio::test]
    async fn upload_item_concurrent_two_files_stays_sequential() {
        let dir = TempDir::new().unwrap();
        let f1 = dir.path().join("a.txt");
        let f2 = dir.path().join("b.txt");
        fs::write(&f1, "aaa").unwrap();
        fs::write(&f2, "bbb").unwrap();

        let client = dry_run_client();
        let opts = resume_test_opts();

        // file_concurrency=4, but only 2 files → falls through to sequential
        let results = upload_item(
            &client,
            "test-item",
            &[f1, f2],
            &opts,
            None,
            None,
            None,
            4,
            None,
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 2);
        assert!(results
            .iter()
            .all(|r| matches!(r.status, UploadStatus::DryRun)));
    }

    #[tokio::test]
    async fn upload_item_concurrent_with_skip_set() {
        let dir = TempDir::new().unwrap();
        let f1 = dir.path().join("a.txt");
        let f2 = dir.path().join("b.txt");
        let f3 = dir.path().join("c.txt");
        let f4 = dir.path().join("d.txt");
        fs::write(&f1, "aaa").unwrap();
        fs::write(&f2, "bbb").unwrap();
        fs::write(&f3, "ccc").unwrap();
        fs::write(&f4, "ddd").unwrap();

        let client = dry_run_client();
        let opts = resume_test_opts();

        // Mark b.txt as already uploaded (a middle file)
        let mut skip = HashSet::new();
        skip.insert(("test-item".to_string(), "b.txt".to_string()));

        let results = upload_item(
            &client,
            "test-item",
            &[f1, f2, f3, f4],
            &opts,
            None,
            Some(&skip),
            None,
            2,
            None,
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 4);
        // Find the b.txt result and verify it's resumed
        let b_result = results.iter().find(|r| r.key == "b.txt").unwrap();
        assert!(
            matches!(b_result.status, UploadStatus::Resumed),
            "b.txt should be Resumed, got {:?}",
            b_result.status
        );
    }
}
