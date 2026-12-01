//! This module cantains the default abstraction for service discovery of volo.
//!
//! We encourage users to use these traits to implement their own service discovery and
//! loadbalancer, so that we are able to reuse the same service discovery and loadbalancer
//! implementation.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    convert::Infallible,
    future::Future,
    hash::Hash,
    marker::PhantomData,
    net::SocketAddr,
    sync::Arc,
};

use async_broadcast::Receiver;

use crate::{context::Endpoint, loadbalance::error::LoadBalanceError, net::Addr};

/// [`Instance`] contains information of an instance from the target service.
///
/// `A` is the address type, see [`Addr`]; it defaults to [`SocketAddr`], the address of the
/// built-in socket transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance<A: Addr = SocketAddr> {
    pub address: A,
    pub weight: u32,
    pub tags: HashMap<Cow<'static, str>, Cow<'static, str>>,
}

/// [`Discover`] is the most basic trait for Discover.
pub trait Discover: Send + Sync + 'static {
    /// `Address` is the address type of the instances it returns; it has to match the address
    /// type of the transport the client dials with.
    type Address: Addr;
    /// `Error` is the discovery error.
    type Error: Into<LoadBalanceError>;
    /// `Key` identifies a group of instances, such as the cluster name.
    type Key: Hash + PartialEq + Eq + Send + Sync + Clone + 'static;

    /// `discover` allows to request an endpoint and return a discover future.
    #[allow(clippy::type_complexity)]
    fn discover<'s>(
        &'s self,
        endpoint: &'s Endpoint<Self::Address>,
    ) -> impl Future<Output = Result<Vec<Arc<Instance<Self::Address>>>, Self::Error>> + Send;
    /// `key` should return a key suitable for cache.
    fn key(&self, endpoint: &Endpoint<Self::Address>) -> Self::Key;
    /// `watch` should return a [`async_broadcast::Receiver`] which can be used to subscribe
    /// [`Change`].
    fn watch(
        &self,
        keys: Option<&[Self::Key]>,
    ) -> Option<Receiver<Change<Self::Key, Self::Address>>>;
}

/// Change indicates the change of the service discover.
///
/// Change contains the difference between the current discovery result and the previous one.
/// It is designed for providing detail information when dispatching an event for service
/// discovery result change.
///
/// Since the loadbalancer may rely on caching the result of discover to improve performance,
/// the discover implementation should dispatch an event when result changes.
#[derive(Debug, Clone)]
pub struct Change<K, A: Addr = SocketAddr> {
    /// `key` should be the same as the output of [`Discover::key`],
    /// which is often used by cache.
    pub key: K,
    pub all: Vec<Arc<Instance<A>>>,
    pub added: Vec<Arc<Instance<A>>>,
    pub updated: Vec<Arc<Instance<A>>>,
    pub removed: Vec<Arc<Instance<A>>>,
}

/// Get the difference of two address lists.
///
/// [`diff_address`] provides a naive implementation that compares prev and next only by the
/// address, and returns the [`Change`], which means that the `updated` is always empty when using
/// this implementation.
///
/// The bool in the return value indicates whether there's diff between prev and next, which means
/// that if the bool is false, the [`Change`] should be ignored, and the discover should not send
/// the event to loadbalancer.
///
/// If users need to compare the instances by also weight or tags, they should not use this.
pub fn diff_address<K, A>(
    key: K,
    prev: Vec<Arc<Instance<A>>>,
    next: Vec<Arc<Instance<A>>>,
) -> (Change<K, A>, bool)
where
    K: Hash + PartialEq + Eq + Send + Sync + 'static,
    A: Addr,
{
    let mut added = Vec::new();
    let updated = Vec::new();
    let mut removed = Vec::new();

    let mut prev_set = HashSet::with_capacity(prev.len());
    let mut next_set = HashSet::with_capacity(next.len());
    for i in &prev {
        prev_set.insert(i.address.clone());
    }
    for i in &next {
        next_set.insert(i.address.clone());
    }

    for i in &next {
        if !prev_set.contains(&i.address) {
            added.push(i.clone());
        }
    }
    for i in &prev {
        if !next_set.contains(&i.address) {
            removed.push(i.clone());
        }
    }

    let changed = !added.is_empty() || !removed.is_empty();

    (
        Change {
            key,
            all: next,
            added,
            updated,
            removed,
        },
        changed,
    )
}

/// [`StaticDiscover`] is a simple implementation of [`Discover`] that returns a static list of
/// instances.
#[derive(Clone)]
pub struct StaticDiscover<A: Addr = SocketAddr> {
    instances: Vec<Arc<Instance<A>>>,
}

impl<A> StaticDiscover<A>
where
    A: Addr,
{
    /// Creates a new [`StaticDiscover`].
    pub fn new(instances: Vec<Arc<Instance<A>>>) -> Self {
        Self { instances }
    }
}

impl From<Vec<SocketAddr>> for StaticDiscover {
    fn from(addrs: Vec<SocketAddr>) -> Self {
        let instances = addrs
            .into_iter()
            .map(|addr| {
                Arc::new(Instance {
                    address: addr,
                    weight: 1,
                    tags: Default::default(),
                })
            })
            .collect();
        Self { instances }
    }
}

impl<A> Discover for StaticDiscover<A>
where
    A: Addr,
{
    type Address = A;
    type Error = Infallible;
    type Key = ();

    async fn discover<'s>(
        &'s self,
        _: &'s Endpoint<A>,
    ) -> Result<Vec<Arc<Instance<A>>>, Self::Error> {
        Ok(self.instances.clone())
    }

    fn key(&self, _: &Endpoint<A>) -> Self::Key {}

    fn watch(&self, _keys: Option<&[Self::Key]>) -> Option<Receiver<Change<Self::Key, A>>> {
        None
    }
}

/// [`WeightedStaticDiscover`] is a simple implementation of [`Discover`] that returns a static list
/// of instances with weight.
#[derive(Clone)]
pub struct WeightedStaticDiscover<A: Addr = SocketAddr> {
    instances: Vec<Arc<Instance<A>>>,
}

impl<A> WeightedStaticDiscover<A>
where
    A: Addr,
{
    /// Creates a new [`WeightedStaticDiscover`].
    pub fn new(instances: Vec<Arc<Instance<A>>>) -> Self {
        Self { instances }
    }
}

impl From<Vec<(SocketAddr, u32)>> for WeightedStaticDiscover {
    fn from(addrs: Vec<(SocketAddr, u32)>) -> Self {
        let instances = addrs
            .into_iter()
            .map(|addr| {
                Arc::new(Instance {
                    address: addr.0,
                    weight: addr.1,
                    tags: Default::default(),
                })
            })
            .collect();
        Self { instances }
    }
}

impl<A> Discover for WeightedStaticDiscover<A>
where
    A: Addr,
{
    type Address = A;
    type Error = Infallible;
    type Key = ();

    async fn discover<'s>(
        &'s self,
        _: &'s Endpoint<A>,
    ) -> Result<Vec<Arc<Instance<A>>>, Self::Error> {
        Ok(self.instances.clone())
    }

    fn key(&self, _: &Endpoint<A>) -> Self::Key {}

    fn watch(&self, _keys: Option<&[Self::Key]>) -> Option<Receiver<Change<Self::Key, A>>> {
        None
    }
}

/// [`DummyDiscover`] always returns an empty list.
///
/// Users that don't specify the address directly need to use their own [`Discover`]. It is
/// generic over the address type so a client that dials a transport outside volo can keep it.
#[derive(Clone)]
pub struct DummyDiscover<A: Addr = SocketAddr>(PhantomData<fn() -> A>);

impl<A> DummyDiscover<A>
where
    A: Addr,
{
    pub const fn new() -> Self {
        Self(PhantomData)
    }
}

impl<A> Default for DummyDiscover<A>
where
    A: Addr,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<A> Discover for DummyDiscover<A>
where
    A: Addr,
{
    type Address = A;
    type Error = Infallible;
    type Key = ();

    async fn discover<'s>(
        &'s self,
        _: &'s Endpoint<A>,
    ) -> Result<Vec<Arc<Instance<A>>>, Self::Error> {
        Ok(vec![])
    }

    fn key(&self, _: &Endpoint<A>) {}

    fn watch(&self, _keys: Option<&[Self::Key]>) -> Option<Receiver<Change<Self::Key, A>>> {
        None
    }
}

impl From<Infallible> for LoadBalanceError {
    fn from(_: Infallible) -> Self {
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        Discover, DummyDiscover, Instance, StaticDiscover, WeightedStaticDiscover, diff_address,
    };
    use crate::context::Endpoint;

    #[test]
    fn test_static_discover() {
        let empty = Endpoint::new("".into());
        let discover = StaticDiscover::from(vec![
            "127.0.0.1:8000".parse().unwrap(),
            "127.0.0.2:9000".parse().unwrap(),
        ]);
        let resp = futures::executor::block_on(async { discover.discover(&empty).await }).unwrap();
        let expected = vec![
            Arc::new(Instance {
                address: "127.0.0.1:8000".parse().unwrap(),
                weight: 1,
                tags: Default::default(),
            }),
            Arc::new(Instance {
                address: "127.0.0.2:9000".parse().unwrap(),
                weight: 1,
                tags: Default::default(),
            }),
        ];
        assert_eq!(resp, expected);
    }

    #[test]
    fn test_weighted_static_discover() {
        let empty = Endpoint::new("".into());
        let discover = WeightedStaticDiscover::from(vec![
            ("127.0.0.1:8000".parse().unwrap(), 2),
            ("127.0.0.2:9000".parse().unwrap(), 3),
            ("127.0.0.3:9000".parse().unwrap(), 4),
        ]);
        let resp = futures::executor::block_on(async { discover.discover(&empty).await }).unwrap();
        let expected = vec![
            Arc::new(Instance {
                address: "127.0.0.1:8000".parse().unwrap(),
                weight: 2,
                tags: Default::default(),
            }),
            Arc::new(Instance {
                address: "127.0.0.2:9000".parse().unwrap(),
                weight: 3,
                tags: Default::default(),
            }),
            Arc::new(Instance {
                address: "127.0.0.3:9000".parse().unwrap(),
                weight: 4,
                tags: Default::default(),
            }),
        ];
        assert_eq!(resp, expected);
    }

    #[test]
    fn diff_address_reports_added_and_removed_instances() {
        fn instance(address: &str) -> Arc<Instance> {
            Arc::new(Instance {
                address: address.parse().unwrap(),
                weight: 1,
                tags: Default::default(),
            })
        }
        let a = instance("127.0.0.1:8000");
        let b = instance("127.0.0.1:8001");
        let c = instance("127.0.0.1:8002");

        let (change, changed) = diff_address(
            "svc",
            vec![a.clone(), b.clone()],
            vec![b.clone(), c.clone()],
        );
        assert!(changed);
        assert_eq!(change.key, "svc");
        assert_eq!(change.all, vec![b.clone(), c.clone()]);
        assert_eq!(change.added, vec![c]);
        assert_eq!(change.removed, vec![a]);
        assert!(change.updated.is_empty());

        let (_, changed) = diff_address("svc", vec![b.clone()], vec![b]);
        assert!(!changed);
    }

    /// The discover of a client given none yields no instance, for any address type.
    #[test]
    fn dummy_discover_yields_nothing_for_any_address_type() {
        let discover = DummyDiscover::<String>::default();
        let endpoint = Endpoint::<String>::new("svc".into());
        let resp = futures::executor::block_on(discover.discover(&endpoint)).unwrap();
        assert!(resp.is_empty());
        discover.key(&endpoint);
        assert!(discover.watch(None).is_none());
    }

    #[test]
    fn static_discovers_have_a_unit_key_and_nothing_to_watch() {
        let endpoint = Endpoint::new("".into());
        let discover = StaticDiscover::from(vec!["127.0.0.1:8000".parse().unwrap()]);
        discover.key(&endpoint);
        assert!(discover.watch(None).is_none());

        let weighted = WeightedStaticDiscover::from(vec![("127.0.0.1:8000".parse().unwrap(), 2)]);
        weighted.key(&endpoint);
        assert!(weighted.watch(None).is_none());
    }
}
