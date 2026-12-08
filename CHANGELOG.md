# Unreleased

## volo-http 0.5.8: Hickory security update

Upgrade the shared Hickory resolver dependency to 0.26.4. This also requires a
corresponding DNS adapter update in volo-grpc. The resolved Hickory resolver,
protocol, and network crates must all be at least 0.26.4, addressing
RUSTSEC-2026-0490, RUSTSEC-2026-0491, RUSTSEC-2026-0505, RUSTSEC-2026-0512,
RUSTSEC-2026-0532, and RUSTSEC-2026-0549 on this dependency path.

### Compatibility and migration

This security patch includes compatibility changes:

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

The `^0.5` version range permits volo-http 0.5.8 once it is published, but users
must update their lockfile and satisfy the Rust and configuration requirements
above. This change prepares the HTTP release; it does not publish crates or tags,
and does not schedule a volo-grpc release.
