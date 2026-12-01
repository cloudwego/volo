use std::net::SocketAddr;

use tokio::task;
use volo_grpc::server::{Server, ServiceBuilder};

pub struct S {
    addr: SocketAddr,
}

impl S {
    pub fn new(addr: SocketAddr) -> Self {
        Self { addr }
    }
}

impl volo_gen::proto_gen::helloworld::Greeter for S {
    async fn say_hello(
        &self,
        req: volo_grpc::Request<volo_gen::proto_gen::helloworld::HelloRequest>,
    ) -> Result<volo_grpc::Response<volo_gen::proto_gen::helloworld::HelloReply>, volo_grpc::Status>
    {
        let resp = volo_gen::proto_gen::helloworld::HelloReply {
            message: format!("Hello, {}!  from {}", req.get_ref().name, self.addr).into(),
        };
        Ok(volo_grpc::Response::new(resp))
    }
}

#[volo::main]
async fn main() {
    println!("start server");
    let addr1: SocketAddr = "[::]:8080".parse().unwrap();
    let addr2: SocketAddr = "[::]:8081".parse().unwrap();

    let handle1 = task::spawn(async move {
        Server::new()
            .add_service(
                ServiceBuilder::new(volo_gen::proto_gen::helloworld::GreeterServer::new(S::new(
                    addr1,
                )))
                .build(),
            )
            .run(addr1)
            .await
            .unwrap();
    });
    let handle2 = task::spawn(async move {
        Server::new()
            .add_service(
                ServiceBuilder::new(volo_gen::proto_gen::helloworld::GreeterServer::new(S::new(
                    addr2,
                )))
                .build(),
            )
            .run(addr2)
            .await
            .unwrap();
    });
    let (_result1, _result2) = tokio::join!(handle1, handle2);

    println!("shutdown");
    // println!("{} {}", result1.unwrap(), result2.unwrap());
}
