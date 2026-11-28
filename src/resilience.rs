//! OpenDAL-inspired resilience primitives: dual `TimeoutLayer` (meta vs I/O),
//! `RetryLayer` (temporary vs permanent error classification with exponential backoff),
//! and per-backend `ConcurrentLimitLayer` + token-bucket rate limiter.
//!
//! Composing `Retry` outside `Timeout` ensures each individual attempt has a strict
//! cancel-safe deadline and transient timeouts are cleanly retried without stalling
//! the shared HTTP connection pool.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

/// Operation category controlling which timeout deadline applies (OpenDAL dual-timeout pattern).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    /// Control/metadata calls (`stat`, `list`, `delete`, folder lookup).
    Meta,
    /// Data-plane transfers (Range `GET`, chunked `PUT`/upload).
    Io,
}

/// Classification determining whether an error is eligible for retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// Transient failure (timeout, connection reset, HTTP 429/5xx) — safe to retry.
    Temporary,
    /// Non-retryable failure (400/401/403/404, quota exceeded) — fail fast.
    Permanent,
}

/// Typed error returned by resilient backend operations.
#[derive(Debug, Clone)]
pub struct OpError {
    pub class: ErrorClass,
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl OpError {
    pub fn temporary(message: impl Into<String>) -> Self {
        Self {
            class: ErrorClass::Temporary,
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn temporary_with_delay(message: impl Into<String>, retry_after: Duration) -> Self {
        Self {
            class: ErrorClass::Temporary,
            message: message.into(),
            retry_after: Some(retry_after),
        }
    }

    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            class: ErrorClass::Permanent,
            message: message.into(),
            retry_after: None,
        }
    }
}

/// Dual timeout configuration matching OpenDAL's `TimeoutLayer`.
#[derive(Debug, Clone, Copy)]
pub struct TimeoutPolicy {
    pub meta_timeout: Duration,
    pub io_timeout: Duration,
}

impl Default for TimeoutPolicy {
    fn default() -> Self {
        Self {
            meta_timeout: Duration::from_secs(15),
            io_timeout: Duration::from_secs(45),
        }
    }
}

impl TimeoutPolicy {
    pub fn deadline_for(&self, kind: OpKind) -> Duration {
        match kind {
            OpKind::Meta => self.meta_timeout,
            OpKind::Io => self.io_timeout,
        }
    }
}

/// Exponential backoff retry configuration matching OpenDAL's `RetryLayer`.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            base_delay: Duration::from_millis(400),
            max_delay: Duration::from_secs(15),
        }
    }
}

/// Per-backend concurrency + QPS rate guard (`ConcurrentLimitLayer` + token bucket).
#[derive(Clone)]
pub struct BackendGuard {
    permits: Arc<Semaphore>,
    min_interval: Duration,
    last_dispatch: Arc<Mutex<Option<Instant>>>,
    pub timeout: TimeoutPolicy,
    pub retry: RetryPolicy,
}

impl BackendGuard {
    /// Create a backend guard with a concurrency cap and optional QPS ceiling (`max_qps = 0` disables pacing).
    pub fn new(
        max_concurrent: usize,
        max_qps: u32,
        timeout: TimeoutPolicy,
        retry: RetryPolicy,
    ) -> Self {
        let min_interval = if max_qps == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(1.0 / f64::from(max_qps))
        };
        Self {
            permits: Arc::new(Semaphore::new(max_concurrent.max(1))),
            min_interval,
            last_dispatch: Arc::new(Mutex::new(None)),
            timeout,
            retry,
        }
    }

    /// Preset tuned for Google Drive API (max 6 concurrent ops, 8 req/s pacing).
    pub fn gdrive_default() -> Self {
        Self::new(6, 8, TimeoutPolicy::default(), RetryPolicy::default())
    }

    /// Acquire a concurrency permit and obey the per-backend QPS pacing interval.
    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit, String> {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| format!("backend concurrency guard closed: {e}"))?;
        if !self.min_interval.is_zero() {
            let sleep_for = {
                let mut last = self.last_dispatch.lock().await;
                let now = Instant::now();
                let wait = match *last {
                    Some(prev) => {
                        let next_ok = prev + self.min_interval;
                        if next_ok > now { next_ok - now } else { Duration::ZERO }
                    }
                    None => Duration::ZERO,
                };
                *last = Some(now + wait);
                wait
            };
            if !sleep_for.is_zero() {
                tokio::time::sleep(sleep_for).await;
            }
        }
        Ok(permit)
    }

    /// Execute an async operation wrapped in `RetryLayer(TimeoutLayer(ConcurrentLimitLayer(op)))`.
    pub async fn run<T, F, Fut>(&self, op_name: &str, kind: OpKind, mut f: F) -> Result<T, OpError>
    where
        F: FnMut(u32) -> Fut,
        Fut: Future<Output = Result<T, OpError>>,
    {
        let max_attempts = self.retry.max_attempts.max(1);
        let deadline = self.timeout.deadline_for(kind);

        for attempt in 1..=max_attempts {
            let _permit = self
                .acquire()
                .await
                .map_err(OpError::permanent)?;

            let outcome = match tokio::time::timeout(deadline, f(attempt)).await {
                Ok(res) => res,
                Err(_) => Err(OpError::temporary(format!(
                    "{op_name} timed out after {}ms",
                    deadline.as_millis()
                ))),
            };

            match outcome {
                Ok(val) => return Ok(val),
                Err(err) => {
                    if err.class == ErrorClass::Permanent || attempt >= max_attempts {
                        return Err(err);
                    }
                    let exp_ms = self
                        .retry
                        .base_delay
                        .as_millis()
                        .saturating_mul(1u128 << (attempt - 1));
                    let delay = err.retry_after.unwrap_or_else(|| {
                        Duration::from_millis(u64::try_from(exp_ms).unwrap_or(u64::MAX))
                            .min(self.retry.max_delay)
                    });
                    tracing::warn!(
                        op = op_name,
                        attempt,
                        delay_ms = delay.as_millis(),
                        error = %err.message,
                        "retrying transient backend error"
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }
        Err(OpError::permanent(format!("{op_name} exhausted retries")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn retries_temporary_errors_and_succeeds() {
        let guard = BackendGuard::new(
            4,
            0,
            TimeoutPolicy::default(),
            RetryPolicy {
                max_attempts: 4,
                base_delay: Duration::from_millis(5),
                max_delay: Duration::from_millis(20),
            },
        );
        let calls = Arc::new(AtomicU32::new(0));
        let calls_c = Arc::clone(&calls);
        let val = guard
            .run("test_op", OpKind::Meta, move |_| {
                let c = Arc::clone(&calls_c);
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                    if n < 3 {
                        Err(OpError::temporary("transient 503"))
                    } else {
                        Ok(42)
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(val, 42);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn permanent_error_fails_immediately_without_retry() {
        let guard = BackendGuard::new(4, 0, TimeoutPolicy::default(), RetryPolicy::default());
        let calls = Arc::new(AtomicU32::new(0));
        let calls_c = Arc::clone(&calls);
        let err = guard
            .run("perm_op", OpKind::Meta, move |_| {
                let c = Arc::clone(&calls_c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>(OpError::permanent("404 not found"))
                }
            })
            .await
            .unwrap_err();
        assert_eq!(err.class, ErrorClass::Permanent);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn timeout_bounds_each_attempt_and_retries() {
        let guard = BackendGuard::new(
            2,
            0,
            TimeoutPolicy {
                meta_timeout: Duration::from_millis(25),
                io_timeout: Duration::from_secs(1),
            },
            RetryPolicy {
                max_attempts: 2,
                base_delay: Duration::from_millis(5),
                max_delay: Duration::from_millis(10),
            },
        );
        let calls = Arc::new(AtomicU32::new(0));
        let calls_c = Arc::clone(&calls);
        let res = guard
            .run("slow_meta", OpKind::Meta, move |attempt| {
                let c = Arc::clone(&calls_c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    if attempt == 1 {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                    }
                    Ok("recovered")
                }
            })
            .await
            .unwrap();
        assert_eq!(res, "recovered");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
