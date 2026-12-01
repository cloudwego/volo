use tracing::Span;
use volo::net::Addr;

use crate::context::ServerContext;

/// Creates the tracing spans a server enters around serving and encoding a request.
///
/// The methods are generic over the address type of the server's contexts, so one provider serves
/// a server on any transport.
pub trait SpanProvider: 'static + Send + Sync + Clone {
    fn on_serve<A>(&self, context: &ServerContext<A>) -> Span
    where
        A: Addr,
    {
        let _ = context;
        Span::none()
    }

    fn on_encode<A>(&self, context: &ServerContext<A>) -> Span
    where
        A: Addr,
    {
        let _ = context;
        Span::none()
    }

    fn leave_encode<A>(&self, context: &ServerContext<A>)
    where
        A: Addr,
    {
        let _ = context;
    }

    fn leave_serve<A>(&self, context: &ServerContext<A>)
    where
        A: Addr,
    {
        let _ = context;
    }
}

#[derive(Clone)]
pub struct DefaultProvider;

impl SpanProvider for DefaultProvider {}
