use std::io;

use futures::Future;
use tokio::{
    io::{Interest, Ready},
    net::tcp,
};

use super::conn::Conn;

/// Asynchronous extension functions, plus the transport-level lifecycle the protocol layer needs
/// beyond `AsyncRead`/`AsyncWrite`.
///
/// A plain socket implements [`ready`](Self::ready) and uses `()` as its [`Handle`](Self::Handle).
/// A transport with a connection lifecycle of its own (shmipc, for example) exposes it through the
/// handle, and the protocol layer drives it through [`ConnHandle`] without knowing the transport.
///
/// A transport reports the end of its stream the way every `AsyncRead` does: a read that fills
/// nothing. Translating a transport-specific end-of-stream error into that is the transport's job,
/// so codecs stay transport-neutral.
pub trait AsyncExt {
    /// Lifecycle handle of the underlying connection; `()` when the transport needs none.
    type Handle: ConnHandle;

    /// Checks for IO readiness.
    ///
    /// See [`tokio::net::TcpStream::ready`] for details.
    fn ready(&self, interest: Interest) -> impl Future<Output = io::Result<Ready>> + Send;

    /// Returns a lifecycle handle for the underlying connection. Every handle of one connection,
    /// including those taken from its two halves, refers to the same lifecycle.
    fn handle(&self) -> Self::Handle;

    /// Preferred capacity of a read buffer placed in front of this reader, when the transport
    /// wants one other than the caller's default. A transport that reads from shared memory, for
    /// example, keeps the intermediate buffer small.
    fn read_buffer_hint(&self) -> Option<usize> {
        None
    }
}

/// Transport-level lifecycle of one connection, driven by the protocol layer at fixed points of
/// an RPC. Every method has a no-op default, which is what plain sockets use.
///
/// # Ownership
///
/// The protocol layer finishes a connection it acquired exactly once: it
/// [`recycle`](Self::recycle)s it after a completed RPC when the transport pools connections
/// itself, and otherwise drops it, which is also what happens to a failed or cancelled RPC's
/// connection. A transport that needs cleanup beyond dropping its IO objects performs that cleanup
/// when the last owner of an unfinished connection is dropped, so no protocol path can leak a
/// connection. [`close`](Self::close) exists for the protocol layer to make that cleanup happen
/// now. A repeated `recycle` or `close` is a no-op.
pub trait ConnHandle: Send + Sync + 'static {
    /// The transport pools this connection itself: the protocol layer must not pool it again and
    /// must call [`recycle`](Self::recycle) once an RPC completes.
    ///
    /// This is the per-connection answer, available after dialing.
    /// [`TransportCapabilities::manages_own_pool`](super::dial::TransportCapabilities::manages_own_pool)
    /// is the per-address answer given before dialing: when it is `true`, every connection to that
    /// address answers `true` here. The protocol layer also checks the handle of the selected
    /// connection before returning it to a pool.
    fn manages_own_pool(&self) -> bool {
        false
    }

    /// Whether several in-flight requests may share this connection.
    fn supports_multiplex(&self) -> bool {
        true
    }

    /// Called once a complete message has been read and decoded.
    fn release_read(&self) {}

    /// Returns the connection to the transport's own pool after a completed RPC. Called at most
    /// once per acquired connection; a repeat is a no-op.
    fn recycle(&self) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Closes the connection now instead of when its last owner is dropped. Called at most once
    /// per acquired connection; a repeat is a no-op.
    fn close(&mut self) -> impl Future<Output = io::Result<()>> + Send {
        async { Ok(()) }
    }
}

impl ConnHandle for () {}

/// A TCP connection has no lifecycle of its own: the protocol layer pools it.
impl AsyncExt for Conn {
    type Handle = ();

    async fn ready(&self, interest: Interest) -> io::Result<Ready> {
        self.stream.ready(interest).await
    }

    #[inline]
    fn handle(&self) -> Self::Handle {}
}

impl AsyncExt for tcp::OwnedReadHalf {
    type Handle = ();

    async fn ready(&self, interest: Interest) -> io::Result<Ready> {
        tcp::OwnedReadHalf::ready(self, interest).await
    }

    #[inline]
    fn handle(&self) -> Self::Handle {}
}

impl AsyncExt for tcp::OwnedWriteHalf {
    type Handle = ();

    async fn ready(&self, interest: Interest) -> io::Result<Ready> {
        tcp::OwnedWriteHalf::ready(self, interest).await
    }

    #[inline]
    fn handle(&self) -> Self::Handle {}
}
