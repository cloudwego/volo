# CLAUDE.md - Volo Workspace

For detailed per-crate documentation, see the CLAUDE.md in each sub-crate directory.

## Project Overview

[Volo](https://github.com/cloudwego/volo) is a high-performance Rust RPC framework by CloudWeGo (ByteDance). It supports Thrift, gRPC, and HTTP protocols with fully async design (Tokio), zero-copy optimizations, and middleware via Service/Layer abstractions (motore).

- Rust Edition: 2024
- MSRV: 1.85.0 by default; volo-http and volo-grpc require 1.88.0
- Current Version: 0.12.x

## Workspace Structure

```
volo/
├── volo/                   # Core library
├── volo-build/             # Code generation from IDL (Thrift/Protobuf)
├── volo-cli/               # CLI tool (project scaffolding)
├── volo-grpc/              # gRPC implementation
├── volo-http/              # HTTP implementation
├── volo-macros/            # Procedural macros (reserved)
├── volo-shmipc/            # shmipc transport built on volo's transport extension points
├── volo-thrift/            # Thrift implementation
├── volo-unixsocket/        # Unix domain socket transport built on volo's transport extension points
├── examples/               # Example code
├── benchmark/              # Performance benchmarks
└── tests/code-generation/  # Code generation tests
```

## Crate Dependency Graph

```
                                  volo
                                   |
      +------------+------------+--+---------+--------------+----------------+
      |            |            |            |              |                |
      v            v            v            v              v                v
 volo-thrift   volo-grpc    volo-http   volo-build    volo-shmipc    volo-unixsocket
                                             |
                                             v
                                         volo-cli

 volo-macros: reserved; depends on nothing and nothing depends on it
```

## Crate Overview

- **volo**: Core abstractions -- service discovery (`Discover`), load balancing (`LoadBalance`), network transport (`Addr`, `Connection`/`Conn`, built-in TCP, TLS as a transport layer, `Either` to compose two transports; Unix sockets and shmipc live in their own crates), context (`RpcCx`, `RpcInfo`, `Endpoint`), hot restart, panic capture
- **volo-thrift**: TTHeader/Framed transport, Binary/Compact protocols, Ping-Pong/Multiplex modes, connection pooling, ISN-based multi-service routing, BizError
- **volo-grpc**: HTTP/2 (hyper), unary/streaming calls, compression (gzip/zlib/zstd), gRPC-Web, metadata
- **volo-http**: Server (Router/Handler/Extractor), Client (connection pooling/DNS/proxy), JSON/Form/Multipart/WebSocket/SSE, TLS (Rustls/Native-TLS)
- **volo-build**: Generates Rust code from Thrift/Protobuf IDL. Config: `volo.yml` / `volo.workspace.yml`
- **volo-cli**: `volo init`, `volo http init`, `volo idl add`, `volo repo add/update`, `volo migrate`
- **volo-macros**: Reserved. Active macros: `#[service]` (from motore), `volo_unreachable!`, `new_type!` (from volo)
- **volo-shmipc**: Shared memory IPC transport implemented outside volo's core through its own address type (`volo::net::Addr`), `MakeTransport`, `Incoming` and `ConnHandle`; the reference for adding a transport without modifying volo
- **volo-unixsocket**: Unix domain socket transport built the same way (`UnixAddr`, `UnixMakeTransport`, `UnixIncoming`); volo's built-in transport is TCP only, no protocol crate depends on it, applications add it to a thrift, gRPC or HTTP client/server (alone or composed with TCP through `Either`)

## Feature Flags Summary

| Feature       | volo | volo-thrift | volo-grpc  | volo-http  |
| ------------- | ---- | ----------- | ---------- | ---------- |
| `rustls`      | Y    | -           | Y          | Y          |
| `native-tls`  | Y    | -           | Y          | Y          |
| `multiplex`   | -    | Y           | -          | -          |
| `gzip`/`zlib` | -    | -           | Y(default) | -          |
| `zstd`        | -    | -           | Y          | -          |
| `grpc-web`    | -    | -           | Y          | -          |
| `json`        | -    | -           | -          | Y(default) |
| `ws`          | -    | -           | -          | Y          |
| `cookie`      | -    | -           | -          | Y          |

## Core Abstractions

All built on the `motore` crate's `Service<Cx, Request>` and `Layer<S>` traits.

- **Service Discovery**: `Discover` trait (volo) -- `StaticDiscover`, `WeightedStaticDiscover`
- **Load Balancing**: `LoadBalance` trait (volo) -- weighted random, consistent hashing
- **Transport**: `MakeTransport` (client) and `Incoming` (server) traits in volo, with genneric address types (`Addr`), connection lifecycle management (`ConnHandle`), and transport composition (`EitherMakeTransport`/`EitherIncoming`); supports external transports, TLS layers, and Thrift connection fallback through `ClientBuilder::with_fallback`

## Design Patterns

- **Builder**: `XxxBuilder::new().xxx().build()`
- **Make**: `MakeXxx` trait creates `Xxx` instances
- **Layer**: `XxxLayer` implements `motore::layer::Layer`
- **Service**: Implements `motore::service::Service`
- **Private features**: Prefixed with `__` (e.g., `__tls`)

## Commit Conventions

Follow [Conventional Commits](https://www.conventionalcommits.org/): `feat(volo-thrift): add multi-service support`, `fix(volo-http): resolve connection pool leak`, `chore: update dependencies`

## Release Order

Publish in this order:

1. `volo-macros`
2. `volo`
3. `volo-shmipc`
4. `volo-unixsocket`
5. `volo-build`
6. `volo-cli`
7. `volo-thrift`
8. `volo-grpc`
9. `volo-http` (released independently)
