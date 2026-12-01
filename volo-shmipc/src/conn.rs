use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use futures::TryStreamExt;
use pin_project::pin_project;
use shmipc::{compact::StreamExt, stream};
use tokio::io::{AsyncRead, AsyncWrite, Interest, Ready};
use volo::net::{
    conn::Connection,
    ext::AsyncExt,
    incoming::{Incoming, MakeIncoming},
};

use super::{READ_BUFFER_CAPACITY, ShmipcHelper, addr::Address, helpers::Lifecycle};

/// A shmipc stream: one request/response exchange at a time over a pooled session stream.
pub struct Stream {
    inner: StreamExt,
    addr: Address,
    /// Shared with the halves and every handle; closes the stream if it is dropped unfinished.
    lifecycle: Arc<Lifecycle>,
}

#[pin_project]
pub struct ReadHalf {
    #[pin]
    inner: Box<Stream>,
}

#[pin_project]
pub struct WriteHalf {
    #[pin]
    inner: Box<Stream>,
}

impl Stream {
    pub fn new(inner: stream::Stream) -> Self {
        let session_id = inner.session_id();
        let stream_id = inner.stream_id();
        Self {
            lifecycle: Arc::new(Lifecycle::new(inner.clone())),
            inner: StreamExt::new(inner),
            addr: Address::Client(session_id, stream_id),
        }
    }

    pub fn helper(&self) -> ShmipcHelper {
        ShmipcHelper::new(self.lifecycle.clone())
    }

    fn dup(self) -> (Self, Self) {
        let raw_stream = self.inner.into_inner();
        let rh = Self {
            inner: StreamExt::new(raw_stream.clone()),
            addr: self.addr.clone(),
            lifecycle: self.lifecycle.clone(),
        };
        let wh = Self {
            inner: StreamExt::new(raw_stream),
            addr: self.addr,
            lifecycle: self.lifecycle,
        };
        (rh, wh)
    }

    pub fn into_split(self) -> (ReadHalf, WriteHalf) {
        let (rh, wh) = self.dup();
        (ReadHalf::new(rh), WriteHalf::new(wh))
    }

    pub fn peer_addr(&self) -> Address {
        self.addr.clone()
    }
}

impl ReadHalf {
    pub fn new(inner: Stream) -> Self {
        Self {
            inner: Box::new(inner),
        }
    }

    pub fn helper(&self) -> ShmipcHelper {
        self.inner.helper()
    }
}

impl WriteHalf {
    pub fn new(inner: Stream) -> Self {
        Self {
            inner: Box::new(inner),
        }
    }

    pub fn helper(&self) -> ShmipcHelper {
        self.inner.helper()
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match AsyncRead::poll_read(Pin::new(&mut self.get_mut().inner), cx, buf) {
            // shmipc reports its end of stream as an error. Present it as the end of a byte
            // stream, the way every `AsyncRead` does; a truncated frame still fails, because the
            // reader asks for more bytes and gets none.
            Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::UnexpectedEof => Poll::Ready(Ok(())),
            other => other,
        }
    }
}

impl AsyncRead for ReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        AsyncRead::poll_read(self.project().inner, cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        AsyncWrite::poll_write(Pin::new(&mut self.get_mut().inner), cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().inner), cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.get_mut().inner), cx)
    }
}

impl AsyncWrite for WriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        AsyncWrite::poll_write(self.project().inner, cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        AsyncWrite::poll_flush(self.project().inner, cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        AsyncWrite::poll_shutdown(self.project().inner, cx)
    }
}

fn ready_unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "AsyncExt::ready is not supported for shmipc connection",
    )
}

impl AsyncExt for Stream {
    type Handle = ShmipcHelper;

    async fn ready(&self, _interest: Interest) -> io::Result<Ready> {
        Err(ready_unsupported())
    }

    #[inline]
    fn handle(&self) -> Self::Handle {
        self.helper()
    }

    #[inline]
    fn read_buffer_hint(&self) -> Option<usize> {
        Some(READ_BUFFER_CAPACITY)
    }
}

impl AsyncExt for ReadHalf {
    type Handle = ShmipcHelper;

    async fn ready(&self, _interest: Interest) -> io::Result<Ready> {
        Err(ready_unsupported())
    }

    #[inline]
    fn handle(&self) -> Self::Handle {
        self.helper()
    }

    #[inline]
    fn read_buffer_hint(&self) -> Option<usize> {
        Some(READ_BUFFER_CAPACITY)
    }
}

impl AsyncExt for WriteHalf {
    type Handle = ShmipcHelper;

    async fn ready(&self, _interest: Interest) -> io::Result<Ready> {
        Err(ready_unsupported())
    }

    #[inline]
    fn handle(&self) -> Self::Handle {
        self.helper()
    }
}

impl Connection for Stream {
    type Address = Address;
    type ReadHalf = ReadHalf;
    type WriteHalf = WriteHalf;

    #[inline]
    fn peer_addr(&self) -> Option<Address> {
        Some(self.addr.clone())
    }

    #[inline]
    fn into_split(self) -> (Self::ReadHalf, Self::WriteHalf) {
        Stream::into_split(self)
    }
}

#[derive(Debug)]
pub struct Listener {
    inner: shmipc::Listener,
}

impl From<shmipc::Listener> for Listener {
    fn from(value: shmipc::Listener) -> Self {
        Self { inner: value }
    }
}

impl Listener {
    pub async fn listen(
        addr: Address,
        config: Option<shmipc::config::Config>,
    ) -> Result<Self, io::Error> {
        let config = config.unwrap_or_else(super::config::shmipc_config);

        match addr {
            Address::Tcp(tcp) => {
                if !tcp.ip().is_loopback() {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrNotAvailable,
                        "shmipc can only use loopback address",
                    ));
                }
                shmipc::Listener::new(shmipc::transport::DefaultTcpListen, tcp, config)
                    .await
                    .map(Into::into)
            }
            Address::Unix(uds) => {
                shmipc::Listener::new(shmipc::transport::DefaultUnixListen, uds, config)
                    .await
                    .map(Into::into)
            }
            Address::Client(_, _) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "client address cannot be listened",
            )),
        }
    }

    pub async fn accept(&mut self) -> io::Result<Stream> {
        self.inner.accept().await.map(Stream::new)
    }
}

/// A shmipc listener as a stream of accepted [`Stream`]s and as a volo [`Incoming`].
#[derive(Debug)]
pub struct ListenerStream {
    inner: shmipc::Listener,
}

impl ListenerStream {
    pub fn new(listener: Listener) -> Self {
        Self {
            inner: listener.inner,
        }
    }

    pub fn into_inner(self) -> Listener {
        Listener { inner: self.inner }
    }
}

impl futures::stream::Stream for ListenerStream {
    type Item = io::Result<Stream>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.poll_accept(cx) {
            Poll::Ready(res) => Poll::Ready(Some(res.map(Stream::new))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Incoming for ListenerStream {
    type Conn = Stream;

    async fn accept(&mut self) -> io::Result<Option<Self::Conn>> {
        let conn = self.try_next().await?;
        if let Some(conn) = &conn {
            tracing::trace!("[VOLO] recv a shmipc connection from: {}", conn.addr);
        }
        Ok(conn)
    }
}

/// Listens on the shmipc address with the default (or task-local) shmipc config.
impl MakeIncoming for Address {
    type Incoming = ListenerStream;

    async fn make_incoming(self) -> io::Result<Self::Incoming> {
        Listener::listen(self, None).await.map(ListenerStream::new)
    }
}

/// Serves an already bound listener, for example one created with a custom config.
impl MakeIncoming for Listener {
    type Incoming = ListenerStream;

    async fn make_incoming(self) -> io::Result<Self::Incoming> {
        Ok(ListenerStream::new(self))
    }
}
