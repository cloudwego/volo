//! TLS for the built-in socket transport, and for any other transport whose connections are a
//! single stream.
//!
//! - [`TlsConnector`] and [`TlsAcceptor`] wrap the rustls and native-tls backends.
//! - [`TlsMakeTransport`] is a [`MakeTransport`] that runs the TLS handshake over the connections
//!   of another maker, [`DefaultMakeTransport`] by default; [`TlsIncoming`] is its server-side
//!   counterpart over an [`Incoming`].
//! - [`TlsConn`] is the resulting connection, [`TlsStream`] the stream inside it.

use std::{
    fmt,
    future::Future,
    io,
    path::Path,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use futures::{StreamExt, future, stream::FuturesUnordered};
use pin_project::pin_project;
use tokio::{
    io::{AsyncRead, AsyncWrite, Interest, ReadBuf, Ready},
    net::TcpStream,
};

use super::{
    conn::Connection,
    dial::{Config, DefaultMakeTransport, MakeTransport, TransportCapabilities},
    ext::AsyncExt,
    incoming::{Incoming, MakeIncoming},
};

#[cfg(feature = "native-tls")]
mod native_tls;
#[cfg(feature = "__rustls")]
mod rustls;

#[cfg(feature = "native-tls")]
use self::native_tls::{NativeTlsAcceptor, NativeTlsConnector};
#[cfg(feature = "__rustls")]
use self::rustls::{RustlsAcceptor, RustlsConnector};

/// A wrapper around `tokio_rustls::TlsConnector` and `tokio_native_tls::TlsConnector`.
#[derive(Clone)]
pub enum TlsConnector {
    #[cfg(feature = "__rustls")]
    Rustls(RustlsConnector),
    #[cfg(feature = "native-tls")]
    NativeTls(NativeTlsConnector),
}

/// A wrapper around `tokio_rustls::TlsAcceptor` and `tokio_native_tls::TlsAcceptor`.
#[derive(Clone)]
pub enum TlsAcceptor {
    #[cfg(feature = "__rustls")]
    Rustls(RustlsAcceptor),
    #[cfg(feature = "native-tls")]
    NativeTls(NativeTlsAcceptor),
}

/// A TLS session over the stream `IO`, with either backend.
#[pin_project(project = TlsStreamProj)]
pub enum TlsStream<IO = TcpStream> {
    #[cfg(feature = "__rustls")]
    // Since the `tokio_rustls::TlsStream` is too large, it's better to wrap it in `Box`
    Rustls(#[pin] Box<tokio_rustls::TlsStream<IO>>),
    #[cfg(feature = "native-tls")]
    NativeTls(#[pin] Box<tokio_native_tls::TlsStream<IO>>),
}

impl<IO> TlsStream<IO> {
    /// The stream the session runs over.
    pub fn get_ref(&self) -> &IO {
        match self {
            #[cfg(feature = "__rustls")]
            Self::Rustls(stream) => stream.get_ref().0,
            #[cfg(feature = "native-tls")]
            Self::NativeTls(stream) => stream.get_ref().get_ref().get_ref(),
        }
    }
}

impl<IO> TlsStream<IO>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    pub fn negotiated_alpn(&self) -> Option<Vec<u8>> {
        match self {
            #[cfg(feature = "__rustls")]
            Self::Rustls(stream) => stream.get_ref().1.alpn_protocol().map(ToOwned::to_owned),
            #[cfg(feature = "native-tls")]
            Self::NativeTls(stream) => stream.get_ref().negotiated_alpn().ok().flatten(),
        }
    }

    pub fn into_split(self) -> (OwnedReadHalf<IO>, OwnedWriteHalf<IO>) {
        let (read, write) = tokio::io::split(self);
        (OwnedReadHalf(read), OwnedWriteHalf(write))
    }
}

#[cfg(feature = "__rustls")]
impl<IO> From<tokio_rustls::TlsStream<IO>> for TlsStream<IO> {
    #[inline]
    fn from(s: tokio_rustls::TlsStream<IO>) -> Self {
        Self::Rustls(Box::new(s))
    }
}

#[cfg(feature = "__rustls")]
impl<IO> From<Box<tokio_rustls::TlsStream<IO>>> for TlsStream<IO> {
    #[inline]
    fn from(s: Box<tokio_rustls::TlsStream<IO>>) -> Self {
        Self::Rustls(s)
    }
}

#[cfg(feature = "native-tls")]
impl<IO> From<tokio_native_tls::TlsStream<IO>> for TlsStream<IO> {
    #[inline]
    fn from(s: tokio_native_tls::TlsStream<IO>) -> Self {
        Self::NativeTls(Box::new(s))
    }
}

#[cfg(feature = "native-tls")]
impl<IO> From<Box<tokio_native_tls::TlsStream<IO>>> for TlsStream<IO> {
    #[inline]
    fn from(s: Box<tokio_native_tls::TlsStream<IO>>) -> Self {
        Self::NativeTls(s)
    }
}

impl<IO> AsyncRead for TlsStream<IO>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.project() {
            #[cfg(feature = "__rustls")]
            TlsStreamProj::Rustls(stream) => stream.poll_read(cx, buf),
            #[cfg(feature = "native-tls")]
            TlsStreamProj::NativeTls(stream) => stream.poll_read(cx, buf),
        }
    }
}

impl<IO> AsyncWrite for TlsStream<IO>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.project() {
            #[cfg(feature = "__rustls")]
            TlsStreamProj::Rustls(stream) => stream.poll_write(cx, buf),
            #[cfg(feature = "native-tls")]
            TlsStreamProj::NativeTls(stream) => stream.poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            #[cfg(feature = "__rustls")]
            TlsStreamProj::Rustls(stream) => stream.poll_flush(cx),
            #[cfg(feature = "native-tls")]
            TlsStreamProj::NativeTls(stream) => stream.poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            #[cfg(feature = "__rustls")]
            TlsStreamProj::Rustls(stream) => stream.poll_shutdown(cx),
            #[cfg(feature = "native-tls")]
            TlsStreamProj::NativeTls(stream) => stream.poll_shutdown(cx),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.project() {
            #[cfg(feature = "__rustls")]
            TlsStreamProj::Rustls(stream) => stream.poll_write_vectored(cx, bufs),
            #[cfg(feature = "native-tls")]
            TlsStreamProj::NativeTls(stream) => stream.poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            #[cfg(feature = "__rustls")]
            Self::Rustls(stream) => stream.is_write_vectored(),
            #[cfg(feature = "native-tls")]
            Self::NativeTls(stream) => stream.is_write_vectored(),
        }
    }
}

/// The write half of a split [`TlsStream`].
pub struct OwnedWriteHalf<IO = TcpStream>(tokio::io::WriteHalf<TlsStream<IO>>);

/// The read half of a split [`TlsStream`].
pub struct OwnedReadHalf<IO = TcpStream>(tokio::io::ReadHalf<TlsStream<IO>>);

impl<IO> AsyncWrite for OwnedWriteHalf<IO>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
}

impl<IO> AsyncRead for OwnedReadHalf<IO>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

fn ready_unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "AsyncExt::ready is not supported for TLS connection",
    )
}

/// A TLS session has no connection lifecycle of its own: the protocol layer pools it. Readiness
/// cannot be observed on a TLS stream, so [`AsyncExt::ready`] reports `Unsupported`, which the
/// protocol layer treats as unknown rather than closed.
impl<IO> AsyncExt for OwnedReadHalf<IO> {
    type Handle = ();

    fn ready(&self, _interest: Interest) -> impl Future<Output = io::Result<Ready>> + Send {
        future::ready(Err(ready_unsupported()))
    }

    #[inline]
    fn handle(&self) -> Self::Handle {}
}

impl<IO> AsyncExt for OwnedWriteHalf<IO> {
    type Handle = ();

    fn ready(&self, _interest: Interest) -> impl Future<Output = io::Result<Ready>> + Send {
        future::ready(Err(ready_unsupported()))
    }

    #[inline]
    fn handle(&self) -> Self::Handle {}
}

/// A connection of another transport after the TLS handshake.
///
/// `C` is the transport's own connection type; the peer address is `C`'s, so a TLS server or
/// client keeps the address type of the transport it runs over.
pub struct TlsConn<C: Connection> {
    stream: TlsStream<C>,
    peer_addr: Option<C::Address>,
}

impl<C> TlsConn<C>
where
    C: Connection,
{
    pub fn new(stream: TlsStream<C>, peer_addr: Option<C::Address>) -> Self {
        Self { stream, peer_addr }
    }

    pub fn stream(&self) -> &TlsStream<C> {
        &self.stream
    }

    pub fn into_stream(self) -> TlsStream<C> {
        self.stream
    }
}

impl<C> TlsConn<C>
where
    C: Connection + AsyncRead + AsyncWrite + Unpin,
{
    pub fn negotiated_alpn(&self) -> Option<Vec<u8>> {
        self.stream.negotiated_alpn()
    }
}

impl<C> fmt::Debug for TlsConn<C>
where
    C: Connection,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsConn")
            .field("peer_addr", &self.peer_addr)
            .finish_non_exhaustive()
    }
}

impl<C> AsyncRead for TlsConn<C>
where
    C: Connection + AsyncRead + AsyncWrite + Unpin,
{
    #[inline]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<C> AsyncWrite for TlsConn<C>
where
    C: Connection + AsyncRead + AsyncWrite + Unpin,
{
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

impl<C> Connection for TlsConn<C>
where
    C: Connection + AsyncRead + AsyncWrite + Unpin + Sync,
{
    type Address = C::Address;
    type ReadHalf = OwnedReadHalf<C>;
    type WriteHalf = OwnedWriteHalf<C>;

    #[inline]
    fn peer_addr(&self) -> Option<C::Address> {
        self.peer_addr.clone()
    }

    #[inline]
    fn into_split(self) -> (Self::ReadHalf, Self::WriteHalf) {
        self.stream.into_split()
    }
}

trait Connector: Sized {
    fn build(config: TlsConnectorBuilder) -> io::Result<Self>;
    fn connect<IO>(
        &self,
        server_name: &str,
        io: IO,
    ) -> impl Future<Output = io::Result<TlsStream<IO>>> + Send
    where
        IO: AsyncRead + AsyncWrite + Unpin + Send;
}

trait Acceptor: Sized {
    fn from_pem(cert: Vec<u8>, key: Vec<u8>) -> io::Result<Self>;
    fn accept<IO>(&self, io: IO) -> impl Future<Output = io::Result<TlsStream<IO>>> + Send
    where
        IO: AsyncRead + AsyncWrite + Unpin + Send;
}

#[cfg(feature = "__rustls")]
impl Default for TlsConnector {
    fn default() -> Self {
        Self::Rustls(RustlsConnector::default())
    }
}

#[cfg(not(feature = "__rustls"))]
impl Default for TlsConnector {
    fn default() -> Self {
        Self::NativeTls(NativeTlsConnector::default())
    }
}

impl TlsConnector {
    pub fn builder() -> TlsConnectorBuilder {
        TlsConnectorBuilder::default()
    }

    /// Runs the client side of the TLS handshake over `io`.
    pub async fn connect<IO>(&self, server_name: &str, io: IO) -> io::Result<TlsStream<IO>>
    where
        IO: AsyncRead + AsyncWrite + Unpin + Send,
    {
        match self {
            #[cfg(feature = "__rustls")]
            Self::Rustls(connector) => connector.connect(server_name, io).await,
            #[cfg(feature = "native-tls")]
            Self::NativeTls(connector) => connector.connect(server_name, io).await,
        }
    }
}

impl TlsAcceptor {
    /// Runs the server side of the TLS handshake over `io`.
    pub async fn accept<IO>(&self, io: IO) -> io::Result<TlsStream<IO>>
    where
        IO: AsyncRead + AsyncWrite + Unpin + Send,
    {
        match self {
            #[cfg(feature = "__rustls")]
            Self::Rustls(acceptor) => acceptor.accept(io).await,
            #[cfg(feature = "native-tls")]
            Self::NativeTls(acceptor) => acceptor.accept(io).await,
        }
    }

    #[cfg(feature = "__rustls")]
    pub fn from_pem(cert: Vec<u8>, key: Vec<u8>) -> io::Result<Self> {
        RustlsAcceptor::from_pem(cert, key).map(Self::Rustls)
    }

    #[cfg(not(feature = "__rustls"))]
    pub fn from_pem(cert: Vec<u8>, key: Vec<u8>) -> io::Result<Self> {
        NativeTlsAcceptor::from_pem(cert, key).map(Self::NativeTls)
    }

    pub fn from_pem_file(
        cert_path: impl AsRef<Path>,
        key_path: impl AsRef<Path>,
    ) -> io::Result<Self> {
        let cert = std::fs::read(cert_path.as_ref())?;
        let key = std::fs::read(key_path.as_ref())?;
        Self::from_pem(cert, key)
    }
}

impl fmt::Debug for TlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "__rustls")]
            Self::Rustls(_) => f.debug_tuple("TlsConnector::Rustls").finish(),

            #[cfg(feature = "native-tls")]
            Self::NativeTls(_) => f.debug_tuple("TlsConnector::NativeTls").finish(),
        }
    }
}

impl fmt::Debug for TlsAcceptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "__rustls")]
            Self::Rustls(_) => f.debug_tuple("TlsAcceptor::Rustls").finish(),

            #[cfg(feature = "native-tls")]
            Self::NativeTls(_) => f.debug_tuple("TlsAcceptor::NativeTls").finish(),
        }
    }
}

pub struct TlsConnectorBuilder {
    pub(super) default_root_certs: bool,
    pub(super) pems: Vec<Vec<u8>>,
    pub(super) alpn_protocols: Vec<String>,
}

impl Default for TlsConnectorBuilder {
    fn default() -> Self {
        Self {
            default_root_certs: true,
            pems: Vec::new(),
            alpn_protocols: Vec::new(),
        }
    }
}

impl TlsConnectorBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enable_default_root_certs(mut self, enable: bool) -> Self {
        self.default_root_certs = enable;
        self
    }

    pub fn add_pem(mut self, cert: Vec<u8>) -> Self {
        self.pems.push(cert);
        self
    }

    pub fn add_pem_from_file<CP>(mut self, cert_path: CP) -> io::Result<Self>
    where
        CP: AsRef<Path>,
    {
        let cert = std::fs::read(cert_path.as_ref())?;
        self.pems.push(cert);
        Ok(self)
    }

    pub fn with_alpn_protocols<I>(mut self, alpn: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        self.alpn_protocols = alpn.into_iter().map(Into::into).collect();
        self
    }

    #[cfg(feature = "__rustls")]
    pub fn build(self) -> io::Result<TlsConnector> {
        Self::build_rustls(self)
    }

    #[cfg(not(feature = "__rustls"))]
    pub fn build(self) -> io::Result<TlsConnector> {
        Self::build_native_tls(self)
    }

    #[cfg(feature = "__rustls")]
    pub fn build_rustls(self) -> io::Result<TlsConnector> {
        Ok(TlsConnector::Rustls(RustlsConnector::build(self)?))
    }

    #[cfg(feature = "native-tls")]
    pub fn build_native_tls(self) -> io::Result<TlsConnector> {
        Ok(TlsConnector::NativeTls(NativeTlsConnector::build(self)?))
    }
}

/// TLS config for client
#[derive(Debug, Clone)]
pub struct ClientTlsConfig {
    pub server_name: String,
    pub connector: TlsConnector,
}

impl ClientTlsConfig {
    pub fn new(server_name: impl Into<String>, connector: impl Into<TlsConnector>) -> Self {
        Self {
            server_name: server_name.into(),
            connector: connector.into(),
        }
    }
}

/// TLS configuration for a server.
#[derive(Clone)]
pub struct ServerTlsConfig {
    pub acceptor: TlsAcceptor,
}

impl ServerTlsConfig {
    pub fn from_pem(cert: Vec<u8>, key: Vec<u8>) -> io::Result<Self> {
        Ok(Self {
            acceptor: TlsAcceptor::from_pem(cert, key)?,
        })
    }

    pub fn from_pem_file<CP, KP>(cert_path: CP, key_path: KP) -> io::Result<Self>
    where
        CP: AsRef<std::path::Path>,
        KP: AsRef<std::path::Path>,
    {
        let cert = std::fs::read(cert_path.as_ref())?;
        let key = std::fs::read(key_path.as_ref())?;
        Self::from_pem(cert, key)
    }
}

impl From<TlsAcceptor> for ServerTlsConfig {
    fn from(acceptor: TlsAcceptor) -> Self {
        Self { acceptor }
    }
}

/// Dials with another maker and runs the TLS handshake over its connections.
///
/// The address type is the inner maker's: `TlsMakeTransport<DefaultMakeTransport>` (the default)
/// dials TCP socket addresses, and a client that composes it with another transport through
/// [`EitherMakeTransport`](super::dial::EitherMakeTransport) keeps that transport's addresses.
#[derive(Debug, Clone)]
pub struct TlsMakeTransport<MkT = DefaultMakeTransport> {
    inner: MkT,
    tls_config: ClientTlsConfig,
}

impl TlsMakeTransport<DefaultMakeTransport> {
    /// TLS over TCP, with the socket configuration `cfg`.
    pub fn new(cfg: Config, tls_config: ClientTlsConfig) -> Self {
        Self::with_transport(DefaultMakeTransport::with_config(cfg), tls_config)
    }
}

impl<MkT> TlsMakeTransport<MkT> {
    /// TLS over the connections of `inner`.
    pub fn with_transport(inner: MkT, tls_config: ClientTlsConfig) -> Self {
        Self { inner, tls_config }
    }

    pub fn inner(&self) -> &MkT {
        &self.inner
    }

    pub fn tls_config(&self) -> &ClientTlsConfig {
        &self.tls_config
    }
}

impl<MkT> MakeTransport for TlsMakeTransport<MkT>
where
    MkT: MakeTransport,
    MkT::Conn: AsyncRead + AsyncWrite + Unpin + Sync,
{
    type Address = MkT::Address;
    type Conn = TlsConn<MkT::Conn>;
    type ReadHalf = OwnedReadHalf<MkT::Conn>;
    type WriteHalf = OwnedWriteHalf<MkT::Conn>;

    async fn make_connection(&self, addr: Self::Address) -> io::Result<Self::Conn> {
        let conn = self.inner.make_connection(addr).await?;
        let peer_addr = conn.peer_addr();
        let stream = self
            .tls_config
            .connector
            .connect(&self.tls_config.server_name, conn)
            .await?;
        Ok(TlsConn { stream, peer_addr })
    }

    fn set_connect_timeout(&mut self, timeout: Option<Duration>) {
        self.inner.set_connect_timeout(timeout);
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.inner.set_read_timeout(timeout);
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.inner.set_write_timeout(timeout);
    }

    /// A TLS connection carries no lifecycle handle of its own (`Handle = ()`), so it is pooled
    /// by the caller and can multiplex, whatever the inner transport reports for its own
    /// connections.
    #[inline]
    fn capabilities(&self, _addr: &Self::Address) -> TransportCapabilities {
        TransportCapabilities::default()
    }
}

type Handshake<C> = Pin<Box<dyn Future<Output = Option<TlsConn<C>>> + Send>>;

/// Runs the TLS handshake on every connection another listener accepts.
///
/// Handshakes run concurrently with accepting, inside the combinator: a slow or hostile client
/// cannot stall the listener, and a connection whose handshake fails is dropped with a debug log,
/// as it would be if the handshake were done by the server itself. The in-flight handshakes are
/// owned by the combinator, not by the future [`accept`](Incoming::accept) returns, so dropping
/// that future loses nothing and the combinator stays cancel safe inside
/// [`EitherIncoming`](super::incoming::EitherIncoming). Once the inner listener reports its end,
/// the handshakes already accepted still complete and are handed out before `accept` reports the
/// end itself.
pub struct TlsIncoming<I: Incoming> {
    inner: I,
    acceptor: TlsAcceptor,
    handshakes: FuturesUnordered<Handshake<I::Conn>>,
    /// The inner listener reported its end; only the in-flight handshakes are left to drain.
    inner_exhausted: bool,
}

impl<I> TlsIncoming<I>
where
    I: Incoming,
{
    /// Wraps the listener `inner`; every connection it accepts goes through `acceptor`.
    pub fn new(inner: I, config: impl Into<ServerTlsConfig>) -> Self {
        Self {
            inner,
            acceptor: config.into().acceptor,
            handshakes: FuturesUnordered::new(),
            inner_exhausted: false,
        }
    }
}

impl<I> fmt::Debug for TlsIncoming<I>
where
    I: Incoming,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsIncoming")
            .field("inner", &self.inner)
            .field("acceptor", &self.acceptor)
            .field("in_flight_handshakes", &self.handshakes.len())
            .field("inner_exhausted", &self.inner_exhausted)
            .finish()
    }
}

impl<I> MakeIncoming for TlsIncoming<I>
where
    I: Incoming,
    I::Conn: AsyncRead + AsyncWrite + Unpin + Sync,
{
    type Incoming = Self;

    async fn make_incoming(self) -> io::Result<Self::Incoming> {
        Ok(self)
    }
}

impl<I> Incoming for TlsIncoming<I>
where
    I: Incoming,
    I::Conn: AsyncRead + AsyncWrite + Unpin + Sync,
{
    type Conn = TlsConn<I::Conn>;

    async fn accept(&mut self) -> io::Result<Option<Self::Conn>> {
        loop {
            let accepted = if self.inner_exhausted {
                // Nothing new can arrive: drain the handshakes still in flight.
                match self.handshakes.next().await {
                    Some(Some(conn)) => return Ok(Some(conn)),
                    // A failed handshake, already logged.
                    Some(None) => continue,
                    None => return Ok(None),
                }
            } else if self.handshakes.is_empty() {
                // Only a new connection can produce output: wait for the listener alone.
                Some(self.inner.accept().await?)
            } else {
                let accept = self.inner.accept();
                let handshake = self.handshakes.next();
                futures::pin_mut!(accept, handshake);
                match future::select(accept, handshake).await {
                    future::Either::Left((conn, _)) => Some(conn?),
                    future::Either::Right((Some(Some(conn)), _)) => return Ok(Some(conn)),
                    // A failed handshake, already logged; or an empty set, which cannot happen
                    // here. Either way, go on accepting.
                    future::Either::Right((_, _)) => None,
                }
            };
            match accepted {
                Some(Some(conn)) => {
                    let peer_addr = conn.peer_addr();
                    let acceptor = self.acceptor.clone();
                    self.handshakes.push(Box::pin(async move {
                        match acceptor.accept(conn).await {
                            Ok(stream) => Some(TlsConn { stream, peer_addr }),
                            Err(err) => {
                                tracing::debug!(
                                    "[VOLO] TLS handshake with {:?} failed: {:?}",
                                    peer_addr,
                                    err
                                );
                                None
                            }
                        }
                    }));
                }
                // The listener is exhausted; the handshakes it already handed over still count.
                Some(None) => self.inner_exhausted = true,
                None => {}
            }
        }
    }
}

#[cfg(all(test, feature = "__tls"))]
mod tests {
    use std::{
        io,
        path::{Path, PathBuf},
        time::Duration,
    };

    use tokio::net::{TcpListener, TcpStream};

    use super::{ServerTlsConfig, TlsConnector, TlsIncoming};
    use crate::net::{conn::Conn, incoming::Incoming};

    /// A listener that hands out one accepted connection and is then exhausted.
    #[derive(Debug)]
    struct Once(Option<Conn>);

    impl Incoming for Once {
        type Conn = Conn;

        async fn accept(&mut self) -> io::Result<Option<Conn>> {
            Ok(self.0.take())
        }
    }

    fn tls_data(file: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/data/tls")
            .join(file)
    }

    /// A connection accepted before the listener ends is handed out once its handshake completes;
    /// only then does `accept` report the end.
    #[tokio::test]
    async fn handshakes_in_flight_survive_the_end_of_the_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let config =
            ServerTlsConfig::from_pem_file(tls_data("server.pem"), tls_data("server.key")).unwrap();
        let mut incoming = TlsIncoming::new(Once(Some(Conn::from(server))), config);

        // The client has not started its handshake: accepting waits for it instead of reporting
        // the end of the listener. The dropped future leaves the handshake in flight.
        let pending = tokio::time::timeout(Duration::from_millis(50), incoming.accept()).await;
        assert!(
            pending.is_err(),
            "accept reported the end while a handshake was in flight"
        );

        let connector = TlsConnector::builder()
            .add_pem_from_file(tls_data("ca.pem"))
            .unwrap()
            .build()
            .unwrap();
        let handshake =
            tokio::spawn(async move { connector.connect("example.com", client).await.map(drop) });
        assert!(incoming.accept().await.unwrap().is_some());
        handshake.await.unwrap().unwrap();
        assert!(incoming.accept().await.unwrap().is_none());
    }
}
