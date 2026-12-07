# One completion per upload: fixes on top of pull request 221

Pull request 221 makes ia-cli send a multipart completion at most once per upload id (design: `upload-multipart-complete-once.md`). This branch carries its commits, merged with main, and fixes the defects a review found. The approach of 221 is unchanged: the 30 s wait before asking the tasks API, starting a fresh upload when a candidate's completion task exists, and treating a throttle answer as "not applied".

## 1. `tasks.rs`: three layers

Main resends a Tasks API `429` under the shared rule (`get_tasks` over `get_tasks_once`); 221 put the request into `get_tasks_json`, which returns the answer's `value` as JSON. Merged:

- `get_tasks_json` (crate-internal): one request, the `value` as JSON; a `429` is `IaError::RateLimited` at once.
- `get_tasks_once`: `get_tasks_json`, converted to `TasksValue`.
- `get_tasks`: `get_tasks_once` under `retry_rate_limited`, as on main.

## 2. The completion check's `429` follows the shared rule

`completion_task_id` waited out a tasks API `429` in its own loop: up to three times, `Retry-After` seconds with no cap, logged at debug, with the upload lock held. It now calls `get_tasks_json` through `crate::retry::retry_rate_limited` with `RateLimitRetry::new(RATE_LIMIT_RETRIES)`: a positive `Retry-After` is the wait, at least 1 s; none is 1 s plus the standard schedule; a `Retry-After` above `RATE_LIMIT_MAX_WAIT` (600 s) is not waited; each wait is logged at warn, as at every other call site.

When the rule gives up (budget spent, or a `Retry-After` above the cap), the tasks API has not answered, and the outcome is the one 221 already gives any tasks API failure:

- after a completion whose outcome is unknown: the completion is not sent again; the file fails and the upload stays on IA for a rerun (`Replay::Unknown`);
- before resuming a fully uploaded candidate: the file fails, nothing is sent (item 3).

The error names the `429` and the wait the server asked for, so the user knows to rerun later.

## 3. A tasks API outage fails only a candidate that may have been completed

ia-cli sends a completion only after every part is uploaded. So a candidate with no parts cannot have been completed, and is resumed with no tasks request. A candidate whose parts do not cover the file as it is now (after `validate_parts`, fewer distinct parts than `ceil(size / part_size)`) was completed only if the file grew after that upload was completed. For such a candidate the tasks API is asked, best effort: a completion task means it is not resumed (a fresh upload starts, as for a full candidate); no task means it is resumed; a tasks API that cannot answer means it is resumed anyway, as before 221, with a warning. Failing every rerun during an outage would cost more than the remaining case: a file that grew after its upload was completed, resumed while the tasks API is down, gets its new parts and a second completion sent to the completed upload.

A candidate whose parts cover the file is checked as in 221. When the tasks API cannot answer, the file still fails without sending anything; the message now says that the upload has every part on IA and may already be completing, why it was not resumed, and to rerun once the tasks API answers (`ia tasks <identifier>` lists the item's tasks); if it never answers (keys that cannot read the item's tasks), to check that the item does not list the file and then discard the upload with `ia upload cleanup <item> <file> --abort`.

A tasks API answer that has neither a `catalog` nor a `history` list is treated as the tasks API not answering, not as "no completion task".

## 4. Lock files

Tests wrote `<cache root>/uploads/<md5 of URL>.lock` into the developer's real cache directory.

- `UploadOpts` gets `lock_dir: Option<PathBuf>`, the directory for the upload lock files. `None` (the default, and what the CLI uses) is `uploads` under the cache root, as in 221. Every test that reaches `upload_file_multipart` sets a temporary directory; a run of the whole suite with `IA_CACHE_DIR` pointed at an empty directory checks that none is written there.
- Removal. On Unix the lock file is removed when the upload finishes, without a race: the holder unlinks the file while it still holds the lock, and a process that takes a lock checks that the path still names the file it locked (same device and inode); if not, it opens the path again. So a process that waited on a removed file never holds a lock that a third process, on a new file of the same name, also holds. On Windows a file cannot be unlinked as reliably while others have it open, and the standard library has no stable file identity to compare; there the files stay, as in 221.

## 5. Tests added

- `upload_file_multipart` takes the lock: with the lock held by the test, the upload sends nothing until it is released.
- The tasks API `429` path of the completion check: a `429` with a short `Retry-After` is waited out and the check answers; a `429` with a `Retry-After` above the cap is not waited, and the completion is not sent again.
- A partial candidate resumes with no tasks request, even with a tasks API that would fail.
- A finished upload leaves no lock file (Unix); a waiter on a removed file locks the new file.

## 6. Message level

When a matching, fully uploaded candidate is skipped because its completion task exists, the user now sees a warning, shown by default, saying the whole file is uploaded again as a new upload and why. The behaviour is unchanged.

## Checked against archive.org (2026-12-07)

- Tasks 5785853925 and 5785853929 have `cmd` `archive.php` and string `args`: `comment` `s3-put-complete-multipart`, `complete_multipart_upload_id`, `complete_multipart_upload_filename`, `dir`, `from_url`, `no_derive`, `update_mode`. The test mocks use this shape.
- One test upload: the completion task was in the tasks API's active (`catalog`) list 0.03 s after the completion's answer, and in `history` about 109 s later. One sample, at a quiet time.

## Not verified against archive.org

- A completion POST only queues a task, and the upload id stays listed and accepts another completion until the task runs.
- A second completion task for one upload id fails and blocks the item (reported by archive.org staff; not reproduced).
- The completion task is visible within 30 s under load, and after a completion whose answer was lost.
- IA keeps listing every part of an upload whose completion task is queued or running (`GET /<item>/<key>?uploadId=`). If it dropped parts while the task runs, a completed upload would look partial, and during a tasks API outage would be resumed and completed again (item 3).
- Aborting an upload whose completion task is queued, as the message for an unanswerable full candidate suggests once the item does not list the file, does not leave a failing task behind.
- The newest 200 tasks of each list include a completion queued a moment ago (`limit=200`).
- A `429`, or `503` with `SlowDown`, from IA-S3 on a completion means the completion was not queued.
- The tasks API answers `429` with a `Retry-After`, and LOW auth with the uploader's S3 keys can read the item's tasks.
