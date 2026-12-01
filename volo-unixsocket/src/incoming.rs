use std::io;

use volo::net::incoming::{Incoming, MakeIncoming};

use crate::{UnixAddr, UnixConn};

/// A bound Unix domain socket listener, ready to be served.
#[derive(Debug)]
pub struct UnixListener {
    inner: tokio::net::UnixListener,
}

impl UnixListener {
    /// Binds the socket file of `addr`, with the platform's maximum backlog, taking the socket over
    /// from the parent process during a hot restart. Any stale socket file is removed first.
    pub async fn bind(addr: &UnixAddr) -> io::Result<Self> {
        let path = addr.as_pathname().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "cannot listen on an unnamed socket",
            )
        })?;
        let listener = volo::net::incoming::bind_unix_listener(path).await?;
        tokio::net::UnixListener::from_std(listener).map(|inner| Self { inner })
    }

    /// Serves a listener bound elsewhere.
    pub fn from_tokio(inner: tokio::net::UnixListener) -> Self {
        Self { inner }
    }

    pub fn into_inner(self) -> tokio::net::UnixListener {
        self.inner
    }
}

impl From<tokio::net::UnixListener> for UnixListener {
    fn from(inner: tokio::net::UnixListener) -> Self {
        Self::from_tokio(inner)
    }
}

/// The connections a [`UnixListener`] accepts, as a volo [`Incoming`].
#[derive(Debug)]
pub struct UnixIncoming {
    inner: tokio::net::UnixListener,
}

impl From<UnixListener> for UnixIncoming {
    fn from(listener: UnixListener) -> Self {
        Self {
            inner: listener.inner,
        }
    }
}

impl Incoming for UnixIncoming {
    type Conn = UnixConn;

    /// tokio's `accept` is cancel safe, as [`Incoming::accept`] requires.
    async fn accept(&mut self) -> io::Result<Option<Self::Conn>> {
        let (stream, peer) = self.inner.accept().await?;
        tracing::trace!("[VOLO] recv a unix socket connection from: {:?}", peer);
        Ok(Some(UnixConn::new(stream)))
    }
}

/// Listens on the socket file of the address.
impl MakeIncoming for UnixAddr {
    type Incoming = UnixIncoming;

    async fn make_incoming(self) -> io::Result<Self::Incoming> {
        UnixListener::bind(&self).await.map(UnixIncoming::from)
    }
}

/// Serves an already bound listener.
impl MakeIncoming for UnixListener {
    type Incoming = UnixIncoming;

    async fn make_incoming(self) -> io::Result<Self::Incoming> {
        Ok(UnixIncoming::from(self))
    }
}
