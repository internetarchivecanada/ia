//! The end of a batch command stopped by a `429` whose `Retry-After` is
//! above the 429 rule's cap (`ia_core::rate_limit::RateLimiter::stop`).

use ia_core::retry::RATE_LIMIT_MAX_WAIT;
use ia_core::IaError;

/// Say why the batch stopped. The item that got the `429` was already
/// reported as failed, so the command's own end (its summary, then exit 1
/// for the failure) follows; callers still exit 1 if nothing else did.
/// Items not yet sent were neither sent nor written to the job log, so the
/// same command run again picks them up. With `--json` the error is the
/// usual `{"error": …}` line on stderr (code `rate_limited`, with
/// `retry_after`).
pub(crate) fn report_batch_stop(retry_after: u64, json: bool) {
    if json {
        ia_core::write_json_error(&IaError::RateLimited { retry_after });
    } else {
        eprintln!(
            "error: stopped: the server answered 429 asking to wait {retry_after}s, more than \
             the {}s ia-cli waits, so nothing more was sent. Items not sent are not in the job \
             log; run the same command again later to continue.",
            RATE_LIMIT_MAX_WAIT.as_secs()
        );
    }
}
