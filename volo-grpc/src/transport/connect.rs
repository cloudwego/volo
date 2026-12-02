//! One HTTP/2 connection per address, dialed with the client's [`MakeTransport`].

use std::{
    collections::HashMap,
    io,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use http_body::Frame;
use http_body_util::StreamBody;
use hyper::client::conn::http2::{Builder, SendRequest};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite};
use volo::net::{Addr, dial::MakeTransport};

use crate::{Status, client::Http2Config};

/// The request body the connections carry.
pub(crate) type Body = StreamBody<crate::BoxStream<'static, Result<Frame<Bytes>, Status>>>;

/// How long a connection that no request uses is kept.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// The client's HTTP/2 connections, one per address.
///
/// gRPC multiplexes every request to a peer over one HTTP/2 connection, so the pool holds at
/// most one connection per address value.
pub(crate) struct ConnPool<MkT: MakeTransport> {
    make_transport: MkT,
    builder: Builder<TokioExecutor>,
    conns: Arc<Mutex<Conns<MkT::Address>>>,
    idle_timeout: Duration,
    /// Set by the first checkout, which starts the sweeper: the first moment a runtime is known
    /// to be at hand.
    sweeper_started: AtomicBool,
}

struct Conns<A> {
    by_addr: HashMap<A, Entry>,
    next_generation: u64,
}

enum Entry {
    /// Being dialed; checkouts that arrive meanwhile await the same dial.
    Connecting {
        dial: Dial,
        generation: u64,
        started: Instant,
    },
    Ready {
        sender: SendRequest<Body>,
        generation: u64,
        last_used: Instant,
    },
}

/// A dial running on a task of its own, shared by every checkout waiting for it.
type Dial = Shared<BoxFuture<'static, Result<SendRequest<Body>, Arc<io::Error>>>>;

/// A connection handed out by [`ConnPool::checkout`].
pub(crate) struct Checkout {
    pub(crate) sender: SendRequest<Body>,
    /// Numbers the pool's connections in the order they were dialed.
    pub(crate) generation: u64,
    /// Whether the connection, or the dial that produced it, existed before this checkout. A
    /// request such a connection hands back unsent is worth sending again over a fresh one.
    pub(crate) reused: bool,
}

impl<MkT> ConnPool<MkT>
where
    MkT: MakeTransport,
    MkT::Conn: AsyncRead + AsyncWrite + Unpin,
{
    /// A pool that dials with `make_transport` and configures its connections from
    /// `http2_config`.
    pub(crate) fn new(http2_config: &Http2Config, make_transport: MkT) -> Self {
        let mut builder = Builder::new(TokioExecutor::new());
        builder
            .timer(TokioTimer::new())
            .initial_stream_window_size(http2_config.init_stream_window_size)
            .initial_connection_window_size(http2_config.init_connection_window_size)
            .max_frame_size(http2_config.max_frame_size)
            .adaptive_window(http2_config.adaptive_window)
            .keep_alive_interval(http2_config.http2_keepalive_interval)
            .keep_alive_timeout(http2_config.http2_keepalive_timeout)
            .keep_alive_while_idle(http2_config.http2_keepalive_while_idle)
            .max_concurrent_reset_streams(http2_config.max_concurrent_reset_streams)
            .max_send_buf_size(http2_config.max_send_buf_size);
        Self {
            make_transport,
            builder,
            conns: Arc::new(Mutex::new(Conns {
                by_addr: HashMap::new(),
                next_generation: 0,
            })),
            idle_timeout: IDLE_TIMEOUT,
            sweeper_started: AtomicBool::new(false),
        }
    }

    /// The connection to `addr`, dialed when there is none to trust.
    pub(crate) async fn checkout(&self, addr: MkT::Address) -> io::Result<Checkout> {
        if self
            .sweeper_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.spawn_sweeper();
        }
        let (dial, generation, reused) = {
            let now = Instant::now();
            let mut conns = self.lock();
            if let Some(Entry::Ready {
                sender,
                generation,
                last_used,
            }) = conns.by_addr.get_mut(&addr)
            {
                if !sender.is_closed() && now.duration_since(*last_used) < self.idle_timeout {
                    *last_used = now;
                    return Ok(Checkout {
                        sender: sender.clone(),
                        generation: *generation,
                        reused: true,
                    });
                }
            }
            match conns.by_addr.get(&addr) {
                Some(Entry::Connecting {
                    dial, generation, ..
                }) => (dial.clone(), *generation, true),
                // No connection, or one that closed or sat idle too long: dial.
                _ => {
                    let generation = conns.next_generation;
                    conns.next_generation += 1;
                    let dial = self.dial(addr.clone(), generation);
                    conns.by_addr.insert(
                        addr,
                        Entry::Connecting {
                            dial: dial.clone(),
                            generation,
                            started: now,
                        },
                    );
                    (dial, generation, false)
                }
            }
        };
        match dial.await {
            Ok(sender) => Ok(Checkout {
                sender,
                generation,
                reused,
            }),
            Err(err) => Err(io::Error::new(err.kind(), err)),
        }
    }

    /// Forgets connection `generation` to `addr`, over which a request failed before reaching
    /// the peer, so that the next checkout dials anew; a newer connection is left alone.
    pub(crate) fn evict(&self, addr: &MkT::Address, generation: u64) {
        let mut conns = self.lock();
        if matches!(
            conns.by_addr.get(addr),
            Some(Entry::Ready { generation: current, .. }) if *current == generation
        ) {
            conns.by_addr.remove(addr);
        }
    }

    /// Dials `addr` and completes the HTTP/2 handshake on a task of its own, so that a request
    /// cancelled meanwhile does not stall the dial, then records the outcome as connection
    /// `generation`. A second task drives the connection until it closes, which it does once
    /// every sender is gone and the last stream has ended.
    fn dial(&self, addr: MkT::Address, generation: u64) -> Dial {
        let make_transport = self.make_transport.clone();
        let builder = self.builder.clone();
        let mut settle = SettleOnDrop {
            conns: Arc::clone(&self.conns),
            addr: addr.clone(),
            generation,
            sender: None,
        };
        tokio::spawn(async move {
            let dialed = async {
                let conn = make_transport.make_connection(addr).await?;
                let (sender, connection) = builder
                    .handshake(TokioIo::new(conn))
                    .await
                    .map_err(io::Error::other)?;
                tokio::spawn(async move {
                    if let Err(err) = connection.await {
                        tracing::debug!("[VOLO] gRPC connection closed: {err}");
                    }
                });
                Ok::<_, io::Error>(sender)
            }
            .await
            .map_err(Arc::new);
            settle.sender = dialed.as_ref().ok().cloned();
            // Settles before the waiters see the result.
            drop(settle);
            dialed
        })
        .map(|joined| joined.unwrap_or_else(|err| Err(Arc::new(io::Error::other(err)))))
        .boxed()
        .shared()
    }

    fn lock(&self) -> MutexGuard<'_, Conns<MkT::Address>> {
        self.conns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the task that drops closed and idle connections once per idle timeout, so that a
    /// client which falls quiet does not hold its connections open. It ends with the pool.
    fn spawn_sweeper(&self) {
        let conns = Arc::downgrade(&self.conns);
        let idle_timeout = self.idle_timeout;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(idle_timeout).await;
                let Some(conns) = conns.upgrade() else {
                    return;
                };
                conns
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .sweep(Instant::now(), idle_timeout);
            }
        });
    }
}

/// Records how a dial ended when dropped, so that a dial task which panics or is cancelled does
/// not leave behind a `Connecting` entry whose stored error every later checkout would replay.
struct SettleOnDrop<A: Addr> {
    conns: Arc<Mutex<Conns<A>>>,
    addr: A,
    generation: u64,
    /// The connection, once the dial has succeeded.
    sender: Option<SendRequest<Body>>,
}

impl<A> Drop for SettleOnDrop<A>
where
    A: Addr,
{
    fn drop(&mut self) {
        self.conns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .settle(&self.addr, self.generation, self.sender.take());
    }
}

impl<A> Conns<A>
where
    A: Addr,
{
    /// Records how dial `generation` of `addr` ended, unless the pool has since moved on.
    fn settle(&mut self, addr: &A, generation: u64, sender: Option<SendRequest<Body>>) {
        if !matches!(
            self.by_addr.get(addr),
            Some(Entry::Connecting { generation: current, .. }) if *current == generation
        ) {
            return;
        }
        match sender {
            Some(sender) => {
                self.by_addr.insert(
                    addr.clone(),
                    Entry::Ready {
                        sender,
                        generation,
                        last_used: Instant::now(),
                    },
                );
            }
            None => {
                self.by_addr.remove(addr);
            }
        }
    }

    /// Drops the connections that closed or that no request has used for `idle_timeout`, and
    /// the dials still pending after as long.
    fn sweep(&mut self, now: Instant, idle_timeout: Duration) {
        self.by_addr.retain(|_, entry| match entry {
            Entry::Ready {
                sender, last_used, ..
            } => !sender.is_closed() && now.duration_since(*last_used) < idle_timeout,
            Entry::Connecting { started, .. } => now.duration_since(*started) < idle_timeout,
        });
    }
}

#[cfg(test)]
mod tests {
    //! The connection pool and the transport over it, against real HTTP/2 servers.

    use std::{
        io,
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use bytes::Bytes;
    use faststr::FastStr;
    use futures::StreamExt;
    use http_body::Frame;
    use http_body_util::{Empty, StreamBody};
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use motore::Service;
    use tokio::{
        io::{AsyncRead, AsyncWrite},
        net::{
            TcpListener,
            tcp::{OwnedReadHalf, OwnedWriteHalf},
        },
        sync::watch,
    };
    use volo::net::{
        Either,
        conn::Conn,
        dial::{DefaultMakeTransport, EitherMakeTransport, MakeTransport},
    };

    use super::{Checkout, ConnPool};
    use crate::{
        BoxStream, Request, Response, Status,
        body::BoxBody,
        client::Http2Config,
        codec::{compression::CompressionEncoding, decode::Kind},
        context::ClientContext,
        message::{RecvEntryMessage, SendEntryMessage},
        transport::ClientTransport,
    };

    impl<MkT> ConnPool<MkT>
    where
        MkT: MakeTransport,
        MkT::Conn: AsyncRead + AsyncWrite + Unpin,
    {
        fn len(&self) -> usize {
            self.lock().by_addr.len()
        }

        /// Sets the idle timeout; to be called before the first checkout, which starts the
        /// sweeper.
        fn with_idle_timeout(mut self, idle_timeout: Duration) -> Self {
            self.idle_timeout = idle_timeout;
            self
        }
    }

    /// An HTTP/2 server shaped like a gRPC one: it answers every request with status OK and the
    /// header `x-served-by: <name>`, counts the connections it accepted and the ones that have
    /// ended, and closes them on demand.
    struct TestServer {
        addr: SocketAddr,
        connections: Arc<AtomicUsize>,
        closed: Arc<AtomicUsize>,
        close: watch::Sender<()>,
    }

    impl TestServer {
        async fn start(name: &'static str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let connections = Arc::new(AtomicUsize::new(0));
            let closed = Arc::new(AtomicUsize::new(0));
            let (close, close_rx) = watch::channel(());
            tokio::spawn({
                let connections = Arc::clone(&connections);
                let closed = Arc::clone(&closed);
                async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        connections.fetch_add(1, Ordering::SeqCst);
                        let closed = Arc::clone(&closed);
                        let mut close_rx = close_rx.clone();
                        // Only a close requested from now on applies to this connection.
                        close_rx.borrow_and_update();
                        tokio::spawn(async move {
                            let serve = hyper::server::conn::http2::Builder::new(
                                TokioExecutor::new(),
                            )
                            .serve_connection(
                                TokioIo::new(stream),
                                service_fn(
                                    move |_: http::Request<hyper::body::Incoming>| async move {
                                        http::Response::builder()
                                            .header("content-type", "application/grpc")
                                            .header("grpc-status", "0")
                                            .header("x-served-by", name)
                                            .body(Empty::<Bytes>::new())
                                    },
                                ),
                            );
                            // Dropping the connection closes the socket.
                            tokio::select! {
                                _ = serve => {}
                                _ = close_rx.changed() => {}
                            }
                            closed.fetch_add(1, Ordering::SeqCst);
                        });
                    }
                }
            });
            Self {
                addr,
                connections,
                closed,
                close,
            }
        }

        /// Closes every connection accepted so far.
        fn close_connections(&self) {
            let _ = self.close.send(());
        }

        /// How many connections the server has accepted.
        fn connections(&self) -> usize {
            self.connections.load(Ordering::SeqCst)
        }

        /// How many connections have ended, by either side.
        fn closed(&self) -> usize {
            self.closed.load(Ordering::SeqCst)
        }
    }

    /// Dials `target` whatever address it is given, so that in a composed transport
    /// `Either::Right(a)` reaches a different peer than `Either::Left(a)`.
    #[derive(Clone)]
    struct Reroute {
        target: SocketAddr,
        inner: DefaultMakeTransport,
    }

    impl MakeTransport for Reroute {
        type Address = SocketAddr;
        type Conn = Conn;
        type ReadHalf = OwnedReadHalf;
        type WriteHalf = OwnedWriteHalf;

        async fn make_connection(&self, _addr: SocketAddr) -> io::Result<Conn> {
            self.inner.make_connection(self.target).await
        }

        fn set_connect_timeout(&mut self, timeout: Option<Duration>) {
            self.inner.set_connect_timeout(timeout);
        }

        fn set_read_timeout(&mut self, timeout: Option<Duration>) {
            self.inner.set_read_timeout(timeout);
        }

        fn set_write_timeout(&mut self, timeout: Option<Duration>) {
            self.inner.set_write_timeout(timeout);
        }
    }

    /// Panics on its first dial and dials normally from then on.
    #[derive(Clone)]
    struct PanicOnce {
        inner: DefaultMakeTransport,
        armed: Arc<AtomicBool>,
    }

    impl MakeTransport for PanicOnce {
        type Address = SocketAddr;
        type Conn = Conn;
        type ReadHalf = OwnedReadHalf;
        type WriteHalf = OwnedWriteHalf;

        async fn make_connection(&self, addr: SocketAddr) -> io::Result<Conn> {
            if self.armed.swap(false, Ordering::SeqCst) {
                panic!("the first dial panics");
            }
            self.inner.make_connection(addr).await
        }

        fn set_connect_timeout(&mut self, timeout: Option<Duration>) {
            self.inner.set_connect_timeout(timeout);
        }

        fn set_read_timeout(&mut self, timeout: Option<Duration>) {
            self.inner.set_read_timeout(timeout);
        }

        fn set_write_timeout(&mut self, timeout: Option<Duration>) {
            self.inner.set_write_timeout(timeout);
        }
    }

    /// A message without bytes: it sends an empty body and accepts any body in return.
    struct Nothing;

    impl SendEntryMessage for Nothing {
        fn into_body(
            self,
            _: Option<CompressionEncoding>,
        ) -> BoxStream<'static, Result<Frame<Bytes>, Status>> {
            futures::stream::empty().boxed()
        }
    }

    impl RecvEntryMessage for Nothing {
        fn from_body(
            _: Option<&str>,
            _: BoxBody,
            _: Kind,
            _: Option<CompressionEncoding>,
        ) -> Result<Self, Status> {
            Ok(Nothing)
        }
    }

    fn pool<MkT>(make_transport: MkT) -> ConnPool<MkT>
    where
        MkT: MakeTransport,
        MkT::Conn: AsyncRead + AsyncWrite + Unpin,
    {
        ConnPool::new(&Http2Config::default(), make_transport)
    }

    /// Sends a request over the connection and waits for the answer, which the peer gives only
    /// once it has accepted, and counted, the connection.
    async fn ping(checkout: &mut Checkout) {
        let req = http::Request::builder()
            .method(http::Method::POST)
            .uri("http://test/ping")
            .body(StreamBody::new(futures::stream::empty().boxed()))
            .unwrap();
        checkout.sender.send_request(req).await.unwrap();
    }

    async fn call<MkT>(
        transport: &ClientTransport<Nothing, MkT>,
        addr: MkT::Address,
    ) -> Result<Response<Nothing>, Status>
    where
        MkT: MakeTransport,
        MkT::Conn: AsyncRead + AsyncWrite + Unpin,
    {
        let mut cx = ClientContext::<MkT::Address>::default();
        cx.rpc_info
            .set_method(FastStr::from_static_str("/test.Echo/Call"));
        cx.rpc_info.callee_mut().set_address(addr);
        transport.call(&mut cx, Request::new(Nothing)).await
    }

    fn served_by(resp: &Response<Nothing>) -> &str {
        resp.metadata()
            .get("x-served-by")
            .unwrap()
            .to_str()
            .unwrap()
    }

    async fn wait_until(mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the condition was not met in time");
    }

    #[tokio::test]
    async fn requests_to_one_address_share_one_connection() {
        let server = TestServer::start("a").await;
        let pool = pool(DefaultMakeTransport::new());

        let mut first = pool.checkout(server.addr).await.unwrap();
        ping(&mut first).await;
        let mut second = pool.checkout(server.addr).await.unwrap();
        ping(&mut second).await;

        assert!(!first.reused);
        assert!(second.reused);
        assert_eq!(first.generation, second.generation);
        assert_eq!(server.connections(), 1);
    }

    /// One of the racing requests dials; the others wait for that dial and count as reusing it.
    #[tokio::test]
    async fn requests_that_race_to_a_new_address_wait_for_one_dial() {
        let server = TestServer::start("a").await;
        let pool = pool(DefaultMakeTransport::new());

        let mut checkouts =
            futures::future::join_all((0..8).map(|_| pool.checkout(server.addr))).await;

        let generation = checkouts[0].as_ref().unwrap().generation;
        for checkout in &mut checkouts {
            let checkout = checkout.as_mut().unwrap();
            assert_eq!(checkout.generation, generation);
            ping(checkout).await;
        }
        let dialers = checkouts
            .iter()
            .filter(|checkout| !checkout.as_ref().unwrap().reused)
            .count();
        assert_eq!(dialers, 1);
        assert_eq!(server.connections(), 1);
    }

    /// `Either::Left(a)` and `Either::Right(a)` print alike but are different addresses.
    #[tokio::test]
    async fn addresses_that_print_alike_get_connections_of_their_own() {
        let server = TestServer::start("a").await;
        let pool = pool(EitherMakeTransport::new(
            DefaultMakeTransport::new(),
            DefaultMakeTransport::new(),
        ));
        let left = Either::<SocketAddr, SocketAddr>::Left(server.addr);
        let right = Either::<SocketAddr, SocketAddr>::Right(server.addr);
        assert_eq!(left.to_string(), right.to_string());

        let mut over_left = pool.checkout(left).await.unwrap();
        let mut over_right = pool.checkout(right).await.unwrap();
        ping(&mut over_left).await;
        ping(&mut over_right).await;

        assert!(!over_left.reused);
        assert!(!over_right.reused);
        assert_ne!(over_left.generation, over_right.generation);
        assert_eq!(server.connections(), 2);
        assert!(pool.checkout(left).await.unwrap().reused);
    }

    #[tokio::test]
    async fn a_connection_the_peer_closed_is_replaced() {
        let server = TestServer::start("a").await;
        let pool = pool(DefaultMakeTransport::new());
        let mut first = pool.checkout(server.addr).await.unwrap();
        ping(&mut first).await;

        server.close_connections();
        wait_until(|| first.sender.is_closed()).await;
        let mut second = pool.checkout(server.addr).await.unwrap();
        ping(&mut second).await;

        assert!(!second.reused);
        assert_ne!(second.generation, first.generation);
        assert_eq!(server.connections(), 2);
    }

    /// The sweeper closes an idle connection with no request to prompt it, and a request after
    /// the idle timeout gets a fresh connection.
    #[tokio::test]
    async fn an_idle_connection_is_closed_and_not_reused() {
        let server = TestServer::start("a").await;
        let pool = pool(DefaultMakeTransport::new()).with_idle_timeout(Duration::from_millis(50));
        let mut first = pool.checkout(server.addr).await.unwrap();
        ping(&mut first).await;
        drop(first);

        wait_until(|| server.closed() == 1).await;
        assert_eq!(pool.len(), 0);

        let mut second = pool.checkout(server.addr).await.unwrap();
        ping(&mut second).await;
        assert!(!second.reused);
        assert_eq!(server.connections(), 2);
    }

    #[tokio::test]
    async fn a_failed_dial_is_reported_and_not_kept() {
        let unused = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = unused.local_addr().unwrap();
        drop(unused);
        let pool = pool(DefaultMakeTransport::new());

        assert!(pool.checkout(addr).await.is_err());
        assert_eq!(pool.len(), 0);
    }

    /// A dial task that panics never settles on its own; its entry must still go, or every
    /// request to the address would replay the stored error until the sweeper ran.
    #[tokio::test]
    async fn a_dial_that_panics_is_reported_and_forgotten() {
        let server = TestServer::start("a").await;
        let pool = pool(PanicOnce {
            inner: DefaultMakeTransport::new(),
            armed: Arc::new(AtomicBool::new(true)),
        });

        assert!(pool.checkout(server.addr).await.is_err());
        assert_eq!(pool.len(), 0);

        let mut second = pool.checkout(server.addr).await.unwrap();
        ping(&mut second).await;
        assert!(!second.reused);
        assert_eq!(server.connections(), 1);
    }

    #[tokio::test]
    async fn an_evicted_connection_is_dialed_anew_unless_a_newer_one_exists() {
        let server = TestServer::start("a").await;
        let pool = pool(DefaultMakeTransport::new());
        let mut first = pool.checkout(server.addr).await.unwrap();
        ping(&mut first).await;

        // The generation of a connection that is not the current one evicts nothing.
        pool.evict(&server.addr, first.generation + 1);
        assert!(pool.checkout(server.addr).await.unwrap().reused);

        pool.evict(&server.addr, first.generation);
        let mut second = pool.checkout(server.addr).await.unwrap();
        ping(&mut second).await;

        assert!(!second.reused);
        assert_ne!(second.generation, first.generation);
        assert_eq!(server.connections(), 2);
    }

    /// Two addresses that print alike reach their own peers through the transport, and requests
    /// to the same address share its connection.
    #[tokio::test]
    async fn requests_reach_the_peer_of_their_address_not_of_its_display_form() {
        let left = TestServer::start("left").await;
        let right = TestServer::start("right").await;
        let transport = ClientTransport::<Nothing, _>::new(
            &Http2Config::default(),
            EitherMakeTransport::new(
                DefaultMakeTransport::new(),
                Reroute {
                    target: right.addr,
                    inner: DefaultMakeTransport::new(),
                },
            ),
        );
        // Both addresses print as the left server's socket address.
        let same = left.addr;

        for (addr, name) in [
            (Either::Left(same), "left"),
            (Either::Right(same), "right"),
            (Either::Left(same), "left"),
            (Either::Right(same), "right"),
        ] {
            let resp = call(&transport, addr).await.unwrap();
            assert_eq!(served_by(&resp), name);
        }

        assert_eq!(left.connections(), 1);
        assert_eq!(right.connections(), 1);
    }

    /// A peer that closed its connection, as a restarted server does, is reached again over a
    /// new one.
    #[tokio::test]
    async fn a_call_after_the_peer_closed_its_connection_opens_a_new_one() {
        let server = TestServer::start("a").await;
        let transport = ClientTransport::<Nothing, _>::new(
            &Http2Config::default(),
            DefaultMakeTransport::new(),
        );
        call(&transport, server.addr).await.unwrap();

        server.close_connections();
        wait_until(|| server.closed() == 1).await;
        // Let the client's connection task see the close before the next call.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let resp = call(&transport, server.addr).await.unwrap();

        assert_eq!(served_by(&resp), "a");
        assert_eq!(server.connections(), 2);
    }
}
