#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;
use std::{
    collections::HashMap,
    fmt,
    future::Future,
    hash::Hash,
    io,
    os::fd::{AsRawFd, RawFd},
    pin::Pin,
    sync::{Arc, LazyLock},
    task::{Context, Poll},
    time::Duration,
};

use motore::service::UnaryService;
use pin_project::pin_project;
use shmipc::{
    session::SessionManager,
    transport::{TransportConnect, TransportStream},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpStream, UnixStream, tcp, unix},
    sync::{OnceCell, RwLock},
};
use volo::net::dial::{MakeTransport, TransportCapabilities};

type SharedInitCell<V, E> = Arc<OnceCell<Result<Arc<V>, Arc<E>>>>;
type SessionManagerCell = SharedInitCell<SessionManager<Connector>, io::Error>;

pub(crate) static SESSION_MANAGERS: LazyLock<RwLock<HashMap<Address, SessionManagerCell>>> =
    LazyLock::new(Default::default);

async fn get_or_insert_cell<K, V>(
    cells: &RwLock<HashMap<K, Arc<OnceCell<V>>>>,
    key: K,
) -> Arc<OnceCell<V>>
where
    K: Eq + Hash,
{
    {
        let read = cells.read().await;
        if let Some(cell) = read.get(&key) {
            return Arc::clone(cell);
        }
    }

    let mut write = cells.write().await;
    Arc::clone(
        write
            .entry(key)
            .or_insert_with(|| Arc::new(OnceCell::new())),
    )
}

async fn remove_cell_if_same<K, V>(
    cells: &RwLock<HashMap<K, Arc<OnceCell<V>>>>,
    key: &K,
    expected: &Arc<OnceCell<V>>,
) where
    K: Eq + Hash,
{
    let mut write = cells.write().await;
    let is_same = write
        .get(key)
        .is_some_and(|current| Arc::ptr_eq(current, expected));
    if is_same {
        write.remove(key);
    }
}

async fn get_or_try_init_shared<E, F, Fut, K, V>(
    cells: &RwLock<HashMap<K, SharedInitCell<V, E>>>,
    key: K,
    init: F,
) -> Result<Arc<V>, Arc<E>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<V, E>>,
    K: Eq + Hash + Clone,
{
    let cell = get_or_insert_cell(cells, key.clone()).await;
    let result = cell
        .get_or_init(|| async { init().await.map(Arc::new).map_err(Arc::new) })
        .await
        .clone();

    // Keep a failed result in this cell long enough for callers that joined this initialization
    // attempt to observe it, but detach the cell from the address map so a later call can retry.
    if result.is_err() {
        remove_cell_if_same(cells, &key, &cell).await;
    }

    result
}

/// The address of a shmipc peer.
///
/// On the client this is the socket the shmipc session runs over (`Tcp` or `Unix`); an accepted
/// server-side stream reports itself as `Client(session, stream)`. It implements
/// [`volo::net::Addr`], so it is the address type of a client that dials shmipc and of a server
/// that listens on it; a client that also reaches plain sockets uses
/// `volo::net::Either<Address, std::net::SocketAddr>`.
#[derive(Clone, Debug)]
pub enum Address {
    // The address must be loopback addr
    Tcp(std::net::SocketAddr),
    Unix(std::os::unix::net::SocketAddr),
    Client(usize, u32),
}

impl From<std::net::SocketAddr> for Address {
    fn from(value: std::net::SocketAddr) -> Self {
        Self::Tcp(value)
    }
}

impl From<std::os::unix::net::SocketAddr> for Address {
    fn from(value: std::os::unix::net::SocketAddr) -> Self {
        Self::Unix(value)
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "shmipc: {addr}"),
            Self::Unix(addr) => {
                #[cfg(target_os = "linux")]
                if let Some(abs_name) = addr.as_abstract_name() {
                    return write!(f, "shmipc: {}", abs_name.escape_ascii());
                }
                if let Some(pathname) = addr.as_pathname() {
                    write!(f, "shmipc: {}", pathname.to_string_lossy())
                } else {
                    f.write_str("shmipc: (unnamed)")
                }
            }
            Self::Client(session, stream) => {
                write!(f, "shmipc: session {session}, stream {stream}")
            }
        }
    }
}

/// What two Unix socket addresses are compared and hashed by, so that `Eq` and `Hash` cannot
/// disagree; both are the identity `volo::net::Addr` requires (pool keys, the session cache, log
/// fields).
#[derive(PartialEq, Eq, Hash)]
enum UdsIdentity<'a> {
    #[cfg(target_os = "linux")]
    Abstract(&'a [u8]),
    Path(&'a std::path::Path),
    /// Unnamed sockets cannot be told apart, and unnamed peers are never dialed.
    Unnamed,
}

fn uds_identity(uds: &std::os::unix::net::SocketAddr) -> UdsIdentity<'_> {
    #[cfg(target_os = "linux")]
    if let Some(name) = uds.as_abstract_name() {
        return UdsIdentity::Abstract(name);
    }
    match uds.as_pathname() {
        Some(path) => UdsIdentity::Path(path),
        None => UdsIdentity::Unnamed,
    }
}

impl PartialEq for Address {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Tcp(self_ip), Self::Tcp(other_ip)) => self_ip == other_ip,
            (Self::Unix(self_uds), Self::Unix(other_uds)) => {
                uds_identity(self_uds) == uds_identity(other_uds)
            }
            (
                Self::Client(self_session, self_stream),
                Self::Client(other_session, other_stream),
            ) => self_session == other_session && self_stream == other_stream,
            _ => false,
        }
    }
}

impl Eq for Address {}

impl Hash for Address {
    fn hash<H>(&self, state: &mut H)
    where
        H: std::hash::Hasher,
    {
        match self {
            Self::Tcp(ip) => {
                state.write_u8(0);
                Hash::hash(ip, state);
            }
            Self::Unix(uds) => {
                state.write_u8(1);
                Hash::hash(&uds_identity(uds), state);
            }
            Self::Client(session_id, stream_id) => {
                state.write_u8(4);
                state.write_usize(*session_id);
                state.write_u32(*stream_id);
            }
        }
    }
}

/// The socket a shmipc session runs over.
pub(crate) enum Backend {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl AsRawFd for Backend {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Tcp(stream) => stream.as_raw_fd(),
            Self::Unix(stream) => stream.as_raw_fd(),
        }
    }
}

#[pin_project(project = BackendReadHalfProj)]
pub(crate) enum BackendReadHalf {
    Tcp(#[pin] tcp::OwnedReadHalf),
    Unix(#[pin] unix::OwnedReadHalf),
}

#[pin_project(project = BackendWriteHalfProj)]
pub(crate) enum BackendWriteHalf {
    Tcp(#[pin] tcp::OwnedWriteHalf),
    Unix(#[pin] unix::OwnedWriteHalf),
}

impl AsyncRead for BackendReadHalf {
    #[inline]
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.project() {
            BackendReadHalfProj::Tcp(half) => half.poll_read(cx, buf),
            BackendReadHalfProj::Unix(half) => half.poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for BackendWriteHalf {
    #[inline]
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.project() {
            BackendWriteHalfProj::Tcp(half) => half.poll_write(cx, buf),
            BackendWriteHalfProj::Unix(half) => half.poll_write(cx, buf),
        }
    }

    #[inline]
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            BackendWriteHalfProj::Tcp(half) => half.poll_flush(cx),
            BackendWriteHalfProj::Unix(half) => half.poll_flush(cx),
        }
    }

    #[inline]
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            BackendWriteHalfProj::Tcp(half) => half.poll_shutdown(cx),
            BackendWriteHalfProj::Unix(half) => half.poll_shutdown(cx),
        }
    }

    #[inline]
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.project() {
            BackendWriteHalfProj::Tcp(half) => half.poll_write_vectored(cx, bufs),
            BackendWriteHalfProj::Unix(half) => half.poll_write_vectored(cx, bufs),
        }
    }

    #[inline]
    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Tcp(half) => half.is_write_vectored(),
            Self::Unix(half) => half.is_write_vectored(),
        }
    }
}

impl TransportStream for Backend {
    type ReadHalf = BackendReadHalf;
    type WriteHalf = BackendWriteHalf;

    fn into_split(self) -> (Self::ReadHalf, Self::WriteHalf) {
        match self {
            Self::Tcp(stream) => {
                let (rh, wh) = stream.into_split();
                (BackendReadHalf::Tcp(rh), BackendWriteHalf::Tcp(wh))
            }
            Self::Unix(stream) => {
                let (rh, wh) = stream.into_split();
                (BackendReadHalf::Unix(rh), BackendWriteHalf::Unix(wh))
            }
        }
    }
}

pub(crate) struct Connector;

impl TransportConnect for Connector {
    type Address = Address;
    type Stream = Backend;

    async fn connect(&self, addr: Self::Address) -> io::Result<Self::Stream> {
        match addr {
            Address::Tcp(addr) => {
                let stream = TcpStream::connect(addr).await?;
                stream.set_nodelay(true)?;
                Ok(Backend::Tcp(stream))
            }
            Address::Unix(addr) => {
                let Some(path) = addr.as_pathname() else {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrNotAvailable,
                        "cannot connect to unnamed socket",
                    ));
                };
                UnixStream::connect(path).await.map(Backend::Unix)
            }
            Address::Client(_, _) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "only tcp and unix address can be used as backend of shmipc",
            )),
        }
    }
}

/// Dials shmipc addresses.
///
/// As a [`UnaryService`] it takes a shmipc [`Address`] and returns a [`Stream`](super::Stream)
/// from the per-address `SessionManager`, which pools streams itself. As a [`MakeTransport`] its
/// address type is [`Address`]; compose it with another maker through
/// [`volo::net::dial::EitherMakeTransport`] to also reach plain sockets.
#[derive(Debug, Default, Clone)]
pub struct ShmipcMakeTransport;

impl ShmipcMakeTransport {
    pub const fn new() -> Self {
        Self
    }
}

impl UnaryService<Address> for ShmipcMakeTransport {
    type Response = super::Stream;
    type Error = io::Error;

    async fn call(&self, addr: Address) -> Result<Self::Response, Self::Error> {
        if matches!(addr, Address::Client(_, _)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "client address cannot be connected",
            ));
        }

        let sm = get_or_try_init_shared(&SESSION_MANAGERS, addr.clone(), || async move {
            let config = super::config::session_manager_config();
            tracing::debug!("ShmipcMakeTransport: config: {config:?}");
            SessionManager::new(config, Connector, addr)
                .await
                .map_err(Into::<io::Error>::into)
        })
        .await
        .map_err(|err| io::Error::new(err.kind(), err.to_string()))?;

        sm.get_stream().map(super::Stream::new).map_err(Into::into)
    }
}

impl MakeTransport for ShmipcMakeTransport {
    type Address = Address;
    type Conn = super::Stream;
    type ReadHalf = super::ReadHalf;
    type WriteHalf = super::WriteHalf;

    async fn make_connection(&self, addr: Address) -> io::Result<super::Stream> {
        self.call(addr).await
    }

    // Session sockets are owned by the shmipc `SessionManager`; the timeouts of the protocol
    // layer do not apply to them.
    fn set_connect_timeout(&mut self, _timeout: Option<Duration>) {}

    fn set_read_timeout(&mut self, _timeout: Option<Duration>) {}

    fn set_write_timeout(&mut self, _timeout: Option<Duration>) {}

    #[inline]
    fn capabilities(&self, _addr: &Address) -> TransportCapabilities {
        // The `SessionManager` pools streams itself, and a stream carries one request at a time.
        TransportCapabilities {
            manages_own_pool: true,
            supports_multiplex: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::Barrier;

    use super::*;

    #[tokio::test]
    async fn same_key_initialization_is_singleflight() {
        const CONCURRENCY: usize = 32;

        let cells = Arc::new(RwLock::new(HashMap::<usize, Arc<OnceCell<usize>>>::new()));
        let barrier = Arc::new(Barrier::new(CONCURRENCY));
        let initializations = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::with_capacity(CONCURRENCY);

        for _ in 0..CONCURRENCY {
            let cells = Arc::clone(&cells);
            let barrier = Arc::clone(&barrier);
            let initializations = Arc::clone(&initializations);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                let cell = get_or_insert_cell(&cells, 1).await;
                *cell
                    .get_or_try_init(|| async {
                        initializations.fetch_add(1, Ordering::Relaxed);
                        tokio::task::yield_now().await;
                        Ok::<_, ()>(42)
                    })
                    .await
                    .unwrap()
            }));
        }

        for task in tasks {
            assert_eq!(task.await.unwrap(), 42);
        }
        assert_eq!(initializations.load(Ordering::Relaxed), 1);
        assert_eq!(cells.read().await.len(), 1);
    }

    #[tokio::test]
    async fn same_key_failed_initialization_is_shared_then_retried() {
        const CONCURRENCY: usize = 32;

        type TestCell = SharedInitCell<usize, &'static str>;

        let cells = Arc::new(RwLock::new(HashMap::<usize, TestCell>::new()));
        let barrier = Arc::new(Barrier::new(CONCURRENCY));
        let initializations = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::with_capacity(CONCURRENCY);

        for _ in 0..CONCURRENCY {
            let cells = Arc::clone(&cells);
            let barrier = Arc::clone(&barrier);
            let initializations = Arc::clone(&initializations);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                get_or_try_init_shared(&cells, 1, || {
                    let cells = Arc::clone(&cells);
                    let initializations = Arc::clone(&initializations);
                    async move {
                        initializations.fetch_add(1, Ordering::Relaxed);

                        // Do not fail until every concurrent caller holds this same cell. This
                        // makes the waiter-sharing assertion deterministic instead of scheduler
                        // dependent.
                        loop {
                            let strong_count = {
                                let read = cells.read().await;
                                Arc::strong_count(read.get(&1).expect("cell must be registered"))
                            };
                            if strong_count > CONCURRENCY {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }

                        Err("injected initialization failure")
                    }
                })
                .await
                .unwrap_err()
            }));
        }

        let mut errors = Vec::with_capacity(CONCURRENCY);
        for task in tasks {
            errors.push(task.await.unwrap());
        }

        assert_eq!(initializations.load(Ordering::Relaxed), 1);
        assert!(
            errors.iter().all(|error| Arc::ptr_eq(error, &errors[0])),
            "all concurrent waiters must observe the same failed attempt"
        );
        assert!(
            cells.read().await.is_empty(),
            "a failed cell must be detached so a later request can retry"
        );

        let value = get_or_try_init_shared(&cells, 1, || async {
            initializations.fetch_add(1, Ordering::Relaxed);
            Ok::<_, &'static str>(42)
        })
        .await
        .unwrap();

        assert_eq!(*value, 42);
        assert_eq!(initializations.load(Ordering::Relaxed), 2);
        assert_eq!(cells.read().await.len(), 1);
    }

    /// The shmipc address is a volo address type in its own right, and keeps its identity when
    /// composed with the built-in one.
    #[test]
    fn shmipc_address_is_an_addr() {
        fn assert_addr<A>()
        where
            A: volo::net::Addr,
        {
        }
        assert_addr::<Address>();
        assert_addr::<volo::net::Either<Address, std::net::SocketAddr>>();

        let shmipc_addr = Address::Tcp("127.0.0.1:8000".parse().unwrap());
        assert_eq!(shmipc_addr, Address::Tcp("127.0.0.1:8000".parse().unwrap()));
        assert_eq!(shmipc_addr.to_string(), "shmipc: 127.0.0.1:8000");

        let composed: volo::net::Either<Address, std::net::SocketAddr> =
            volo::net::Either::Left(shmipc_addr.clone());
        let plain: volo::net::Either<Address, std::net::SocketAddr> = "127.0.0.1:8000"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();
        assert_ne!(
            composed, plain,
            "the same socket address is a different peer per transport"
        );
        assert_eq!(composed.to_string(), "shmipc: 127.0.0.1:8000");
        assert_eq!(plain.to_string(), "127.0.0.1:8000");
    }

    /// Linux abstract names are addresses of their own: distinct names are distinct keys.
    #[cfg(target_os = "linux")]
    #[test]
    fn abstract_unix_names_are_distinct_addresses() {
        use std::collections::HashSet;

        let uds = |name: &[u8]| {
            Address::Unix(std::os::unix::net::SocketAddr::from_abstract_name(name).unwrap())
        };
        let a = uds(b"volo-a");
        assert_eq!(a, uds(b"volo-a"));
        assert_ne!(a, uds(b"volo-b"));
        let keys: HashSet<Address> = [a, uds(b"volo-a"), uds(b"volo-b")].into_iter().collect();
        assert_eq!(keys.len(), 2);
    }

    /// The single-address contract: the maker connects to exactly the address it is given and
    /// surfaces the error instead of falling back elsewhere.
    #[tokio::test]
    async fn make_transport_failure_is_reported() {
        let addr = Address::Tcp("127.0.0.1:1".parse().unwrap());
        let maker = ShmipcMakeTransport::new();
        assert!(maker.capabilities(&addr).manages_own_pool);
        assert!(!maker.capabilities(&addr).supports_multiplex);
        assert!(
            maker.make_transport(addr).await.is_err(),
            "connecting to an unreachable shmipc must fail"
        );
    }
}
