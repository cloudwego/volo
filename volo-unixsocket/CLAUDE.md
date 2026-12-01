# CLAUDE.md - volo-unixsocket

`volo-unixsocket` provides Unix domain sockets as a transport outside volo's core, through the same
extension points `volo-shmipc` uses. volo's built-in socket transport is TCP only; no protocol crate
(volo-thrift, volo-grpc, volo-http) depends on this crate, applications that want Unix sockets add
it: `UnixMakeTransport` through a client builder's `make_transport`, `UnixAddr` as the listener
passed to a server's `run`.

## Directory Structure

```
volo-unixsocket/src/
├── lib.rs        # Re-exports
├── addr.rs       # UnixAddr (a volo::net::Addr): path identity, unnamed sockets equal,
│                 # Linux abstract names
├── conn.rs       # UnixConn (Connection + AsyncRead/AsyncWrite, so gRPC/HTTP use it whole),
│                 # UnixReadHalf/UnixWriteHalf (AsyncRead/AsyncWrite/AsyncExt) for the thrift codec
├── dial.rs       # UnixMakeTransport (MakeTransport<Address = UnixAddr, Conn = UnixConn>)
└── incoming.rs   # UnixListener, UnixIncoming (Incoming), MakeIncoming for UnixAddr / UnixListener
```

## How it plugs into volo

| volo extension point          | volo-unixsocket implementation                                   |
| ----------------------------- | ---------------------------------------------------------------- |
| `volo::net::Addr`             | `UnixAddr`                                                       |
| `MakeTransport`               | `UnixMakeTransport`: pooled by the protocol layer, `Handle = ()` |
| `Connection`                  | `UnixConn` (peer address, split into halves)                     |
| `Incoming` / `MakeIncoming`   | `UnixIncoming` / `UnixAddr`, `UnixListener`                      |
| hot restart                   | `volo::net::incoming::bind_unix_listener`                        |

Compose with TCP through `volo::net::dial::EitherMakeTransport` (client) and
`volo::net::EitherIncoming` (server); the composed address type is
`volo::net::Either<UnixAddr, std::net::SocketAddr>`, Unix on the left, TCP on the right.

## Notes

- Unix only; the crate is empty on other targets so `cargo build --workspace` works everywhere.
- `tests/thrift.rs` runs volo-thrift over a Unix socket alone and composed with TCP; it runs on
  any Unix, including macOS.
