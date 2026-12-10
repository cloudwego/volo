//! Utilities of Volo-HTTP.

#[cfg(any(feature = "client", feature = "server"))]
use std::net::SocketAddr;

#[cfg(any(feature = "client", feature = "server"))]
use volo::net::Addr;

pub mod consts;
#[cfg(feature = "cookie")]
pub mod cookie;
mod extension;
#[cfg(feature = "json")]
pub(crate) mod json;
#[cfg(feature = "client")]
pub(crate) mod lazy;
pub(crate) mod macros;
#[cfg(test)]
pub mod test_helpers;

pub use self::extension::Extension;

/// The socket address behind an address of a context's address type `A`, when `A` is
/// [`SocketAddr`](std::net::SocketAddr) itself. A transport outside volo has an address type of
/// its own, which carries no socket address.
#[cfg(feature = "server")]
pub(crate) fn socket_addr_of<A>(addr: &A) -> Option<SocketAddr>
where
    A: Addr,
{
    (addr as &dyn std::any::Any)
        .downcast_ref::<SocketAddr>()
        .copied()
}

/// A socket address as an address of type `A`, when `A` is [`SocketAddr`](std::net::SocketAddr)
/// itself.
#[cfg(feature = "client")]
pub(crate) fn address_from_socket_addr<A>(sa: SocketAddr) -> Option<A>
where
    A: Addr,
{
    (&sa as &dyn std::any::Any).downcast_ref::<A>().cloned()
}
