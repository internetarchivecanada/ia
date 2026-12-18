//! The retry policy for IA-S3 multipart and control requests.
//!
//! Every multipart request goes through [`send_with_retry`]: initiate, part
//! PUTs, complete, abort, and the two listings; so does the zero-byte PUT
//! that creates a collection without an image. They speak the same protocol
//! to the same endpoint, so they get one policy in one place rather than a
//! copy per call site that drifts. The single-file PUT in `upload::single`
//! keeps its own loop, because its body streams from disk and cannot be
//! rebuilt by a closure; it shares the classifier below.
//!
//! Retryability of a response is decided by [`should_retry_s3`], which reads
//! the S3 error `<Code>` rather than the HTTP status. IA returns 503 both for
//! `SlowDown` (throttled, never applied, retry is right) and for real faults,
//! so status alone cannot tell those apart. Transport failures are classified
//! the way the retry middleware classified them: connect errors, timeouts,
//! resets, and a connection closed before the response are transient.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use reqwest_retry::policies::ExponentialBackoff;
use reqwest_retry::{default_on_request_failure, Retryable};

pub(crate) use crate::retry::{backoff_policy, backoff_wait, retry_after_wait, wait_before_retry};

use super::check_limit::is_spam_response;
use super::s3_error::{describe_parsed, parse_s3_error, should_retry_s3, S3Error};
use super::stall_watch::{watch_send, BodyWatch, SendEnd};
use super::types::{UploadProgress, UploadProgressStatus};
use crate::error::{format_error_chain, IaError};

/// What a retrying S3 call needs to know to report itself.
pub(crate) struct S3RetryCtx<'a> {
    pub identifier: &'a str,
    pub key: &'a str,
    /// Maximum retry attempts after the first try.
    pub retries: u32,
    /// The wait schedule between attempts (see [`backoff_policy`]).
    pub backoff: ExponentialBackoff,
    /// Bytes already sent, for the progress callback during a backoff.
    pub bytes_sent: u64,
    pub total_bytes: u64,
    pub progress: Option<Arc<dyn Fn(UploadProgress) + Send + Sync>>,
}

impl std::fmt::Debug for S3RetryCtx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3RetryCtx")
            .field("identifier", &self.identifier)
            .field("key", &self.key)
            .field("retries", &self.retries)
            .field("backoff", &self.backoff)
            .field("bytes_sent", &self.bytes_sent)
            .field("total_bytes", &self.total_bytes)
            .field("progress", &self.progress.is_some())
            .finish()
    }
}

/// Outcome of a retrying S3 request.
#[derive(Debug)]
pub(crate) struct S3Response {
    pub response: reqwest::Response,
    /// Attempts made, counting the first. 1 means it succeeded immediately.
    pub attempts: u32,
}

/// A request that ran out of attempts or hit a non-retryable condition.
///
/// Carries the S3 error `<Code>` and the attempt count so callers can act on
/// the specific failure. `complete_upload` needs both: `NoSuchUpload` after a
/// retry is worth checking against the item, on the first attempt it is not.
#[derive(Debug)]
pub(crate) struct S3Failure {
    /// Boxed so the `Err` side of `send_with_retry` stays small: `IaError`
    /// is over 100 bytes and clippy's `result_large_err` draws the line at
    /// 128 for the whole failure.
    pub error: Box<IaError>,
    /// S3 error `<Code>`, when the body was a parseable S3 error.
    pub code: Option<String>,
    /// Attempts made, counting the first.
    pub attempts: u32,
}

impl S3Failure {
    /// A failure before any request was sent (credentials, URL), or after
    /// `attempts` with no S3 code (an answer that could not be used).
    pub(crate) fn plain(error: IaError, attempts: u32) -> Self {
        Self {
            error: Box::new(error),
            code: None,
            attempts,
        }
    }
}

impl From<S3Failure> for IaError {
    fn from(f: S3Failure) -> Self {
        *f.error
    }
}

/// What IA did with an earlier attempt of a request that must not be
/// applied twice, asked before the request is sent again after an attempt
/// whose outcome is unknown (see [`send_once_with_retry`]).
#[derive(Debug)]
pub(crate) enum Replay {
    /// No earlier attempt was applied: send the request again.
    Send,
    /// An earlier attempt was applied and only its answer was lost.
    Applied,
    /// IA could not be asked. The request fails without being sent again;
    /// the text says why, for the error.
    Unknown(String),
}

/// How a request sent with [`send_once_with_retry`] succeeded.
#[derive(Debug)]
pub(crate) enum Once {
    /// IA answered an attempt with a success.
    Answered(S3Response),
    /// An attempt whose answer was lost had been applied
    /// ([`Replay::Applied`]); `attempts` counts the attempts sent.
    AppliedEarlier { attempts: u32 },
}

/// The shortest time between an attempt whose outcome is unknown and the
/// replay check that follows it, capped by the schedule's longest wait, so
/// that what IA did with the attempt is visible by the time it is asked.
/// The completion check reads the tasks API, where a task IA queued while
/// the answer was being lost may take a moment to show.
pub(crate) const APPLIED_VISIBLE_WAIT: Duration = Duration::from_secs(30);

/// The replay check of a request that has none.
type NoCheck = fn() -> std::future::Ready<Replay>;

/// The response of a request sent without a replay check, which always
/// ends answered or failed.
fn answered(
    sent: std::result::Result<Once, S3Failure>,
) -> std::result::Result<S3Response, S3Failure> {
    sent.map(|once| match once {
        Once::Answered(response) => response,
        Once::AppliedEarlier { .. } => {
            unreachable!("only a request with a replay check ends applied earlier")
        }
    })
}

/// Whether a retryable answer says IA did not apply the request: a `429`,
/// or an S3 throttle code. IA's `503 SlowDown` is "reduce your request
/// rate", sent instead of acting on the request. Any other retryable answer
/// (a 500 `InternalError`, a 503 without a code) may come from a server
/// that applied the request and failed afterwards.
fn throttle_not_applied(status: reqwest::StatusCode, parsed: Option<&S3Error>) -> bool {
    const THROTTLES: [&str; 3] = ["SlowDown", "RequestLimitExceeded", "ThrottlingException"];
    status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || parsed.is_some_and(|e| THROTTLES.contains(&e.code.as_str()))
}

/// Send an IA-S3 request, retrying per [`should_retry_s3`].
///
/// `send` must build and send the request afresh on each call, because a
/// `reqwest::Request` is consumed by sending. Bodies should be cheap to
/// clone: part PUTs pass a `Bytes`, so each attempt bumps a refcount rather
/// than copying the part. It receives the attempt's [`BodyWatch`]; a request
/// with a body worth watching wraps its stream with it, the others ignore
/// it.
///
/// A body send that moves no bytes for a minute, or a request that gets no
/// answer for two minutes after it was sent (see [`BodyWatch`]), is
/// abandoned and re-sent at once while the budget lasts; past it the
/// failure is [`IaError::UploadStalled`]. A request is sent when its body
/// has been handed over in full, or, with no body stream wrapped, when it
/// is handed to the transport, so the arrival of every answer here is
/// bounded (#60). Reading the answer's body once its headers have arrived
/// is not.
///
/// `send` must wrap its body stream while it builds the request, not inside
/// the future it returns: a request whose closure returns without having
/// called [`BodyWatch::wrap`] is taken to have no body, and its response
/// wait starts at once.
///
/// Returns the first successful response, or the error from the final
/// attempt. `context` names the operation for the error message, e.g.
/// `"upload part 3"`.
pub(crate) async fn send_with_retry<F, Fut>(
    ctx: &S3RetryCtx<'_>,
    context: &str,
    send: F,
) -> std::result::Result<S3Response, S3Failure>
where
    F: FnMut(&BodyWatch) -> Fut,
    Fut: Future<Output = std::result::Result<reqwest::Response, reqwest_middleware::Error>>,
{
    let sent = send_with_retry_from(ctx, context, send, 0, None::<&mut NoCheck>).await;
    answered(sent)
}

/// [`send_with_retry`] for a request that IA must not apply twice: the
/// multipart completion, where each accepted POST queues a task and a
/// second task for one upload id fails and blocks the item.
///
/// After an attempt whose outcome is unknown (no answer within the
/// response wait, a transport error, or a retryable answer that is not a
/// throttle, see [`throttle_not_applied`]) and before the next one, the
/// loop waits until [`APPLIED_VISIBLE_WAIT`] has passed since that attempt
/// and asks `check` what IA did with it. [`Replay::Send`] sends again;
/// [`Replay::Applied`] ends with [`Once::AppliedEarlier`]; and
/// [`Replay::Unknown`] fails at once, with the attempt's failure and the
/// check's text, without sending again. A throttle is re-sent as by
/// [`send_with_retry`], without asking.
pub(crate) async fn send_once_with_retry<F, Fut, C, CFut>(
    ctx: &S3RetryCtx<'_>,
    context: &str,
    mut check: C,
    send: F,
) -> std::result::Result<Once, S3Failure>
where
    F: FnMut(&BodyWatch) -> Fut,
    Fut: Future<Output = std::result::Result<reqwest::Response, reqwest_middleware::Error>>,
    C: FnMut() -> CFut,
    CFut: Future<Output = Replay>,
{
    send_with_retry_from(ctx, context, send, 0, Some(&mut check)).await
}

/// [`send_with_retry`] for a request that has already made `made` attempts
/// of its budget (see [`send_read_with_retry`]): attempts are numbered on
/// from `made`, so the budget, the wait schedule and the attempt count in
/// the final error all continue where they were. With a `check`, as
/// [`send_once_with_retry`].
async fn send_with_retry_from<F, Fut, C, CFut>(
    ctx: &S3RetryCtx<'_>,
    context: &str,
    mut send: F,
    made: u32,
    mut check: Option<&mut C>,
) -> std::result::Result<Once, S3Failure>
where
    F: FnMut(&BodyWatch) -> Fut,
    Fut: Future<Output = std::result::Result<reqwest::Response, reqwest_middleware::Error>>,
    C: FnMut() -> CFut,
    CFut: Future<Output = Replay>,
{
    let mut attempt: u32 = made;
    let mut stalls: usize = 0;
    let mut unanswered: usize = 0;
    // The window and wait the final error reports; each verdict carries its
    // own value, these cover the rule that never fired.
    let mut window_secs = crate::stall::policy().0.as_secs();
    let mut response_secs = crate::stall::response_wait().as_secs();
    // What happened to the last attempt, when IA may have applied it though
    // no success came back, and how long the loop has waited since.
    let mut unsure: Option<String> = None;
    let mut waited = Duration::ZERO;
    loop {
        if let (Some(what), Some(check)) = (unsure.take(), check.as_deref_mut()) {
            let floor = APPLIED_VISIBLE_WAIT.min(ctx.backoff.max_retry_interval);
            tokio::time::sleep(floor.saturating_sub(waited)).await;
            match check().await {
                Replay::Send => {}
                Replay::Applied => {
                    tracing::info!(
                        identifier = ctx.identifier,
                        key = ctx.key,
                        attempts = attempt,
                        "{context}: an earlier attempt was applied though its answer was lost; \
                         not sending it again"
                    );
                    return Ok(Once::AppliedEarlier { attempts: attempt });
                }
                Replay::Unknown(why) => {
                    return Err(S3Failure {
                        error: Box::new(IaError::UploadFailed {
                            identifier: ctx.identifier.into(),
                            key: ctx.key.into(),
                            message: describe_attempts(
                                &format!("{context}: {what}; {why}"),
                                attempt,
                            ),
                            status: None,
                        }),
                        code: None,
                        attempts: attempt,
                    });
                }
            }
        }
        waited = Duration::ZERO;
        attempt += 1;

        // Every attempt is judged on its own clock: a re-send is a new
        // connection and gets a full window before it can be judged dead.
        let watch = BodyWatch::new();
        // The closure builds the request, wrapping its body stream if it
        // has one. A request with no stream to wrap (initiate, complete,
        // abort, the listings) is done sending once it is handed over, so
        // its answer wait starts now (#60).
        let request = send(&watch);
        watch.finish_unless_wrapped();
        // The error side says what went wrong and whether IA may have
        // applied the request: a body it did not get in full it did not act
        // on, a request it got and never answered it may have.
        let sent = match watch_send(&watch, request).await {
            SendEnd::Done(result) => Ok(result),
            SendEnd::Stalled { window_secs: w } => {
                window_secs = w;
                Err(("body send moved no bytes for the whole window", false))
            }
            SendEnd::Unanswered { wait_secs } => {
                response_secs = wait_secs;
                unanswered += 1;
                Err((
                    "no answer came within the response wait after the request was sent",
                    true,
                ))
            }
        };
        let sent = match sent {
            Ok(result) => result,
            Err((what, maybe_applied)) => {
                stalls += 1;
                tracing::warn!(
                    identifier = ctx.identifier,
                    key = ctx.key,
                    attempt,
                    window_secs,
                    response_secs,
                    "{what}, {}",
                    if attempt <= ctx.retries {
                        "re-sending"
                    } else {
                        "giving up"
                    }
                );
                if attempt <= ctx.retries {
                    // No wait: the problem is the peer, not load.
                    report_backoff(ctx, UploadProgressStatus::Retrying);
                    if maybe_applied {
                        unsure = Some(what.to_string());
                    }
                    continue;
                }
                return Err(S3Failure {
                    error: Box::new(IaError::UploadStalled {
                        identifier: ctx.identifier.into(),
                        key: ctx.key.into(),
                        window_secs,
                        stalls,
                        response_secs,
                        unanswered,
                    }),
                    code: None,
                    attempts: attempt,
                });
            }
        };

        let response = match sent {
            Ok(r) => r,
            Err(e) => {
                // Transport-level failure. Classified the way the retry
                // middleware classified it before this loop replaced it:
                // connect failures, timeouts, resets, and a connection
                // closed before the response (hyper IncompleteMessage) are
                // transient. Every request here is safe to replay: a part
                // PUT overwrites the same part number, the listings and the
                // abort are idempotent, and initiate/complete already accept
                // this exposure for 5xx responses.
                let transient =
                    matches!(default_on_request_failure(&e), Some(Retryable::Transient));
                let cause = format_error_chain(&e);
                if transient && attempt <= ctx.retries {
                    let wait = backoff_wait(&ctx.backoff, attempt - 1);
                    tracing::warn!(
                        identifier = ctx.identifier,
                        key = ctx.key,
                        attempt,
                        wait_ms = wait.as_millis() as u64,
                        error = %cause,
                        "transport error, retrying {context}"
                    );
                    report_backoff(ctx, UploadProgressStatus::Retrying);
                    tokio::time::sleep(wait).await;
                    waited = wait;
                    // The request may have reached IA before the connection
                    // failed.
                    unsure = Some(cause);
                    continue;
                }
                return Err(S3Failure {
                    error: Box::new(IaError::UploadFailed {
                        identifier: ctx.identifier.into(),
                        key: ctx.key.into(),
                        message: describe_attempts(&format!("{context}: {cause}"), attempt),
                        status: None,
                    }),
                    code: None,
                    attempts: attempt,
                });
            }
        };

        let status = response.status();
        if status.is_success() {
            return Ok(Once::Answered(S3Response {
                response,
                attempts: attempt,
            }));
        }

        // The server's own instruction on how long to wait, if it gave one.
        // Read before the body is consumed; it overrides the schedule.
        let retry_after = retry_after_wait(response.headers());
        // Consume the body once: it is needed both to classify and to report.
        // Its arrival is bounded as an answer's is (#233): a body that does
        // not come within the response wait is handled as an unanswered
        // request, re-sent at once while the budget lasts. IA may have
        // applied the request, so a request with a replay check asks it
        // first.
        let Some(body) = read_error_body(response).await else {
            let wait = crate::stall::response_wait().as_secs();
            tracing::warn!(
                identifier = ctx.identifier,
                key = ctx.key,
                attempt,
                %status,
                "the body of the {status} answer to {context} did not arrive within {wait} s, {}",
                if attempt <= ctx.retries {
                    "re-sending"
                } else {
                    "giving up"
                }
            );
            let what =
                format!("the body of the HTTP {status} answer did not arrive within {wait} s");
            if attempt <= ctx.retries {
                stalls += 1;
                unanswered += 1;
                report_backoff(ctx, UploadProgressStatus::Retrying);
                // The response wait has been spent; a Retry-After longer
                // than it is waited out before the re-send.
                let rest = body_wait_rest(retry_after);
                if !rest.is_zero() {
                    tokio::time::sleep(rest).await;
                    waited = rest;
                }
                unsure = Some(what);
                continue;
            }
            return Err(S3Failure {
                error: Box::new(IaError::UploadFailed {
                    identifier: ctx.identifier.into(),
                    key: ctx.key.into(),
                    message: describe_attempts(&format!("{context}: {what}"), attempt),
                    status: Some(status.as_u16()),
                }),
                code: None,
                attempts: attempt,
            });
        };

        // IA's spam rejection is a plain-text 503 with no S3 <Code>. The
        // status fallback would retry it for the whole budget; it is
        // permanent, and the single-file path already treats it as such.
        if status == reqwest::StatusCode::SERVICE_UNAVAILABLE && is_spam_response(&body) {
            return Err(S3Failure {
                error: Box::new(IaError::SpamDetected {
                    identifier: ctx.identifier.into(),
                }),
                code: None,
                attempts: attempt,
            });
        }

        let parsed = parse_s3_error(&body);

        if should_retry_s3(status, &body) && attempt <= ctx.retries {
            let wait = wait_before_retry(retry_after, &ctx.backoff, attempt - 1);
            tracing::debug!(
                identifier = ctx.identifier,
                key = ctx.key,
                attempt,
                %status,
                wait_ms = wait.as_millis() as u64,
                retry_after = retry_after.is_some(),
                "retrying {context}"
            );
            // A throttle (429, or IA's 503 SlowDown) is a rate-limit wait;
            // anything else retryable is a plain retry. The progress bar
            // shows different text for the two.
            let throttled = status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status == reqwest::StatusCode::SERVICE_UNAVAILABLE;
            let phase = if throttled {
                UploadProgressStatus::WaitingRateLimit
            } else {
                UploadProgressStatus::Retrying
            };
            report_backoff(ctx, phase);
            tokio::time::sleep(wait).await;
            waited = wait;
            if !throttle_not_applied(status, parsed.as_ref()) {
                unsure = Some(describe_parsed(status, parsed.as_ref(), &body));
            }
            continue;
        }

        let detail = describe_parsed(status, parsed.as_ref(), &body);

        return Err(S3Failure {
            error: Box::new(IaError::UploadFailed {
                identifier: ctx.identifier.into(),
                key: ctx.key.into(),
                message: describe_attempts(&format!("{context} failed: {detail}"), attempt),
                status: Some(status.as_u16()),
            }),
            code: parsed.map(|e| e.code),
            attempts: attempt,
        });
    }
}

/// Send a request without a body of its own (initiate, the listings) with
/// [`send_with_retry`] and read the answer's body, within one budget of
/// `ctx.retries` retries for both.
///
/// [`send_with_retry`] bounds the arrival of an answer's headers; this
/// bounds its body. A body that does not arrive within the response wait
/// (120 s) is abandoned and the request re-sent at once, as an unanswered
/// request is; a body whose read fails (the connection drops mid-body) is
/// retried after the schedule's wait, as a transport error is. Each spends
/// one retry. Past the budget the request fails: a listing that could not
/// be read is never taken for an empty one.
///
/// Returns the body and the attempts made, counting the first.
pub(crate) async fn send_read_with_retry<F, Fut>(
    ctx: &S3RetryCtx<'_>,
    context: &str,
    mut send: F,
) -> std::result::Result<(String, u32), S3Failure>
where
    F: FnMut(&BodyWatch) -> Fut,
    Fut: Future<Output = std::result::Result<reqwest::Response, reqwest_middleware::Error>>,
{
    let mut used: u32 = 0;
    loop {
        let sent = send_with_retry_from(ctx, context, &mut send, used, None::<&mut NoCheck>).await;
        let sent = answered(sent)?;
        used = sent.attempts;
        let wait = crate::stall::response_wait();
        let what = match tokio::time::timeout(wait, sent.response.text()).await {
            Ok(Ok(body)) => return Ok((body, used)),
            Ok(Err(e)) => {
                let cause = format_error_chain(&e);
                if used <= ctx.retries {
                    let pause = backoff_wait(&ctx.backoff, used - 1);
                    tracing::warn!(
                        identifier = ctx.identifier,
                        key = ctx.key,
                        attempt = used,
                        wait_ms = pause.as_millis() as u64,
                        error = %cause,
                        "reading the answer to {context} failed, retrying"
                    );
                    report_backoff(ctx, UploadProgressStatus::Retrying);
                    tokio::time::sleep(pause).await;
                    continue;
                }
                format!("{context}: reading the answer failed: {cause}")
            }
            Err(_elapsed) => {
                if used <= ctx.retries {
                    tracing::warn!(
                        identifier = ctx.identifier,
                        key = ctx.key,
                        attempt = used,
                        "the body of the answer to {context} did not arrive within {} s, \
                         re-sending",
                        wait.as_secs()
                    );
                    report_backoff(ctx, UploadProgressStatus::Retrying);
                    continue;
                }
                format!(
                    "{context}: the answer's body did not arrive within {} s",
                    wait.as_secs()
                )
            }
        };
        return Err(S3Failure {
            error: Box::new(IaError::UploadFailed {
                identifier: ctx.identifier.into(),
                key: ctx.key.into(),
                message: describe_attempts(&what, used),
                status: None,
            }),
            code: None,
            attempts: used,
        });
    }
}

/// Read the body of an error answer within the response wait
/// ([`crate::stall::response_wait`]), as the arrival of the answer's headers
/// is bounded. `None` when the body did not arrive in time: the server sent
/// the status and then nothing more, on a connection it keeps open (#233).
/// A read that fails (the connection drops mid-body) gives an empty body,
/// and the status alone then classifies the answer.
pub(crate) async fn read_error_body(response: reqwest::Response) -> Option<String> {
    tokio::time::timeout(crate::stall::response_wait(), response.text())
        .await
        .ok()
        .map(std::result::Result::unwrap_or_default)
}

/// What is left of a `Retry-After` once an error answer's body has been
/// waited for in vain: the response wait has already passed since the
/// answer came, so only the rest is waited before the re-send.
pub(crate) fn body_wait_rest(retry_after: Option<Duration>) -> Duration {
    retry_after.map_or(Duration::ZERO, |ra| {
        ra.saturating_sub(crate::stall::response_wait())
    })
}

/// Append the attempt count to a final error message when there was more
/// than one attempt, so the user can tell a first-try failure from an
/// exhausted budget.
pub(crate) fn describe_attempts(message: &str, attempts: u32) -> String {
    if attempts > 1 {
        format!("{message} (after {attempts} attempts)")
    } else {
        message.to_string()
    }
}

/// Tell the caller's UI that the request is sleeping before another attempt,
/// and why: `WaitingRateLimit` after a throttle, `Retrying` otherwise.
fn report_backoff(ctx: &S3RetryCtx<'_>, status: UploadProgressStatus) {
    if let Some(ref cb) = ctx.progress {
        cb(UploadProgress {
            identifier: ctx.identifier.into(),
            key: ctx.key.into(),
            bytes_sent: ctx.bytes_sent,
            total_bytes: ctx.total_bytes,
            status,
        });
    }
}

#[cfg(test)]
mod stall_tests {
    use super::*;
    use crate::upload::stall_watch::bytes_chunks;
    use crate::upload::stall_watch::test_support::{
        big_body, shrink_policy, silent_listener, stalling_listener,
    };

    fn ctx<'a>(retries: u32) -> S3RetryCtx<'a> {
        S3RetryCtx {
            identifier: "item",
            key: "part.bin",
            retries,
            backoff: backoff_policy(
                std::time::Duration::from_millis(1),
                std::time::Duration::from_millis(2),
                retries,
            ),
            bytes_sent: 0,
            total_bytes: 16 * 1024 * 1024,
            progress: None,
        }
    }

    /// A part PUT whose body send stalls is re-sent at once; when the
    /// budget is spent the failure is UploadStalled with one stall per
    /// attempt, and the peer saw one connection per attempt.
    #[tokio::test]
    async fn stalled_part_send_is_retried_then_fails_as_stalled() {
        let _policy = shrink_policy();
        let (addr, connections) = stalling_listener().await;
        let client = crate::client::configure_transport(
            reqwest::Client::builder(),
            std::time::Duration::from_secs(5),
            None,
        )
        .build()
        .unwrap();
        let client = reqwest_middleware::ClientBuilder::new(client).build();
        let body = big_body();
        let url = format!("http://{addr}/item/part.bin?partNumber=1&uploadId=u1");
        let failure = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            send_with_retry(&ctx(1), "upload part 1", |watch| {
                client
                    .put(&url)
                    .header("Content-Length", body.len().to_string())
                    .body(reqwest::Body::wrap_stream(
                        watch.wrap(bytes_chunks(body.clone()), body.len() as u64),
                    ))
                    .send()
            }),
        )
        .await
        .expect("the stalled sends must be judged within a minute")
        .expect_err("a stalled send must fail once the retries are spent");
        assert_eq!(failure.attempts, 2);
        assert!(failure.code.is_none());
        assert!(
            matches!(
                *failure.error,
                IaError::UploadStalled {
                    stalls: 2,
                    window_secs: 2,
                    unanswered: 0,
                    ..
                }
            ),
            "got {:?}",
            failure.error
        );
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A part PUT the server reads in full and never answers is abandoned
    /// after the response wait and re-sent; when the budget is spent the
    /// failure is UploadStalled with every stall an unanswered body, and
    /// the peer saw one connection per attempt (#40).
    #[tokio::test]
    async fn unanswered_part_is_retried_then_fails_as_stalled() {
        let _policy = shrink_policy();
        let (addr, connections) = silent_listener().await;
        let client = crate::client::configure_transport(
            reqwest::Client::builder(),
            std::time::Duration::from_secs(5),
            None,
        )
        .build()
        .unwrap();
        let client = reqwest_middleware::ClientBuilder::new(client).build();
        let body = bytes::Bytes::from(vec![3u8; 200 * 1024]);
        let url = format!("http://{addr}/item/part.bin?partNumber=1&uploadId=u1");
        let failure = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            send_with_retry(&ctx(1), "upload part 1", |watch| {
                client
                    .put(&url)
                    .header("Content-Length", body.len().to_string())
                    .body(reqwest::Body::wrap_stream(
                        watch.wrap(bytes_chunks(body.clone()), body.len() as u64),
                    ))
                    .send()
            }),
        )
        .await
        .expect("the unanswered sends must be judged within the wait")
        .expect_err("an unanswered body must fail once the retries are spent");
        assert_eq!(failure.attempts, 2);
        assert!(failure.code.is_none());
        assert!(
            matches!(
                *failure.error,
                IaError::UploadStalled {
                    stalls: 2,
                    unanswered: 2,
                    response_secs: 4,
                    ..
                }
            ),
            "got {:?}",
            failure.error
        );
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
    /// A request with no body (a listing `GET`) that the server never
    /// answers is abandoned after the response wait and re-sent; when the
    /// budget is spent the failure is UploadStalled with every stall an
    /// unanswered request, and the peer saw one connection per attempt
    /// (#60).
    #[tokio::test]
    async fn unanswered_bodiless_request_is_retried_then_fails_as_stalled() {
        let _policy = shrink_policy();
        let (addr, connections) = silent_listener().await;
        let client = crate::client::configure_transport(
            reqwest::Client::builder(),
            std::time::Duration::from_secs(5),
            None,
        )
        .build()
        .unwrap();
        let client = reqwest_middleware::ClientBuilder::new(client).build();
        let url = format!("http://{addr}/item?uploads");
        let started = std::time::Instant::now();
        let failure = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            send_with_retry(&ctx(1), "list multipart uploads", |_watch| {
                client.get(&url).send()
            }),
        )
        .await
        .expect("the unanswered requests must be judged within the wait")
        .expect_err("an unanswered request must fail once the retries are spent");
        assert_eq!(failure.attempts, 2);
        assert!(failure.code.is_none());
        assert!(
            matches!(
                *failure.error,
                IaError::UploadStalled {
                    stalls: 2,
                    unanswered: 2,
                    response_secs: 4,
                    ..
                }
            ),
            "got {:?}",
            failure.error
        );
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(8),
            "each attempt waits the whole response wait: {:?}",
            started.elapsed()
        );
    }
}
