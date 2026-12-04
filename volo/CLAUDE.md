# CLAUDE.md - Volo Core Crate

## Overview

`volo` is the core foundation library providing shared abstractions (service discovery, load balancing, network transport, context management) used by `volo-thrift`, `volo-grpc`, and `volo-http`.

## Directory Structure

```
volo/src/
├── lib.rs              # Library entry, exports public API
├── client.rs           # Client service trait definitions (ClientService, OneShotService, MkClient)
├── context.rs          # RPC context and metadata (RpcCx, RpcInfo, Endpoint, Role), generic over
│                       #   the address type `A: Addr` (default `std::net::SocketAddr`)
├── hack.rs             # Unsafe optimization tools (conditional compilation)
├── macros.rs           # Utility macro definitions
│
├── catch_panic/        # Panic capture layer for services
├── discovery/          # Service discovery (Discover trait, Instance, StaticDiscover)
├── hotrestart/         # Hot restart support (Unix only)
│
├── loadbalance/        # Load balancing
│   ├── mod.rs          # LoadBalance trait, LbConfig
│   ├── layer.rs        # LoadBalanceLayer (motore Layer)
│   ├── error.rs        # LoadBalanceError (Retry, Discover, MissRequestHash)
│   ├── random.rs       # WeightedRandomBalance
│   └── consistent_hash.rs  # ConsistentHashBalance (requires RequestHash)
│
├── net/                # Network transport layer
│   ├── mod.rs          # Addr (any address type: Clone + Eq + Hash + Debug + Display + ...),
│   │                   #   favor_dual_stack
│   ├── conn.rs         # Connection trait; Conn (the built-in TCP connection, tokio halves)
│   ├── dial.rs         # Client connection establishment (MakeTransport, TransportCapabilities,
│   │                   #   DefaultMakeTransport over TCP, EitherMakeTransport)
│   ├── either.rs       # Either<L, R>: connection, half or handle of one of two transports
│   ├── ext.rs          # AsyncExt (IO readiness, connection lifecycle handle), ConnHandle
│   ├── incoming.rs     # Server connection acceptance (MakeIncoming, Incoming, EitherIncoming)
│   ├── probe.rs        # IPv4/IPv6 network probing
│   └── tls/            # TLS as a transport layer: TlsConnector/TlsAcceptor, TlsStream<IO>,
│                       #   TlsConn<C>, TlsMakeTransport<MkT> (client), TlsIncoming<I> (server)
│
└── util/
    ├── mod.rs          # Ref<'a, B> - borrowed reference or Arc
    ├── buf_reader.rs   # BufReader with compact() and fill_buf_at_least()
    └── remote_error.rs # Remote connection error detection
```

## Key Modules

### Service Discovery (`discovery`)

`Discover` trait for resolving service endpoints to instances; its `Address` associated type is the address type of the instances it returns. Built-in implementations: `StaticDiscover<A>`, `WeightedStaticDiscover<A>`, `DummyDiscover<A>` (all default to `SocketAddr`).

### Load Balancing (`loadbalance`)

`LoadBalance<D>` trait for selecting instances, over the discover's address type. Strategies: `WeightedRandomBalance<K, A>`, `ConsistentHashBalance<K, A>`. Applied via `LoadBalanceLayer`, whose retry (`retry_count`) tries the next instance only after a connection-acquisition failure unless the balancer overrides `should_retry`. `MkLbLayer<A>` builds the layer for a client's address type; `DefaultLbConfig` is the configuration of a client given none (no discovery, weighted random) and fits any address type.

### Context (`context`)

`RpcCx<I, Config, A = SocketAddr>` wraps `RpcInfo<Config, A>` (role, method, caller/callee `Endpoint<A>`s). `Context` has `type Address: Addr`. `newtype_impl_context!(Cx<A>, Config, 0)` implements `Context` for a newtype generic over the address type. `Endpoint::set_socket_addr` applies a header-carried `SocketAddr` only when `A` is `SocketAddr` and reports whether it did, so a protocol crate can keep the header for other address types.

### Network (`net`)

Volo provides a unified transport abstraction that allows different transport implementations to work with the protocol crates through common interfaces.

- Address (Addr): A trait implemented by all transport address types. It is automatically implemented for types satisfying the required bounds: `Clone + Eq + Hash + Debug + Display + Send + Sync + Unpin + 'static`.
- Built-in TCP transport: Uses `std::net::SocketAddr` as its address type and `Conn` as its connection type. The default transport maker is `DefaultMakeTransport`, and the listener is `DefaultIncoming`.
- Custom transports: External transports can define their own address and connection types, implement `MakeTransport` and `Incoming`, and integrate with Volo's transport abstraction.
- Transport composition: `EitherMakeTransport` and `EitherIncoming` allow custom transports to be composed with built-in transports. The resulting address type is `Either<L, R>`, which also implements `Addr`.
- TLS support: `TlsMakeTransport<MkT>` and `TlsIncoming<I>` wrap existing transport makers and listeners, producing `TlsConn<C>` while preserving the underlying transport's address type.
- Connection lifecycle: Protocol crates manage connection lifecycle through `ConnHandle` and `TransportCapabilities`, without depending on transport-specific connection implementations. Transports are responsible for releasing their resources when connections are no longer in use.

`volo-shmipc` and `volo-unixsocket` provide reference implementations of custom transports.

### Hot Restart (`hotrestart`, Unix only)

Zero-downtime restarts via Unix Domain Socket. Parent passes listening socket FDs to child process via `SCM_RIGHTS`, then child signals parent to terminate. Global instance: `DEFAULT_HOT_RESTART`.

### Panic Capture (`catch_panic`)

Layer that catches panics in service calls. `Handler` trait defines custom panic handling. `PanicInfo` provides message, location, and stack trace.

## Important Notes

- **`VOLO_ENABLE_REMOTE_CLOSED_ERROR_LOG`**: Environment variable that controls whether remote connection closed errors are logged (see `util/remote_error.rs`).
- **`volo_unreachable!()`**: Macro that becomes `unreachable_unchecked()` when the `unsafe_unchecked` feature is enabled; otherwise a normal `unreachable!()`.
- **`new_type!`**: Macro for defining newtype wrappers with common trait implementations.
- **`volo::spawn()`**: Spawns a tokio task that automatically derives `metainfo` context.

## Feature Flags

| Feature               | Description                                               |
| --------------------- | --------------------------------------------------------- |
| `unsafe_unchecked`    | Use `unwrap_unchecked` instead of `unwrap` (optimization) |
| `tls` / `rustls`      | Equivalent to `rustls-aws-lc-rs`                          |
| `rustls-aws-lc-rs`    | Rustls with AWS LC crypto backend                         |
| `rustls-ring`         | Rustls with Ring crypto backend                           |
| `native-tls`          | System native TLS (OpenSSL/Secure Transport/SChannel)     |
| `native-tls-vendored` | Use vendored OpenSSL                                      |

No default features are enabled.
