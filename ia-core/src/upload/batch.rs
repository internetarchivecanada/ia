use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use futures::stream::{self, StreamExt};

use crate::error::{IaError, Result};
use crate::identifier::validate_identifier;
use crate::metadata::write::{fill_positions, parse_indexed_key};
use crate::spreadsheet::SpreadsheetRecord;
use crate::upload::item::{file_key, item_files_and_keys, item_keys, normalize, upload_item};
use crate::upload::template::REMOTE_NAME_COLUMN;
use crate::upload::types::{UploadOpts, UploadProgress, UploadResult, UploadStatus};
use crate::upload::validate::validate_file;
use crate::IaClient;

/// Callback invoked after each file result is produced (for streaming joblog writes).
type OnResultCallback = Arc<dyn Fn(&UploadResult) + Send + Sync>;

/// A group of files and metadata for a single IA item.
#[derive(Debug)]
#[non_exhaustive]
pub struct ItemGroup {
    pub identifier: String,
    pub metadata: Vec<(String, String)>,
    pub files: Vec<PathBuf>,
    /// The remote name of each file in `files`, from the row's
    /// `REMOTE_NAME` column; `None` keeps the file's usual name.
    pub remote_names: Vec<Option<String>>,
    /// The spreadsheet row of the item's first row, when the rows are known
    /// ([`group_records_with_rows`]); `None` from [`group_records`].
    pub first_row: Option<usize>,
}

impl ItemGroup {
    /// The upload options for this item: `base` with the group's metadata
    /// merged in. A field the spreadsheet names replaces every value `base`
    /// has for it, as the Python client does; fields it does not name are
    /// kept (#97). Remote names come from the rows only, one per file in
    /// `remote_names` (#98); `base.remote_name` and `base.remote_names` are
    /// not used, so a caller's name is never given to every item of a
    /// batch.
    #[must_use]
    pub fn item_opts(&self, base: &UploadOpts) -> UploadOpts {
        let mut opts = base.clone();
        let named: HashSet<&str> = self.metadata.iter().map(|(k, _)| k.as_str()).collect();
        opts.metadata.retain(|(k, _)| !named.contains(k.as_str()));
        opts.metadata.extend(self.metadata.iter().cloned());
        opts.remote_name = None;
        opts.remote_names = self
            .files
            .iter()
            .zip(&self.remote_names)
            .filter_map(|(file, name)| Some((file.clone(), name.clone()?)))
            .collect();
        opts
    }
}

/// Batch upload items from spreadsheet records.
///
/// Groups records by identifier, validates upfront, then uploads items
/// concurrently (controlled by `concurrency` parameter).
///
/// Each record must have a `file` field containing the path to upload.
/// All other fields become metadata key-value pairs. Records sharing the
/// same identifier are grouped into a single item upload with multiple files.
///
/// # Errors
///
/// Returns `IaError::EmptyUpload` if `records` is empty.
/// Returns `IaError::Config` if any record is missing the `file` field,
/// or if a referenced file does not exist or is a symlink.
/// Returns `IaError::InvalidIdentifier` if any identifier is malformed.
pub async fn upload_batch(
    client: &IaClient,
    records: Vec<SpreadsheetRecord>,
    opts: &UploadOpts,
    concurrency: usize,
    progress: Option<Arc<dyn Fn(UploadProgress) + Send + Sync>>,
    skip_set: Option<Arc<HashSet<(String, String)>>>,
    on_result: Option<OnResultCallback>,
) -> Result<Vec<UploadResult>> {
    if records.is_empty() {
        return Err(IaError::EmptyUpload);
    }

    upload_groups(
        client,
        group_records(records)?,
        opts,
        concurrency,
        progress,
        skip_set,
        on_result,
    )
    .await
}

/// [`upload_batch`] for records already grouped, by [`group_records`] or
/// [`group_records_with_rows`]: validates the groups with [`validate_batch`]
/// and uploads them. With the rows known, a refusal names the item's row.
///
/// # Errors
///
/// As [`upload_batch`], and the refusals of [`validate_batch`].
pub async fn upload_groups(
    client: &IaClient,
    groups: Vec<ItemGroup>,
    opts: &UploadOpts,
    concurrency: usize,
    progress: Option<Arc<dyn Fn(UploadProgress) + Send + Sync>>,
    skip_set: Option<Arc<HashSet<(String, String)>>>,
    on_result: Option<OnResultCallback>,
) -> Result<Vec<UploadResult>> {
    if groups.is_empty() {
        return Err(IaError::EmptyUpload);
    }

    // A rerun needs no file on disk that the joblog records as uploaded
    // (#261); those rows come back as resumed.
    let (groups, resumed) = set_aside_uploaded(groups, opts, skip_set.as_deref());
    if groups.is_empty() {
        report(&on_result, &resumed);
        return Ok(resumed);
    }

    // Validate every group, and every item's remote keys, so that a
    // refusal stops the batch before any upload (#98)
    validate_batch(client, &groups, opts).await?;
    report(&on_result, &resumed);

    // 3. Upload items concurrently. An item that fails as a whole comes
    // back as its error and a failed result for each of its files (#254).
    let results: Vec<GroupOutcome> = stream::iter(groups)
        .map(|group| {
            let progress = progress.clone();
            let skip = skip_set.clone();
            let on_res = on_result.clone();
            async move {
                upload_group_outcome(
                    client,
                    &group,
                    opts,
                    progress,
                    skip.as_deref(),
                    on_res,
                    1, // sequential within batch items; concurrency is across items
                    None,
                )
                .await
            }
        })
        .buffer_unordered(concurrency)
        .collect()
        .await;

    // 4. Flatten results — collect successes AND failures
    let mut all_results = Vec::new();
    let mut errors: Vec<IaError> = Vec::new();
    for outcome in results {
        match outcome {
            GroupOutcome::Done(item_results) => all_results.extend(item_results),
            GroupOutcome::Failed(e, failed) => {
                all_results.extend(failed);
                errors.push(e);
            }
        }
    }

    // If ALL items failed and we have no real results, return the first error
    if all_results
        .iter()
        .all(|r| matches!(r.status, UploadStatus::Failed(_)))
    {
        if let Some(first_err) = errors.into_iter().next() {
            return Err(first_err);
        }
    }

    // The rows set aside come first, as the files a joblog skips would.
    let mut results = resumed;
    results.extend(all_results);
    Ok(results)
}

/// Pass each of `results` to `on_result`, when there is one.
fn report(on_result: &Option<OnResultCallback>, results: &[UploadResult]) {
    if let Some(cb) = on_result {
        results.iter().for_each(|r| cb(r));
    }
}

/// Take out of `groups` the rows a rerun does not need on disk, because
/// the joblog (`skip_set`) records their files as uploaded: an upload with
/// `--delete-after-upload` removes each file it has sent, and the rerun
/// must not be refused for it (#261).
///
/// - A row whose path does not exist is taken out when `skip_set` holds
///   its item and the key the upload gives the path ([`ItemGroup::item_opts`]
///   with `base`: the row's remote name, `keep_directories`, `remote_dir`).
///   It comes back as a `resumed` result with 0 bytes, as a file the
///   joblog skips is reported.
/// - A row naming a folder that holds no files any more is taken out when
///   `skip_set` holds any file of its item: the upload deletes files, not
///   folders. It gives no result; the files that were in it are not known.
///
/// Every other row stays, so a missing file the joblog does not record,
/// and a folder that no longer exists, are still refused by
/// [`validate_batch`], and so is a missing file that two rows give two
/// different remote names, and a link to a folder. One file on two rows
/// gives one result. An item left with no rows is dropped. With no
/// `skip_set` (`--no-resume`, or no joblog) `groups` is returned as it is.
/// Makes no request. [`upload_groups`] calls it first; a caller that runs
/// [`validate_batch`] itself (a dry run, a dashboard) calls it before.
#[must_use]
pub fn set_aside_uploaded(
    groups: Vec<ItemGroup>,
    base: &UploadOpts,
    skip_set: Option<&HashSet<(String, String)>>,
) -> (Vec<ItemGroup>, Vec<UploadResult>) {
    let Some(skip) = skip_set else {
        return (groups, Vec::new());
    };
    let items_with_done_files: HashSet<&str> = skip.iter().map(|(id, _)| id.as_str()).collect();
    let mut kept = Vec::with_capacity(groups.len());
    let mut resumed = Vec::new();
    for mut group in groups {
        let opts = group.item_opts(base);
        let item_has_done_files = items_with_done_files.contains(group.identifier.as_str());
        // A file given two different remote names on two rows is left in
        // place, so that `validate_batch` refuses it as before.
        let mut names_of: HashMap<PathBuf, HashSet<Option<&str>>> = HashMap::new();
        for (file, name) in group.files.iter().zip(&group.remote_names) {
            names_of
                .entry(normalize(file))
                .or_default()
                .insert(name.as_deref());
        }
        let mut reported: HashSet<String> = HashSet::new();
        let mut keep = Vec::with_capacity(group.files.len());
        for file in &group.files {
            let metadata = std::fs::symlink_metadata(file);
            let missing = matches!(
                &metadata,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            );
            let one_name = names_of.get(&normalize(file)).is_none_or(|n| n.len() == 1);
            if missing && one_name {
                if let Some(key) = file_key(file, &opts)
                    .filter(|key| skip.contains(&(group.identifier.clone(), key.clone())))
                {
                    // One file on two rows is one result.
                    if !reported.insert(key.clone()) {
                        keep.push(false);
                        continue;
                    }
                    resumed.push(UploadResult {
                        identifier: group.identifier.clone(),
                        key,
                        status: UploadStatus::Resumed,
                        bytes: 0,
                        md5: None,
                        elapsed_ms: 0,
                        retries: 0,
                    });
                    keep.push(false);
                    continue;
                }
            } else if item_has_done_files
                && metadata.is_ok_and(|m| m.is_dir())
                && crate::fs_util::expand_files(std::slice::from_ref(file))
                    .is_ok_and(|found| found.is_empty())
            {
                keep.push(false);
                continue;
            }
            keep.push(true);
        }
        let mut flags = keep.iter();
        group
            .files
            .retain(|_| flags.next().copied().unwrap_or(true));
        let mut flags = keep.iter();
        group
            .remote_names
            .retain(|_| flags.next().copied().unwrap_or(true));
        if !group.files.is_empty() {
            kept.push(group);
        }
    }
    (kept, resumed)
}

/// What one item's upload in a batch gives: its results, or the error that
/// ended it with a failed result for each of its files that has none.
enum GroupOutcome {
    /// The item's results.
    Done(Vec<UploadResult>),
    /// The error that ended the item, and a failed result for each of its
    /// files that had none.
    Failed(IaError, Vec<UploadResult>),
}

/// Upload one item of a batch: [`upload_item`] with the group's options
/// ([`ItemGroup::item_opts`] of `base`).
///
/// When the item fails as a whole (a collection that does not exist, a spam
/// refusal, a rate-limit check that runs out, missing credentials), every
/// file of the item that has no result yet, and that `skip_set` does not
/// mark as done, gets a failed result naming the item's error, passed to
/// `on_result`, so a joblog records it: `status` then counts it as failed
/// and a rerun with the same joblog retries it (#254). The error is
/// returned as before.
///
/// # Errors
///
/// The error that ended the item, as [`upload_item`] returns it.
#[allow(clippy::too_many_arguments)]
pub async fn upload_group(
    client: &IaClient,
    group: &ItemGroup,
    base: &UploadOpts,
    progress: Option<Arc<dyn Fn(UploadProgress) + Send + Sync>>,
    skip_set: Option<&HashSet<(String, String)>>,
    on_result: Option<OnResultCallback>,
    file_concurrency: usize,
    pause_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<Vec<UploadResult>> {
    match upload_group_outcome(
        client,
        group,
        base,
        progress,
        skip_set,
        on_result,
        file_concurrency,
        pause_flag,
    )
    .await
    {
        GroupOutcome::Done(results) => Ok(results),
        GroupOutcome::Failed(e, _) => Err(e),
    }
}

/// [`upload_group`], keeping the failed results of an item that fails as a
/// whole for [`upload_groups`]' list.
#[allow(clippy::too_many_arguments)]
async fn upload_group_outcome(
    client: &IaClient,
    group: &ItemGroup,
    base: &UploadOpts,
    progress: Option<Arc<dyn Fn(UploadProgress) + Send + Sync>>,
    skip_set: Option<&HashSet<(String, String)>>,
    on_result: Option<OnResultCallback>,
    file_concurrency: usize,
    pause_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> GroupOutcome {
    let item_opts = group.item_opts(base);
    // The keys that got a result, so that a failure of the whole item adds
    // one only for the others.
    let reported: Arc<std::sync::Mutex<HashSet<String>>> = Arc::default();
    let seen = Arc::clone(&reported);
    let forward = on_result.clone();
    let tracking: OnResultCallback = Arc::new(move |r: &UploadResult| {
        if let Ok(mut keys) = seen.lock() {
            keys.insert(r.key.clone());
        }
        if let Some(cb) = &forward {
            cb(r);
        }
    });
    let error = match upload_item(
        client,
        &group.identifier,
        &group.files,
        &item_opts,
        progress,
        skip_set,
        Some(tracking),
        file_concurrency,
        pause_flag,
    )
    .await
    {
        Ok(results) => return GroupOutcome::Done(results),
        Err(e) => e,
    };

    let message = error.to_string();
    let failed_result = |key: String, bytes: u64| UploadResult {
        identifier: group.identifier.clone(),
        key,
        status: UploadStatus::Failed(message.clone()),
        bytes,
        md5: None,
        elapsed_ms: 0,
        retries: 0,
    };
    let reported = reported.lock().map(|k| k.clone()).unwrap_or_default();
    let failed: Vec<UploadResult> = match item_files_and_keys(&group.files, &item_opts) {
        Ok(files) => files
            .into_iter()
            .filter(|(_, key)| !reported.contains(key))
            .filter(|(_, key)| {
                skip_set.is_none_or(|skip| !skip.contains(&(group.identifier.clone(), key.clone())))
            })
            .map(|(file, key)| {
                let bytes = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
                failed_result(key, bytes)
            })
            .collect(),
        // The files could not be listed (they were when the batch was
        // validated): one result for the item, as before.
        Err(e) => {
            tracing::warn!(
                identifier = group.identifier,
                "could not list the files of the failed item: {e}"
            );
            vec![failed_result(String::new(), 0)]
        }
    };
    if let Some(cb) = &on_result {
        for r in failed.iter().filter(|r| !r.key.is_empty()) {
            cb(r);
        }
    }
    GroupOutcome::Failed(error, failed)
}

/// Group spreadsheet records by identifier, extracting file paths and metadata.
pub fn group_records(records: Vec<SpreadsheetRecord>) -> Result<Vec<ItemGroup>> {
    group_rows(records.into_iter().map(|record| (None, record)))
}

/// [`group_records`] for records read with their rows
/// ([`crate::spreadsheet::read_spreadsheet_rows`]): each group keeps the
/// row of its first record, so a refusal can point at it.
pub fn group_records_with_rows(
    records: Vec<crate::spreadsheet::NumberedRecord>,
) -> Result<Vec<ItemGroup>> {
    group_rows(records.into_iter().map(|(row, record)| (Some(row), record)))
}

fn group_rows(
    records: impl Iterator<Item = (Option<usize>, SpreadsheetRecord)>,
) -> Result<Vec<ItemGroup>> {
    // Use BTreeMap for deterministic ordering by identifier
    let mut map: BTreeMap<String, ItemGroup> = BTreeMap::new();

    for (row, (identifier, mut fields)) in records {
        let file_path = fields.remove("file").ok_or_else(|| {
            IaError::Config(format!(
                "record for identifier '{identifier}' is missing required 'file' field"
            ))
        })?;

        // The template's REMOTE_NAME column names the file on IA; it is
        // never item metadata. The spreadsheet readers lowercase column
        // names, and records built by a library caller may not, so the
        // match ignores case (#98).
        let mut remote_columns: Vec<String> = fields
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(REMOTE_NAME_COLUMN))
            .cloned()
            .collect();
        remote_columns.sort();
        let remote_name = remote_columns
            .iter()
            .filter_map(|k| fields.remove(k))
            .filter(|v| !v.is_empty())
            .last();

        let metadata = row_metadata(fields);

        let group = map.entry(identifier.clone()).or_insert_with(|| ItemGroup {
            identifier,
            metadata: Vec::new(),
            files: Vec::new(),
            remote_names: Vec::new(),
            first_row: row,
        });

        // Use metadata from the first record for this identifier
        if group.metadata.is_empty() {
            group.metadata = metadata;
        }

        group.files.push(PathBuf::from(file_path));
        group.remote_names.push(remote_name);
    }

    Ok(map.into_values().collect())
}

/// Turn one row's metadata columns into `(field, value)` pairs.
///
/// Per field, a bare column (`subject`) is the field's list, and the
/// indexed columns (`subject[N]`) are placed in it with `fill_positions`,
/// the slot rule `ia-cli metadata` gives repeated `-m` arguments (#65), so the
/// same syntax means the same thing in both places: position N is
/// overwritten, or the value appended when N is past the end, in index
/// order. `subject=a` with `subject[1]=b` gives `[a, b]`; `subject=a` with
/// `subject[0]=x` gives `[x]`. The readers do not keep column order, so the
/// columns are taken in column-name order, and of two columns for one
/// position the later in that order wins (`subject[0]` over
/// `subject[00]`). Every cell is a literal value. Fields come out in name
/// order. The header encoder numbers repeated keys in list order, so the
/// values become `x-archive-meta00-subject`, `x-archive-meta01-subject`,
/// ... (#97).
///
/// An empty value is no value, as the readers treat a blank cell: it
/// neither sends an empty header nor replaces a `-m` value.
pub(crate) fn row_metadata(fields: HashMap<String, String>) -> Vec<(String, String)> {
    let mut columns: Vec<(String, String)> =
        fields.into_iter().filter(|(_, v)| !v.is_empty()).collect();
    columns.sort();

    let mut by_field: BTreeMap<String, FieldColumns> = BTreeMap::new();
    for (column, value) in columns {
        match parse_indexed_key(&column) {
            Some((field, idx)) => by_field
                .entry(field)
                .or_default()
                .indexed
                .push((idx, Some(value))),
            None => by_field.entry(column).or_default().bare = Some(value),
        }
    }

    by_field
        .into_iter()
        .flat_map(|(field, columns)| {
            let mut list: Vec<Option<String>> = columns.bare.into_iter().map(Some).collect();
            fill_positions(&mut list, columns.indexed);
            list.into_iter()
                .flatten()
                .map(move |value| (field.clone(), value))
        })
        .collect()
}

/// One field's columns in a row, for [`row_metadata`].
#[derive(Debug, Default)]
struct FieldColumns {
    /// The bare column's value (`subject`).
    bare: Option<String>,
    /// The indexed columns (`subject[N]`) as `(N, value)`, in column-name
    /// order.
    indexed: Vec<(usize, Option<String>)>,
}

/// Compute every group's remote keys as the upload will, with `base`
/// merged in by [`ItemGroup::item_opts`], and report every refusal
/// together: a remote name outside the item (`../x`), two files given one
/// key, a remote name for a directory (#98). Makes no request. Call it
/// after [`validate_groups`]; [`upload_batch`] does.
///
/// # Errors
///
/// Returns `IaError::Config` listing each refused item.
pub fn check_keys(groups: &[ItemGroup], base: &UploadOpts) -> Result<()> {
    let errors: Vec<String> = groups
        .iter()
        .filter_map(|group| {
            item_keys(&group.files, &group.item_opts(base))
                .err()
                .map(|e| format!("{}: {e}", group.identifier))
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(IaError::Config(format!(
            "batch validation failed:\n  {}",
            errors.join("\n  ")
        )))
    }
}

/// Every check a batch gets before its first upload: the checks of
/// [`validate_groups`] other than its metadata check, [`check_keys`], and
/// [`check_item_metadata`], which judges each item on its rows merged with
/// `base`, as the upload sends them. Run by [`upload_groups`]; a dry run calls it to report what the
/// upload would refuse.
///
/// # Errors
///
/// `IaError::Config` listing each refused item, from the first check that
/// refuses any.
pub async fn validate_batch(
    client: &IaClient,
    groups: &[ItemGroup],
    base: &UploadOpts,
) -> Result<()> {
    check_groups(groups, false)?;
    check_keys(groups, base)?;
    check_item_metadata(client, groups, base).await
}

/// The item metadata the upload sends for `group`: its rows merged with
/// `base` ([`ItemGroup::item_opts`]), with `collection` replaced by
/// `test_collection` under `--test-item`, as `upload_item` does.
fn sent_metadata(group: &ItemGroup, base: &UploadOpts) -> Vec<(String, String)> {
    let mut metadata = group.item_opts(base).metadata;
    if base.test_item {
        metadata.retain(|(k, _)| k != "collection");
        metadata.push(("collection".into(), "test_collection".into()));
    }
    metadata
}

/// Check that the collections the upload would send exist, as each
/// item's upload does before its first file: the collections of every
/// item's rows merged with `base`'s `-m` values ([`ItemGroup::item_opts`]),
/// and `test_collection` under `--test-item`. Each distinct collection is
/// asked about once. Nothing is checked with `--no-collection-check`. A
/// dry run calls it, so that it refuses what the upload would refuse
/// (#259).
///
/// # Errors
///
/// `IaError::CollectionNotFound` naming each collection that does not
/// exist, as the upload reports it.
pub async fn check_batch_collections(
    client: &IaClient,
    groups: &[ItemGroup],
    base: &UploadOpts,
) -> Result<()> {
    if base.no_collection_check {
        return Ok(());
    }
    let sent: Vec<Vec<(String, String)>> = groups.iter().map(|g| sent_metadata(g, base)).collect();
    let mut collections: Vec<&str> = Vec::new();
    for (k, v) in sent.iter().flatten() {
        if k == "collection" && !collections.contains(&v.as_str()) {
            collections.push(v.as_str());
        }
    }
    if collections.is_empty() {
        return Ok(());
    }
    crate::upload::validate::check_collections(client, &collections).await
}

/// Judge each item on the metadata the upload sends it with: its rows
/// merged with `base`'s `-m` values ([`ItemGroup::item_opts`]), and
/// `--test-item`'s collection. An item sent with any metadata must have
/// `mediatype` and `collection`, whatever its rows alone give. An item sent
/// with none is refused when it does not exist on archive.org (#252).
///
/// The upload of an item with no metadata would create the item with no mediatype, collection or
/// title: `x-archive-auto-make-bucket` creates an item from whatever
/// metadata the request carries, and the required-metadata check applies
/// only to metadata that is given. Adding files to an item that exists
/// needs no metadata, so such an item is asked about with one
/// `GET /metadata/<identifier>`; an item with any metadata costs no
/// request. An item whose existence cannot be learned is refused too,
/// since the upload would create it bare if it does not exist. The check
/// applies with `--no-collection-check` and `--test-item` as well: neither
/// gives the item a mediatype.
///
/// # Errors
///
/// `IaError::Config` listing each refused item, with its first spreadsheet
/// row when the groups were made by [`group_records_with_rows`].
pub async fn check_item_metadata(
    client: &IaClient,
    groups: &[ItemGroup],
    base: &UploadOpts,
) -> Result<()> {
    let mut errors = Vec::new();
    for group in groups {
        let sent = sent_metadata(group, base);
        let (name, first_row) = match group.first_row {
            Some(row) => (
                format!("{} (row {row})", group.identifier),
                format!("row {row}"),
            ),
            None => (group.identifier.clone(), "its first row".to_string()),
        };
        if !sent.is_empty() {
            if let Err(e) = crate::upload::validate::validate_required_metadata(&sent) {
                errors.push(format!("{name}: {e}"));
            }
            continue;
        }
        match client.item_exists(&group.identifier).await {
            Ok(true) => {}
            Ok(false) => errors.push(format!(
                "{name}: the item does not exist on archive.org and its rows give no \
                 metadata; fill in mediatype and collection on {first_row}"
            )),
            Err(e) => errors.push(format!(
                "{name}: its rows give no metadata, which is allowed only for an item that \
                 already exists, and whether it exists could not be checked: {e}"
            )),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(IaError::Config(format!(
            "batch validation failed:\n  {}",
            errors.join("\n  ")
        )))
    }
}

/// Validate all item groups upfront before uploading.
///
/// Checks identifiers, file existence/type, remote names, and that an
/// item whose rows give metadata gives `mediatype` and `collection`.
/// Collects all errors and reports them together. [`validate_batch`] judges
/// the metadata on the rows merged with the command line's values instead.
pub fn validate_groups(groups: &[ItemGroup]) -> Result<()> {
    check_groups(groups, true)
}

/// [`validate_groups`], with its check of the rows' metadata only when
/// `row_metadata` is set.
fn check_groups(groups: &[ItemGroup], row_metadata: bool) -> Result<()> {
    let mut errors: Vec<String> = Vec::new();

    for group in groups {
        if let Err(e) = validate_identifier(&group.identifier) {
            errors.push(e.to_string());
        }

        // Validate required metadata per group
        if row_metadata && !group.metadata.is_empty() {
            if let Err(e) = crate::upload::validate::validate_required_metadata(&group.metadata) {
                errors.push(format!("{}: {e}", group.identifier));
            }
        }

        // One file on two rows must not be given two different names. Paths
        // are compared after the lexical normalization compute_keys uses,
        // so `a.txt` and `./a.txt` are one file.
        let mut name_of: HashMap<PathBuf, Option<&str>> = HashMap::new();
        for (file, name) in group.files.iter().zip(&group.remote_names) {
            let name = name.as_deref();
            let local = normalize(file);
            match name_of.get(&local) {
                Some(other) if *other != name => errors.push(format!(
                    "{}: {} is on two rows with different {REMOTE_NAME_COLUMN} values",
                    group.identifier,
                    file.display(),
                )),
                Some(_) => {}
                None => {
                    name_of.insert(local, name);
                }
            }
        }

        for (file, remote_name) in group.files.iter().zip(&group.remote_names) {
            if let Err(e) = validate_file(file) {
                errors.push(format!("{}: {e}", file.display()));
            }
            // A directory row expands to its files, which a single remote
            // name cannot name.
            if remote_name.is_some() && file.is_dir() {
                errors.push(format!(
                    "{}: {REMOTE_NAME_COLUMN} cannot name a directory",
                    file.display()
                ));
            }
        }
    }

    if !errors.is_empty() {
        return Err(IaError::Config(format!(
            "batch validation failed:\n  {}",
            errors.join("\n  ")
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    // -- group_records tests --

    fn record(id: &str, file: &str, extra: &[(&str, &str)]) -> SpreadsheetRecord {
        let mut fields = HashMap::new();
        fields.insert("file".into(), file.into());
        for (k, v) in extra {
            fields.insert((*k).into(), (*v).into());
        }
        (id.into(), fields)
    }

    #[test]
    fn group_records_single_item() {
        let records = vec![record("item-1", "/tmp/a.txt", &[("mediatype", "texts")])];
        let groups = group_records(records).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].identifier, "item-1");
        assert_eq!(groups[0].files, vec![PathBuf::from("/tmp/a.txt")]);
    }

    #[test]
    fn group_records_multiple_files_same_id() {
        let records = vec![
            record("item-1", "/tmp/a.txt", &[("mediatype", "texts")]),
            record("item-1", "/tmp/b.txt", &[("mediatype", "texts")]),
        ];
        let groups = group_records(records).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 2);
    }

    #[test]
    fn group_records_uses_first_metadata() {
        let records = vec![
            record("item-1", "/tmp/a.txt", &[("title", "First")]),
            record("item-1", "/tmp/b.txt", &[("title", "Second")]),
        ];
        let groups = group_records(records).unwrap();
        let title = groups[0]
            .metadata
            .iter()
            .find(|(k, _)| k == "title")
            .map(|(_, v)| v.as_str());
        assert_eq!(title, Some("First"));
    }

    #[test]
    fn group_records_applies_the_set_rule_of_issue_65() {
        let records = vec![record(
            "item-1",
            "/tmp/a.txt",
            &[
                ("subject[10]", "ten"),
                ("subject[00]", "zero-b"),
                ("subject", "bare"),
                ("subject[2]", "two"),
                ("subject[0]", "zero-a"),
                ("title", "T"),
            ],
        )];
        let groups = group_records(records).unwrap();
        let values: Vec<(&str, &str)> = groups[0]
            .metadata
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            values,
            // The bare value is the list [bare]. Position 0 is overwritten,
            // by "subject[00]" and then "subject[0]" (column-name order, the
            // later wins); 2 and 10 are past the end and appended in index
            // order.
            vec![
                ("subject", "zero-a"),
                ("subject", "two"),
                ("subject", "ten"),
                ("title", "T"),
            ]
        );
    }

    #[test]
    fn item_opts_replaces_named_fields_and_keeps_the_rest() {
        let group = ItemGroup {
            identifier: "item-1".into(),
            metadata: vec![
                ("subject".into(), "alpha".into()),
                ("subject".into(), "beta".into()),
            ],
            files: vec![PathBuf::from("/tmp/a.txt")],
            remote_names: vec![None],
            first_row: None,
        };
        let base = UploadOpts {
            metadata: vec![
                ("subject".into(), "cli".into()),
                ("creator".into(), "C".into()),
            ],
            ..Default::default()
        };
        let opts = group.item_opts(&base);
        assert_eq!(
            opts.metadata,
            vec![
                ("creator".to_string(), "C".to_string()),
                ("subject".to_string(), "alpha".to_string()),
                ("subject".to_string(), "beta".to_string()),
            ]
        );
    }

    #[test]
    fn group_records_takes_the_remote_name_column_in_any_case_out_of_metadata() {
        let records = vec![
            record("item-1", "/tmp/a.txt", &[("remote_name", "lower.txt")]),
            record("item-2", "/tmp/b.txt", &[("REMOTE_NAME", "upper.txt")]),
            record("item-3", "/tmp/c.txt", &[("title", "T")]),
        ];
        let groups = group_records(records).unwrap();
        let names: Vec<Option<&str>> = groups
            .iter()
            .map(|g| g.remote_names[0].as_deref())
            .collect();
        assert_eq!(names, vec![Some("lower.txt"), Some("upper.txt"), None]);
        for group in &groups {
            assert!(
                !group
                    .metadata
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("remote_name")),
                "{:?}",
                group.metadata
            );
        }
    }

    #[test]
    fn an_empty_value_does_not_replace_the_command_line_value() {
        let records = vec![record(
            "item-1",
            "/tmp/a.txt",
            &[("collection", ""), ("subject[0]", ""), ("title", "T")],
        )];
        let groups = group_records(records).unwrap();
        assert_eq!(
            groups[0].metadata,
            vec![("title".to_string(), "T".to_string())]
        );
        let base = UploadOpts {
            metadata: vec![("collection".into(), "cli-coll".into())],
            ..Default::default()
        };
        assert_eq!(
            groups[0].item_opts(&base).metadata,
            vec![
                ("collection".to_string(), "cli-coll".to_string()),
                ("title".to_string(), "T".to_string()),
            ]
        );
    }

    #[test]
    fn item_opts_takes_the_remote_names_from_the_rows_only() {
        let records = vec![
            record("item-1", "/tmp/a.txt", &[("remote_name", "one.txt")]),
            record("item-1", "/tmp/b.txt", &[("remote_name", "two.txt")]),
            record("item-1", "/tmp/c.txt", &[]),
            record("item-2", "/tmp/d.txt", &[]),
        ];
        let groups = group_records(records).unwrap();
        let base = UploadOpts {
            remote_name: Some("from-caller.txt".into()),
            remote_names: HashMap::from([(PathBuf::from("/tmp/d.txt"), "caller.txt".into())]),
            ..Default::default()
        };
        let opts = groups[0].item_opts(&base);
        assert_eq!(opts.remote_name, None);
        assert_eq!(
            opts.remote_names,
            HashMap::from([
                (PathBuf::from("/tmp/a.txt"), "one.txt".to_string()),
                (PathBuf::from("/tmp/b.txt"), "two.txt".to_string()),
            ])
        );
        let opts = groups[1].item_opts(&base);
        assert_eq!(opts.remote_name, None);
        assert!(opts.remote_names.is_empty());
    }

    #[test]
    fn validate_groups_refuses_one_file_given_two_remote_names() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let path = file.to_str().unwrap();
        let records = vec![
            record("item-1", path, &[("remote_name", "one.txt")]),
            record("item-1", path, &[("remote_name", "two.txt")]),
        ];
        let groups = group_records(records).unwrap();
        let err = validate_groups(&groups).unwrap_err().to_string();
        assert!(err.contains("different REMOTE_NAME values"), "{err}");
    }

    #[test]
    fn validate_groups_refuses_two_names_for_one_file_written_two_ways() {
        // `a.txt` and `./a.txt` are one file, as compute_keys sees them.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let plain = format!("{}/a.txt", dir.path().display());
        let dotted = format!("{}/./a.txt", dir.path().display());
        let records = vec![
            record("item-1", &plain, &[("remote_name", "one.txt")]),
            record("item-1", &dotted, &[("remote_name", "two.txt")]),
        ];
        let groups = group_records(records).unwrap();
        let err = validate_groups(&groups).unwrap_err().to_string();
        assert!(err.contains("different REMOTE_NAME values"), "{err}");
    }

    #[test]
    fn validate_groups_refuses_a_remote_name_for_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("scans");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("a.jpg"), "a").unwrap();
        std::fs::write(sub.join("b.jpg"), "b").unwrap();
        let records = vec![record(
            "item-1",
            sub.to_str().unwrap(),
            &[
                ("mediatype", "texts"),
                ("collection", "test_collection"),
                ("remote_name", "renamed"),
            ],
        )];
        let groups = group_records(records).unwrap();
        let err = validate_groups(&groups).unwrap_err().to_string();
        assert!(err.contains("cannot name a directory"), "{err}");
    }

    #[test]
    fn group_records_missing_file_field() {
        let mut fields = HashMap::new();
        fields.insert("mediatype".into(), "texts".into());
        let records = vec![("item-1".into(), fields)];
        let err = group_records(records).unwrap_err();
        assert!(matches!(err, IaError::Config(_)));
        assert!(err.to_string().contains("missing required 'file' field"));
    }

    #[test]
    fn group_records_removes_file_from_metadata() {
        let records = vec![record("item-1", "/tmp/a.txt", &[("mediatype", "texts")])];
        let groups = group_records(records).unwrap();
        assert!(!groups[0].metadata.iter().any(|(k, _)| k == "file"));
    }

    #[test]
    fn group_records_deterministic_order() {
        let records = vec![
            record("zzz", "/tmp/z.txt", &[]),
            record("aaa", "/tmp/a.txt", &[]),
        ];
        let groups = group_records(records).unwrap();
        assert_eq!(groups[0].identifier, "aaa");
        assert_eq!(groups[1].identifier, "zzz");
    }

    #[test]
    fn validate_groups_checks_required_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.txt");
        std::fs::write(&file, "content").unwrap();

        let groups = vec![ItemGroup {
            identifier: "test-item".into(),
            metadata: vec![("title".into(), "My Item".into())], // missing mediatype + collection
            files: vec![file],
            remote_names: vec![None],
            first_row: None,
        }];
        let err = validate_groups(&groups).unwrap_err();
        assert!(err.to_string().contains("mediatype"));
    }

    #[test]
    fn validate_groups_passes_with_valid_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.txt");
        std::fs::write(&file, "content").unwrap();

        let groups = vec![ItemGroup {
            identifier: "test-item".into(),
            metadata: vec![
                ("mediatype".into(), "texts".into()),
                ("collection".into(), "test_collection".into()),
            ],
            files: vec![file],
            remote_names: vec![None],
            first_row: None,
        }];
        validate_groups(&groups).unwrap();
    }

    #[test]
    fn validate_groups_skips_empty_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.txt");
        std::fs::write(&file, "content").unwrap();

        // No metadata — should pass (no validation triggered)
        let groups = vec![ItemGroup {
            identifier: "test-item".into(),
            metadata: vec![],
            files: vec![file],
            remote_names: vec![None],
            first_row: None,
        }];
        validate_groups(&groups).unwrap();
    }
}
