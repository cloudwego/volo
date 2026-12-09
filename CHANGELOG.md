# Unreleased

## volo-http 0.6.0: Hickory security update

Upgrade the shared Hickory resolver dependency to 0.26.4. This also requires a
corresponding DNS adapter update in volo-grpc. The resolved Hickory resolver,
protocol, and network crates must all be at least 0.26.4, addressing
RUSTSEC-2026-0490, RUSTSEC-2026-0491, RUSTSEC-2026-0505, RUSTSEC-2026-0512,
RUSTSEC-2026-0532, and RUSTSEC-2026-0549 on this dependency path.

### Compatibility and migration

This minor release includes breaking changes from the 0.5 series:

- **Rust 1.88 or later is required by volo-http and volo-grpc**, replacing their
  previous Rust 1.85 requirement. Other workspace crates retain their existing
  minimum Rust version declarations.
- Both public `DnsResolver::new` methods now accept Hickory **0.26**
  `ResolverConfig` and `ResolverOpts`. Applications constructing these types
  must update their direct Hickory dependency and migrate custom configuration;
  types from Hickory 0.25 cannot be passed to the new constructors.
- Hickory 0.26's `ResolverConfig::default()` has **no nameservers**, unlike 0.25's
  public Google DNS configuration. Prefer `DnsResolver::try_default()` for system
  DNS, or provide explicit nameservers with `ResolverConfig::from_name_servers`
  and `NameServerConfig::udp_and_tcp`. Custom ports are set on the nameserver's
  `connections`; the old `socket_addr` field is replaced by `ip`.
- System DNS construction preserves Volo's existing address preference: IPv6
  first when the first nameserver is IPv6, otherwise IPv4 first. Explicit
  `ResolverOpts` passed to `new` or `try_new` are honored unchanged. Hickory 0.26's
  own default strategy is now parallel IPv6-first, so custom configurations
  needing the old strategy should explicitly set `LookupIpStrategy::Ipv4thenIpv6`.
- `DnsResolver::try_new` and `DnsResolver::try_default` return initialization
  errors, including errors from Hickory TLS features enabled elsewhere in the
  dependency graph. Existing `new` and `Default` convenience interfaces retain
  their signatures and panic if initialization fails; applications requiring
  recoverable initialization should use the new fallible methods.

HTTP DNS remains part of the `client` feature. No additional DNS, DNSSEC, or
encrypted-DNS feature is enabled by this update.

The `^0.5` version range does not permit volo-http 0.6.0. Downstream crates must
explicitly change their dependency requirement to `0.6` (or `^0.6`), satisfy the
Rust and configuration requirements above, and then update their lockfile.
Applications receiving volo-http through another crate must first adopt a
version of that crate which accepts volo-http 0.6; `cargo update` alone cannot
cross the 0.5 compatibility boundary. This change prepares the HTTP release; it
does not publish crates or tags, and does not schedule a volo-grpc release.

## Workspace dependency security updates

Raise the minimum versions of direct dependencies with available security fixes,
and refresh the affected transitive dependencies in `Cargo.lock`. This includes
anyhow, bytes, cookie, h2, rand, rustls, serde_json, Tokio, url, webpki-roots, and
zstd, as well as the AWS-LC, OpenSSL, compression, and shared-memory dependency
chains. Updating hyper and futures-util also removes the unmaintained pin-utils
dependency from the workspace lockfile.

- **git2 0.20 → 0.21** fixes RUSTSEC-2026-0008, RUSTSEC-2026-0183, and
  RUSTSEC-2026-0184 in the build tools. Volo's public signatures do not expose
  git2 types. Applications downcasting a build error from `anyhow::Error` to
  `git2::Error` must use git2 0.21 for the concrete error type to match.
- **time 0.3.47** fixes RUSTSEC-2026-0009. The HTTP `cookie` feature explicitly
  requires this minimum because cookie and cookie_store otherwise permit older
  versions, and Cargo's MSRV fallback can select a vulnerable version when
  resolving the mixed Rust 1.85/1.88 workspace. This dependency remains optional
  and does not enable additional time features. HTTP already requires Rust 1.88.
- **Tokio 1.53.3** is the minimum for RUSTSEC-2026-0386: the alternative fix in
  1.51.6 is followed by affected 1.52.x–1.53.2 versions, so a `^1.51.6` constraint
  would still admit vulnerable releases.
- Security fixes can change behavior: url 2.5.9 changes nested `blob:` URL origin
  handling (RUSTSEC-2026-0592), and webpki-roots 1.0.12 includes the emSign root
  distrust (RUSTSEC-2026-0381).
- Correct the HTTP CLI template to request `default-server`. The obsolete
  `default_server` feature made Cargo resolve volo-http 0.2.14 instead of the
  current HTTP crate, retaining the old Hickory dependency in generated projects.
  Existing generated projects need their manifest and lockfile updated separately.

Downstream applications must update and audit their own lockfiles. Published
libraries carry their direct version constraints, not this workspace's complete
lockfile; transitive fixes must also be present in the application's resolved
graph. Updates to other workspace crates require their own releases before
registry consumers receive them. No additional crate release is prepared here.

The full workspace lockfile still contains the Salsa 0.23 unsoundness advisory
(RUSTSEC-2026-0308) through pilota-build, and unmaintained-package advisories for
chrono, humantime, paste, rustls-pemfile, and unsafe-libyaml. Salsa requires a
separate Pilota adaptation; replacing the unmaintained dependencies is outside
this update. Lockfile membership includes optional dependencies and does not by
itself establish runtime reachability or exploitability.
