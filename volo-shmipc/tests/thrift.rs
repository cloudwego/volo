//! volo-thrift over real shmipc sessions. shmipc needs Linux shared memory, so these tests only
//! run there; they are type-checked everywhere.
#![cfg(target_os = "linux")]

use std::{
    cell::RefCell,
    io,
    os::unix::net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use motore::service::{Service, UnaryService};
use pilota::thrift::{TMessageType, ThriftException};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};
use volo::{
    context::{Context, Role, RpcInfo},
    net::{
        Addr, Either, EitherIncoming,
        conn::Connection,
        dial::{EitherMakeTransport, MakeTransport, TransportCapabilities},
        ext::{AsyncExt, ConnHandle},
    },
    util::buf_reader::BufReader,
};
use volo_shmipc::{
    Listener, READ_BUFFER_CAPACITY, ReadHalf, ShmipcMakeTransport, Stream, WriteHalf,
};
use volo_thrift::{
    EntryMessage, ServerError, ThriftMessage,
    codec::{Decoder, DefaultMakeCodec, Encoder, MakeCodec},
    context::{ClientContext, Config, ServerContext, ThriftContext},
    server::Server,
    transport::pingpong::Client,
};
use volo_unixsocket::{UnixAddr, UnixMakeTransport};

static SOCKET_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn next_socket_path(tag: &str) -> PathBuf {
    let id = SOCKET_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "volo_shmipc_{tag}_{}_{id}.sock",
        std::process::id()
    ))
}

struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn listen(tag: &str) -> (SocketCleanup, volo_shmipc::Address, Listener) {
    let path = next_socket_path(tag);
    let _ = std::fs::remove_file(&path);
    let addr = volo_shmipc::Address::from(SocketAddr::from_pathname(&path).expect("socket path"));
    let listener = Listener::listen(addr.clone(), None)
        .await
        .expect("listen on shmipc socket");
    (SocketCleanup(path), addr, listener)
}

async fn connect(addr: &volo_shmipc::Address) -> Stream {
    ShmipcMakeTransport::new()
        .call(addr.clone())
        .await
        .expect("connect shmipc stream")
}

fn client_cx<A>(addr: A) -> ClientContext<A>
where
    A: Addr,
{
    let mut cx = ClientContext::new(
        1,
        RpcInfo::<Config, A>::with_role(Role::Client),
        TMessageType::Call,
    );
    cx.rpc_info_mut().callee_mut().set_address(addr);
    cx
}

/// Hands out one pre-connected shmipc stream, so a test controls exactly which stream the client
/// uses. It reports shmipc's capabilities, as `ShmipcMakeTransport` does.
#[derive(Clone)]
struct OneShotTransport {
    stream: Arc<Mutex<Option<Stream>>>,
}

impl OneShotTransport {
    fn new(stream: Stream) -> Self {
        Self {
            stream: Arc::new(Mutex::new(Some(stream))),
        }
    }
}

impl MakeTransport for OneShotTransport {
    type Address = volo_shmipc::Address;
    type Conn = Stream;
    type ReadHalf = ReadHalf;
    type WriteHalf = WriteHalf;

    async fn make_connection(&self, _addr: volo_shmipc::Address) -> io::Result<Stream> {
        self.stream
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "transport already taken"))
    }

    fn set_connect_timeout(&mut self, _timeout: Option<Duration>) {}

    fn set_read_timeout(&mut self, _timeout: Option<Duration>) {}

    fn set_write_timeout(&mut self, _timeout: Option<Duration>) {}

    fn capabilities(&self, _addr: &volo_shmipc::Address) -> TransportCapabilities {
        TransportCapabilities {
            manages_own_pool: true,
            supports_multiplex: false,
        }
    }
}

#[derive(Clone)]
struct WriteThenFailMakeCodec;

struct WriteThenFailEncoder<W> {
    writer: W,
}

impl<W> Encoder for WriteThenFailEncoder<W>
where
    W: AsyncWrite + AsyncExt + Unpin + Send + Sync + 'static,
{
    async fn encode<Req, Cx>(
        &mut self,
        _cx: &mut Cx,
        _msg: ThriftMessage<Req>,
    ) -> Result<(), ThriftException>
    where
        Req: Send + EntryMessage,
        Cx: ThriftContext,
    {
        self.writer.write_all(b"buffered but unsent").await?;
        Err(io::Error::other("injected send failure").into())
    }
}

struct UnreachableDecoder<R> {
    reader: R,
}

impl<R> Decoder for UnreachableDecoder<R>
where
    R: AsyncRead + AsyncExt + Unpin + Send + Sync + 'static,
{
    async fn decode<Msg, Cx>(
        &mut self,
        _cx: &mut Cx,
    ) -> Result<Option<ThriftMessage<Msg>>, ThriftException>
    where
        Msg: Send + EntryMessage,
        Cx: ThriftContext,
    {
        let _ = &self.reader;
        unreachable!("send failure must bypass decode")
    }
}

impl<R, W> MakeCodec<R, W> for WriteThenFailMakeCodec
where
    R: AsyncRead + AsyncExt + Unpin + Send + Sync + 'static,
    W: AsyncWrite + AsyncExt + Unpin + Send + Sync + 'static,
{
    type Decoder = UnreachableDecoder<R>;
    type Encoder = WriteThenFailEncoder<W>;

    fn make_codec(&self, reader: R, writer: W) -> (Self::Encoder, Self::Decoder) {
        (
            WriteThenFailEncoder { writer },
            UnreachableDecoder { reader },
        )
    }
}

#[tokio::test]
async fn failed_call_does_not_reuse_shmipc_stream_with_unsent_data() {
    let (_cleanup, shmipc_addr, _listener) = listen("failed_call").await;

    let stream = connect(&shmipc_addr).await;
    let failed_stream_addr = stream.peer_addr();
    let client: Client<Bytes, _, _> =
        Client::new(OneShotTransport::new(stream), None, WriteThenFailMakeCodec);

    let mut cx = client_cx(shmipc_addr.clone());
    let req = ThriftMessage::mk_client_msg(&cx, Bytes::new());

    let result = metainfo::METAINFO
        .scope(
            RefCell::new(metainfo::MetaInfo::default()),
            client.call(&mut cx, req),
        )
        .await;
    assert!(result.is_err(), "the injected send failure must propagate");

    let next_stream = connect(&shmipc_addr).await;
    assert_ne!(
        next_stream.peer_addr(),
        failed_stream_addr,
        "a stream with unsent data must not return to the session pool"
    );
    next_stream
        .helper()
        .close()
        .await
        .expect("close replacement stream");
}

#[tokio::test]
async fn cancelled_call_closes_shmipc_stream() {
    let (_cleanup, shmipc_addr, mut listener) = listen("cancelled_call").await;
    let mut accept = tokio::spawn(async move { listener.accept().await });

    let stream = connect(&shmipc_addr).await;
    let client: Client<Bytes, _, _> = Client::new(
        OneShotTransport::new(stream),
        None,
        DefaultMakeCodec::default(),
    );

    let mut cx = client_cx(shmipc_addr);
    let req = ThriftMessage::mk_client_msg(&cx, Bytes::new());

    let mut call = Box::pin(metainfo::METAINFO.scope(
        RefCell::new(metainfo::MetaInfo::default()),
        client.call(&mut cx, req),
    ));
    let mut peer = timeout(Duration::from_secs(1), async {
        tokio::select! {
            result = &mut call => panic!("RPC completed before cancellation: {result:?}"),
            accepted = &mut accept => accepted
                .expect("accept task should not panic")
                .expect("accept shmipc stream"),
        }
    })
    .await
    .expect("server should receive the request");

    assert!(
        timeout(Duration::ZERO, call).await.is_err(),
        "the RPC must still be waiting for a response when it is cancelled"
    );

    let mut request = Vec::new();
    let read_result = timeout(Duration::from_secs(1), peer.read_to_end(&mut request))
        .await
        .expect("cancelled client should close the stream");
    if let Err(err) = read_result {
        // Older shmipc releases report their EndOfStream marker as UnexpectedEof.
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
    assert!(
        !request.is_empty(),
        "server should receive the encoded request"
    );

    peer.helper().close().await.expect("close server stream");
}

#[tokio::test]
async fn capabilities_propagate_through_split_and_bufreader() {
    let (_cleanup, shmipc_addr, _listener) = listen("capabilities").await;
    let stream = connect(&shmipc_addr).await;

    assert!(stream.handle().manages_own_pool());
    assert!(!stream.handle().supports_multiplex());
    assert_eq!(stream.read_buffer_hint(), Some(READ_BUFFER_CAPACITY));
    assert!(Connection::peer_addr(&stream).is_some());

    let (reader, writer) = stream.into_split();
    assert!(reader.handle().manages_own_pool());
    assert!(writer.handle().manages_own_pool());
    assert_eq!(reader.read_buffer_hint(), Some(READ_BUFFER_CAPACITY));

    let reader = BufReader::new(reader);
    assert!(reader.handle().manages_own_pool());
    assert_eq!(reader.read_buffer_hint(), Some(READ_BUFFER_CAPACITY));

    reader.handle().close().await.expect("close stream");
}

/// A reader that is never read, for building an encoder-only codec.
struct NullReader;

impl AsyncRead for NullReader {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

impl AsyncExt for NullReader {
    type Handle = ();

    async fn ready(&self, _interest: tokio::io::Interest) -> io::Result<tokio::io::Ready> {
        Ok(tokio::io::Ready::READABLE)
    }

    fn handle(&self) -> Self::Handle {}
}

/// A writer that records everything written to it.
#[derive(Clone, Default)]
struct RecordingWriter(Arc<Mutex<Vec<u8>>>);

impl AsyncWrite for RecordingWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        self.0.lock().unwrap().extend_from_slice(buf);
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

impl AsyncExt for RecordingWriter {
    type Handle = ();

    async fn ready(&self, _interest: tokio::io::Interest) -> io::Result<tokio::io::Ready> {
        Ok(tokio::io::Ready::WRITABLE)
    }

    fn handle(&self) -> Self::Handle {}
}

async fn encode_ttheader_frames(payloads: &[Bytes]) -> Bytes {
    let writer = RecordingWriter::default();
    let (mut encoder, _) = DefaultMakeCodec::default().make_codec(NullReader, writer.clone());

    for (index, payload) in payloads.iter().enumerate() {
        let mut cx = ClientContext::<std::net::SocketAddr>::new(
            index as i32 + 1,
            RpcInfo::with_role(Role::Client),
            TMessageType::Call,
        );
        let msg = ThriftMessage::mk_client_msg(&cx, payload.clone());
        encoder.encode(&mut cx, msg).await.unwrap();
    }

    let encoded = writer.0.lock().unwrap().clone();
    Bytes::from(encoded)
}

#[tokio::test]
async fn real_shmipc_decodes_consecutive_ttheader_frames_without_pinning_slices() {
    metainfo::METAINFO
        .scope(RefCell::new(metainfo::MetaInfo::default()), async {
            timeout(Duration::from_secs(5), async {
                let payloads = [Bytes::from(vec![0x19; 2048]), Bytes::from(vec![0xa7; 1024])];
                let encoded = encode_ttheader_frames(&payloads).await;
                let write_sizes = [3usize, 2, 1, 700, 17];

                let (_cleanup, shmipc_addr, mut listener) = listen("decode").await;
                let data = encoded.clone();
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
                    io::Result::Ok(())
                });

                let mut stream = connect(&shmipc_addr).await;
                stream.write_all(&[0]).await.expect("open shmipc stream");
                stream.flush().await.expect("flush open marker");

                let (reader, writer) = stream.into_split();
                let helper = reader.handle();
                assert!(helper.manages_own_pool());
                let (_encoder, mut decoder) =
                    DefaultMakeCodec::default().make_codec(reader, writer);

                for expected in &payloads {
                    let mut cx = ServerContext::<std::net::SocketAddr>::default();
                    let decoded: ThriftMessage<Bytes> =
                        decoder.decode(&mut cx).await.unwrap().unwrap();
                    assert_eq!(&decoded.data.unwrap(), expected);
                }

                server.await.unwrap().unwrap();
                helper.release_read_and_reuse();
            })
            .await
            .expect("real shmipc decode timed out");
        })
        .await;
}

/// Echoes the request body back. Generic over the address type, so it serves any listener.
#[derive(Clone)]
struct Echo;

impl<A> Service<ServerContext<A>, Bytes> for Echo
where
    A: Addr,
{
    type Response = Bytes;
    type Error = ServerError;

    async fn call(&self, _cx: &mut ServerContext<A>, req: Bytes) -> Result<Bytes, ServerError> {
        Ok(req)
    }
}

/// End to end through two composed plugin transports: a volo-thrift server on `EitherIncoming`
/// (shmipc next to a Unix socket from `volo-unixsocket`) and a client on `EitherMakeTransport`.
#[tokio::test]
async fn thrift_round_trip_over_either_transports() {
    let shmipc_path = next_socket_path("e2e_shmipc");
    let uds_path = next_socket_path("e2e_uds");
    let _cleanup = (
        SocketCleanup(shmipc_path.clone()),
        SocketCleanup(uds_path.clone()),
    );
    let shmipc_addr = volo_shmipc::Address::from(SocketAddr::from_pathname(&shmipc_path).unwrap());
    let uds_addr = UnixAddr::from_pathname(&uds_path).unwrap();

    let server = tokio::spawn(
        Server::new(Echo).run(EitherIncoming::new(shmipc_addr.clone(), uds_addr.clone())),
    );
    // Wait for both listeners to be bound.
    timeout(Duration::from_secs(5), async {
        while !(shmipc_path.exists() && uds_path.exists()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("server should bind both listeners");

    let client: Client<Bytes, _, _> = Client::new(
        EitherMakeTransport::new(ShmipcMakeTransport::new(), UnixMakeTransport::new()),
        None,
        DefaultMakeCodec::default(),
    );

    // The composed client's address type is `Either` of both transports' address types.
    let targets: [(Either<volo_shmipc::Address, UnixAddr>, Bytes); 2] = [
        (
            Either::Left(shmipc_addr),
            Bytes::from_static(b"over shared memory"),
        ),
        (
            Either::Right(uds_addr),
            Bytes::from_static(b"over the unix socket"),
        ),
    ];
    for (addr, payload) in targets {
        let mut cx = client_cx(addr);
        let req = ThriftMessage::mk_client_msg(&cx, payload.clone());
        let resp = metainfo::METAINFO
            .scope(
                RefCell::new(metainfo::MetaInfo::default()),
                timeout(Duration::from_secs(5), client.call(&mut cx, req)),
            )
            .await
            .expect("call timed out")
            .expect("call failed")
            .expect("call must return a response");
        assert_eq!(resp.data.unwrap(), payload);
    }

    server.abort();
}
