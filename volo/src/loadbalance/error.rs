use motore::BoxError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum LoadBalanceError {
    #[error("load balance retry reaches end")]
    Retry,
    #[error("load balance discovery error: {0:?}")]
    Discover(#[from] BoxError),
    #[error("missing 'request_hash' for consistent hash load balancer")]
    MissRequestHash,
}

/// How the load-balance layer may react to an error.
///
/// `LoadBalanceLayer` retries only when [`should_retry`](super::LoadBalance::should_retry) allows
/// it, which by default is [`is_connect_failure`](Self::is_connect_failure): the failure happened
/// before the request was sent, so trying the next instance cannot send it twice. An error type
/// that only overrides [`retryable`](Self::retryable) is never retried by the layer.
pub trait Retryable {
    /// Whether the failure happened before an RPC request was sent.
    fn is_connect_failure(&self) -> bool {
        false
    }

    fn retryable(&self) -> bool {
        false
    }
}
