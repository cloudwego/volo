//! The client builder's configuration paths over real sockets: discovery and load balancing in
//! either order, the default load-balance configuration with the other knobs, the transport
//! switch, and the fallback settings `build` reports or ignores.

use std::{net::SocketAddr, time::Duration};

use tokio::{net::TcpListener, task::JoinHandle};
use volo::{
    discovery::StaticDiscover,
    loadbalance::{DefaultLbConfig, random::WeightedRandomBalance},
    net::{
        DefaultIncoming,
        dial::{DefaultMakeTransport, EitherMakeTransport},
    },
};
use volo_gen::thrift_gen::hello::{
    HelloRequest, HelloResponse, HelloService, HelloServiceClientBuilder, HelloServiceServer,
};
use volo_thrift::ClientError;

struct Echo;

impl HelloService for Echo {
    async fn hello(&self, req: HelloRequest) -> Result<HelloResponse, volo_thrift::ServerError> {
        Ok(HelloResponse {
            message: req.name,
            _field_mask: None,
        })
    }
}

struct Server {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            HelloServiceServer::new(Echo)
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
        name: "builder".into(),
        hello: None,
        _field_mask: None,
    }
}

/// An address nobody listens on.
async fn reserve_address() -> SocketAddr {
    let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = reserved.local_addr().unwrap();
    drop(reserved);
    address
}

#[tokio::test]
async fn discovery_and_load_balancing_configure_in_either_order() {
    let server = Server::start().await;
    let discover = StaticDiscover::from(vec![server.address]);

    let discover_first = HelloServiceClientBuilder::new("hello")
        .discover(discover.clone())
        .load_balance(WeightedRandomBalance::<(), SocketAddr>::new())
        .retry_count(1)
        .build();
    let resp = discover_first.hello(request()).await.unwrap();
    assert_eq!(resp.message.as_str(), "builder");

    let load_balance_first = HelloServiceClientBuilder::new("hello")
        .load_balance(WeightedRandomBalance::<(), SocketAddr>::new())
        .discover(discover)
        .retry_count(1)
        .build();
    let resp = load_balance_first.hello(request()).await.unwrap();
    assert_eq!(resp.message.as_str(), "builder");
}

#[tokio::test]
async fn the_default_load_balance_config_and_the_other_knobs_apply() {
    let server = Server::start().await;

    let client = HelloServiceClientBuilder::new("hello")
        .mk_load_balance(DefaultLbConfig::new().retry_count(1))
        .address(server.address)
        .caller_name("caller")
        .rpc_timeout(Some(Duration::from_secs(2)))
        .connect_timeout(Some(Duration::from_millis(500)))
        .read_write_timeout(Some(Duration::from_secs(2)))
        .enable_biz_error(true)
        .build();
    let resp = client.hello(request()).await.unwrap();
    assert_eq!(resp.message.as_str(), "builder");

    let without_timeout_layer = HelloServiceClientBuilder::new("hello")
        .address(server.address)
        .disable_timeout_layer()
        .build();
    let resp = without_timeout_layer.hello(request()).await.unwrap();
    assert_eq!(resp.message.as_str(), "builder");
}

/// An address already set is kept across `make_transport` only when the address type stays the
/// same; otherwise the builder refuses with instructions.
#[tokio::test]
#[should_panic(expected = "address type differs")]
async fn make_transport_rejects_an_address_of_another_type() {
    let address: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let _ = HelloServiceClientBuilder::new("hello")
        .address(address)
        .make_transport(EitherMakeTransport::new(
            DefaultMakeTransport::new(),
            DefaultMakeTransport::new(),
        ));
}

/// `build` notes (at debug level) when the client's address is not the fallback's primary: requests
/// to that address never fall back, so they fail to connect.
#[tokio::test]
async fn a_fallback_covers_only_requests_addressed_to_its_primary() {
    let fallback = Server::start().await;
    let primary = reserve_address().await;
    let elsewhere = reserve_address().await;

    let client = HelloServiceClientBuilder::new("hello")
        .address(elsewhere)
        .with_fallback(primary, fallback.address)
        .fallback_cooldown(None)
        .build();
    let err = client.hello(request()).await.unwrap_err();
    assert!(matches!(err, ClientError::Connect(_)), "{err:?}");
}

/// A fallback equal to its primary is ignored with a warning; the request fails like one without
/// a fallback.
#[tokio::test]
async fn a_fallback_equal_to_its_primary_is_ignored() {
    let primary = reserve_address().await;

    let client = HelloServiceClientBuilder::new("hello")
        .address(primary)
        .with_fallback(primary, primary)
        .build();
    let err = client.hello(request()).await.unwrap_err();
    assert!(matches!(err, ClientError::Connect(_)), "{err:?}");
}
