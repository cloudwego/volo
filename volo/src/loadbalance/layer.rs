use std::{fmt::Debug, sync::Arc};

use async_broadcast::RecvError;
use motore::Service;
use tracing::warn;

use super::error::{LoadBalanceError, Retryable};
use crate::{Layer, context::Context, discovery::Discover, loadbalance::LoadBalance};

#[derive(Clone)]
pub struct LoadBalanceService<D, LB, S> {
    discover: D,
    load_balance: Arc<LB>,
    service: S,
    retry: usize,
}

impl<D, LB, S> LoadBalanceService<D, LB, S>
where
    D: Discover,
    LB: LoadBalance<D>,
{
    pub fn new(discover: D, load_balance: LB, service: S, retry: usize) -> Self {
        let lb = Arc::new(load_balance);

        let service = Self {
            discover,
            load_balance: lb.clone(),
            service,
            retry,
        };

        if let Some(mut channel) = service.discover.watch(None) {
            tokio::spawn(async move {
                loop {
                    match channel.recv().await {
                        Ok(recv) => lb.rebalance(recv),
                        Err(err) => match err {
                            RecvError::Closed => break,
                            _ => warn!("[VOLO] discovering subscription error: {:?}", err),
                        },
                    }
                }
            });
        }
        service
    }
}

impl<Cx, Req, D, LB, S> Service<Cx, Req> for LoadBalanceService<D, LB, S>
where
    Cx: 'static + Context<Address = D::Address> + Send + Sync,
    D: Discover,
    LB: LoadBalance<D>,
    S: Service<Cx, Req> + 'static + Send + Sync,
    LoadBalanceError: Into<S::Error>,
    S::Error: Debug + Retryable,
    Req: Clone + Send + Sync + 'static,
{
    type Response = S::Response;

    type Error = S::Error;

    async fn call(&self, cx: &mut Cx, req: Req) -> Result<Self::Response, Self::Error> {
        let callee = cx.rpc_info().callee();

        let picker = match &callee.address {
            None => self
                .load_balance
                .get_picker(callee, &self.discover)
                .await
                .map_err(|err| err.into())?,
            Some(address) => {
                // A layer above chose the address, so there is no list to retry over.
                if self.retry > 0 {
                    tracing::debug!(
                        %address,
                        "[VOLO] callee address is set: load balancing is skipped for this request"
                    );
                }
                return self.service.call(cx, req).await;
            }
        };
        let mut picker = picker.take(self.retry.saturating_add(1)).peekable();
        while let Some(addr) = picker.next() {
            cx.rpc_info_mut().callee_mut().address = Some(addr);

            // The final attempt owns the request. An earlier attempt clones it, because a later
            // attempt may still need it.
            if picker.peek().is_none() {
                return self.service.call(cx, req).await.inspect_err(|err| {
                    warn!("[VOLO] call rpcinfo: {:?}, error: {:?}", cx.rpc_info(), err);
                });
            }
            match self.service.call(cx, req.clone()).await {
                Ok(resp) => return Ok(resp),
                Err(err) => {
                    warn!("[VOLO] call rpcinfo: {:?}, error: {:?}", cx.rpc_info(), err);
                    if !self.load_balance.should_retry(&err) {
                        return Err(err);
                    }
                }
            }
        }
        warn!("[VOLO] zero call count, call rpcinfo: {:?}", cx.rpc_info());
        Err(LoadBalanceError::Retry.into())
    }
}

impl<D, LB, S> Debug for LoadBalanceService<D, LB, S>
where
    D: Debug,
    LB: Debug,
    S: Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LBService")
            .field("discover", &self.discover)
            .field("load_balancer", &self.load_balance)
            .finish()
    }
}

#[derive(Clone, Default, Copy)]
pub struct LoadBalanceLayer<D, LB> {
    discover: D,
    load_balance: LB,
    retry_count: usize,
}

impl<D, LB> LoadBalanceLayer<D, LB> {
    pub fn new(discover: D, load_balance: LB, retry_count: usize) -> Self {
        LoadBalanceLayer {
            discover,
            load_balance,
            retry_count,
        }
    }
}

impl<D, LB, S> Layer<S> for LoadBalanceLayer<D, LB>
where
    D: Discover,
    LB: LoadBalance<D>,
{
    type Service = LoadBalanceService<D, LB, S>;

    fn layer(self, inner: S) -> Self::Service {
        LoadBalanceService::new(self.discover, self.load_balance, inner, self.retry_count)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        convert::Infallible,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use motore::service::service_fn;

    use super::LoadBalanceService;
    use crate::{
        Service,
        context::{Context, Endpoint, Reusable, Role, RpcCx, RpcInfo},
        discovery::{Change, Discover, Instance, StaticDiscover},
        loadbalance::{
            LoadBalance,
            error::{LoadBalanceError, Retryable},
            random::WeightedRandomBalance,
        },
    };

    #[derive(Debug)]
    struct MotoreContext;

    async fn handle(cx: &mut MotoreContext, request: String) -> Result<String, Infallible> {
        println!("{cx:?}, {request:?}");
        Ok::<_, Infallible>(request.to_uppercase())
    }

    #[test]
    fn test_service() {
        let discover = StaticDiscover::from(vec!["127.0.0.1:8000".parse().unwrap()]);
        let lb = WeightedRandomBalance::with_discover(&discover);
        let service = service_fn(handle);

        LoadBalanceService::new(discover, lb, service, 1);
    }

    /// Yields the discovered addresses in discovery order, so a test knows which comes first.
    struct Ordered;

    impl<D> LoadBalance<D> for Ordered
    where
        D: Discover,
    {
        type InstanceIter = std::vec::IntoIter<D::Address>;

        async fn get_picker(
            &self,
            endpoint: &Endpoint<D::Address>,
            discover: &D,
        ) -> Result<Self::InstanceIter, LoadBalanceError> {
            let instances = discover.discover(endpoint).await.map_err(Into::into)?;
            Ok(instances
                .iter()
                .map(|instance| instance.address.clone())
                .collect::<Vec<_>>()
                .into_iter())
        }

        fn rebalance(&self, _: Change<D::Key, D::Address>) {}
    }

    #[derive(Debug, Default)]
    struct TestConfig;
    impl Reusable for TestConfig {
        fn clear(&mut self) {}
    }

    type TestContext = RpcCx<(), TestConfig, String>;

    #[derive(Debug, PartialEq, Eq)]
    enum TestError {
        Connect(String),
        AfterSend,
        Empty,
    }

    impl From<LoadBalanceError> for TestError {
        fn from(_: LoadBalanceError) -> Self {
            Self::Empty
        }
    }

    impl Retryable for TestError {
        fn is_connect_failure(&self) -> bool {
            matches!(self, Self::Connect(_))
        }

        fn retryable(&self) -> bool {
            true
        }
    }

    /// A request that counts its clones.
    struct CountingReq(Arc<AtomicUsize>);

    impl Clone for CountingReq {
        fn clone(&self) -> Self {
            self.0.fetch_add(1, Ordering::Relaxed);
            Self(self.0.clone())
        }
    }

    /// Fails to connect to the addresses in `down`, fails after sending when `after_send`, and
    /// succeeds otherwise. Records every address it is called with.
    struct TestService {
        calls: Arc<Mutex<Vec<String>>>,
        down: &'static [&'static str],
        after_send: bool,
    }

    impl<Req> Service<TestContext, Req> for TestService
    where
        Req: Send + 'static,
    {
        type Response = ();
        type Error = TestError;

        async fn call(&self, cx: &mut TestContext, _: Req) -> Result<(), TestError> {
            let address = cx.rpc_info().callee().address().unwrap();
            self.calls.lock().unwrap().push(address.clone());
            if self.down.contains(&address.as_str()) {
                Err(TestError::Connect(address))
            } else if self.after_send {
                Err(TestError::AfterSend)
            } else {
                Ok(())
            }
        }
    }

    fn ordered_discover() -> StaticDiscover<String> {
        StaticDiscover::new(
            ["primary", "fallback", "unused"]
                .into_iter()
                .map(|address| {
                    Arc::new(Instance {
                        address: address.to_owned(),
                        weight: 1,
                        tags: Default::default(),
                    })
                })
                .collect(),
        )
    }

    type Harness = (
        LoadBalanceService<StaticDiscover<String>, Ordered, TestService>,
        Arc<Mutex<Vec<String>>>,
    );

    fn harness(down: &'static [&'static str], after_send: bool, retry: usize) -> Harness {
        let calls = Arc::new(Mutex::new(vec![]));
        let service = LoadBalanceService::new(
            ordered_discover(),
            Ordered,
            TestService {
                calls: calls.clone(),
                down,
                after_send,
            },
            retry,
        );
        (service, calls)
    }

    #[tokio::test]
    async fn retry_preserves_the_final_error_and_obeys_the_retry_budget() {
        let (service, calls) = harness(&["primary", "fallback", "unused"], false, 1);
        let mut cx = TestContext::new(RpcInfo::with_role(Role::Client), ());
        assert_eq!(
            service.call(&mut cx, ()).await,
            Err(TestError::Connect("fallback".into()))
        );
        assert_eq!(*calls.lock().unwrap(), ["primary", "fallback"]);
        assert_eq!(cx.rpc_info().callee().address().unwrap(), "fallback");
    }

    #[tokio::test]
    async fn the_default_rule_does_not_replay_a_post_send_error() {
        let (service, calls) = harness(&[], true, 1);
        let mut cx = TestContext::new(RpcInfo::with_role(Role::Client), ());
        assert_eq!(service.call(&mut cx, ()).await, Err(TestError::AfterSend));
        assert_eq!(*calls.lock().unwrap(), ["primary"]);
    }

    #[tokio::test]
    async fn explicit_addresses_bypass_load_balancing() {
        let (service, calls) = harness(&["explicit"], false, 1);
        let mut cx = TestContext::new(RpcInfo::with_role(Role::Client), ());
        cx.rpc_info_mut()
            .callee_mut()
            .set_address("explicit".into());
        assert_eq!(
            service.call(&mut cx, ()).await,
            Err(TestError::Connect("explicit".into()))
        );
        assert_eq!(*calls.lock().unwrap(), ["explicit"]);
    }

    #[tokio::test]
    async fn only_an_attempt_that_may_be_followed_by_another_clones_the_request() {
        // A single attempt moves the request.
        let clones = Arc::new(AtomicUsize::new(0));
        let (service, _) = harness(&[], false, 0);
        let mut cx = TestContext::new(RpcInfo::with_role(Role::Client), ());
        service
            .call(&mut cx, CountingReq(clones.clone()))
            .await
            .unwrap();
        assert_eq!(clones.load(Ordering::Relaxed), 0);

        // With another instance available, the first attempt is cloned and the last one is moved.
        let clones = Arc::new(AtomicUsize::new(0));
        let (service, _) = harness(&["primary"], false, 1);
        let mut cx = TestContext::new(RpcInfo::with_role(Role::Client), ());
        service
            .call(&mut cx, CountingReq(clones.clone()))
            .await
            .unwrap();
        assert_eq!(clones.load(Ordering::Relaxed), 1);
    }
}
