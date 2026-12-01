//! Real socket regressions for the client's address fallback: destination-keyed, acquisition-only.

use std::{net::SocketAddr, time::Duration};

use tokio::{io::AsyncReadExt, net::TcpListener, task::JoinHandle};
use volo::net::{
    DefaultIncoming, Either,
    dial::{DefaultMakeTransport, EitherMakeTransport},
};
use volo_gen::thrift_gen::hello::{
    HelloRequest, HelloResponse, HelloService, HelloServiceClientBuilder, HelloServiceServer,
};
use volo_thrift::client::CallOpt;

struct Echo(&'static str);

impl HelloService for Echo {
    async fn hello(&self, _: HelloRequest) -> Result<HelloResponse, volo_thrift::ServerError> {
        Ok(HelloResponse {
            message: self.0.into(),
            _field_mask: None,
        })
    }
}

struct Server {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(label: &'static str, listener: TcpListener) -> Self {
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            HelloServiceServer::new(Echo(label))
                .run(DefaultIncoming::from(listener))
                .await
                .unwrap();
        });
        Self { address, task }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn request() -> HelloRequest {
    HelloRequest {
        name: "test".into(),
        hello: None,
        _field_mask: None,
    }
}

/// A primary address nobody listens on yet.
async fn reserve_address() -> SocketAddr {
    let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = reserved.local_addr().unwrap();
    drop(reserved);
    address
}

/// `make_transport_with` keeps an address and a fallback pair set before the transport switch,
/// converted into the new transport's address type.
#[tokio::test]
async fn an_address_set_before_the_transport_switch_is_converted() {
    let primary_addr = reserve_address().await;
    let fallback = Server::start("fallback", TcpListener::bind("127.0.0.1:0").await.unwrap()).await;
    let client = HelloServiceClientBuilder::new("hello")
        .address(primary_addr)
        .with_fallback(primary_addr, fallback.address)
        .fallback_cooldown(None)
        .make_transport_with(
            EitherMakeTransport::new(DefaultMakeTransport::new(), DefaultMakeTransport::new()),
            Either::Right,
        )
        .build();

    let resp = client.hello(request()).await.unwrap();
    assert_eq!(resp.message.as_str(), "fallback");
}

#[tokio::test]
async fn fallback_pool_does_not_delay_primary_recovery() {
    let primary_addr = reserve_address().await;
    let fallback = Server::start("fallback", TcpListener::bind("127.0.0.1:0").await.unwrap()).await;
    let client = HelloServiceClientBuilder::new("hello")
        .address(primary_addr)
        .with_fallback(primary_addr, fallback.address)
        .fallback_cooldown(None)
        .rpc_timeout(Some(Duration::from_secs(3)))
        .build();

    for _ in 0..2 {
        assert_eq!(client.hello(request()).await.unwrap().message, "fallback");
    }

    let primary = Server::start("primary", TcpListener::bind(primary_addr).await.unwrap()).await;
    assert_eq!(primary.address, primary_addr);
    for _ in 0..2 {
        assert_eq!(client.hello(request()).await.unwrap().message, "primary");
    }

    // A caller-selected address other than the primary is dialed as it is, fallback or not.
    assert_eq!(
        client
            .clone()
            .with_callopt(CallOpt {
                address: Some(fallback.address),
                ..Default::default()
            })
            .hello(request())
            .await
            .unwrap()
            .message,
        "fallback"
    );
}

#[tokio::test]
async fn a_cooldown_skips_the_primary_until_it_expires() {
    let primary_addr = reserve_address().await;
    let fallback = Server::start("fallback", TcpListener::bind("127.0.0.1:0").await.unwrap()).await;
    let client = HelloServiceClientBuilder::new("hello")
        .address(primary_addr)
        .with_fallback(primary_addr, fallback.address)
        .fallback_cooldown(Some(Duration::from_millis(300)))
        .rpc_timeout(Some(Duration::from_secs(3)))
        .build();

    // The first request probes the primary and falls back; that failure starts the cooldown.
    assert_eq!(client.hello(request()).await.unwrap().message, "fallback");

    // The primary is back, but the cooldown is still running.
    let primary = Server::start("primary", TcpListener::bind(primary_addr).await.unwrap()).await;
    assert_eq!(primary.address, primary_addr);
    assert_eq!(client.hello(request()).await.unwrap().message, "fallback");

    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(client.hello(request()).await.unwrap().message, "primary");
}

#[tokio::test]
async fn do_not_replay_after_primary_receives_request_bytes() {
    let fallback = Server::start("fallback", TcpListener::bind("127.0.0.1:0").await.unwrap()).await;
    let primary = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = primary.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = primary.accept().await.unwrap();
        stream.read_exact(&mut [0u8]).await.unwrap();
        // Close without a response, after the request has been sent.
    });

    #[cfg(feature = "multiplex")]
    let modes = [false, true].as_slice();
    #[cfg(not(feature = "multiplex"))]
    let modes = [false].as_slice();

    for &multiplex in modes {
        let listener = if multiplex {
            // Give the multiplex run a fresh address and receiver.
            Some(TcpListener::bind("127.0.0.1:0").await.unwrap())
        } else {
            None
        };
        let address = listener
            .as_ref()
            .map(TcpListener::local_addr)
            .transpose()
            .unwrap()
            .unwrap_or(primary_addr);
        let observer = listener.map(|listener| {
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                stream.read_exact(&mut [0u8]).await.unwrap();
            })
        });
        let builder = HelloServiceClientBuilder::new("hello")
            .address(address)
            .with_fallback(address, fallback.address)
            .rpc_timeout(Some(Duration::from_secs(3)));
        #[cfg(feature = "multiplex")]
        let builder = builder.multiplex(multiplex);
        #[cfg(not(feature = "multiplex"))]
        let _ = multiplex;
        let error = builder.build().hello(request()).await.unwrap_err();
        assert!(!error.is_connect_failure(), "{error}");
        if let Some(observer) = observer {
            observer.await.unwrap();
        }
    }
    peer.await.unwrap();
}
