//! volo-thrift over Unix domain sockets: on their own, and composed with TCP on both sides.
#![cfg(unix)]

use std::{
    cell::RefCell,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use bytes::Bytes;
use motore::service::Service;
use pilota::thrift::TMessageType;
use tokio::time::timeout;
use volo::{
    context::{Context, Role, RpcInfo},
    net::{
        Addr, Either, EitherIncoming,
        dial::{DefaultMakeTransport, EitherMakeTransport, MakeTransport},
    },
};
use volo_thrift::{
    ServerError, ThriftMessage,
    codec::{DefaultMakeCodec, MakeCodec},
    context::{ClientContext, Config, ServerContext},
    server::Server,
    transport::pingpong::Client,
};
use volo_unixsocket::{UnixAddr, UnixMakeTransport};

static SOCKET_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn next_socket_path(tag: &str) -> PathBuf {
    let id = SOCKET_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "volo_unixsocket_{tag}_{}_{id}.sock",
        std::process::id()
    ))
}

struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn free_tcp_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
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

async fn wait_for_socket(path: &Path) {
    timeout(Duration::from_secs(5), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("server should bind the socket");
}

async fn round_trip<A, MkC, MkT>(client: &Client<Bytes, MkT, MkC>, addr: A, payload: Bytes)
where
    A: Addr,
    MkC: MakeCodec<MkT::ReadHalf, MkT::WriteHalf> + Sync,
    MkT: MakeTransport<Address = A>,
{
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

/// A thrift server and client over a Unix socket alone: the plugin is a complete transport.
#[tokio::test]
async fn thrift_round_trip_over_unix_socket() {
    let path = next_socket_path("alone");
    let _cleanup = SocketCleanup(path.clone());
    let addr = UnixAddr::from_pathname(&path).unwrap();

    let server = tokio::spawn(Server::new(Echo).run(addr.clone()));
    wait_for_socket(&path).await;

    let client: Client<Bytes, _, _> =
        Client::new(UnixMakeTransport::new(), None, DefaultMakeCodec::default());
    round_trip(
        &client,
        addr.clone(),
        Bytes::from_static(b"over the unix socket"),
    )
    .await;
    // A second call reuses the pooled connection.
    round_trip(&client, addr, Bytes::from_static(b"again")).await;

    server.abort();
}

/// Composed with the built-in TCP transport on both sides: the server listens on
/// `EitherIncoming`, the client dials through `EitherMakeTransport`, and the address type is
/// `Either<UnixAddr, SocketAddr>` on both.
#[tokio::test]
async fn thrift_round_trip_over_either_transports() {
    let path = next_socket_path("either");
    let _cleanup = SocketCleanup(path.clone());
    let unix_addr = UnixAddr::from_pathname(&path).unwrap();
    let tcp_addr = SocketAddr::from(([127, 0, 0, 1], free_tcp_port()));

    let server =
        tokio::spawn(Server::new(Echo).run(EitherIncoming::new(unix_addr.clone(), tcp_addr)));
    wait_for_socket(&path).await;

    let client: Client<Bytes, _, _> = Client::new(
        EitherMakeTransport::new(UnixMakeTransport::new(), DefaultMakeTransport::new()),
        None,
        DefaultMakeCodec::default(),
    );
    let unix_target: Either<UnixAddr, SocketAddr> = Either::Left(unix_addr);
    // A built-in address converts into the composed type: the built-in side is the right one.
    let tcp_target: Either<UnixAddr, SocketAddr> = tcp_addr.into();
    round_trip(
        &client,
        unix_target,
        Bytes::from_static(b"over the unix socket"),
    )
    .await;
    round_trip(&client, tcp_target, Bytes::from_static(b"over tcp")).await;

    server.abort();
}
