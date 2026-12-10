//! This module provides the ability to set some options at call time.
//! These options also only apply to the call once.
//!
//! Note: If you set a [`CallOpt`] to a [`Client`][super::Client] and clones it,
//! the [`CallOpt`] will be discarded.
//!
//! # Example
//!
//! ```rust,ignore
//! use volo_thrift::client::CallOpt;
//!
//! static CLIENT: LazyLock<volo_gen::volo::example::item::ItemServiceClient> = LazyLock::new(|| {
//!         let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
//!         volo_gen::volo::example::item::ItemServiceClientBuilder::new("volo-example-item")
//!             .layer_outer(LogLayer)
//!             .address(addr)
//!             .build()
//! })
//!
//! #[volo::main]
//! async fn main() {
//!     let callopt = CallOpt::default();
//!     // Do something with callopt here
//!     ...
//!     let req = volo_gen::volo::example::item::GetItemRequest { id: 1024 };
//!     let resp = CLIENT.clone().with_callopt(callopt).get_item(req).await;
//!     match resp {
//!         Ok(info) => tracing::info!("{:?}", info),
//!         Err(e) => tracing::error!("{:?}", e),
//!     }
//! }
//! ```

use std::net::SocketAddr;

use metainfo::{FastStrMap, TypeMap};
use volo::net::Addr;

use crate::context::Config;

/// Per-call options. `A` is the client's address type, see [`Addr`]; it defaults to
/// [`SocketAddr`], the address of the built-in socket transport.
#[derive(Debug)]
pub struct CallOpt<A: Addr = SocketAddr> {
    /// Sets the callee faststr_tags for the call.
    pub callee_faststr_tags: FastStrMap,
    /// Sets the callee tags for the call.
    pub callee_tags: TypeMap,
    /// Sets the address for the call.
    ///
    /// The client will skip the discovery and loadbalance Service if this is set.
    pub address: Option<A>,
    pub config: Config,
    /// Sets the caller faststr_tags for the call.
    pub caller_faststr_tags: FastStrMap,
    /// Sets the caller tags for the call.
    pub caller_tags: TypeMap,
}

impl<A> Default for CallOpt<A>
where
    A: Addr,
{
    fn default() -> Self {
        Self {
            callee_faststr_tags: Default::default(),
            callee_tags: Default::default(),
            address: None,
            config: Default::default(),
            caller_faststr_tags: Default::default(),
            caller_tags: Default::default(),
        }
    }
}

impl<A> CallOpt<A>
where
    A: Addr,
{
    /// Creates a new [`CallOpt`].
    pub fn new() -> Self {
        Default::default()
    }
}
