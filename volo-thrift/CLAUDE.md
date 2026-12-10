# CLAUDE.md - volo-thrift

`volo-thrift` is the Thrift RPC implementation of the Volo project, providing high-performance async Thrift client and server. Core features include TTHeader protocol (CloudWeGo proprietary for Volo/Kitex interop), Framed transport, Binary/Compact protocols, connection pooling, multi-service routing, BizError support and optional multiplex mode. Transports are pluggable through volo (`MakeTransport`, `Incoming`, `ConnHandle`); shmipc lives in `volo-shmipc`. Every context, client and server is generic over the address type `A: Addr` of its transport, defaulting to `std::net::SocketAddr`, the address of the built-in TCP transport.

## Directory Structure

```
volo-thrift/src/
├── lib.rs              # Library entry, exports public API
├── error.rs            # Error types (ServerError, ClientError, BizError)
├── message.rs          # EntryMessage trait
├── message_wrapper.rs  # ThriftMessage wrapper
├── context.rs          # ClientContext, ServerContext, Config
├── protocol/           # Re-exports pilota protocol types
├── tracing.rs          # Tracing/Span provider
├── client/
│   ├── mod.rs          # ClientBuilder, Client, MessageService
│   ├── callopt.rs      # Call-time options (CallOpt)
│   └── layer/          # Client middleware (timeout)
├── server/
│   ├── mod.rs          # Server struct and core logic
│   ├── router.rs       # Multi-service router (Router)
│   ├── panic_handler.rs
│   └── layer/          # Server middleware (biz_error)
├── codec/
│   ├── mod.rs          # Encoder, Decoder, MakeCodec traits
│   └── default/        # DefaultMakeCodec, ZeroCopyEncoder/Decoder
│       ├── thrift.rs   # Thrift protocol encoding/decoding
│       ├── framed.rs   # Framed transport layer
│       ├── ttheader.rs # TTHeader protocol
│       └── multiservice.rs # Codec helpers for the Router-served services volo-build generates
└── transport/
    ├── dial.rs         # Acquire trait; TransportAcquirer, the single-address pool-aware acquirer
    ├── fallback.rs     # FallbackAcquireLayer / FallbackAcquirer: address fallback over Acquire
    ├── pingpong/       # Ping-Pong mode (default)
    ├── multiplex/      # Multiplex mode (feature: multiplex)
    └── pool/           # Connection pool
```

## Key Modules

### Client

`ClientBuilder` configures and constructs the `Client`. Key options:

- `rpc_timeout` (default 1s), `connect_timeout` (default 50ms), `read_write_timeout` (default 1s)
- `pool_config`, `discover`, `load_balance`, `with_fallback` / `fallback_cooldown`
- `layer_inner` / `layer_outer` for middleware

`Client` is designed for clone-and-use with low clone cost. `CallOpt` overrides config per call.

### Server and Router

`Server` supports `layer` / `layer_front` for middleware, `multiplex` mode (requires feature), and graceful shutdown via `register_shutdown_hook`.

`Router` enables multi-service hosting on a single server. Routing uses the `isn` (IDL Service Name) field in TTHeader. Services implement `NamedService` (provides `const NAME`) for routing support. The default service handles requests without a matching ISN.

### Context

`ClientContext<A = SocketAddr>` / `ServerContext<A = SocketAddr>` contain `RpcInfo<Config, A>` (caller, callee, method, config), `seq_id`, the message type (`message_type` on the client, `req_msg_type`/`msg_type` on the server), `stats`, `transport` info, and `idl_service_name` for routing. `Config` holds timeout settings. Both implement the `ThriftContext` trait. `A` is the address type of the client's transport (`ClientBuilder::make_transport`) or of the server's listener (`Server::run`). Contexts are recycled per thread through `ContextCache` (`CLIENT_CONTEXT_CACHE`), one list per context type.

### Codec Stack

Default codec: `TTHeader<Framed<Binary>>`

Available configurations:
- `DefaultMakeCodec::framed()` -- `Framed<Binary>`
- `DefaultMakeCodec::ttheader_framed()` -- `TTHeader<Framed<Binary>>`
- `DefaultMakeCodec::buffered()` -- Pure Binary (no framing)

### TTHeader Protocol

CloudWeGo proprietary protocol supporting:
- Metadata propagation (persistent/transient/backward)
- RPC timeout passing
- Business error passing (biz-status, biz-message, biz-extra)
- Connection reset notification (crrst)
- IDL service name (isn) for multi-service routing

### Transport Modes

- **Ping-Pong (default):** One request per connection at a time; next request waits for current to complete.
- **Multiplex (feature: `multiplex`):** Concurrent requests on a single connection, matched by sequence number. A transport that cannot multiplex (e.g. shmipc) is rejected: by the client before dialing, through `MakeTransport::capabilities(&addr).supports_multiplex` (a `ClientError::Connect`, so a fallback may apply), and by the server, which closes an accepted connection whose `ConnHandle::supports_multiplex` is false.

### Connection Pool

Based on hyper connection pool design. Defaults: `max_idle_per_key` = 10240, `timeout` = 15 seconds.

### Error Types

- `ServerError`: `Application(ApplicationException)` | `Biz(BizError)`
- `ClientError`: `Application(ApplicationException)` | `Connect(TransportException)` (acquisition failed before the request was sent; the only error the load-balance retry and the fallback acquirer act on) | `Transport(TransportException)` | `Protocol(ProtocolException)` | `Biz(BizError)`
- `BizError`: Business error with `status_code`, `status_message`, and optional `extra` map, passed via TTHeader.

## Feature Flags

| Feature            | Description                                                           |
| ------------------ | --------------------------------------------------------------------- |
| `multiplex`        | Enable multiplex mode (unstable, no backward compatibility guarantee) |
| `unsafe-codec`     | Use unsafe codec for better performance (may cause UB)                |
| `unsafe_unchecked` | Use `unwrap_unchecked` instead of `unwrap`                            |

## Architecture Layer Structure

**Client:** `OuterLayers -> Timeout -> LoadBalance -> InnerLayers -> Transport`, where the transport client acquires its connection through `FallbackAcquirer -> TransportAcquirer` before it encodes and sends the request

**Server:** `Layers -> BizErrorLayer -> Service`

## Notes

1. **Users should not use volo-thrift directly**: Use code generated by `volo-build`
2. **TTHeader is a proprietary protocol**: Only for Volo/Kitex inter-service communication
3. **Multiplex mode is unstable**: May change in future versions
4. **unsafe-codec is risky**: May cause undefined behavior
5. **Transport lifecycle is generic**: volo-thrift never names a transport; it drives `volo::net::ext::ConnHandle` (recycle after a completed call, read release) and `MakeTransport::capabilities` (own pool, multiplex); a failed or cancelled call drops its connection, which the transport closes if it was not recycled. Serve two transports with `volo::net::EitherIncoming`, dial two with `volo::net::dial::EitherMakeTransport`; the composed address type is `volo::net::Either<L, R>`. For fallback, call `ClientBuilder::with_fallback(primary, fallback)` (after `make_transport`): a request addressed to the primary acquires its connection from the fallback when none can be acquired from the primary (`FallbackAcquirer` around `TransportAcquirer::acquire`, before anything is sent, so a request is never sent twice), each attempt is pooled under its own address, `callee.address` is left at the address tried last, the connect stat (`make_transport_start_at`/`end_at`) spans every attempt, and `fallback_cooldown` (300 ms by default, `None` to probe every request) skips a primary that just failed to connect
6. **Address types are static**: `ClientBuilder` is typed by `MkT::Address`, so call `make_transport` before `address`, `discover` or `load_balance` (an address already set is kept only when the new transport has the same address type; otherwise `make_transport` panics with instructions). `CallOpt<A>` follows the client's address type. `Server<.., A>::run` requires a listener whose connections report peers of type `A`. Generated code (volo-build) is generic over `A`: `HelloServiceClient<A = SocketAddr>`, and the generated server impls serve any `ServerContext<A>`. Unix sockets come from `volo-unixsocket` (`UnixMakeTransport` / `UnixAddr`), TLS from `volo::net::tls::TlsMakeTransport` / `TlsIncoming`
