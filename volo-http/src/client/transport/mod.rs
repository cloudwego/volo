//! HTTP transport related utilities

mod connector;
#[cfg(feature = "http1")]
pub mod http1;
#[cfg(feature = "http2")]
pub mod http2;
pub(crate) mod pool;
pub mod protocol;
