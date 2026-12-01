//! [`Either`]: a connection value that comes from one of two transports.
//!
//! Combinators such as [`EitherIncoming`](super::incoming::EitherIncoming) and
//! [`EitherMakeTransport`](super::dial::EitherMakeTransport) produce connections of two different
//! types. `Either<L, R>` carries whichever one was produced and forwards every connection trait to
//! it, so the protocol layer keeps a single, statically dispatched connection type: each call is
//! one `match` on the variant, so nothing is dispatched dynamically.
//!
//! It is also an address: `Either<L, R>` implements [`Addr`](super::Addr) whenever `L` and `R` do,
//! so a client that reaches two transports uses `Either<A, B>` as its address type and picks the
//! transport by the variant it builds.

use std::{
    fmt, io,
    pin::Pin,
    task::{Context, Poll},
};

use pin_project::pin_project;
use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf, Ready};

use super::{
    conn::Connection,
    ext::{AsyncExt, ConnHandle},
};

/// One of two values, each belonging to a different transport.
#[pin_project(project = EitherProj)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Either<L, R> {
    Left(#[pin] L),
    Right(#[pin] R),
}

impl<L, R> fmt::Display for Either<L, R>
where
    L: fmt::Display,
    R: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Left(l) => l.fmt(f),
            Self::Right(r) => r.fmt(f),
        }
    }
}

/// By convention the right side is the built-in transport
/// (`EitherMakeTransport::new(custom, DefaultMakeTransport::new())`), so a built-in address
/// converts into the composed address type without naming the variant.
impl<L, R> From<R> for Either<L, R> {
    #[inline]
    fn from(right: R) -> Self {
        Either::Right(right)
    }
}

impl<L, R> Either<L, R> {
    /// Returns `true` for [`Either::Left`].
    pub const fn is_left(&self) -> bool {
        matches!(self, Self::Left(_))
    }

    /// Returns `true` for [`Either::Right`].
    pub const fn is_right(&self) -> bool {
        matches!(self, Self::Right(_))
    }
}

impl<L, R> AsyncRead for Either<L, R>
where
    L: AsyncRead,
    R: AsyncRead,
{
    #[inline]
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.project() {
            EitherProj::Left(l) => l.poll_read(cx, buf),
            EitherProj::Right(r) => r.poll_read(cx, buf),
        }
    }
}

impl<L, R> AsyncWrite for Either<L, R>
where
    L: AsyncWrite,
    R: AsyncWrite,
{
    #[inline]
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.project() {
            EitherProj::Left(l) => l.poll_write(cx, buf),
            EitherProj::Right(r) => r.poll_write(cx, buf),
        }
    }

    #[inline]
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            EitherProj::Left(l) => l.poll_flush(cx),
            EitherProj::Right(r) => r.poll_flush(cx),
        }
    }

    #[inline]
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            EitherProj::Left(l) => l.poll_shutdown(cx),
            EitherProj::Right(r) => r.poll_shutdown(cx),
        }
    }

    #[inline]
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.project() {
            EitherProj::Left(l) => l.poll_write_vectored(cx, bufs),
            EitherProj::Right(r) => r.poll_write_vectored(cx, bufs),
        }
    }

    #[inline]
    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Left(l) => l.is_write_vectored(),
            Self::Right(r) => r.is_write_vectored(),
        }
    }
}

impl<L, R> AsyncExt for Either<L, R>
where
    L: AsyncExt + Send + Sync,
    R: AsyncExt + Send + Sync,
{
    type Handle = Either<L::Handle, R::Handle>;

    async fn ready(&self, interest: Interest) -> io::Result<Ready> {
        match self {
            Self::Left(l) => l.ready(interest).await,
            Self::Right(r) => r.ready(interest).await,
        }
    }

    #[inline]
    fn handle(&self) -> Self::Handle {
        match self {
            Self::Left(l) => Either::Left(l.handle()),
            Self::Right(r) => Either::Right(r.handle()),
        }
    }

    #[inline]
    fn read_buffer_hint(&self) -> Option<usize> {
        match self {
            Self::Left(l) => l.read_buffer_hint(),
            Self::Right(r) => r.read_buffer_hint(),
        }
    }
}

impl<L, R> ConnHandle for Either<L, R>
where
    L: ConnHandle,
    R: ConnHandle,
{
    #[inline]
    fn manages_own_pool(&self) -> bool {
        match self {
            Self::Left(l) => l.manages_own_pool(),
            Self::Right(r) => r.manages_own_pool(),
        }
    }

    #[inline]
    fn supports_multiplex(&self) -> bool {
        match self {
            Self::Left(l) => l.supports_multiplex(),
            Self::Right(r) => r.supports_multiplex(),
        }
    }

    #[inline]
    fn release_read(&self) {
        match self {
            Self::Left(l) => l.release_read(),
            Self::Right(r) => r.release_read(),
        }
    }

    async fn recycle(&self) {
        match self {
            Self::Left(l) => l.recycle().await,
            Self::Right(r) => r.recycle().await,
        }
    }

    async fn close(&mut self) -> io::Result<()> {
        match self {
            Self::Left(l) => l.close().await,
            Self::Right(r) => r.close().await,
        }
    }
}

impl<L, R> Connection for Either<L, R>
where
    L: Connection,
    R: Connection,
{
    type Address = Either<L::Address, R::Address>;
    type ReadHalf = Either<L::ReadHalf, R::ReadHalf>;
    type WriteHalf = Either<L::WriteHalf, R::WriteHalf>;

    #[inline]
    fn peer_addr(&self) -> Option<Self::Address> {
        match self {
            Self::Left(l) => l.peer_addr().map(Either::Left),
            Self::Right(r) => r.peer_addr().map(Either::Right),
        }
    }

    #[inline]
    fn into_split(self) -> (Self::ReadHalf, Self::WriteHalf) {
        match self {
            Self::Left(l) => {
                let (rh, wh) = l.into_split();
                (Either::Left(rh), Either::Left(wh))
            }
            Self::Right(r) => {
                let (rh, wh) = r.into_split();
                (Either::Right(rh), Either::Right(wh))
            }
        }
    }
}
