use std::{io, marker::PhantomData};

use motore::{
    layer::Layer,
    service::{Service, UnaryService},
};
use volo::net::{
    dial::{MakeTransport, TransportCapabilities},
    ext::{AsyncExt, ConnHandle},
};

use crate::{
    EntryMessage, ThriftMessage,
    codec::MakeCodec,
    context::ClientContext,
    protocol::TMessageType,
    transport::{
        dial::{Acquire, DialCapabilities, TransportAcquirer},
        fallback::{Fallback, FallbackAcquireLayer, FallbackAcquirer},
        pingpong::thrift_transport::ThriftTransport,
        pool::{Config, Ver},
    },
};

#[derive(Clone)]
pub struct MakeClientTransport<MkT, MkC>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf>,
{
    make_transport: MkT,
    make_codec: MkC,
}

impl<MkT, MkC> MakeClientTransport<MkT, MkC>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf>,
{
    #[allow(unused)]
    #[inline]
    pub fn new(make_transport: MkT, make_codec: MkC) -> Self {
        Self {
            make_transport,
            make_codec,
        }
    }
}

impl<MkT, MkC> UnaryService<MkT::Address> for MakeClientTransport<MkT, MkC>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
{
    type Response =
        ThriftTransport<MkC::Encoder, MkC::Decoder, <MkT::ReadHalf as AsyncExt>::Handle>;
    type Error = io::Error;

    #[inline]
    async fn call(&self, target: MkT::Address) -> Result<Self::Response, Self::Error> {
        let make_transport = self.make_transport.clone();
        let (rh, wh) = make_transport.make_transport(target).await?;
        Ok(ThriftTransport::new(rh, wh, self.make_codec.clone()))
    }
}

impl<MkT, MkC> DialCapabilities<MkT::Address> for MakeClientTransport<MkT, MkC>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf>,
{
    #[inline]
    fn capabilities(&self, addr: &MkT::Address) -> TransportCapabilities {
        self.make_transport.capabilities(addr)
    }
}

/// The acquirer of a ping-pong client: the single-address acquirer under the address fallback.
type ClientAcquirer<MkT, MkC> = FallbackAcquirer<
    TransportAcquirer<MakeClientTransport<MkT, MkC>, <MkT as MakeTransport>::Address>,
    <MkT as MakeTransport>::Address,
>;

pub struct Client<Resp, MkT, MkC>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
{
    acquirer: ClientAcquirer<MkT, MkC>,
    _marker: PhantomData<Resp>,
}

impl<Resp, MkT, MkC> Clone for Client<Resp, MkT, MkC>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
{
    fn clone(&self) -> Self {
        Self {
            acquirer: self.acquirer.clone(),
            _marker: self._marker,
        }
    }
}

impl<Resp, MkT, MkC> Client<Resp, MkT, MkC>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
{
    pub fn new(make_transport: MkT, pool_cfg: Option<Config>, make_codec: MkC) -> Self {
        let make_transport = MakeClientTransport::new(make_transport, make_codec);
        let acquirer =
            FallbackAcquireLayer::new(None).layer(TransportAcquirer::new(make_transport, pool_cfg));
        Client {
            acquirer,
            _marker: PhantomData,
        }
    }

    /// Falls back to another address when no transport to the primary can be acquired; see
    /// [`ClientBuilder::with_fallback`](crate::client::ClientBuilder::with_fallback).
    pub(crate) fn with_fallback(self, fallback: Option<Fallback<MkT::Address>>) -> Self {
        Client {
            acquirer: FallbackAcquireLayer::new(fallback).layer(self.acquirer.into_inner()),
            _marker: self._marker,
        }
    }
}

impl<Req, Resp, MkT, MkC> Service<ClientContext<MkT::Address>, ThriftMessage<Req>>
    for Client<Resp, MkT, MkC>
where
    Req: Send + 'static + EntryMessage,
    Resp: EntryMessage + Sync,
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
{
    type Response = Option<ThriftMessage<Resp>>;

    type Error = crate::ClientError;

    #[inline]
    async fn call(
        &self,
        cx: &mut ClientContext<MkT::Address>,
        req: ThriftMessage<Req>,
    ) -> Result<Self::Response, Self::Error> {
        let oneway = cx.message_type == TMessageType::OneWay;
        // Acquire happens before `send`, and so does any address fallback: the acquirer is the
        // only thing that may try another address, and it never sees the request.
        let mut acquired = self.acquirer.acquire(cx, Ver::PingPong).await?;
        let resp = acquired.transport_mut().send(cx, req, oneway).await;
        if let Ok(None) = resp {
            if !oneway {
                return Err(crate::ClientError::Transport(
                    pilota::thrift::TransportException::from(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!(
                            "an unexpected end of file from server, rpc_info: {:?}",
                            cx.rpc_info
                        ),
                    )),
                ));
            }
        }
        // Only a completed call keeps its connection. A failed call can leave data in the
        // transport's send buffer (for example after a persistent shmipc QueueFull), so it drops
        // the connection instead, as does a call cancelled by an outer timeout; a transport that
        // pools connections itself closes a dropped connection that was not recycled.
        if resp.is_ok() {
            let handle = acquired.transport().handle();
            if handle.manages_own_pool() {
                handle.recycle().await;
            } else if cx.transport.should_reuse {
                acquired.reuse().await;
            }
        }

        resp
    }
}

#[cfg(test)]
mod tests {
    //! The lifecycle obligations of the pingpong client towards a transport that pools
    //! connections itself, checked without a real transport: recycle exactly once after a
    //! completed call, never after a failure, and drop every IO object when a call is cancelled,
    //! which is what such a transport relies on to close an unfinished connection.

    use std::{
        cell::RefCell,
        io,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll},
        time::Duration,
    };

    use bytes::Bytes;
    use motore::service::Service;
    use pilota::thrift::{
        ApplicationException, ApplicationExceptionKind, TMessageType, ThriftException,
    };
    use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf, Ready};
    use volo::{
        context::{Context as _, Role, RpcInfo},
        net::{
            conn::Connection,
            dial::{MakeTransport, TransportCapabilities},
            ext::{AsyncExt, ConnHandle},
        },
    };

    use super::Client;
    use crate::{
        EntryMessage, ThriftMessage,
        codec::{Decoder, Encoder, MakeCodec},
        context::{ClientContext, Config, ServerContext, ThriftContext},
    };

    /// How the scripted transport and codec behave for one call.
    #[derive(Clone, Copy)]
    enum Mode {
        Reply,
        SendError,
        DecodeError,
        Eof,
        PendingReceive,
        PendingRecycle,
    }

    struct State {
        mode: Mode,
        recycles_started: AtomicUsize,
        recycles_completed: AtomicUsize,
        dropped_io: AtomicUsize,
    }

    /// One IO half. Dropping it is what a transport relies on for cleanup, so it is counted.
    struct Io(Arc<State>);

    impl Drop for Io {
        fn drop(&mut self) {
            self.0.dropped_io.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl AsyncRead for Io {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for Io {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncExt for Io {
        type Handle = Handle;

        async fn ready(&self, _: Interest) -> io::Result<Ready> {
            Ok(Ready::READABLE)
        }

        fn handle(&self) -> Handle {
            Handle(self.0.clone())
        }
    }

    /// The handle of a transport that pools connections itself.
    struct Handle(Arc<State>);

    impl ConnHandle for Handle {
        fn manages_own_pool(&self) -> bool {
            true
        }

        fn supports_multiplex(&self) -> bool {
            false
        }

        async fn recycle(&self) {
            self.0.recycles_started.fetch_add(1, Ordering::Relaxed);
            if matches!(self.0.mode, Mode::PendingRecycle) {
                std::future::pending::<()>().await;
            }
            self.0.recycles_completed.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct Conn(Io, Io);

    impl Connection for Conn {
        type Address = String;
        type ReadHalf = Io;
        type WriteHalf = Io;

        fn peer_addr(&self) -> Option<String> {
            None
        }

        fn into_split(self) -> (Io, Io) {
            (self.0, self.1)
        }
    }

    #[derive(Clone)]
    struct Transport(Arc<State>);

    impl MakeTransport for Transport {
        type Address = String;
        type Conn = Conn;
        type ReadHalf = Io;
        type WriteHalf = Io;

        async fn make_connection(&self, _: String) -> io::Result<Conn> {
            Ok(Conn(Io(self.0.clone()), Io(self.0.clone())))
        }

        fn set_connect_timeout(&mut self, _: Option<Duration>) {}

        fn set_read_timeout(&mut self, _: Option<Duration>) {}

        fn set_write_timeout(&mut self, _: Option<Duration>) {}

        fn capabilities(&self, _: &String) -> TransportCapabilities {
            TransportCapabilities {
                manages_own_pool: true,
                supports_multiplex: false,
            }
        }
    }

    /// A codec whose outcome is scripted by the mode, so no bytes have to be valid Thrift.
    #[derive(Clone)]
    struct Codec;

    struct Writer(Io);

    struct Reader(Io);

    impl MakeCodec<Io, Io> for Codec {
        type Decoder = Reader;
        type Encoder = Writer;

        fn make_codec(&self, reader: Io, writer: Io) -> (Writer, Reader) {
            (Writer(writer), Reader(reader))
        }
    }

    impl Encoder for Writer {
        async fn encode<Req, Cx>(
            &mut self,
            _: &mut Cx,
            _: ThriftMessage<Req>,
        ) -> Result<(), ThriftException>
        where
            Req: Send + EntryMessage,
            Cx: ThriftContext,
        {
            match self.0.0.mode {
                Mode::SendError => {
                    Err(io::Error::new(io::ErrorKind::ConnectionReset, "send failed").into())
                }
                _ => Ok(()),
            }
        }
    }

    impl Decoder for Reader {
        async fn decode<Msg, Cx>(
            &mut self,
            _: &mut Cx,
        ) -> Result<Option<ThriftMessage<Msg>>, ThriftException>
        where
            Msg: Send + EntryMessage,
            Cx: ThriftContext,
        {
            match self.0.0.mode {
                Mode::Eof => Ok(None),
                Mode::DecodeError => {
                    Err(io::Error::new(io::ErrorKind::ConnectionReset, "decode failed").into())
                }
                Mode::PendingReceive => std::future::pending().await,
                // A decoded reply; that it carries an exception is the application's business.
                _ => Ok(Some(ThriftMessage::mk_server_resp(
                    &ServerContext::<std::net::SocketAddr>::default(),
                    Err(ApplicationException::new(
                        ApplicationExceptionKind::UNKNOWN,
                        "a decoded reply",
                    )),
                ))),
            }
        }
    }

    /// Runs one call in `mode` and checks that both IO halves are gone afterwards.
    async fn exercise(mode: Mode, oneway: bool) -> Arc<State> {
        let state = Arc::new(State {
            mode,
            recycles_started: AtomicUsize::new(0),
            recycles_completed: AtomicUsize::new(0),
            dropped_io: AtomicUsize::new(0),
        });
        let client: Client<Bytes, _, _> = Client::new(Transport(state.clone()), None, Codec);

        let mut cx = ClientContext::<String>::new(
            0,
            RpcInfo::<Config, String>::with_role(Role::Client),
            if oneway {
                TMessageType::OneWay
            } else {
                TMessageType::Call
            },
        );
        cx.rpc_info_mut()
            .callee_mut()
            .set_address("peer".to_owned());
        let req = ThriftMessage::mk_client_msg(&cx, Bytes::new());

        let mut call = Box::pin(metainfo::METAINFO.scope(
            RefCell::new(metainfo::MetaInfo::default()),
            client.call(&mut cx, req),
        ));
        match mode {
            Mode::PendingReceive | Mode::PendingRecycle => {
                assert!(futures::poll!(&mut call).is_pending());
                drop(call);
            }
            Mode::Reply => assert!(call.await.is_ok()),
            _ => assert!(call.await.is_err()),
        }

        assert_eq!(
            state.dropped_io.load(Ordering::Relaxed),
            2,
            "both IO halves are dropped once the call is over"
        );
        state
    }

    #[tokio::test]
    async fn completed_calls_recycle_the_connection_once() {
        for oneway in [false, true] {
            let state = exercise(Mode::Reply, oneway).await;
            assert_eq!(state.recycles_started.load(Ordering::Relaxed), 1);
            assert_eq!(state.recycles_completed.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn failed_and_cancelled_calls_drop_the_connection_without_recycling() {
        for mode in [
            Mode::SendError,
            Mode::DecodeError,
            Mode::Eof,
            Mode::PendingReceive,
        ] {
            let state = exercise(mode, false).await;
            assert_eq!(
                state.recycles_started.load(Ordering::Relaxed),
                0,
                "a connection whose call did not complete is dropped, never recycled"
            );
        }
    }

    #[tokio::test]
    async fn cancelling_a_recycle_still_drops_the_connection() {
        let state = exercise(Mode::PendingRecycle, false).await;
        assert_eq!(state.recycles_started.load(Ordering::Relaxed), 1);
        assert_eq!(state.recycles_completed.load(Ordering::Relaxed), 0);
    }
}
