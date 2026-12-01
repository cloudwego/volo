pub mod conn;
pub mod dial;
pub mod either;
pub mod ext;
pub mod incoming;
#[cfg(feature = "__tls")]
#[cfg_attr(docsrs, doc(cfg(any(feature = "rustls", feature = "native-tls"))))]
pub mod tls;

mod probe;

use std::{
    fmt,
    hash::Hash,
    net::{Ipv6Addr, SocketAddr},
};

pub use either::Either;
pub use incoming::{DefaultIncoming, EitherIncoming, MakeIncoming};

/// What volo needs from an address: identity, so it can be a pool key, a load-balancing target
/// and a log field.
///
/// It is implemented automatically for every type with these bounds. The address of the built-in
/// socket transport is [`SocketAddr`], the default address type of every context; a transport
/// implemented outside volo defines its own address type, and an application that uses several
/// transports composes them with [`Either`] or an enum of its own. Every type that carries an
/// address, from [`Endpoint`](crate::context::Endpoint) to [`MakeTransport`](dial::MakeTransport),
/// is generic over it.
pub trait Addr:
    Clone + Eq + Hash + fmt::Debug + fmt::Display + Send + Sync + Unpin + 'static
{
}

impl<T> Addr for T where
    T: Clone + Eq + Hash + fmt::Debug + fmt::Display + Send + Sync + Unpin + 'static
{
}

/// Rewrites an unspecified bind address (`0.0.0.0:port`) to the unspecified IPv6 one (`[::]:port`)
/// on hosts where a dual-stack IPv6 socket is the better choice: no IPv4 connectivity, or
/// IPv4-mapped IPv6 addresses available. Any other address is returned unchanged.
pub fn favor_dual_stack(addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() && should_favor_ipv6() {
        (Ipv6Addr::UNSPECIFIED, addr.port()).into()
    } else {
        addr
    }
}

fn should_favor_ipv6() -> bool {
    let probed = probe::probe();
    !probed.ipv4 || probed.ipv4_mapped_ipv6
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        hash::{DefaultHasher, Hash, Hasher},
    };

    use super::*;

    fn hash_of<A>(addr: &A) -> u64
    where
        A: Hash,
    {
        let mut hasher = DefaultHasher::new();
        addr.hash(&mut hasher);
        hasher.finish()
    }

    fn assert_addr<A>()
    where
        A: Addr,
    {
    }

    /// A transport's own address type, as volo-shmipc defines one.
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct MeshAddr(u16);

    impl fmt::Display for MeshAddr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "mesh://{}", self.0)
        }
    }

    #[test]
    fn built_in_and_composed_addresses_are_addrs() {
        assert_addr::<SocketAddr>();
        assert_addr::<MeshAddr>();
        assert_addr::<Either<MeshAddr, SocketAddr>>();
    }

    #[test]
    fn either_keeps_both_sides_distinct() {
        let left: Either<MeshAddr, SocketAddr> = Either::Left(MeshAddr(1));
        // A built-in address converts into the composed type: the built-in side is the right one.
        let right: Either<MeshAddr, SocketAddr> =
            "127.0.0.1:1".parse::<SocketAddr>().unwrap().into();
        assert!(right.is_right());
        assert_ne!(left, right);
        assert_ne!(hash_of(&left), hash_of(&right));
        assert_eq!(left.to_string(), "mesh://1");
        assert_eq!(right.to_string(), "127.0.0.1:1");
        assert_eq!(left.clone(), left);

        let keys: HashSet<Either<MeshAddr, SocketAddr>> =
            [left.clone(), left, right].into_iter().collect();
        assert_eq!(keys.len(), 2);
    }

    #[test]
    fn favor_dual_stack_keeps_specific_addresses() {
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert_eq!(favor_dual_stack(addr), addr);
    }
}
