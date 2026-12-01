use std::task::{Context, Poll};

use hyper::body::Incoming;
use volo::net::Addr;

use crate::{
    body::{BoxBody, boxed},
    metadata::HEADER_TRANS_REMOTE_ADDR,
};

/// The transport-level peer address of the connection a request arrived on, carried in the
/// request's extensions from [`IncomingService`] to the server's
/// [`MetaService`](super::MetaService).
#[derive(Clone, Debug)]
pub(crate) struct PeerAddr<A>(pub(crate) A);

/// Per-connection service of the gRPC server: stamps the peer address of the connection on every
/// request, as the remote-address header when the peer did not send one and as a typed
/// [`PeerAddr`] extension.
#[derive(Clone, Debug)]
pub struct IncomingService<S, A> {
    inner: S,
    peer_addr: Option<A>,
}

impl<S, A> IncomingService<S, A> {
    pub fn new(inner: S, peer_addr: Option<A>) -> Self {
        Self { inner, peer_addr }
    }
}

impl<S, A> tower::Service<hyper::Request<Incoming>> for IncomingService<S, A>
where
    S: tower::Service<hyper::Request<BoxBody>>,
    A: Addr,
{
    type Response = S::Response;

    type Error = S::Error;

    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: hyper::Request<Incoming>) -> Self::Future {
        if let Some(addr) = &self.peer_addr {
            if !req.headers().contains_key(HEADER_TRANS_REMOTE_ADDR) {
                if let Ok(addr) = addr.to_string().parse() {
                    req.headers_mut().insert(HEADER_TRANS_REMOTE_ADDR, addr);
                }
            }
            req.extensions_mut().insert(PeerAddr(addr.clone()));
        }

        self.inner.call(req.map(boxed))
    }
}
