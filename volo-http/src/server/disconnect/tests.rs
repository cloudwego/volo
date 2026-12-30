use std::{
    convert::Infallible,
    future::pending,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::Duration,
};

use http::StatusCode;
use motore::Service;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc},
    time::timeout,
};
use volo::net::conn::ConnStream;

use super::*;
use crate::{
    context::ServerContext,
    response::Response,
    server::{HyperService, IntoResponse, Server, serve_conn, span_provider::DefaultProvider},
};

#[test]
fn single_use_across_cancel_reuse_and_close() {
    let conn = Connection::default();
    let first = conn.begin();
    let captured = Arc::new(());
    let held = captured.clone();
    let old = first.register(move || drop(held)).unwrap();
    assert!(first.register(|| panic!()).is_none());
    first.finish();
    assert_eq!(Arc::strong_count(&captured), 1);
    let current = conn.begin();
    assert!(first.register(|| panic!()).is_none());
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let check = current.clone();
    let registration = current
        .register(move || {
            // Re-entering registration must not block, nor resurrect this request.
            assert!(check.register(|| panic!()).is_none());
            seen.fetch_add(1, Relaxed);
        })
        .unwrap();
    old.cancel();
    conn.failed(&io::Error::from(io::ErrorKind::ConnectionReset), false);
    registration.cancel();
    conn.failed(&io::Error::from(io::ErrorKind::ConnectionReset), false);
    assert_eq!(hits.load(Relaxed), 1);
    drop(conn);
    assert!(current.register(|| panic!()).is_none());
}

#[test]
fn no_callback_after_cancellation_or_an_unrelated_error() {
    let conn = Connection::default();
    let signal = conn.begin();
    signal.register(|| panic!()).unwrap().cancel();
    conn.failed(&io::Error::from(io::ErrorKind::ConnectionReset), false);
    let signal = conn.begin();
    signal.register(|| panic!()).unwrap();
    conn.failed(&io::Error::from(io::ErrorKind::TimedOut), true);
    conn.begin().register(|| panic!()).unwrap();
    conn.failed(&io::Error::from(io::ErrorKind::UnexpectedEof), false);
    conn.failed(&io::Error::from(io::ErrorKind::ConnectionReset), false);
}

#[test]
fn completion_and_connection_failure_race() {
    use std::{sync::Barrier, thread};

    let conn = Connection::default();
    for _ in 0..16 {
        let signal = conn.begin();
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        let registration = signal
            .register(move || {
                seen.fetch_add(1, Relaxed);
            })
            .unwrap();
        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                conn.failed(&io::Error::from(io::ErrorKind::ConnectionReset), false);
            });
            barrier.wait();
            registration.cancel();
        });
        assert!(hits.load(Relaxed) <= 1);
        assert!(signal.register(|| panic!()).is_none());
        assert_eq!(Arc::strong_count(&hits), 1);
    }
}

#[derive(Clone)]
struct Probe {
    ready: mpsc::UnboundedSender<bool>,
    hits: mpsc::UnboundedSender<String>,
}

impl Service<ServerContext, Request> for Probe {
    type Response = Response;
    type Error = Infallible;

    async fn call(&self, _: &mut ServerContext, req: Request) -> Result<Response, Infallible> {
        let path = req.uri().path().to_owned();
        let tx = self.hits.clone();
        let registration = req
            .extensions()
            .get::<Http1Disconnect>()
            .and_then(|event| event.register(move || tx.send(path).unwrap()));
        let watching = registration.is_some();
        match req.uri().path() {
            "/cancel" => registration.unwrap().cancel(),
            "/read" => {
                self.ready.send(watching).unwrap();
                let signal = req.extensions().get::<Http1Disconnect>().unwrap().clone();
                if req.into_body().collect().await.is_err() {
                    assert!(signal.slot.upgrade().unwrap().lock().callback.is_none());
                    return Ok(StatusCode::BAD_REQUEST.into_response());
                }
                return pending().await;
            }
            _ => {}
        }
        // The handle is normally dropped with the request future, potentially
        // before serve_conn gets to inspect the Hyper error.
        self.ready.send(watching).unwrap();
        match req.uri().path() {
            "/ok" => Ok(StatusCode::NO_CONTENT.into_response()),
            "/outer-timeout" => {
                let result = timeout(Duration::from_millis(1), pending::<StatusCode>()).await;
                Ok(result
                    .unwrap_or(StatusCode::GATEWAY_TIMEOUT)
                    .into_response())
            }
            "/unread" => Ok(StatusCode::BAD_REQUEST.into_response()),
            "/drop" => {
                drop(req);
                pending().await
            }
            "/stream" => Ok(Response::new(Body::from_stream(futures::stream::pending()))),
            _ => pending().await,
        }
    }
}

const GET: &str = "GET /slow HTTP/1.1\r\nHost: local\r\n\r\n";

#[cfg(feature = "rustls")]
async fn tls_pair(server: TcpStream, client: TcpStream) -> (ConnStream, ConnStream) {
    use volo::net::tls::{ServerTlsConfig, TlsConnector};

    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/data/tls");
    let config =
        ServerTlsConfig::from_pem_file(dir.join("server.pem"), dir.join("server.key")).unwrap();
    let connector = TlsConnector::builder()
        .enable_default_root_certs(false)
        .add_pem_from_file(dir.join("ca.pem"))
        .unwrap()
        .build_rustls()
        .unwrap();
    tokio::try_join!(
        config.acceptor.accept(server),
        connector.connect("localhost", client)
    )
    .unwrap()
}

// Exercise the real HTTP/1 connection task with a TCP peer. Synchronize on
// service entry rather than sleeping and guessing when the server will read.
async fn exercise(request: &str, mode: &str, expected: &[&str]) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (stream, addr) = listener.accept().await.unwrap();
    if mode == "reset" {
        #[allow(deprecated)]
        client.set_linger(Some(Duration::ZERO)).unwrap();
    }
    let (stream, mut client) = match mode {
        #[cfg(feature = "rustls")]
        "rustls" | "rustls-half" | "rustls-notify" => tls_pair(stream, client).await,
        _ => (ConnStream::from(stream), ConnStream::from(client)),
    };
    let (ready, mut started) = mpsc::unbounded_channel();
    let (hits, mut events) = mpsc::unbounded_channel();
    let mut server = Server::new(Probe { ready, hits });
    if mode != "off" {
        server
            .http1_config()
            .set_disconnect_notifications(true)
            .set_half_close(mode == "allow-half");
    }
    let server = server.http1_only();
    let disconnect = server.disconnect_notifications.then(Connection::default);
    let service = HyperService {
        inner: server.service,
        peer: addr.into(),
        config: server.config,
        span_provider: DefaultProvider,
        disconnect: disconnect.clone(),
    };
    let shutdown = Arc::new(Notify::new());
    let task = serve_conn(
        Arc::new(server.server),
        stream.into(),
        service,
        disconnect,
        Arc::default(),
        shutdown.clone().notified_owned(),
    );
    if mode == "early-shutdown" {
        shutdown.notify_waiters();
        task.await;
        return;
    }
    let mut work = tokio::spawn(task);
    let mut buf = [0; 1024];
    if mode == "reuse" || mode.starts_with("rustls") {
        // Drain the first response and any TLS session tickets. Dropping a
        // socket with unread data can cause a reset instead of TCP EOF.
        client
            .write_all(b"GET /ok HTTP/1.1\r\nHost: local\r\n\r\n")
            .await
            .unwrap();
        client.flush().await.unwrap();
        assert_eq!(started.recv().await, Some(true));
        let mut end = 0;
        while !buf[..end].ends_with(b"\r\n\r\n") {
            let count = client.read(&mut buf[end..]).await.unwrap();
            assert_ne!(count, 0);
            end += count;
        }
        assert!(buf[..end].starts_with(b"HTTP/1.1 204"));
    }
    client.write_all(request.as_bytes()).await.unwrap();
    client.flush().await.unwrap();
    if mode == "pipeline" {
        assert_eq!(started.recv().await, Some(true));
    }
    if mode != "headers" {
        assert_eq!(
            started.recv().await,
            Some(!matches!(mode, "off" | "upgrade"))
        );
    }
    match mode {
        #[cfg(feature = "rustls")]
        "rustls-half" => {
            let ConnStream::Tls(volo::net::tls::TlsStream::Rustls(stream)) = &mut client else {
                panic!("expected a Rustls connection");
            };
            stream.get_mut().0.shutdown().await.unwrap();
            // Keep the read half open until the server detects the EOF.
            let _ = client.read(&mut buf).await;
        }
        #[cfg(feature = "rustls")]
        "rustls-notify" => client.shutdown().await.unwrap(),
        "shutdown" => shutdown.notify_waiters(),
        "abort" => work.abort(),
        "response" | "pipeline" => {
            assert!(client.read(&mut buf).await.unwrap() > 0);
        }
        "deny-half" => {
            client.shutdown().await.unwrap();
            assert_eq!(client.read(&mut buf).await.unwrap(), 0);
        }
        "allow-half" => {
            client.shutdown().await.unwrap();
            assert!(client.read(&mut buf).await.unwrap() > 0);
        }
        _ => {}
    }
    drop(client);
    // Hyper can leave the service pending indefinitely when the handler
    // never polls the incomplete body. Bound only those negative cases.
    let stalled = request.starts_with("POST /hold ") || request.starts_with("POST /drop ");
    if stalled {
        match timeout(Duration::from_millis(50), &mut work).await {
            Ok(result) => result.unwrap(),
            Err(_) => {
                work.abort();
                assert!(work.await.unwrap_err().is_cancelled());
            }
        }
    } else if mode == "abort" {
        assert!(work.await.unwrap_err().is_cancelled());
    } else {
        work.await.unwrap();
    }
    let mut observed = Vec::new();
    while let Ok(path) = events.try_recv() {
        observed.push(path);
    }
    assert_eq!(observed, expected, "{mode} {request:?}");
}

#[tokio::test]
async fn disconnect_before_response() {
    for (req, mode) in [
        (GET, "close"),
        (GET, "reset"),
        (GET, "deny-half"),
        (GET, "reuse"),
        ("GET /slow HTTP/1.0\r\n\r\n", "close"),
        (
            "GET /slow HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n",
            "close",
        ),
        (
            "GET /ok HTTP/1.1\r\nHost: local\r\n\r\nGET /slow HTTP/1.1\r\nHost: local\r\n\r\n",
            "pipeline",
        ),
    ] {
        timeout(Duration::from_secs(5), exercise(req, mode, &["/slow"]))
            .await
            .unwrap_or_else(|_| panic!("timed out: {mode} {req:?}"));
    }
}

#[tokio::test]
async fn ignore_non_peer_terminations_and_finished_requests() {
    for (req, mode) in [
        (GET, "off"),
        (GET, "abort"),
        (GET, "shutdown"),
        (GET, "early-shutdown"),
        (
            "POST /unread HTTP/1.1\r\nHost: local\r\nContent-Length: 20\r\n\r\nx",
            "close",
        ),
        (
            "POST /unread HTTP/1.1\r\nHost: local\r\nTransfer-Encoding: chunked\r\n\r\nxx\r\n",
            "close",
        ),
        ("GET /ok HTTP/1.1\r\nHost: local\r\n\r\n", "response"),
        ("GET /cancel HTTP/1.1\r\nHost: local\r\n\r\n", "close"),
        ("GET /ok HTTP/1.1\r\nHost: local\r\n\r\n", "allow-half"),
        ("GET /stream HTTP/1.1\r\nHost: local\r\n\r\n", "response"),
        (
            "GET /outer-timeout HTTP/1.1\r\nHost: local\r\n\r\n",
            "response",
        ),
        ("GET /slow HTTP/1.1\r\nHost:", "headers"),
        (
            "GET /slow HTTP/1.1\r\nHost: local\r\nConnection: upgrade\r\nUpgrade: \
             websocket\r\n\r\n",
            "upgrade",
        ),
        (
            "CONNECT local:443 HTTP/1.1\r\nHost: local\r\n\r\n",
            "upgrade",
        ),
    ] {
        timeout(Duration::from_secs(5), exercise(req, mode, &[]))
            .await
            .unwrap_or_else(|_| panic!("timed out: {mode} {req:?}"));
    }
}

#[cfg(feature = "rustls")]
#[tokio::test]
async fn rustls_disconnect_after_reuse() {
    for mode in ["rustls", "rustls-half", "rustls-notify"] {
        timeout(Duration::from_secs(5), exercise(GET, mode, &["/slow"]))
            .await
            .unwrap_or_else(|_| panic!("timed out: {mode}"));
    }
}

#[tokio::test]
async fn pending_request_body_on_disconnect() {
    for mode in [
        "close",
        #[cfg(feature = "rustls")]
        "rustls",
    ] {
        for path in ["/slow", "/read"] {
            let request =
                format!("POST {path} HTTP/1.1\r\nHost: local\r\nContent-Length: 1\r\n\r\nx");
            timeout(Duration::from_secs(5), exercise(&request, mode, &[path]))
                .await
                .unwrap_or_else(|_| panic!("timed out: {mode} {request:?}"));
        }
        for path in ["hold", "drop", "read"] {
            for body in [
                "Content-Length: 20\r\n\r\nx",
                "Transfer-Encoding: chunked\r\n\r\nxx\r\n",
                "Expect: 100-continue\r\nContent-Length: 20\r\n\r\n",
            ] {
                let request = format!("POST /{path} HTTP/1.1\r\nHost: local\r\n{body}");
                timeout(Duration::from_secs(5), exercise(&request, mode, &[]))
                    .await
                    .unwrap_or_else(|_| panic!("timed out: {mode} {request:?}"));
            }
        }
    }
}

#[tokio::test]
async fn callbacks_do_not_cross_connections() {
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        tasks.spawn(exercise(GET, "close", &["/slow"]));
        tasks.spawn(exercise(GET, "off", &[]));
    }
    timeout(Duration::from_secs(10), tasks.join_all())
        .await
        .unwrap();
}

#[cfg(all(feature = "http2", feature = "client"))]
#[tokio::test]
async fn http2_has_no_disconnect_extension() {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use volo::net::DefaultIncoming;

    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (ready, mut started) = mpsc::unbounded_channel();
        let (hits, _) = mpsc::unbounded_channel();
        let mut server = Server::new(Probe { ready, hits });
        server.http1_config().set_disconnect_notifications(true);
        let server = tokio::spawn(server.run(DefaultIncoming::from(listener)));
        let stream = TcpStream::connect(addr).await.unwrap();
        let (mut client, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                .await
                .unwrap();
        let driver = tokio::spawn(connection);
        let req = http::Request::builder()
            .uri("http://local/slow")
            .body(Body::empty())
            .unwrap();
        let response = client.send_request(req);
        assert_eq!(started.recv().await, Some(false));
        drop(response);
        driver.abort();
        server.abort();
    })
    .await
    .unwrap();
}
