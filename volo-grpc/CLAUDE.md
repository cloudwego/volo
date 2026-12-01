# CLAUDE.md - volo-grpc

## Overview

`volo-grpc` is the gRPC implementation of the Volo framework, providing async gRPC client and server based on HTTP/2 (hyper). Supports unary, client streaming, server streaming, and bidirectional streaming calls with gzip/zlib/zstd compression, gRPC-Web, and TLS.

**Documentation:** https://docs.rs/volo-grpc

## Directory Structure

```
volo-grpc/src/
├── lib.rs              # Public API exports
├── body.rs             # BoxBody type
├── codegen.rs          # Code generation helpers
├── context.rs          # ClientContext, ServerContext (RpcInfo, stats, extensions)
├── message.rs          # RecvEntryMessage, SendEntryMessage traits (message streams <-> HTTP bodies)
├── request.rs          # Request<T> wrapper (metadata + message/Streaming)
├── response.rs         # Response<T> wrapper (metadata + message/Streaming)
├── status.rs           # gRPC Status (code, message, details, metadata) and Code enum
├── tracing.rs          # Span provider
├── client/             # ClientBuilder, Client ("clone and use" pattern)
│   ├── callopt.rs      # Per-call options (CallOpt)
│   ├── dns.rs          # DNS resolution
│   ├── meta.rs         # MetaService (metadata handling)
│   └── layer/timeout.rs
├── server/             # Server, Router, ServiceBuilder, NamedService
│   ├── router.rs       # Multi-service routing
│   ├── service.rs      # ServiceBuilder::new(svc).build()
│   ├── incoming.rs     # Connection acceptance
│   ├── meta.rs         # MetaService
│   └── layer/timeout.rs
├── codec/              # Codec trait, encode/decode, compression (gzip/zlib/zstd)
├── metadata/           # MetadataMap, MetadataKey, MetadataValue (binary keys use `-bin` suffix)
├── layer/              # Shared layers: loadbalance, grpc_timeout, grpc_web, user_agent, CORS
└── transport/          # ClientTransport over the client's MakeTransport; Connector + AddrRegistry
                        #   (TLS config types live in volo::net::tls)
```

## Key Components

**Client** -- `ClientBuilder` configures: `rpc_timeout`, `connect_timeout`, `discover`, `load_balance`, `layer_inner`/`layer_inner_front`/`layer_outer`/`layer_outer_front`, `send_compressions`/`accept_compressions`, `make_transport` (the `volo::net::dial::MakeTransport` to dial with; fixes the client's address type `A`, `std::net::SocketAddr` by default) and `tls_config` (wraps the transport in `TlsMakeTransport`). hyper's connector only sees the request URI, so `transport::ClientTransport` registers the target address under the URI authority for the duration of each request (`AddrRegistry`) and the connector looks it up. hyper pools connections by that authority beyond the request, so the authority must identify the address value: a `SocketAddr` is its own authority, any other address type is hex-encoded together with its hash (`Either::Left(a)` and `Either::Right(a)` print alike but are different peers).

**Server** -- Built on hyper HTTP/2. Methods: `add_service`, `layer`/`layer_front`/`layer_tower`, `run`/`run_with_shutdown`, `tls_config` (serves through `volo::net::tls::TlsIncoming`), plus HTTP/2 tuning options. `Server<IL, OL, SP, A>`, `Router<B, A>`, `ServerContext<A>` and `ClientContext<A>` are generic over the address type of the listener/transport; `run` accepts any `MakeIncoming` whose connections report peers of type `A` (TCP `SocketAddr`, `volo-unixsocket`'s `UnixAddr`, or `Either` of both). The peer address reaches `MetaService` as a typed request extension; the remote-address header sets the caller (server) or callee (client) address only for `SocketAddr` contexts (`Endpoint::set_socket_addr`) and stays in the metadata for any other context, so a layer over another address type can apply it itself.

**Router** -- Supports multiple gRPC services via `add_service`:

```rust
Server::new()
    .add_service(ServiceBuilder::new(service_a).build())
    .add_service(ServiceBuilder::new(service_b).build())
    .run(addr).await?;
```

**NamedService** -- Services implement this trait (provides `const NAME`) for routing.

**Codec** -- Encoder/Decoder abstraction. Compression: gzip and zlib enabled by default, zstd optional.

**Metadata** -- `MetadataMap` stores key-value pairs. Binary keys use `-bin` suffix.

## Feature Flags

| Feature               | Description              |
| --------------------- | ------------------------ |
| `default`             | Enables gzip and zlib    |
| `gzip`                | gzip compression         |
| `zlib`                | zlib compression         |
| `zstd`                | zstd compression         |
| `compress`            | Compression base support |
| `rustls`              | Rustls TLS               |
| `native-tls`          | Native TLS               |
| `native-tls-vendored` | Vendored Native TLS      |
| `grpc-web`            | gRPC-Web support         |

## HTTP/2 Configuration Options

Server HTTP/2 settings:

- `http2_init_stream_window_size` / `http2_init_connection_window_size` (default 1MB)
- `http2_adaptive_window`
- `http2_max_concurrent_streams`
- `http2_keepalive_interval` (disabled by default) / `http2_keepalive_timeout` (default 20s)
- `http2_max_frame_size`
- `http2_max_send_buf_size`
- `http2_max_header_list_size` (default 16MB)
- `accept_http1`: Accept HTTP/1 (required for gRPC-Web)

## Notes

1. **Users should not use volo-grpc directly**: Use code generated by `volo-build`
2. **gRPC-Web requires additional configuration**: Enable `grpc-web` feature and set `accept_http1(true)`
3. **Compression is optional**: gzip and zlib enabled by default, zstd requires manual enabling
4. **TLS requires backend selection**: rustls or native-tls
