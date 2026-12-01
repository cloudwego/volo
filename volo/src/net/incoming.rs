use std::{fmt, future::Future, io, net::SocketAddr};

use futures::future;
use tokio::net::TcpListener;

use super::{
    conn::{Conn, ConnInfo, Connection},
    either::Either,
};

/// The built-in listener: accepts TCP connections as [`Conn`]s.
#[derive(Debug)]
pub struct DefaultIncoming {
    listener: TcpListener,
}

impl MakeIncoming for DefaultIncoming {
    type Incoming = DefaultIncoming;

    async fn make_incoming(self) -> io::Result<Self::Incoming> {
        Ok(self)
    }
}

impl From<TcpListener> for DefaultIncoming {
    fn from(listener: TcpListener) -> Self {
        DefaultIncoming { listener }
    }
}

pub trait Incoming: fmt::Debug + Send + 'static {
    /// The connections this listener accepts.
    type Conn: Connection;

    /// Accepts the next connection, or `None` once the listener is exhausted.
    ///
    /// Combinators such as [`EitherIncoming`] race several listeners, so the returned future must
    /// be cancel safe: dropping it must not lose an accepted connection.
    fn accept(&mut self) -> impl Future<Output = io::Result<Option<Self::Conn>>> + Send;
}

impl Incoming for DefaultIncoming {
    type Conn = Conn;

    /// `TcpListener::accept` is cancel safe, as [`Incoming::accept`] requires.
    async fn accept(&mut self) -> io::Result<Option<Conn>> {
        let (stream, peer_addr) = self.listener.accept().await?;
        let _ = stream.set_nodelay(true);
        tracing::trace!("[VOLO] recv a connection from: {:?}", peer_addr);
        Ok(Some(Conn::new(
            stream,
            ConnInfo {
                peer_addr: Some(peer_addr),
            },
        )))
    }
}

pub trait MakeIncoming {
    type Incoming: Incoming;

    fn make_incoming(self) -> impl Future<Output = io::Result<Self::Incoming>> + Send;
}

/// Serves two listeners at once, for example a transport-specific listener next to a plain socket.
///
/// `EitherIncoming<A, B>` is both a [`MakeIncoming`] (when `A` and `B` are) and an [`Incoming`]
/// (when `A` and `B` are). Its connections are [`Either<A::Conn, B::Conn>`](Either) and their peer
/// addresses `Either<A::Address, B::Address>`, so the protocol layer stays statically dispatched
/// over both transports and the server's contexts carry the composed address type.
///
/// The left listener is polled first on every accept, and the combinator ends as soon as either
/// listener reports that it is exhausted.
#[derive(Debug)]
pub struct EitherIncoming<A, B> {
    left: A,
    right: B,
}

impl<A, B> EitherIncoming<A, B> {
    pub const fn new(left: A, right: B) -> Self {
        Self { left, right }
    }
}

impl<A, B> MakeIncoming for EitherIncoming<A, B>
where
    A: MakeIncoming + Send,
    B: MakeIncoming + Send,
{
    type Incoming = EitherIncoming<A::Incoming, B::Incoming>;

    async fn make_incoming(self) -> io::Result<Self::Incoming> {
        Ok(EitherIncoming {
            left: self.left.make_incoming().await?,
            right: self.right.make_incoming().await?,
        })
    }
}

impl<A, B> Incoming for EitherIncoming<A, B>
where
    A: Incoming,
    B: Incoming,
{
    type Conn = Either<A::Conn, B::Conn>;

    async fn accept(&mut self) -> io::Result<Option<Self::Conn>> {
        let left = self.left.accept();
        let right = self.right.accept();
        futures::pin_mut!(left, right);
        // `select` polls the left future first, which keeps the left listener preferred.
        match future::select(left, right).await {
            future::Either::Left((conn, _)) => conn.map(|conn| conn.map(Either::Left)),
            future::Either::Right((conn, _)) => conn.map(|conn| conn.map(Either::Right)),
        }
    }
}

/// Listens on a TCP socket address. On Unix the listener is bound with the platform's maximum
/// backlog and takes part in hot restart.
#[cfg(target_family = "unix")]
impl MakeIncoming for SocketAddr {
    type Incoming = DefaultIncoming;

    async fn make_incoming(self) -> io::Result<Self::Incoming> {
        let listener = unix_helper::create_tcp_listener_with_max_backlog(self).await?;
        TcpListener::from_std(listener).map(DefaultIncoming::from)
    }
}

/// Listens on a TCP socket address.
#[cfg(not(target_family = "unix"))]
impl MakeIncoming for SocketAddr {
    type Incoming = DefaultIncoming;

    async fn make_incoming(self) -> io::Result<Self::Incoming> {
        TcpListener::bind(self).await.map(DefaultIncoming::from)
    }
}

/// Binds a Unix domain socket listener at `path` with the platform's maximum backlog, taking the
/// socket over from the parent process during a hot restart when one is in progress.
///
/// The built-in listener is TCP only; a Unix socket transport outside volo, such as
/// `volo-unixsocket`, uses this so that its listeners take part in hot restart the same way the
/// built-in TCP listener does.
#[cfg(target_family = "unix")]
pub async fn bind_unix_listener<P>(path: P) -> io::Result<std::os::unix::net::UnixListener>
where
    P: AsRef<std::path::Path>,
{
    unix_helper::create_unix_listener_with_max_backlog(path).await
}

#[cfg(target_family = "unix")]
mod unix_helper {

    #[cfg(target_os = "linux")]
    use std::{
        fs::File,
        io::{BufRead, BufReader},
    };
    use std::{
        net::{SocketAddr, TcpListener},
        os::{
            fd::{AsRawFd, FromRawFd, IntoRawFd},
            unix::net::UnixListener,
        },
        path::Path,
    };

    use socket2::{Domain, Protocol, Socket, Type};

    use crate::hotrestart::DEFAULT_HOT_RESTART;

    /// Returns major and minor kernel version numbers, parsed from
    /// the nix::sys::utsname's release field, or 0, 0 if the version can't be obtained
    /// or parsed.
    ///
    /// Currently only implemented for Linux.
    #[cfg(target_os = "linux")]
    pub fn kernel_version() -> (i32, i32) {
        let uname_info = if let Ok(uname_info) = nix::sys::utsname::uname() {
            uname_info
        } else {
            return (0, 0);
        };
        let release = if let Some(release) = uname_info.release().to_str() {
            release
        } else {
            return (0, 0);
        };

        let mut values = [0, 0];
        let mut value = 0;
        let mut vi = 0;

        for &c in release.as_bytes() {
            if c.is_ascii_digit() {
                value = (value * 10) + ((c - b'0') as i32);
            } else {
                values[vi] = value;
                vi += 1;
                if vi >= values.len() {
                    break;
                }
                value = 0;
            }
        }

        (values[0], values[1])
    }

    #[cfg(target_os = "linux")]
    pub fn split_at_bytes(s: &str, t: &str) -> Vec<String> {
        let mut result = Vec::new();
        let mut last = 0;
        for (i, c) in s.char_indices() {
            if t.contains(c) {
                if last < i {
                    result.push(s[last..i].to_string());
                }
                last = i + c.len_utf8();
            }
        }
        if last < s.len() {
            result.push(s[last..].to_string());
        }
        result
    }

    #[cfg(target_os = "linux")]
    pub fn get_fields(s: &str) -> Vec<String> {
        split_at_bytes(s, " \r\t\n")
    }

    /// Linux stores the backlog as:
    ///
    ///   - uint16 in kernel version < 4.1,
    ///   - uint32 in kernel version >= 4.1
    ///
    /// Truncate number to avoid wrapping.
    #[cfg(target_os = "linux")]
    pub fn max_ack_backlog(n: i32) -> i32 {
        let (major, minor) = kernel_version();
        let size = if major > 4 || (major == 4 && minor >= 1) {
            32
        } else {
            16
        };

        let max = (1 << size) - 1;
        if n > max { max } else { n }
    }

    #[cfg(target_os = "linux")]
    pub fn max_listener_backlog() -> i32 {
        let file = File::open("/proc/sys/net/core/somaxconn");
        let file = match file {
            Ok(file) => file,
            Err(_) => return libc::SOMAXCONN,
        };
        let mut reader = BufReader::new(file);
        let mut line = String::new();

        let read_result = reader.read_line(&mut line);
        if read_result.is_err() || line.is_empty() {
            return libc::SOMAXCONN;
        }
        let fields = get_fields(&line);
        if let Ok(n) = fields[0].parse() {
            if n > ((1 << 16) - 1) {
                max_ack_backlog(n)
            } else {
                n
            }
        } else {
            libc::SOMAXCONN
        }
    }

    pub async fn create_tcp_listener_with_max_backlog(
        addr: SocketAddr,
    ) -> std::io::Result<TcpListener> {
        if let Ok(Some(raw_fd)) = DEFAULT_HOT_RESTART
            .dup_parent_listener_sock(addr.to_string())
            .await
        {
            DEFAULT_HOT_RESTART.register_listener_fd(addr.to_string(), raw_fd);
            let socket = unsafe { Socket::from_raw_fd(raw_fd) };
            return Ok(socket.into());
        }

        let domain = if addr.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };

        let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
        socket.set_reuse_address(true)?;
        socket.set_nonblocking(true)?;
        socket.set_reuse_port(true)?;
        socket.set_cloexec(true)?;

        socket.bind(&socket2::SockAddr::from(addr))?;

        #[cfg(target_os = "linux")]
        let backlog = max_listener_backlog();
        #[cfg(not(target_os = "linux"))]
        let backlog = libc::SOMAXCONN;
        socket.listen(backlog)?;

        DEFAULT_HOT_RESTART.register_listener_fd(addr.to_string(), socket.as_raw_fd());
        Ok(socket.into())
    }

    pub async fn create_unix_listener_with_max_backlog<P: AsRef<Path>>(
        path: P,
    ) -> std::io::Result<UnixListener> {
        if let Some(path_str) = path.as_ref().to_str() {
            if let Ok(Some(raw_fd)) = DEFAULT_HOT_RESTART
                .dup_parent_listener_sock(path_str.to_string())
                .await
            {
                DEFAULT_HOT_RESTART.register_listener_fd(path_str.to_string(), raw_fd);
                let unix_listener = unsafe { UnixListener::from_raw_fd(raw_fd) };
                return Ok(unix_listener);
            }

            let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            socket.set_nonblocking(true)?;
            socket.set_cloexec(true)?;

            let path = path.as_ref();
            if path.exists() {
                std::fs::remove_file(path)?;
            }
            socket.bind(&socket2::SockAddr::unix(path)?)?;
            #[cfg(target_os = "linux")]
            let backlog = max_listener_backlog();
            #[cfg(not(target_os = "linux"))]
            let backlog = libc::SOMAXCONN;
            socket.listen(backlog)?;

            // Convert the socket into a UnixListener
            let raw_fd = socket.into_raw_fd();
            DEFAULT_HOT_RESTART.register_listener_fd(path_str.to_string(), raw_fd);
            let unix_listener = unsafe { UnixListener::from_raw_fd(raw_fd) };

            Ok(unix_listener)
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid path",
            ))
        }
    }
}
