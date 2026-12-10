use http::uri::Scheme;
use motore::service::UnaryService;
use tokio::io::{AsyncRead, AsyncWrite};
use volo::net::dial::MakeTransport;
#[cfg(feature = "__tls")]
use volo::net::{
    Either,
    tls::{TlsConnector, TlsStream},
};

use super::protocol::ClientTransportConfig;
use crate::error::{
    ClientError,
    client::{bad_scheme, request_error},
};

pub struct ConnectorBuilder<'a, MkT> {
    mk_transport: MkT,
    #[cfg(feature = "__tls")]
    tls_connector: Option<TlsConnector>,
    #[allow(unused)] // for non-tls
    config: &'a ClientTransportConfig,
}

impl<'a, MkT> ConnectorBuilder<'a, MkT> {
    pub fn new(config: &'a ClientTransportConfig, mk_transport: MkT) -> Self {
        Self {
            mk_transport,
            #[cfg(feature = "__tls")]
            tls_connector: None,
            config,
        }
    }

    #[cfg(feature = "__tls")]
    pub fn with_tls(self) -> Self {
        self.with_tls_connector(default_tls_connector())
    }

    #[cfg(feature = "__tls")]
    pub fn with_tls_connector(mut self, tls_connector: TlsConnector) -> Self {
        if self.config.disable_tls {
            panic!("Try calling `ConnectorBuilder::with_tls_connector` with TLS disabled");
        }
        // A connector given by hand wins over the default one.
        if self.tls_connector.is_none() {
            self.tls_connector = Some(tls_connector);
        }
        self
    }

    pub fn build(self) -> HttpMakeConnection<MkT> {
        let this = self;

        #[cfg(feature = "__tls")]
        let this = if this.config.disable_tls {
            this
        } else {
            // If the feature `tls` is enabled and it is not disabled by config, just use a default
            // config for creating a `TlsConnector`.
            this.with_tls()
        };

        HttpMakeConnection {
            mk_transport: this.mk_transport,
            #[cfg(feature = "__tls")]
            tls_connector: this.tls_connector,
        }
    }
}

#[cfg(feature = "__tls")]
fn default_tls_connector() -> TlsConnector {
    TlsConnector::builder()
        .with_alpn_protocols([
            #[cfg(feature = "http2")]
            "h2",
            #[cfg(feature = "http1")]
            "http/1.1",
        ])
        .build()
        .unwrap_or_default()
}

/// The peer of one request: its scheme and its address in the client's address type.
#[derive(Clone, Debug)]
pub(super) struct PeerInfo<A> {
    pub scheme: Scheme,
    pub address: A,
    #[cfg(feature = "__tls")]
    pub name: faststr::FastStr,
}

/// The connection a request runs over: the transport's connection, inside a TLS session for
/// `https`.
#[cfg(feature = "__tls")]
pub(crate) type HttpIo<C> = Either<TlsStream<C>, C>;

/// The connection a request runs over: the transport's connection.
#[cfg(not(feature = "__tls"))]
pub(crate) type HttpIo<C> = C;

/// Dials the peer of a request with the client's [`MakeTransport`] and, for `https`, runs the TLS
/// handshake over the connection.
#[derive(Clone, Debug)]
pub struct HttpMakeConnection<MkT> {
    mk_transport: MkT,
    #[cfg(feature = "__tls")]
    tls_connector: Option<TlsConnector>,
}

impl<MkT> HttpMakeConnection<MkT> {
    pub fn builder(config: &ClientTransportConfig, mk_transport: MkT) -> ConnectorBuilder<'_, MkT> {
        ConnectorBuilder::new(config, mk_transport)
    }
}

impl<MkT> UnaryService<PeerInfo<MkT::Address>> for HttpMakeConnection<MkT>
where
    MkT: MakeTransport,
    MkT::Conn: AsyncRead + AsyncWrite + Unpin,
{
    type Response = HttpIo<MkT::Conn>;
    type Error = ClientError;

    async fn call(&self, peer: PeerInfo<MkT::Address>) -> Result<Self::Response, Self::Error> {
        // A scheme the connector cannot serve is rejected before anything is dialed.
        let https = peer.scheme == Scheme::HTTPS;
        if !https && peer.scheme != Scheme::HTTP {
            return Err(bad_scheme(peer.scheme));
        }
        #[cfg(feature = "__tls")]
        let tls_connector = match (https, &self.tls_connector) {
            (true, Some(tls_connector)) => Some(tls_connector),
            (true, None) => return Err(bad_scheme(peer.scheme)),
            (false, _) => None,
        };
        #[cfg(not(feature = "__tls"))]
        if https {
            return Err(bad_scheme(peer.scheme));
        }

        tracing::debug!("[Volo-HTTP] connecting to target: {peer:?}");
        let conn = match self
            .mk_transport
            .make_connection(peer.address.clone())
            .await
        {
            Ok(conn) => conn,
            Err(err) => {
                tracing::warn!("[Volo-HTTP] failed to make connection, error: {err}");
                return Err(request_error(err).with_address(&peer.address));
            }
        };

        #[cfg(feature = "__tls")]
        if let Some(tls_connector) = tls_connector {
            // FIXME: tokio-rustls does not support setting alpn for each connection
            tracing::debug!(
                "[Volo-HTTP] try to make tls handshake, name: {:?}",
                peer.name
            );
            return match tls_connector.connect(&peer.name, conn).await {
                Ok(stream) => Ok(Either::Left(stream)),
                Err(err) => {
                    tracing::warn!("[Volo-HTTP] failed to make tls connection, error: {err}");
                    Err(request_error(err))
                }
            };
        }
        #[cfg(feature = "__tls")]
        {
            Ok(Either::Right(conn))
        }
        #[cfg(not(feature = "__tls"))]
        {
            Ok(conn)
        }
    }
}
