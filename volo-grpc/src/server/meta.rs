use std::{
    cell::RefCell, marker::PhantomData, net::SocketAddr, str::FromStr, sync::Arc, task::Poll,
};

use futures::{FutureExt, future::BoxFuture};
use metainfo::{Backward, Forward};
use tracing::Instrument;
use volo::{FastStr, Service, context::Context, net::Addr};

use super::incoming::PeerAddr;
use crate::{
    Request, Response, Status,
    body::BoxBody,
    context::ServerContext,
    metadata::{
        DESTINATION_SERVICE, HEADER_TRANS_REMOTE_ADDR, KeyAndValueRef, MetadataKey, SOURCE_SERVICE,
    },
    tracing::{DefaultProvider, SpanProvider},
};

macro_rules! status_to_http {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(status) => return Ok(status.to_http()),
        }
    };
}

/// Turns hyper requests into volo requests with a [`ServerContext`]: it moves the gRPC metadata of
/// a request into the context and the metainfo, and the metainfo back into the response.
///
/// `A` is the address type of the server's contexts, the peer address type of its listener.
#[derive(Clone, Debug)]
pub struct MetaService<S, SP = DefaultProvider, A = SocketAddr> {
    inner: S,
    span_provider: SP,
    _marker: PhantomData<fn(A)>,
}

impl<S, SP, A> MetaService<S, SP, A> {
    pub fn new(inner: S, span_provider: SP) -> Self {
        MetaService {
            inner,
            span_provider,
            _marker: PhantomData,
        }
    }
}

impl<S, SP, A> tower::Service<hyper::Request<BoxBody>> for MetaService<S, SP, A>
where
    S: Service<ServerContext<A>, Request<BoxBody>, Response = Response<BoxBody>>
        + Clone
        + Send
        + Sync
        + 'static,
    S::Error: Into<Status>,
    SP: SpanProvider,
    A: Addr,
{
    type Response = hyper::Response<BoxBody>;

    type Error = Status;

    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: hyper::Request<BoxBody>) -> Self::Future {
        let inner = self.inner.clone();
        let span_provider = self.span_provider.clone();
        async move {
            let mut cx = ServerContext::<A>::default();
            let peer_addr = req.extensions().get::<PeerAddr<A>>().cloned();

            metainfo::METAINFO
                .scope(RefCell::new(metainfo::MetaInfo::default()), async move {
                    cx.rpc_info.set_method(FastStr::new(req.uri().path()));

                    let mut volo_req = Request::from_http(req);

                    let metadata = volo_req.metadata_mut();

                    let status = metainfo::METAINFO.with(|metainfo| {
                        let mut metainfo = metainfo.borrow_mut();

                        // caller
                        if let Some(source_service) = metadata.remove(SOURCE_SERVICE) {
                            let source_service = Arc::<str>::from(source_service.to_str()?);
                            let caller = cx.rpc_info_mut().caller_mut();
                            caller.set_service_name(source_service.into());
                            // A remote address sent by the peer wins over the address of the
                            // connection. It fits a context only over socket addresses; any
                            // other context keeps the header for a layer that can hold it.
                            if let Some(ad) = metadata.get(HEADER_TRANS_REMOTE_ADDR) {
                                let addr = ad.to_str()?.parse::<SocketAddr>();
                                match addr {
                                    Ok(addr) if !caller.set_socket_addr(addr) => {}
                                    _ => {
                                        metadata.remove(HEADER_TRANS_REMOTE_ADDR);
                                    }
                                }
                            }
                        }
                        // The connection's peer is the caller's address when no header set one,
                        // whatever headers the client sent.
                        let caller = cx.rpc_info_mut().caller_mut();
                        if caller.address.is_none() {
                            if let Some(PeerAddr(peer_addr)) = peer_addr {
                                caller.set_address(peer_addr);
                            }
                        }

                        // callee
                        if let Some(destination_service) = metadata.remove(DESTINATION_SERVICE) {
                            let destination_service =
                                Arc::<str>::from(destination_service.to_str()?);
                            cx.rpc_info_mut()
                                .callee_mut()
                                .set_service_name(destination_service.into());
                        }

                        // persistent and transient
                        let mut vec = Vec::with_capacity(metadata.len());
                        for key_and_value in metadata.iter() {
                            match key_and_value {
                                KeyAndValueRef::Ascii(k, v) => {
                                    let k = k.as_str();
                                    let v = v.to_str()?;
                                    if k.starts_with(metainfo::HTTP_PREFIX_PERSISTENT) {
                                        vec.push(k.to_owned());
                                        metainfo
                                            .strip_http_prefix_and_set_persistent(k, v.to_owned());
                                    } else if k.starts_with(metainfo::HTTP_PREFIX_TRANSIENT) {
                                        vec.push(k.to_owned());
                                        metainfo
                                            .strip_http_prefix_and_set_upstream(k, v.to_owned());
                                    }
                                }
                                _ => unreachable!(),
                            }
                        }
                        for k in vec {
                            metadata.remove(k);
                        }

                        Ok::<(), Status>(())
                    });
                    status_to_http!(status);
                    let span = span_provider.on_serve(&cx, metadata);
                    let volo_resp = match inner.call(&mut cx, volo_req).instrument(span).await {
                        Ok(resp) => resp,
                        Err(err) => {
                            span_provider.leave_serve(&cx);
                            return Ok(err.into().to_http());
                        }
                    };
                    span_provider.leave_serve(&cx);

                    let (mut metadata, extensions, message) = volo_resp.into_parts();

                    let status = metainfo::METAINFO.with(|metainfo| {
                        let metainfo = metainfo.borrow_mut();

                        // backward
                        if let Some(at) = metainfo.get_all_backward_transients() {
                            for (key, value) in at {
                                let key = metainfo::HTTP_PREFIX_BACKWARD.to_owned() + key;
                                metadata
                                    .insert(MetadataKey::from_str(key.as_str())?, value.parse()?);
                            }
                        }

                        Ok::<(), Status>(())
                    });
                    status_to_http!(status);

                    let mut resp = hyper::Response::new(message);
                    *resp.headers_mut() = metadata.into_headers();
                    *resp.extensions_mut() = extensions;
                    resp.headers_mut().insert(
                        http::header::CONTENT_TYPE,
                        http::header::HeaderValue::from_static("application/grpc"),
                    );
                    Ok(resp)
                })
                .await
        }
        .boxed()
    }
}
