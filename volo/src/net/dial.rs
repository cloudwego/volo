use std::{future::Future, io, net::SocketAddr};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpSocket, TcpStream, tcp},
    time::{Duration, timeout},
};

use super::{
    Addr,
    conn::{Conn, ConnInfo, Connection},
    either::Either,
    ext::AsyncExt,
};

/// [`MakeTransport`] dials an address of its own [`Address`](Self::Address) type and returns the
/// connection, whole ([`make_connection`](Self::make_connection)) or split into an [`AsyncRead`]
/// and an [`AsyncWrite`] ([`make_transport`](Self::make_transport)).
///
/// # Single-address contract
///
/// An implementation MUST connect to exactly the address it is given, or return an error.
/// It MUST NOT silently redial a different address (for example, falling back from a shared-memory
/// address to a UDS/TCP address inside `make_connection`).
///
/// This invariant is required by the connection pool: `volo-thrift` builds the pool key from the
/// address *before* dialing. To fall back, a protocol crate acquires from another address when
/// acquisition at the first one fails (volo-thrift's `ClientBuilder::with_fallback`); every attempt
/// is dialed and pooled under its own address.
///
/// # Transports outside volo
///
/// A transport implemented outside volo defines its own address type and its own
/// [`Connection`] type (the [`AsyncExt::Handle`] of its halves carries the connection lifecycle),
/// and overrides [`capabilities`](Self::capabilities) if it pools connections itself or cannot
/// multiplex. [`EitherMakeTransport`] composes it with another maker; the composed maker's address
/// type is [`Either`] of both, so a caller picks the transport by the variant it builds.
pub trait MakeTransport: Clone + Send + Sync + 'static {
    /// The addresses this maker dials.
    type Address: Addr;
    /// A dialed connection before it is split. Protocols that run over one stream (HTTP/2 for
    /// gRPC, HTTP for volo-http) use it whole; volo-thrift splits it into the halves below.
    type Conn: Connection<Address = Self::Address, ReadHalf = Self::ReadHalf, WriteHalf = Self::WriteHalf>;
    /// The read half. Its [`AsyncExt::Handle`] is the connection's lifecycle handle, which the
    /// protocol layer drives at fixed points of an RPC.
    type ReadHalf: AsyncRead + AsyncExt + Send + Sync + Unpin + 'static;
    /// The write half. The default codecs use its [`AsyncExt::ready`] to detect closed
    /// connections before reusing them.
    type WriteHalf: AsyncWrite + AsyncExt + Send + Sync + Unpin + 'static;

    /// Dials `addr`.
    fn make_connection(
        &self,
        addr: Self::Address,
    ) -> impl Future<Output = io::Result<Self::Conn>> + Send;

    /// Dials `addr` and splits the connection into its read and write halves.
    fn make_transport(
        &self,
        addr: Self::Address,
    ) -> impl Future<Output = io::Result<(Self::ReadHalf, Self::WriteHalf)>> + Send {
        async move { self.make_connection(addr).await.map(Connection::into_split) }
    }

    fn set_connect_timeout(&mut self, timeout: Option<Duration>);
    fn set_read_timeout(&mut self, timeout: Option<Duration>);
    fn set_write_timeout(&mut self, timeout: Option<Duration>);

    /// How the protocol layer should treat connections to `addr`. Decided before dialing, so a
    /// transport that pools connections itself is never put through the caller's pool.
    ///
    /// The default is a plain socket: pooled by the caller, able to multiplex.
    fn capabilities(&self, _addr: &Self::Address) -> TransportCapabilities {
        TransportCapabilities::default()
    }
}

/// Transport properties the protocol layer needs before dialing an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportCapabilities {
    /// Every connection to this address pools itself: the caller must not pool them and must
    /// recycle them through the connection handle after each RPC.
    ///
    /// This is the per-address answer, given before dialing. The protocol layer also checks the
    /// selected connection's
    /// [`ConnHandle::manages_own_pool`](super::ext::ConnHandle::manages_own_pool)
    /// before returning it to a pool.
    pub manages_own_pool: bool,
    /// Several in-flight requests may share one connection.
    pub supports_multiplex: bool,
}

impl Default for TransportCapabilities {
    fn default() -> Self {
        Self {
            manages_own_pool: false,
            supports_multiplex: true,
        }
    }
}

/// Dials with the left maker for an [`Either::Left`] address and with the right one for an
/// [`Either::Right`] address.
///
/// Typical use is a transport outside volo on the left and [`DefaultMakeTransport`] on the right,
/// so that a client reaches both through one maker whose address type is
/// `Either<A::Address, B::Address>`. The connections and halves are [`Either`] too, so the
/// protocol layer stays statically dispatched over both transports.
#[derive(Clone, Debug)]
pub struct EitherMakeTransport<A, B> {
    left: A,
    right: B,
}

impl<A, B> EitherMakeTransport<A, B> {
    pub const fn new(left: A, right: B) -> Self {
        Self { left, right }
    }
}

impl<A, B> MakeTransport for EitherMakeTransport<A, B>
where
    A: MakeTransport,
    B: MakeTransport,
{
    type Address = Either<A::Address, B::Address>;
    type Conn = Either<A::Conn, B::Conn>;
    type ReadHalf = Either<A::ReadHalf, B::ReadHalf>;
    type WriteHalf = Either<A::WriteHalf, B::WriteHalf>;

    async fn make_connection(&self, addr: Self::Address) -> io::Result<Self::Conn> {
        match addr {
            Either::Left(addr) => self.left.make_connection(addr).await.map(Either::Left),
            Either::Right(addr) => self.right.make_connection(addr).await.map(Either::Right),
        }
    }

    fn set_connect_timeout(&mut self, timeout: Option<Duration>) {
        self.left.set_connect_timeout(timeout);
        self.right.set_connect_timeout(timeout);
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.left.set_read_timeout(timeout);
        self.right.set_read_timeout(timeout);
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.left.set_write_timeout(timeout);
        self.right.set_write_timeout(timeout);
    }

    #[inline]
    fn capabilities(&self, addr: &Self::Address) -> TransportCapabilities {
        match addr {
            Either::Left(addr) => self.left.capabilities(addr),
            Either::Right(addr) => self.right.capabilities(addr),
        }
    }
}

/// The built-in transport: dials TCP socket addresses.
#[derive(Default, Debug, Clone)]
pub struct DefaultMakeTransport {
    cfg: Config,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct Config {
    pub connect_timeout: Option<Duration>,
    pub read_timeout: Option<Duration>,
    pub write_timeout: Option<Duration>,
}

impl Config {
    pub fn new(
        connect_timeout: Option<Duration>,
        read_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
    ) -> Self {
        Self {
            connect_timeout,
            read_timeout,
            write_timeout,
        }
    }

    pub fn with_connect_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn with_read_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.read_timeout = timeout;
        self
    }

    pub fn with_write_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.write_timeout = timeout;
        self
    }
}

impl DefaultMakeTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// A maker with the given socket configuration.
    pub const fn with_config(cfg: Config) -> Self {
        Self { cfg }
    }

    pub const fn config(&self) -> &Config {
        &self.cfg
    }

    pub const fn config_mut(&mut self) -> &mut Config {
        &mut self.cfg
    }
}

impl MakeTransport for DefaultMakeTransport {
    type Address = SocketAddr;
    type Conn = Conn;
    type ReadHalf = tcp::OwnedReadHalf;
    type WriteHalf = tcp::OwnedWriteHalf;

    async fn make_connection(&self, addr: SocketAddr) -> io::Result<Conn> {
        let stream = make_tcp_connection(&self.cfg, addr).await?;
        stream.set_nodelay(true)?;
        Ok(Conn::new(
            stream,
            ConnInfo {
                peer_addr: Some(addr),
            },
        ))
    }

    fn set_connect_timeout(&mut self, timeout: Option<Duration>) {
        self.cfg = self.cfg.with_connect_timeout(timeout);
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.cfg = self.cfg.with_read_timeout(timeout);
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.cfg = self.cfg.with_write_timeout(timeout);
    }
}

pub(super) async fn make_tcp_connection(
    cfg: &Config,
    addr: SocketAddr,
) -> Result<TcpStream, io::Error> {
    let domain = Domain::for_address(addr);
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_nonblocking(true)?;
    socket.set_read_timeout(cfg.read_timeout)?;
    socket.set_write_timeout(cfg.write_timeout)?;

    #[cfg(unix)]
    let socket = unsafe {
        use std::os::unix::io::{FromRawFd, IntoRawFd};
        TcpSocket::from_raw_fd(socket.into_raw_fd())
    };
    #[cfg(windows)]
    let socket = unsafe {
        use std::os::windows::io::{FromRawSocket, IntoRawSocket};
        TcpSocket::from_raw_socket(socket.into_raw_socket())
    };

    let connect = socket.connect(addr);

    if let Some(conn_timeout) = cfg.connect_timeout {
        timeout(conn_timeout, connect).await?
    } else {
        connect.await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fmt,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    /// The single-address contract: `DefaultMakeTransport` connects to exactly the address it is
    /// given and returns the error directly on failure. It never silently redials another address.
    #[tokio::test]
    async fn default_make_transport_tcp_failure_is_reported() {
        let mkt = DefaultMakeTransport::default();
        // An address with no listener; connecting must fail rather than fall back elsewhere.
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let res = mkt.make_transport(addr).await;
        assert!(res.is_err(), "connecting to a closed TCP port must fail");
    }

    /// The address type of a transport outside volo.
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct MeshAddr(u16);

    impl fmt::Display for MeshAddr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "mesh://{}", self.0)
        }
    }

    /// A maker that fails every dial with its own name, so a test can tell which side of an
    /// [`EitherMakeTransport`] was chosen. It reports the capabilities of a self-pooling transport.
    #[derive(Clone)]
    struct NamedMaker {
        name: &'static str,
        timeouts: std::sync::Arc<std::sync::Mutex<Vec<Option<Duration>>>>,
        dials: std::sync::Arc<AtomicUsize>,
    }

    impl NamedMaker {
        fn new(name: &'static str) -> Self {
            Self {
                name,
                timeouts: Default::default(),
                dials: Default::default(),
            }
        }
    }

    /// Its connections never exist; the TCP connection type stands in for them.
    impl Connection for MeshConn {
        type Address = MeshAddr;
        type ReadHalf = tcp::OwnedReadHalf;
        type WriteHalf = tcp::OwnedWriteHalf;

        fn peer_addr(&self) -> Option<MeshAddr> {
            None
        }

        fn into_split(self) -> (Self::ReadHalf, Self::WriteHalf) {
            self.0.into_split()
        }
    }

    struct MeshConn(TcpStream);

    impl MakeTransport for NamedMaker {
        type Address = MeshAddr;
        type Conn = MeshConn;
        type ReadHalf = tcp::OwnedReadHalf;
        type WriteHalf = tcp::OwnedWriteHalf;

        async fn make_connection(&self, addr: MeshAddr) -> io::Result<MeshConn> {
            self.dials.fetch_add(1, Ordering::Relaxed);
            Err(io::Error::other(format!("{} dialed {addr}", self.name)))
        }

        fn set_connect_timeout(&mut self, timeout: Option<Duration>) {
            self.timeouts.lock().unwrap().push(timeout);
        }

        fn set_read_timeout(&mut self, _timeout: Option<Duration>) {}

        fn set_write_timeout(&mut self, _timeout: Option<Duration>) {}

        fn capabilities(&self, _addr: &MeshAddr) -> TransportCapabilities {
            TransportCapabilities {
                manages_own_pool: true,
                supports_multiplex: false,
            }
        }
    }

    #[tokio::test]
    async fn either_make_transport_routes_by_variant() {
        let mkt = EitherMakeTransport::new(NamedMaker::new("mesh"), DefaultMakeTransport::new());
        let mesh: Either<MeshAddr, SocketAddr> = Either::Left(MeshAddr(1));
        let ip: Either<MeshAddr, SocketAddr> =
            Either::Right("127.0.0.1:1".parse::<SocketAddr>().unwrap());

        // The left side owns `Left` addresses: its capabilities and its dial.
        assert!(mkt.capabilities(&mesh).manages_own_pool);
        assert!(!mkt.capabilities(&mesh).supports_multiplex);
        let err = mkt
            .make_transport(mesh)
            .await
            .expect_err("left dial fails by design");
        assert_eq!(err.to_string(), "mesh dialed mesh://1");

        // The right side owns `Right` addresses and keeps the socket defaults.
        assert_eq!(mkt.capabilities(&ip), TransportCapabilities::default());
        let err = mkt
            .make_transport(ip)
            .await
            .expect_err("no listener on port 1");
        assert_ne!(err.to_string(), "mesh dialed mesh://1");
    }

    #[test]
    fn either_make_transport_forwards_timeouts_to_both_sides() {
        let left = NamedMaker::new("left");
        let seen = left.timeouts.clone();
        let mut mkt = EitherMakeTransport::new(left, DefaultMakeTransport::new());
        mkt.set_connect_timeout(Some(Duration::from_millis(7)));
        assert_eq!(*seen.lock().unwrap(), vec![Some(Duration::from_millis(7))]);
        assert_eq!(
            mkt.right.config().connect_timeout,
            Some(Duration::from_millis(7))
        );
    }
}
