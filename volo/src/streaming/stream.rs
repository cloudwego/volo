use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use futures::{Stream, StreamExt};

use super::{RpcResult, StreamContext};

/// Native encoders stage owned bytes synchronously, then submit without allocating
/// a future per message. `abort_send` releases a pending message and all permits.
#[doc(hidden)]
pub trait ResponseSink<T>: Send + 'static {
    fn prepare(&mut self, value: &T) -> RpcResult<()>;
    fn poll_send(&mut self, task: &mut Context<'_>) -> Poll<RpcResult<()>>;
    fn abort_send(&mut self);
}

trait RequestDriver<T>: Send {
    fn poll_cancel(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<super::RpcError>;
    fn poll_next(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<RpcResult<T>>>;
    fn close(self: Pin<&mut Self>);
}

#[pin_project::pin_project]
struct CancellableInput<S, C> {
    #[pin]
    stream: Option<S>,
    #[pin]
    cancelled: C,
}

impl<T, S, C> RequestDriver<T> for CancellableInput<S, C>
where
    S: Stream<Item = RpcResult<T>> + Send,
    C: Future<Output = super::RpcError> + Send,
{
    fn poll_cancel(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<super::RpcError> {
        self.project().cancelled.poll(task)
    }
    fn poll_next(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<RpcResult<T>>> {
        self.project()
            .stream
            .as_pin_mut()
            .expect("request polled after close")
            .poll_next(task)
    }
    fn close(self: Pin<&mut Self>) {
        // Drop the input immediately, retaining its cancellation subscription
        // until the public RequestStream is dropped, including after EOF.
        self.project().stream.set(None);
    }
}

trait ResponseDriver<T>: Send {
    fn prepare(self: Pin<&mut Self>, value: &T) -> RpcResult<()>;
    fn poll_cancel(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<super::RpcError>;
    fn poll_send(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<RpcResult<()>>;
    fn abort_send(self: Pin<&mut Self>);
}

#[pin_project::pin_project]
struct CancellableSink<S, C> {
    sink: S,
    #[pin]
    cancelled: C,
}

impl<T, S, C> ResponseDriver<T> for CancellableSink<S, C>
where
    S: ResponseSink<T>,
    C: Future<Output = super::RpcError> + Send,
{
    fn prepare(self: Pin<&mut Self>, value: &T) -> RpcResult<()> {
        self.project().sink.prepare(value)
    }
    fn poll_cancel(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<super::RpcError> {
        self.project().cancelled.poll(task)
    }
    fn poll_send(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<RpcResult<()>> {
        self.project().sink.poll_send(task)
    }
    fn abort_send(self: Pin<&mut Self>) {
        self.project().sink.abort_send();
    }
}

/// A typed request stream backed directly by the selected transport's decoder.
pub struct RequestStream<T> {
    context: StreamContext,
    inner: Pin<Box<dyn RequestDriver<T>>>,
    closed: bool,
}

impl<T> RequestStream<T> {
    #[doc(hidden)]
    pub fn new(
        context: StreamContext,
        stream: impl Stream<Item = RpcResult<T>> + Send + 'static,
    ) -> Self {
        let cancelled = context.cancelled();
        Self::new_with_cancellation(context, stream, cancelled)
    }

    /// Let a native transport retain its concrete cancellation future in the
    /// same allocation as the erased input, without an extra future box.
    #[doc(hidden)]
    pub fn new_with_cancellation(
        context: StreamContext,
        stream: impl Stream<Item = RpcResult<T>> + Send + 'static,
        cancelled: impl Future<Output = super::RpcError> + Send + 'static,
    ) -> Self {
        Self {
            context,
            inner: Box::pin(CancellableInput {
                stream: Some(stream),
                cancelled,
            }),
            closed: false,
        }
    }

    pub fn context(&self) -> &StreamContext {
        &self.context
    }

    /// `None` closes the request direction. Responses can still be sent.
    pub async fn recv(&mut self) -> RpcResult<Option<T>> {
        self.next().await.transpose()
    }
}

impl<T> Stream for RequestStream<T> {
    type Item = RpcResult<T>;

    fn poll_next(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.closed {
            return Poll::Ready(None);
        }
        if let Poll::Ready(error) = this.inner.as_mut().poll_cancel(task) {
            this.inner.as_mut().close();
            this.closed = true;
            return Poll::Ready(Some(Err(error)));
        }
        let result = this
            .context
            .sync_scope(|| this.inner.as_mut().poll_next(task));
        if matches!(result, Poll::Ready(None)) {
            this.inner.as_mut().close();
            this.closed = true;
        }
        result
    }
}

/// A single ordered response producer. The driver owns final status publication.
pub struct ResponseSender<T> {
    context: StreamContext,
    sink: Pin<Box<dyn ResponseDriver<T>>>,
    cancellation: Option<super::RpcError>,
}

impl<T: 'static> ResponseSender<T> {
    #[doc(hidden)]
    pub fn new(context: StreamContext, sink: impl ResponseSink<T>) -> Self {
        let cancelled = context.cancelled();
        Self::new_with_cancellation(context, sink, cancelled)
    }

    /// Share one erased allocation between the native sink and its concrete
    /// cancellation future. Cancellation is still polled outside user scopes.
    #[doc(hidden)]
    pub fn new_with_cancellation(
        context: StreamContext,
        sink: impl ResponseSink<T>,
        cancelled: impl Future<Output = super::RpcError> + Send + 'static,
    ) -> Self {
        Self {
            context,
            sink: Box::pin(CancellableSink { sink, cancelled }),
            cancellation: None,
        }
    }

    pub fn context(&self) -> &StreamContext {
        &self.context
    }

    /// Encodes before returning. The message borrow ends at this call, and the
    /// future holds only native owned send state and the mutable producer borrow.
    pub fn send<'a>(
        &'a mut self,
        value: &T,
    ) -> impl Future<Output = RpcResult<()>> + Send + use<'a, T> {
        let prepared = match self
            .cancellation
            .clone()
            .or_else(|| self.context.cancellation())
        {
            Some(error) => Err(error),
            None if self.context.is_finished() => {
                Err(super::RpcError::canceled("RPC already finished"))
            }
            None => self
                .context
                .sync_scope(|| self.sink.as_mut().prepare(value)),
        };
        let pending = PendingSend(self.sink.as_mut());
        let cx = &self.context;
        let cancellation = &mut self.cancellation;
        async move {
            let mut pending = pending;
            prepared?;
            futures::future::poll_fn(|task| {
                if let Poll::Ready(error) = pending.0.as_mut().poll_cancel(task) {
                    *cancellation = Some(error.clone());
                    return Poll::Ready(Err(error));
                }
                cx.sync_scope(|| pending.0.as_mut().poll_send(task))
            })
            .await
        }
    }
}

// Also runs if the returned future is dropped before its first poll.
struct PendingSend<'a, T: 'static>(Pin<&'a mut dyn ResponseDriver<T>>);
impl<T: 'static> Drop for PendingSend<'_, T> {
    fn drop(&mut self) {
        self.0.as_mut().abort_send();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use futures::future::BoxFuture;

    use super::*;
    use crate::{
        context::{Extensions, Role},
        streaming::{ContextDriver, Metadata, RpcError, RpcMode, StreamStatus},
    };

    // Cancellation can be reported asynchronously before a driver publishes
    // terminal status. The erased sender must tolerate this for every driver.
    struct AsyncCancellation;
    impl ContextDriver for AsyncCancellation {
        fn id(&self) -> u64 {
            1
        }
        fn service(&self) -> &str {
            "test"
        }
        fn method(&self) -> &str {
            "send"
        }
        fn role(&self) -> Role {
            Role::Server
        }
        fn mode(&self) -> Option<RpcMode> {
            None
        }
        fn deadline(&self) -> Option<std::time::Instant> {
            None
        }
        fn metadata(&self) -> Metadata {
            Metadata::default()
        }
        fn response_headers(self: Arc<Self>, _: Metadata) -> RpcResult<()> {
            Ok(())
        }
        fn response_trailers(self: Arc<Self>, _: Metadata) -> RpcResult<()> {
            Ok(())
        }
        fn status(&self) -> Option<StreamStatus> {
            None
        }
        fn cancellation(&self) -> Option<RpcError> {
            None
        }
        fn cancel(self: Arc<Self>, _: RpcError) {}
        fn cancelled(self: Arc<Self>) -> BoxFuture<'static, RpcError> {
            Box::pin(async { RpcError::canceled("asynchronous cancellation") })
        }
        fn enter(self: Arc<Self>, operation: &mut dyn FnMut()) {
            operation();
        }
        fn with_extensions(&self, operation: &mut dyn FnMut(&mut Extensions)) {
            operation(&mut Extensions::default());
        }
        fn spawn_scoped(
            self: Arc<Self>,
            operation: BoxFuture<'static, ()>,
        ) -> BoxFuture<'static, RpcResult<()>> {
            Box::pin(async move {
                operation.await;
                Ok(())
            })
        }
    }
    struct Sink(Arc<AtomicUsize>);
    impl ResponseSink<()> for Sink {
        fn prepare(&mut self, _: &()) -> RpcResult<()> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn poll_send(&mut self, _: &mut Context<'_>) -> Poll<RpcResult<()>> {
            Poll::Pending
        }
        fn abort_send(&mut self) {}
    }

    #[tokio::test]
    async fn repeated_sends_cache_asynchronous_cancellation() {
        let prepared = Arc::new(AtomicUsize::new(0));
        let mut sender = ResponseSender::new(
            StreamContext::from_driver(Arc::new(AsyncCancellation)),
            Sink(prepared.clone()),
        );
        let first = sender.send(&()).await.unwrap_err().to_string();
        assert_eq!(sender.send(&()).await.unwrap_err().to_string(), first);
        assert_eq!(prepared.load(Ordering::Relaxed), 1);
    }

    struct PinnedCancel {
        address: AtomicUsize,
        ready: Arc<std::sync::atomic::AtomicBool>,
        drops: Arc<AtomicUsize>,
        _pin: std::marker::PhantomPinned,
    }
    impl Future for PinnedCancel {
        type Output = RpcError;
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<RpcError> {
            assert!(
                StreamContext::current().is_none(),
                "cancel entered user scope"
            );
            let address = (&*self) as *const Self as usize;
            let old = self.address.swap(address, Ordering::Relaxed);
            assert!(old == 0 || old == address, "cancellation future moved");
            if self.ready.load(Ordering::Relaxed) {
                Poll::Ready(RpcError::canceled("inline cancellation"))
            } else {
                Poll::Pending
            }
        }
    }
    impl Drop for PinnedCancel {
        fn drop(&mut self) {
            let old = self.address.load(Ordering::Relaxed);
            assert!(old == 0 || old == self as *mut Self as usize);
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn cancellation(
        ready: Arc<std::sync::atomic::AtomicBool>,
        drops: Arc<AtomicUsize>,
    ) -> PinnedCancel {
        PinnedCancel {
            address: AtomicUsize::new(0),
            ready,
            drops,
            _pin: std::marker::PhantomPinned,
        }
    }
    struct PinnedInput {
        address: AtomicUsize,
        polls: AtomicUsize,
        drops: Arc<AtomicUsize>,
        pending: bool,
        _pin: std::marker::PhantomPinned,
    }
    impl Stream for PinnedInput {
        type Item = RpcResult<()>;
        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            assert!(StreamContext::current().is_some(), "input lost user scope");
            let address = (&*self) as *const Self as usize;
            let old = self.address.swap(address, Ordering::Relaxed);
            assert!(old == 0 || old == address, "input moved");
            if self.pending {
                Poll::Pending
            } else if self.polls.fetch_add(1, Ordering::Relaxed) == 0 {
                Poll::Ready(Some(Ok(())))
            } else {
                Poll::Ready(None)
            }
        }
    }
    impl Drop for PinnedInput {
        fn drop(&mut self) {
            let old = self.address.load(Ordering::Relaxed);
            assert!(old == 0 || old == self as *mut Self as usize);
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn coallocated_input_keeps_pin_scope_and_cancellation_lifetime() {
        for cancel in [false, true] {
            let input_drops = Arc::new(AtomicUsize::new(0));
            let cancel_drops = Arc::new(AtomicUsize::new(0));
            let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut input = RequestStream::new_with_cancellation(
                StreamContext::from_driver(Arc::new(AsyncCancellation)),
                PinnedInput {
                    address: AtomicUsize::new(0),
                    polls: AtomicUsize::new(0),
                    drops: input_drops.clone(),
                    pending: cancel,
                    _pin: std::marker::PhantomPinned,
                },
                cancellation(ready.clone(), cancel_drops.clone()),
            );
            let first =
                Pin::new(&mut input).poll_next(&mut Context::from_waker(std::task::Waker::noop()));
            if cancel {
                assert!(first.is_pending());
            } else {
                assert!(matches!(first, Poll::Ready(Some(Ok(())))));
            }
            ready.store(cancel, Ordering::Relaxed);
            // The public stream may move between worker threads after polling;
            // both concrete pinned objects must retain their address.
            let input_drops = input_drops.clone();
            let cancel_drops = cancel_drops.clone();
            std::thread::spawn(move || {
                let mut task = Context::from_waker(std::task::Waker::noop());
                let next = Pin::new(&mut input).poll_next(&mut task);
                if cancel {
                    assert!(matches!(next, Poll::Ready(Some(Err(_)))));
                } else {
                    assert!(matches!(next, Poll::Ready(None)));
                }
                assert!(matches!(
                    Pin::new(&mut input).poll_next(&mut task),
                    Poll::Ready(None)
                ));
                assert_eq!(input_drops.load(Ordering::Relaxed), 1);
                assert_eq!(cancel_drops.load(Ordering::Relaxed), 0);
                drop(input);
                assert_eq!(cancel_drops.load(Ordering::Relaxed), 1);
            })
            .join()
            .unwrap();
        }
    }

    struct ObservedSink {
        prepared: Arc<AtomicUsize>,
        aborted: Arc<AtomicUsize>,
    }
    impl ResponseSink<()> for ObservedSink {
        fn prepare(&mut self, _: &()) -> RpcResult<()> {
            assert!(StreamContext::current().is_some());
            self.prepared.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn poll_send(&mut self, _: &mut Context<'_>) -> Poll<RpcResult<()>> {
            assert!(StreamContext::current().is_some());
            Poll::Pending
        }
        fn abort_send(&mut self) {
            self.aborted.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn coallocated_sender_aborts_unpolled_and_canceled_sends() {
        let prepared = Arc::new(AtomicUsize::new(0));
        let aborted = Arc::new(AtomicUsize::new(0));
        let cancel_drops = Arc::new(AtomicUsize::new(0));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut sender = ResponseSender::new_with_cancellation(
            StreamContext::from_driver(Arc::new(AsyncCancellation)),
            ObservedSink {
                prepared: prepared.clone(),
                aborted: aborted.clone(),
            },
            cancellation(ready.clone(), cancel_drops.clone()),
        );
        drop(sender.send(&()));
        assert_eq!(prepared.load(Ordering::Relaxed), 1);
        assert_eq!(aborted.load(Ordering::Relaxed), 1);
        {
            let send = sender.send(&());
            let mut send = std::pin::pin!(send);
            let mut task = Context::from_waker(std::task::Waker::noop());
            assert!(send.as_mut().poll(&mut task).is_pending());
            ready.store(true, Ordering::Relaxed);
            assert!(matches!(send.as_mut().poll(&mut task), Poll::Ready(Err(_))));
        }
        assert_eq!(aborted.load(Ordering::Relaxed), 2);
        {
            let mut send = std::pin::pin!(sender.send(&()));
            assert!(matches!(
                send.as_mut()
                    .poll(&mut Context::from_waker(std::task::Waker::noop())),
                Poll::Ready(Err(_))
            ));
        }
        assert_eq!(prepared.load(Ordering::Relaxed), 2);
        assert_eq!(aborted.load(Ordering::Relaxed), 3);
        assert_eq!(cancel_drops.load(Ordering::Relaxed), 0);
        drop(sender);
        assert_eq!(cancel_drops.load(Ordering::Relaxed), 1);
    }
}
