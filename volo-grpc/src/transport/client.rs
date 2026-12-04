use std::{any::Any, io, marker::PhantomData, net::SocketAddr, sync::Arc};

use http::{
    HeaderValue,
    header::{CONTENT_TYPE, TE},
};
use motore::Service;
use tokio::io::{AsyncRead, AsyncWrite};
use volo::net::{
    Addr,
    dial::{DefaultMakeTransport, MakeTransport},
};

use super::connect::ConnPool;
use crate::{
    Code, Request, Response, Status,
    body::boxed,
    client::Http2Config,
    codec::{
        compression::{ACCEPT_ENCODING_HEADER, ENCODING_HEADER},
        decode::Kind,
    },
    context::ClientContext,
};

/// The client's transport: sends each request over the HTTP/2 connection to its address, dialed
/// with `MkT` and shared by every request to that address.
///
/// The service runs over contexts of the transport's address type.
pub struct ClientTransport<U, MkT: MakeTransport = DefaultMakeTransport> {
    pool: Arc<ConnPool<MkT>>,
    _marker: PhantomData<fn(U)>,
}

impl<U, MkT> Clone for ClientTransport<U, MkT>
where
    MkT: MakeTransport,
{
    fn clone(&self) -> Self {
        Self {
            pool: Arc::clone(&self.pool),
            _marker: self._marker,
        }
    }
}

impl<U, MkT> ClientTransport<U, MkT>
where
    MkT: MakeTransport,
    MkT::Conn: AsyncRead + AsyncWrite + Unpin,
{
    /// Creates a new [`ClientTransport`] that dials with `make_transport`, with the given HTTP/2
    /// configuration.
    pub fn new(http2_config: &Http2Config, make_transport: MkT) -> Self {
        ClientTransport {
            pool: Arc::new(ConnPool::new(http2_config, make_transport)),
            _marker: PhantomData,
        }
    }
}

impl<T, U, MkT> Service<ClientContext<MkT::Address>, Request<T>> for ClientTransport<U, MkT>
where
    T: crate::message::SendEntryMessage + Send + 'static,
    U: crate::message::RecvEntryMessage + 'static,
    MkT: MakeTransport,
    MkT::Conn: AsyncRead + AsyncWrite + Unpin,
{
    type Response = Response<U>;

    type Error = Status;

    #[cfg_attr(not(feature = "compress"), allow(unused_variables))]
    async fn call(
        &self,
        cx: &mut ClientContext<MkT::Address>,
        volo_req: Request<T>,
    ) -> Result<Self::Response, Self::Error> {
        // SAFETY: parameters controlled by volo-grpc are guaranteed to be valid.
        // get the call address from the context
        let target = cx.rpc_info.callee().address().ok_or_else(|| {
            io::Error::new(std::io::ErrorKind::InvalidData, "address is required")
        })?;

        let (metadata, extensions, message) = volo_req.into_parts();
        let path = cx.rpc_info.method();
        let rpc_config = cx.rpc_info.config();
        let accept_compressions = &rpc_config.accept_compressions;

        // select the compression algorithm with the highest priority by user's config
        let send_compression = rpc_config
            .send_compressions
            .as_ref()
            .map(|config| config[0]);

        let body = http_body_util::StreamBody::new(message.into_body(send_compression));

        let mut req = http::Request::builder()
            .version(http::Version::HTTP_2)
            .method(http::Method::POST)
            .uri(build_uri(&authority_of(&target), path)?)
            .extension(extensions)
            .body(body)
            .map_err(|err| Status::from_error(err.into()))?;
        *req.headers_mut() = metadata.into_headers();
        req.headers_mut()
            .insert(TE, HeaderValue::from_static("trailers"));
        req.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/grpc"));

        // insert compression headers
        if let Some(send_compression) = send_compression {
            req.headers_mut()
                .insert(ENCODING_HEADER, send_compression.into_header_value());
        }
        if let Some(accept_compressions) = accept_compressions {
            if !accept_compressions.is_empty() {
                if let Some(header_value) =
                    accept_compressions[0].into_accept_encoding_header_value(accept_compressions)
                {
                    req.headers_mut()
                        .insert(ACCEPT_ENCODING_HEADER, header_value);
                }
            }
        }
        cx.stats.record_make_transport_start_at();

        let mut checkout = self
            .pool
            .checkout(target.clone())
            .await
            .map_err(|err| Status::from_error(err.into()))?;
        let resp = loop {
            match checkout.sender.try_send_request(req).await {
                Ok(resp) => break resp,
                Err(mut err) => match err.take_message() {
                    Some(unsent) if checkout.reused => {
                        self.pool.evict(&target, checkout.generation);
                        checkout = self
                            .pool
                            .checkout(target.clone())
                            .await
                            .map_err(|err| Status::from_error(err.into()))?;
                        req = unsent;
                    }
                    _ => return Err(Status::from_error(err.into_error().into())),
                },
            }
        };

        cx.stats.record_make_transport_end_at();

        let status_code = resp.status();
        let headers = resp.headers();

        if let Some(status) = Status::from_header_map(headers) {
            if status.code() != Code::Ok {
                return Err(status);
            }
        }
        let path = cx.rpc_info.method();
        let rpc_config = cx.rpc_info.config();

        #[cfg(not(feature = "compress"))]
        let accept_compression = None;
        #[cfg(feature = "compress")]
        let accept_compression =
            crate::codec::compression::CompressionEncoding::from_encoding_header(
                headers,
                &rpc_config.accept_compressions,
            )?;

        let (parts, body) = resp.into_parts();

        let body = U::from_body(
            Some(path),
            boxed(body),
            Kind::Response(status_code),
            accept_compression,
        )?;
        let resp = hyper::Response::from_parts(parts, body);
        Ok(Response::from_http(resp))
    }
}

/// Preserves normal TCP socket addresses but hex-encodes other address types.
fn authority_of<A>(addr: &A) -> String
where
    A: Addr,
{
    if let Some(socket_addr) = (addr as &dyn Any).downcast_ref::<SocketAddr>() {
        return socket_addr.to_string();
    }
    let text = addr.to_string();
    if text.is_empty() {
        // An authority cannot be empty, and nothing is routed on this one.
        return "volo".to_owned();
    }
    hex::encode(text)
}

fn build_uri(authority: &str, path: &str) -> Result<hyper::Uri, Status> {
    hyper::Uri::builder()
        .scheme(http::uri::Scheme::HTTP)
        .authority(authority)
        .path_and_query(path)
        .build()
        .map_err(|err| Status::from_error(err.into()))
}

#[cfg(test)]
mod tests {
    use std::{fmt, net::SocketAddr};

    use super::{authority_of, build_uri};

    /// An address whose display form is not a URI authority, as a Unix socket path is.
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct PathAddr(&'static str);

    impl fmt::Display for PathAddr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    #[test]
    fn socket_addresses_are_their_own_authority() {
        let v4: SocketAddr = "127.0.0.1:8000".parse().unwrap();
        let v6: SocketAddr = "[::1]:8000".parse().unwrap();
        assert_eq!(authority_of(&v4), "127.0.0.1:8000");
        assert_eq!(authority_of(&v6), "[::1]:8000");
    }

    #[test]
    fn other_addresses_are_hex_encoded_into_an_authority() {
        let authority = authority_of(&PathAddr("/tmp/rpc.sock"));
        assert_eq!(authority, "2f746d702f7270632e736f636b");
        assert!(authority.parse::<http::uri::Authority>().is_ok());
    }

    #[test]
    fn an_address_that_prints_as_nothing_still_gets_an_authority() {
        let authority = authority_of(&PathAddr(""));
        assert!(authority.parse::<http::uri::Authority>().is_ok());
    }

    #[test]
    fn test_build_uri_ip() {
        let path = "/path?query=1";
        let uri = "http://127.0.0.1:8000/path?query=1"
            .parse::<hyper::Uri>()
            .unwrap();
        assert_eq!(build_uri("127.0.0.1:8000", path).unwrap(), uri);
    }

    #[test]
    fn test_build_uri_hex_authority() {
        let path = "/path?query=1";
        let uri = "http://2f746d702f7270632e736f636b/path?query=1"
            .parse::<hyper::Uri>()
            .unwrap();
        assert_eq!(build_uri("2f746d702f7270632e736f636b", path).unwrap(), uri);
    }

    fn is_unpin<T: Unpin>() {}

    #[test]
    fn test_is_unpin() {
        is_unpin::<super::ClientTransport<()>>();
    }
}
