use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, Interest, ReadBuf, Ready},
    net::{UnixStream, unix},
};
use volo::net::{conn::Connection, ext::AsyncExt};

use crate::UnixAddr;

/// An accepted or dialed Unix domain socket connection.
#[derive(Debug)]
pub struct UnixConn {
    stream: UnixStream,
}

impl UnixConn {
    pub fn new(stream: UnixStream) -> Self {
        Self { stream }
    }

    pub fn into_inner(self) -> UnixStream {
        self.stream
    }
}

impl From<UnixStream> for UnixConn {
    fn from(stream: UnixStream) -> Self {
        Self::new(stream)
    }
}

/// Protocols that run over one stream (HTTP/2 for gRPC, HTTP for volo-http) use the connection
/// whole; the thrift codec splits it.
impl AsyncRead for UnixConn {
    #[inline]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for UnixConn {
    #[inline]
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    #[inline]
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    #[inline]
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    #[inline]
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    #[inline]
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

impl Connection for UnixConn {
    type Address = UnixAddr;
    type ReadHalf = UnixReadHalf;
    type WriteHalf = UnixWriteHalf;

    #[inline]
    fn peer_addr(&self) -> Option<UnixAddr> {
        self.stream.peer_addr().ok().map(UnixAddr::from)
    }

    #[inline]
    fn into_split(self) -> (Self::ReadHalf, Self::WriteHalf) {
        let (read, write) = self.stream.into_split();
        (UnixReadHalf(read), UnixWriteHalf(write))
    }
}

/// The read half of a [`UnixConn`].
#[derive(Debug)]
pub struct UnixReadHalf(unix::OwnedReadHalf);

/// The write half of a [`UnixConn`].
#[derive(Debug)]
pub struct UnixWriteHalf(unix::OwnedWriteHalf);

impl AsyncRead for UnixReadHalf {
    #[inline]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for UnixWriteHalf {
    #[inline]
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    #[inline]
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    #[inline]
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }

    #[inline]
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }

    #[inline]
    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
}

/// A Unix socket has no connection lifecycle of its own: the protocol layer pools it like TCP.
impl AsyncExt for UnixReadHalf {
    type Handle = ();

    async fn ready(&self, interest: Interest) -> io::Result<Ready> {
        self.0.ready(interest).await
    }

    #[inline]
    fn handle(&self) -> Self::Handle {}
}

impl AsyncExt for UnixWriteHalf {
    type Handle = ();

    async fn ready(&self, interest: Interest) -> io::Result<Ready> {
        self.0.ready(interest).await
    }

    #[inline]
    fn handle(&self) -> Self::Handle {}
}
