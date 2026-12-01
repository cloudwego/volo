use std::{
    marker::PhantomData,
    net::SocketAddr,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use futures::future::BoxFuture;
use motore::{
    BoxError,
    layer::{Identity, Layer, Stack},
    service::Service,
};
use scopeguard::defer;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::Notify,
};
use tracing::{info, trace};
#[cfg(feature = "multiplex")]
use volo::net::ext::ConnHandle;
use volo::{
    net::{Addr, conn::Connection, ext::AsyncExt, incoming::Incoming},
    service::BoxService,
};

use crate::{
    EntryMessage,
    codec::{
        DefaultMakeCodec, MakeCodec,
        default::{framed::MakeFramedCodec, thrift::MakeThriftCodec, ttheader::MakeTTHeaderCodec},
    },
    context::ServerContext,
    server::layer::biz_error::BizErrorLayer,
    tracing::{DefaultProvider, SpanProvider},
};

mod layer;
pub mod panic_handler;
pub mod router;

pub use router::{NamedService, Router};

/// This is unstable now and may be changed in the future.
#[doc(hidden)]
pub type TraceFn<A = SocketAddr> = fn(&ServerContext<A>);

/// A thrift server.
///
/// `A` is the address type of the transport the server listens on; it defaults to [`SocketAddr`],
/// the address of the built-in socket transport, and is fixed by the listener passed to
/// [`run`](Self::run), whose connections must report peers of that type.
pub struct Server<S, L, Req, MkC, SP, A: Addr = SocketAddr> {
    service: S,
    layer: L,
    make_codec: MkC,
    stat_tracer: Vec<TraceFn<A>>,
    #[cfg(feature = "multiplex")]
    multiplex: bool,
    span_provider: SP,
    shutdown_hooks: Vec<Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>>,
    _marker: PhantomData<Req>,
}

impl<S, Req, A>
    Server<
        S,
        Identity,
        Req,
        DefaultMakeCodec<MakeTTHeaderCodec<MakeFramedCodec<MakeThriftCodec>>>,
        DefaultProvider,
        A,
    >
where
    A: Addr,
{
    pub fn new(service: S) -> Self
    where
        S: Service<ServerContext<A>, Req>,
    {
        Self {
            make_codec: DefaultMakeCodec::default(),
            service,
            layer: Identity::new(),
            stat_tracer: Vec::new(),
            #[cfg(feature = "multiplex")]
            multiplex: false,
            span_provider: DefaultProvider {},
            shutdown_hooks: Vec::new(),
            _marker: PhantomData,
        }
    }
}

impl<A>
    Server<
        Router<A>,
        Identity,
        bytes::Bytes,
        DefaultMakeCodec<MakeTTHeaderCodec<MakeFramedCodec<MakeThriftCodec>>>,
        DefaultProvider,
        A,
    >
where
    A: Addr,
{
    /// Creates a new server with a multi-service router.
    ///
    /// Use this method when you need to serve multiple Thrift services from a single server.
    /// Requests are routed based on the IDL service name (`isn`) field in TTHeader.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use volo_thrift::server::{Router, Server};
    ///
    /// let service_a = volo_gen::a::ServiceAServer::new(ImplA);
    /// let service_b = volo_gen::b::ServiceBServer::new(ImplB);
    ///
    /// let router = Router::new()
    ///     .with_default_service(service_a)
    ///     .add_service(service_b);
    ///
    /// Server::with_router(router)
    ///     .run(addr)
    ///     .await?;
    /// ```
    pub fn with_router(router: Router<A>) -> Self {
        Self {
            make_codec: DefaultMakeCodec::default(),
            service: router,
            layer: Identity::new(),
            stat_tracer: Vec::new(),
            #[cfg(feature = "multiplex")]
            multiplex: false,
            span_provider: DefaultProvider {},
            shutdown_hooks: Vec::new(),
            _marker: PhantomData,
        }
    }
}

impl<S, L, Req, MkC, SP, A> Server<S, L, Req, MkC, SP, A>
where
    A: Addr,
{
    /// Register shutdown hook.
    ///
    /// Hook functions will be called just before volo's own graceful exit code starts, in the
    /// order they were registered.
    pub fn register_shutdown_hook(
        mut self,
        hook: impl FnOnce() -> BoxFuture<'static, ()> + 'static + Send,
    ) -> Self {
        self.shutdown_hooks.push(Box::new(hook));
        self
    }

    /// Adds a new inner layer to the server.
    ///
    /// The layer's `Service` should be `Send + Sync + Clone + 'static`.
    ///
    /// # Order
    ///
    /// Assume we already have two layers: foo and bar. We want to add a new layer baz.
    ///
    /// The current order is: foo -> bar (the request will come to foo first, and then bar).
    ///
    /// After we call `.layer(baz)`, we will get: foo -> bar -> baz.
    pub fn layer<Inner>(self, layer: Inner) -> Server<S, Stack<Inner, L>, Req, MkC, SP, A> {
        Server {
            layer: Stack::new(layer, self.layer),
            service: self.service,
            make_codec: self.make_codec,
            stat_tracer: self.stat_tracer,
            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
            span_provider: self.span_provider,
            shutdown_hooks: self.shutdown_hooks,
            _marker: PhantomData,
        }
    }

    /// Adds a new front layer to the server.
    ///
    /// The layer's `Service` should be `Send + Sync + Clone + 'static`.
    ///
    /// # Order
    ///
    /// Assume we already have two layers: foo and bar. We want to add a new layer baz.
    ///
    /// The current order is: foo -> bar (the request will come to foo first, and then bar).
    ///
    /// After we call `.layer_front(baz)`, we will get: baz -> foo -> bar.
    pub fn layer_front<Front>(self, layer: Front) -> Server<S, Stack<L, Front>, Req, MkC, SP, A> {
        Server {
            layer: Stack::new(self.layer, layer),
            service: self.service,
            make_codec: self.make_codec,
            stat_tracer: self.stat_tracer,
            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
            span_provider: self.span_provider,
            shutdown_hooks: self.shutdown_hooks,
            _marker: PhantomData,
        }
    }

    /// This is unstable now and may be changed in the future.
    #[doc(hidden)]
    pub fn stat_tracer(mut self, trace_fn: TraceFn<A>) -> Self {
        self.stat_tracer.push(trace_fn);
        self
    }

    /// Set the codec to use for the server.
    ///
    /// This should not be used by most users, Volo has already provided a default encoder.
    /// This is only useful if you want to customize some protocol.
    ///
    /// If you only want to transform metadata across microservices, you can use [`metainfo`] to do
    /// this.
    #[doc(hidden)]
    pub fn make_codec<MakeCodec>(
        self,
        make_codec: MakeCodec,
    ) -> Server<S, L, Req, MakeCodec, SP, A> {
        Server {
            layer: self.layer,
            service: self.service,
            make_codec,
            stat_tracer: self.stat_tracer,
            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
            span_provider: self.span_provider,
            shutdown_hooks: self.shutdown_hooks,
            _marker: PhantomData,
        }
    }

    /// The main entry point for the server.
    ///
    /// The listener's connections must report peers of the server's address type `A`:
    /// [`SocketAddr`] for the built-in TCP listener, a transport's own type for its listener, and
    /// `Either` of both for an [`EitherIncoming`](volo::net::EitherIncoming).
    pub async fn run<MI>(self, make_incoming: MI) -> Result<(), BoxError>
    where
        MI: volo::net::incoming::MakeIncoming,
        MI::Incoming: Incoming<Conn: Connection<Address = A>>,
        L: Layer<BoxService<ServerContext<A>, Req, S::Response, crate::ServerError>>,
        L::Service: Service<ServerContext<A>, Req, Response = S::Response, Error = crate::ServerError>
            + Send
            + 'static
            + Sync,
        MkC: MakeCodec<
                <<MI::Incoming as Incoming>::Conn as Connection>::ReadHalf,
                <<MI::Incoming as Incoming>::Conn as Connection>::WriteHalf,
            >,
        Req: EntryMessage + Send + 'static,
        S: Service<ServerContext<A>, Req, Error = crate::ServerError> + Send + 'static + Sync,
        S::Response: EntryMessage + Send + 'static + Sync,
        SP: SpanProvider,
    {
        // init server
        // inject biz error layer first
        let service = Arc::new(
            self.layer
                .layer(BoxService::new(BizErrorLayer::new().layer(self.service))),
        );
        // TODO(lyf1999): type annotation is needed here, figure out why
        let stat_tracer: Arc<[TraceFn<A>]> = Arc::from(self.stat_tracer);

        let mut incoming = make_incoming.make_incoming().await?;
        info!("[VOLO] server start at: {:?}", incoming);

        let conn_cnt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gconn_cnt = conn_cnt.clone();
        let (exit_notify, exit_flag, exit_mark) = (
            Arc::new(Notify::const_new()),
            Arc::new(parking_lot::RwLock::new(false)),
            Arc::new(std::sync::atomic::AtomicBool::default()),
        );
        let (exit_notify_inner, exit_flag_inner, exit_mark_inner) =
            (exit_notify.clone(), exit_flag.clone(), exit_mark.clone());

        // spawn accept loop
        let handler = tokio::spawn(async move {
            let exit_flag = exit_flag_inner.clone();
            loop {
                if *exit_flag.read() {
                    break Ok(());
                }
                match incoming.accept().await {
                    Ok(Some(conn)) => {
                        let peer_addr = conn.peer_addr();
                        trace!("[VOLO] accept connection from: {:?}", peer_addr);
                        let (rh, wh) = conn.into_split();

                        #[cfg(feature = "multiplex")]
                        if self.multiplex {
                            tokio::spawn(handle_conn_multiplex(
                                rh,
                                wh,
                                service.clone(),
                                self.make_codec.clone(),
                                stat_tracer.clone(),
                                exit_notify_inner.clone(),
                                exit_mark_inner.clone(),
                                conn_cnt.clone(),
                                peer_addr,
                            ));
                        } else {
                            tokio::spawn(handle_conn(
                                rh,
                                wh,
                                service.clone(),
                                self.make_codec.clone(),
                                stat_tracer.clone(),
                                exit_notify_inner.clone(),
                                exit_mark_inner.clone(),
                                conn_cnt.clone(),
                                peer_addr,
                                self.span_provider.clone(),
                            ));
                        }
                        #[cfg(not(feature = "multiplex"))]
                        tokio::spawn(handle_conn(
                            rh,
                            wh,
                            service.clone(),
                            self.make_codec.clone(),
                            stat_tracer.clone(),
                            exit_notify_inner.clone(),
                            exit_mark_inner.clone(),
                            conn_cnt.clone(),
                            peer_addr,
                            self.span_provider.clone(),
                        ));
                    }
                    // no more incoming connections
                    Ok(None) => break Ok(()),
                    Err(e) => break Err(e),
                }
            }
        });

        #[cfg(target_family = "unix")]
        {
            // graceful shutdown
            let mut sigint =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
            let mut sighup =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

            // graceful shutdown handler
            tokio::select! {
                _ = sigint.recv() => {}
                _ = sighup.recv() => {}
                _ = sigterm.recv() => {}
                res = handler => {
                    match res {
                        Ok(res) => {
                            match res {
                                Ok(()) => {}
                                Err(e) => return Err(Box::new(e))
                            };
                        }
                        Err(e) => return Err(Box::new(e)),
                    }
                }
            }
        }

        // graceful shutdown handler for windows
        #[cfg(target_family = "windows")]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            res = handler => {
                match res {
                    Ok(res) => {
                        match res {
                            Ok(()) => {}
                            Err(e) => return Err(Box::new(e))
                        };
                    }
                    Err(e) => return Err(Box::new(e)),
                }
            }
        }

        if !self.shutdown_hooks.is_empty() {
            info!("[VOLO] call shutdown hooks");

            for hook in self.shutdown_hooks {
                (hook)().await;
            }
        }

        // received signal, graceful shutdown now
        info!("[VOLO] received signal, gracefully exiting now");
        *exit_flag.write() = true;
        exit_mark.store(true, Ordering::Relaxed);

        // Now we won't accept new connections.
        // And we want to send crrst reply to the peers in the short future.
        if gconn_cnt.load(Ordering::Relaxed) != 0 {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        exit_notify.notify_waiters();

        // wait for all connections to be closed
        for _ in 0..28 {
            if gconn_cnt.load(Ordering::Relaxed) == 0 {
                break;
            }
            trace!(
                "[VOLO] gracefully exiting, remaining connection count: {}",
                gconn_cnt.load(Ordering::Relaxed)
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Ok(())
    }

    #[cfg(feature = "multiplex")]
    /// Use multiplexing to handle multiple requests in one connection.
    ///
    /// Not recommend for most users.
    #[doc(hidden)]
    pub fn multiplex(self, multiplex: bool) -> Server<S, L, Req, MkC, SP, A> {
        Server {
            layer: self.layer,
            service: self.service,
            make_codec: self.make_codec,
            stat_tracer: self.stat_tracer,
            multiplex,
            span_provider: self.span_provider,
            shutdown_hooks: self.shutdown_hooks,
            _marker: PhantomData,
        }
    }

    pub fn span_provider<P>(self, provider: P) -> Server<S, L, Req, MkC, P, A>
    where
        P: SpanProvider,
    {
        Server {
            layer: self.layer,
            service: self.service,
            make_codec: self.make_codec,
            stat_tracer: self.stat_tracer,
            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
            span_provider: provider,
            shutdown_hooks: self.shutdown_hooks,
            _marker: PhantomData,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_conn<A, MkC, R, Req, Resp, SP, Svc, W>(
    rh: R,
    wh: W,
    service: Svc,
    make_codec: MkC,
    stat_tracer: Arc<[TraceFn<A>]>,
    exit_notify: Arc<Notify>,
    exit_mark: Arc<std::sync::atomic::AtomicBool>,
    conn_cnt: Arc<std::sync::atomic::AtomicUsize>,
    peer_addr: Option<A>,
    span_provider: SP,
) where
    A: Addr,
    MkC: MakeCodec<R, W>,
    R: AsyncRead + AsyncExt + Unpin + Send + Sync + 'static,
    Req: EntryMessage + Send + 'static,
    Resp: EntryMessage + Send + 'static,
    SP: SpanProvider,
    Svc: Service<ServerContext<A>, Req, Response = Resp> + Clone + Send + 'static,
    Svc::Error: Send,
    Svc::Error: Into<crate::ServerError>,
    W: AsyncWrite + Unpin + Send + Sync + 'static,
{
    conn_cnt.fetch_add(1, Ordering::Relaxed);
    defer! {
        conn_cnt.fetch_sub(1, Ordering::Relaxed);
    }

    let handle = rh.handle();
    let (encoder, decoder) = make_codec.make_codec(rh, wh);

    tracing::trace!(
        "[VOLO] handle conn by ping-pong, peer_addr: {:?}",
        peer_addr
    );
    crate::transport::pingpong::serve(
        encoder,
        decoder,
        handle,
        exit_notify.notified(),
        exit_mark,
        &service,
        stat_tracer,
        peer_addr,
        span_provider,
    )
    .await;
}

#[cfg(feature = "multiplex")]
#[allow(clippy::too_many_arguments)]
async fn handle_conn_multiplex<A, MkC, R, Req, Resp, Svc, W>(
    rh: R,
    wh: W,
    service: Svc,
    make_codec: MkC,
    stat_tracer: Arc<[TraceFn<A>]>,
    exit_notify: Arc<Notify>,
    exit_mark: Arc<std::sync::atomic::AtomicBool>,
    conn_cnt: Arc<std::sync::atomic::AtomicUsize>,
    peer_addr: Option<A>,
) where
    A: Addr,
    MkC: MakeCodec<R, W>,
    R: AsyncRead + AsyncExt + Unpin + Send + Sync + 'static,
    Req: EntryMessage + Send + 'static,
    Resp: EntryMessage + Send + 'static,
    Svc: Service<ServerContext<A>, Req, Response = Resp> + Clone + Send + 'static + Sync,
    Svc::Error: Into<crate::ServerError> + Send,
    W: AsyncWrite + Unpin + Send + Sync + 'static,
{
    // A connection whose transport cannot multiplex (shmipc) is closed before it is counted.
    let mut handle = rh.handle();
    if !handle.supports_multiplex() {
        tracing::error!(
            "[VOLO] multiplex is not supported by the transport, peer_addr: {:?}",
            peer_addr
        );
        let _ = handle.close().await;
        return;
    }

    conn_cnt.fetch_add(1, Ordering::Relaxed);
    defer! {
        conn_cnt.fetch_sub(1, Ordering::Relaxed);
    }
    let (encoder, decoder) = make_codec.make_codec(rh, wh);

    info!(
        "[VOLO] handle conn by multiplex, peer_addr: {:?}",
        peer_addr
    );
    crate::transport::multiplex::serve(
        encoder,
        decoder,
        exit_notify.notified(),
        exit_mark,
        service,
        stat_tracer,
        peer_addr,
    )
    .await;
}
