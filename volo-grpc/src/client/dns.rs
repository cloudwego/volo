//! DNS resolver implementation
//!
//! This module implements [`DnsResolver`] as a [`Discover`] for client.

use std::{
    marker::PhantomData,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use async_broadcast::Receiver;
use faststr::FastStr;
use hickory_resolver::{
    Resolver, TokioResolver,
    config::{LookupIpStrategy, ResolverConfig, ResolverOpts},
    net::{NetError, runtime::TokioRuntimeProvider},
};
use volo::{
    context::Endpoint,
    discovery::{Change, Discover, Instance},
    loadbalance::error::LoadBalanceError,
    net::Addr,
};

// Error message constants
pub const ERR_INVALID_PORT: &str = "invalid port number";
pub const ERR_BAD_HOST: &str = "bad host name";
pub const ERR_MISSING_ADDR: &str = "missing target address";

/// A service discover implementation for DNS.
///
/// `A` is the address type of the instances it returns: [`SocketAddr`] by default, or any address
/// type a resolved socket address converts into, such as the `Either` of a client that reaches
/// another transport next to TCP.
pub struct DnsResolver<A = SocketAddr> {
    resolver: TokioResolver,
    _marker: PhantomData<fn() -> A>,
}

impl<A> Clone for DnsResolver<A> {
    fn clone(&self) -> Self {
        Self {
            resolver: self.resolver.clone(),
            _marker: PhantomData,
        }
    }
}

impl<A> DnsResolver<A> {
    /// Build a new `DnsResolver` through `ResolverConfig` and `ResolverOpts`.
    ///
    /// For using system config, you can create a new instance by `DnsResolver::default()`.
    ///
    /// # Panics
    ///
    /// Panics if the resolver cannot be initialized, for example if an enabled Hickory TLS
    /// certificate verifier fails to initialize. Use [`Self::try_new`] to handle the error.
    pub fn new(config: ResolverConfig, options: ResolverOpts) -> Self {
        Self::try_new(config, options)
            .expect("[Volo-gRPC] DnsResolver: failed to build DNS resolver")
    }

    /// Build a resolver with explicit configuration, returning initialization errors to the caller.
    ///
    /// An empty nameserver list can resolve IP literals and hosts-file entries, but cannot query
    /// DNS. Use [`Self::try_default`] to load the system nameservers.
    pub fn try_new(config: ResolverConfig, options: ResolverOpts) -> Result<Self, NetError> {
        let resolver = Resolver::builder_with_config(config, TokioRuntimeProvider::default())
            .with_options(options)
            .build()?;
        Ok(Self {
            resolver,
            _marker: PhantomData,
        })
    }

    /// Build a resolver from the system configuration.
    ///
    /// Returns an error if the configuration cannot be read, contains no nameservers, or the
    /// resolver cannot be initialized.
    pub fn try_default() -> Result<Self, NetError> {
        let (config, options) = hickory_resolver::system_conf::read_system_conf()?;
        Self::from_system_config(config, options)
    }

    fn from_system_config(
        config: ResolverConfig,
        mut options: ResolverOpts,
    ) -> Result<Self, NetError> {
        let name_server = config
            .name_servers()
            .first()
            .ok_or("[Volo-gRPC] DnsResolver: no nameserver found")?;
        // Preserve Volo's address preference rather than Hickory 0.26's parallel IPv6-first
        // default. An IPv6 nameserver indicates that IPv6 addresses should be tried first.
        options.ip_strategy = if name_server.ip.is_ipv6() {
            LookupIpStrategy::Ipv6thenIpv4
        } else {
            LookupIpStrategy::Ipv4thenIpv6
        };
        Self::try_new(config, options)
    }

    /// Resolve a host to an IP address.
    pub async fn resolve(&self, host: &str) -> Option<IpAddr> {
        self.resolver.lookup_ip(host).await.ok()?.into_iter().next()
    }
}

impl<A> Default for DnsResolver<A> {
    /// Build a resolver from the system configuration.
    ///
    /// # Panics
    ///
    /// Panics if [`Self::try_default`] returns an error. Use that method to handle initialization
    /// failures without panicking.
    fn default() -> Self {
        Self::try_default()
            .expect("[Volo-gRPC] DnsResolver: failed to build DNS resolver from system config")
    }
}

impl<A> Discover for DnsResolver<A>
where
    A: Addr + From<SocketAddr>,
{
    type Address = A;
    type Error = LoadBalanceError;
    type Key = FastStr;

    async fn discover<'s>(
        &'s self,
        endpoint: &'s Endpoint<A>,
    ) -> Result<Vec<Arc<Instance<A>>>, Self::Error> {
        if endpoint.address().is_some() {
            return Ok(Vec::new());
        }
        if endpoint.service_name_ref().is_empty() {
            tracing::error!("DnsResolver: no domain name found");
            return Err(LoadBalanceError::Discover(ERR_MISSING_ADDR.into()));
        }
        let service_name = endpoint.service_name_ref();
        let (host, port) = parse_host_and_port(service_name)?;

        if let Some(ip) = self.resolve(host).await {
            let address = A::from(SocketAddr::new(ip, port));
            let instance = Instance {
                address,
                weight: 10,
                tags: Default::default(),
            };
            return Ok(vec![Arc::new(instance)]);
        };
        tracing::error!("DnsResolver: no address resolved");
        Err(LoadBalanceError::Discover(ERR_BAD_HOST.into()))
    }

    fn key(&self, endpoint: &Endpoint<A>) -> Self::Key {
        endpoint.service_name()
    }

    fn watch(&self, _: Option<&[Self::Key]>) -> Option<Receiver<Change<Self::Key, A>>> {
        None
    }
}

fn parse_host_and_port(service_name: &str) -> Result<(&str, u16), LoadBalanceError> {
    // Parse IPv6 with optional port
    if let Some(rest) = service_name.strip_prefix('[') {
        if let Some(end_bracket) = rest.find(']') {
            let ip_part = &rest[..end_bracket];
            let port = if let Some(port_str) = rest[end_bracket + 1..].strip_prefix(':') {
                port_str
                    .parse::<u16>()
                    .map_err(|_| LoadBalanceError::Discover(ERR_INVALID_PORT.into()))?
            } else {
                80
            };
            return Ok((ip_part, port));
        } else {
            return Err(LoadBalanceError::Discover(ERR_BAD_HOST.into()));
        }
    }

    // Parse IPv4 or domain with optional port
    let (host, port_str_opt) = if let Some((host, port_str)) = service_name.rsplit_once(':') {
        (host, Some(port_str))
    } else {
        (service_name, None)
    };

    let port = match port_str_opt {
        Some(port_str) => port_str
            .parse::<u16>()
            .map_err(|_| LoadBalanceError::Discover(ERR_INVALID_PORT.into()))?,
        None => 80,
    };

    Ok((host, port))
}

#[cfg(test)]
mod tests {
    use hickory_resolver::config::NameServerConfig;

    use super::*;

    #[test]
    fn system_config_preserves_address_preference() {
        for (ip, expected) in [
            (
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                LookupIpStrategy::Ipv4thenIpv6,
            ),
            (
                IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
                LookupIpStrategy::Ipv6thenIpv4,
            ),
        ] {
            let config = ResolverConfig::from_name_servers(vec![NameServerConfig::udp_and_tcp(ip)]);
            let resolver: DnsResolver =
                DnsResolver::from_system_config(config, ResolverOpts::default()).unwrap();
            assert_eq!(resolver.resolver.options().ip_strategy, expected);
        }
    }

    #[test]
    fn empty_system_config_returns_error() {
        let error = DnsResolver::<SocketAddr>::from_system_config(
            ResolverConfig::from_name_servers(Vec::new()),
            ResolverOpts::default(),
        )
        .err()
        .expect("system configuration must contain a nameserver");
        assert!(error.to_string().contains("no nameserver found"));
    }

    #[tokio::test]
    async fn custom_config_preserves_options_and_resolves_literals() {
        let mut options = ResolverOpts::default();
        options.ip_strategy = LookupIpStrategy::Ipv4Only;
        options.edns0 = false;
        let resolver: DnsResolver =
            DnsResolver::try_new(ResolverConfig::from_name_servers(Vec::new()), options).unwrap();
        assert_eq!(
            resolver.resolver.options().ip_strategy,
            LookupIpStrategy::Ipv4Only
        );
        assert!(!resolver.resolver.options().edns0);
        assert_eq!(
            resolver.resolve("127.0.0.1").await,
            Some(std::net::Ipv4Addr::LOCALHOST.into())
        );
        assert_eq!(
            resolver.resolve("::1").await,
            Some(std::net::Ipv6Addr::LOCALHOST.into())
        );
    }

    #[tokio::test]
    async fn test_ipv6() {
        let resolver: DnsResolver = DnsResolver::default();
        let endpoint = Endpoint {
            service_name: FastStr::from("[::1]"),
            ..Default::default()
        };
        let service_name = endpoint.service_name_ref();
        let result = parse_host_and_port(service_name).unwrap();
        assert_eq!(result, ("::1", 80));
        let result = resolver.discover(&endpoint).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_ipv6_with_port() {
        let resolver: DnsResolver = DnsResolver::default();
        let endpoint = Endpoint {
            service_name: FastStr::from("[::1]:8080"),
            ..Default::default()
        };
        let service_name = endpoint.service_name_ref();
        let result = parse_host_and_port(service_name).unwrap();
        assert_eq!(result, ("::1", 8080));
        let result = resolver.discover(&endpoint).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_ipv4() {
        let resolver: DnsResolver = DnsResolver::default();
        let endpoint = Endpoint {
            service_name: FastStr::from("127.0.0.1"),
            ..Default::default()
        };
        let service_name = endpoint.service_name_ref();
        let result = parse_host_and_port(service_name).unwrap();
        assert_eq!(result, ("127.0.0.1", 80));
        let result = resolver.discover(&endpoint).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_ipv4_with_port() {
        let resolver: DnsResolver = DnsResolver::default();
        let endpoint = Endpoint {
            service_name: FastStr::from("127.0.0.1:8080"),
            ..Default::default()
        };
        let service_name = endpoint.service_name_ref();
        let result = parse_host_and_port(service_name).unwrap();
        assert_eq!(result, ("127.0.0.1", 8080));
        let result = resolver.discover(&endpoint).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_domain() {
        let resolver: DnsResolver = DnsResolver::default();
        let endpoint = Endpoint {
            service_name: FastStr::from("github.com"),
            ..Default::default()
        };
        let service_name = endpoint.service_name_ref();
        let result = parse_host_and_port(service_name).unwrap();
        assert_eq!(result, ("github.com", 80));
        let result = resolver.discover(&endpoint).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_domain_with_port() {
        let resolver: DnsResolver = DnsResolver::default();
        let endpoint = Endpoint {
            service_name: FastStr::from("github.com:80"),
            ..Default::default()
        };
        let service_name = endpoint.service_name_ref();
        let result = parse_host_and_port(service_name).unwrap();
        assert_eq!(result, ("github.com", 80));
        let result = resolver.discover(&endpoint).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_ipv6_invalid() {
        let resolver: DnsResolver = DnsResolver::default();
        let endpoint = Endpoint {
            service_name: FastStr::from("[:1]"),
            ..Default::default()
        };
        let result = resolver.discover(&endpoint).await;
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_BAD_HOST
        ));
    }

    #[tokio::test]
    async fn test_ipv4_invalid() {
        let resolver: DnsResolver = DnsResolver::default();
        let endpoint = Endpoint {
            service_name: FastStr::from("127.0.1:80"),
            ..Default::default()
        };
        let result = resolver.discover(&endpoint).await;
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_BAD_HOST
        ));
    }

    #[tokio::test]
    async fn test_domain_invalid() {
        let resolver: DnsResolver = DnsResolver::default();
        let endpoint = Endpoint {
            service_name: FastStr::from("github."),
            ..Default::default()
        };
        let result = resolver.discover(&endpoint).await;
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_BAD_HOST
        ));
    }

    #[test]
    fn test_parse_invalid_ipv6() {
        let service_name = "[::1]:a";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
        let service_name = "[::1]:";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
        let service_name = "[::1]:70000";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
        let service_name = "[::1]:-1";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
        let service_name = "[::1";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_BAD_HOST
        ));
    }

    #[test]
    fn test_parse_invalid_ipv4() {
        let service_name = "127.0.0.1:a";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
        let service_name = "127.0.0.1:";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
        let service_name = "127.0.0.1:70000";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
        let service_name = "127.0.0.1:-1";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
    }

    #[test]
    fn test_parse_invalid_domain() {
        let service_name = "example.com:a";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
        let service_name = "example.com:";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
        let service_name = "example.com:70000";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
        let service_name = "example.com:-1";
        let result = parse_host_and_port(service_name);
        assert!(matches!(
            result,
            Err(LoadBalanceError::Discover(e)) if e.to_string() == ERR_INVALID_PORT
        ));
    }
}
