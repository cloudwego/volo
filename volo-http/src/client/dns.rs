//! DNS resolver implementation
//!
//! This module implements [`DnsResolver`] as a [`Discover`] for client.

use std::{
    marker::PhantomData,
    net::{IpAddr, SocketAddr},
    ops::Deref,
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

use crate::error::client::{bad_host_name, no_address};

/// The port for `DnsResolver`, and only used for `DnsResolver`.
///
/// When resolving domain name, the response is only an IP address without port, but to access the
/// destination server, the port is needed.
///
/// For setting port to `DnsResolver`, you can insert it into `Endpoint` of `callee` in
/// `ClientContext`, the resolver will apply it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Port(pub u16);

impl Deref for Port {
    type Target = u16;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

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
            .expect("[Volo-HTTP] DnsResolver: failed to build DNS resolver")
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
            .ok_or("[Volo-HTTP] DnsResolver: no nameserver found")?;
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
        // Note that the Resolver will try to parse the host as an IP address first, so we don't
        // need to parse it manually.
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
            .expect("[Volo-HTTP] DnsResolver: failed to build DNS resolver from system config")
    }
}

/// `Key` used to cache for [`Discover`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DiscoverKey {
    /// Service name for Service Discover, it's domain name for DNS by default.
    pub name: FastStr,
    /// Port for the service name, it's unnecessary for Service Discover, but it's important to
    /// cache as key.
    pub port: u16,
}

impl DiscoverKey {
    /// Get [`DiscoverKey`] from an [`Endpoint`].
    pub fn from_endpoint<A>(ep: &Endpoint<A>) -> Self
    where
        A: Addr,
    {
        let name = ep.service_name();
        let port = ep.get::<Port>().cloned().unwrap_or_default().0;
        Self { name, port }
    }
}

impl<A> Discover for DnsResolver<A>
where
    A: Addr + From<SocketAddr>,
{
    type Address = A;
    type Error = LoadBalanceError;
    type Key = DiscoverKey;

    async fn discover<'s>(
        &'s self,
        endpoint: &'s Endpoint<A>,
    ) -> Result<Vec<Arc<Instance<A>>>, Self::Error> {
        if endpoint.address().is_some() {
            return Ok(Vec::new());
        }
        if endpoint.service_name_ref().is_empty() {
            tracing::error!("[Volo-HTTP] DnsResolver: no domain name found");
            return Err(LoadBalanceError::Discover(Box::new(no_address())));
        }
        let port = match endpoint.get::<Port>() {
            Some(port) => port.0,
            None => {
                unreachable!();
            }
        };

        if let Some(ip) = self.resolve(endpoint.service_name_ref()).await {
            let address = A::from(SocketAddr::new(ip, port));
            let instance = Instance {
                address,
                weight: 10,
                tags: Default::default(),
            };
            return Ok(vec![Arc::new(instance)]);
        };
        tracing::error!("[Volo-HTTP] DnsResolver: no address resolved");
        Err(LoadBalanceError::Discover(Box::new(bad_host_name(
            endpoint.service_name(),
        ))))
    }

    fn key(&self, endpoint: &Endpoint<A>) -> Self::Key {
        DiscoverKey::from_endpoint(endpoint)
    }

    fn watch(&self, _: Option<&[Self::Key]>) -> Option<Receiver<Change<Self::Key, A>>> {
        None
    }
}

#[cfg(test)]
mod dns_tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use hickory_resolver::config::{
        LookupIpStrategy, NameServerConfig, ResolverConfig, ResolverOpts,
    };

    use crate::client::dns::DnsResolver;

    #[test]
    fn system_config_preserves_address_preference() {
        for (ip, expected) in [
            (
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                LookupIpStrategy::Ipv4thenIpv6,
            ),
            (
                IpAddr::V6(Ipv6Addr::LOCALHOST),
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
        let error = DnsResolver::<std::net::SocketAddr>::from_system_config(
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
            Some(Ipv4Addr::LOCALHOST.into())
        );
        assert_eq!(
            resolver.resolve("::1").await,
            Some(Ipv6Addr::LOCALHOST.into())
        );
    }

    #[tokio::test]
    async fn static_resolve() {
        let resolver: DnsResolver = DnsResolver::default();

        assert_eq!(
            resolver.resolve("127.0.0.1").await,
            Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
        );
        assert_eq!(
            resolver.resolve("::1").await,
            Some(IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1))),
        );
        assert_eq!(resolver.resolve("[::1]").await, None);
    }
}
