//! Retry policy shared by Fleet Intelligence backend requests.

use std::time::Duration;
use std::{collections::hash_map::RandomState, hash::BuildHasher};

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

/// Add equal jitter to the capped exponential delay to spread retries across
/// collectors that may have failed at the same time. The result is between
/// half of the exponential delay and the delay itself, so it never exceeds
/// [`BACKEND_RETRY_MAX`].
pub fn backend_retry_delay_with_jitter(retry: u32) -> Duration {
    let delay = backend_retry_delay(retry);
    if delay.is_zero() {
        return delay;
    }

    let minimum = delay / 2;
    let jitter_range_nanos = (delay - minimum).as_nanos() as u64;
    let random_nanos = RandomState::new().hash_one(retry) % (jitter_range_nanos + 1);
    minimum + Duration::from_nanos(random_nanos)
}

#[cfg(test)]
mod tests {
    use super::{
        BACKEND_RETRY_MAX, backend_retry_delay, backend_retry_delay_with_jitter,
        is_retryable_status,
    };

    #[test]
    fn retryable_statuses_are_bounded_to_transient_http_codes() {
        for status in [408, 425, 429, 500, 599] {
            assert!(is_retryable_status(status), "status {status}");
        }
        for status in [400, 401, 403, 499, 600] {
            assert!(!is_retryable_status(status), "status {status}");
        }
    }

    #[test]
    fn retry_delay_jitter_stays_within_the_capped_backoff_window() {
        for retry in 1..=10 {
            let backoff = backend_retry_delay(retry);
            let delay = backend_retry_delay_with_jitter(retry);
            assert!(delay >= backoff / 2, "retry {retry}: {delay:?}");
            assert!(delay <= backoff, "retry {retry}: {delay:?}");
            assert!(delay <= BACKEND_RETRY_MAX, "retry {retry}: {delay:?}");
        }
    }
}
