//! Thrift client for Volo.
//!
//! Users should not use this module directly.
//! Instead, they should use the `Builder` type in the generated code.
//!
//! For users need to specify some options at call time, they may use [`CallOpt`].

use std::{
    cell::RefCell,
    marker::PhantomData,
    net::SocketAddr,
    sync::{Arc, atomic::AtomicI32},
};

use motore::{
    layer::{Identity, Layer, Stack},
    service::{BoxCloneService, Service},
};
use pilota::thrift::TMessageType;
use tokio::time::Duration;
use volo::{
    FastStr,
    client::WithOptService,
    context::{Context, Endpoint, Role, RpcInfo},
    discovery::{Discover, DummyDiscover},
    loadbalance::{DefaultLbConfig, LbConfig, MkLbLayer, random::WeightedRandomBalance},
    net::{
        Addr,
        dial::{DefaultMakeTransport, MakeTransport},
    },
};

use crate::{
    ClientError, EntryMessage, ThriftMessage,
    codec::{
        DefaultMakeCodec, MakeCodec,
        default::{framed::MakeFramedCodec, thrift::MakeThriftCodec, ttheader::MakeTTHeaderCodec},
    },
    context::{CLIENT_CONTEXT_CACHE, ClientContext, Config},
    transport::{fallback::Fallback, pingpong, pool},
};

mod callopt;
pub use callopt::CallOpt;

use self::layer::timeout::TimeoutLayer;

pub mod layer;

/// How long [`ClientBuilder::with_fallback`] skips a primary that failed to connect, unless
/// [`ClientBuilder::fallback_cooldown`] says otherwise.
pub const DEFAULT_FALLBACK_COOLDOWN: Duration = Duration::from_millis(300);

/// Carries a value typed against the previous transport's address type over to the new one, which
/// has to be the same type.
fn carry_over<From, To>(value: From) -> To
where
    From: 'static,
    To: 'static,
{
    let boxed: Box<dyn std::any::Any> = Box::new(value);
    match boxed.downcast::<To>() {
        Ok(same) => *same,
        Err(_) => panic!(
            "ClientBuilder::make_transport: new transport's address type differs from the \
             previous one",
        ),
    }
}

/// Builds a [`Client`].
///
/// The address type of the client is the one its transport dials, `MkT::Address`: the built-in
/// [`SocketAddr`] for the default TCP transport, or whatever a transport outside volo defines. Set
/// the transport with [`make_transport`](Self::make_transport) before the address, discovery or
/// load balancer, so that those are typed against the right address.
pub struct ClientBuilder<IL, OL, MkClient, Req, Resp, MkT: MakeTransport, MkC, LB> {
    config: Config,
    pool: Option<pool::Config>,
    callee_name: FastStr,
    caller_name: FastStr,
    address: Option<MkT::Address>,
    fallback: Option<(MkT::Address, MkT::Address)>,
    fallback_cooldown: Option<Duration>,
    inner_layer: IL,
    outer_layer: OL,
    make_transport: MkT,
    make_codec: MkC,
    mk_client: MkClient,
    mk_lb: LB,
    _marker: PhantomData<(*const Req, *const Resp)>,

    disable_timeout_layer: bool,
    enable_biz_error: bool,

    #[cfg(feature = "multiplex")]
    multiplex: bool,
}

impl<C, Req, Resp>
    ClientBuilder<
        Identity,
        Identity,
        C,
        Req,
        Resp,
        DefaultMakeTransport,
        DefaultMakeCodec<MakeTTHeaderCodec<MakeFramedCodec<MakeThriftCodec>>>,
        DefaultLbConfig,
    >
{
    pub fn new(service_name: impl AsRef<str>, service_client: C) -> Self {
        ClientBuilder {
            config: Default::default(),
            pool: None,
            caller_name: "".into(),
            callee_name: FastStr::new(service_name),
            address: None,
            fallback: None,
            fallback_cooldown: Some(DEFAULT_FALLBACK_COOLDOWN),
            inner_layer: Identity::new(),
            outer_layer: Identity::new(),
            mk_client: service_client,
            make_transport: DefaultMakeTransport::default(),
            make_codec: DefaultMakeCodec::default(),
            mk_lb: DefaultLbConfig::new(),
            _marker: PhantomData,

            disable_timeout_layer: false,
            enable_biz_error: true,

            #[cfg(feature = "multiplex")]
            multiplex: false,
        }
    }
}

/// Load-balance configuration of a builder that has not been given one yet. The discovery and the
/// balancer are typed against the address type of the builder's transport.
impl<IL, OL, C, Req, Resp, MkT, MkC> ClientBuilder<IL, OL, C, Req, Resp, MkT, MkC, DefaultLbConfig>
where
    MkT: MakeTransport,
{
    /// Sets the load balancer. Discovery stays empty until [`discover`](Self::discover) is set.
    #[allow(clippy::type_complexity)]
    pub fn load_balance<NLB>(
        self,
        load_balance: NLB,
    ) -> ClientBuilder<IL, OL, C, Req, Resp, MkT, MkC, LbConfig<NLB, DummyDiscover<MkT::Address>>>
    {
        let retry_count = self.mk_lb.retry_count_value();
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address: self.address,
            fallback: self.fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: self.inner_layer,
            outer_layer: self.outer_layer,
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport: self.make_transport,
            make_codec: self.make_codec,
            mk_lb: LbConfig::new(load_balance, DummyDiscover::new()).retry_count(retry_count),

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
        }
    }

    /// Sets the service discovery, balanced with a weighted-random balancer.
    #[allow(clippy::type_complexity)]
    pub fn discover<NDISC>(
        self,
        discover: NDISC,
    ) -> ClientBuilder<
        IL,
        OL,
        C,
        Req,
        Resp,
        MkT,
        MkC,
        LbConfig<WeightedRandomBalance<NDISC::Key, NDISC::Address>, NDISC>,
    >
    where
        NDISC: Discover,
    {
        let retry_count = self.mk_lb.retry_count_value();
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address: self.address,
            fallback: self.fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: self.inner_layer,
            outer_layer: self.outer_layer,
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport: self.make_transport,
            make_codec: self.make_codec,
            mk_lb: LbConfig::new(WeightedRandomBalance::new(), discover).retry_count(retry_count),

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
        }
    }

    /// Sets the retry count of the client.
    pub fn retry_count(mut self, count: usize) -> Self {
        self.mk_lb = self.mk_lb.retry_count(count);
        self
    }
}

impl<IL, OL, C, Req, Resp, MkT, MkC, LB, DISC>
    ClientBuilder<IL, OL, C, Req, Resp, MkT, MkC, LbConfig<LB, DISC>>
where
    MkT: MakeTransport,
{
    pub fn load_balance<NLB>(
        self,
        load_balance: NLB,
    ) -> ClientBuilder<IL, OL, C, Req, Resp, MkT, MkC, LbConfig<NLB, DISC>> {
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address: self.address,
            fallback: self.fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: self.inner_layer,
            outer_layer: self.outer_layer,
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport: self.make_transport,
            make_codec: self.make_codec,
            mk_lb: self.mk_lb.load_balance(load_balance),

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
        }
    }

    pub fn discover<NDISC>(
        self,
        discover: NDISC,
    ) -> ClientBuilder<IL, OL, C, Req, Resp, MkT, MkC, LbConfig<LB, NDISC>> {
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address: self.address,
            fallback: self.fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: self.inner_layer,
            outer_layer: self.outer_layer,
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport: self.make_transport,
            make_codec: self.make_codec,
            mk_lb: self.mk_lb.discover(discover),

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
        }
    }

    /// Sets the retry count of the client.
    pub fn retry_count(mut self, count: usize) -> Self {
        self.mk_lb = self.mk_lb.retry_count(count);
        self
    }
}

impl<IL, OL, C, Req, Resp, MkT, MkC, LB> ClientBuilder<IL, OL, C, Req, Resp, MkT, MkC, LB>
where
    MkT: MakeTransport,
{
    /// Sets the rpc timeout for the client.
    ///
    /// The default value is 1 second.
    ///
    /// Users can set this to `None` to disable the timeout.
    pub fn rpc_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.config.set_rpc_timeout(timeout);
        self
    }

    /// Sets the config for connection pool.
    pub fn pool_config(mut self, config: pool::Config) -> Self {
        self.pool = Some(config);
        self
    }

    /// Sets the connect timeout for the client.
    pub fn connect_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.config.set_connect_timeout(timeout);
        self
    }

    /// Sets the read write timeout for the client(a.k.a. IO timeout).
    pub fn read_write_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.config.set_read_write_timeout(timeout);
        self
    }

    /// Sets the client's name sent to the server.
    pub fn caller_name(mut self, name: impl AsRef<str>) -> Self {
        self.caller_name = FastStr::new(name);
        self
    }

    /// Disable the default timeout layer.
    #[doc(hidden)]
    pub fn disable_timeout_layer(mut self) -> Self {
        self.disable_timeout_layer = true;
        self
    }

    /// Set if to read biz error.
    ///
    /// Default is true.
    #[doc(hidden)]
    pub fn enable_biz_error(mut self, enable_biz_error: bool) -> Self {
        self.enable_biz_error = enable_biz_error;
        self
    }

    pub fn mk_load_balance<NLB>(
        self,
        mk_load_balance: NLB,
    ) -> ClientBuilder<IL, OL, C, Req, Resp, MkT, MkC, NLB> {
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address: self.address,
            fallback: self.fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: self.inner_layer,
            outer_layer: self.outer_layer,
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport: self.make_transport,
            make_codec: self.make_codec,
            mk_lb: mk_load_balance,

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
        }
    }

    /// Set the codec to use for the client.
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
    ) -> ClientBuilder<IL, OL, C, Req, Resp, MkT, MakeCodec, LB> {
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address: self.address,
            fallback: self.fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: self.inner_layer,
            outer_layer: self.outer_layer,
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport: self.make_transport,
            make_codec,
            mk_lb: self.mk_lb,

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
        }
    }

    /// Set the transport to use for the client.
    ///
    /// The client's address type becomes the new transport's. Set the transport before the
    /// address, discovery and load balancer, so that those are typed against it. An address that
    /// was already set is kept when the new transport has the same address type.
    ///
    /// # Panics
    ///
    /// If an address was set and the new transport's address type differs from the previous
    /// one: the address cannot be carried over, and dropping it silently would send the client to
    /// discovery instead of the configured target.
    #[doc(hidden)]
    pub fn make_transport<NewMkT>(
        self,
        make_transport: NewMkT,
    ) -> ClientBuilder<IL, OL, C, Req, Resp, NewMkT, MkC, LB>
    where
        NewMkT: MakeTransport,
    {
        self.make_transport_with(make_transport, carry_over)
    }

    /// Like [`make_transport`](Self::make_transport), but an address and a fallback pair already
    /// set are converted into the new transport's address type with `map` instead of having to be
    /// of that type already. A wrapper that switches a client over to its own transport uses it to
    /// keep an address given before the switch.
    #[doc(hidden)]
    pub fn make_transport_with<NewMkT>(
        self,
        make_transport: NewMkT,
        map: impl Fn(MkT::Address) -> NewMkT::Address,
    ) -> ClientBuilder<IL, OL, C, Req, Resp, NewMkT, MkC, LB>
    where
        NewMkT: MakeTransport,
    {
        let address = self.address.map(&map);
        let fallback = self
            .fallback
            .map(|(primary, fallback)| (map(primary), map(fallback)));
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address,
            fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: self.inner_layer,
            outer_layer: self.outer_layer,
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport,
            make_codec: self.make_codec,
            mk_lb: self.mk_lb,

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
        }
    }

    /// Sets the target address.
    ///
    /// If the address is set, the call will be sent to the address directly.
    ///
    /// The client will skip the discovery and loadbalance Service if this is set.
    pub fn address<A: Into<MkT::Address>>(mut self, target: A) -> Self {
        self.address = Some(target.into());
        self
    }

    /// Falls back from `primary` to `fallback` when a connection to `primary` cannot be acquired.
    ///
    /// A request addressed to `primary`, through [`address`](Self::address), a [`CallOpt`] or a
    /// layer, acquires its connection from `fallback` when none can be acquired from `primary`
    /// ([`ClientError::Connect`]); the context then carries `fallback` as the callee address. A
    /// request addressed anywhere else is sent as it is. Each attempt dials and pools under its
    /// own address, and a primary that failed to connect is skipped for
    /// [`fallback_cooldown`](Self::fallback_cooldown).
    ///
    /// The fallback is part of connection acquisition inside the transport client, before the
    /// request is encoded or sent, so a request is never sent twice. Set the transport first: the
    /// addresses are typed against it.
    pub fn with_fallback(
        mut self,
        primary: impl Into<MkT::Address>,
        fallback: impl Into<MkT::Address>,
    ) -> Self {
        self.fallback = Some((primary.into(), fallback.into()));
        self
    }

    /// How long [`with_fallback`](Self::with_fallback) skips a primary that failed to connect;
    /// requests go straight to the fallback meanwhile. Defaults to
    /// [`DEFAULT_FALLBACK_COOLDOWN`]; `None` probes the primary on every request.
    pub fn fallback_cooldown(mut self, cooldown: Option<Duration>) -> Self {
        self.fallback_cooldown = cooldown;
        self
    }

    /// Adds a new inner layer to the client.
    ///
    /// The layer's `Service` should be `Send + Sync + Clone + 'static`.
    ///
    /// # Order
    ///
    /// Assume we already have two layers: foo and bar. We want to add a new layer baz.
    ///
    /// The current order is: foo -> bar (the request will come to foo first, and then bar).
    ///
    /// After we call `.layer_inner(baz)`, we will get: foo -> bar -> baz.
    ///
    /// The overall order for layers is: outer -> Timeout -> LoadBalance -> \[inner\] -> transport.
    pub fn layer_inner<Inner>(
        self,
        layer: Inner,
    ) -> ClientBuilder<Stack<Inner, IL>, OL, C, Req, Resp, MkT, MkC, LB> {
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address: self.address,
            fallback: self.fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: Stack::new(layer, self.inner_layer),
            outer_layer: self.outer_layer,
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport: self.make_transport,
            make_codec: self.make_codec,
            mk_lb: self.mk_lb,

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
        }
    }

    /// Adds a new inner layer to the client.
    ///
    /// The layer's `Service` should be `Send + Sync + Clone + 'static`.
    ///
    /// # Order
    ///
    /// Assume we already have two layers: foo and bar. We want to add a new layer baz.
    ///
    /// The current order is: foo -> bar (the request will come to foo first, and then bar).
    ///
    /// After we call `.layer_inner_front(baz)`, we will get: baz -> foo -> bar.
    ///
    /// The overall order for layers is: outer -> Timeout -> LoadBalance -> \[inner\] -> transport.
    pub fn layer_inner_front<Inner>(
        self,
        layer: Inner,
    ) -> ClientBuilder<Stack<IL, Inner>, OL, C, Req, Resp, MkT, MkC, LB> {
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address: self.address,
            fallback: self.fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: Stack::new(self.inner_layer, layer),
            outer_layer: self.outer_layer,
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport: self.make_transport,
            make_codec: self.make_codec,
            mk_lb: self.mk_lb,

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
        }
    }

    /// Adds a new outer layer to the client.
    ///
    /// The layer's `Service` should be `Send + Sync + Clone + 'static`.
    ///
    /// # Order
    ///
    /// Assume we already have two layers: foo and bar. We want to add a new layer baz.
    ///
    /// The current order is: foo -> bar (the request will come to foo first, and then bar).
    ///
    /// After we call `.layer_outer(baz)`, we will get: foo -> bar -> baz.
    ///
    /// The overall order for layers is: \[outer\] -> Timeout -> LoadBalance -> inner -> transport.
    pub fn layer_outer<Outer>(
        self,
        layer: Outer,
    ) -> ClientBuilder<IL, Stack<Outer, OL>, C, Req, Resp, MkT, MkC, LB> {
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address: self.address,
            fallback: self.fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: self.inner_layer,
            outer_layer: Stack::new(layer, self.outer_layer),
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport: self.make_transport,
            make_codec: self.make_codec,
            mk_lb: self.mk_lb,

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
        }
    }

    /// Adds a new outer layer to the client.
    ///
    /// The layer's `Service` should be `Send + Sync + Clone + 'static`.
    ///
    /// # Order
    ///
    /// Assume we already have two layers: foo and bar. We want to add a new layer baz.
    ///
    /// The current order is: foo -> bar (the request will come to foo first, and then bar).
    ///
    /// After we call `.layer_outer_front(baz)`, we will get: baz -> foo -> bar.
    ///
    /// The overall order for layers is: \[outer\] -> Timeout -> LoadBalance -> inner -> transport.
    pub fn layer_outer_front<Outer>(
        self,
        layer: Outer,
    ) -> ClientBuilder<IL, Stack<OL, Outer>, C, Req, Resp, MkT, MkC, LB> {
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address: self.address,
            fallback: self.fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: self.inner_layer,
            outer_layer: Stack::new(self.outer_layer, layer),
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport: self.make_transport,
            make_codec: self.make_codec,
            mk_lb: self.mk_lb,

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex: self.multiplex,
        }
    }

    #[cfg(feature = "multiplex")]
    /// Enable multiplexing for the client.
    #[doc(hidden)]
    pub fn multiplex(self, multiplex: bool) -> ClientBuilder<IL, OL, C, Req, Resp, MkT, MkC, LB> {
        ClientBuilder {
            config: self.config,
            pool: self.pool,
            caller_name: self.caller_name,
            callee_name: self.callee_name,
            address: self.address,
            fallback: self.fallback,
            fallback_cooldown: self.fallback_cooldown,
            inner_layer: self.inner_layer,
            outer_layer: self.outer_layer,
            mk_client: self.mk_client,
            _marker: PhantomData,
            make_transport: self.make_transport,
            make_codec: self.make_codec,
            mk_lb: self.mk_lb,

            disable_timeout_layer: self.disable_timeout_layer,
            enable_biz_error: self.enable_biz_error,

            #[cfg(feature = "multiplex")]
            multiplex,
        }
    }

    #[doc(hidden)]
    pub fn get_callee_name(&self) -> &FastStr {
        &self.callee_name
    }
}

#[derive(Clone)]
pub struct MessageService<Resp, MkT, MkC>
where
    Resp: EntryMessage + Send + 'static,
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
{
    #[cfg(not(feature = "multiplex"))]
    inner: pingpong::Client<Resp, MkT, MkC>,
    #[cfg(feature = "multiplex")]
    inner: motore::utils::Either<
        pingpong::Client<Resp, MkT, MkC>,
        crate::transport::multiplex::Client<Resp, MkT, MkC>,
    >,
    read_biz_error: bool,
}

impl<Req, Resp, MkT, MkC> Service<ClientContext<MkT::Address>, Req>
    for MessageService<Resp, MkT, MkC>
where
    Req: EntryMessage + 'static + Send,
    Resp: Send + 'static + EntryMessage + Sync,
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
{
    type Response = Option<Resp>;

    type Error = ClientError;

    async fn call(
        &self,
        cx: &mut ClientContext<MkT::Address>,
        req: Req,
    ) -> Result<Self::Response, Self::Error> {
        let msg = ThriftMessage::mk_client_msg(cx, req);
        let resp = self.inner.call(cx, msg).await;
        if self.read_biz_error {
            if let Some(biz_err) = cx.common_stats.biz_error() {
                return Err(biz_err.clone().into());
            }
        }
        match resp {
            Ok(Some(ThriftMessage { data: Ok(data), .. })) => Ok(Some(data)),
            Ok(Some(ThriftMessage { data: Err(e), .. })) => Err(e.into()),
            Err(e) => Err(e),
            Ok(None) => Ok(None),
        }
    }
}

impl<IL, OL, C, Req, Resp, MkT, MkC, LB> ClientBuilder<IL, OL, C, Req, Resp, MkT, MkC, LB>
where
    C: volo::client::MkClient<
            Client<
                BoxCloneService<
                    ClientContext<MkT::Address>,
                    Req,
                    Option<Resp>,
                    <OL::Service as Service<ClientContext<MkT::Address>, Req>>::Error,
                >,
                MkT::Address,
            >,
        >,
    LB: MkLbLayer<MkT::Address>,
    LB::Layer: Layer<IL::Service>,
    <LB::Layer as Layer<IL::Service>>::Service: Service<ClientContext<MkT::Address>, Req, Response = Option<Resp>, Error = ClientError>
        + 'static
        + Send
        + Clone
        + Sync,
    Req: EntryMessage + Send + 'static + Sync + Clone,
    Resp: EntryMessage + Send + 'static,
    IL: Layer<MessageService<Resp, MkT, MkC>>,
    IL::Service: Service<ClientContext<MkT::Address>, Req, Response = Option<Resp>>
        + Sync
        + Clone
        + Send
        + 'static,
    <IL::Service as Service<ClientContext<MkT::Address>, Req>>::Error: Send + Into<ClientError>,
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
    OL: Layer<BoxCloneService<ClientContext<MkT::Address>, Req, Option<Resp>, ClientError>>,
    OL::Service: Service<ClientContext<MkT::Address>, Req, Response = Option<Resp>>
        + 'static
        + Send
        + Clone
        + Sync,
    <OL::Service as Service<ClientContext<MkT::Address>, Req>>::Error:
        Send + Sync + Into<ClientError>,
{
    /// Build volo client.
    pub fn build(mut self) -> C::Target {
        if let Some(timeout) = self.config.connect_timeout() {
            self.make_transport.set_connect_timeout(Some(timeout));
        }
        if let Some(timeout) = self.config.read_write_timeout() {
            self.make_transport.set_read_timeout(Some(timeout));
        }
        if let Some(timeout) = self.config.read_write_timeout() {
            self.make_transport.set_write_timeout(Some(timeout));
        }
        let fallback = self.fallback.filter(|(primary, fallback)| {
            if primary == fallback {
                tracing::warn!(
                    "[VOLO] the fallback address equals the primary {primary}; no fallback is \
                     configured"
                );
            }
            primary != fallback
        });
        if let (Some(address), Some((primary, _))) = (&self.address, &fallback) {
            if address != primary {
                tracing::debug!(
                    "[VOLO] fallback is configured for {primary} while the client's address is \
                     {address}; requests that reach the transport addressed to {address} will not \
                     fall back"
                );
            }
        }
        let fallback = fallback.map(|(primary, fallback)| Fallback {
            primary,
            fallback,
            cooldown: self.fallback_cooldown,
        });
        let msg_svc = MessageService {
            #[cfg(not(feature = "multiplex"))]
            inner: pingpong::Client::new(self.make_transport, self.pool, self.make_codec)
                .with_fallback(fallback),
            #[cfg(feature = "multiplex")]
            inner: if !self.multiplex {
                motore::utils::Either::A(
                    pingpong::Client::new(self.make_transport, self.pool, self.make_codec)
                        .with_fallback(fallback),
                )
            } else {
                motore::utils::Either::B(
                    crate::transport::multiplex::Client::new(
                        self.make_transport,
                        self.pool,
                        self.make_codec,
                    )
                    .with_fallback(fallback),
                )
            },
            read_biz_error: self.enable_biz_error,
        };

        let transport = if !self.disable_timeout_layer {
            BoxCloneService::new(self.outer_layer.layer(BoxCloneService::new(
                TimeoutLayer::new().layer(self.mk_lb.make().layer(self.inner_layer.layer(msg_svc))),
            )))
        } else {
            BoxCloneService::new(self.outer_layer.layer(BoxCloneService::new(
                self.mk_lb.make().layer(self.inner_layer.layer(msg_svc)),
            )))
        };

        self.mk_client.mk_client(Client {
            inner: Arc::new(ClientInner {
                callee_name: self.callee_name,
                config: self.config,
                address: self.address,
                caller_name: self.caller_name,
                seq_id: AtomicI32::new(0),
            }),
            transport,
        })
    }
}

/// A client for a Thrift service.
///
/// `Client` is designed to "clone and use", so it's cheap to clone it.
/// One important thing is that the `CallOpt` will not be cloned, because
/// it's designed to be per-request.
///
/// `A` is the address type of the transport the client dials with; it defaults to [`SocketAddr`],
/// the address of the built-in socket transport.
pub struct Client<S, A: Addr = SocketAddr> {
    transport: S,
    inner: Arc<ClientInner<A>>,
}

impl<S, A> Clone for Client<S, A>
where
    S: Clone,
    A: Addr,
{
    fn clone(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            inner: self.inner.clone(),
        }
    }
}

struct ClientInner<A: Addr> {
    callee_name: FastStr,
    caller_name: FastStr,
    config: Config,
    address: Option<A>,
    seq_id: AtomicI32,
}

impl<S, A> Client<S, A>
where
    A: Addr,
{
    pub fn make_cx(&self, method: &str, oneway: bool) -> ClientContext<A> {
        CLIENT_CONTEXT_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache
                .pop::<ClientContext<A>>()
                .map(|mut cx| {
                    // The generated code only push the cx to the cache, we need to reset
                    // it after we pop it from the cache.
                    cx.reset(
                        self.inner
                            .seq_id
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                        if oneway {
                            TMessageType::OneWay
                        } else {
                            TMessageType::Call
                        },
                    );
                    // reset rpc_info
                    cx.rpc_info_mut()
                        .caller_mut()
                        .set_service_name(self.inner.caller_name.clone());
                    cx.rpc_info_mut()
                        .callee_mut()
                        .set_service_name(self.inner.callee_name.clone());
                    if let Some(target) = &self.inner.address {
                        cx.rpc_info_mut().callee_mut().set_address(target.clone());
                    }
                    cx.rpc_info_mut().set_config(self.inner.config);
                    cx.rpc_info_mut().set_method(FastStr::new(method));
                    cx
                })
                .unwrap_or_else(|| {
                    ClientContext::new(
                        self.inner
                            .seq_id
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                        self.make_rpc_info(method),
                        if oneway {
                            TMessageType::OneWay
                        } else {
                            TMessageType::Call
                        },
                    )
                })
        })
    }

    fn make_rpc_info(&self, method: &str) -> RpcInfo<Config, A> {
        let caller = Endpoint::new(self.inner.caller_name.clone());
        let mut callee = Endpoint::new(self.inner.callee_name.clone());
        if let Some(target) = &self.inner.address {
            callee.set_address(target.clone());
        }
        let config = self.inner.config;

        RpcInfo::new(Role::Client, FastStr::new(method), caller, callee, config)
    }

    pub fn with_opt<Opt>(self, opt: Opt) -> Client<WithOptService<S, Opt>, A> {
        Client {
            transport: WithOptService::new(self.transport, opt),
            inner: self.inner,
        }
    }
}

macro_rules! impl_client {
    (($self: ident, &mut $cx:ident, $req: ident) => async move $e: tt ) => {
        impl<S, Req, Res, A>
            volo::service::Service<crate::context::ClientContext<A>, Req> for Client<S, A>
        where
            S: volo::service::Service<
                    crate::context::ClientContext<A>,
                    Req,
                    Response = Option<Res>,
                    Error = crate::ClientError,
                > + Sync
                + Send
                + 'static,
            Req: Send + 'static,
            Res: 'static,
            A: volo::net::Addr,
        {
            type Response = S::Response;
            type Error = S::Error;

            async fn call(
                &$self,
                $cx: &mut crate::context::ClientContext<A>,
                $req: Req,
            ) -> Result<Self::Response, Self::Error> {
                $e
            }
        }

        impl<S, Req, Res, A>
            volo::client::OneShotService<crate::context::ClientContext<A>, Req> for Client<S, A>
        where
            S: volo::client::OneShotService<
                    crate::context::ClientContext<A>,
                    Req,
                    Response = Option<Res>,
                    Error = crate::ClientError,
                > + Sync
                + Send
                + 'static,
            Req: Send + 'static,
            Res: 'static,
            A: volo::net::Addr,
        {
            type Response = S::Response;
            type Error = S::Error;

            async fn call(
                $self,
                $cx: &mut crate::context::ClientContext<A>,
                $req: Req,
            ) -> Result<Self::Response, Self::Error> {
                $e
            }
        }
    };
}

impl_client!((self, &mut cx, req) => async move {

    let has_metainfo = metainfo::METAINFO.try_with(|_| {}).is_ok();

    let mk_call = async { self.transport.call(cx, req).await };

    if has_metainfo {
        mk_call.await
    } else {
        metainfo::METAINFO
            .scope(RefCell::new(metainfo::MetaInfo::default()), mk_call)
            .await
    }
});
