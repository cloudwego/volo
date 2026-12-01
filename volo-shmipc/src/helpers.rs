use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ::shmipc::stream::Stream;
use volo::net::ext::ConnHandle;

/// The lifecycle of one acquired shmipc stream, shared by the connection, its two halves and every
/// handle taken from them.
///
/// A stream is finished exactly once: recycled into its session's pool after a completed client
/// RPC, closed explicitly, or closed when its last owner drops it unfinished (a failed or cancelled
/// RPC, an aborted server task). A repeated `recycle` or `close` is a no-op, and dropping the
/// handles of a recycled stream never touches the stream's next lifetime, which has a lifecycle of
/// its own.
pub(crate) struct Lifecycle {
    inner: Stream,
    finished: AtomicBool,
}

impl Lifecycle {
    pub(crate) fn new(inner: Stream) -> Self {
        Self {
            inner,
            finished: AtomicBool::new(false),
        }
    }

    /// Releases the read buffer of the last decoded message so its shared-memory slice can be
    /// reused.
    fn release_read(&self) {
        self.inner.release_read_and_reuse();
    }

    /// Claims the stream for one `recycle` or `close`; `None` when another handle finished it or
    /// is finishing it. Two handles racing never both act on the stream.
    fn start_finishing(&self) -> Option<Finishing<'_>> {
        self.finished
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            .then(|| Finishing {
                finished: &self.finished,
                done: false,
            })
    }

    /// Returns the stream to the pool of its session manager. The stream counts as finished once
    /// the session has taken it, so a recycle cancelled before that leaves the drop cleanup armed.
    async fn recycle(&self) {
        let Some(mut finishing) = self.start_finishing() else {
            return;
        };
        self.inner.reuse().await;
        finishing.done();
    }

    async fn close(&self) -> io::Result<()> {
        let Some(mut finishing) = self.start_finishing() else {
            return Ok(());
        };
        let mut stream = self.inner.clone();
        let result = stream.close().await.map_err(Into::into);
        finishing.done();
        result
    }
}

/// The claim of one `recycle` or `close` on a stream. Dropped before `done`, it gives the stream
/// back unfinished, so a cancelled recycle or close still leaves the drop cleanup armed.
struct Finishing<'a> {
    finished: &'a AtomicBool,
    done: bool,
}

impl Finishing<'_> {
    fn done(&mut self) {
        self.done = true;
    }
}

impl Drop for Finishing<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.finished.store(false, Ordering::Release);
        }
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        if self.finished.load(Ordering::Acquire) {
            return;
        }
        // Closing is asynchronous. Without a runtime (process teardown) nothing could run it, and
        // the session goes away with the process anyway.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let mut stream = self.inner.clone();
            runtime.spawn(async move {
                let _ = stream.close().await;
            });
        }
    }
}

/// The [`ConnHandle`] of a shmipc stream.
///
/// Every handle of one stream, whether taken from the stream or from either of its halves, shares
/// the stream's lifecycle: recycling or closing through any of them finishes the stream once, and
/// a stream that is dropped unfinished is closed by the crate.
#[derive(Clone)]
pub struct ShmipcHelper {
    lifecycle: Arc<Lifecycle>,
}

impl ShmipcHelper {
    pub(crate) fn new(lifecycle: Arc<Lifecycle>) -> Self {
        Self { lifecycle }
    }

    /// Closes the stream now. A server-side stream is closed this way or by dropping it once its
    /// connection ends.
    pub async fn close(&mut self) -> io::Result<()> {
        self.lifecycle.close().await
    }

    /// Returns the stream to the pool of its session manager after a completed client RPC.
    pub async fn reuse(&self) {
        self.lifecycle.recycle().await
    }

    /// Releases the read buffer of the last decoded message so its shared-memory slice can be
    /// reused.
    pub fn release_read_and_reuse(&self) {
        self.lifecycle.release_read();
    }
}

impl ConnHandle for ShmipcHelper {
    fn manages_own_pool(&self) -> bool {
        // The shmipc `SessionManager` pools streams itself.
        true
    }

    fn supports_multiplex(&self) -> bool {
        // A stream carries one request at a time.
        false
    }

    fn release_read(&self) {
        self.release_read_and_reuse();
    }

    async fn recycle(&self) {
        self.reuse().await;
    }

    async fn close(&mut self) -> io::Result<()> {
        ShmipcHelper::close(self).await
    }
}
