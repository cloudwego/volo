//! Unix domain socket transport for volo.
//!
//! volo's built-in socket transport is TCP. This crate adds Unix domain sockets as a transport of
//! their own, through the same extension points a transport outside volo uses, so it is the second
//! reference implementation next to `volo-shmipc` and shows the pattern on the simplest possible
//! transport:
//!
//! - [`UnixAddr`] is the peer address. It implements [`volo::net::Addr`], so it is the address type
//!   of a client that dials Unix sockets and of a server that listens on one. A client that also
//!   reaches TCP uses `volo::net::Either<UnixAddr, std::net::SocketAddr>`.
//! - [`UnixMakeTransport`] dials it on the client. Compose it with the default maker through
//!   [`volo::net::dial::EitherMakeTransport`] to reach TCP as well.
//! - [`UnixAddr`] and [`UnixListener`] implement [`volo::net::MakeIncoming`] for the server;
//!   [`UnixIncoming`] is the [`volo::net::incoming::Incoming`] they produce. Compose with
//!   [`volo::net::EitherIncoming`] to serve a Unix socket next to TCP.
//! - The halves carry no connection lifecycle of their own (`Handle = ()`): a Unix socket is pooled
//!   by the protocol layer like a TCP socket.
//!
//! Listeners take part in volo's hot restart through
//! [`volo::net::incoming::bind_unix_listener`]. Only Unix targets are supported; on other targets
//! the crate compiles to nothing.
#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(unix)]
mod addr;
#[cfg(unix)]
mod conn;
#[cfg(unix)]
mod dial;
#[cfg(unix)]
mod incoming;

#[cfg(unix)]
pub use self::{
    addr::UnixAddr,
    conn::{UnixConn, UnixReadHalf, UnixWriteHalf},
    dial::UnixMakeTransport,
    incoming::{UnixIncoming, UnixListener},
};
