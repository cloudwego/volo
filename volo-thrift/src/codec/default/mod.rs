//! The default codec implementation.
//!
//! We use some internal traits such as [`ZeroCopyEncoder`] and [`ZeroCopyDecoder`] to
//! make the implementation more flexible, which is not desired to be used by others, so
//! we don't provide backward compatibility for them.
//!
//! The main entrypoint is [`DefaultMakeCodec`] which receives [`MakeZeroCopyCodec`], and
//! then creates [`DefaultEncoder`] and [`DefaultDecoder`].
//!
//! [`DefaultMakeCodec`] implements [`MakeCodec`] which is used by [`crate::server::Server`] and
//! [`crate::client::Client`].
//!
//! We make this mod public for those who want to implement their own codec and want to
//! reuse some of the components.
//!
//! The default codec contains some private protocols, such as [`TTHeader`][TTHeader], which can
//! only be used between [`Volo`][Volo] and [`Kitex`][Kitex] services (currently). If you want to
//! use the standard thrift transport protocol, you can disable [`TTHeader`][TTHeader] and use
//! [`Framed`][Framed] instead.
//!
//! Currently, the default codec protocol is `TTHeader<Framed<Binary>>`.
//!
//! Note: The default implementation of codec assumes that the transport and protocol won't change
//! across a connection.
//!
//! [Volo]: https://github.com/cloudwego/volo
//! [Kitex]: https://github.com/cloudwego/kitex
//! [TTHeader]: https://www.cloudwego.io/docs/kitex/reference/transport_protocol_ttheader/
//! [Framed]: https://github.com/apache/thrift/blob/master/doc/specs/thrift-rpc.md#framed-vs-unframed-transport
use std::future::Future;

use bytes::{Bytes, BytesMut};
use linkedbytes::LinkedBytes;
use pilota::thrift::ThriftException;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest};
use volo::{net::ext::AsyncExt, util::buf_reader::BufReader};

use self::{framed::MakeFramedCodec, thrift::MakeThriftCodec, ttheader::MakeTTHeaderCodec};
use super::{Decoder, Encoder, MakeCodec};
use crate::{EntryMessage, ThriftMessage, context::ThriftContext};

pub mod framed;
pub mod multiservice;
pub mod thrift;
pub mod ttheader;

/// Independent receive storage. A returned Bytes can outlive the decoder or
/// subsequent reads; only storage no longer owned by a response is reclaimed.
#[derive(Default)]
struct DecodeBuffer {
    buffer: BytesMut,
}

impl Clone for DecodeBuffer {
    fn clone(&self) -> Self {
        // A cloned decoder starts with its own connection-local scratch space.
        Self::default()
    }
}

impl DecodeBuffer {
    async fn read<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut BufReader<R>,
        size: usize,
    ) -> std::io::Result<Bytes> {
        // Retention is bounded independently of accepted frame sizes. Larger
        // frames retain the existing one-shot allocation behavior.
        const MAX_RETAINED: usize = framed::DEFAULT_MAX_FRAME_SIZE as usize;
        let mut temporary;
        let buffer = if size <= MAX_RETAINED {
            self.buffer.clear();
            if !self.buffer.try_reclaim(size) {
                self.buffer = BytesMut::with_capacity(size);
            }
            &mut self.buffer
        } else {
            temporary = BytesMut::with_capacity(size);
            &mut temporary
        };
        let mut limited = reader.take(size as u64);
        while buffer.len() < size {
            match limited.read_buf(buffer).await {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "early eof",
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(buffer.split().freeze())
    }
}

#[cfg(feature = "shmipc")]
const SHMIPC_DECODE_BUFFER_CAPACITY: usize = 512;

/// Trait for encoding a [`ThriftMessage`] in place.
///
/// [`ZeroCopyEncoder`] tries to encode a message without copying large data taking the advantage
/// of [`LinkedBytes`], which can insert a [`Bytes`] into the middle of a [`bytes::BytesMut`] and
/// uses writev.
///
/// The recommended length threshold to use `LinkedBytes::insert` is 4KB.
pub trait ZeroCopyEncoder: Send + Sync + 'static {
    /// `encode` can rely on the `cx` to get some information such as the protocol detected by
    /// the decoder.
    fn encode<Msg: Send + EntryMessage, Cx: ThriftContext>(
        &mut self,
        cx: &mut Cx,
        linked_bytes: &mut LinkedBytes,
        msg: ThriftMessage<Msg>,
    ) -> Result<(), ThriftException>;

    /// `size` should return the exact size of the encoded message, as we will pre-allocate
    /// a buffer for the encoded message.
    ///
    /// To avoid the overhead of calculating the size again in the `encode` method, the
    /// implementation can cache the size in the struct.
    ///
    /// The returned value is (real_size, recommended_malloc_size).
    fn size<Msg: Send + EntryMessage, Cx: ThriftContext>(
        &mut self,
        cx: &mut Cx,
        msg: &ThriftMessage<Msg>,
    ) -> Result<(usize, usize), ThriftException>;
}

/// Trait for decoding a [`ThriftMessage`] in place.
///
/// [`ZeroCopyDecoder`] tries to decode a message without copying large data, so the [`Bytes`] in
/// the `decode` method is not designed to be reused, and the implementation can use
/// `Bytes::split_to` to get a [`Bytes`] and hand it to the user directly.
pub trait ZeroCopyDecoder: Send + Sync + 'static {
    /// If the outer decoder is framed, it can reads all the payload into a [`Bytes`] and
    /// call this function for better performance.
    fn decode<Msg: Send + EntryMessage, Cx: ThriftContext>(
        &mut self,
        cx: &mut Cx,
        bytes: &mut Bytes,
    ) -> Result<Option<ThriftMessage<Msg>>, ThriftException>;

    /// The [`DefaultDecoder`] will always call `decode_async`, so the most outer decoder
    /// must implement this function.
    fn decode_async<
        Msg: Send + EntryMessage,
        Cx: ThriftContext,
        R: AsyncRead + Unpin + Send + Sync,
    >(
        &mut self,
        cx: &mut Cx,
        reader: &mut BufReader<R>,
    ) -> impl Future<Output = Result<Option<ThriftMessage<Msg>>, ThriftException>> + Send;
}

/// [`MakeZeroCopyCodec`] is used to create a [`ZeroCopyEncoder`] and a [`ZeroCopyDecoder`].
///
/// This is the main entrypoint for [`DefaultMakeCodec`].
pub trait MakeZeroCopyCodec: Clone + Send + 'static {
    type Encoder: ZeroCopyEncoder;
    type Decoder: ZeroCopyDecoder;

    fn make_codec(&self) -> (Self::Encoder, Self::Decoder);
}

pub struct DefaultEncoder<E, W> {
    encoder: E,
    writer: W,
    linked_bytes: LinkedBytes,
}

impl<E: ZeroCopyEncoder, W: AsyncWrite + AsyncExt + Unpin + Send + Sync + 'static> Encoder
    for DefaultEncoder<E, W>
{
    fn into_stream_writer(self) -> Result<Box<dyn super::StreamWrite>, Self> {
        Ok(Box::new(self.writer))
    }

    #[inline]
    async fn encode<Req: Send + EntryMessage, Cx: ThriftContext>(
        &mut self,
        cx: &mut Cx,
        msg: ThriftMessage<Req>,
    ) -> Result<(), ThriftException> {
        cx.stats_mut().record_encode_start_at();

        // first, we need to get the size of the message
        let (real_size, malloc_size) = self.encoder.size(cx, &msg)?;
        tracing::trace!(
            "[VOLO] codec encode message real size: {}, malloc size: {}",
            real_size,
            malloc_size
        );
        cx.stats_mut().set_write_size(real_size);

        // reset on entry as well, so we always start from a clean buffer even
        // if the previous encode on this (possibly multiplexed, cross-request
        // reused) encoder bailed out early. Some paths (e.g. the `size(..)?`
        // above) can return before reaching the reset after the write, leaving
        // stale nodes behind; resetting on entry guarantees a clean start
        // regardless of how the previous call exited. This is the fix for the
        // multiplex panic in #222 (commit f05a888).
        self.linked_bytes.reset();
        // then we reserve the size of the message in the linked bytes
        self.linked_bytes.reserve(malloc_size);
        // after that, we encode the message into the linked bytes
        let mut write_result: Result<(), ThriftException> = self
            .encoder
            .encode(cx, &mut self.linked_bytes, msg)
            .inspect_err(|_| {
                // record the error time
                cx.stats_mut().record_encode_end_at();
            });
        if write_result.is_ok() {
            // encode end is also write start
            cx.stats_mut().record_encode_end_write_start();

            // Small messages are contiguous. Only assemble iovecs when the
            // protocol inserted separate zero-copy segments.
            write_result = if self.linked_bytes.iter_list().next().is_none() {
                self.writer.write_all(self.linked_bytes.bytes()).await
            } else {
                self.linked_bytes.write_all_vectored(&mut self.writer).await
            }
            .map_err(Into::into);
        }
        if write_result.is_ok() {
            write_result = self.writer.flush().await.map_err(Into::into);
        }

        // put write end here so we can also record the time of encode error
        cx.stats_mut().record_write_end_at();

        // reset here (rather than only at the start of the next encode) so the
        // zero-copy Bytes/FastStr references inserted for large fields are
        // dropped as soon as the write completes, releasing their memory
        // without waiting for the next request on this connection.
        self.linked_bytes.reset();

        match write_result {
            Ok(()) => Ok(()),
            Err(mut e) => {
                let msg = format!(
                    ", cx: {:?}, encode real size: {}, malloc size: {}",
                    cx.rpc_info(),
                    real_size,
                    malloc_size
                );
                e.append_msg(&msg);
                tracing::warn!("[VOLO] thrift codec encode message error: {}", e);
                Err(e)
            }
        }
        // write_result
    }

    async fn is_closed(&self) -> bool {
        match self
            .writer
            .ready(Interest::READABLE | Interest::WRITABLE)
            .await
        {
            Ok(ready) => ready.is_read_closed() || ready.is_write_closed(),
            Err(e) => {
                tracing::debug!("[VOLO] thrift codec write half ready error: {}", e);
                true
            }
        }
    }

    #[cfg(feature = "shmipc")]
    fn shmipc_helper(&self) -> volo::net::shmipc::ShmipcHelper {
        self.writer.shmipc_helper()
    }
}

pub struct DefaultDecoder<D, R> {
    decoder: D,
    reader: BufReader<R>,
}

impl<D: ZeroCopyDecoder, R: AsyncRead + AsyncExt + Unpin + Send + Sync + 'static> Decoder
    for DefaultDecoder<D, R>
{
    async fn probe_ttstream(&mut self) -> Result<bool, std::io::Error> {
        let prefix = self.reader.fill_buf().await?;
        if prefix.is_empty() {
            return Ok(false);
        }
        // A known mismatch needs no more input. No bytes are consumed here.
        if prefix.len() >= 6 && prefix[4..6] != [0x10, 0] {
            return Ok(false);
        }
        match self.reader.fill_buf_at_least(8).await {
            Ok(prefix) => Ok(crate::transport::ttstream::frame::matches_prefix(prefix)),
            Err(error)
                if error.kind() == std::io::ErrorKind::InvalidData
                    || error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
    fn into_stream_reader(self) -> Result<Box<dyn super::StreamRead>, Self> {
        Ok(Box::new(self.reader))
    }

    #[inline]
    async fn decode<Msg: Send + EntryMessage, Cx: ThriftContext>(
        &mut self,
        cx: &mut Cx,
    ) -> Result<Option<ThriftMessage<Msg>>, ThriftException> {
        let buf = match self.reader.fill_buf().await {
            Ok(buf) => buf,
            Err(e) => {
                #[cfg(feature = "shmipc")]
                {
                    if e.kind() == std::io::ErrorKind::UnexpectedEof
                        && self.shmipc_helper().available()
                    {
                        tracing::trace!(
                            "[VOLO] thrift codec decode message EOF (shmipc), rpcinfo: {:?}",
                            cx.rpc_info()
                        );
                        return Ok(None);
                    }
                }
                return Err(e.into());
            }
        };

        if buf.is_empty() {
            tracing::trace!(
                "[VOLO] thrift codec decode message EOF, rpcinfo: {:?}",
                cx.rpc_info()
            );
            return Ok(None);
        }

        let start = std::time::Instant::now();
        cx.stats_mut().record_decode_start_read_start();

        tracing::trace!(
            "[VOLO] codec decode message received: {:?}",
            self.reader.buffer()
        );

        // simply call the inner `decode_async`
        let res = self.decoder.decode_async(cx, &mut self.reader).await;

        let end = std::time::Instant::now();
        cx.stats_mut().record_decode_end_at();
        tracing::trace!("[VOLO] thrift codec decode message cost: {:?}", end - start);

        res
    }

    #[cfg(feature = "shmipc")]
    fn shmipc_helper(&self) -> volo::net::shmipc::ShmipcHelper {
        self.reader.shmipc_helper()
    }
}

/// `MkZC` is a shorthand for [`MakeZeroCopyCodec`].
#[derive(Clone)]
pub struct DefaultMakeCodec<MkZC: MakeZeroCopyCodec> {
    make_zero_copy_codec: MkZC,
}

impl DefaultMakeCodec<MakeFramedCodec<MakeThriftCodec>> {
    pub fn framed() -> Self {
        DefaultMakeCodec::new(framed::MakeFramedCodec::new(
            thrift::MakeThriftCodec::default(),
        ))
    }
}

impl DefaultMakeCodec<MakeTTHeaderCodec<MakeFramedCodec<MakeThriftCodec>>> {
    pub fn ttheader_framed() -> Self {
        DefaultMakeCodec::new(ttheader::MakeTTHeaderCodec::new(
            framed::MakeFramedCodec::new(thrift::MakeThriftCodec::default()),
        ))
    }
}

impl DefaultMakeCodec<MakeThriftCodec> {
    pub fn buffered() -> Self {
        DefaultMakeCodec::new(thrift::MakeThriftCodec::default())
    }
}

impl<MkZC: MakeZeroCopyCodec> DefaultMakeCodec<MkZC> {
    /// `make_zero_copy_codec` should implement [`MakeZeroCopyCodec`], which will be used to create
    /// the inner [`ZeroCopyEncoder`] and [`ZeroCopyDecoder`].
    pub fn new(make_zero_copy_codec: MkZC) -> Self {
        Self {
            make_zero_copy_codec,
        }
    }
}

impl Default for DefaultMakeCodec<MakeTTHeaderCodec<MakeFramedCodec<MakeThriftCodec>>> {
    fn default() -> Self {
        // TTHeader<Framed<Thrift>>
        Self::new(ttheader::MakeTTHeaderCodec::new(
            framed::MakeFramedCodec::new(thrift::MakeThriftCodec::default()),
        ))
    }
}

impl<MkZC, R, W> MakeCodec<R, W> for DefaultMakeCodec<MkZC>
where
    MkZC: MakeZeroCopyCodec,
    R: AsyncRead + AsyncExt + Unpin + Send + Sync + 'static,
    W: AsyncWrite + AsyncExt + Unpin + Send + Sync + 'static,
{
    type Encoder = DefaultEncoder<MkZC::Encoder, W>;
    type Decoder = DefaultDecoder<MkZC::Decoder, R>;

    #[inline]
    fn supports_streaming(&self) -> bool {
        true
    }

    fn supports_buffered(&self) -> bool {
        true
    }

    fn make_codec_from_buffered(
        &self,
        reader: BufReader<R>,
        writer: W,
    ) -> Result<(Self::Encoder, Self::Decoder), std::io::Error> {
        Ok(self.make_buffered(reader, writer))
    }

    fn make_codec(&self, reader: R, writer: W) -> (Self::Encoder, Self::Decoder) {
        #[cfg(feature = "shmipc")]
        let reader = if reader.is_shmipc() {
            BufReader::with_capacity(SHMIPC_DECODE_BUFFER_CAPACITY, reader)
        } else {
            BufReader::new(reader)
        };
        #[cfg(not(feature = "shmipc"))]
        let reader = BufReader::new(reader);

        self.make_buffered(reader, writer)
    }
}

impl<MkZC: MakeZeroCopyCodec> DefaultMakeCodec<MkZC> {
    fn make_buffered<R, W>(
        &self,
        reader: BufReader<R>,
        writer: W,
    ) -> (
        DefaultEncoder<MkZC::Encoder, W>,
        DefaultDecoder<MkZC::Decoder, R>,
    ) {
        let (encoder, decoder) = self.make_zero_copy_codec.make_codec();
        (
            DefaultEncoder {
                encoder,
                writer,
                linked_bytes: LinkedBytes::new(),
            },
            DefaultDecoder { decoder, reader },
        )
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "shmipc")]
    use std::{
        cell::RefCell,
        collections::VecDeque,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };

    use bytes::Bytes;
    use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, ReadBuf};
    #[cfg(feature = "shmipc")]
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    use volo::context::RpcInfo;

    use super::*;
    use crate::ThriftMessage;

    #[tokio::test]
    async fn receive_storage_preserves_read_exact_interrupted_retry() {
        struct Reader<'a> {
            bytes: &'a [u8],
            calls: usize,
            error: io::ErrorKind,
        }
        impl AsyncRead for Reader<'_> {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
                out: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                self.calls += 1;
                if self.calls == 2 {
                    return Poll::Ready(Err(io::Error::from(self.error)));
                }
                let n = self.bytes.len().min(out.remaining()).min(4);
                out.put_slice(&self.bytes[..n]);
                self.bytes = &self.bytes[n..];
                Poll::Ready(Ok(()))
            }
        }
        for kind in [io::ErrorKind::Interrupted, io::ErrorKind::BrokenPipe] {
            let payload = b"prefix and remaining payload";
            let mut reader = BufReader::new(Reader {
                bytes: payload,
                calls: 0,
                error: kind,
            });
            let mut cache = DecodeBuffer::default();
            let result = cache.read(&mut reader, payload.len()).await;
            if kind == io::ErrorKind::Interrupted {
                assert_eq!(result.unwrap().as_ref(), payload);
            } else {
                assert_eq!(result.unwrap_err().kind(), kind);
            }
        }
    }

    #[tokio::test]
    async fn receive_storage_reuses_only_released_frames_and_copies_from_reader() {
        let mut cache = DecodeBuffer::default();
        for size in [0, 1, 1024, 65536, 524288, 1048576 + 19] {
            let mut input = vec![0x5a; size];
            let first = cache
                .read(&mut BufReader::new(input.as_slice()), size)
                .await
                .unwrap();
            let first_ptr = first.as_ptr();
            input.fill(0xa5);
            assert!(first.iter().all(|v| *v == 0x5a));
            let second = cache
                .read(&mut BufReader::new(input.as_slice()), size)
                .await
                .unwrap();
            assert!(second.iter().all(|v| *v == 0xa5));
            if size != 0 {
                assert_ne!(first_ptr, second.as_ptr());
            }
            assert!(first.iter().all(|v| *v == 0x5a));
            let second_ptr = second.as_ptr();
            drop(second);
            let third = cache
                .read(&mut BufReader::new(input.as_slice()), size)
                .await
                .unwrap();
            if size != 0 {
                assert_eq!(second_ptr, third.as_ptr());
            }
            drop(cache);
            assert!(first.iter().all(|v| *v == 0x5a));
            assert!(third.iter().all(|v| *v == 0xa5));
            cache = DecodeBuffer::default();
        }
        let large = vec![0x37; framed::DEFAULT_MAX_FRAME_SIZE as usize + 1];
        let frame = cache
            .read(&mut BufReader::new(large.as_slice()), large.len())
            .await
            .unwrap();
        assert_eq!(frame.as_ref(), large);
        assert_eq!(cache.buffer.capacity(), 0);
    }

    #[tokio::test]
    async fn receive_storage_recovers_after_partial_eof_and_canceled_read() {
        use tokio::io::AsyncWriteExt;

        let mut cache = DecodeBuffer::default();
        let held = cache
            .read(&mut BufReader::new(&b"previous"[..]), 8)
            .await
            .unwrap();
        let error = cache
            .read(&mut BufReader::new(&b"short"[..]), 8)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        let (mut sender, receiver) = tokio::io::duplex(8);
        sender.write_all(b"part").await.unwrap();
        let mut reader = BufReader::new(receiver);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(10),
                cache.read(&mut reader, 8)
            )
            .await
            .is_err()
        );
        let next = cache
            .read(&mut BufReader::new(&b"complete"[..]), 8)
            .await
            .unwrap();
        assert_eq!(next.as_ref(), b"complete");
        assert_eq!(held.as_ref(), b"previous");
    }

    #[test]
    fn test_mk_codec() {
        let _framed = DefaultMakeCodec::framed();
        let _ttheader_framed = DefaultMakeCodec::ttheader_framed();
        let _buffered = DefaultMakeCodec::buffered();
    }

    #[cfg(target_family = "unix")]
    #[tokio::test]
    async fn prebuffered_factory_transfers_the_existing_reader_without_another_probe() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use volo::net::conn::{OwnedReadHalf, OwnedWriteHalf, PeekedConn};

        let (mut peer, accepted) = tokio::net::UnixStream::pair().unwrap();
        peer.write_all(b"12345678payload").await.unwrap();
        peer.shutdown().await.unwrap();
        let parts = PeekedConn::peek8(accepted.into())
            .await
            .unwrap()
            .unwrap()
            .into_buffered_split(512);
        let codec = DefaultMakeCodec::default();
        assert!(<DefaultMakeCodec<_> as MakeCodec<
            OwnedReadHalf,
            OwnedWriteHalf,
        >>::supports_buffered(&codec));
        let (encoder, decoder) = codec
            .make_codec_from_buffered(parts.reader, parts.writer)
            .unwrap();
        assert_eq!(decoder.reader.buffer(), b"12345678");
        let mut reader = decoder.into_stream_reader().ok().unwrap();
        let mut writer = encoder.into_stream_writer().ok().unwrap();
        let mut actual = Vec::new();
        reader.read_to_end(&mut actual).await.unwrap();
        assert_eq!(actual, b"12345678payload");
        writer.write_all(b"response").await.unwrap();
        writer.shutdown().await.unwrap();
        let mut response = Vec::new();
        peer.read_to_end(&mut response).await.unwrap();
        assert_eq!(response, b"response");
    }

    struct MockReader {
        eof_behavior: EofBehavior,
        #[cfg(feature = "shmipc")]
        shmipc_stream: Option<volo::net::shmipc::Stream>,
    }

    enum EofBehavior {
        EmptyBuffer,
        UnexpectedEof,
        #[cfg(feature = "shmipc")]
        OtherError,
    }

    impl AsyncRead for MockReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            match self.eof_behavior {
                EofBehavior::EmptyBuffer => Poll::Ready(Ok(())),
                EofBehavior::UnexpectedEof => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected eof",
                ))),
                #[cfg(feature = "shmipc")]
                EofBehavior::OtherError => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "connection reset",
                ))),
            }
        }
    }

    impl AsyncBufRead for MockReader {
        fn poll_fill_buf(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
            match self.eof_behavior {
                EofBehavior::EmptyBuffer => Poll::Ready(Ok(&[])),
                EofBehavior::UnexpectedEof => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected eof",
                ))),
                #[cfg(feature = "shmipc")]
                EofBehavior::OtherError => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "connection reset",
                ))),
            }
        }

        fn consume(self: Pin<&mut Self>, _amt: usize) {}
    }

    impl volo::net::ext::AsyncExt for MockReader {
        async fn ready(&self, _interest: tokio::io::Interest) -> io::Result<tokio::io::Ready> {
            Ok(tokio::io::Ready::READABLE | tokio::io::Ready::WRITABLE)
        }

        #[cfg(feature = "shmipc")]
        fn is_shmipc(&self) -> bool {
            self.shmipc_stream.is_some()
        }

        #[cfg(feature = "shmipc")]
        fn shmipc_helper(&self) -> volo::net::shmipc::ShmipcHelper {
            if let Some(stream) = &self.shmipc_stream {
                stream.helper()
            } else {
                volo::net::shmipc::ShmipcHelper::none()
            }
        }
    }

    /// A writer that discards everything written to it, used to drive the
    /// encoder's write path without a real transport.
    struct MockWriter;

    impl AsyncWrite for MockWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_write_vectored(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bufs: &[io::IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(bufs.iter().map(|b| b.len()).sum()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl volo::net::ext::AsyncExt for MockWriter {
        async fn ready(&self, _interest: tokio::io::Interest) -> io::Result<tokio::io::Ready> {
            Ok(tokio::io::Ready::READABLE | tokio::io::Ready::WRITABLE)
        }

        #[cfg(feature = "shmipc")]
        fn shmipc_helper(&self) -> volo::net::shmipc::ShmipcHelper {
            volo::net::shmipc::ShmipcHelper::none()
        }
    }

    #[cfg(feature = "shmipc")]
    struct CapabilityReader {
        data: Bytes,
        pos: usize,
        max_read_sizes: VecDeque<usize>,
        is_shmipc: bool,
        read_sizes: Arc<Mutex<Vec<usize>>>,
        capability_calls: Arc<AtomicUsize>,
        helper_calls: Arc<AtomicUsize>,
    }

    #[cfg(feature = "shmipc")]
    impl CapabilityReader {
        fn new(data: Bytes, is_shmipc: bool, max_read_sizes: impl Into<VecDeque<usize>>) -> Self {
            Self {
                data,
                pos: 0,
                max_read_sizes: max_read_sizes.into(),
                is_shmipc,
                read_sizes: Arc::default(),
                capability_calls: Arc::default(),
                helper_calls: Arc::default(),
            }
        }
    }

    #[cfg(feature = "shmipc")]
    impl AsyncRead for CapabilityReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            this.read_sizes.lock().unwrap().push(buf.remaining());

            if this.pos == this.data.len() {
                return Poll::Ready(Ok(()));
            }

            let max_read_size = this.max_read_sizes.pop_front().unwrap_or(usize::MAX);
            let read_size = max_read_size
                .min(buf.remaining())
                .min(this.data.len() - this.pos);
            assert!(read_size > 0);
            buf.put_slice(&this.data[this.pos..this.pos + read_size]);
            this.pos += read_size;
            Poll::Ready(Ok(()))
        }
    }

    #[cfg(feature = "shmipc")]
    impl volo::net::ext::AsyncExt for CapabilityReader {
        async fn ready(&self, _interest: tokio::io::Interest) -> io::Result<tokio::io::Ready> {
            Ok(tokio::io::Ready::READABLE | tokio::io::Ready::WRITABLE)
        }

        fn is_shmipc(&self) -> bool {
            self.capability_calls.fetch_add(1, Ordering::Relaxed);
            self.is_shmipc
        }

        fn shmipc_helper(&self) -> volo::net::shmipc::ShmipcHelper {
            self.helper_calls.fetch_add(1, Ordering::Relaxed);
            volo::net::shmipc::ShmipcHelper::none()
        }
    }

    #[cfg(feature = "shmipc")]
    struct LargeProbeDecoder;

    #[cfg(feature = "shmipc")]
    impl ZeroCopyDecoder for LargeProbeDecoder {
        fn decode<Msg: Send + EntryMessage, Cx: ThriftContext>(
            &mut self,
            _cx: &mut Cx,
            _bytes: &mut Bytes,
        ) -> Result<Option<ThriftMessage<Msg>>, ThriftException> {
            Ok(None)
        }

        async fn decode_async<
            Msg: Send + EntryMessage,
            Cx: ThriftContext,
            R: AsyncRead + Unpin + Send + Sync,
        >(
            &mut self,
            _cx: &mut Cx,
            reader: &mut BufReader<R>,
        ) -> Result<Option<ThriftMessage<Msg>>, ThriftException> {
            let buf = reader
                .fill_buf_at_least(SHMIPC_DECODE_BUFFER_CAPACITY + 1)
                .await?;
            assert_eq!(buf.len(), SHMIPC_DECODE_BUFFER_CAPACITY + 1);
            assert!(buf.iter().all(|byte| *byte == 0x5a));
            Ok(None)
        }
    }

    #[cfg(feature = "shmipc")]
    #[derive(Clone)]
    struct MakeLargeProbeCodec;

    #[cfg(feature = "shmipc")]
    impl MakeZeroCopyCodec for MakeLargeProbeCodec {
        type Encoder = thrift::ThriftCodec;
        type Decoder = LargeProbeDecoder;

        fn make_codec(&self) -> (Self::Encoder, Self::Decoder) {
            let (encoder, _) = thrift::MakeThriftCodec::default().make_codec();
            (encoder, LargeProbeDecoder)
        }
    }

    /// A writer that records everything written to it, so a test can inspect
    /// the exact bytes the encoder produced.
    #[derive(Clone, Default)]
    struct RecordingWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl RecordingWriter {
        fn contents(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    impl AsyncWrite for RecordingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_write_vectored(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bufs: &[io::IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            let mut guard = self.0.lock().unwrap();
            let mut n = 0;
            for b in bufs {
                guard.extend_from_slice(b);
                n += b.len();
            }
            Poll::Ready(Ok(n))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl volo::net::ext::AsyncExt for RecordingWriter {
        async fn ready(&self, _interest: tokio::io::Interest) -> io::Result<tokio::io::Ready> {
            Ok(tokio::io::Ready::READABLE | tokio::io::Ready::WRITABLE)
        }

        #[cfg(feature = "shmipc")]
        fn shmipc_helper(&self) -> volo::net::shmipc::ShmipcHelper {
            volo::net::shmipc::ShmipcHelper::none()
        }
    }

    /// An [`EntryMessage`] carrying a single large binary field, so that
    /// encoding it takes the zero-copy path (`LinkedBytes::insert`) instead of
    /// copying the payload into the scratch buffer.
    struct BigField(Bytes);

    impl EntryMessage for BigField {
        fn encode<T: pilota::thrift::TOutputProtocol>(
            &self,
            protocol: &mut T,
        ) -> Result<(), ThriftException> {
            // `write_bytes` routes to `insert` when len >= ZERO_COPY_THRESHOLD.
            protocol.write_bytes(self.0.clone())
        }

        fn decode<T: pilota::thrift::TInputProtocol>(
            _protocol: &mut T,
            _msg_ident: &pilota::thrift::TMessageIdentifier,
        ) -> Result<Self, ThriftException> {
            unreachable!("BigField is encode-only in tests")
        }

        async fn decode_async<T: pilota::thrift::TAsyncInputProtocol>(
            _protocol: &mut T,
            _msg_ident: &pilota::thrift::TMessageIdentifier,
        ) -> Result<Self, ThriftException> {
            unreachable!("BigField is encode-only in tests")
        }

        fn size<T: pilota::thrift::TLengthProtocol>(&self, protocol: &mut T) -> usize {
            // `bytes_len` accounts the payload as zero-copy when it is large
            // enough, matching the `insert` taken during `encode`.
            protocol.bytes_len(self.0.as_ref())
        }
    }

    fn client_cx() -> crate::context::ClientContext {
        crate::context::ClientContext::new(
            1,
            RpcInfo::with_role(volo::context::Role::Client),
            pilota::thrift::TMessageType::Call,
        )
    }

    fn buffered_encoder() -> DefaultEncoder<thrift::ThriftCodec, MockWriter> {
        buffered_encoder_with(MockWriter)
    }

    fn buffered_encoder_with<W>(writer: W) -> DefaultEncoder<thrift::ThriftCodec, W> {
        let (encoder, _decoder) = thrift::MakeThriftCodec::default().make_codec();
        DefaultEncoder {
            encoder,
            writer,
            linked_bytes: LinkedBytes::new(),
        }
    }

    /// Custom owner whose `Drop` flips a shared flag, so we can assert the
    /// external memory backing a `Bytes::from_owner` is released by `encode`.
    struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>, Vec<u8>);

    impl AsRef<[u8]> for DropFlag {
        fn as_ref(&self) -> &[u8] {
            &self.1
        }
    }

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Builds an 8 KiB payload (above the 4 KiB zero-copy threshold) backed by
    /// a [`DropFlag`] owner, returning the payload and the shared drop flag.
    fn tracked_payload() -> (Bytes, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let payload = Bytes::from_owner(DropFlag(dropped.clone(), vec![0x2c_u8; 8 * 1024]));
        (payload, dropped)
    }

    /// Reproduces the failure mode behind the #222 multiplex panic: an encoder
    /// whose `LinkedBytes` still holds stale nodes from a previous encode that
    /// exited early (e.g. via `size(..)?`) without reaching the post-write
    /// reset. The reset on entry must recover from this, so the next encode
    /// neither panics in `LinkedBytes::reset` nor leaks the stale bytes into
    /// the output.
    #[tokio::test]
    async fn test_encode_entry_reset_recovers_stale_buffer() {
        use bytes::BufMut;

        // Baseline: encode a message on a pristine encoder and capture output.
        let mut clean = buffered_encoder_with(RecordingWriter::default());
        let mut cx = client_cx();
        let msg = ThriftMessage::mk_client_msg(&cx, BigField(Bytes::from(vec![0x42_u8; 8 * 1024])));
        clean.encode(&mut cx, msg).await.expect("clean encode ok");
        let expected = clean.writer.contents();

        // Now build an encoder whose buffer is left dirty, mimicking a previous
        // encode that inserted a large field and then bailed out before the
        // post-write reset. The head node is a `Bytes` (via `insert`), which is
        // exactly the shape that made `LinkedBytes::reset` panic in #222.
        let (encoder, _decoder) = thrift::MakeThriftCodec::default().make_codec();
        let mut dirty_bytes = LinkedBytes::new();
        dirty_bytes.bytes_mut().put_slice(b"stale-header");
        dirty_bytes.insert(Bytes::from(vec![0xff_u8; 8 * 1024]));
        assert!(!dirty_bytes.is_empty(), "precondition: buffer is dirty");
        let mut encoder = DefaultEncoder {
            encoder,
            writer: RecordingWriter::default(),
            linked_bytes: dirty_bytes,
        };

        // Encoding the same message must not panic and must produce exactly the
        // same bytes as the clean encoder: the stale content was dropped.
        let mut cx = client_cx();
        let msg = ThriftMessage::mk_client_msg(&cx, BigField(Bytes::from(vec![0x42_u8; 8 * 1024])));
        encoder
            .encode(&mut cx, msg)
            .await
            .expect("encode after dirty buffer ok");
        assert_eq!(
            encoder.writer.contents(),
            expected,
            "entry reset must discard stale buffer content"
        );
    }

    /// End-to-end check of the "notify external owner" use case: a payload
    /// backed by an external buffer via `Bytes::from_owner` is still alive
    /// before `encode`, and its owner is dropped by the time `encode` returns.
    /// The before/after assertions pin the release to the encode step itself
    /// (the reset-after-flush), not to some earlier or unrelated drop.
    #[tokio::test]
    async fn test_encode_drops_external_owner_after_write() {
        let (payload, dropped) = tracked_payload();

        let mut encoder = buffered_encoder();
        let mut cx = client_cx();
        let msg = ThriftMessage::mk_client_msg(&cx, BigField(payload));

        // The payload is still held by `msg`, so the owner must be alive here.
        assert!(
            !dropped.load(std::sync::atomic::Ordering::SeqCst),
            "external owner must still be alive before encode"
        );

        encoder
            .encode(&mut cx, msg)
            .await
            .expect("encode should ok");

        // `encode` consumed `msg` and reset the buffer after flushing, so the
        // last reference is gone and the owner has been dropped.
        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "external owner should be dropped once the write completes"
        );
    }

    #[cfg(feature = "shmipc")]
    async fn encode_ttheader_frames(payloads: &[Bytes]) -> Bytes {
        let encoded = Arc::<Mutex<Vec<u8>>>::default();
        let writer = RecordingWriter(encoded.clone());
        let (mut encoder, _) = DefaultMakeCodec::default()
            .make_codec(CapabilityReader::new(Bytes::new(), false, []), writer);

        for (index, payload) in payloads.iter().enumerate() {
            let mut cx = crate::context::ClientContext::new(
                index as i32 + 1,
                RpcInfo::with_role(volo::context::Role::Client),
                pilota::thrift::TMessageType::Call,
            );
            let msg = ThriftMessage::mk_client_msg(&cx, payload.clone());
            encoder.encode(&mut cx, msg).await.unwrap();
        }

        let encoded = encoded.lock().unwrap().clone();
        Bytes::from(encoded)
    }

    #[cfg(feature = "shmipc")]
    #[tokio::test]
    async fn test_make_codec_selects_reader_capacity_without_helper_probe() {
        for (is_shmipc, expected_capacity) in
            [(true, SHMIPC_DECODE_BUFFER_CAPACITY), (false, 8 * 1024)]
        {
            let reader = CapabilityReader::new(Bytes::new(), is_shmipc, []);
            let read_sizes = reader.read_sizes.clone();
            let capability_calls = reader.capability_calls.clone();
            let helper_calls = reader.helper_calls.clone();

            let (_, mut decoder) =
                DefaultMakeCodec::buffered().make_codec(reader, RecordingWriter::default());

            assert_eq!(capability_calls.load(Ordering::Relaxed), 1);
            assert_eq!(helper_calls.load(Ordering::Relaxed), 0);
            assert!(decoder.reader.fill_buf().await.unwrap().is_empty());
            assert_eq!(*read_sizes.lock().unwrap(), [expected_capacity]);
            assert_eq!(helper_calls.load(Ordering::Relaxed), 0);
        }
    }

    #[cfg(feature = "shmipc")]
    #[test]
    fn test_shmipc_capacity_covers_builtin_codec_probes() {
        let max_probe = [
            thrift::HEADER_DETECT_LENGTH,
            framed::HEADER_DETECT_LENGTH,
            ttheader::HEADER_DETECT_LENGTH,
        ]
        .into_iter()
        .max()
        .unwrap();
        assert!(max_probe <= SHMIPC_DECODE_BUFFER_CAPACITY);
    }

    #[cfg(feature = "shmipc")]
    #[tokio::test]
    async fn test_shmipc_reader_can_fill_its_full_capacity() {
        let data = Bytes::from(vec![0x5a; SHMIPC_DECODE_BUFFER_CAPACITY]);
        let reader = CapabilityReader::new(data.clone(), true, []);
        let read_sizes = reader.read_sizes.clone();
        let (_, mut decoder) =
            DefaultMakeCodec::buffered().make_codec(reader, RecordingWriter::default());

        let buffered = decoder
            .reader
            .fill_buf_at_least(SHMIPC_DECODE_BUFFER_CAPACITY)
            .await
            .unwrap();
        assert_eq!(buffered, data);
        assert_eq!(*read_sizes.lock().unwrap(), [SHMIPC_DECODE_BUFFER_CAPACITY]);
    }

    #[cfg(feature = "shmipc")]
    #[tokio::test]
    async fn test_custom_decoder_can_probe_beyond_shmipc_initial_capacity() {
        let data = Bytes::from(vec![0x5a; SHMIPC_DECODE_BUFFER_CAPACITY + 1]);
        let reader = CapabilityReader::new(data, true, []);
        let (_, mut decoder) = DefaultMakeCodec::new(MakeLargeProbeCodec)
            .make_codec(reader, RecordingWriter::default());
        let mut cx = crate::context::ServerContext::default();

        let decoded: Result<Option<ThriftMessage<Bytes>>, _> = decoder.decode(&mut cx).await;
        assert!(decoded.unwrap().is_none());
    }

    #[cfg(feature = "shmipc")]
    #[tokio::test]
    async fn test_shmipc_capacity_uses_cache_then_direct_read_for_ttheader_frames() {
        metainfo::METAINFO
            .scope(RefCell::new(metainfo::MetaInfo::default()), async {
                let payloads = [Bytes::from(vec![0x31; 2048]), Bytes::from(vec![0x72; 1024])];
                let encoded = encode_ttheader_frames(&payloads).await;
                let reader = CapabilityReader::new(encoded, true, [3, 2, 1]);
                let read_sizes = reader.read_sizes.clone();
                let helper_calls = reader.helper_calls.clone();
                let (_, mut decoder) =
                    DefaultMakeCodec::default().make_codec(reader, RecordingWriter::default());

                for expected in payloads {
                    let mut cx = crate::context::ServerContext::default();
                    let decoded: ThriftMessage<Bytes> =
                        decoder.decode(&mut cx).await.unwrap().unwrap();
                    assert_eq!(decoded.data.unwrap(), expected);
                }

                let read_sizes = read_sizes.lock().unwrap();
                assert_eq!(read_sizes[0], SHMIPC_DECODE_BUFFER_CAPACITY);
                assert!(
                    read_sizes
                        .iter()
                        .any(|size| *size > SHMIPC_DECODE_BUFFER_CAPACITY)
                );
                assert_eq!(helper_calls.load(Ordering::Relaxed), 0);
            })
            .await;
    }

    #[tokio::test]
    async fn test_decode_empty_buffer_returns_none() {
        let reader = MockReader {
            eof_behavior: EofBehavior::EmptyBuffer,
            #[cfg(feature = "shmipc")]
            shmipc_stream: None,
        };
        let mut decoder = DefaultDecoder {
            decoder: thrift::MakeThriftCodec::default().make_codec().1,
            reader: BufReader::new(reader),
        };

        let mut cx = crate::context::ClientContext::new(
            1,
            RpcInfo::with_role(volo::context::Role::Client),
            pilota::thrift::TMessageType::Call,
        );

        let result: Result<Option<ThriftMessage<Bytes>>, _> = decoder.decode(&mut cx).await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_decode_unexpected_eof_returns_error() {
        let reader = MockReader {
            eof_behavior: EofBehavior::UnexpectedEof,
            #[cfg(feature = "shmipc")]
            shmipc_stream: None,
        };
        let mut decoder = DefaultDecoder {
            decoder: thrift::MakeThriftCodec::default().make_codec().1,
            reader: BufReader::new(reader),
        };

        let mut cx = crate::context::ClientContext::new(
            1,
            RpcInfo::with_role(volo::context::Role::Client),
            pilota::thrift::TMessageType::Call,
        );

        let result: Result<Option<ThriftMessage<Bytes>>, _> = decoder.decode(&mut cx).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("unexpected eof"));
    }

    #[cfg(feature = "shmipc")]
    static SHMIPC_TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    #[cfg(feature = "shmipc")]
    struct ShmipcTestEnv {
        path: std::path::PathBuf,
    }

    #[cfg(feature = "shmipc")]
    impl ShmipcTestEnv {
        fn next_socket_path() -> std::path::PathBuf {
            let id = SHMIPC_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            std::env::temp_dir().join(format!(
                "volo_shmipc_test_{}_{}.sock",
                std::process::id(),
                id
            ))
        }

        async fn new() -> (Self, volo::net::shmipc::Stream) {
            use std::os::unix::net::SocketAddr;

            use motore::service::UnaryService;
            use volo::net::shmipc::{
                Listener,
                addr::{Address, ShmipcMakeTransport},
            };

            let path = Self::next_socket_path();
            let _ = std::fs::remove_file(&path);

            let addr_val = SocketAddr::from_pathname(&path).expect("failed to create socket addr");
            let addr = Address::from(addr_val);
            let mut listener = Listener::listen(addr.clone(), None)
                .await
                .expect("failed to listen on shmipc socket");

            tokio::spawn(async move { while let Ok(_stream) = listener.accept().await {} });

            let svc = ShmipcMakeTransport::new();
            let stream = svc
                .call(addr)
                .await
                .expect("failed to connect to shmipc listener");

            (Self { path }, stream)
        }

        async fn new_with_data(
            data: Bytes,
            write_sizes: Vec<usize>,
        ) -> (
            Self,
            volo::net::shmipc::Stream,
            tokio::task::JoinHandle<io::Result<()>>,
        ) {
            use std::os::unix::net::SocketAddr;

            use motore::service::UnaryService;
            use volo::net::shmipc::{
                Listener,
                addr::{Address, ShmipcMakeTransport},
            };

            let path = Self::next_socket_path();
            let _ = std::fs::remove_file(&path);

            let addr_val = SocketAddr::from_pathname(&path).expect("failed to create socket addr");
            let addr = Address::from(addr_val);
            let mut listener = Listener::listen(addr.clone(), None)
                .await
                .expect("failed to listen on shmipc socket");

            let server = tokio::spawn(async move {
                let mut stream = listener.accept().await?;
                let mut open_marker = [0; 1];
                stream.read_exact(&mut open_marker).await?;
                let mut offset = 0;
                for write_size in write_sizes {
                    let end = (offset + write_size).min(data.len());
                    if end == offset {
                        continue;
                    }
                    stream.write_all(&data[offset..end]).await?;
                    stream.flush().await?;
                    offset = end;
                    tokio::task::yield_now().await;
                }
                if offset < data.len() {
                    stream.write_all(&data[offset..]).await?;
                    stream.flush().await?;
                }
                stream.shutdown().await?;
                Ok(())
            });

            let svc = ShmipcMakeTransport::new();
            let mut stream = svc
                .call(addr)
                .await
                .expect("failed to connect to shmipc listener");
            stream
                .write_all(&[0])
                .await
                .expect("failed to open shmipc stream");
            stream
                .flush()
                .await
                .expect("failed to flush shmipc stream open marker");

            (Self { path }, stream, server)
        }
    }

    #[cfg(feature = "shmipc")]
    impl Drop for ShmipcTestEnv {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    #[cfg(all(feature = "shmipc", target_os = "linux"))]
    #[tokio::test]
    async fn test_builtin_shmipc_capability_propagates_through_split_and_bufreader() {
        let (_env, stream) = ShmipcTestEnv::new().await;
        let conn: volo::net::conn::Conn = stream.into();

        assert!(conn.is_shmipc());
        assert!(conn.shmipc_helper().available());

        let (reader, writer) = conn.stream.into_split();
        assert!(reader.is_shmipc());
        assert!(writer.is_shmipc());

        let reader = BufReader::new(reader);
        assert!(reader.is_shmipc());
        assert!(reader.shmipc_helper().available());
    }

    #[cfg(all(feature = "shmipc", target_os = "linux"))]
    #[tokio::test]
    async fn test_real_shmipc_decodes_consecutive_ttheader_frames_without_pinning_slices() {
        metainfo::METAINFO
            .scope(RefCell::new(metainfo::MetaInfo::default()), async {
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    let payloads = [Bytes::from(vec![0x19; 2048]), Bytes::from(vec![0xa7; 1024])];
                    let encoded = encode_ttheader_frames(&payloads).await;
                    let (_env, stream, server) =
                        ShmipcTestEnv::new_with_data(encoded, vec![3, 2, 1, 700, 17]).await;

                    let conn: volo::net::conn::Conn = stream.into();
                    assert!(conn.is_shmipc());
                    let (reader, writer) = conn.stream.into_split();
                    let (_encoder, mut decoder) =
                        DefaultMakeCodec::default().make_codec(reader, writer);
                    let helper = decoder.shmipc_helper();
                    assert!(helper.available());

                    let mut decoded_payloads = Vec::new();
                    for expected in &payloads {
                        let mut cx = crate::context::ServerContext::default();
                        let decoded: ThriftMessage<Bytes> =
                            decoder.decode(&mut cx).await.unwrap().unwrap();
                        let decoded = decoded.data.unwrap();
                        assert_eq!(&decoded, expected);
                        decoded_payloads.push(decoded);
                    }

                    server.await.unwrap().unwrap();
                    helper.release_read_and_reuse();
                    assert_eq!(decoded_payloads, payloads);
                })
                .await
                .expect("real shmipc decode timed out");
            })
            .await;
    }

    #[cfg(all(feature = "shmipc", target_os = "linux"))]
    #[tokio::test]
    async fn test_decode_unexpected_eof_returns_none_when_shmipc_available() {
        let (_env, stream) = ShmipcTestEnv::new().await;

        let reader = MockReader {
            eof_behavior: EofBehavior::UnexpectedEof,
            shmipc_stream: Some(stream),
        };

        let mut decoder = DefaultDecoder {
            decoder: thrift::MakeThriftCodec::default().make_codec().1,
            reader: BufReader::new(reader),
        };

        let mut cx = crate::context::ClientContext::new(
            1,
            RpcInfo::with_role(volo::context::Role::Client),
            pilota::thrift::TMessageType::Call,
        );

        let result: Result<Option<ThriftMessage<Bytes>>, _> = decoder.decode(&mut cx).await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[cfg(all(feature = "shmipc", target_os = "linux"))]
    #[tokio::test]
    async fn test_decode_other_error_returns_error_when_shmipc_available() {
        let (_env, stream) = ShmipcTestEnv::new().await;

        let reader = MockReader {
            eof_behavior: EofBehavior::OtherError,
            shmipc_stream: Some(stream),
        };

        let mut decoder = DefaultDecoder {
            decoder: thrift::MakeThriftCodec::default().make_codec().1,
            reader: BufReader::new(reader),
        };

        let mut cx = crate::context::ClientContext::new(
            1,
            RpcInfo::with_role(volo::context::Role::Client),
            pilota::thrift::TMessageType::Call,
        );

        let result: Result<Option<ThriftMessage<Bytes>>, _> = decoder.decode(&mut cx).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("connection reset"));
    }
}
