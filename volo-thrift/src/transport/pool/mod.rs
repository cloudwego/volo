#![allow(dead_code)]
//! These codes are originally copied from `hyper/client/pool.rs` with a lot of modifications.

mod make_transport;
mod started;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Debug,
    future::Future,
    hash::Hash,
    ops::{Deref, DerefMut},
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll},
};

use futures::{
    future::{self, Either},
    ready,
};
use linked_hash_map::LinkedHashMap;
pub use make_transport::PooledMakeTransport;
use motore::service::UnaryService;
use pilota::thrift::TransportException;
use pin_project::pin_project;
use started::Started as _;
use tokio::{
    sync::oneshot,
    time::{Duration, Instant, Interval, interval},
};
use volo::Unwrap;

pub trait Key: Eq + Hash + Clone + Debug + Unpin + Send + 'static {}

impl<T> Key for T where T: Eq + Hash + Clone + Debug + Unpin + Send + 'static {}

/// A marker to identify what version a pooled connection is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ver {
    PingPong,
    Multiplex,
}

pub trait Poolable: Sized {
    // check if the connection is opened
    fn reusable(&self) -> impl Future<Output = bool> + Send;

    /// Reserve this connection.
    ///
    /// Allows for HTTP/2, pipeline etc to return a shared reservation.
    fn reserve(self) -> Reservation<Self> {
        Reservation::Unique(self)
    }

    // put back into pool before check shareable
    fn can_share(&self) -> bool {
        false
    }

    /// Synchronous, non-consuming checkout for shared connections.
    ///
    /// Returns `Some(clone)` if the connection is reusable; `None` otherwise.
    /// This allows shared (multiplex) connections to be checked out while
    /// holding the pool lock, eliminating the race window where the idle pool
    /// appears empty to concurrent callers.
    fn try_checkout(&self) -> Option<Self> {
        None
    }
}

/// When checking out a pooled connection, it might be that the connection
/// only supports a single reservation, or it might be usable for many.
///
/// Specifically, HTTP/1 requires a unique reservation, but HTTP/2 can be
/// used for multiple requests.
// FIXME: allow() required due to `impl Trait` leaking types to this lint
#[allow(missing_debug_implementations)]
pub enum Reservation<T> {
    /// This connection could be used multiple times, the first one will be
    /// reinserted into the `idle` pool, and the second will be given to
    /// the `waiter`.
    Shared(T, T),
    /// This connection requires unique access. It will be returned after
    /// use is complete.
    Unique(T),
}

/// Connection Pool for reuse connections
pub struct Pool<K: Key, T: Poolable> {
    // share between threads
    inner: Arc<Mutex<Inner<K, T>>>,
}

impl<K: Key, T: Poolable> Clone for Pool<K, T> {
    fn clone(&self) -> Self {
        Pool {
            inner: self.inner.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    max_idle_per_key: usize,
    timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_idle_per_key: 10240,
            timeout: Duration::from_secs(15),
        }
    }
}

impl Config {
    pub fn new(max_idle_per_key: usize, timeout: Duration) -> Self {
        Config {
            max_idle_per_key,
            timeout,
        }
    }

    pub fn max_idle_per_key(mut self, max_idle_per_key: usize) -> Self {
        self.max_idle_per_key = max_idle_per_key;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

// This is because `Weak::new()` *allocates* space for `T`, even if it
// doesn't need it!
struct WeakOpt<T>(Option<Weak<T>>);

impl<T> WeakOpt<T> {
    fn none() -> Self {
        WeakOpt(None)
    }

    fn downgrade(arc: &Arc<T>) -> Self {
        WeakOpt(Some(Arc::downgrade(arc)))
    }

    fn upgrade(&self) -> Option<Arc<T>> {
        self.0.as_ref().and_then(Weak::upgrade)
    }
}

struct Expiration(Option<Duration>);

impl Expiration {
    fn new(dur: Option<Duration>) -> Expiration {
        Expiration(dur)
    }

    fn expires(&self, instant: Instant) -> bool {
        match self.0 {
            // Avoid `Instant::elapsed` to avoid issues like rust-lang/rust#86470.
            Some(timeout) => Instant::now().saturating_duration_since(instant) > timeout,
            None => false,
        }
    }
}

impl<K: Key, T: Poolable + Send + 'static> Pool<K, T> {
    #[allow(dead_code)]
    pub fn new(cfg: Option<Config>) -> Self {
        let cfg = cfg.unwrap_or_default();
        let (tx, rx) = oneshot::channel();
        let inner = Arc::new(Mutex::new(Inner {
            connecting: HashSet::new(),
            idle: HashMap::new(),
            waiters: HashMap::new(),
            timeout: cfg.timeout,
            max_idle_per_key: cfg.max_idle_per_key,
            _pool_drop_rx: rx,
        }));

        let idle_task = IdleTask {
            interval: interval(cfg.timeout),
            inner: Arc::downgrade(&inner),
            pool_drop_tx: tx,
        };
        tokio::spawn(idle_task);
        Pool { inner }
    }

    /// Ensure that there is only ever 1 connecting task for Multiplex
    /// connections. This does nothing for PingPong.
    pub fn connecting(&self, key: &K, ver: Ver) -> Option<Connecting<K, T>> {
        if ver == Ver::Multiplex {
            let mut inner = self.inner.lock().unwrap();
            return if inner.connecting.insert(key.clone()) {
                let connecting = Connecting {
                    key: key.clone(),
                    pool: WeakOpt::downgrade(&self.inner),
                };
                tracing::trace!("Multiplex connecting for {:?}", key);
                Some(connecting)
            } else {
                tracing::trace!("Multiplex connecting already in progress for {:?}", key);
                None
            };
        }

        // else
        Some(Connecting {
            key: key.clone(),
            // in PingPong's case, there is never a lock, so we don't
            // need to do anything in Drop.
            pool: WeakOpt::none(),
        })
    }

    /// Returns a `Checkout` which is a future that resolves if an idle
    /// connection becomes available.
    pub fn checkout(&self, key: K, waiter: (oneshot::Receiver<T>, usize)) -> Checkout<K, T> {
        Checkout {
            key,
            pool: self.clone(),
            waiter,
            clean: true,
        }
    }

    pub async fn get<MT>(
        &self,
        key: K,
        ver: Ver,
        mt: MT,
    ) -> Result<Pooled<K, T>, crate::ClientError>
    where
        T: Poolable + Send + 'static,
        MT: UnaryService<K, Response = T> + Send + 'static + Sync,
        MT::Error: Into<crate::ClientError> + Send,
    {
        let (rx, waiter_token) = {
            let entry = 'outer: loop {
                let entry = 'inner: {
                    let mut inner = self.inner.lock().volo_unwrap();
                    // 1. check the idle and opened connections
                    let expiration = Expiration::new(Some(inner.timeout));

                    if let Some(list) = inner.idle.get_mut(&key) {
                        tracing::trace!("[VOLO] take? {:?}: expiration = {:?}", key, expiration.0);

                        // Fast path: shared (multiplex) connections can be checked out
                        // synchronously while holding the lock. This avoids the race where
                        // the idle pool appears empty after pop, causing spurious new
                        // connections.
                        while list.front().is_some_and(|e| e.inner.can_share()) {
                            if expiration.expires(list[0].idle_at) {
                                list.pop_front();
                                continue;
                            }
                            if let Some(conn) = list[0].inner.try_checkout() {
                                list[0].idle_at = Instant::now();
                                return Ok(self.reuse(&key, conn));
                            }
                            // try_checkout returned None: either not implemented or
                            // connection is broken. Fall through to the slow path
                            // which will do the full async reusable() check.
                            break;
                        }

                        // Reuse the most recently returned connection. Taking the
                        // oldest rotates traffic through every idle connection, so
                        // none of them expires and the pool stays at its historical
                        // peak size.
                        while let Some(entry) = list.pop_back() {
                            if expiration.expires(entry.idle_at) {
                                tracing::trace!("[VOLO] removing expired connection for {:?}", key);
                                continue;
                            }
                            break 'inner entry;
                        }
                        break 'outer None;
                    } else {
                        break 'outer None;
                    }
                };
                // If the connection has been closed, or is older than our idle
                // timeout, simply drop it and keep looking...
                if !entry.inner.reusable().await {
                    continue;
                }
                break 'outer Some(entry);
            };

            let mut inner = self.inner.lock().volo_unwrap();

            if let Some(t) = entry {
                let value = match t.inner.reserve() {
                    Reservation::Shared(to_reinsert, to_return) => {
                        if let Some(list) = inner.idle.get_mut(&key) {
                            list.push_back(Idle {
                                idle_at: Instant::now(),
                                inner: to_reinsert,
                            })
                        }
                        to_return
                    }
                    Reservation::Unique(unique) => unique,
                };
                return Ok(self.reuse(&key, value));
            }
            // 2. no valid idle then add caller into waiters and make connection
            let waiters = if let Some(waiter) = inner.waiters.get_mut(&key) {
                waiter
            } else {
                inner
                    .waiters
                    .entry(key.clone())
                    .or_insert_with(Default::default)
            };
            let (tx, rx) = oneshot::channel();
            (rx, waiters.insert(tx))
            // drop lock guard before await
        };

        // 3. select waiter and mc return future
        let checkout = self.checkout(key.clone(), (rx, waiter_token));
        let connector = {
            let key = key.clone();
            let this = self.clone();
            move || {
                Box::pin(async move {
                    match this.connecting(&key, ver) {
                        Some(connecting) => match mt.call(key).await {
                            Ok(t) => {
                                tracing::debug!(
                                    "[VOLO] make_transport finished for {:?}",
                                    &connecting.key
                                );
                                Ok(this.pooled(connecting, t))
                            }
                            Err(e) => Err(e),
                        },
                        None => future::pending().await,
                    }
                })
            }
        };

        // waiter or make transport finished
        match future::select(checkout, started::lazy(connector)).await {
            Either::Left((Ok(v), fut)) => {
                // check the make transport future has started
                if fut.started() {
                    // Complete the dial in the background. For Unique (PingPong)
                    // connections `pooled()` does not insert into the pool, so the
                    // established connection must be returned via `reuse()` here;
                    // dropping it would close it and leave a client-side TIME_WAIT
                    // socket.
                    tokio::spawn(async move {
                        if let Ok(pooled) = fut.await {
                            pooled.reuse().await;
                        }
                    });
                }
                // get connection from pool
                Ok(self.reuse(&key, v))
            }
            Either::Right((Ok(v), _)) => {
                tracing::debug!("[VOLO] get connection from pool for {:?}", key);
                Ok(v)
            }
            // means connection pool is dropped
            Either::Left((Err(e), _)) => {
                tracing::error!("[VOLO] wait a idle connection error: {:?}", e);
                Err(TransportException::from(std::io::Error::other(format!(
                    "wait a idle connection error: {e:?}"
                )))
                .into())
            }
            // maybe there is no more connection put back into pool and waiter will block forever,
            // so just return error
            Either::Right((Err(e), _)) => {
                let e = e.into();
                tracing::error!("[VOLO] create connection error: {:?}, key: {:?}", e, key);
                Err(e)
            }
        }
    }

    fn pooled(&self, mut connecting: Connecting<K, T>, value: T) -> Pooled<K, T> {
        let (value, pool_ref) = {
            match value.reserve() {
                Reservation::Shared(to_insert, to_return) => {
                    let mut inner = self.inner.lock().unwrap();
                    inner.put(connecting.key.clone(), to_insert);
                    inner.connected(&connecting.key);
                    connecting.pool = WeakOpt::none();
                    // Shared reservations don't need a reference to the pool,
                    // since the pool always keeps a copy.
                    (to_return, None)
                }
                Reservation::Unique(value) => {
                    // Unique reservations must take a reference to the pool
                    // since they hope to reinsert once the reservation is
                    // completed
                    (value, Some(Arc::downgrade(&self.inner)))
                }
            }
        };
        Pooled::new(connecting.key.clone(), value, WeakOpt(pool_ref))
    }

    fn reuse(&self, key: &K, value: T) -> Pooled<K, T> {
        tracing::debug!("[VOLO] reuse idle connection for {:?}", key);
        // TODO: unhack this
        // In Pool::pooled(), which is used for inserting brand new connections,
        // there's some code that adjusts the pool reference taken depending
        // on if the Reservation can be shared or is unique. By the time
        // reuse() is called, the reservation has already been made, and
        // we just have the final value, without knowledge of if this is
        // unique or shared.
        let mut pool_ref = None;
        if !value.can_share() {
            pool_ref = Some(Arc::downgrade(&self.inner));
        }
        Pooled::new(key.clone(), value, WeakOpt(pool_ref))
    }
}

pub struct Connecting<K: Key, T: Poolable> {
    key: K,
    pool: WeakOpt<Mutex<Inner<K, T>>>,
}

impl<K: Key, T> Connecting<K, T>
where
    T: Poolable + Send + 'static,
{
    pub fn multiplex(self, pool: &Pool<K, T>) -> Option<Self> {
        pool.connecting(&self.key, Ver::Multiplex)
    }
}

impl<K: Key, T: Poolable> Drop for Connecting<K, T> {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            // No need to panic on drop, that could abort!
            if let Ok(mut inner) = pool.lock() {
                inner.connected(&self.key);
            }
        }
    }
}

pub struct Checkout<K: Key, T: Poolable> {
    key: K,
    pool: Pool<K, T>,
    waiter: (oneshot::Receiver<T>, usize),
    clean: bool,
}

impl<K: Key, T: Poolable> Future for Checkout<K, T> {
    type Output = Result<T, oneshot::error::RecvError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match Pin::new(&mut self.waiter.0).poll(cx) {
            Poll::Ready(v) => {
                // Successfully received an idle connection, it means that the corresponding tx is
                // already popped from waiters, so no need to remove it again.
                self.clean = false;
                Poll::Ready(v)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<K: Key, T: Poolable> Drop for Checkout<K, T> {
    fn drop(&mut self) {
        // if clean needed, remove the corresponding tx from waiters
        if self.clean {
            tracing::trace!("checkout dropped for {:?}", self.key);
            if let Ok(mut pool) = self.pool.inner.lock() {
                if let Some(waiters) = pool.waiters.get_mut(&self.key) {
                    waiters.remove(self.waiter.1);
                }
                // A connection may have been sent to this waiter after its last
                // poll (e.g. the dial won the race in `Pool::get`). Drain it back
                // into the pool instead of closing it. The connection was health
                // checked right before it was sent, and consumers re-check
                // `reusable()` at checkout, so a sync `put` here is safe.
                if let Ok(conn) = self.waiter.0.try_recv() {
                    pool.put(self.key.clone(), conn);
                }
            }
        }
    }
}

struct Idle<T> {
    inner: T,
    idle_at: Instant,
}

#[pin_project]
pub struct Pooled<K: Key, T: Poolable> {
    key: Option<K>,
    #[pin]
    t: Option<T>,
    // shared transport no need pool ref
    pool: WeakOpt<Mutex<Inner<K, T>>>,
}

impl<K: Key, T: Poolable> Pooled<K, T> {
    fn new(key: K, t: T, pool: WeakOpt<Mutex<Inner<K, T>>>) -> Self {
        Pooled {
            key: Some(key),
            t: Some(t),
            pool,
        }
    }

    pub(crate) async fn reuse(mut self) {
        let inner = self.t.take().volo_unwrap();
        if !inner.reusable().await {
            // If we *already* know the connection is done here,
            // it shouldn't be re-inserted back into the pool.
            return;
        }
        // let pool = self.pool.clone();
        let key = self.key.take().volo_unwrap();
        if let WeakOpt(Some(pool)) = self.pool {
            if let Some(pool) = pool.upgrade() {
                if let Ok(mut pool) = pool.lock() {
                    pool.put(key, inner);
                }
            }
        }
    }
}

impl<K: Key, T: Poolable> AsRef<T> for Pooled<K, T> {
    fn as_ref(&self) -> &T {
        self.t.as_ref().expect("not dropped")
    }
}

impl<K: Key, T: Poolable> AsMut<T> for Pooled<K, T> {
    fn as_mut(&mut self) -> &mut T {
        self.t.as_mut().expect("not dropped")
    }
}

impl<K: Key, T: Poolable> Deref for Pooled<K, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.as_ref()
    }
}

impl<K: Key, T: Poolable> DerefMut for Pooled<K, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.as_mut()
    }
}

struct WaiterList<T> {
    inner: LinkedHashMap<usize, oneshot::Sender<T>>,
    counter: usize,
}

impl<T> Default for WaiterList<T> {
    fn default() -> Self {
        Self {
            inner: Default::default(),
            counter: 0,
        }
    }
}

impl<T> WaiterList<T> {
    pub fn pop(&mut self) -> Option<oneshot::Sender<T>> {
        self.inner.pop_front().map(|(_, v)| v)
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn insert(&mut self, sender: oneshot::Sender<T>) -> usize {
        let index = self.counter;
        self.counter = self.counter.wrapping_add(1);
        self.inner.insert(index, sender);
        index
    }

    pub fn remove(&mut self, index: usize) -> Option<oneshot::Sender<T>> {
        self.inner.remove(&index)
    }
}

struct Inner<K: Key, T: Poolable> {
    // A flag that a connection is being established, and the connection
    // should be shared. This prevents making multiple Multiplex connections
    // to the same host.
    connecting: HashSet<K>,
    // idle queue
    idle: HashMap<K, VecDeque<Idle<T>>>,
    // waiters wait for idle transport
    waiters: HashMap<K, WaiterList<T>>,
    // idle timeout and check interval
    timeout: Duration,
    // idle count per key
    max_idle_per_key: usize,
    // when rx dropped, then tx poll_closed will return Poll::Ready(())
    // then idle task exist
    _pool_drop_rx: oneshot::Receiver<()>,
}

impl<K: Key, T: Poolable> Inner<K, T> {
    // clear expired idle
    fn clear_expired(&mut self) {
        let timeout = self.timeout;
        let now = Instant::now();
        self.idle.retain(|key, values| {
            values.retain(|entry| {
                // if !entry.inner.reusable().await {
                //     continue;
                // }
                // TODO: check has_idle && remove the (idle, waiters) key
                if now - entry.idle_at > timeout {
                    tracing::trace!("[VOLO] idle interval evicting expired for {:?}", key);
                    return false;
                }

                true
            });
            !values.is_empty()
        });
    }
}

impl<K: Key, T: Poolable> Inner<K, T> {
    fn put(&mut self, key: K, t: T) {
        // check the wait queue
        let mut value = Some(t);
        if let Some(waiters) = self.waiters.get_mut(&key) {
            // find a waiter and send
            while let Some(waiter) = waiters.pop() {
                // check if waiter is dropped
                if !waiter.is_closed() {
                    let t = value.take().volo_unwrap();
                    let t = match t.reserve() {
                        Reservation::Shared(to_keep, to_send) => {
                            value = Some(to_keep);
                            to_send
                        }
                        Reservation::Unique(unique) => unique,
                    };
                    match waiter.send(t) {
                        Ok(()) => {
                            tracing::trace!("[VOLO] [pool put]: found waiter for {:?}", key);
                            if value.is_none() {
                                // Unique break
                                break;
                            }
                        }
                        Err(t) => {
                            value = Some(t);
                        }
                    }
                }
            }
            // if waiters is empty then remove from waiters
            if waiters.is_empty() {
                self.waiters.remove(&key);
            }
        }

        // check if send to some waiter
        if let Some(t) = value {
            if t.can_share() && self.idle.contains_key(&key) {
                tracing::trace!(
                    "[VOLO] put; existing idle Shareable connection for {:?}",
                    key
                );
                return;
            }
            // means doesn't send success
            // then put back to idle list
            let idle = self.idle.entry(key).or_default();
            if idle.len() < self.max_idle_per_key {
                idle.push_back(Idle {
                    inner: t,
                    idle_at: Instant::now(),
                });
            }
        }
    }

    /// A `Connecting` task is complete. Not necessarily successfully,
    /// but the lock is going away, so clean up.
    fn connected(&mut self, key: &K) {
        let existed = self.connecting.remove(key);
        debug_assert!(existed, "Connecting dropped, key not in pool.connecting");
        // cancel any waiters. if there are any, it's because
        // this Connecting task didn't complete successfully.
        // those waiters would never receive a connection.
        self.waiters.remove(key);
    }
}

// Idle refresh task
#[pin_project]
struct IdleTask<K: Key, T: Poolable> {
    // refresh interval
    #[pin]
    interval: Interval,
    // pool
    inner: Weak<Mutex<Inner<K, T>>>,
    // drop tx and rx recv error
    #[pin]
    pool_drop_tx: oneshot::Sender<()>,
}

impl<K: Key, T: Poolable> Future for IdleTask<K, T> {
    type Output = ();

    // long loop for check transport timeout
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        loop {
            match this.pool_drop_tx.as_mut().poll_closed(cx) {
                Poll::Ready(()) => {
                    tracing::trace!("[VOLO] pool closed, canceling idle interval");
                    return Poll::Ready(());
                }
                Poll::Pending => (),
            }
            ready!(this.interval.as_mut().poll_tick(cx));
            if let Some(inner) = this.inner.upgrade() {
                if let Ok(mut inner) = inner.lock() {
                    tracing::trace!("[VOLO] idle interval checking for expired");
                    inner.clear_expired();

                    continue;
                }
            }
            return Poll::Ready(());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use motore::service::UnaryService;
    use tokio::sync::Semaphore;

    use super::{Pool, Poolable, Ver};

    /// A poolable transport tagged with the number of the dial that produced it (0: put there by
    /// the test).
    struct Transport(usize);

    impl Poolable for Transport {
        async fn reusable(&self) -> bool {
            true
        }
    }

    /// A maker whose dials block until the test hands out a permit, so the test decides when a
    /// dial that races a pool waiter completes.
    #[derive(Clone)]
    struct GatedMaker {
        gate: Arc<Semaphore>,
        dials: Arc<AtomicUsize>,
    }

    impl UnaryService<u8> for GatedMaker {
        type Response = Transport;
        type Error = crate::ClientError;

        async fn call(&self, _key: u8) -> Result<Transport, crate::ClientError> {
            let dial = self.dials.fetch_add(1, Ordering::SeqCst) + 1;
            self.gate.acquire().await.unwrap().forget();
            Ok(Transport(dial))
        }
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !condition() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("condition not met in time");
    }

    /// A dial that loses the race against a connection returned to the pool is completed in the
    /// background; its connection must end up in the pool rather than be dropped.
    #[tokio::test]
    async fn dial_that_loses_the_race_is_returned_to_the_pool() {
        let pool: Pool<u8, Transport> = Pool::new(None);
        let maker = GatedMaker {
            gate: Arc::new(Semaphore::new(0)),
            dials: Arc::new(AtomicUsize::new(0)),
        };

        // No idle connection: the request registers as a waiter and starts a dial, which blocks.
        let racing = tokio::spawn({
            let pool = pool.clone();
            let maker = maker.clone();
            async move { pool.get(1, Ver::PingPong, maker).await }
        });
        wait_until(|| maker.dials.load(Ordering::SeqCst) == 1).await;

        // A connection is returned to the pool first, so the waiter wins the race.
        pool.inner.lock().unwrap().put(1, Transport(0));
        let won = racing.await.unwrap().unwrap();
        assert_eq!(won.as_ref().0, 0);

        // The losing dial completes in the background and its connection becomes idle.
        maker.gate.add_permits(1);
        wait_until(|| {
            pool.inner
                .lock()
                .unwrap()
                .idle
                .get(&1)
                .is_some_and(|idle| idle.len() == 1)
        })
        .await;

        // The next request is served by that connection without another dial.
        let next = tokio::time::timeout(
            Duration::from_secs(5),
            pool.get(1, Ver::PingPong, maker.clone()),
        )
        .await
        .expect("a pooled connection must be handed out without dialing")
        .unwrap();
        assert_eq!(next.as_ref().0, 1);
        assert_eq!(maker.dials.load(Ordering::SeqCst), 1);
    }

    /// A connection delivered to a waiter whose checkout is dropped without being polled again
    /// (e.g. the dial won the race) must be drained back into the pool, not dropped.
    #[tokio::test]
    async fn dropped_checkout_returns_delivered_connection_to_the_pool() {
        let pool: Pool<u8, Transport> = Pool::new(None);

        let (tx, rx) = tokio::sync::oneshot::channel();
        let token = {
            let mut inner = pool.inner.lock().unwrap();
            inner.waiters.entry(1).or_default().insert(tx)
        };
        let checkout = pool.checkout(1, (rx, token));

        // A connection is handed to the waiter, so it is not in the idle list...
        pool.inner.lock().unwrap().put(1, Transport(0));
        assert!(!pool.inner.lock().unwrap().idle.contains_key(&1));

        // ...and the checkout is dropped without receiving it.
        drop(checkout);
        let delivered: Vec<usize> = pool
            .inner
            .lock()
            .unwrap()
            .idle
            .get(&1)
            .map(|idle| idle.iter().map(|entry| entry.inner.0).collect())
            .unwrap_or_default();
        assert_eq!(delivered, vec![0]);
    }
}

/// Losing dials must be health checked before re-pooling, and must not leak
/// when the pool is gone.
#[cfg(test)]
mod losing_dial_tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::sync::Notify;

    use super::*;

    struct Conn {
        id: usize,
        healthy: bool,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for Conn {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl Poolable for Conn {
        async fn reusable(&self) -> bool {
            self.healthy
        }
    }

    struct Dial {
        started: Arc<Notify>,
        gate: Mutex<Option<oneshot::Receiver<bool>>>,
        dropped: Arc<AtomicBool>,
    }

    impl UnaryService<usize> for Dial {
        type Response = Conn;
        type Error = crate::ClientError;

        async fn call(&self, _key: usize) -> Result<Conn, Self::Error> {
            let gate = self.gate.lock().unwrap().take().unwrap();
            self.started.notify_one();
            let healthy = gate.await.unwrap();
            Ok(Conn {
                id: 2,
                healthy,
                dropped: self.dropped.clone(),
            })
        }
    }

    /// Lets an existing connection win the race against a gated dial, then releases the dial
    /// with the given health. Returns whether the dialed connection was pooled and whether it
    /// was dropped.
    async fn run_race(healthy: bool, close_pool: bool) -> (bool, bool) {
        let mut pool = Some(Pool::<usize, Conn>::new(Some(Config::new(
            8,
            Duration::from_secs(3600),
        ))));
        let weak_pool = Arc::downgrade(&pool.as_ref().unwrap().inner);
        let existing = pool.as_ref().unwrap().pooled(
            pool.as_ref()
                .unwrap()
                .connecting(&0, Ver::PingPong)
                .unwrap(),
            Conn {
                id: 1,
                healthy: true,
                dropped: Arc::new(AtomicBool::new(false)),
            },
        );
        let dropped = Arc::new(AtomicBool::new(false));
        let started = Arc::new(Notify::new());
        let (release, gate) = oneshot::channel();
        let dial = Dial {
            started: started.clone(),
            gate: Mutex::new(Some(gate)),
            dropped: dropped.clone(),
        };
        let task_pool = pool.as_ref().unwrap().clone();
        let acquired =
            tokio::spawn(async move { task_pool.get(0, Ver::PingPong, dial).await.unwrap() });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        existing.reuse().await;
        let winner = tokio::time::timeout(Duration::from_secs(5), acquired)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            winner.as_ref().id,
            1,
            "the existing connection must win while dial is gated"
        );
        if close_pool {
            drop(pool.take());
        }
        release.send(healthy).unwrap();
        let pooled =
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let pooled =
                        pool.as_ref().is_some_and(|p| {
                            p.inner.lock().unwrap().idle.get(&0).is_some_and(|entries| {
                                entries.iter().any(|entry| entry.inner.id == 2)
                            })
                        });
                    if pooled || dropped.load(Ordering::SeqCst) {
                        return pooled;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        let was_dropped = dropped.load(Ordering::SeqCst);
        if close_pool {
            tokio::time::timeout(Duration::from_secs(5), async {
                while weak_pool.upgrade().is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        (pooled, was_dropped)
    }

    #[tokio::test]
    async fn unhealthy_losing_dial_is_not_pooled() {
        let (pooled, dropped) = run_race(false, false).await;
        assert!(!pooled);
        assert!(dropped);
    }

    #[tokio::test]
    async fn closing_pool_does_not_leak_losing_connection() {
        let (pooled, dropped) = run_race(true, true).await;
        assert!(!pooled);
        assert!(dropped);
    }
}

/// Idle connections are reused most-recently-returned first, so surplus ones
/// age out and expire.
#[cfg(test)]
mod idle_reuse_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct Conn {
        id: usize,
        open: Arc<AtomicUsize>,
    }

    impl Drop for Conn {
        fn drop(&mut self) {
            self.open.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl Poolable for Conn {
        async fn reusable(&self) -> bool {
            true
        }
    }

    #[derive(Clone, Default)]
    struct Dial {
        dialed: Arc<AtomicUsize>,
        open: Arc<AtomicUsize>,
    }

    impl UnaryService<usize> for Dial {
        type Response = Conn;
        type Error = crate::ClientError;

        async fn call(&self, _key: usize) -> Result<Conn, Self::Error> {
            self.open.fetch_add(1, Ordering::SeqCst);
            Ok(Conn {
                id: self.dialed.fetch_add(1, Ordering::SeqCst),
                open: self.open.clone(),
            })
        }
    }

    async fn checkout(pool: &Pool<usize, Conn>, dial: &Dial) -> Pooled<usize, Conn> {
        pool.get(0, Ver::PingPong, dial.clone()).await.unwrap()
    }

    /// Opens `count` connections at once, then returns them in id order.
    async fn burst(pool: &Pool<usize, Conn>, dial: &Dial, count: usize) {
        let mut held = Vec::new();
        for _ in 0..count {
            held.push(checkout(pool, dial).await);
        }
        for conn in held {
            conn.reuse().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn most_recently_returned_connection_is_reused_first() {
        let (pool, dial) = (Pool::new(None), Dial::default());
        burst(&pool, &dial, 3).await;
        let held = [
            checkout(&pool, &dial).await,
            checkout(&pool, &dial).await,
            checkout(&pool, &dial).await,
        ];
        assert_eq!(held.each_ref().map(|conn| conn.id), [2, 1, 0]);
        assert_eq!(dial.dialed.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn steady_light_traffic_lets_a_burst_drain() {
        let (pool, dial) = (Pool::new(None), Dial::default());
        burst(&pool, &dial, 100).await;
        assert_eq!(dial.open.load(Ordering::SeqCst), 100);
        // 10 calls/s would visit all 100 connections every 10 s in oldest-first order.
        for _ in 0..600 {
            let conn = checkout(&pool, &dial).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            conn.reuse().await;
        }
        assert_eq!(dial.open.load(Ordering::SeqCst), 1);
        assert_eq!(dial.dialed.load(Ordering::SeqCst), 100);
    }
}
