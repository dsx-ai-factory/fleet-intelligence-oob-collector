//! Retry policy shared by Fleet Intelligence backend requests.

use std::time::Duration;

use backend_client::BackendHttpError;

pub const BACKEND_RETRY_BASE: Duration = Duration::from_secs(5);
pub const BACKEND_RETRY_MAX: Duration = Duration::from_secs(60);
pub const MAX_BACKEND_RETRIES: u32 = 5;

/// HTTP statuses that may succeed on a later request.
pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429) || (500..=599).contains(&status)
}

/// Network failures from a backend HTTP request that may succeed when retried.
pub fn is_retryable_request_error(error: &reqwest::Error) -> bool {
    error
        .status()
        .is_some_and(|status| is_retryable_status(status.as_u16()))
        || error.is_timeout()
        || error.is_connect()
}

/// Whether a Fleet Intelligence backend error is safe to retry.
pub fn is_retryable_error(error: &(dyn std::error::Error + 'static)) -> bool {
    if let Some(error) = error.downcast_ref::<BackendHttpError>() {
        return is_retryable_status(error.status());
    }
    error
        .downcast_ref::<reqwest::Error>()
        .is_some_and(is_retryable_request_error)
}

/// Return the exponential delay before a retry, capped at the configured maximum.
pub fn backend_retry_delay(retry: u32) -> Duration {
    let multiplier = 1u32 << retry.saturating_sub(1).min(31);
    BACKEND_RETRY_BASE
        .saturating_mul(multiplier)
        .min(BACKEND_RETRY_MAX)
}

#[cfg(test)]
mod tests {
    use super::is_retryable_status;

    #[test]
    fn retryable_statuses_are_bounded_to_transient_http_codes() {
        for status in [408, 425, 429, 500, 599] {
            assert!(is_retryable_status(status), "status {status}");
        }
        for status in [400, 401, 403, 499, 600] {
            assert!(!is_retryable_status(status), "status {status}");
        }
    }
}
