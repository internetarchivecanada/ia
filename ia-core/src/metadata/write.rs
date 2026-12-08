use crate::client::IaClient;
use crate::error::{IaError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// How to apply metadata changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataOp {
    /// Set field to value (replace if exists, add if new).
    /// To delete a field, set its value to "REMOVE_TAG".
    ///
    /// A field named more than once in one change list becomes a list of
    /// every value; `field[N]` overwrites position N of the field's current
    /// list (see [`prepare_metadata`]). Emptying `collection` is refused.
    Set,
    /// Append string to existing string field (space-separated).
    /// Errors if target field is a list.
    Append,
    /// Append value to a list field.
    /// Converts scalar to list if needed.
    AppendList,
    /// Insert value at a specific index in a list field.
    /// Deduplicates: removes existing occurrence before inserting.
    Insert(usize),
    /// Remove a specific value from a field.
    /// Deletes the field entirely if removing the last value.
    Remove,
}

/// A single operation group: changes to apply and which operation to use.
#[derive(Debug, Clone, PartialEq)]
pub struct ChangeGroup {
    /// Field:value pairs to apply
    pub changes: Vec<(String, serde_json::Value)>,
    /// The operation type (Set, Append, AppendList, Insert, Remove)
    pub op: MetadataOp,
}

/// Response from the IA metadata write API.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ModifyResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The REMOVE_TAG sentinel value. Setting a field to this string
/// signals that the field should be deleted entirely; at a list position
/// (`field[N]`) it deletes that element. Deleting the last `collection`
/// value is refused.
pub const REMOVE_TAG: &str = "REMOVE_TAG";

/// Fields that cannot be modified by users.
pub const IMMUTABLE_FIELDS: &[&str] = &["identifier", "addeddate", "publicdate", "uploader"];

/// Fields that only IA admins can modify (warn but don't block).
pub const ADMIN_ONLY_FIELDS: &[&str] = &["mediatype"];

/// Parse a "key:value" string into (key, value).
/// The first colon is the separator — value may contain additional colons.
pub fn parse_key_value(s: &str) -> Result<(String, String)> {
    let Some(pos) = s.find(':') else {
        return Err(IaError::Config(format!(
            "invalid key:value format (missing colon): {s:?}"
        )));
    };
    let key = s[..pos].to_string();
    let value = s[pos + 1..].to_string();
    Ok((key, value))
}

/// Apply metadata changes to a copy of the source metadata.
///
/// This is the core preparation step: take the current metadata state,
/// apply the desired changes according to the operation mode, and return
/// the modified copy. The caller then diffs source vs destination to
/// compute the JSON Patch.
///
/// `Set` is applied to the whole change list at once: a field named once is
/// written exactly as given; a field named more than once becomes one list
/// of every value, each kept once; and `field[N]` overwrites position `N`
/// of the field's current list. The other operations are applied one
/// `(key, value)` pair at a time, in order, each against the running result.
pub fn prepare_metadata(
    source: &serde_json::Value,
    changes: &[(String, serde_json::Value)],
    op: &MetadataOp,
    identifier: &str,
) -> Result<serde_json::Value> {
    let mut dest = source.clone();
    let obj = dest
        .as_object_mut()
        .ok_or_else(|| IaError::Config("metadata must be a JSON object".into()))?;

    match op {
        MetadataOp::Set => apply_set(obj, changes, identifier)?,
        MetadataOp::Append => {
            for (key, value) in changes {
                apply_append(obj, key, value)?;
            }
        }
        MetadataOp::AppendList => {
            for (key, value) in changes {
                apply_append_list(obj, key, value);
            }
        }
        MetadataOp::Insert(index) => {
            for (key, value) in changes {
                apply_insert(obj, key, value, *index);
            }
        }
        MetadataOp::Remove => {
            for (key, value) in changes {
                apply_remove(obj, key, value, identifier)?;
            }
        }
    }

    Ok(dest)
}

/// Apply a batch of `Set` changes.
///
/// The whole list is handled together so that a field named more than once
/// ends up with every value, the way the Python client's CLI builds a list
/// from repeated `-m field:value` arguments (#65). Two passes:
///
/// 1. Bare keys, grouped in order of first appearance. A key named once is
///    written exactly as given (a scalar, or a caller's array as is;
///    `REMOVE_TAG` deletes the field). A key named more than once becomes
///    one list: array values contribute their elements, each value is kept
///    once, `REMOVE_TAG` entries are dropped, and a single survivor is
///    written as a scalar. A group with nothing left deletes the field.
/// 2. Indexed keys (`field[N]`), applied per field in index order (a
///    position named twice takes its later value). The field's current list
///    is the starting point (an array as is, a scalar wrapped, a missing
///    field empty). A position inside the list is overwritten, or marked for
///    deletion on `REMOVE_TAG`; a position past the end appends, so the list
///    is never padded and no index can allocate or overflow. Marked slots
///    are dropped at the end, and a list left empty deletes the field.
///
/// Pass 1 feeds pass 2, so `collection:a` then `collection[1]:b` gives
/// `["a", "b"]`. (The Python client seeds its indexed pass from the item's
/// current list and discards the bare value; this is a deliberate
/// difference, since the bare value was given and should not vanish.)
///
/// Deleting the last `collection` value is refused, as `Remove` refuses it:
/// if the item had a collection before this batch and would have none after
/// it, the whole batch errors. An item that had no `collection` field (a
/// file-level target, for instance) is not affected.
///
/// Pass 2's slot rule is [`fill_positions`], which the spreadsheet upload
/// path shares (#97).
fn apply_set(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    changes: &[(String, serde_json::Value)],
    identifier: &str,
) -> Result<()> {
    let remove_tag = serde_json::Value::String(REMOVE_TAG.to_string());
    let had_collection = obj
        .get("collection")
        .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()));

    // Pass 1: bare keys. Collect every value given for a key, in order.
    let mut grouped: Vec<(String, Vec<&serde_json::Value>)> = Vec::new();
    for (key, value) in changes {
        if parse_indexed_key(key).is_some() {
            continue;
        }
        match grouped.iter_mut().find(|(k, _)| k == key) {
            Some((_, values)) => values.push(value),
            None => grouped.push((key.clone(), vec![value])),
        }
    }
    for (key, values) in grouped {
        let merged = if let [single] = values.as_slice() {
            // Named once: the value is written exactly as given, so a library
            // caller's array (duplicates and all) survives untouched.
            (**single).clone()
        } else {
            // Named more than once: the values become one list, each kept
            // once, with REMOVE_TAG entries dropped.
            let mut kept: Vec<serde_json::Value> = Vec::new();
            for value in values {
                let items: Vec<&serde_json::Value> = match value {
                    serde_json::Value::Array(items) => items.iter().collect(),
                    other => vec![other],
                };
                for item in items {
                    if *item != remove_tag && !kept.contains(item) {
                        kept.push(item.clone());
                    }
                }
            }
            match kept.len() {
                0 => remove_tag.clone(),
                1 => kept.swap_remove(0),
                _ => serde_json::Value::Array(kept),
            }
        };
        if merged == remove_tag {
            obj.remove(&key);
        } else {
            obj.insert(key, merged);
        }
    }

    // Pass 2: indexed keys, grouped per field in order of first appearance.
    let mut indexed: Vec<(String, Vec<(usize, &serde_json::Value)>)> = Vec::new();
    for (key, value) in changes {
        let Some((field, idx)) = parse_indexed_key(key) else {
            continue;
        };
        match indexed.iter_mut().find(|(f, _)| *f == field) {
            Some((_, positions)) => positions.push((idx, value)),
            None => indexed.push((field, vec![(idx, value)])),
        }
    }
    for (field, positions) in indexed {
        // A null slot, existing or marked by REMOVE_TAG, is dropped at the end.
        let as_slot = |v: serde_json::Value| (!v.is_null()).then_some(v);
        let mut list: Vec<Option<serde_json::Value>> = match obj.remove(&field) {
            Some(serde_json::Value::Array(items)) => items.into_iter().map(as_slot).collect(),
            Some(serde_json::Value::Null) | None => Vec::new(),
            Some(scalar) => vec![Some(scalar)],
        };
        let positions = positions
            .into_iter()
            .map(|(idx, value)| {
                let value = if *value == remove_tag {
                    None
                } else {
                    as_slot(value.clone())
                };
                (idx, value)
            })
            .collect();
        fill_positions(&mut list, positions);
        let kept: Vec<serde_json::Value> = list.into_iter().flatten().collect();
        if !kept.is_empty() {
            obj.insert(field, serde_json::Value::Array(kept));
        }
    }

    if had_collection
        && obj
            .get("collection")
            .is_none_or(|v| v.is_null() || v.as_array().is_some_and(|a| a.is_empty()))
    {
        return Err(last_collection_error(identifier));
    }

    Ok(())
}

/// Place indexed values in a field's list: the slot rule of #65.
///
/// `positions` are applied in index order, and the sort is stable, so a
/// position named twice takes its later value. A position inside the list
/// overwrites that slot; a position past the end appends, so the list is
/// never padded and no index can allocate or overflow. A `None` value
/// empties a slot inside the list and is never appended. What an empty
/// slot means is the caller's: `apply_set` drops them.
///
/// `apply_set` (`ia-cli metadata`) and the spreadsheet upload path
/// (`upload::batch`) both use this, so the same `field[N]` syntax means
/// the same thing in both (#97).
pub(crate) fn fill_positions<T>(list: &mut Vec<Option<T>>, mut positions: Vec<(usize, Option<T>)>) {
    positions.sort_by_key(|(idx, _)| *idx);
    for (idx, value) in positions {
        match list.get_mut(idx) {
            Some(slot) => *slot = value,
            None => {
                if value.is_some() {
                    list.push(value);
                }
            }
        }
    }
}

fn last_collection_error(identifier: &str) -> IaError {
    IaError::MetadataWrite {
        identifier: identifier.to_string(),
        message: "cannot remove last collection".into(),
    }
}

/// Append a string to a string field (space-separated). Errors on a list.
fn apply_append(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &serde_json::Value,
) -> Result<()> {
    let current = obj.get(key);
    match current {
        Some(serde_json::Value::Array(_)) => {
            return Err(IaError::Config(format!(
                "cannot append to list field {key:?} — use --append-list instead"
            )));
        }
        Some(serde_json::Value::String(existing)) => {
            let new_val = format!(
                "{} {}",
                existing,
                value.as_str().unwrap_or(&value.to_string())
            );
            obj.insert(key.to_string(), serde_json::Value::String(new_val));
        }
        Some(_) | None => {
            obj.insert(key.to_string(), value.clone());
        }
    }
    Ok(())
}

/// Append a value to a list field, converting a scalar to a list first.
fn apply_append_list(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &serde_json::Value,
) {
    let current = obj.get(key).cloned();
    match current {
        Some(serde_json::Value::Array(mut arr)) => {
            arr.push(value.clone());
            obj.insert(key.to_string(), serde_json::Value::Array(arr));
        }
        Some(serde_json::Value::String(s)) => {
            obj.insert(
                key.to_string(),
                serde_json::Value::Array(vec![serde_json::Value::String(s), value.clone()]),
            );
        }
        _ => {
            obj.insert(
                key.to_string(),
                serde_json::Value::Array(vec![value.clone()]),
            );
        }
    }
}

/// Insert a value at `index` of a list field, dropping an existing copy first.
fn apply_insert(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &serde_json::Value,
    index: usize,
) {
    let current = obj.get(key).cloned();
    let mut arr = match current {
        Some(serde_json::Value::Array(a)) => a,
        Some(serde_json::Value::String(s)) => {
            vec![serde_json::Value::String(s)]
        }
        _ => vec![],
    };
    // Deduplicate: remove existing occurrence
    arr.retain(|v| v != value);
    // Insert at index (clamped to bounds)
    let idx = index.min(arr.len());
    arr.insert(idx, value.clone());
    obj.insert(key.to_string(), serde_json::Value::Array(arr));
}

/// Remove one value from a field; the field goes when its last value does.
fn apply_remove(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &serde_json::Value,
    identifier: &str,
) -> Result<()> {
    let current = obj.get(key).cloned();
    match current {
        Some(serde_json::Value::Array(arr)) => {
            let filtered: Vec<serde_json::Value> = arr.into_iter().filter(|v| v != value).collect();
            if filtered.is_empty() {
                if key == "collection" {
                    return Err(last_collection_error(identifier));
                }
                obj.remove(key);
            } else {
                obj.insert(key.to_string(), serde_json::Value::Array(filtered));
            }
        }
        Some(serde_json::Value::String(s)) => {
            let value_str = value.as_str().unwrap_or("");
            // Handle semicolon-delimited subjects
            if key == "subject" && s.contains(';') && s.trim() != value_str.trim() {
                let target = value_str.trim();
                let before = s.split(';').count();
                let parts: Vec<&str> = s.split(';').filter(|p| p.trim() != target).collect();
                if target.is_empty() || parts.len() == before {
                    // Nothing to remove (empty or non-string value, no match).
                } else if parts.iter().all(|p| p.trim().is_empty()) {
                    obj.remove(key);
                } else {
                    // Keep each part's own spacing; drop empty parts so no
                    // stray separator is left, then trim the outer ends.
                    let joined = parts
                        .into_iter()
                        .filter(|p| !p.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join(";");
                    obj.insert(
                        key.to_string(),
                        serde_json::Value::String(joined.trim().to_string()),
                    );
                }
            } else if s == value_str || (key == "subject" && s.trim() == value_str.trim()) {
                if key == "collection" {
                    return Err(last_collection_error(identifier));
                }
                obj.remove(key);
            }
            // If no match, leave unchanged (no-op)
        }
        _ => {
            // Field doesn't exist — nothing to remove
        }
    }
    Ok(())
}

/// Compute a JSON Patch (RFC 6902) from desired metadata changes.
///
/// Convenience wrapper around [`compute_compound_patch`] for single-op use.
/// Returns the patch as a Vec of serde_json::Value operations.
pub fn compute_patch(
    source: &serde_json::Value,
    changes: &[(String, serde_json::Value)],
    op: &MetadataOp,
    expect: Option<&HashMap<String, serde_json::Value>>,
    identifier: &str,
) -> Result<Vec<serde_json::Value>> {
    let group = ChangeGroup {
        changes: changes.to_vec(),
        op: op.clone(),
    };
    compute_compound_patch(source, &[group], expect, identifier)
}

/// Compute a single JSON Patch from multiple chained operation groups.
///
/// Chains `prepare_metadata` calls sequentially:
///   source → group1 → intermediate1 → group2 → ... → final
/// Then diffs source vs final ONCE to produce one combined patch.
/// Prepends `test` operations from `expect` for optimistic concurrency.
pub fn compute_compound_patch(
    source: &serde_json::Value,
    groups: &[ChangeGroup],
    expect: Option<&HashMap<String, serde_json::Value>>,
    identifier: &str,
) -> Result<Vec<serde_json::Value>> {
    if groups.is_empty() {
        return Ok(vec![]);
    }

    // Chain prepare_metadata calls: each group's output is the next group's input
    let mut current = source.clone();
    for group in groups {
        current = prepare_metadata(&current, &group.changes, &group.op, identifier)?;
    }

    // Diff original source vs final destination
    let patch = json_patch::diff(source, &current);
    let patch_value = serde_json::to_value(&patch)
        .map_err(|e| IaError::Config(format!("failed to serialize patch: {e}")))?;
    let mut ops: Vec<serde_json::Value> = match patch_value {
        serde_json::Value::Array(arr) => arr,
        _ => vec![],
    };

    // Prepend test operations from --expect
    if let Some(expect_map) = expect {
        let mut test_ops = Vec::new();
        for (key, value) in expect_map {
            if let Some((field, idx)) = parse_indexed_key(key) {
                test_ops.push(serde_json::json!({
                    "op": "test",
                    "path": format!("/{field}/{idx}"),
                    "value": value,
                }));
            } else {
                test_ops.push(serde_json::json!({
                    "op": "test",
                    "path": format!("/{key}"),
                    "value": value,
                }));
            }
        }
        test_ops.append(&mut ops);
        ops = test_ops;
    }

    Ok(ops)
}

/// Request parameters for metadata modification.
#[derive(Debug, Clone)]
pub struct ModifyRequest {
    /// Item identifier on archive.org
    pub identifier: String,
    /// List of (field_name, value) pairs to apply
    pub changes: Vec<(String, serde_json::Value)>,
    /// How to apply the changes (Set, Append, AppendList, Insert, Remove)
    pub op: MetadataOp,
    /// Target: "metadata" (default) or "files/filename"
    pub target: String,
    /// Optimistic concurrency checks: field -> expected value
    pub expect: Option<HashMap<String, serde_json::Value>>,
    /// Task priority (default 0 for single, -5 for batch)
    pub priority: Option<i32>,
    /// Whether to send X-Accept-Reduced-Priority header
    pub reduced_priority: bool,
}

/// Request parameters for compound metadata modification.
#[derive(Debug, Clone)]
pub struct CompoundModifyRequest {
    /// Item identifier on archive.org
    pub identifier: String,
    /// List of operation groups to apply sequentially
    pub groups: Vec<ChangeGroup>,
    /// Target: "metadata" (default) or "files/filename"
    pub target: String,
    /// Optimistic concurrency checks: field -> expected value
    pub expect: Option<HashMap<String, serde_json::Value>>,
    /// Task priority (default 0 for single, -5 for batch)
    pub priority: Option<i32>,
    /// Whether to send X-Accept-Reduced-Priority header
    pub reduced_priority: bool,
}

/// Modify metadata using multiple chained operation groups in a single HTTP round-trip.
///
/// 1. Validates auth credentials
/// 2. Fetches current metadata via GET /metadata/{identifier}?extended_err=1;
///    a missing or unavailable item fails here (see `check_item_body`)
/// 3. Extracts the target metadata (item-level or file-level)
/// 4. Chains all groups via `compute_compound_patch()` to produce one JSON Patch
/// 5. POSTs the single combined patch to /metadata/{identifier}
///
/// Returns `ModifyResponse` with task_id on success.
pub async fn modify_compound(
    client: &IaClient,
    req: &CompoundModifyRequest,
) -> Result<ModifyResponse> {
    modify_compound_unless(client, req, || false)
        .await?
        .ok_or_else(|| IaError::Config("internal error: compound modify not sent".into()))
}

/// [`modify_compound`], asking `stop` after the read and before the POST:
/// when it answers `true` the patch is not sent and the result is
/// `Ok(None)`. A batch that stops while this item's read is in flight
/// (`rate_limit::RateLimiter::stopped`) then sends no write for it.
pub async fn modify_compound_unless(
    client: &IaClient,
    req: &CompoundModifyRequest,
    stop: impl FnOnce() -> bool,
) -> Result<Option<ModifyResponse>> {
    let identifier = &req.identifier;

    // 1. Validate auth
    let (access, secret) = client.require_auth()?;
    let access = access.to_string();
    let secret = secret.to_string();

    // 2. Fetch current metadata
    let url = client.url(&format!("/metadata/{identifier}"));
    let response = client
        .http()
        .get(&url)
        .query(&[super::read::EXTENDED_ERR_PARAM])
        .send()
        .await?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(IaError::NotFound(identifier.to_string()));
    }
    // A 429 on this read is reported like a 429 on the POST below, with the
    // header as sent (0 when absent), so batch callers pause under the 429
    // rule and retry.
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after = crate::retry::extract_retry_after(response.headers());
        return Err(IaError::RateLimited {
            retry_after: retry_after.unwrap_or(0),
        });
    }
    if !status.is_success() {
        let retry_after = crate::retry::extract_retry_after(response.headers());
        let body = response.text().await.unwrap_or_default();
        return Err(IaError::Http {
            status: status.as_u16(),
            message: body,
            retry_after,
        });
    }
    let item: serde_json::Value = response
        .json()
        .await
        .map_err(reqwest_middleware::Error::from)?;
    // A missing item is a 200 `{}`, not a 404.
    super::read::check_item_body(identifier, &item)?;

    // 3. Extract source metadata based on target
    let source = extract_target_metadata(&item, &req.target, identifier)?;

    // 4. Compute compound patch
    let patch_ops = compute_compound_patch(&source, &req.groups, req.expect.as_ref(), identifier)?;
    if patch_ops.is_empty() {
        return Err(IaError::NoChanges {
            identifier: identifier.to_string(),
        });
    }

    // 5. POST the patch, unless the caller has stopped meanwhile.
    if stop() {
        return Ok(None);
    }
    let patch_json = serde_json::to_string(&patch_ops)
        .map_err(|e| IaError::Config(format!("failed to serialize patch: {e}")))?;

    let priority_val = req.priority.unwrap_or(0);
    let body = format!(
        "-target={}&-patch={}&priority={}&access={}&secret={}",
        urlencoding::encode(&req.target),
        urlencoding::encode(&patch_json),
        priority_val,
        urlencoding::encode(&access),
        urlencoding::encode(&secret),
    );

    let post_url = client.url(&format!("/metadata/{identifier}"));
    // Not client.http(): a 5xx can arrive after the patch was applied, and a
    // middleware retry would apply it twice.
    let mut request = client
        .api_no_retry()
        .post(&post_url)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body);

    if req.reduced_priority {
        request = request.header("X-Accept-Reduced-Priority", "1");
    }

    let response = request.send().await?;
    let status = response.status();

    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after = crate::retry::extract_retry_after(response.headers());
        return Err(IaError::RateLimited {
            retry_after: retry_after.unwrap_or(0),
        });
    }

    // Check the status before decoding. The body of a 5xx is not a
    // ModifyResponse, so decoding first turns "503 Service Unavailable" into
    // "error decoding response body" and loses the status entirely.
    if !status.is_success() {
        let retry_after = crate::retry::extract_retry_after(response.headers());
        let body = response.text().await.unwrap_or_default();
        return Err(IaError::Http {
            status: status.as_u16(),
            message: body,
            retry_after,
        });
    }

    let resp: ModifyResponse = response
        .json()
        .await
        .map_err(reqwest_middleware::Error::from)?;

    if !resp.success {
        return Err(IaError::MetadataWrite {
            identifier: identifier.to_string(),
            message: resp.error.clone().unwrap_or_else(|| "unknown error".into()),
        });
    }

    Ok(Some(resp))
}

/// Modify metadata on an Internet Archive item.
///
/// This is a convenience wrapper around `modify_compound` for single-operation use.
///
/// Returns `ModifyResponse` with task_id on success.
pub async fn modify(client: &IaClient, req: &ModifyRequest) -> Result<ModifyResponse> {
    let compound_req = CompoundModifyRequest {
        identifier: req.identifier.clone(),
        groups: vec![ChangeGroup {
            changes: req.changes.clone(),
            op: req.op.clone(),
        }],
        target: req.target.clone(),
        expect: req.expect.clone(),
        priority: req.priority,
        reduced_priority: req.reduced_priority,
    };
    modify_compound(client, &compound_req).await
}

/// Extract the metadata for the specified target from the full item metadata.
///
/// - "metadata" → item["metadata"] as object
/// - "files/foo.txt" → the file entry matching "foo.txt"
pub fn extract_target_metadata(
    item: &serde_json::Value,
    target: &str,
    identifier: &str,
) -> Result<serde_json::Value> {
    if target == "metadata" {
        return item
            .get("metadata")
            .cloned()
            .ok_or_else(|| IaError::Config("item has no metadata field".into()));
    }

    if let Some(filename) = target.strip_prefix("files/") {
        let files = item
            .get("files")
            .and_then(|f| f.as_array())
            .ok_or_else(|| IaError::Config("item has no files array".into()))?;

        for file in files {
            if file.get("name").and_then(|n| n.as_str()) == Some(filename) {
                return Ok(file.clone());
            }
        }

        return Err(IaError::MetadataWrite {
            identifier: identifier.to_string(),
            message: format!("file not found in item: {filename}"),
        });
    }

    // Other targets
    item.get(target)
        .cloned()
        .ok_or_else(|| IaError::Config(format!("unknown target: {target}")))
}

/// Parse an indexed key like `collection[0]` into `("collection", 0)`.
///
/// Returns `None` unless the key ends with `[N]` where `N` is a non-negative
/// integer: `collection[1]zzz` and `collection[]` are not indexed keys.
pub fn parse_indexed_key(key: &str) -> Option<(String, usize)> {
    let inner = key.strip_suffix(']')?;
    let bracket_start = inner.find('[')?;
    let field = inner[..bracket_start].to_string();
    let index: usize = inner[bracket_start + 1..].parse().ok()?;
    Some((field, index))
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- parse_key_value tests ---

    #[test]
    fn parse_key_value_simple() {
        let (key, value) = parse_key_value("title:New Title").unwrap();
        assert_eq!(key, "title");
        assert_eq!(value, "New Title");
    }

    #[test]
    fn parse_key_value_with_colons_in_value() {
        let (key, value) = parse_key_value("description:Time: 10:30 AM").unwrap();
        assert_eq!(key, "description");
        assert_eq!(value, "Time: 10:30 AM");
    }

    #[test]
    fn parse_key_value_empty_value() {
        let (key, value) = parse_key_value("title:").unwrap();
        assert_eq!(key, "title");
        assert_eq!(value, "");
    }

    #[test]
    fn parse_key_value_no_colon_errors() {
        assert!(parse_key_value("no_colon_here").is_err());
    }

    #[test]
    fn parse_key_value_indexed() {
        let (key, value) = parse_key_value("collection[0]:featured").unwrap();
        assert_eq!(key, "collection[0]");
        assert_eq!(value, "featured");
    }

    // --- parse_indexed_key tests ---

    #[test]
    fn parse_indexed_key_extracts_field_and_index() {
        let (field, index) = parse_indexed_key("collection[0]").unwrap();
        assert_eq!(field, "collection");
        assert_eq!(index, 0);
    }

    #[test]
    fn parse_indexed_key_larger_index() {
        let (field, index) = parse_indexed_key("subject[42]").unwrap();
        assert_eq!(field, "subject");
        assert_eq!(index, 42);
    }

    #[test]
    fn parse_indexed_key_rejects_trailing_text_and_empty_index() {
        assert!(parse_indexed_key("subject[1]zzz").is_none());
        assert!(parse_indexed_key("subject[]").is_none());
        assert!(parse_indexed_key("subject[x]").is_none());
        assert!(parse_indexed_key("subject]1[").is_none());
    }

    #[test]
    fn parse_indexed_key_no_brackets_returns_none() {
        assert!(parse_indexed_key("title").is_none());
    }

    #[test]
    fn metadata_op_set_is_default_like() {
        let op = MetadataOp::Set;
        assert_eq!(op, MetadataOp::Set);
    }

    #[test]
    fn metadata_op_insert_carries_index() {
        let op = MetadataOp::Insert(3);
        assert!(matches!(op, MetadataOp::Insert(3)));
    }

    #[test]
    fn modify_response_deserializes_success() {
        let json =
            r#"{"success":true,"task_id":12345,"log":"https://catalogd.archive.org/log/12345"}"#;
        let resp: ModifyResponse = serde_json::from_str(json).unwrap();
        assert!(resp.success);
        assert_eq!(resp.task_id, Some(12345));
        assert!(resp.log.is_some());
        assert!(resp.error.is_none());
    }

    #[test]
    fn modify_response_deserializes_error() {
        let json = r#"{"success":false,"error":"no changes to xml"}"#;
        let resp: ModifyResponse = serde_json::from_str(json).unwrap();
        assert!(!resp.success);
        assert_eq!(resp.error.as_deref(), Some("no changes to xml"));
        assert!(resp.task_id.is_none());
    }

    #[test]
    fn remove_tag_is_correct_sentinel() {
        assert_eq!(REMOVE_TAG, "REMOVE_TAG");
    }

    #[test]
    fn immutable_fields_includes_identifier() {
        assert!(IMMUTABLE_FIELDS.contains(&"identifier"));
        assert!(IMMUTABLE_FIELDS.contains(&"addeddate"));
    }

    #[test]
    fn admin_only_fields_includes_mediatype() {
        assert!(ADMIN_ONLY_FIELDS.contains(&"mediatype"));
    }

    // --- prepare_metadata: Set operation ---

    #[test]
    fn prepare_set_replaces_existing_field() {
        let source = serde_json::json!({"title": "Old Title", "date": "2020"});
        let changes = vec![("title".to_string(), serde_json::json!("New Title"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["title"], serde_json::json!("New Title"));
        assert_eq!(dest["date"], serde_json::json!("2020")); // unchanged
    }

    #[test]
    fn prepare_set_adds_new_field() {
        let source = serde_json::json!({"title": "Existing"});
        let changes = vec![("date".to_string(), serde_json::json!("2024-01-01"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["date"], serde_json::json!("2024-01-01"));
        assert_eq!(dest["title"], serde_json::json!("Existing"));
    }

    #[test]
    fn prepare_set_remove_tag_deletes_field() {
        let source = serde_json::json!({"title": "Keep", "bad_field": "remove me"});
        let changes = vec![("bad_field".to_string(), serde_json::json!("REMOVE_TAG"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert!(dest.get("bad_field").is_none());
        assert_eq!(dest["title"], serde_json::json!("Keep"));
    }

    #[test]
    fn prepare_set_multiple_fields() {
        let source = serde_json::json!({"title": "Old", "date": "2020"});
        let changes = vec![
            ("title".to_string(), serde_json::json!("New")),
            ("date".to_string(), serde_json::json!("2024")),
        ];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["title"], serde_json::json!("New"));
        assert_eq!(dest["date"], serde_json::json!("2024"));
    }

    // --- prepare_metadata: Set with repeated and indexed keys (#65) ---

    #[test]
    fn prepare_set_repeated_key_builds_list() {
        let source = serde_json::json!({"collection": ["old"]});
        let changes = vec![
            ("collection".to_string(), serde_json::json!("a")),
            ("collection".to_string(), serde_json::json!("b")),
        ];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["collection"], serde_json::json!(["a", "b"]));
    }

    #[test]
    fn prepare_set_repeated_key_keeps_each_value_once() {
        let source = serde_json::json!({});
        let changes = vec![
            ("subject".to_string(), serde_json::json!("a")),
            ("subject".to_string(), serde_json::json!("b")),
            ("subject".to_string(), serde_json::json!("a")),
        ];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["a", "b"]));
    }

    #[test]
    fn prepare_set_repeated_key_skips_remove_tag_among_values() {
        let source = serde_json::json!({"subject": "old"});
        let changes = vec![
            ("subject".to_string(), serde_json::json!("a")),
            ("subject".to_string(), serde_json::json!(REMOVE_TAG)),
            ("subject".to_string(), serde_json::json!("b")),
        ];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["a", "b"]));
    }

    #[test]
    fn prepare_set_array_value_is_written_as_is() {
        let source = serde_json::json!({"subject": "old"});
        let changes = vec![("subject".to_string(), serde_json::json!(["x", "y"]))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["x", "y"]));
    }

    #[test]
    fn prepare_set_lone_array_value_keeps_duplicates() {
        let source = serde_json::json!({"subject": ["history", "history", "archive"]});
        let changes = vec![(
            "subject".to_string(),
            serde_json::json!(["history", "history", "archive", "history"]),
        )];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(
            dest["subject"],
            serde_json::json!(["history", "history", "archive", "history"])
        );
    }

    #[test]
    fn prepare_set_array_and_scalar_for_one_key_flatten() {
        let source = serde_json::json!({});
        let changes = vec![
            ("subject".to_string(), serde_json::json!(["x", "y"])),
            ("subject".to_string(), serde_json::json!("z")),
        ];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["x", "y", "z"]));
    }

    #[test]
    fn prepare_set_scalar_replaces_existing_list() {
        let source = serde_json::json!({"collection": ["a", "b"]});
        let changes = vec![("collection".to_string(), serde_json::json!("x"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["collection"], serde_json::json!("x"));
    }

    #[test]
    fn prepare_set_repeated_keys_leave_other_fields_alone() {
        let source = serde_json::json!({"title": "Old", "date": "2020", "creator": "Me"});
        let changes = vec![
            ("title".to_string(), serde_json::json!("New")),
            ("subject".to_string(), serde_json::json!("a")),
            ("date".to_string(), serde_json::json!("2024")),
            ("subject".to_string(), serde_json::json!("b")),
        ];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["title"], serde_json::json!("New"));
        assert_eq!(dest["date"], serde_json::json!("2024"));
        assert_eq!(dest["subject"], serde_json::json!(["a", "b"]));
        assert_eq!(dest["creator"], serde_json::json!("Me"));
    }

    #[test]
    fn prepare_set_indexed_key_overwrites_position() {
        let source = serde_json::json!({"collection": ["a", "b", "c"]});
        let changes = vec![("collection[1]".to_string(), serde_json::json!("B"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["collection"], serde_json::json!(["a", "B", "c"]));
        assert!(dest.get("collection[1]").is_none());
    }

    #[test]
    fn prepare_set_indexed_key_extends_past_end() {
        let source = serde_json::json!({"collection": ["a"]});
        let changes = vec![("collection[2]".to_string(), serde_json::json!("c"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["collection"], serde_json::json!(["a", "c"]));
    }

    #[test]
    fn prepare_set_indexed_keys_create_list_from_nothing() {
        let source = serde_json::json!({});
        let changes = vec![
            ("subject[0]".to_string(), serde_json::json!("x")),
            ("subject[1]".to_string(), serde_json::json!("y")),
        ];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["x", "y"]));
        assert!(dest.get("subject[0]").is_none());
        assert!(dest.get("subject[1]").is_none());
    }

    #[test]
    fn prepare_set_indexed_key_wraps_existing_scalar() {
        let source = serde_json::json!({"subject": "x"});
        let changes = vec![("subject[1]".to_string(), serde_json::json!("y"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["x", "y"]));
    }

    #[test]
    fn prepare_set_indexed_remove_tag_deletes_element() {
        let source = serde_json::json!({"collection": ["a", "b", "c"]});
        let changes = vec![("collection[1]".to_string(), serde_json::json!(REMOVE_TAG))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["collection"], serde_json::json!(["a", "c"]));
    }

    #[test]
    fn prepare_set_indexed_remove_tag_emptying_field_deletes_it() {
        let source = serde_json::json!({"subject": "a", "title": "T"});
        let changes = vec![("subject[0]".to_string(), serde_json::json!(REMOVE_TAG))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert!(dest.get("subject").is_none());
        assert_eq!(dest["title"], serde_json::json!("T"));
    }

    #[test]
    fn prepare_set_indexed_remove_tag_on_last_collection_errors() {
        let source = serde_json::json!({"collection": ["only"]});
        let changes = vec![("collection[0]".to_string(), serde_json::json!(REMOVE_TAG))];
        let err = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap_err();
        assert!(
            err.to_string().contains("cannot remove last collection"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn prepare_set_remove_tag_on_collection_errors() {
        let source = serde_json::json!({"collection": ["a", "b"]});
        let changes = vec![("collection".to_string(), serde_json::json!(REMOVE_TAG))];
        let err = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap_err();
        assert!(err.to_string().contains("cannot remove last collection"));
    }

    #[test]
    fn prepare_set_bare_then_indexed_same_field() {
        let source = serde_json::json!({"collection": ["old1", "old2", "old3"]});
        let changes = vec![
            ("collection".to_string(), serde_json::json!("a")),
            ("collection[1]".to_string(), serde_json::json!("b")),
        ];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["collection"], serde_json::json!(["a", "b"]));
    }

    #[test]
    fn prepare_set_huge_index_appends_without_panicking() {
        let source = serde_json::json!({"subject": ["a"]});
        let key = format!("subject[{}]", usize::MAX);
        let changes = vec![(key, serde_json::json!("z"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["a", "z"]));
    }

    #[test]
    fn prepare_set_out_of_order_indexed_keys_keep_index_order() {
        let source = serde_json::json!({"subject": ["a"]});
        let changes = vec![
            ("subject[5]".to_string(), serde_json::json!("x")),
            ("subject[3]".to_string(), serde_json::json!("y")),
        ];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["a", "y", "x"]));
    }

    #[test]
    fn prepare_set_same_index_twice_takes_the_later_value() {
        let source = serde_json::json!({"subject": ["a", "b"]});
        let changes = vec![
            ("subject[0]".to_string(), serde_json::json!("first")),
            ("subject[0]".to_string(), serde_json::json!("second")),
        ];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["second", "b"]));
    }

    #[test]
    fn prepare_set_past_end_remove_tag_is_a_noop() {
        let source = serde_json::json!({"subject": ["a"]});
        let changes = vec![("subject[7]".to_string(), serde_json::json!(REMOVE_TAG))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["a"]));
    }

    #[test]
    fn prepare_set_collection_remove_tag_then_indexed_value_succeeds() {
        let source = serde_json::json!({"collection": ["a", "b"]});
        let changes = vec![
            ("collection".to_string(), serde_json::json!(REMOVE_TAG)),
            ("collection[0]".to_string(), serde_json::json!("x")),
        ];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert_eq!(dest["collection"], serde_json::json!(["x"]));
    }

    #[test]
    fn prepare_set_collection_guard_ignores_an_item_without_collection() {
        let source = serde_json::json!({"name": "foo.txt", "size": "10"});
        let changes = vec![("collection".to_string(), serde_json::json!(REMOVE_TAG))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert!(dest.get("collection").is_none());
        let changes = vec![("collection[0]".to_string(), serde_json::json!(REMOVE_TAG))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Set, "test").unwrap();
        assert!(dest.get("collection").is_none());
    }

    #[test]
    fn compute_patch_for_repeated_key_yields_the_list() {
        let source = serde_json::json!({"collection": ["old"], "title": "T"});
        let changes = vec![
            ("collection".to_string(), serde_json::json!("a")),
            ("collection".to_string(), serde_json::json!("b")),
        ];
        let patch = compute_patch(&source, &changes, &MetadataOp::Set, None, "test").unwrap();
        assert!(
            patch
                .iter()
                .all(|p| p["path"].as_str().unwrap_or("").starts_with("/collection")),
            "unexpected paths: {patch:?}"
        );
        let mut applied = source.clone();
        let patch: json_patch::Patch =
            serde_json::from_value(serde_json::Value::Array(patch)).unwrap();
        json_patch::patch(&mut applied, &patch).unwrap();
        assert_eq!(applied["collection"], serde_json::json!(["a", "b"]));
        assert_eq!(applied["title"], serde_json::json!("T"));
    }

    #[test]
    fn compute_patch_for_indexed_key_targets_the_list_position() {
        let source = serde_json::json!({"collection": ["a", "b"]});
        let changes = vec![("collection[1]".to_string(), serde_json::json!("c"))];
        let patch = compute_patch(&source, &changes, &MetadataOp::Set, None, "test").unwrap();
        assert_eq!(patch.len(), 1);
        assert_eq!(patch[0]["op"], "replace");
        assert_eq!(patch[0]["path"], "/collection/1");
        assert_eq!(patch[0]["value"], "c");
    }

    // --- prepare_metadata: Append operation ---

    #[test]
    fn prepare_append_to_existing_string() {
        let source = serde_json::json!({"description": "Original text"});
        let changes = vec![("description".to_string(), serde_json::json!("and more"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Append, "test").unwrap();
        assert_eq!(
            dest["description"],
            serde_json::json!("Original text and more")
        );
    }

    #[test]
    fn prepare_append_to_missing_field_sets_it() {
        let source = serde_json::json!({"title": "Test"});
        let changes = vec![("description".to_string(), serde_json::json!("New desc"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Append, "test").unwrap();
        assert_eq!(dest["description"], serde_json::json!("New desc"));
    }

    #[test]
    fn prepare_append_to_number_replaces_it() {
        let source = serde_json::json!({"ppi": 300});
        let changes = vec![("ppi".to_string(), serde_json::json!("600"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Append, "test").unwrap();
        // Non-string, non-array values are replaced (not concatenated)
        assert_eq!(dest["ppi"], serde_json::json!("600"));
    }

    #[test]
    fn prepare_append_to_array_field_errors() {
        let source = serde_json::json!({"subject": ["math", "science"]});
        let changes = vec![("subject".to_string(), serde_json::json!("physics"))];
        let result = prepare_metadata(&source, &changes, &MetadataOp::Append, "test");
        assert!(result.is_err());
    }

    // --- prepare_metadata: AppendList operation ---

    #[test]
    fn prepare_append_list_to_existing_array() {
        let source = serde_json::json!({"subject": ["math", "science"]});
        let changes = vec![("subject".to_string(), serde_json::json!("physics"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::AppendList, "test").unwrap();
        assert_eq!(
            dest["subject"],
            serde_json::json!(["math", "science", "physics"])
        );
    }

    #[test]
    fn prepare_append_list_to_string_converts() {
        let source = serde_json::json!({"subject": "math"});
        let changes = vec![("subject".to_string(), serde_json::json!("physics"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::AppendList, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["math", "physics"]));
    }

    #[test]
    fn prepare_append_list_to_missing_creates_list() {
        let source = serde_json::json!({"title": "Test"});
        let changes = vec![("subject".to_string(), serde_json::json!("physics"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::AppendList, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["physics"]));
    }

    #[test]
    fn prepare_append_list_allows_duplicates() {
        let source = serde_json::json!({"subject": ["math"]});
        let changes = vec![("subject".to_string(), serde_json::json!("math"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::AppendList, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["math", "math"]));
    }

    // --- prepare_metadata: Insert operation ---

    #[test]
    fn prepare_insert_at_beginning() {
        let source = serde_json::json!({"collection": ["existing"]});
        let changes = vec![("collection".to_string(), serde_json::json!("featured"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Insert(0), "test").unwrap();
        assert_eq!(
            dest["collection"],
            serde_json::json!(["featured", "existing"])
        );
    }

    #[test]
    fn prepare_insert_deduplicates() {
        let source = serde_json::json!({"collection": ["a", "featured", "b"]});
        let changes = vec![("collection".to_string(), serde_json::json!("featured"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Insert(0), "test").unwrap();
        assert_eq!(
            dest["collection"],
            serde_json::json!(["featured", "a", "b"])
        );
    }

    #[test]
    fn prepare_insert_into_string_converts() {
        let source = serde_json::json!({"collection": "existing"});
        let changes = vec![("collection".to_string(), serde_json::json!("new"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Insert(0), "test").unwrap();
        assert_eq!(dest["collection"], serde_json::json!(["new", "existing"]));
    }

    // --- prepare_metadata: Remove operation ---

    #[test]
    fn prepare_remove_from_array() {
        let source = serde_json::json!({"subject": ["math", "science", "physics"]});
        let changes = vec![("subject".to_string(), serde_json::json!("science"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Remove, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!(["math", "physics"]));
    }

    #[test]
    fn prepare_remove_last_from_array_deletes_field() {
        let source = serde_json::json!({"subject": ["only_one"]});
        let changes = vec![("subject".to_string(), serde_json::json!("only_one"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Remove, "test").unwrap();
        assert!(dest.get("subject").is_none());
    }

    #[test]
    fn prepare_remove_scalar_match_deletes_field() {
        let source = serde_json::json!({"notes": "remove me"});
        let changes = vec![("notes".to_string(), serde_json::json!("remove me"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Remove, "test").unwrap();
        assert!(dest.get("notes").is_none());
    }

    #[test]
    fn prepare_remove_scalar_no_match_is_noop() {
        let source = serde_json::json!({"notes": "keep me"});
        let changes = vec![("notes".to_string(), serde_json::json!("something else"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Remove, "test").unwrap();
        assert_eq!(dest["notes"], serde_json::json!("keep me"));
    }

    #[test]
    fn prepare_remove_from_semicolon_subject() {
        let source = serde_json::json!({"subject": "math;science;physics"});
        let changes = vec![("subject".to_string(), serde_json::json!("science"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Remove, "test").unwrap();
        assert_eq!(dest["subject"], serde_json::json!("math;physics"));
    }

    // --- prepare_metadata: collection last-removal enforcement ---

    #[test]
    fn prepare_remove_last_collection_string_errors() {
        let source = serde_json::json!({"collection": "only-collection", "title": "Test"});
        let changes = vec![(
            "collection".to_string(),
            serde_json::json!("only-collection"),
        )];
        let result = prepare_metadata(&source, &changes, &MetadataOp::Remove, "my-item");
        match result.unwrap_err() {
            IaError::MetadataWrite {
                identifier,
                message,
            } => {
                assert_eq!(identifier, "my-item");
                assert!(message.contains("cannot remove last collection"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn prepare_remove_last_collection_array_errors() {
        let source = serde_json::json!({"collection": ["only-collection"], "title": "Test"});
        let changes = vec![(
            "collection".to_string(),
            serde_json::json!("only-collection"),
        )];
        let result = prepare_metadata(&source, &changes, &MetadataOp::Remove, "my-item");
        match result.unwrap_err() {
            IaError::MetadataWrite {
                identifier,
                message,
            } => {
                assert_eq!(identifier, "my-item");
                assert!(message.contains("cannot remove last collection"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn prepare_remove_non_last_collection_succeeds() {
        let source = serde_json::json!({"collection": ["keep", "remove-me"], "title": "Test"});
        let changes = vec![("collection".to_string(), serde_json::json!("remove-me"))];
        let dest = prepare_metadata(&source, &changes, &MetadataOp::Remove, "my-item").unwrap();
        assert_eq!(dest["collection"], serde_json::json!(["keep"]));
    }

    // --- compute_patch tests ---

    #[test]
    fn compute_patch_for_set_field() {
        let source = serde_json::json!({"title": "Old"});
        let changes = vec![("title".to_string(), serde_json::json!("New"))];
        let patch = compute_patch(&source, &changes, &MetadataOp::Set, None, "test").unwrap();
        assert_eq!(patch.len(), 1);
        let op = &patch[0];
        assert_eq!(op["op"], "replace");
        assert_eq!(op["path"], "/title");
        assert_eq!(op["value"], "New");
    }

    #[test]
    fn compute_patch_for_add_field() {
        let source = serde_json::json!({"title": "Existing"});
        let changes = vec![("date".to_string(), serde_json::json!("2024"))];
        let patch = compute_patch(&source, &changes, &MetadataOp::Set, None, "test").unwrap();
        assert_eq!(patch.len(), 1);
        assert_eq!(patch[0]["op"], "add");
        assert_eq!(patch[0]["path"], "/date");
    }

    #[test]
    fn compute_patch_for_remove_tag() {
        let source = serde_json::json!({"title": "Keep", "bad": "remove"});
        let changes = vec![("bad".to_string(), serde_json::json!("REMOVE_TAG"))];
        let patch = compute_patch(&source, &changes, &MetadataOp::Set, None, "test").unwrap();
        assert_eq!(patch.len(), 1);
        assert_eq!(patch[0]["op"], "remove");
        assert_eq!(patch[0]["path"], "/bad");
    }

    #[test]
    fn compute_patch_no_changes_returns_empty() {
        let source = serde_json::json!({"title": "Same"});
        let changes = vec![("title".to_string(), serde_json::json!("Same"))];
        let patch = compute_patch(&source, &changes, &MetadataOp::Set, None, "test").unwrap();
        assert!(patch.is_empty());
    }

    #[test]
    fn compute_patch_with_expect_prepends_test_ops() {
        use std::collections::HashMap;
        let source = serde_json::json!({"title": "Old"});
        let changes = vec![("title".to_string(), serde_json::json!("New"))];
        let expect = HashMap::from([("title".to_string(), serde_json::json!("Old"))]);
        let patch =
            compute_patch(&source, &changes, &MetadataOp::Set, Some(&expect), "test").unwrap();
        assert!(patch.len() >= 2);
        assert_eq!(patch[0]["op"], "test");
        assert_eq!(patch[0]["path"], "/title");
        assert_eq!(patch[0]["value"], "Old");
    }

    #[test]
    fn compute_patch_with_indexed_expect_key() {
        use std::collections::HashMap;
        let source = serde_json::json!({"collection": ["opensource", "community"]});
        let changes = vec![("collection".to_string(), serde_json::json!("featured"))];
        let expect =
            HashMap::from([("collection[0]".to_string(), serde_json::json!("opensource"))]);
        let patch = compute_patch(
            &source,
            &changes,
            &MetadataOp::AppendList,
            Some(&expect),
            "test",
        )
        .unwrap();
        // First op should be the test with indexed path
        assert_eq!(patch[0]["op"], "test");
        assert_eq!(patch[0]["path"], "/collection/0");
        assert_eq!(patch[0]["value"], "opensource");
    }

    // --- extract_target_metadata tests ---

    #[test]
    fn extract_target_item_metadata() {
        let item = serde_json::json!({
            "metadata": {"identifier": "test", "title": "Test Item"},
            "files": [{"name": "foo.pdf", "size": "100"}]
        });
        let source = extract_target_metadata(&item, "metadata", "test").unwrap();
        assert_eq!(source["identifier"], "test");
        assert_eq!(source["title"], "Test Item");
    }

    #[test]
    fn extract_target_file_metadata() {
        let item = serde_json::json!({
            "metadata": {"identifier": "test"},
            "files": [
                {"name": "foo.pdf", "size": "100"},
                {"name": "bar.txt", "size": "200", "custom": "hello"}
            ]
        });
        let source = extract_target_metadata(&item, "files/bar.txt", "test").unwrap();
        assert_eq!(source["name"], "bar.txt");
        assert_eq!(source["custom"], "hello");
    }

    #[test]
    fn extract_target_file_not_found() {
        let item = serde_json::json!({
            "metadata": {"identifier": "test"},
            "files": [{"name": "foo.pdf"}]
        });
        let result = extract_target_metadata(&item, "files/missing.txt", "my-item-id");
        assert!(result.is_err());
    }

    #[test]
    fn extract_target_file_not_found_includes_identifier() {
        let item = serde_json::json!({
            "metadata": {"identifier": "test"},
            "files": [{"name": "foo.pdf"}]
        });
        let result = extract_target_metadata(&item, "files/missing.txt", "my-item-id");
        match result.unwrap_err() {
            IaError::MetadataWrite {
                identifier,
                message,
            } => {
                assert_eq!(identifier, "my-item-id");
                assert!(message.contains("file not found"));
                assert!(message.contains("missing.txt"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    // --- modify() async tests ---

    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_config(server_uri: &str) -> crate::config::IaConfig {
        let mut config = crate::config::IaConfig::default();
        let host = server_uri
            .strip_prefix("http://")
            .or_else(|| server_uri.strip_prefix("https://"))
            .unwrap_or(server_uri);
        config.general.host = host.to_string();
        config.general.secure = false;
        config.s3_access = Some("test_access".to_string());
        config.s3_secret = Some("test_secret".to_string());
        config
    }

    fn mock_item_metadata() -> serde_json::Value {
        serde_json::json!({
            "metadata": {
                "identifier": "test-item",
                "title": "Old Title",
                "mediatype": "texts",
                "subject": ["math", "science"],
                "collection": ["opensource"],
                "description": "A test item"
            },
            "files": [
                {"name": "test.pdf", "size": "1000", "source": "original", "md5": "abc123"}
            ],
            "server": "ia000000.us.archive.org"
        })
    }

    /// A 5xx on the metadata POST must not be retried.
    ///
    /// archive.org can apply the JSON Patch and then fail the response. The
    /// retry middleware replays any 5xx, which applies the patch twice — for
    /// an `add` on a repeatable field that silently duplicates a value, and
    /// nothing downstream can detect it. `expect(1)` fails if the request is
    /// sent more than once.
    #[tokio::test]
    async fn metadata_post_is_not_retried_on_server_error() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(mock_item_metadata()))
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = crate::client::IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let req = ModifyRequest {
            identifier: "test-item".to_string(),
            changes: vec![("title".to_string(), serde_json::json!("New Title"))],
            op: MetadataOp::Set,
            target: "metadata".to_string(),
            expect: None,
            priority: None,
            reduced_priority: false,
        };

        // Assert the *status*, not merely that it failed: before the status
        // check above this returned a body-decode error and a bare is_err()
        // would have passed on the wrong error.
        let err = modify(&client, &req).await.unwrap_err();
        assert!(
            matches!(err, IaError::Http { status: 503, .. }),
            "expected the 503 to surface as IaError::Http, got: {err:?}"
        );
        // MockServer verifies expect(1) on drop.
    }

    #[tokio::test]
    async fn modify_request_struct_works() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(mock_item_metadata()))
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/metadata/test-item"))
            .and(body_string_contains("-target=metadata"))
            .and(body_string_contains("access=test_access"))
            .and(body_string_contains("secret=test_secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "task_id": 12345,
                "log": "https://catalogd.archive.org/log/12345"
            })))
            .mount(&mock_server)
            .await;

        let client = crate::client::IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let req = ModifyRequest {
            identifier: "test-item".to_string(),
            changes: vec![("title".to_string(), serde_json::json!("New Title"))],
            op: MetadataOp::Set,
            target: "metadata".to_string(),
            expect: None,
            priority: None,
            reduced_priority: false,
        };
        let resp = modify(&client, &req).await.unwrap();

        assert!(resp.success);
        assert_eq!(resp.task_id, Some(12345));
    }

    #[tokio::test]
    async fn modify_errors_without_auth() {
        let config = crate::config::IaConfig::default(); // no credentials
        let client = crate::client::IaClient::from_config(config).unwrap();
        let req = ModifyRequest {
            identifier: "test-item".to_string(),
            changes: vec![("title".to_string(), serde_json::json!("New"))],
            op: MetadataOp::Set,
            target: "metadata".to_string(),
            expect: None,
            priority: None,
            reduced_priority: false,
        };
        let result = modify(&client, &req).await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), IaError::Auth(_)));
    }

    #[tokio::test]
    async fn modify_no_changes_returns_no_changes_error() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(mock_item_metadata()))
            .mount(&mock_server)
            .await;

        let client = crate::client::IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        // Set title to its current value — no changes
        let req = ModifyRequest {
            identifier: "test-item".to_string(),
            changes: vec![("title".to_string(), serde_json::json!("Old Title"))],
            op: MetadataOp::Set,
            target: "metadata".to_string(),
            expect: None,
            priority: None,
            reduced_priority: false,
        };
        let result = modify(&client, &req).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            IaError::NoChanges { identifier } => {
                assert_eq!(identifier, "test-item");
            }
            other => panic!("expected NoChanges, got: {other}"),
        }
    }

    #[tokio::test]
    async fn modify_file_target() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(mock_item_metadata()))
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/metadata/test-item"))
            .and(body_string_contains("-target=files%2Ftest.pdf"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true, "task_id": 99999
            })))
            .mount(&mock_server)
            .await;

        let client = crate::client::IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let req = ModifyRequest {
            identifier: "test-item".to_string(),
            changes: vec![("custom_tag".to_string(), serde_json::json!("hello"))],
            op: MetadataOp::Set,
            target: "files/test.pdf".to_string(),
            expect: None,
            priority: None,
            reduced_priority: false,
        };
        let resp = modify(&client, &req).await.unwrap();

        assert!(resp.success);
    }

    #[tokio::test]
    async fn modify_file_not_found() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(mock_item_metadata()))
            .mount(&mock_server)
            .await;

        let client = crate::client::IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let req = ModifyRequest {
            identifier: "test-item".to_string(),
            changes: vec![("tag".to_string(), serde_json::json!("val"))],
            op: MetadataOp::Set,
            target: "files/missing.pdf".to_string(),
            expect: None,
            priority: None,
            reduced_priority: false,
        };
        let result = modify(&client, &req).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn modify_429_returns_rate_limited() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(mock_item_metadata()))
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "60"))
            .mount(&mock_server)
            .await;

        let client = crate::client::IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let req = ModifyRequest {
            identifier: "test-item".to_string(),
            changes: vec![("title".to_string(), serde_json::json!("New"))],
            op: MetadataOp::Set,
            target: "metadata".to_string(),
            expect: None,
            priority: None,
            reduced_priority: false,
        };
        let result = modify(&client, &req).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            IaError::RateLimited { retry_after } => {
                assert_eq!(retry_after, 60);
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    /// Run `modify_compound` with a `title` set against a server whose
    /// metadata read answers `read_response`; the patch POST must not be
    /// sent.
    async fn modify_compound_with_read_response(
        read_response: ResponseTemplate,
    ) -> Result<ModifyResponse> {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/metadata/test-item"))
            .respond_with(read_response)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&mock_server)
            .await;

        let client = crate::client::IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let req = CompoundModifyRequest {
            identifier: "test-item".to_string(),
            groups: vec![ChangeGroup {
                op: MetadataOp::Set,
                changes: vec![("title".to_string(), serde_json::json!("New"))],
            }],
            target: "metadata".to_string(),
            expect: None,
            priority: None,
            reduced_priority: false,
        };
        modify_compound(&client, &req).await
    }

    #[tokio::test]
    async fn modify_compound_read_429_returns_rate_limited_with_retry_after() {
        let result = modify_compound_with_read_response(
            ResponseTemplate::new(429).insert_header("Retry-After", "7"),
        )
        .await;
        match result {
            Err(IaError::RateLimited { retry_after }) => assert_eq!(retry_after, 7),
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn modify_compound_read_429_without_retry_after_reports_zero() {
        let result = modify_compound_with_read_response(ResponseTemplate::new(429)).await;
        match result {
            // As a 429 on the POST and on `metadata::get`: no header is 0,
            // which the 429 rule reads as "use the standard schedule".
            Err(IaError::RateLimited { retry_after }) => assert_eq!(retry_after, 0),
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn modify_reduced_priority_sends_header() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(mock_item_metadata()))
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/metadata/test-item"))
            .and(header("X-Accept-Reduced-Priority", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true, "task_id": 55555
            })))
            .mount(&mock_server)
            .await;

        let client = crate::client::IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let req = ModifyRequest {
            identifier: "test-item".to_string(),
            changes: vec![("title".to_string(), serde_json::json!("New"))],
            op: MetadataOp::Set,
            target: "metadata".to_string(),
            expect: None,
            priority: Some(0),
            reduced_priority: true,
        };
        let resp = modify(&client, &req).await.unwrap();

        assert!(resp.success);
    }

    #[tokio::test]
    async fn modify_server_error_response() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(mock_item_metadata()))
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": false,
                "error": "no changes to xml"
            })))
            .mount(&mock_server)
            .await;

        let client = crate::client::IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let req = ModifyRequest {
            identifier: "test-item".to_string(),
            changes: vec![("title".to_string(), serde_json::json!("New"))],
            op: MetadataOp::Set,
            target: "metadata".to_string(),
            expect: None,
            priority: None,
            reduced_priority: false,
        };
        let result = modify(&client, &req).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            IaError::MetadataWrite { message, .. } => {
                assert!(message.contains("no changes to xml"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    // --- compute_compound_patch tests ---

    #[test]
    fn compound_patch_single_group_matches_compute_patch() {
        let source = serde_json::json!({"title": "Old", "date": "2020"});
        let changes = vec![("title".to_string(), serde_json::json!("New"))];
        let single = compute_patch(&source, &changes, &MetadataOp::Set, None, "test").unwrap();
        let compound = compute_compound_patch(
            &source,
            &[ChangeGroup {
                changes,
                op: MetadataOp::Set,
            }],
            None,
            "test",
        )
        .unwrap();
        assert_eq!(single, compound);
    }

    #[test]
    fn compound_patch_set_then_remove() {
        let source = serde_json::json!({"title": "Old", "subject": ["math", "science"]});
        let groups: Vec<ChangeGroup> = vec![
            ChangeGroup {
                changes: vec![("title".to_string(), serde_json::json!("New"))],
                op: MetadataOp::Set,
            },
            ChangeGroup {
                changes: vec![("subject".to_string(), serde_json::json!("science"))],
                op: MetadataOp::Remove,
            },
        ];
        let patch = compute_compound_patch(&source, &groups, None, "test").unwrap();
        let ops: Vec<&str> = patch.iter().filter_map(|p| p["op"].as_str()).collect();
        assert!(ops.contains(&"replace")); // title
        assert!(patch.len() >= 2);
    }

    #[test]
    fn compound_patch_set_then_append_list() {
        let source = serde_json::json!({"title": "Old", "subject": ["math"]});
        let groups: Vec<ChangeGroup> = vec![
            ChangeGroup {
                changes: vec![("title".to_string(), serde_json::json!("New"))],
                op: MetadataOp::Set,
            },
            ChangeGroup {
                changes: vec![("subject".to_string(), serde_json::json!("physics"))],
                op: MetadataOp::AppendList,
            },
        ];
        let patch = compute_compound_patch(&source, &groups, None, "test").unwrap();
        assert!(!patch.is_empty());
    }

    #[test]
    fn compound_patch_same_field_last_wins() {
        let source = serde_json::json!({"title": "Original"});
        let groups: Vec<ChangeGroup> = vec![
            ChangeGroup {
                changes: vec![("title".to_string(), serde_json::json!("First"))],
                op: MetadataOp::Set,
            },
            ChangeGroup {
                changes: vec![("title".to_string(), serde_json::json!("Second"))],
                op: MetadataOp::Set,
            },
        ];
        let patch = compute_compound_patch(&source, &groups, None, "test").unwrap();
        assert_eq!(patch.len(), 1);
        assert_eq!(patch[0]["value"], "Second");
    }

    #[test]
    fn compound_patch_set_then_remove_same_field_net_remove() {
        let source = serde_json::json!({"title": "Old", "description": "Remove me"});
        let groups: Vec<ChangeGroup> = vec![
            ChangeGroup {
                changes: vec![("title".to_string(), serde_json::json!("New"))],
                op: MetadataOp::Set,
            },
            ChangeGroup {
                changes: vec![("description".to_string(), serde_json::json!("Remove me"))],
                op: MetadataOp::Remove,
            },
        ];
        let patch = compute_compound_patch(&source, &groups, None, "test").unwrap();
        let remove_ops: Vec<_> = patch.iter().filter(|p| p["op"] == "remove").collect();
        assert_eq!(remove_ops.len(), 1);
        assert_eq!(remove_ops[0]["path"], "/description");
    }

    #[test]
    fn compound_patch_empty_groups_returns_empty() {
        let source = serde_json::json!({"title": "Test"});
        let groups: Vec<ChangeGroup> = vec![];
        let patch = compute_compound_patch(&source, &groups, None, "test").unwrap();
        assert!(patch.is_empty());
    }

    #[test]
    fn compound_patch_with_expect_prepends_test_ops() {
        let source = serde_json::json!({"title": "Old"});
        let groups: Vec<ChangeGroup> = vec![ChangeGroup {
            changes: vec![("title".to_string(), serde_json::json!("New"))],
            op: MetadataOp::Set,
        }];
        let expect = HashMap::from([("title".to_string(), serde_json::json!("Old"))]);
        let patch = compute_compound_patch(&source, &groups, Some(&expect), "test").unwrap();
        assert!(patch.len() >= 2);
        assert_eq!(patch[0]["op"], "test");
    }

    #[test]
    fn compound_patch_error_in_second_group_propagates() {
        let source = serde_json::json!({"subject": ["math", "science"]});
        let groups: Vec<ChangeGroup> = vec![
            ChangeGroup {
                changes: vec![("subject".to_string(), serde_json::json!("physics"))],
                op: MetadataOp::AppendList,
            },
            // Append (string concat) on an array field should error
            ChangeGroup {
                changes: vec![("subject".to_string(), serde_json::json!("more"))],
                op: MetadataOp::Append,
            },
        ];
        let result = compute_compound_patch(&source, &groups, None, "test");
        assert!(result.is_err());
    }

    #[test]
    fn compound_patch_three_groups() {
        let source = serde_json::json!({
            "title": "Old",
            "subject": ["math"],
            "collection": ["opensource"]
        });
        let groups: Vec<ChangeGroup> = vec![
            ChangeGroup {
                changes: vec![("title".to_string(), serde_json::json!("New"))],
                op: MetadataOp::Set,
            },
            ChangeGroup {
                changes: vec![("subject".to_string(), serde_json::json!("physics"))],
                op: MetadataOp::AppendList,
            },
            ChangeGroup {
                changes: vec![("collection".to_string(), serde_json::json!("featured"))],
                op: MetadataOp::Insert(0),
            },
        ];
        let patch = compute_compound_patch(&source, &groups, None, "test").unwrap();
        assert!(patch.len() >= 3);
    }
}
