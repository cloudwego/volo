# CLAUDE.md - volo-shmipc

`volo-shmipc` adapts the external `shmipc` crate to volo's transport extension points. It is the
reference for adding a transport outside volo: nothing in volo or volo-thrift names shmipc.

## Directory Structure

```
volo-shmipc/src/
├── lib.rs       # Re-exports, READ_BUFFER_CAPACITY
├── addr.rs      # Address (Tcp/Unix/Client; a volo::net::Addr), ShmipcMakeTransport,
│                # per-address SessionManager cache, session socket backend
├── config.rs    # Config/SessionManagerConfig defaults and task-local overrides
├── conn.rs      # Stream/ReadHalf/WriteHalf (AsyncRead/AsyncWrite/AsyncExt, Connection),
│                # Listener/ListenerStream (Incoming, MakeIncoming)
└── helpers.rs   # Lifecycle (one per acquired stream, shared by the stream, its halves and
│                # handles; closes an unfinished stream on drop), ShmipcHelper (ConnHandle)
```

## How it plugs into volo

| volo extension point                 | volo-shmipc implementation                              |
| ------------------------------------ | ------------------------------------------------------- |
| `volo::net::Addr`                    | `Address` is the address type of shmipc clients/servers |
| `MakeTransport` (`Address`, `Conn`, `capabilities`) | `ShmipcMakeTransport`: own pool, no multiplex |
| `AsyncExt::Handle`                   | `ShmipcHelper` on `Stream`, `ReadHalf`, `WriteHalf`     |
| `ConnHandle`                         | `ShmipcHelper` (recycle, release read, close; idempotent) |
| `Connection`                         | `Stream` (peer address, split into halves)              |
| `Incoming` / `MakeIncoming`          | `ListenerStream` / `Address`, `Listener`                |

Compose with the built-in socket transport through `volo::net::dial::EitherMakeTransport`
(client) and `volo::net::EitherIncoming` (server); the composed address type is
`volo::net::Either<Address, std::net::SocketAddr>` (shmipc on the left, sockets on the right).

## Notes

- Unix only; on other targets the crate compiles to a stub (only `READ_BUFFER_CAPACITY`) so `cargo build --workspace` works everywhere.
- A stream is finished exactly once: recycled after a completed client call, closed explicitly, or
  closed when its last owner drops it unfinished. That last close is spawned on the current Tokio
  runtime; without one (process teardown) it is skipped.
- `Stream::poll_read` turns shmipc's end-of-stream error into a normal EOF; codecs never see it.
- Tests that open real shmipc sessions are Linux only (`tests/`).
- `READ_BUFFER_CAPACITY` must stay at least as large as volo-thrift's header probes; a test
  in `tests/capacity.rs` enforces it.
