//! Context and its utilities of client

use std::{net::SocketAddr, time::Duration};

use chrono::{DateTime, Local};
use volo::{
    context::{Reusable, Role, RpcCx, RpcInfo},
    net::Addr,
    newtype_impl_context,
};

use crate::{client::Target, utils::macros::stat_impl};

/// RPC context of http client
///
/// `A` is the address type of the transport the client dials with; it defaults to [`SocketAddr`],
/// the address of the built-in TCP transport.
#[derive(Debug)]
pub struct ClientContext<A: Addr = SocketAddr>(pub(crate) RpcCx<ClientCxInner<A>, Config, A>);

impl<A> ClientContext<A>
where
    A: Addr,
{
    /// Create a new [`ClientContext`]
    pub fn new() -> Self {
        Self(RpcCx::new(
            RpcInfo::<Config, A>::with_role(Role::Client),
            ClientCxInner {
                target: Target::None,
                stats: ClientStats::default(),
            },
        ))
    }
}

impl<A> Default for ClientContext<A>
where
    A: Addr,
{
    fn default() -> Self {
        Self::new()
    }
}

newtype_impl_context!(ClientContext<A>, Config, 0);

impl<A> std::ops::Deref for ClientContext<A>
where
    A: Addr,
{
    type Target = RpcCx<ClientCxInner<A>, Config, A>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<A> std::ops::DerefMut for ClientContext<A>
where
    A: Addr,
{
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Inner details of [`ClientContext`]
#[derive(Debug)]
pub struct ClientCxInner<A: Addr = SocketAddr> {
    /// Target of the current request
    target: Target<A>,

    /// Statistics of client
    ///
    /// This is unstable now and may be changed in the future.
    pub stats: ClientStats,
}

impl<A> ClientCxInner<A>
where
    A: Addr,
{
    /// Get [`Target`] of current request context.
    pub fn target(&self) -> &Target<A> {
        &self.target
    }

    pub(crate) fn replace_target(&mut self, target: Target<A>) -> Target<A> {
        std::mem::replace(&mut self.target, target)
    }
}

/// Statistics of client
///
/// This is unstable now and may be changed in the future.
#[derive(Debug, Default, Clone)]
pub struct ClientStats {
    transport_start_at: Option<DateTime<Local>>,
    transport_end_at: Option<DateTime<Local>>,
}

impl ClientStats {
    stat_impl!(transport_start_at);
    stat_impl!(transport_end_at);
}

/// Configuration of the request
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Timeout of the current request
    pub timeout: Option<Duration>,
}

impl Config {
    /// Create a default [`Config`]
    #[inline]
    pub fn new() -> Self {
        Default::default()
    }

    /// Get current timeout of the request
    #[inline]
    pub fn timeout(&self) -> Option<&Duration> {
        self.timeout.as_ref()
    }

    /// Set timeout to the request
    #[inline]
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }
}

impl Reusable for Config {
    fn clear(&mut self) {
        self.timeout = None;
    }
}
