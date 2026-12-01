#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;
use std::{
    fmt,
    hash::{Hash, Hasher},
    io,
    os::unix::net::SocketAddr as StdUnixSocketAddr,
    path::Path,
};

/// The address of a Unix domain socket peer.
///
/// It implements [`volo::net::Addr`] through its `Clone + Eq + Hash + Debug + Display` impls, with
/// the identity rules Unix sockets need: two named sockets are equal when their paths are, two
/// unnamed sockets are treated as equal (they cannot be told apart, and unnamed peers are never
/// dialed), and on Linux abstract names compare, hash and print by their name.
#[derive(Clone, Debug)]
pub struct UnixAddr(StdUnixSocketAddr);

impl UnixAddr {
    /// Wraps a standard library Unix socket address.
    pub fn new(addr: StdUnixSocketAddr) -> Self {
        Self(addr)
    }

    /// The address of the socket file at `path`.
    pub fn from_pathname<P>(path: P) -> io::Result<Self>
    where
        P: AsRef<Path>,
    {
        StdUnixSocketAddr::from_pathname(path).map(Self)
    }

    /// The socket file path, `None` for an unnamed or abstract address.
    pub fn as_pathname(&self) -> Option<&Path> {
        self.0.as_pathname()
    }

    /// The standard library address.
    pub fn inner(&self) -> &StdUnixSocketAddr {
        &self.0
    }

    /// Unwraps the standard library address.
    pub fn into_inner(self) -> StdUnixSocketAddr {
        self.0
    }
}

impl From<StdUnixSocketAddr> for UnixAddr {
    fn from(addr: StdUnixSocketAddr) -> Self {
        Self(addr)
    }
}

impl From<UnixAddr> for StdUnixSocketAddr {
    fn from(addr: UnixAddr) -> Self {
        addr.0
    }
}

/// Converts the address tokio reports for a peer. A peer that is unnamed, or whose name is an
/// abstract one, becomes an unnamed address: tokio does not expose abstract names, and the peer of
/// an accepted connection is unnamed in practice.
impl From<tokio::net::unix::SocketAddr> for UnixAddr {
    fn from(addr: tokio::net::unix::SocketAddr) -> Self {
        let std_addr = match addr.as_pathname() {
            Some(path) => StdUnixSocketAddr::from_pathname(path),
            None => StdUnixSocketAddr::from_pathname(""),
        };
        // `from_pathname` only fails for paths longer than the socket address allows, and a
        // path that tokio already holds in a socket address fits by construction.
        Self(std_addr.unwrap_or_else(|_| {
            StdUnixSocketAddr::from_pathname("").expect("an empty path is an unnamed address")
        }))
    }
}

/// What two addresses are compared and hashed by, so that `Eq` and `Hash` cannot disagree.
#[derive(PartialEq, Eq, Hash)]
enum Identity<'a> {
    #[cfg(target_os = "linux")]
    Abstract(&'a [u8]),
    Path(&'a Path),
    /// Unnamed sockets cannot be told apart, and unnamed peers are never dialed.
    Unnamed,
}

impl UnixAddr {
    fn identity(&self) -> Identity<'_> {
        #[cfg(target_os = "linux")]
        if let Some(name) = self.0.as_abstract_name() {
            return Identity::Abstract(name);
        }
        match self.0.as_pathname() {
            Some(path) => Identity::Path(path),
            None => Identity::Unnamed,
        }
    }
}

impl PartialEq for UnixAddr {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }
}

impl Eq for UnixAddr {}

impl Hash for UnixAddr {
    fn hash<H>(&self, state: &mut H)
    where
        H: Hasher,
    {
        self.identity().hash(state);
    }
}

impl fmt::Display for UnixAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(target_os = "linux")]
        if let Some(abs_name) = self.0.as_abstract_name() {
            return write!(f, "{}", abs_name.escape_ascii());
        }
        match self.0.as_pathname() {
            Some(pathname) => write!(f, "{}", pathname.to_string_lossy()),
            None => f.write_str("(unnamed)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        hash::{DefaultHasher, Hash, Hasher},
    };

    use super::*;

    fn hash_of(addr: &UnixAddr) -> u64 {
        let mut hasher = DefaultHasher::new();
        addr.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn identity_rules() {
        fn assert_addr<A>()
        where
            A: volo::net::Addr,
        {
        }
        assert_addr::<UnixAddr>();
        assert_addr::<volo::net::Either<UnixAddr, std::net::SocketAddr>>();

        let a = UnixAddr::from_pathname("/tmp/a.sock").unwrap();
        let same = UnixAddr::from_pathname("/tmp/a.sock").unwrap();
        let other = UnixAddr::from_pathname("/tmp/b.sock").unwrap();
        let unnamed = UnixAddr::from_pathname("").unwrap();
        let unnamed_too = UnixAddr::from_pathname("").unwrap();

        assert_eq!(a, same);
        assert_eq!(hash_of(&a), hash_of(&same));
        assert_ne!(a, other);
        assert_ne!(a, unnamed);
        assert_eq!(unnamed, unnamed_too, "unnamed sockets compare equal");
        assert_eq!(a.to_string(), "/tmp/a.sock");
        assert_eq!(unnamed.to_string(), "(unnamed)");
        assert_eq!(a.as_pathname().and_then(Path::to_str), Some("/tmp/a.sock"));
        assert!(unnamed.as_pathname().is_none());

        let keys: HashSet<UnixAddr> = [a, same, other, unnamed, unnamed_too].into_iter().collect();
        assert_eq!(keys.len(), 3);
    }

    /// Linux abstract names are addresses of their own: distinct names are distinct keys.
    #[cfg(target_os = "linux")]
    #[test]
    fn abstract_names_are_distinct_addresses() {
        let a = UnixAddr::new(StdUnixSocketAddr::from_abstract_name(b"volo-a").unwrap());
        let same = UnixAddr::new(StdUnixSocketAddr::from_abstract_name(b"volo-a").unwrap());
        let other = UnixAddr::new(StdUnixSocketAddr::from_abstract_name(b"volo-b").unwrap());
        let unnamed = UnixAddr::from_pathname("").unwrap();

        assert_eq!(a, same);
        assert_eq!(hash_of(&a), hash_of(&same));
        assert_ne!(a, other);
        assert_ne!(a, unnamed);
        assert_eq!(a.to_string(), "volo-a");

        let keys: HashSet<UnixAddr> = [a, same, other, unnamed].into_iter().collect();
        assert_eq!(keys.len(), 3);
    }
}
