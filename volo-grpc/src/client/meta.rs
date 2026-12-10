use std::{net::SocketAddr, str::FromStr};

use metainfo::{Backward, Forward};
use volo::{Service, context::Context, net::Addr};

use crate::{
    Request, Response, Status,
    context::ClientContext,
    metadata::{
        DESTINATION_METHOD, DESTINATION_SERVICE, HEADER_TRANS_REMOTE_ADDR, KeyAndValueRef,
        MetadataKey, SOURCE_SERVICE,
    },
};

#[derive(Clone)]
pub struct MetaService<S> {
    inner: S,
}

impl<S> MetaService<S> {
    pub fn new(inner: S) -> Self {
        Self { inner }
    }
}

impl<T, U, S, A> Service<ClientContext<A>, Request<T>> for MetaService<S>
where
    S: Service<ClientContext<A>, Request<T>, Response = Response<U>, Error = Status>
        + Send
        + 'static
        + Sync,
    T: Send + 'static,
    A: Addr,
{
    type Response = S::Response;

    type Error = S::Error;

    async fn call(
        &self,
        cx: &mut ClientContext<A>,
        mut volo_req: Request<T>,
    ) -> Result<Self::Response, Self::Error> {
        let metadata = volo_req.metadata_mut();
        _ = metainfo::METAINFO.with(|metainfo| {
            let metainfo = metainfo.borrow_mut();

            // persistents for multi-hops
            if let Some(ap) = metainfo.get_all_persistents() {
                for (key, value) in ap {
                    let key = metainfo::HTTP_PREFIX_PERSISTENT.to_owned() + key;
                    metadata.insert(MetadataKey::from_str(key.as_str())?, value.parse()?);
                }
            }

            // transients for one-hop
            if let Some(at) = metainfo.get_all_transients() {
                for (key, value) in at {
                    let key = metainfo::HTTP_PREFIX_TRANSIENT.to_owned() + key;
                    metadata.insert(MetadataKey::from_str(key.as_str())?, value.parse()?);
                }
            }

            // caller
            metadata.insert(SOURCE_SERVICE, cx.rpc_info.caller().service_name().parse()?);

            // callee
            metadata.insert(
                DESTINATION_SERVICE,
                cx.rpc_info.callee().service_name().parse()?,
            );
            metadata.insert(DESTINATION_METHOD, cx.rpc_info.method().parse()?);

            Ok::<(), Status>(())
        });

        let mut volo_resp = self.inner.call(cx, volo_req).await?;

        let metadata = volo_resp.metadata_mut();
        _ = metainfo::METAINFO.with(|metainfo| {
            let mut metainfo = metainfo.borrow_mut();

            // callee: the remote address reported by the peer fits a context only over socket
            // addresses; any other context keeps the header for a layer that can hold it.
            if let Some(ad) = metadata.get(HEADER_TRANS_REMOTE_ADDR) {
                let addr = ad.to_str()?.parse::<SocketAddr>();
                match addr {
                    Ok(addr) if !cx.rpc_info_mut().callee_mut().set_socket_addr(addr) => {}
                    _ => {
                        metadata.remove(HEADER_TRANS_REMOTE_ADDR);
                    }
                }
            }

            // backward
            let mut vec = Vec::with_capacity(metadata.len());
            for key_and_value in metadata.iter() {
                match key_and_value {
                    KeyAndValueRef::Ascii(k, v) => {
                        let k = k.as_str();
                        let v = v.to_str()?;
                        if k.starts_with(metainfo::HTTP_PREFIX_BACKWARD) {
                            vec.push(k.to_owned());
                            metainfo.strip_http_prefix_and_set_backward_downstream(k, v.to_owned());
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

        Ok(volo_resp)
    }
}
