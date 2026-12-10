//! Shared memory IPC ([shmipc](https://github.com/cloudwego/shmipc-rs)) transport for volo.
//!
//! The crate uses volo's transport extension points only, so it serves as the reference for
//! adding a transport outside volo:
//!
//! - [`Address`] is the shmipc peer address. It implements [`volo::net::Addr`], so it is the
//!   address type of a client that dials shmipc and of a server that listens on it; a client that
//!   also reaches plain sockets uses `volo::net::Either<Address, std::net::SocketAddr>`.
//! - [`ShmipcMakeTransport`] dials shmipc addresses on the client. Compose it with another maker
//!   through [`volo::net::dial::EitherMakeTransport`] to also reach plain sockets, and use
//!   `ClientBuilder::with_fallback` in volo-thrift for acquisition-only fallback to the socket.
//! - [`Address`] and [`Listener`] implement [`volo::net::MakeIncoming`] for the server. Compose
//!   with [`volo::net::EitherIncoming`] to serve shmipc next to a plain socket.
//! - [`ShmipcHelper`] implements [`volo::net::ext::ConnHandle`], which is how volo-thrift recycles
//!   streams and releases read buffers without naming shmipc. A stream dropped before it was
//!   recycled or closed is closed by this crate, so no protocol path can leak one.
//!
//! Only Unix targets are supported; on other targets the crate compiles to a stub that exports
//! nothing but [`READ_BUFFER_CAPACITY`].
#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(unix)]
pub mod addr;
#[cfg(unix)]
pub mod config;
#[cfg(unix)]
pub mod conn;
#[cfg(unix)]
mod helpers;

/// Read buffer capacity the thrift codec uses in front of a shmipc stream. Payloads arrive from
/// shared memory, so the intermediate buffer only has to cover protocol probing; it must stay at
/// least as large as the longest header probe of the built-in codecs.
pub const READ_BUFFER_CAPACITY: usize = 512;

#[cfg(unix)]
pub use self::{
    addr::{Address, ShmipcMakeTransport},
    conn::{Listener, ListenerStream, ReadHalf, Stream, WriteHalf},
    helpers::ShmipcHelper,
};
