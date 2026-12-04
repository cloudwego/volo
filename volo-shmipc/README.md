# volo-shmipc

Shared memory IPC ([shmipc](https://github.com/cloudwego/shmipc-rs)) transport for
[Volo](https://github.com/cloudwego/volo).

The crate plugs into Volo's transport extension points without touching Volo itself:

- `Address` is a shmipc peer address. It implements `volo::net::Addr`, so it is the address type of
  a client that dials shmipc and of a server that listens on it; a client that also reaches plain
  sockets uses `volo::net::Either<Address, std::net::SocketAddr>`.
- `ShmipcMakeTransport` dials shmipc addresses on the client. Compose it with a socket maker
  through `volo::net::dial::EitherMakeTransport`; call the volo-thrift client builder's
  `with_fallback(shmipc, socket)` to fall back to the socket only on acquisition failure.
  Each destination remains a separate pool key, and a shmipc address that failed to connect is
  skipped for a short cooldown (300 ms by default) before new requests try it again.
- `Address` (and `Listener`) implement `volo::net::MakeIncoming` for the server. Compose with
  `volo::net::EitherIncoming` to serve shmipc next to a plain socket.
- `ShmipcHelper` implements `volo::net::ext::ConnHandle`, which is how volo-thrift drives stream
  reuse, read-buffer release and close guards without naming shmipc.

Only Unix targets are supported; on other targets the crate compiles to a stub that exports nothing but `READ_BUFFER_CAPACITY`.
