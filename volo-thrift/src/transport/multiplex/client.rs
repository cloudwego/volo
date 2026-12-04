use std::{io, marker::PhantomData};

use motore::{
    layer::Layer,
    service::{Service, UnaryService},
};
use volo::net::dial::{MakeTransport, TransportCapabilities};

use crate::{
    ClientError, EntryMessage, ThriftMessage,
    codec::MakeCodec,
    context::ClientContext,
    protocol::TMessageType,
    transport::{
        dial::{Acquire, DialCapabilities, TransportAcquirer},
        fallback::{Fallback, FallbackAcquireLayer, FallbackAcquirer},
        multiplex::thrift_transport::ThriftTransport,
        pool::{Config, Ver},
    },
};

pub struct MakeClientTransport<MkT, MkC, Resp>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf>,
{
    make_transport: MkT,
    make_codec: MkC,
    _phantom: PhantomData<fn() -> Resp>,
}

impl<MkT: MakeTransport, MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf>, Resp> Clone
    for MakeClientTransport<MkT, MkC, Resp>
{
    fn clone(&self) -> Self {
        Self {
            make_transport: self.make_transport.clone(),
            make_codec: self.make_codec.clone(),
            _phantom: PhantomData,
        }
    }
}

impl<MkT, MkC, Resp> MakeClientTransport<MkT, MkC, Resp>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf>,
{
    #[allow(unused)]
    pub fn new(make_transport: MkT, make_codec: MkC) -> Self {
        Self {
            make_transport,
            make_codec,
            _phantom: PhantomData,
        }
    }
}

impl<MkT, MkC, Resp> UnaryService<MkT::Address> for MakeClientTransport<MkT, MkC, Resp>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
    Resp: EntryMessage + Send + 'static,
{
    type Response = ThriftTransport<MkC::Encoder, Resp>;
    type Error = io::Error;

    async fn call(&self, target: MkT::Address) -> Result<Self::Response, Self::Error> {
        if !self.make_transport.capabilities(&target).supports_multiplex {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "transport does not support multiplex",
            ));
        }
        let make_transport = self.make_transport.clone();
        let (rh, wh) = make_transport.make_transport(target.clone()).await?;
        Ok(ThriftTransport::new(
            rh,
            wh,
            self.make_codec.clone(),
            target,
        ))
    }
}

impl<MkT, MkC, Resp> DialCapabilities<MkT::Address> for MakeClientTransport<MkT, MkC, Resp>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf>,
{
    #[inline]
    fn capabilities(&self, addr: &MkT::Address) -> TransportCapabilities {
        self.make_transport.capabilities(addr)
    }
}

/// The acquirer of a multiplex client: the single-address acquirer under the address fallback.
type ClientAcquirer<MkT, MkC, Resp> = FallbackAcquirer<
    TransportAcquirer<MakeClientTransport<MkT, MkC, Resp>, <MkT as MakeTransport>::Address>,
    <MkT as MakeTransport>::Address,
>;

pub struct Client<Resp, MkT, MkC>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
    Resp: EntryMessage + Send + 'static,
{
    acquirer: ClientAcquirer<MkT, MkC, Resp>,
    _marker: PhantomData<Resp>,
}

impl<Resp, MkT, MkC> Clone for Client<Resp, MkT, MkC>
where
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
    Resp: EntryMessage + Send + 'static,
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
    Resp: EntryMessage + Send + 'static,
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
    Resp: EntryMessage + Send + 'static + Sync,
    MkT: MakeTransport,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
{
    type Response = Option<ThriftMessage<Resp>>;

    type Error = ClientError;

    async fn call(
        &self,
        cx: &mut ClientContext<MkT::Address>,
        req: ThriftMessage<Req>,
    ) -> Result<Self::Response, Self::Error> {
        let oneway = cx.message_type == TMessageType::OneWay;
        // Acquire happens before `send`, and so does any address fallback: the acquirer is the
        // only thing that may try another address, and it never sees the request. A transport
        // that cannot multiplex is rejected before dialing (which is one way a fallback is
        // taken), and every self-pooling transport volo ships is one of those, so what is
        // acquired here is a pooled lease.
        let acquired = self.acquirer.acquire(cx, Ver::Multiplex).await?;
        let resp = acquired.transport().send(cx, req, oneway).await;
        if let Ok(None) = resp {
            if !oneway {
                return Err(ClientError::Transport(
                    pilota::thrift::TransportException::from(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("an unexpected end of file from server, cx: {cx:?}"),
                    )),
                ));
            }
        }
        if cx.transport.should_reuse && resp.is_ok() {
            acquired.reuse().await;
        }
        resp
    }
}
