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
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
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
    #[doc(hidden)]
    const EXCLUSIVE: bool = false;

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
    inner: Arc<PoolState<K, T>>,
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
        Self::with_fast(cfg.unwrap_or_default(), None)
    }

    fn native(cfg: Option<Config>) -> Self
    where
        K: Sync,
    {
        let cfg = cfg.unwrap_or_default();
        let fast = (T::EXCLUSIVE && cfg.max_idle_per_key > 0).then(|| {
            let primary = std::sync::OnceLock::<K>::new();
            FastIdle {
                primary: Box::new(primary),
                state: parking_lot::RwLock::new(FastQueue::new(cfg.max_idle_per_key)),
                timeout: cfg.timeout,
            }
        });
        Self::with_fast(cfg, fast)
    }

    fn with_fast(cfg: Config, fast: Option<FastIdle<K, T>>) -> Self {
        let (tx, rx) = oneshot::channel();
        let inner = Arc::new(PoolState {
            fast,
            cold: Mutex::new(Inner {
                connecting: HashSet::new(),
                idle: HashMap::new(),
                waiters: HashMap::new(),
                timeout: cfg.timeout,
                max_idle_per_key: cfg.max_idle_per_key,
                _pool_drop_rx: rx,
            }),
        });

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

    pub(crate) async fn borrow_idle(&self, target: &K) -> Option<Borrowed<'_, K, T>>
    where
        K: Sync,
    {
        let fast = self.inner.fast.as_ref()?;
        let key = fast.primary.key(target)?;
        loop {
            let idle = {
                let state = fast.state.read();
                if state.waiting {
                    return None;
                }
                state.pop()?
            };
            if !Expiration::new(Some(fast.timeout)).expires(idle.idle_at)
                && idle.inner.reusable().await
            {
                return Some(Borrowed {
                    pool: &self.inner,
                    fast,
                    key,
                    value: idle.inner,
                });
            }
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
        self.get_with(key, ver, || mt).await
    }

    pub(crate) async fn get_with<MT>(
        &self,
        key: K,
        ver: Ver,
        make: impl FnOnce() -> MT + Send,
    ) -> Result<Pooled<K, T>, crate::ClientError>
    where
        MT: UnaryService<K, Response = T> + Send + 'static + Sync,
        MT::Error: Into<crate::ClientError> + Send,
    {
        let (rx, waiter_token) = if let Some(fast) = self.inner.for_key(&key) {
            loop {
                let entry = {
                    let state = fast.state.read();
                    (!state.waiting).then(|| state.pop()).flatten()
                };
                let entry = match entry {
                    Some(entry) => entry,
                    None => {
                        let mut inner = self.inner.lock().volo_unwrap();
                        let mut state = fast.state.write();
                        let entry = state.pop().or_else(|| {
                            // The fast set is capped; overflow returns are
                            // retained in the cold idle list.
                            if inner.idle.is_empty() {
                                return None;
                            }
                            inner.idle.get_mut(&key).and_then(|idle| idle.pop_front())
                        });
                        match entry {
                            Some(entry) => entry,
                            None => {
                                state.waiting = true;
                                break inner.register(&key);
                            }
                        }
                    }
                };
                if !Expiration::new(Some(fast.timeout)).expires(entry.idle_at)
                    && entry.inner.reusable().await
                {
                    return Ok(self.reuse(&key, entry.inner));
                }
            }
        } else {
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

                        while let Some(entry) = list.pop_front() {
                            // TODO: Actually, since the `idle` list is pushed to the end always,
                            // that would imply that if *this* entry is expired, then anything
                            // "earlier" in the list would *have* to be expired also... Right?
                            //
                            // In that case, we could just break out of the loop and drop the
                            // whole list...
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

            if let Some(t) = entry {
                // Keep shared reservation and reinsertion together. A healthy exclusive
                // connection can be returned directly after its asynchronous check.
                let lock_pool = || self.inner.lock().volo_unwrap();
                let guard = t.inner.can_share().then(lock_pool);
                let value = match t.inner.reserve() {
                    Reservation::Shared(to_reinsert, to_return) => {
                        let mut inner = guard.unwrap_or_else(lock_pool);
                        inner.idle.entry(key.clone()).or_default().push_back(Idle {
                            idle_at: Instant::now(),
                            inner: to_reinsert,
                        });
                        to_return
                    }
                    Reservation::Unique(unique) => unique,
                };
                return Ok(self.reuse(&key, value));
            }
            // 2. no valid idle then add caller into waiters and make connection
            let mut inner = self.inner.lock().volo_unwrap();
            inner.register(&key)
            // drop lock guard before await
        };

        Box::pin(self.connect_or_wait(key, ver, make, (rx, waiter_token))).await
    }

    async fn connect_or_wait<MT>(
        &self,
        key: K,
        ver: Ver,
        make: impl FnOnce() -> MT + Send,
        waiter: (oneshot::Receiver<T>, usize),
    ) -> Result<Pooled<K, T>, crate::ClientError>
    where
        MT: UnaryService<K, Response = T> + Send + 'static + Sync,
        MT::Error: Into<crate::ClientError> + Send,
    {
        // 3. select waiter and mc return future
        let checkout = self.checkout(key.clone(), waiter);
        let mt = make();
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
                    // complete the make transport and put into pool
                    tokio::spawn(fut);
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
        let (value, pool_ref, discarded) = {
            match value.reserve() {
                Reservation::Shared(to_insert, to_return) => {
                    let mut inner = self.inner.lock().unwrap();
                    let discarded = inner.put(connecting.key.clone(), to_insert);
                    inner.connected(&connecting.key);
                    connecting.pool = WeakOpt::none();
                    // Shared reservations don't need a reference to the pool,
                    // since the pool always keeps a copy.
                    (to_return, None, discarded)
                }
                Reservation::Unique(value) => {
                    // Unique reservations must take a reference to the pool
                    // since they hope to reinsert once the reservation is
                    // completed
                    (value, Some(Arc::downgrade(&self.inner)), Vec::new())
                }
            }
        };
        drop(discarded);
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
    pool: WeakOpt<PoolState<K, T>>,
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
            // put() may have delivered this checkout and removed its empty
            // waiter list. A new list for the same key starts at token zero;
            // only a still-pending receiver owns the current token. Hold the
            // pool lock across this check and removal so put cannot race it.
            let received = if let Ok(mut pool) = self.pool.inner.lock() {
                match self.waiter.0.try_recv() {
                    Ok(value) => Some(value),
                    Err(oneshot::error::TryRecvError::Closed) => None,
                    Err(oneshot::error::TryRecvError::Empty) => {
                        if let Some(waiters) = pool.waiters.get_mut(&self.key) {
                            waiters.remove(self.waiter.1);
                            if waiters.is_empty() {
                                pool.waiters.remove(&self.key);
                                // A fast checkout sets `waiting` before
                                // registering. If the connector won the race or
                                // this checkout was canceled, no `put` will
                                // clear the flag; restore the fast path now
                                // that no waiter remains. Lock order stays
                                // cold -> fast.state.
                                if let Some(fast) = self.pool.inner.fast_for_primary(&self.key) {
                                    fast.state.write().waiting = false;
                                }
                            }
                        }
                        None
                    }
                }
            } else {
                None
            };
            // Poolable is user-extensible. Its destructor may reenter the pool.
            if let Some(value) = received {
                // A delivered connection still belongs to the pool if checkout
                // was canceled before observing it.
                self.pool.inner.put(self.key.clone(), value);
            }
        }
    }
}

// Ordinary pingpong RPCs for the primary endpoint share one fast idle set.
// The exclusive guard coordinates waiter registration and expiry. Other
// addresses and shareable transports continue through the keyed pool.
//
// A single FIFO makes every worker contend on one head/tail pair. The set is
// therefore split into per-thread shards: a push prefers the caller's shard
// and probes the others only when it is full, a pop prefers the caller's
// shard and probes the others only when it is empty. Shard capacities sum to
// `min(max_idle_per_key, FAST_IDLE_MAX)`. The cap keeps a huge (or
// `usize::MAX`) limit from overflowing the fixed-capacity shards; entries
// beyond it spill into the cold idle list, which still enforces the
// configured `max_idle_per_key` in total.
const FAST_IDLE_SHARDS: usize = 16;
const FAST_IDLE_MAX: usize = 1024;

static NEXT_FAST_IDLE_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static FAST_IDLE_SHARD: usize =
        NEXT_FAST_IDLE_SHARD.fetch_add(1, Ordering::Relaxed) & (FAST_IDLE_SHARDS - 1);
}

fn fast_idle_shard() -> usize {
    FAST_IDLE_SHARD.with(|shard| *shard)
}

struct FastQueue<T> {
    shards: Box<[crossbeam_queue::ArrayQueue<Idle<T>>]>,
    waiting: bool,
}

impl<T> FastQueue<T> {
    fn new(limit: usize) -> Self {
        let limit = limit.min(FAST_IDLE_MAX);
        let count = FAST_IDLE_SHARDS.min(limit.max(1));
        let base = limit / count;
        let extra = limit % count;
        let shards = (0..count)
            .map(|index| crossbeam_queue::ArrayQueue::new(base + usize::from(index < extra)))
            .collect();
        FastQueue {
            shards,
            waiting: false,
        }
    }

    fn push(&self, mut entry: Idle<T>) -> Option<Idle<T>> {
        let own = fast_idle_shard();
        for offset in 0..self.shards.len() {
            let shard = &self.shards[(own + offset) % self.shards.len()];
            match shard.push(entry) {
                Ok(()) => return None,
                Err(returned) => entry = returned,
            }
        }
        Some(entry)
    }

    fn pop(&self) -> Option<Idle<T>> {
        let own = fast_idle_shard();
        for offset in 0..self.shards.len() {
            let shard = &self.shards[(own + offset) % self.shards.len()];
            if let Some(entry) = shard.pop() {
                return Some(entry);
            }
        }
        None
    }

    fn len(&self) -> usize {
        self.shards.iter().map(|shard| shard.len()).sum()
    }
}

trait Primary<K>: Send + Sync {
    fn key(&self, key: &K) -> Option<&K>;
    /// Whether `key` is the already-initialized primary, without claiming it.
    fn matches(&self, key: &K) -> bool;
}

impl<K: Key + Sync> Primary<K> for std::sync::OnceLock<K> {
    fn key(&self, key: &K) -> Option<&K> {
        let stored = self.get_or_init(|| key.clone());
        (stored == key).then_some(stored)
    }

    fn matches(&self, key: &K) -> bool {
        self.get().is_some_and(|stored| stored == key)
    }
}

struct FastIdle<K, T> {
    primary: Box<dyn Primary<K>>,
    state: parking_lot::RwLock<FastQueue<T>>,
    timeout: Duration,
}

impl<K, T> FastIdle<K, T> {
    fn evict(&self) {
        let mut discarded = Vec::new();
        let state = self.state.write();
        let now = Instant::now();
        // Sweep each shard in place. Draining through `pop`/`push` would move
        // every retained entry into this background task's shard, destroying
        // the per-thread locality the shards exist for.
        for shard in state.shards.iter() {
            for _ in 0..shard.len() {
                let Some(entry) = shard.pop() else {
                    break;
                };
                if now.saturating_duration_since(entry.idle_at) > self.timeout {
                    discarded.push(entry);
                } else if let Err(entry) = shard.push(entry) {
                    // The shard only shrinks during the sweep, so this cannot
                    // happen; close the entry instead of leaking it.
                    discarded.push(entry);
                }
            }
        }
        drop(state);
        drop(discarded);
    }
}

struct PoolState<K: Key, T: Poolable> {
    cold: Mutex<Inner<K, T>>,
    fast: Option<FastIdle<K, T>>,
}

impl<K: Key, T: Poolable> Deref for PoolState<K, T> {
    type Target = Mutex<Inner<K, T>>;
    fn deref(&self) -> &Self::Target {
        &self.cold
    }
}

impl<K: Key, T: Poolable> PoolState<K, T> {
    fn for_key(&self, key: &K) -> Option<&FastIdle<K, T>> {
        self.fast
            .as_ref()
            .filter(|fast| fast.primary.key(key).is_some())
    }

    /// Match the primary key without initializing the fast set.
    fn fast_for_primary(&self, key: &K) -> Option<&FastIdle<K, T>> {
        self.fast.as_ref().filter(|fast| fast.primary.matches(key))
    }

    fn put(&self, key: K, value: T) {
        let Some(fast) = self.for_key(&key) else {
            let discarded = self.cold.lock().ok().map(|mut pool| pool.put(key, value));
            drop(discarded);
            return;
        };
        self.put_fast(fast, &key, value);
    }

    fn put_fast(&self, fast: &FastIdle<K, T>, key: &K, value: T) {
        let entry = Idle {
            inner: value,
            idle_at: Instant::now(),
        };
        let entry = {
            let state = fast.state.read();
            if state.waiting {
                entry
            } else {
                match state.push(entry) {
                    None => return,
                    Some(entry) => entry,
                }
            }
        };
        let Ok(mut inner) = self.cold.lock() else {
            return;
        };
        let mut state = fast.state.write();
        let mut entry = Some(entry);
        if let Some(waiters) = inner.waiters.get_mut(key) {
            while let Some(sender) = waiters.pop() {
                let idle = entry.take().volo_unwrap();
                match sender.send(idle.inner) {
                    Ok(()) => break,
                    Err(value) => {
                        entry = Some(Idle {
                            inner: value,
                            idle_at: idle.idle_at,
                        })
                    }
                }
            }
            if waiters.is_empty() {
                inner.waiters.remove(key);
            }
        }
        state.waiting = inner.waiters.contains_key(key);
        let mut overflow = entry.and_then(|e| state.push(e));
        if let Some(entry) = overflow.take() {
            // The fast set is capped; retain the spill in the cold list so the
            // configured `max_idle_per_key` still bounds the total.
            let max_idle = inner.max_idle_per_key;
            let cold_len = inner.idle.get(key).map_or(0, VecDeque::len);
            if state.len() + cold_len < max_idle {
                inner.idle.entry(key.clone()).or_default().push_back(entry);
            } else {
                overflow = Some(entry);
            }
        }
        drop(state);
        drop(inner);
        drop(overflow);
    }
}

pub(crate) struct Borrowed<'a, K: Key, T: Poolable> {
    pool: &'a PoolState<K, T>,
    fast: &'a FastIdle<K, T>,
    key: &'a K,
    pub(crate) value: T,
}

impl<K: Key, T: Poolable> Borrowed<'_, K, T> {
    pub(crate) async fn reuse(self) {
        let entry = Idle {
            inner: self.value,
            idle_at: Instant::now(),
        };
        // Without a registered waiter the entry is only observable by the next
        // checkout, which re-validates `reusable()` before handing it out. Push
        // it back directly instead of running a redundant release-time probe.
        let entry = {
            let state = self.fast.state.read();
            if !state.waiting {
                match state.push(entry) {
                    None => return,
                    Some(entry) => entry,
                }
            } else {
                entry
            }
        };
        // A waiter receives the transport directly from `put_fast` without a
        // checkout-time health check, so keep the probe for that path.
        if entry.inner.reusable().await {
            self.pool.put_fast(self.fast, self.key, entry.inner);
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
    pool: WeakOpt<PoolState<K, T>>,
}

impl<K: Key, T: Poolable> Pooled<K, T> {
    fn new(key: K, t: T, pool: WeakOpt<PoolState<K, T>>) -> Self {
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
        if let WeakOpt(Some(pool)) = self.pool
            && let Some(pool) = pool.upgrade()
        {
            pool.put(key, inner);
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
    fn register(&mut self, key: &K) -> (oneshot::Receiver<T>, usize) {
        let waiters = self.waiters.entry(key.clone()).or_default();
        let (tx, rx) = oneshot::channel();
        (rx, waiters.insert(tx))
    }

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
    // Return unused values so user-defined destructors run outside the pool lock.
    fn put(&mut self, key: K, t: T) -> Vec<T> {
        let mut discarded = Vec::new();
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
                            if value.is_some() {
                                discarded.push(t);
                            } else {
                                value = Some(t);
                            }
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
            if t.can_share() && self.idle.get(&key).is_some_and(|idle| !idle.is_empty()) {
                tracing::trace!(
                    "[VOLO] put; existing idle Shareable connection for {:?}",
                    key
                );
                discarded.push(t);
                return discarded;
            }
            // means doesn't send success
            // then put back to idle list
            let idle = self.idle.entry(key).or_default();
            if idle.len() < self.max_idle_per_key {
                idle.push_back(Idle {
                    inner: t,
                    idle_at: Instant::now(),
                });
            } else {
                discarded.push(t);
            }
        }
        discarded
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
    inner: Weak<PoolState<K, T>>,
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
                if let Some(fast) = &inner.fast {
                    fast.evict();
                }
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
mod waiter_identity_audit {
    use super::*;

    struct Transport;
    impl Poolable for Transport {
        async fn reusable(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn maker_clone_panic_unregisters_waiter() {
        use std::panic::AssertUnwindSafe;

        use futures::FutureExt;

        struct Factory;
        impl Clone for Factory {
            fn clone(&self) -> Self {
                panic!("factory clone failed")
            }
        }
        impl UnaryService<Arc<String>> for Factory {
            type Response = Transport;
            type Error = crate::ClientError;

            async fn call(&self, _: Arc<String>) -> Result<Transport, Self::Error> {
                Ok(Transport)
            }
        }
        let pool = PooledMakeTransport::new(Factory, None);
        let key = Arc::new(String::from("retained key"));
        let call = AssertUnwindSafe(pool.call((key.clone(), Ver::PingPong)));
        assert!(call.catch_unwind().await.is_err());
        assert_eq!(Arc::strong_count(&key), 1);
    }

    #[derive(Debug)]
    struct Unique(usize);
    impl Poolable for Unique {
        const EXCLUSIVE: bool = true;
        async fn reusable(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn exclusive_shards_cap_and_expire_only_their_own_destination() {
        let pool = Pool::<usize, Unique>::native(Some(Config::new(3, Duration::from_secs(3600))));
        for n in 0..5 {
            pool.inner.put(1, Unique(n));
        }
        pool.inner.put(9, Unique(9));
        let fast = pool.inner.for_key(&1).unwrap();
        let q = fast.state.write();
        assert_eq!(q.len(), 3);
        let mut expired = q.pop().unwrap();
        let expired_id = expired.inner.0;
        expired.idle_at = Instant::now() - Duration::from_secs(3601);
        assert!(q.push(expired).is_none());
        drop(q);
        fast.evict();
        let q = fast.state.read();
        let mut remaining = Vec::new();
        while let Some(entry) = q.pop() {
            remaining.push(entry.inner.0);
        }
        remaining.sort_unstable();
        let expected: Vec<_> = (0..3).filter(|id| *id != expired_id).collect();
        assert_eq!(remaining, expected);
        assert!(q.pop().is_none());
        drop(q);
        assert_eq!(pool.inner.lock().unwrap().idle[&9][0].inner.0, 9);
    }

    struct UniqueFactory;
    impl UnaryService<usize> for UniqueFactory {
        type Response = Unique;
        type Error = crate::ClientError;

        async fn call(&self, _: usize) -> Result<Unique, Self::Error> {
            Ok(Unique(usize::MAX))
        }
    }

    #[tokio::test]
    async fn fast_set_overflow_spills_into_the_cold_idle_list() {
        let max_idle = FAST_IDLE_MAX + 2;
        let pool =
            Pool::<usize, Unique>::native(Some(Config::new(max_idle, Duration::from_secs(3600))));
        for n in 0..max_idle {
            pool.inner.put(1, Unique(n));
        }
        let fast = pool.inner.for_key(&1).unwrap();
        assert_eq!(fast.state.read().len(), FAST_IDLE_MAX);
        let spilled = {
            let inner = pool.inner.lock().unwrap();
            inner.idle[&1]
                .iter()
                .map(|entry| entry.inner.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(spilled.len(), 2);
        // Drain the fast set so checkout has to consult the cold spill list.
        while fast.state.write().pop().is_some() {}
        let pooled = pool
            .get_with(1, Ver::PingPong, || UniqueFactory)
            .await
            .unwrap();
        assert!(spilled.contains(&pooled.0));
        assert_eq!(pool.inner.lock().unwrap().idle[&1].len(), 1);
    }

    #[tokio::test]
    async fn fast_set_overflow_is_discarded_at_the_configured_bound() {
        let pool = Pool::<usize, Unique>::native(Some(Config::new(
            FAST_IDLE_MAX,
            Duration::from_secs(3600),
        )));
        for n in 0..FAST_IDLE_MAX + 2 {
            pool.inner.put(1, Unique(n));
        }
        let fast = pool.inner.for_key(&1).unwrap();
        assert_eq!(fast.state.read().len(), FAST_IDLE_MAX);
        assert!(!pool.inner.lock().unwrap().idle.contains_key(&1));
    }

    #[tokio::test]
    async fn exclusive_waiters_receive_in_order_across_cancellation_and_reuse() {
        let pool = Pool::<usize, Unique>::native(Some(Config::new(3, Duration::from_secs(3600))));
        let fast = pool.inner.for_key(&7).unwrap();
        let register = || {
            let mut inner = pool.inner.lock().unwrap();
            let mut state = fast.state.write();
            state.waiting = true;
            inner.register(&7)
        };
        let first = pool.checkout(7, register());
        let canceled = pool.checkout(7, register());
        let third = pool.checkout(7, register());
        drop(canceled);
        pool.inner.put(7, Unique(4));
        pool.inner.put(7, Unique(5));
        assert_eq!(first.await.unwrap().0, 4);
        // A canceled checkout which already received a connection must return it.
        drop(third);
        assert_eq!(fast.state.read().pop().unwrap().inner.0, 5);
        assert!(!fast.state.read().waiting);
    }

    #[tokio::test]
    async fn completed_old_checkout_must_not_remove_recreated_waiter() {
        let pool = Pool::<usize, Transport>::new(None);
        let (old_tx, old_rx) = oneshot::channel();
        let old_token = pool
            .inner
            .lock()
            .unwrap()
            .waiters
            .entry(7)
            .or_default()
            .insert(old_tx);
        let old_checkout = pool.checkout(7, (old_rx, old_token));
        // Another task returns its connection after the old checkout was last
        // polled Pending, but before its connector branch returns Ready.
        pool.inner.lock().unwrap().put(7, Transport);
        assert!(!pool.inner.lock().unwrap().waiters.contains_key(&7));
        let (new_tx, mut new_rx) = oneshot::channel();
        let new_token = pool
            .inner
            .lock()
            .unwrap()
            .waiters
            .entry(7)
            .or_default()
            .insert(new_tx);
        assert_eq!(old_token, new_token, "the removed list reset its counter");
        // select picked the connector result: the old checkout was not repolled.
        drop(old_checkout);
        assert!(
            new_rx.try_recv().is_ok(),
            "the returned healthy connection must reach the unrelated new waiter"
        );
    }

    #[tokio::test]
    async fn canceled_pending_checkout_removes_only_its_waiter() {
        let pool = Pool::<usize, Transport>::new(None);
        let (tx, rx) = oneshot::channel();
        let token = pool
            .inner
            .lock()
            .unwrap()
            .waiters
            .entry(7)
            .or_default()
            .insert(tx);
        let checkout = pool.checkout(7, (rx, token));
        let (other_tx, mut other_rx) = oneshot::channel();
        let other = pool
            .inner
            .lock()
            .unwrap()
            .waiters
            .entry(7)
            .or_default()
            .insert(other_tx);
        drop(checkout);
        let inner = pool.inner.lock().unwrap();
        let waiters = &inner.waiters[&7].inner;
        assert!(!waiters.contains_key(&token));
        assert!(waiters.contains_key(&other));
        assert!(matches!(
            other_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }

    struct ReentrantTransport {
        pool: Weak<PoolState<usize, Self>>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Poolable for ReentrantTransport {
        async fn reusable(&self) -> bool {
            true
        }
    }
    impl Drop for ReentrantTransport {
        fn drop(&mut self) {
            if let Some(pool) = self.pool.upgrade() {
                assert!(
                    pool.try_lock().is_ok(),
                    "received Poolable dropped with pool lock held"
                );
            }
            self.dropped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    #[tokio::test]
    async fn received_checkout_value_is_dropped_outside_pool_lock() {
        let pool = Pool::<usize, ReentrantTransport>::new(None);
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = oneshot::channel();
        let token = pool
            .inner
            .lock()
            .unwrap()
            .waiters
            .entry(7)
            .or_default()
            .insert(tx);
        let checkout = pool.checkout(7, (rx, token));
        pool.inner.lock().unwrap().put(
            7,
            ReentrantTransport {
                pool: Arc::downgrade(&pool.inner),
                dropped: dropped.clone(),
            },
        );
        drop(checkout);
        assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
        // The unused connection is retained for reuse, and an eventual drop is
        // still outside the lock even for a user-defined Poolable destructor.
        let idle = pool.inner.lock().unwrap().idle.remove(&7);
        drop(idle);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }
}
