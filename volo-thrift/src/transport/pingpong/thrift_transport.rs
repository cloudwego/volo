use std::sync::{LazyLock, atomic::AtomicUsize};

use pilota::thrift::{ApplicationException, ApplicationExceptionKind};
use pin_project::pin_project;
use tokio::io::{AsyncRead, AsyncWrite};
use volo::net::{
    Addr,
    ext::{AsyncExt, ConnHandle},
};

use crate::{
    ClientError, EntryMessage, ThriftMessage,
    codec::{Decoder, Encoder, MakeCodec},
    context::{ClientContext, ThriftContext},
    transport::{pool::Poolable, should_log},
};

static TRANSPORT_ID_COUNTER: LazyLock<AtomicUsize> = LazyLock::new(|| AtomicUsize::new(0));

#[pin_project]
pub struct ThriftTransport<E: Encoder, D: Decoder, H: ConnHandle> {
    write_half: WriteHalf<E>,
    read_half: ReadHalf<D>,
    /// Lifecycle handle of the underlying connection, taken from the read half before the codec
    /// consumed it.
    handle: H,
}

impl<E, D, H> ThriftTransport<E, D, H>
where
    E: Encoder,
    D: Decoder,
    H: ConnHandle,
{
    pub fn new<MkC, R, W>(read_half: R, write_half: W, make_codec: MkC) -> Self
    where
        MkC: MakeCodec<R, W, Decoder = D, Encoder = E>,
        R: AsyncRead + AsyncExt<Handle = H> + Send + Sync + Unpin + 'static,
        W: AsyncWrite + Send + Sync + Unpin + 'static,
    {
        let id = TRANSPORT_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let handle = read_half.handle();
        let (encoder, decoder) = make_codec.make_codec(read_half, write_half);
        Self {
            read_half: ReadHalf {
                decoder,
                id,
                reusable: true,
            },
            write_half: WriteHalf {
                encoder,
                id,
                reusable: true,
            },
            handle,
        }
    }

    #[allow(dead_code)]
    pub fn split(self) -> (ReadHalf<D>, WriteHalf<E>) {
        (self.read_half, self.write_half)
    }
}

impl<E, D, H> ThriftTransport<E, D, H>
where
    E: Encoder,
    D: Decoder,
    H: ConnHandle,
{
    pub async fn send<A, Req, Resp>(
        &mut self,
        cx: &mut ClientContext<A>,
        msg: ThriftMessage<Req>,
        oneway: bool,
    ) -> Result<Option<ThriftMessage<Resp>>, ClientError>
    where
        A: Addr,
        Req: EntryMessage,
        Resp: EntryMessage,
    {
        self.write_half.send(cx, msg).await?;
        if oneway {
            return Ok(None);
        }
        self.read_half.try_next(cx).await
    }

    /// The lifecycle handle of the underlying connection.
    pub const fn handle(&self) -> &H {
        &self.handle
    }
}

pub struct ReadHalf<D> {
    decoder: D,
    reusable: bool,
    id: usize,
}

impl<D> ReadHalf<D>
where
    D: Decoder,
{
    pub async fn try_next<A, T>(
        &mut self,
        cx: &mut ClientContext<A>,
    ) -> Result<Option<ThriftMessage<T>>, ClientError>
    where
        A: Addr,
        T: EntryMessage,
    {
        let thrift_msg = self.decoder.decode(cx).await.map_err(|e| {
            let mut e = e;
            e.append_msg(&format!(", cx: {cx:?}"));
            if should_log(&e) {
                tracing::error!("[VOLO] transport[{}] decode error: {}", self.id, e);
            }
            e
        })?;

        if let Some(ThriftMessage { meta, .. }) = &thrift_msg {
            if meta.seq_id != cx.seq_id {
                tracing::error!(
                    "[VOLO] transport[{}] seq_id not match: {} != {}, cx: {:?}",
                    self.id,
                    meta.seq_id,
                    cx.seq_id,
                    cx,
                );
                return Err(ClientError::Application(ApplicationException::new(
                    ApplicationExceptionKind::BAD_SEQUENCE_ID,
                    format!("seq_id not match, cx: {cx:?}"),
                )));
            }
        };
        Ok(thrift_msg)
    }
}

pub struct WriteHalf<E> {
    encoder: E,
    reusable: bool,
    id: usize,
}

impl<E> WriteHalf<E>
where
    E: Encoder,
{
    pub async fn send<T: EntryMessage>(
        &mut self,
        cx: &mut impl ThriftContext,
        msg: ThriftMessage<T>,
    ) -> Result<(), ClientError> {
        self.encoder.encode(cx, msg).await.map_err(|mut e| {
            e.append_msg(&format!(", rpcinfo: {:?}", cx.rpc_info()));
            if should_log(&e) {
                tracing::error!("[VOLO] transport[{}] encode error: {:?}", self.id, e);
            }
            e
        })?;

        Ok(())
    }
}

impl<E, D, H> Poolable for ThriftTransport<E, D, H>
where
    E: Encoder,
    D: Decoder,
    H: ConnHandle,
{
    async fn reusable(&self) -> bool {
        // An inconsistent maker must not put a self-pooling connection into the outer pool.
        // Reusability is a predicate; only a completed RPC may recycle the connection.
        if self.handle.manages_own_pool() {
            return false;
        }

        self.read_half.reusable
            && self.write_half.reusable
            && !self.read_half.decoder.is_closed().await
            && !self.write_half.encoder.is_closed().await
    }
}
