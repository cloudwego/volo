//! Address fallback as a layer over transport acquisition.
//!
//! [`FallbackAcquireLayer`] wraps an [`Acquire`] implementation, normally the single-address
//! [`TransportAcquirer`](super::dial::TransportAcquirer), in a [`FallbackAcquirer`]: a request
//! addressed to the configured primary acquires its transport from the fallback address when none
//! can be acquired from the primary, and `callee.address` is left at the address tried last. Both
//! protocol clients acquire through it before they touch the request, so a fallback never sends a
//! request twice, and the inner acquirer still dials, and pools under, exactly one address per
//! attempt.
//!
//! The configuration comes from `ClientBuilder::with_fallback` and `fallback_cooldown`.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use motore::layer::Layer;
use volo::{context::Context, net::Addr};

use crate::{
    ClientError,
    context::ClientContext,
    transport::{
        dial::{Acquire, AcquiredTransport},
        pool::Ver,
    },
};

/// The addresses of a fallback; see `ClientBuilder::with_fallback`.
#[derive(Clone, Debug)]
pub(crate) struct Fallback<A> {
    pub(crate) primary: A,
    pub(crate) fallback: A,
    /// How long a primary that failed to connect is skipped; `None` probes it on every request.
    pub(crate) cooldown: Option<Duration>,
}

/// Layers address fallback over an acquirer.
///
/// Without a [`Fallback`] the layered acquirer passes every request through, so a client has the
/// same acquirer type whether or not a fallback is configured.
pub(crate) struct FallbackAcquireLayer<A> {
    fallback: Option<Fallback<A>>,
}

impl<A> FallbackAcquireLayer<A> {
    pub(crate) fn new(fallback: Option<Fallback<A>>) -> Self {
        Self { fallback }
    }
}

impl<Inner, A> Layer<Inner> for FallbackAcquireLayer<A> {
    type Service = FallbackAcquirer<Inner, A>;

    fn layer(self, inner: Inner) -> Self::Service {
        FallbackAcquirer {
            inner,
            fallback: self.fallback,
            state: Arc::new(State::new()),
        }
    }
}

/// An acquirer that falls back from a primary to a fallback address; see the [module docs](self).
///
/// With a cooldown, a primary that just failed is not probed again for that long: requests
/// addressed to it acquire from the fallback right away until the window ends. The state is shared
/// by every clone, so a client cloned per request keeps one cooldown.
#[derive(Clone)]
pub(crate) struct FallbackAcquirer<Inner, A> {
    inner: Inner,
    fallback: Option<Fallback<A>>,
    state: Arc<State>,
}

impl<Inner, A> FallbackAcquirer<Inner, A> {
    /// The acquirer this one layers over.
    pub(crate) fn into_inner(self) -> Inner {
        self.inner
    }
}

/// The end of the current cooldown, in nanoseconds since `epoch`; 0 when there is none.
struct State {
    epoch: Instant,
    skip_until: AtomicU64,
}

impl State {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            skip_until: AtomicU64::new(0),
        }
    }

    fn now(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }

    fn skipping(&self) -> bool {
        let until = self.skip_until.load(Ordering::Relaxed);
        until != 0 && self.now() < until
    }

    fn skip_for(&self, cooldown: Duration) {
        let until = self.now().saturating_add(cooldown.as_nanos() as u64).max(1);
        self.skip_until.store(until, Ordering::Relaxed);
    }

    fn clear(&self) {
        self.skip_until.store(0, Ordering::Relaxed);
    }
}

impl<Inner, A> Acquire<A> for FallbackAcquirer<Inner, A>
where
    Inner: Acquire<A>,
    A: Addr,
{
    type Transport = Inner::Transport;

    async fn acquire(
        &self,
        cx: &mut ClientContext<A>,
        ver: Ver,
    ) -> Result<AcquiredTransport<A, Inner::Transport>, ClientError> {
        let Some(fallback) = &self.fallback else {
            return self.inner.acquire(cx, ver).await;
        };
        if cx.rpc_info().callee().address.as_ref() != Some(&fallback.primary) {
            return self.inner.acquire(cx, ver).await;
        }
        if fallback.cooldown.is_some() && self.state.skipping() {
            cx.rpc_info_mut()
                .callee_mut()
                .set_address(fallback.fallback.clone());
            return self.inner.acquire(cx, ver).await;
        }
        let primary_error = match self.inner.acquire(cx, ver).await {
            Ok(acquired) => {
                // The primary is reachable: a cooldown another request started meanwhile is over.
                if fallback.cooldown.is_some() {
                    self.state.clear();
                }
                return Ok(acquired);
            }
            // Only a failure to connect allows the fallback. Any other acquisition error is a
            // problem with the request itself, which the fallback would share.
            Err(error) if error.is_connect_failure() => error,
            Err(error) => return Err(error),
        };
        if let Some(cooldown) = fallback.cooldown {
            self.state.skip_for(cooldown);
        }
        tracing::debug!(
            error = %primary_error,
            primary = %fallback.primary,
            fallback = %fallback.fallback,
            "[VOLO] primary unreachable, falling back"
        );
        cx.rpc_info_mut()
            .callee_mut()
            .set_address(fallback.fallback.clone());
        // The connect stat spans the whole acquisition, the failed primary attempt included, as it
        // did with the dial plan. The inner acquirer restarts it, so put the first stamp back.
        let started = cx.stats.make_transport_start_at();
        let acquired = self.inner.acquire(cx, ver).await.map_err(|mut error| {
            error.append_msg(&format!(
                ", after an earlier attempt failed: {primary_error}"
            ));
            error
        });
        if let Some(started) = started {
            cx.stats.set_make_transport_start_at(started);
        }
        acquired
    }
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, time::Duration};

    use motore::layer::Layer;
    use volo::{context::Context, net::Either};

    use super::{Fallback, FallbackAcquireLayer, FallbackAcquirer, State};
    use crate::{
        ClientError,
        transport::{
            dial::{
                Acquire, TransportAcquirer,
                tests::{Mesh, MockMaker, ip, make_cx, own_pool},
            },
            pool::Ver,
        },
    };

    type Acquirer<A> = FallbackAcquirer<TransportAcquirer<MockMaker<A>, A>, A>;

    /// An acquirer falling back from `ip(1)` to `ip(2)` over a maker that refuses `down`.
    fn acquirer(
        cooldown: Option<Duration>,
        down: &[SocketAddr],
    ) -> (Acquirer<SocketAddr>, MockMaker<SocketAddr>) {
        let maker = MockMaker::new(down.iter().copied());
        let acquirer = FallbackAcquireLayer::new(Some(Fallback {
            primary: ip(1),
            fallback: ip(2),
            cooldown,
        }))
        .layer(TransportAcquirer::new(maker.clone(), None));
        (acquirer, maker)
    }

    /// Acquires for a request addressed to `address`; returns the outcome and the address the
    /// context ends up with.
    async fn acquire(
        acquirer: &Acquirer<SocketAddr>,
        address: SocketAddr,
    ) -> (Result<(), ClientError>, SocketAddr) {
        let mut cx = make_cx(Some(address));
        let result = acquirer.acquire(&mut cx, Ver::PingPong).await.map(drop);
        (result, cx.rpc_info().callee().address().unwrap())
    }

    #[tokio::test]
    async fn falls_back_when_the_primary_cannot_be_acquired() {
        let (acquirer, maker) = acquirer(None, &[ip(1)]);
        let (result, attempted) = acquire(&acquirer, ip(1)).await;
        result.unwrap();
        assert_eq!(
            attempted,
            ip(2),
            "the attempted address stays on the context"
        );
        assert_eq!(maker.calls(), [ip(1), ip(2)]);
    }

    /// The connect stat spans the whole acquisition, as it did with the dial plan: a fallback that
    /// follows a slow primary failure reports both attempts, not only the fallback dial.
    #[tokio::test]
    async fn connect_stat_spans_the_failed_primary_attempt() {
        let delay = Duration::from_millis(20);
        let maker = MockMaker::new([ip(1)]).fail_delay(delay);
        let acquirer: Acquirer<SocketAddr> = FallbackAcquireLayer::new(Some(Fallback {
            primary: ip(1),
            fallback: ip(2),
            cooldown: None,
        }))
        .layer(TransportAcquirer::new(maker, None));

        let mut cx = make_cx(Some(ip(1)));
        acquirer
            .acquire(&mut cx, Ver::PingPong)
            .await
            .map(drop)
            .unwrap();

        let start = cx.stats.make_transport_start_at().unwrap();
        let end = cx.stats.make_transport_end_at().unwrap();
        assert!(
            end.signed_duration_since(start) >= chrono::Duration::from_std(delay).unwrap(),
            "the stat must include the primary attempt"
        );
    }

    #[tokio::test]
    async fn other_addresses_are_acquired_as_addressed() {
        let (acquirer, maker) = acquirer(None, &[ip(3)]);
        let (result, attempted) = acquire(&acquirer, ip(3)).await;
        assert!(result.unwrap_err().is_connect_failure());
        assert_eq!(attempted, ip(3));
        assert_eq!(maker.calls(), [ip(3)]);
    }

    #[tokio::test]
    async fn a_total_failure_names_both_attempts() {
        let (acquirer, maker) = acquirer(None, &[ip(1), ip(2)]);
        let (result, attempted) = acquire(&acquirer, ip(1)).await;
        let error = result.unwrap_err();
        assert!(error.is_connect_failure());
        let message = error.to_string();
        assert!(message.contains("127.0.0.1:2"), "{message}");
        assert!(
            message.contains("after an earlier attempt failed") && message.contains("127.0.0.1:1"),
            "{message}"
        );
        assert_eq!(attempted, ip(2));
        assert_eq!(maker.calls(), [ip(1), ip(2)]);
    }

    #[tokio::test]
    async fn a_cooldown_sends_following_requests_straight_to_the_fallback() {
        let (acquirer, maker) = acquirer(Some(Duration::from_secs(3600)), &[ip(1)]);
        acquire(&acquirer, ip(1)).await.0.unwrap();
        acquire(&acquirer, ip(1)).await.0.unwrap();
        assert_eq!(maker.calls(), [ip(1), ip(2), ip(2)]);

        // The primary is back, but the cooldown has not ended.
        maker.fail.lock().unwrap().clear();
        let (result, attempted) = acquire(&acquirer, ip(1)).await;
        result.unwrap();
        assert_eq!(attempted, ip(2));
    }

    #[tokio::test]
    async fn a_cooldown_expires() {
        let (acquirer, maker) = acquirer(Some(Duration::from_millis(1)), &[ip(1)]);
        acquire(&acquirer, ip(1)).await.0.unwrap();
        maker.fail.lock().unwrap().clear();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let (result, attempted) = acquire(&acquirer, ip(1)).await;
        result.unwrap();
        assert_eq!(attempted, ip(1));
        assert_eq!(maker.calls(), [ip(1), ip(2), ip(1)]);
    }

    #[tokio::test]
    async fn without_a_cooldown_every_request_probes_the_primary() {
        let (acquirer, maker) = acquirer(None, &[ip(1)]);
        acquire(&acquirer, ip(1)).await.0.unwrap();
        acquire(&acquirer, ip(1)).await.0.unwrap();
        assert_eq!(maker.calls(), [ip(1), ip(2), ip(1), ip(2)]);
    }

    #[test]
    fn a_reachable_primary_ends_a_cooldown_started_meanwhile() {
        let state = State::new();
        assert!(!state.skipping());
        state.skip_for(Duration::from_secs(3600));
        assert!(state.skipping());
        state.clear();
        assert!(!state.skipping());
    }

    #[tokio::test]
    async fn without_a_fallback_the_layer_passes_through() {
        let maker = MockMaker::new([ip(1)]);
        let acquirer: Acquirer<SocketAddr> =
            FallbackAcquireLayer::new(None).layer(TransportAcquirer::new(maker.clone(), None));
        let (result, attempted) = acquire(&acquirer, ip(1)).await;
        assert!(result.unwrap_err().is_connect_failure());
        assert_eq!(attempted, ip(1));
        assert_eq!(maker.calls(), [ip(1)]);
    }

    #[tokio::test]
    async fn multiplex_falls_back_from_a_transport_that_cannot_multiplex() {
        // The primary pools its own connections and cannot multiplex: the acquirer rejects it
        // before dialing, and the fallback is acquired instead.
        let maker = MockMaker::<Mesh>::new([]);
        let acquirer: Acquirer<Mesh> = FallbackAcquireLayer::new(Some(Fallback {
            primary: own_pool(1),
            fallback: Either::Right(ip(2)),
            cooldown: None,
        }))
        .layer(TransportAcquirer::new(maker.clone(), None));
        let mut cx = make_cx(Some(own_pool(1)));
        acquirer
            .acquire(&mut cx, Ver::Multiplex)
            .await
            .map(drop)
            .unwrap();
        assert_eq!(maker.calls(), [Either::Right(ip(2))]);
        assert_eq!(cx.rpc_info().callee().address(), Some(Either::Right(ip(2))));
    }
}
