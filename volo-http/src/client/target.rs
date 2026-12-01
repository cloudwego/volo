//! HTTP target address related types
//!
//! See [`Target`], [`RemoteTarget`] for more details.

use std::{
    borrow::Cow,
    fmt,
    net::{IpAddr, SocketAddr},
};

use faststr::FastStr;
use http::uri::{Scheme, Uri};
use volo::{client::Apply, context::Context, net::Addr};

use super::utils::{get_default_port, is_default_port};
use crate::{
    client::dns::Port,
    context::ClientContext,
    error::{
        ClientError,
        client::{Result, bad_scheme, no_address, port_unavailable, scheme_unavailable},
    },
    utils::consts,
};

/// HTTP target server descriptor
///
/// `A` is the address type of the client's transport; it defaults to [`SocketAddr`], the address
/// of the built-in TCP transport.
#[derive(Clone, Debug)]
pub enum Target<A: Addr = SocketAddr> {
    /// No target specified
    None,
    /// Remote target, supports service name (domain name by default) or ip address
    Remote(RemoteTarget),
    /// A transport address used as it is, such as a Unix domain socket of `volo-unixsocket`.
    ///
    /// The request is sent over plain HTTP to exactly this address; it has no scheme, host name or
    /// port of its own.
    Address(A),
}

// Not derived: the derive would bound `A: Default`, which a socket address is not.
#[allow(clippy::derivable_impls)]
impl<A> Default for Target<A>
where
    A: Addr,
{
    fn default() -> Self {
        Self::None
    }
}

impl<A> fmt::Display for Target<A>
where
    A: Addr,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Target::None => f.write_str("none"),
            Target::Remote(rt) => write!(f, "{rt}"),
            Target::Address(addr) => write!(f, "{addr}"),
        }
    }
}

/// Remote part of [`Target`]
#[derive(Clone, Debug)]
pub struct RemoteTarget {
    /// Target scheme
    pub scheme: Scheme,
    /// Target host descriptor
    pub host: RemoteHost,
    /// Target port
    pub port: u16,
}

impl fmt::Display for RemoteTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.scheme.as_str())?;
        f.write_str("://")?;
        write!(f, "{}", self.host)?;
        if !is_default_port(&self.scheme, self.port) {
            write!(f, ":{}", self.port)?;
        }
        Ok(())
    }
}

impl RemoteTarget {
    /// Create a [`RemoteTarget`] from a [`Uri`]: its scheme (HTTP when absent), host and port.
    pub fn from_uri(uri: &Uri) -> Result<Self> {
        let scheme = uri.scheme().cloned().unwrap_or(Scheme::HTTP);
        check_scheme(&scheme)?;
        let host = uri.host().ok_or_else(no_address)?;
        let port = match uri.port_u16() {
            Some(p) => p,
            None => get_default_port(&scheme),
        };
        let host = match host.parse::<IpAddr>() {
            Ok(ip) => RemoteHost::Ip(ip),
            Err(_) => RemoteHost::Name(FastStr::from_string(host.to_owned())),
        };
        Ok(Self { scheme, host, port })
    }
}

/// Remote address of [`RemoteTarget`]
#[derive(Clone, Debug)]
pub enum RemoteHost {
    /// Ip address
    Ip(IpAddr),
    /// Service name, usually a domain name
    Name(FastStr),
}

impl fmt::Display for RemoteHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ip(ip) => {
                if ip.is_ipv4() {
                    write!(f, "{ip}")
                } else {
                    write!(f, "[{ip}]")
                }
            }
            Self::Name(name) => f.write_str(name),
        }
    }
}

fn check_scheme(scheme: &Scheme) -> Result<()> {
    if scheme == &Scheme::HTTPS {
        #[cfg(not(feature = "__tls"))]
        {
            tracing::error!("[Volo-HTTP] https is not allowed when feature `tls` is not enabled");
            return Err(bad_scheme(scheme.clone()));
        }
        #[cfg(feature = "__tls")]
        return Ok(());
    }
    if scheme == &Scheme::HTTP {
        return Ok(());
    }
    tracing::error!("[Volo-HTTP] scheme '{scheme}' is unsupported");
    Err(bad_scheme(scheme.clone()))
}

impl<A> Target<A>
where
    A: Addr,
{
    /// Create a [`Target`] by a scheme, host and port without checking scheme
    ///
    /// # Safety
    ///
    /// Users must ensure that the scheme is valid.
    ///
    /// - HTTP is always valid
    /// - HTTPS is valid if any feature of tls is enabled
    /// - Other schemes are always invalid
    pub const unsafe fn new_host_unchecked(scheme: Scheme, host: FastStr, port: u16) -> Self {
        Self::Remote(RemoteTarget {
            scheme,
            host: RemoteHost::Name(host),
            port,
        })
    }

    /// Create a [`Target`] by a scheme, ip address and port without checking scheme
    ///
    /// # Safety
    ///
    /// Users must ensure that the scheme is valid.
    ///
    /// - HTTP is always valid
    /// - HTTPS is valid if any feature of tls is enabled
    /// - Other schemes are always invalid
    pub const unsafe fn new_addr_unchecked(scheme: Scheme, ip: IpAddr, port: u16) -> Self {
        Self::Remote(RemoteTarget {
            scheme,
            host: RemoteHost::Ip(ip),
            port,
        })
    }

    /// Create a [`Target`] through a scheme, host name and a port
    pub fn new_host<S>(scheme: Option<Scheme>, host: S, port: Option<u16>) -> Result<Self>
    where
        S: Into<Cow<'static, str>>,
    {
        let scheme = scheme.unwrap_or(Scheme::HTTP);
        check_scheme(&scheme)?;
        let host = FastStr::from(host.into());
        let port = match port {
            Some(p) => p,
            None => get_default_port(&scheme),
        };
        // SAFETY: we've checked scheme
        Ok(unsafe { Self::new_host_unchecked(scheme, host, port) })
    }

    /// Create a [`Target`] through a scheme, ip address and a port
    pub fn new_addr(scheme: Option<Scheme>, ip: IpAddr, port: Option<u16>) -> Result<Self> {
        let scheme = scheme.unwrap_or(Scheme::HTTP);
        check_scheme(&scheme)?;
        let port = match port {
            Some(p) => p,
            None => get_default_port(&scheme),
        };
        // SAFETY: we've checked scheme
        Ok(unsafe { Self::new_addr_unchecked(scheme, ip, port) })
    }

    /// Create a [`Target`] through a host name
    pub fn from_host<S>(host: S) -> Self
    where
        S: Into<Cow<'static, str>>,
    {
        let host = FastStr::from(host.into());
        // SAFETY: HTTP is always valid
        unsafe { Self::new_host_unchecked(Scheme::HTTP, host, consts::HTTP_DEFAULT_PORT) }
    }

    /// Create a [`Target`] from [`Uri`]
    pub fn from_uri(uri: &Uri) -> Result<Self> {
        RemoteTarget::from_uri(uri).map(Self::Remote)
    }

    /// Set a new scheme to the [`Target`]
    ///
    /// Note that if the previous is default port of the previous scheme, the port will be also
    /// updated to default port of the new scheme.
    pub fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        let rt = match self.remote_mut() {
            Some(rt) => rt,
            None => {
                tracing::warn!(
                    "[Volo-HTTP] set scheme to an empty target or a transport address is invalid"
                );
                return Err(scheme_unavailable());
            }
        };
        check_scheme(&scheme)?;
        if is_default_port(&rt.scheme, rt.port) {
            rt.port = get_default_port(&scheme);
        }
        rt.scheme = scheme;
        Ok(())
    }

    /// Set a new port to the [`Target`]
    pub fn set_port(&mut self, port: u16) -> Result<()> {
        let rt = match self.remote_mut() {
            Some(rt) => rt,
            None => {
                tracing::warn!(
                    "[Volo-HTTP] set port to an empty target or a transport address is invalid"
                );
                return Err(port_unavailable());
            }
        };
        rt.port = port;
        Ok(())
    }

    /// Return if the [`Target`] is [`Target::None`]
    pub fn is_none(&self) -> bool {
        matches!(self, Target::None)
    }

    /// Get a reference of the [`RemoteTarget`].
    pub fn remote_ref(&self) -> Option<&RemoteTarget> {
        match self {
            Self::Remote(remote) => Some(remote),
            _ => None,
        }
    }

    /// Get a mutable reference of the [`RemoteTarget`].
    pub fn remote_mut(&mut self) -> Option<&mut RemoteTarget> {
        match self {
            Self::Remote(remote) => Some(remote),
            _ => None,
        }
    }

    /// Return the remote [`IpAddr`] if the [`Target`] is an IP address.
    pub fn remote_ip(&self) -> Option<&IpAddr> {
        if let Self::Remote(rt) = &self {
            if let RemoteHost::Ip(ip) = &rt.host {
                return Some(ip);
            }
        }
        None
    }

    /// Return the remote host name if the [`Target`] is a host name.
    pub fn remote_host(&self) -> Option<&FastStr> {
        if let Self::Remote(rt) = &self {
            if let RemoteHost::Name(name) = &rt.host {
                return Some(name);
            }
        }
        None
    }

    /// Return the transport address if the [`Target`] is [`Target::Address`].
    pub fn address(&self) -> Option<&A> {
        if let Self::Address(addr) = &self {
            Some(addr)
        } else {
            None
        }
    }

    /// Return target scheme if the [`Target`] is a remote address
    pub fn scheme(&self) -> Option<&Scheme> {
        if let Self::Remote(rt) = self {
            Some(&rt.scheme)
        } else {
            None
        }
    }

    /// Return target port if the [`Target`] is a remote address
    pub fn port(&self) -> Option<u16> {
        if let Self::Remote(rt) = self {
            Some(rt.port)
        } else {
            None
        }
    }
}

/// A socket address is a remote target over plain HTTP, whatever the client's address type: its
/// scheme and port can still be changed.
impl<A> From<SocketAddr> for Target<A>
where
    A: Addr,
{
    fn from(sa: SocketAddr) -> Self {
        // SAFETY: HTTP is always valid
        unsafe { Target::new_addr_unchecked(Scheme::HTTP, sa.ip(), sa.port()) }
    }
}

fn ipv6_strip_brackets(src: FastStr) -> FastStr {
    let bytes = src.as_bytes();
    match (bytes.first(), bytes.last()) {
        // SAFETY: the range must be valid because its first and last characters must be ascii char
        (Some(b'['), Some(b']')) => unsafe { src.index(1, src.len() - 1) },
        _ => src,
    }
}

impl<A> Apply<ClientContext<A>> for Target<A>
where
    A: Addr,
{
    type Error = ClientError;

    fn apply(self, cx: &mut ClientContext<A>) -> std::prelude::v1::Result<(), Self::Error> {
        self.apply_and_replace(cx)?;
        Ok(())
    }
}

impl<A> Target<A>
where
    A: Addr,
{
    pub(crate) fn apply_and_replace(self, cx: &mut ClientContext<A>) -> Result<Target<A>> {
        match &self {
            Self::Remote(rt) => {
                match &rt.host {
                    RemoteHost::Ip(ip) => {
                        let sa = SocketAddr::new(*ip, rt.port);
                        let callee = cx.rpc_info_mut().callee_mut();
                        callee.set_service_name(FastStr::from_string(format!("{}", sa.ip())));
                        // Since the context is generic over the address type, a socket address is
                        // only an address of it when the transport dials socket addresses.
                        // Otherwise the address stays unset and service discovery resolves the
                        // service name, which is the IP address, into the client's address type;
                        // like a host name, it needs the port to do so.
                        match crate::utils::address_from_socket_addr::<A>(sa) {
                            Some(addr) => callee.set_address(addr),
                            None => callee.insert(Port(rt.port)),
                        }
                    }
                    RemoteHost::Name(host) => {
                        let port = rt.port;
                        let callee = cx.rpc_info_mut().callee_mut();
                        callee.set_service_name(ipv6_strip_brackets(host.clone()));
                        // Since Service Discover (DNS) can only access the `callee`, we must
                        // insert port into `callee` so that Service Discover can return the full
                        // address (IP with port) for transporting.
                        callee.insert(Port(port));
                    }
                }
            }
            Self::Address(addr) => {
                let callee = cx.rpc_info_mut().callee_mut();
                callee.set_address(addr.clone());
                callee.set_service_name(FastStr::from_string(addr.to_string()));
            }
            Self::None => {}
        }

        Ok(cx.replace_target(self))
    }
}

#[cfg(test)]
mod target_tests {
    use std::net::SocketAddr;

    use faststr::FastStr;
    use volo::{client::Apply, context::Context};

    use super::{Target, ipv6_strip_brackets};
    use crate::{client::dns::Port, context::ClientContext};

    /// An address type other than `SocketAddr` that a socket address converts into, such as the
    /// composed address of a client that reaches another transport next to TCP.
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct Wrapped(SocketAddr);

    impl std::fmt::Display for Wrapped {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.0.fmt(f)
        }
    }

    impl From<SocketAddr> for Wrapped {
        fn from(sa: SocketAddr) -> Self {
            Self(sa)
        }
    }

    /// A remote target with an IP host sets the address directly on a client over socket
    /// addresses.
    #[test]
    fn remote_ip_sets_socket_address() {
        let sa: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let mut cx = ClientContext::<SocketAddr>::new();
        Target::<SocketAddr>::from(sa).apply(&mut cx).unwrap();
        let callee = cx.rpc_info().callee();
        assert_eq!(callee.address(), Some(sa));
        assert_eq!(callee.service_name(), "127.0.0.1");
        assert!(callee.get::<Port>().is_none());
    }

    /// On a client over another address type, the IP becomes the service name and the port is
    /// kept for service discovery to build the address, as for a host name.
    #[test]
    fn remote_ip_keeps_port_for_discovery_on_other_address_types() {
        let sa: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let mut cx = ClientContext::<Wrapped>::new();
        Target::<Wrapped>::from(sa).apply(&mut cx).unwrap();
        let callee = cx.rpc_info().callee();
        assert_eq!(callee.address(), None);
        assert_eq!(callee.service_name(), "127.0.0.1");
        assert_eq!(callee.get::<Port>().map(|port| port.0), Some(8080));
    }

    #[test]
    fn ipv6_strip_test() {
        {
            let s = FastStr::from_static_str("foo");
            assert_eq!(ipv6_strip_brackets(s.clone()), s);
        }
        {
            let s = FastStr::from_static_str("127.0.0.1");
            assert_eq!(ipv6_strip_brackets(s.clone()), s);
        }
        {
            let s = FastStr::from_static_str("[[[");
            assert_eq!(ipv6_strip_brackets(s.clone()), s);
        }
        {
            let s = FastStr::from_static_str("]]]");
            assert_eq!(ipv6_strip_brackets(s.clone()), s);
        }
        {
            let s = FastStr::from_static_str("(::1)");
            assert_eq!(ipv6_strip_brackets(s.clone()), s);
        }
        {
            let s = FastStr::from_static_str("[::1]");
            assert_eq!(ipv6_strip_brackets(s), "::1");
        }
    }
}
