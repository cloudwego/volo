use tracing::Span;
use volo::net::Addr;

use crate::{context::ServerContext, metadata::MetadataMap};

/// Provides the span a request is served in. The methods are generic over the server's address
/// type, so one provider serves any listener.
pub trait SpanProvider: 'static + Send + Sync + Clone {
    fn on_serve<A>(&self, context: &ServerContext<A>, _metadata: &mut MetadataMap) -> Span
    where
        A: Addr,
    {
        let _ = context;
        Span::none()
    }

    fn leave_serve<A>(&self, context: &ServerContext<A>)
    where
        A: Addr,
    {
        let _ = context;
    }
}

#[derive(Clone, Copy)]
pub struct DefaultProvider;

impl SpanProvider for DefaultProvider {}
