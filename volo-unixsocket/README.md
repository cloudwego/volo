# volo-unixsocket

Unix domain socket transport for [Volo](https://github.com/cloudwego/volo).

Volo's built-in socket transport is TCP. This crate adds Unix domain sockets as a transport of
their own, built on Volo's transport extension points exactly like a third-party transport:

- `UnixAddr` is the peer address. It implements `volo::net::Addr`, so it is the address type of a
  client that dials Unix sockets and of a server that listens on one; a client that also reaches
  TCP uses `volo::net::Either<UnixAddr, std::net::SocketAddr>`.
- `UnixMakeTransport` dials it on the client. Compose it with the default maker through
  `volo::net::dial::EitherMakeTransport` to reach TCP as well.
- `UnixAddr` and `UnixListener` implement `volo::net::MakeIncoming` for the server; compose with
  `volo::net::EitherIncoming` to serve a Unix socket next to TCP.

`volo-thrift` does not depend on this crate: an application that wants Unix sockets adds it. Only
Unix targets are supported; on other targets the crate compiles to nothing.
