use std::{
    any::Any,
    collections::HashMap,
    hash::{DefaultHasher, Hasher},
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll},
};

use futures_util::future::BoxFuture;
use hyper::rt::ReadBufCursor;
use hyper_util::client::legacy::connect::{Connected, Connection};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use volo::net::{Addr, dial::MakeTransport};

/// The addresses in-flight requests are pooled under, keyed by the URI authority hyper's client
/// sees.
///
/// hyper pools connections by the scheme and authority of the request URI and hands its connector
/// nothing but that URI. A request therefore registers its target address here, under the
/// authority it builds its URI from, for as long as it is in flight; the [`Connector`] looks the
/// address up when hyper asks for a new connection. Entries are reference counted, so the registry
/// never grows beyond the addresses currently being called.
pub(crate) struct AddrRegistry<A> {
    entries: Mutex<HashMap<String, (A, usize)>>,
}

impl<A> AddrRegistry<A> {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn release(&self, authority: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, refs)) = entries.get_mut(authority) {
            *refs -= 1;
            if *refs == 0 {
                entries.remove(authority);
            }
        }
    }
}

// Only registering an address and looking one up compare, print or clone addresses.
impl<A> AddrRegistry<A>
where
    A: Addr,
{
    /// Registers `addr` for the lifetime of the returned registration, which knows the authority
    /// requests to the address are pooled under.
    pub(crate) fn register(self: &Arc<Self>, addr: A) -> io::Result<Registration<A>> {
        let authority = authority_of(&addr);
        {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            match entries.get_mut(&authority) {
                Some((registered, refs)) => {
                    if *registered != addr {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "address {addr} collides with {registered} under the authority \
                                 {authority}"
                            ),
                        ));
                    }
                    *refs += 1;
                }
                None => {
                    entries.insert(authority.clone(), (addr, 1));
                }
            }
        }
        Ok(Registration {
            registry: Arc::clone(self),
            authority,
        })
    }

    fn lookup(&self, authority: &str) -> Option<A> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(authority)
            .map(|(addr, _)| addr.clone())
    }
}

/// Keeps an address registered while a request to it is in flight.
pub(crate) struct Registration<A> {
    registry: Arc<AddrRegistry<A>>,
    authority: String,
}

impl<A> Registration<A> {
    /// The URI authority requests to the address are pooled under.
    pub(crate) fn authority(&self) -> &str {
        &self.authority
    }
}

impl<A> Drop for Registration<A> {
    fn drop(&mut self) {
        self.registry.release(&self.authority);
    }
}

/// The URI authority an address is pooled under.
///
/// hyper keeps a pooled connection under this authority after the request that registered the
/// address is over, so two addresses may share an authority only when they are equal: a later
/// request to the other address would otherwise reuse a connection to the wrong peer. A socket
/// address is its own authority, unique among socket addresses and readable in `:authority`. Any
/// other type is hex-encoded together with its hash, because `Display` need not tell two addresses
/// apart (`Either::Left(a)` and `Either::Right(a)` print alike) while `Hash` follows `Eq`.
pub(crate) fn authority_of<A>(addr: &A) -> String
where
    A: Addr,
{
    if let Some(socket_addr) = (addr as &dyn Any).downcast_ref::<SocketAddr>() {
        return socket_addr.to_string();
    }
    let mut hasher = DefaultHasher::new();
    addr.hash(&mut hasher);
    format!("{}-{:016x}", hex::encode(addr.to_string()), hasher.finish())
}

/// hyper's connector: dials the registered address behind the request URI with a
/// [`MakeTransport`].
pub(crate) struct Connector<MkT: MakeTransport> {
    make_transport: MkT,
    registry: Arc<AddrRegistry<MkT::Address>>,
}

impl<MkT> Connector<MkT>
where
    MkT: MakeTransport,
{
    pub(crate) fn new(make_transport: MkT, registry: Arc<AddrRegistry<MkT::Address>>) -> Self {
        Self {
            make_transport,
            registry,
        }
    }
}

impl<MkT> Clone for Connector<MkT>
where
    MkT: MakeTransport,
{
    fn clone(&self) -> Self {
        Self {
            make_transport: self.make_transport.clone(),
            registry: Arc::clone(&self.registry),
        }
    }
}

impl<MkT> tower::Service<hyper::Uri> for Connector<MkT>
where
    MkT: MakeTransport,
    MkT::Conn: AsyncRead + AsyncWrite + Unpin,
{
    type Response = ConnectionWrapper<MkT::Conn>;
    type Error = io::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: hyper::Uri) -> Self::Future {
        let addr = uri
            .authority()
            .and_then(|authority| self.registry.lookup(authority.as_str()));
        let make_transport = self.make_transport.clone();
        Box::pin(async move {
            let addr = addr.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("no address is registered for the request to {uri}"),
                )
            })?;
            make_transport
                .make_connection(addr)
                .await
                .map(ConnectionWrapper::new)
        })
    }
}

/// A connection of a volo transport as hyper IO.
#[pin_project::pin_project]
pub struct ConnectionWrapper<C> {
    #[pin]
    inner: C,
}

impl<C> ConnectionWrapper<C> {
    pub fn new(inner: C) -> Self {
        Self { inner }
    }
}

impl<C> hyper::rt::Read for ConnectionWrapper<C>
where
    C: AsyncRead,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: ReadBufCursor<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        let n = unsafe {
            let mut tbuf = tokio::io::ReadBuf::uninit(buf.as_mut());
            match tokio::io::AsyncRead::poll_read(self.project().inner, cx, &mut tbuf) {
                Poll::Ready(Ok(())) => tbuf.filled().len(),
                other => return other,
            }
        };

        unsafe {
            buf.advance(n);
        }
        Poll::Ready(Ok(()))
    }
}

impl<C> AsyncRead for ConnectionWrapper<C>
where
    C: AsyncRead,
{
    #[inline]
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.project().inner.poll_read(cx, buf)
    }
}

impl<C> hyper::rt::Write for ConnectionWrapper<C>
where
    C: AsyncWrite,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, std::io::Error>> {
        self.project().inner.poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        self.project().inner.poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        self.project().inner.poll_shutdown(cx)
    }
}

impl<C> AsyncWrite for ConnectionWrapper<C>
where
    C: AsyncWrite,
{
    #[inline]
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.project().inner.poll_write(cx, buf)
    }

    #[inline]
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().inner.poll_flush(cx)
    }

    #[inline]
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().inner.poll_shutdown(cx)
    }
}

impl<C> Connection for ConnectionWrapper<C> {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

#[cfg(test)]
mod tests {
    use std::{fmt, net::SocketAddr};

    use volo::net::Either;

    use super::*;

    /// An address whose display form is not a URI authority, as a Unix socket path is.
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct PathAddr(&'static str);

    impl fmt::Display for PathAddr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    #[test]
    fn socket_addresses_are_their_own_authority() {
        let v4: SocketAddr = "127.0.0.1:8000".parse().unwrap();
        let v6: SocketAddr = "[::1]:8000".parse().unwrap();
        assert_eq!(authority_of(&v4), "127.0.0.1:8000");
        assert_eq!(authority_of(&v6), "[::1]:8000");
    }

    #[test]
    fn other_addresses_are_hex_encoded_with_their_hash() {
        let authority = authority_of(&PathAddr("/tmp/rpc.sock"));
        let (display, hash) = authority.split_once('-').unwrap();
        assert_eq!(display, "2f746d702f7270632e736f636b");
        assert_eq!(hash.len(), 16);
        assert!(authority.parse::<http::uri::Authority>().is_ok());
        assert_eq!(authority, authority_of(&PathAddr("/tmp/rpc.sock")));
    }

    /// Two addresses that print alike must not share an authority, or hyper would hand a pooled
    /// connection to the wrong peer once the first request is over.
    #[test]
    fn addresses_that_display_alike_get_distinct_authorities() {
        let sa: SocketAddr = "127.0.0.1:8000".parse().unwrap();
        let left = authority_of(&Either::<SocketAddr, SocketAddr>::Left(sa));
        let right = authority_of(&Either::<SocketAddr, SocketAddr>::Right(sa));
        assert_ne!(left, right);
        assert_ne!(left, sa.to_string());
    }

    #[test]
    fn registry_counts_in_flight_requests() {
        let registry = Arc::new(AddrRegistry::<SocketAddr>::new());
        let addr: SocketAddr = "127.0.0.1:8000".parse().unwrap();

        let first = registry.register(addr).unwrap();
        let second = registry.register(addr).unwrap();
        assert_eq!(first.authority(), "127.0.0.1:8000");
        assert_eq!(registry.lookup("127.0.0.1:8000"), Some(addr));

        drop(first);
        assert_eq!(registry.lookup("127.0.0.1:8000"), Some(addr));
        drop(second);
        assert_eq!(registry.lookup("127.0.0.1:8000"), None);
    }

    /// Two addresses that are not equal but print and hash the same, which `Addr` allows: the
    /// registry is the last guard against pooling them together.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct SameDisplay(u8);

    impl std::hash::Hash for SameDisplay {
        fn hash<H: std::hash::Hasher>(&self, _: &mut H) {}
    }

    impl fmt::Display for SameDisplay {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("same")
        }
    }

    #[test]
    fn registry_rejects_colliding_addresses() {
        let registry = Arc::new(AddrRegistry::new());
        let _held = registry.register(SameDisplay(1)).unwrap();
        // Refusing the request beats pooling it with, and dialing, the other peer.
        let Err(err) = registry.register(SameDisplay(2)) else {
            panic!("a colliding address must be refused");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        // The same address again is fine.
        assert!(registry.register(SameDisplay(1)).is_ok());
    }
}
