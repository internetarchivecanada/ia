# One completion task per multipart upload

## Problem

On 2026-12-04 archive.org staff reported an account submitting two "s3 complete multipart" tasks for one upload id, 0.57 s apart (tasks 5785853925 and 5785853929). The second task fails, because the first already joined the parts out of `__ia_spool`, and its red row blocks every later task on the item until staff clear it.

On IA-S3 a completion is asynchronous. The `POST /<item>/<key>?uploadId=<id>` only queues an `archive.php` task, and the upload id stays open, listed by `GET /<item>?uploads` and accepted by another completion POST, until that task runs. A second POST for the same upload id is accepted and queues a second task.

The uploader that hit it was not ia-cli, but ia-cli has the same exposure in two places:

1. **A lost reply.** `complete_upload_with_retry` sends the completion through `send_with_retry`, which re-sends on "no answer within the response wait" (at once), on transport errors (timeouts, resets, a connection closed before the response) and on retryable 5xx answers. If IA had accepted the earlier attempt, the re-send queues a second task. The `NoSuchUpload` handling from #205 assumes a completed upload id disappears, which on IA happens only after the queued task runs, so it does not catch this.
2. **Two runs of one upload.** `try_resume` picks an in-progress upload of the same key whose parts match the file. Two `ia` processes uploading the same file to the same item at once can both resume one upload id and both complete it. And because a completed upload stays listed until its task runs, a run started soon after a successful one (a rerun, or a second process that waited) resumes the upload that was just completed and completes it again: the item's metadata does not list the file yet, so the md5 skip check does not stop it.

## Design

### Before re-sending a completion, ask the tasks API

`send_with_retry_from` takes an optional replay check. When an attempt ended in a way that leaves it unknown whether IA applied it (no answer within the response wait, a transport error, or a retryable answer other than a throttle), and the request has a check, the loop waits until at least 30 s (`APPLIED_VISIBLE_WAIT`, capped by the retry schedule's maximum) have passed since that attempt, then asks the check before the next attempt:

- `Replay::Send`: no earlier attempt was applied; send again.
- `Replay::Applied`: an earlier attempt was applied; stop and report success (`Once::AppliedEarlier`).
- `Replay::Unknown(why)`: fail now without sending again.

A throttle (`429`, or an S3 `SlowDown`, `RequestLimitExceeded` or `ThrottlingException` code; IA's 503 SlowDown is "reduce your request rate") was not applied, and is re-sent as before, with no check.

Only the completion passes a check. Its check asks the tasks API (`GET /services/tasks.php?identifier=<item>&catalog=1&history=1&summary=0&limit=200`, LOW auth) whether any task of the item, queued, running or finished, has `args.complete_multipart_upload_id` equal to the upload id. A match is `Applied`; none is `Send`; a tasks API that cannot answer (after the client's own retries, and after waiting out a `429`'s `Retry-After`) is `Unknown`, and the error says the upload is kept and a rerun resumes it. Guessing either way is worse: a blind re-send is the duplicate task, and calling it done could report a file that was never stored.

This is the approach the etd uploader (`tools/iamp.py`, `finish_upload` / `complete_task_queued`) took on 2026-12-04 and checked against the live tasks API with task 5785853925's upload id.

### Do not resume an upload whose completion is queued

`try_resume` asks the same question for a candidate whose parts match the file, before choosing it. A candidate with a completion task is skipped (logged at info with the task id), so the run starts a new upload; a tasks API that cannot answer fails the file, as above, rather than risk completing an upload twice.

### One process per upload target

`upload_file_multipart` holds an advisory lock (`fs4`, already a dependency) from just before the resume check until it returns. The lock file is `uploads/<md5 of the S3 URL>.lock` under the cache root the download connection slots already use (`$IA_CACHE_DIR`, else the platform cache directory plus `ia`; the system temp directory when neither is known). A second process uploading the same key to the same item on the same host waits for the first, with a warning that says so; then its resume check sees the first run's completion task and starts a new upload. A lock that cannot be taken for any reason other than "held" (an unwritable directory) is logged and the upload goes on without it, as it does today.

Lock files are left in place: removing one while another process waits on it would let a third process lock a new file of the same name.

## Not covered

- Two machines uploading the same key at once. The lock is per machine. The tasks API check before a resume narrows the window but cannot close it.
- A completion whose last attempt, with the budget spent, got no answer. It fails as before; the rerun's resume check sees the queued task and does not complete it again.
