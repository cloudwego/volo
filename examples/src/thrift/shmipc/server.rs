pub struct S;

impl volo_gen::thrift_gen::hello::HelloService for S {
    async fn hello(
        &self,
        req: volo_gen::thrift_gen::hello::HelloRequest,
    ) -> Result<volo_gen::thrift_gen::hello::HelloResponse, volo_thrift::ServerError> {
        println!("req: {req:?}");
        let resp = volo_gen::thrift_gen::hello::HelloResponse {
            message: format!("Hello, {}!", req.name).into(),
            _field_mask: None,
        };
        Ok(resp)
    }
}

#[volo::main]
async fn main() {
    let subscriber = tracing_subscriber::FmtSubscriber::builder()
        .with_max_level(tracing::Level::WARN)
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("setting default subscriber failed");

    let shmipc_addr = volo_shmipc::Address::from(
        std::os::unix::net::SocketAddr::from_pathname("/tmp/hello_test.sock").unwrap(),
    );
    // Clients that cannot use shared memory connect to the Unix socket listener instead.
    let fallback_addr =
        volo_unixsocket::UnixAddr::from_pathname("/tmp/hello_fallback.sock").unwrap();

    volo_gen::thrift_gen::hello::HelloServiceServer::new(S)
        .run(volo::net::EitherIncoming::new(shmipc_addr, fallback_addr))
        .await
        .unwrap();
}
