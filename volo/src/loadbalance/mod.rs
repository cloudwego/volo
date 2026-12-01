pub mod consistent_hash;
pub mod error;
mod layer;
pub mod random;

use std::{future::Future, net::SocketAddr};

use self::{error::LoadBalanceError, layer::LoadBalanceLayer, random::WeightedRandomBalance};
use crate::{
    context::Endpoint,
    discovery::{Change, Discover, DummyDiscover},
    net::Addr,
};

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ord, Eq, Hash)]
pub struct RequestHash(pub u64);

/// [`LoadBalance`] promise the feature of the load balance policy.
///
/// It is generic over the [`Discover`] it balances, and so over the discover's address type.
pub trait LoadBalance<D>: Send + Sync + 'static
where
    D: Discover,
{
    /// `InstanceIter` is an iterator over the addresses of [`crate::discovery::Instance`]s.
    type InstanceIter: Iterator<Item = D::Address> + Send;

    /// `get_picker` allows to get an instance iterator of a specified endpoint from self or
    /// service discovery.
    fn get_picker<'future>(
        &'future self,
        endpoint: &'future Endpoint<D::Address>,
        discover: &'future D,
    ) -> impl Future<Output = Result<Self::InstanceIter, LoadBalanceError>> + Send;
    /// `rebalance` is the callback method be used in service discovering subscription.
    fn rebalance(&self, changes: Change<D::Key, D::Address>);

    /// Determines whether routing may try the next address after an error.
    ///
    /// The default allows it only for an error that happened before the request was sent
    /// ([`Retryable::is_connect_failure`](error::Retryable::is_connect_failure)), so a request
    /// is never sent twice. A balancer may override this to replay other errors.
    fn should_retry<E>(&self, error: &E) -> bool
    where
        E: error::Retryable,
    {
        error.is_connect_failure()
    }
}

/// Builds the load-balance layer of a client whose contexts carry addresses of type `A`.
///
/// A client builder resolves its load-balance configuration against the address type of the
/// transport it ends up with, so the configuration is asked for a layer *for* that type. The
/// [`DefaultLbConfig`] fits any; a configuration tied to one `Discover` is usable only with that
/// discover's address type (volo-grpc and volo-http implement `MkLbLayer<D::Address>` for their
/// `LbConfig`, while volo's own [`LbConfig`] implements it for every `A` and leaves a mismatch to
/// the layered service's `Cx: Context<Address = D::Address>` bound).
pub trait MkLbLayer<A: Addr = SocketAddr> {
    type Layer;

    fn make(self) -> Self::Layer;
}

/// The load-balance configuration of a client that was given none: no discovery and a
/// weighted-random balancer over whatever address type the client's transport dials.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultLbConfig {
    retry_count: usize,
}

impl DefaultLbConfig {
    pub const fn new() -> Self {
        Self { retry_count: 0 }
    }

    /// Sets the retry count of the client.
    pub const fn retry_count(mut self, count: usize) -> Self {
        self.retry_count = count;
        self
    }

    /// The retry count the client was configured with.
    pub const fn retry_count_value(&self) -> usize {
        self.retry_count
    }
}

impl<A> MkLbLayer<A> for DefaultLbConfig
where
    A: Addr,
{
    type Layer = LoadBalanceLayer<DummyDiscover<A>, WeightedRandomBalance<(), A>>;

    fn make(self) -> Self::Layer {
        LoadBalanceLayer::new(
            DummyDiscover::new(),
            WeightedRandomBalance::new(),
            self.retry_count,
        )
    }
}

pub struct LbConfig<L, DISC> {
    load_balance: L,
    discover: DISC,
    retry_count: usize,
}

impl<L, DISC> LbConfig<L, DISC> {
    pub fn new(load_balance: L, discover: DISC) -> Self {
        LbConfig {
            load_balance,
            discover,
            retry_count: 0,
        }
    }

    pub fn load_balance<NL>(self, load_balance: NL) -> LbConfig<NL, DISC> {
        LbConfig {
            load_balance,
            discover: self.discover,
            retry_count: self.retry_count,
        }
    }

    pub fn discover<NDISC>(self, discover: NDISC) -> LbConfig<L, NDISC> {
        LbConfig {
            load_balance: self.load_balance,
            discover,
            retry_count: self.retry_count,
        }
    }

    /// Sets the retry count of the client.
    pub fn retry_count(mut self, count: usize) -> Self {
        self.retry_count = count;
        self
    }
}

pub struct CustomLayer<L>(pub L);

impl<LB, DISC, A> MkLbLayer<A> for LbConfig<LB, DISC>
where
    A: Addr,
{
    type Layer = LoadBalanceLayer<DISC, LB>;

    fn make(self) -> Self::Layer {
        LoadBalanceLayer::new(self.discover, self.load_balance, self.retry_count)
    }
}

impl<L, A> MkLbLayer<A> for CustomLayer<L>
where
    A: Addr,
{
    type Layer = L;

    fn make(self) -> Self::Layer {
        self.0
    }
}
