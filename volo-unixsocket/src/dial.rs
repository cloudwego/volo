use std::{io, time::Duration};

use tokio::net::UnixStream;
use volo::net::dial::MakeTransport;

use crate::{UnixAddr, UnixConn, UnixReadHalf, UnixWriteHalf};

/// Dials Unix domain sockets.
///
/// Its address type is [`UnixAddr`]. Compose it with the default maker through
/// [`volo::net::dial::EitherMakeTransport`] to reach TCP as well; the composed maker's address
/// type is then `Either<UnixAddr, std::net::SocketAddr>`.
///
/// Only the connect timeout applies: a Unix socket has no per-socket read or write timeout, and
/// the protocol layer's RPC timeout covers the I/O.
#[derive(Clone, Debug, Default)]
pub struct UnixMakeTransport {
    connect_timeout: Option<Duration>,
}

impl UnixMakeTransport {
    pub const fn new() -> Self {
        Self {
            connect_timeout: None,
        }
    }

    pub const fn connect_timeout(&self) -> Option<Duration> {
        self.connect_timeout
    }
}

impl MakeTransport for UnixMakeTransport {
    type Address = UnixAddr;
    type Conn = UnixConn;
    type ReadHalf = UnixReadHalf;
    type WriteHalf = UnixWriteHalf;

    async fn make_connection(&self, addr: UnixAddr) -> io::Result<UnixConn> {
        let path = addr.as_pathname().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "cannot connect to unnamed socket",
            )
        })?;
        let connect = UnixStream::connect(path);
        let stream = match self.connect_timeout {
            Some(timeout) => tokio::time::timeout(timeout, connect).await??,
            None => connect.await?,
        };
        Ok(UnixConn::new(stream))
    }

    fn set_connect_timeout(&mut self, timeout: Option<Duration>) {
        self.connect_timeout = timeout;
    }

    fn set_read_timeout(&mut self, _timeout: Option<Duration>) {}

    fn set_write_timeout(&mut self, _timeout: Option<Duration>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The single-address contract: the maker connects to exactly the address it is given and
    /// surfaces the error instead of falling back elsewhere.
    #[tokio::test]
    async fn make_transport_failure_is_reported() {
        let maker = UnixMakeTransport::new();
        let missing = UnixAddr::from_pathname("/tmp/volo-unixsocket-nonexistent.sock").unwrap();
        assert!(maker.make_transport(missing).await.is_err());

        let unnamed = UnixAddr::from_pathname("").unwrap();
        let err = maker.make_transport(unnamed).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrNotAvailable);
    }
}
