use std::time::Duration;

use chrono::{DateTime, Local};
use paste::paste;
pub use volo::context::*;
use volo::newtype_impl_context;

use crate::codec::{CodecLimits, compression::CompressionEncoding};

/// An absolute RPC deadline on the local monotonic clock.
///
/// Store this in request extensions when a relative timeout is received, so
/// middleware and downstream calls cannot restart the budget after queueing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deadline(tokio::time::Instant);

impl Deadline {
    pub fn new(instant: tokio::time::Instant) -> Self {
        Self(instant)
    }

    pub fn instant(self) -> tokio::time::Instant {
        self.0
    }

    pub fn remaining(self) -> Duration {
        self.0
            .saturating_duration_since(tokio::time::Instant::now())
    }

    pub fn is_expired(self) -> bool {
        self.0 <= tokio::time::Instant::now()
    }
}

macro_rules! stat_impl {
    ($t: ident) => {
        paste! {
            #[inline]
            pub fn $t(&self) -> Option<DateTime<Local>> {
                self.$t
            }

            #[doc(hidden)]
            #[inline]
            pub fn [<set_$t>](&mut self, t: DateTime<Local>) {
                self.$t = Some(t)
            }

            #[inline]
            pub fn [<record_ $t>](&mut self) {
                self.$t = Some(Local::now())
            }
        }
    };
}

#[derive(Debug, Default, Clone)]
pub struct ClientStats {
    make_transport_start_at: Option<DateTime<Local>>,
    make_transport_end_at: Option<DateTime<Local>>,
}

impl ClientStats {
    stat_impl!(make_transport_start_at);
    stat_impl!(make_transport_end_at);

    #[inline]
    pub fn reset(&mut self) {
        self.make_transport_start_at = None;
        self.make_transport_end_at = None;
    }
}

#[derive(Debug, Default, Clone)]
pub struct ServerStats {
    process_start_at: Option<DateTime<Local>>,
    process_end_at: Option<DateTime<Local>>,
}

impl ServerStats {
    stat_impl!(process_start_at);
    stat_impl!(process_end_at);

    #[inline]
    pub fn reset(&mut self) {
        self.process_start_at = None;
        self.process_end_at = None;
    }
}

#[derive(Debug, Clone, Default)]
pub struct ClientCxInner {
    pub stats: ClientStats,
}

/// A context for client to pass information such as `RpcInfo` and `Config` between middleware
/// during the rpc call lifecycle.
pub struct ClientContext(pub(crate) RpcCx<ClientCxInner, Config>);

newtype_impl_context!(ClientContext, Config, 0);

impl ClientContext {
    pub fn new(ri: RpcInfo<Config>) -> Self {
        Self(RpcCx::new(
            ri,
            ClientCxInner {
                stats: ClientStats::default(),
            },
        ))
    }
}

impl Default for ClientContext {
    fn default() -> Self {
        Self::new(RpcInfo::with_role(Role::Client))
    }
}

impl std::ops::Deref for ClientContext {
    type Target = RpcCx<ClientCxInner, Config>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ClientContext {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[derive(Debug, Clone, Default)]
pub struct ServerCxInner {
    pub stats: ServerStats,
}

/// A context for server to pass information such as `RpcInfo` and `Config` between middleware
/// during the rpc call lifecycle.
pub struct ServerContext(pub(crate) RpcCx<ServerCxInner, Config>);

newtype_impl_context!(ServerContext, Config, 0);

impl Default for ServerContext {
    fn default() -> Self {
        Self(RpcCx::new(
            RpcInfo::with_role(Role::Server),
            Default::default(),
        ))
    }
}

impl std::ops::Deref for ServerContext {
    type Target = RpcCx<ServerCxInner, Config>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ServerContext {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Default, Debug, Clone)]
pub struct Config {
    pub(crate) rpc_timeout: Option<Duration>,
    /// Amount of time to wait connecting.
    pub(crate) connect_timeout: Option<Duration>,
    /// Amount of time to wait reading.
    pub(crate) read_timeout: Option<Duration>,
    /// Amount of time to wait reading response.
    pub(crate) write_timeout: Option<Duration>,

    pub(crate) accept_compressions: Option<Vec<CompressionEncoding>>,
    pub(crate) send_compressions: Option<Vec<CompressionEncoding>>,
    pub(crate) codec_limits: Option<CodecLimits>,
    pub(crate) unsafe_codec: Option<bool>,
    pub(crate) stream_hook: Option<crate::streaming::HookFactory>,
}

impl Reusable for Config {
    fn clear(&mut self) {
        self.rpc_timeout = None;
        self.connect_timeout = None;
        self.read_timeout = None;
        self.write_timeout = None;
        self.codec_limits = None;
        self.unsafe_codec = None;
        self.stream_hook = None;
        if let Some(v) = self.accept_compressions.as_mut() {
            v.clear();
        }
        if let Some(v) = self.send_compressions.as_mut() {
            v.clear();
        }
    }
}

impl Config {
    pub fn merge(&mut self, other: Self) {
        if other.unsafe_codec.is_some() {
            self.unsafe_codec = other.unsafe_codec;
        }
        if other.stream_hook.is_some() {
            self.stream_hook = other.stream_hook;
        }
        if let Some(limits) = other.codec_limits {
            self.codec_limits = Some(limits);
        }
        if let Some(t) = other.rpc_timeout {
            self.rpc_timeout = Some(t);
        }
        if let Some(t) = other.connect_timeout {
            self.connect_timeout = Some(t);
        }
        if let Some(t) = other.read_timeout {
            self.read_timeout = Some(t);
        }
        if let Some(t) = other.write_timeout {
            self.write_timeout = Some(t);
        }
        if let Some(e) = other.accept_compressions {
            self.accept_compressions = Some(e);
        }
        if let Some(e) = other.send_compressions {
            self.send_compressions = Some(e);
        }
    }

    #[inline]
    pub fn rpc_timeout(&self) -> Option<Duration> {
        self.rpc_timeout
    }

    /// Whether this configuration enables the optimized Thrift encoder (enabled by default with
    /// `unsafe-codec`).
    pub fn unsafe_codec(&self) -> bool {
        cfg!(feature = "unsafe-codec") && self.unsafe_codec.unwrap_or(true)
    }

    pub fn set_unsafe_codec(&mut self, enabled: Option<bool>) {
        self.unsafe_codec = enabled;
    }

    pub fn codec_limits(&self) -> Option<CodecLimits> {
        self.codec_limits
    }

    pub fn set_codec_limits(&mut self, limits: Option<CodecLimits>) {
        self.codec_limits = limits;
    }

    /// Sets the rpc timeout.
    ///
    /// This can be set both by the client builder and the CallOpt.
    #[inline]
    pub fn set_rpc_timeout(&mut self, rpc_timeout: Option<Duration>) {
        self.rpc_timeout = rpc_timeout;
    }

    #[inline]
    pub fn rpc_timeout_or_default(&self) -> Duration {
        self.rpc_timeout.unwrap_or(DEFAULT_RPC_TIMEOUT)
    }
}

#[cfg(test)]
mod codec_config_tests {
    use super::*;

    #[test]
    fn codec_default_survives_merge_and_explicit_disable_until_context_reuse() {
        let mut config = Config::default();
        assert_eq!(config.unsafe_codec(), cfg!(feature = "unsafe-codec"));
        let mut disabled = Config::default();
        disabled.set_unsafe_codec(Some(false));
        config.merge(disabled);
        config.merge(Config::default());
        assert!(!config.unsafe_codec());
        config.clear();
        assert_eq!(config.unsafe_codec(), cfg!(feature = "unsafe-codec"));
        config.set_unsafe_codec(Some(true));
        assert_eq!(config.unsafe_codec(), cfg!(feature = "unsafe-codec"));
        config.set_unsafe_codec(Some(false));
        config.set_unsafe_codec(None);
        assert_eq!(config.unsafe_codec(), cfg!(feature = "unsafe-codec"));
    }
}
