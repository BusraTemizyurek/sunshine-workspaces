//! Retry timing shared by the Azure REST clients.

use std::time::Duration;

/// Bounded retries with exponential backoff and jitter for throttling (429),
/// 5xx and connection failures. A `Retry-After` header wins over the backoff.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Total tries, including the first.
    pub attempts: u32,
    pub base: Duration,
    pub max: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            attempts: 5,
            base: Duration::from_millis(500),
            max: Duration::from_secs(30),
        }
    }
}

/// `Retry-After` in seconds.
pub fn retry_after(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    let v = h.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    v.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// How long to wait before try `attempt + 1` (0-based), honoring a `Retry-After` hint.
pub fn backoff(p: &RetryPolicy, attempt: u32, hint: Option<Duration>) -> Duration {
    if let Some(h) = hint {
        return h.min(p.max.max(Duration::from_secs(60)));
    }
    let exp = p.base.saturating_mul(1 << attempt.min(16)).min(p.max);
    // Full jitter on the upper half, so concurrent clients spread out.
    let half = exp / 2;
    half + half.mul_f64(rand::random::<f64>())
}
