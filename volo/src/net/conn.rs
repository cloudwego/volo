//! Connections: the [`Connection`] trait every transport's connections implement, and [`Conn`],
//! the connection of the built-in TCP transport.

use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpStream, tcp},
};

use super::{Addr, ext::AsyncExt};

/// What the built-in transport knows about a connection besides its bytes.
#[derive(Clone, Debug, Default)]
pub struct ConnInfo {
    pub peer_addr: Option<SocketAddr>,
}

/// A TCP connection of the built-in socket transport, accepted by
/// [`DefaultIncoming`](super::incoming::DefaultIncoming) or dialed by
/// [`DefaultMakeTransport`](super::dial::DefaultMakeTransport).
#[derive(Debug)]
pub struct Conn {
    pub stream: TcpStream,
    pub info: ConnInfo,
}

impl Conn {
    #[inline]
    pub fn new(stream: TcpStream, info: ConnInfo) -> Self {
        Conn { stream, info }
    }
}

/// Wraps an established TCP stream: sets `TCP_NODELAY` and records the peer address of the
/// socket.
impl From<TcpStream> for Conn {
    #[inline]
    fn from(stream: TcpStream) -> Self {
        let _ = stream.set_nodelay(true);
        let peer_addr = stream.peer_addr().ok();
        Conn::new(stream, ConnInfo { peer_addr })
    }
}

impl AsyncRead for Conn {
    #[inline]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Conn {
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
    ) -> Poll<Result<usize, io::Error>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    #[inline]
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

/// A connection accepted by an [`Incoming`](super::incoming::Incoming) or dialed by a
/// [`MakeTransport`](super::dial::MakeTransport).
///
/// The protocol layer needs two things from a connection: the peer address, and the read and write
/// halves it hands to the codec. Both halves carry the connection's lifecycle through
/// [`AsyncExt::Handle`], so a server never has to know which transport produced them. The peer
/// address has the transport's own type, which becomes the address type of the contexts.
pub trait Connection: Send + 'static {
    /// The address type of this transport's peers.
    type Address: Addr;
    type ReadHalf: AsyncRead + AsyncExt + Send + Sync + Unpin + 'static;
    type WriteHalf: AsyncWrite + AsyncExt + Send + Sync + Unpin + 'static;

    /// The address of the peer, when the transport knows it.
    fn peer_addr(&self) -> Option<Self::Address>;

    /// Splits the connection into independently usable read and write halves.
    fn into_split(self) -> (Self::ReadHalf, Self::WriteHalf);
}

impl Connection for Conn {
    type Address = SocketAddr;
    type ReadHalf = tcp::OwnedReadHalf;
    type WriteHalf = tcp::OwnedWriteHalf;

    #[inline]
    fn peer_addr(&self) -> Option<SocketAddr> {
        self.info.peer_addr
    }

    #[inline]
    fn into_split(self) -> (Self::ReadHalf, Self::WriteHalf) {
        self.stream.into_split()
    }
}
