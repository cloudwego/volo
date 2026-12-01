use std::{net::SocketAddr, time::Duration};

use chrono::{DateTime, Local};
use paste::paste;
pub use volo::context::*;
use volo::{net::Addr, newtype_impl_context};

use crate::codec::compression::CompressionEncoding;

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
///
/// `A` is the address type of the transport the client dials with; it defaults to [`SocketAddr`],
/// the address of the built-in socket transport, and is fixed by the client builder's
/// `make_transport`.
pub struct ClientContext<A: Addr = SocketAddr>(pub(crate) RpcCx<ClientCxInner, Config, A>);

newtype_impl_context!(ClientContext<A>, Config, 0);

impl<A> ClientContext<A>
where
    A: Addr,
{
    pub fn new(ri: RpcInfo<Config, A>) -> Self {
        Self(RpcCx::new(
            ri,
            ClientCxInner {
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
        Self::new(RpcInfo::with_role(Role::Client))
    }
}

impl<A> std::ops::Deref for ClientContext<A>
where
    A: Addr,
{
    type Target = RpcCx<ClientCxInner, Config, A>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<A> std::ops::DerefMut for ClientContext<A>
where
    A: Addr,
{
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
///
/// `A` is the address type of the transport the server listens on; it defaults to [`SocketAddr`],
/// the address of the built-in socket transport, and is fixed by the listener passed to
/// `Server::run`.
pub struct ServerContext<A: Addr = SocketAddr>(pub(crate) RpcCx<ServerCxInner, Config, A>);

newtype_impl_context!(ServerContext<A>, Config, 0);

impl<A> Default for ServerContext<A>
where
    A: Addr,
{
    fn default() -> Self {
        Self(RpcCx::new(
            RpcInfo::with_role(Role::Server),
            Default::default(),
        ))
    }
}

impl<A> std::ops::Deref for ServerContext<A>
where
    A: Addr,
{
    type Target = RpcCx<ServerCxInner, Config, A>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<A> std::ops::DerefMut for ServerContext<A>
where
    A: Addr,
{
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
}

impl Reusable for Config {
    fn clear(&mut self) {
        self.rpc_timeout = None;
        self.connect_timeout = None;
        self.read_timeout = None;
        self.write_timeout = None;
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
