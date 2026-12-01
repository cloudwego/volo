//! Pool-aware transport acquisition.
//!
//! The crate-private [`TransportAcquirer`] leases the transport for the callee address of a
//! request: from the outer connection [`Pool`](crate::transport::pool::Pool), or directly from a
//! transport that pools connections itself. Both the pingpong and the multiplex client delegate to
//! [`TransportAcquirer::acquire`] and keep only their protocol-specific send / EOF / reuse logic.
//!
//! Address fallback does not live here either: [`Acquire`] is the seam for it. The
//! [`FallbackAcquirer`](super::fallback::FallbackAcquirer) layers over this acquirer, so every
//! attempt still dials one destination, and that destination is also the pool key.
//!
//! Everything here is generic over the client's address type `A`, which is the address type of
//! the transport the client dials with.

use std::{future::Future, io};

use motore::service::UnaryService;
use volo::{
    context::Context,
    net::{Addr, dial::TransportCapabilities},
};

use crate::{
    ClientError,
    context::ClientContext,
    transport::pool::{Config, Key, Poolable, Pooled, PooledMakeTransport, Ver},
};

/// A leased transport ready to `send`: owned directly (a transport that pools connections itself,
/// such as shmipc) or checked out from the outer connection [`Pool`](crate::transport::pool::Pool).
pub(crate) enum AcquiredTransport<K: Key, T: Poolable> {
    /// A transport that bypasses the outer pool because it pools connections itself (shmipc's
    /// `SessionManager`); the caller recycles it through its connection handle.
    Direct(T),
    /// A transport checked out from the outer pool, keyed by the callee address.
    Pooled(Pooled<K, T>),
}

impl<K, T> AcquiredTransport<K, T>
where
    K: Key,
    T: Poolable,
{
    /// Shared access for protocols whose `send` takes `&self` (multiplex), and for the pingpong
    /// connection-handle lifecycle path.
    pub(crate) fn transport(&self) -> &T {
        match self {
            AcquiredTransport::Direct(t) => t,
            AcquiredTransport::Pooled(p) => p.as_ref(),
        }
    }

    /// Exclusive access for protocols whose `send` takes `&mut self` (pingpong).
    pub(crate) fn transport_mut(&mut self) -> &mut T {
        match self {
            AcquiredTransport::Direct(t) => t,
            AcquiredTransport::Pooled(p) => p.as_mut(),
        }
    }

    /// Consumes the lease, returning a pooled transport to its pool.
    ///
    /// An [`AcquiredTransport::Direct`] transport is simply dropped here: its reuse is driven by
    /// the caller through the connection handle before the lease is dropped.
    pub(crate) async fn reuse(self) {
        match self {
            AcquiredTransport::Direct(_t) => {}
            AcquiredTransport::Pooled(p) => p.reuse().await,
        }
    }
}

fn missing_address_error<A>(cx: &ClientContext<A>) -> ClientError
where
    A: Addr,
{
    ClientError::Transport(
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("address is required, rpc_info: {:?}", cx.rpc_info()),
        )
        .into(),
    )
}

/// Acquires the transport a request is sent over.
///
/// [`TransportAcquirer`] is the single-address implementation; a policy such as the
/// [`FallbackAcquirer`](super::fallback::FallbackAcquirer) layers over it. The protocol clients
/// acquire before they touch the request, so whatever an implementation does here, a request is
/// never sent twice.
pub(crate) trait Acquire<A: Addr>: Send + Sync {
    /// The transport leased, which the protocol client sends over.
    type Transport: Poolable + Send + 'static;

    /// Acquires the transport for the callee address of `cx`, for the protocol mode `ver`.
    fn acquire(
        &self,
        cx: &mut ClientContext<A>,
        ver: Ver,
    ) -> impl Future<Output = Result<AcquiredTransport<A, Self::Transport>, ClientError>> + Send;
}

/// Pre-dial transport properties of a maker, so the acquirer can decide how to lease a transport
/// without knowing it. The pingpong and multiplex makers delegate to
/// [`MakeTransport::capabilities`](volo::net::dial::MakeTransport::capabilities).
pub(crate) trait DialCapabilities<A> {
    fn capabilities(&self, addr: &A) -> TransportCapabilities;
}

/// Acquires the transport for a request's callee address.
///
/// The same generic type is monomorphized separately for the pingpong and multiplex makers; the two
/// clients never share a maker instance, only this acquire logic.
pub(crate) struct TransportAcquirer<MT, A>
where
    MT: UnaryService<A>,
    MT::Response: Poolable,
    A: Addr,
{
    // Direct maker used to bypass the outer pool for transports that pool connections themselves,
    // and to query transport capabilities before dialing.
    direct: MT,
    // Pool-aware maker used for every other transport, keyed by the callee address.
    pooled: PooledMakeTransport<MT, A>,
}

impl<MT, A> Clone for TransportAcquirer<MT, A>
where
    MT: UnaryService<A> + Clone,
    MT::Response: Poolable,
    A: Addr,
{
    fn clone(&self) -> Self {
        Self {
            direct: self.direct.clone(),
            pooled: self.pooled.clone(),
        }
    }
}

impl<MT, A> TransportAcquirer<MT, A>
where
    MT: UnaryService<A> + DialCapabilities<A> + Send + Sync + Clone + 'static,
    MT::Response: Poolable + Send + 'static,
    MT::Error: Into<ClientError> + Send,
    A: Addr,
{
    /// Builds an acquirer from a maker and an optional pool config.
    pub(crate) fn new(direct: MT, pool_cfg: Option<Config>) -> Self {
        Self {
            pooled: PooledMakeTransport::new(direct.clone(), pool_cfg),
            direct,
        }
    }
}

impl<MT, A> Acquire<A> for TransportAcquirer<MT, A>
where
    MT: UnaryService<A> + DialCapabilities<A> + Send + Sync + Clone + 'static,
    MT::Response: Poolable + Send + 'static,
    MT::Error: Into<ClientError> + Send,
    A: Addr,
{
    type Transport = MT::Response;

    /// Acquires the transport for the callee address of `cx`.
    ///
    /// This records the make-transport start/end stats; the end stat stays unset when no transport
    /// was acquired. The address is copied once, as the dial argument and pool key.
    async fn acquire(
        &self,
        cx: &mut ClientContext<A>,
        ver: Ver,
    ) -> Result<AcquiredTransport<A, MT::Response>, ClientError> {
        let target = cx
            .rpc_info()
            .callee()
            .address
            .clone()
            .ok_or_else(|| missing_address_error(cx))?;

        cx.stats.record_make_transport_start_at();

        let caps = self.direct.capabilities(&target);
        if matches!(ver, Ver::Multiplex) && !caps.supports_multiplex {
            return Err(ClientError::Connect(
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "transport does not support multiplex",
                )
                .into(),
            ));
        }

        let acquired = if caps.manages_own_pool {
            // The transport pools connections itself (shmipc's `SessionManager`): bypass the outer
            // pool.
            self.direct
                .call(target)
                .await
                .map(AcquiredTransport::Direct)
                .map_err(|error| ClientError::from_acquisition(error.into()))?
        } else {
            self.pooled
                .call((target, ver))
                .await
                .map(AcquiredTransport::Pooled)
                .map_err(ClientError::from_acquisition)?
        };
        cx.stats.record_make_transport_end_at();
        Ok(acquired)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        collections::HashSet,
        fmt,
        hash::{Hash, Hasher},
        net::SocketAddr,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use motore::service::UnaryService;
    use volo::{
        context::{Context, Role, RpcInfo},
        net::{Addr, Either, dial::TransportCapabilities},
    };

    use super::{Acquire, AcquiredTransport, DialCapabilities, TransportAcquirer};
    use crate::{
        ClientError,
        context::{ClientContext, Config},
        protocol::TMessageType,
        transport::pool::{Poolable, Ver},
    };

    pub(crate) fn ip(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// The address of a test transport that pools connections itself and cannot multiplex. It
    /// counts its clones, so a test can pin how often the acquire path copies an address.
    #[derive(Debug)]
    pub(crate) struct OwnPoolAddr {
        port: u16,
        clones: Arc<AtomicUsize>,
    }

    impl Clone for OwnPoolAddr {
        fn clone(&self) -> Self {
            self.clones.fetch_add(1, Ordering::Relaxed);
            Self {
                port: self.port,
                clones: self.clones.clone(),
            }
        }
    }

    impl PartialEq for OwnPoolAddr {
        fn eq(&self, other: &Self) -> bool {
            self.port == other.port
        }
    }

    impl Eq for OwnPoolAddr {}

    impl Hash for OwnPoolAddr {
        fn hash<H>(&self, state: &mut H)
        where
            H: Hasher,
        {
            self.port.hash(state);
        }
    }

    impl fmt::Display for OwnPoolAddr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "own-pool://{}", self.port)
        }
    }

    /// The address type of a client that reaches a self-pooling transport and plain sockets.
    pub(crate) type Mesh = Either<OwnPoolAddr, SocketAddr>;

    pub(crate) fn own_pool(port: u16) -> Mesh {
        Either::Left(OwnPoolAddr {
            port,
            clones: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub(crate) fn make_cx<A>(address: Option<A>) -> ClientContext<A>
    where
        A: Addr,
    {
        let mut cx = ClientContext::new(
            1,
            RpcInfo::<Config, A>::with_role(Role::Client),
            TMessageType::Call,
        );
        if let Some(addr) = address {
            cx.rpc_info_mut().callee_mut().set_address(addr);
        }
        cx
    }

    fn io_kind(e: &ClientError) -> Option<std::io::ErrorKind> {
        match e {
            ClientError::Connect(te) | ClientError::Transport(te) => Some(te.io_error().kind()),
            _ => None,
        }
    }

    /// Extracts the error from an acquire result whose `Ok` type is not `Debug`.
    fn expect_err<T>(res: Result<T, ClientError>) -> ClientError {
        match res {
            Ok(_) => panic!("expected an error, got Ok"),
            Err(e) => e,
        }
    }

    /// A minimal poolable transport for exercising the acquire logic.
    pub(crate) struct MockTransport;

    impl Poolable for MockTransport {
        async fn reusable(&self) -> bool {
            true
        }
    }

    /// A mock maker that records every address it is asked to dial and fails for a configured set,
    /// after `fail_delay` if one is set.
    pub(crate) struct MockMaker<A: Addr> {
        calls: Arc<Mutex<Vec<A>>>,
        pub(crate) fail: Arc<Mutex<HashSet<A>>>,
        fail_delay: Duration,
    }

    impl<A> Clone for MockMaker<A>
    where
        A: Addr,
    {
        fn clone(&self) -> Self {
            Self {
                calls: self.calls.clone(),
                fail: self.fail.clone(),
                fail_delay: self.fail_delay,
            }
        }
    }

    impl<A> MockMaker<A>
    where
        A: Addr,
    {
        pub(crate) fn new(fail: impl IntoIterator<Item = A>) -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                fail: Arc::new(Mutex::new(fail.into_iter().collect())),
                fail_delay: Duration::ZERO,
            }
        }

        /// Makes every failing dial take `delay` before it fails.
        pub(crate) fn fail_delay(mut self, delay: Duration) -> Self {
            self.fail_delay = delay;
            self
        }

        pub(crate) fn calls(&self) -> Vec<A> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl<A> UnaryService<A> for MockMaker<A>
    where
        A: Addr,
    {
        type Response = MockTransport;
        type Error = std::io::Error;

        async fn call(&self, addr: A) -> Result<Self::Response, Self::Error> {
            self.calls.lock().unwrap().push(addr.clone());
            if self.fail.lock().unwrap().contains(&addr) {
                if !self.fail_delay.is_zero() {
                    tokio::time::sleep(self.fail_delay).await;
                }
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    format!("mock fail for {addr}"),
                ))
            } else {
                Ok(MockTransport)
            }
        }
    }

    /// Plain sockets: pooled by the client, able to multiplex.
    impl DialCapabilities<SocketAddr> for MockMaker<SocketAddr> {
        fn capabilities(&self, _addr: &SocketAddr) -> TransportCapabilities {
            TransportCapabilities::default()
        }
    }

    /// The composed client: the left transport pools itself and cannot multiplex.
    impl DialCapabilities<Mesh> for MockMaker<Mesh> {
        fn capabilities(&self, addr: &Mesh) -> TransportCapabilities {
            match addr {
                Either::Left(_) => TransportCapabilities {
                    manages_own_pool: true,
                    supports_multiplex: false,
                },
                Either::Right(_) => TransportCapabilities::default(),
            }
        }
    }

    #[tokio::test]
    async fn acquire_missing_address_is_invalid_data() {
        let maker = MockMaker::<SocketAddr>::new([]);
        let acquirer = TransportAcquirer::new(maker.clone(), None);
        let mut cx = make_cx::<SocketAddr>(None);

        let err = expect_err(acquirer.acquire(&mut cx, Ver::PingPong).await);
        assert_eq!(io_kind(&err), Some(std::io::ErrorKind::InvalidData));
        assert!(format!("{err}").contains("address is required"));
        assert!(maker.calls().is_empty(), "maker must not be called");
    }

    #[tokio::test]
    async fn acquire_dials_the_callee_address_through_the_pool() {
        let maker = MockMaker::<SocketAddr>::new([]);
        let acquirer = TransportAcquirer::new(maker.clone(), None);
        let mut cx = make_cx(Some(ip(1)));

        let acquired = acquirer.acquire(&mut cx, Ver::PingPong).await.unwrap();
        assert!(matches!(acquired, AcquiredTransport::Pooled(_)));
        assert_eq!(maker.calls(), vec![ip(1)]);
        assert!(cx.stats.make_transport_start_at().is_some());
        assert!(cx.stats.make_transport_end_at().is_some());

        // Returned to the pool, the transport serves the next acquire without a dial.
        acquired.reuse().await;
        acquirer.acquire(&mut cx, Ver::PingPong).await.unwrap();
        assert_eq!(maker.calls(), vec![ip(1)]);
    }

    #[tokio::test]
    async fn acquire_failure_propagates_the_dial_error() {
        let maker = MockMaker::<SocketAddr>::new([ip(1)]);
        let acquirer = TransportAcquirer::new(maker.clone(), None);
        let mut cx = make_cx(Some(ip(1)));

        let err = expect_err(acquirer.acquire(&mut cx, Ver::PingPong).await);
        assert_eq!(io_kind(&err), Some(std::io::ErrorKind::ConnectionRefused));
        assert!(err.is_connect_failure());
        assert_eq!(format!("{err}").matches("mock fail for").count(), 1);
        assert_eq!(maker.calls(), vec![ip(1)]);
        assert!(
            cx.stats.make_transport_end_at().is_none(),
            "no transport was acquired"
        );
    }

    #[tokio::test]
    async fn acquire_multiplex_rejects_a_transport_that_cannot_multiplex() {
        let maker = MockMaker::<Mesh>::new([]);
        let acquirer = TransportAcquirer::new(maker.clone(), None);
        let mut cx = make_cx(Some(own_pool(1)));

        let err = expect_err(acquirer.acquire(&mut cx, Ver::Multiplex).await);
        assert_eq!(io_kind(&err), Some(std::io::ErrorKind::Unsupported));
        assert!(err.is_connect_failure());
        assert!(format!("{err}").contains("transport does not support multiplex"));
        assert!(maker.calls().is_empty(), "maker must not be called");
    }

    #[tokio::test]
    async fn acquire_pingpong_own_pool_transport_bypasses_the_pool() {
        let maker = MockMaker::<Mesh>::new([]);
        let acquirer = TransportAcquirer::new(maker.clone(), None);
        let mut cx = make_cx(Some(own_pool(1)));

        let acquired = acquirer.acquire(&mut cx, Ver::PingPong).await.unwrap();
        assert!(matches!(acquired, AcquiredTransport::Direct(_)));

        // Reuse is the transport's own business: the next acquire dials again instead of finding
        // the transport in the outer pool.
        acquired.reuse().await;
        acquirer.acquire(&mut cx, Ver::PingPong).await.unwrap();
        assert_eq!(maker.calls(), vec![own_pool(1), own_pool(1)]);
    }

    /// The acquire path copies the address once per request, as the dial argument and pool key.
    /// The recording mock adds one copy of its own.
    #[tokio::test]
    async fn acquire_clones_the_address_once() {
        let maker = MockMaker::<Mesh>::new([]);
        let acquirer = TransportAcquirer::new(maker.clone(), None);
        let addr = own_pool(1);
        let clones = match &addr {
            Either::Left(own) => own.clones.clone(),
            Either::Right(_) => unreachable!(),
        };
        let mut cx = make_cx(Some(addr));
        assert_eq!(clones.load(Ordering::Relaxed), 0);

        acquirer.acquire(&mut cx, Ver::PingPong).await.unwrap();
        assert_eq!(
            clones.load(Ordering::Relaxed),
            2,
            "dial argument, plus the mock's record"
        );
    }
}
