//! Route module for routing path to [`Service`]s or handlers.
//!
//! This module includes [`Router`], [`MethodRouter`] and [`Route`]. The call path is:
//!
//! `Router` -> `MethodRouter` -> `Route`.
//!
//! [`Router`] is the main router for routing path (uri) to [`MethodRouter`]s. [`MethodRouter`] is
//! a router for routing method (GET, POST, ...) to [`Route`]s. [`Route`] is a handler or service
//! for handling the request.

use std::{convert::Infallible, future::Future, marker::PhantomData, net::SocketAddr};

use http::status::StatusCode;
use motore::{ServiceExt, layer::Layer, service::Service};
use volo::net::Addr;

use super::{IntoResponse, handler::Handler};
use crate::{body::Body, context::ServerContext, request::Request, response::Response};

pub mod method_router;
pub mod router;
mod utils;

pub use self::{
    method_router::*,
    router::{MatchedPath, Router},
};

/// The route service used for [`Router`].
///
/// `A` is the address type of the server's contexts; it defaults to [`SocketAddr`].
pub struct Route<B = Body, E = Infallible, A: Addr = SocketAddr> {
    inner: motore::service::BoxService<ServerContext<A>, Request<B>, Response, E>,
}

impl<B, E, A> Route<B, E, A>
where
    A: Addr,
{
    /// Create a new [`Route`] from a [`Service`].
    pub fn new<S>(inner: S) -> Self
    where
        S: Service<ServerContext<A>, Request<B>, Response = Response, Error = E>
            + Send
            + Sync
            + 'static,
        B: 'static,
    {
        Self {
            inner: motore::service::BoxService::new(inner),
        }
    }
}

impl<B, E, A> Service<ServerContext<A>, Request<B>> for Route<B, E, A>
where
    A: Addr,
{
    type Response = Response;
    type Error = E;

    fn call(
        &self,
        cx: &mut ServerContext<A>,
        req: Request<B>,
    ) -> impl Future<Output = Result<Self::Response, Self::Error>> + Send {
        self.inner.call(cx, req)
    }
}

enum Fallback<B = Body, E = Infallible, A: Addr = SocketAddr> {
    Route(Route<B, E, A>),
}

impl<B, E, A> Service<ServerContext<A>, Request<B>> for Fallback<B, E, A>
where
    B: Send,
    A: Addr,
{
    type Response = Response;
    type Error = E;

    async fn call(
        &self,
        cx: &mut ServerContext<A>,
        req: Request<B>,
    ) -> Result<Self::Response, Self::Error> {
        match self {
            Self::Route(route) => route.call(cx, req).await,
        }
    }
}

impl<B, E, A> Fallback<B, E, A>
where
    B: Send + 'static,
    E: 'static,
    A: Addr,
{
    fn from_status_code(status: StatusCode) -> Self {
        Self::from_service(RouteForStatusCode::new(status))
    }

    fn from_handler<H, T>(handler: H) -> Self
    where
        H: Handler<T, B, E, A> + Clone + Send + Sync + 'static,
        T: 'static,
    {
        Self::from_service(handler.into_service())
    }

    fn from_service<S>(service: S) -> Self
    where
        S: Service<ServerContext<A>, Request<B>, Error = E> + Send + Sync + 'static,
        S::Response: IntoResponse,
    {
        Self::Route(Route::new(
            service.map_response(IntoResponse::into_response),
        ))
    }

    fn map<F, B2, E2>(self, f: F) -> Fallback<B2, E2, A>
    where
        F: FnOnce(Route<B, E, A>) -> Route<B2, E2, A> + Clone + 'static,
    {
        match self {
            Self::Route(route) => Fallback::Route(f(route)),
        }
    }

    fn layer<L, B2, E2>(self, l: L) -> Fallback<B2, E2, A>
    where
        L: Layer<Route<B, E, A>> + Clone + Send + Sync + 'static,
        L::Service: Service<ServerContext<A>, Request<B2>, Error = E2> + Send + Sync + 'static,
        <L::Service as Service<ServerContext<A>, Request<B2>>>::Response: IntoResponse,
        B2: 'static,
    {
        self.map(move |route: Route<B, E, A>| {
            Route::new(
                l.clone()
                    .layer(route)
                    .map_response(IntoResponse::into_response),
            )
        })
    }
}

struct RouteForStatusCode<B, E> {
    status: StatusCode,
    _marker: PhantomData<fn(B, E)>,
}

impl<B, E> Clone for RouteForStatusCode<B, E> {
    fn clone(&self) -> Self {
        Self {
            status: self.status,
            _marker: self._marker,
        }
    }
}

impl<B, E> RouteForStatusCode<B, E> {
    fn new(status: StatusCode) -> Self {
        Self {
            status,
            _marker: PhantomData,
        }
    }
}

impl<B, E, A> Service<ServerContext<A>, Request<B>> for RouteForStatusCode<B, E>
where
    B: Send,
    A: Addr,
{
    type Response = Response;
    type Error = E;

    async fn call(
        &self,
        _: &mut ServerContext<A>,
        _: Request<B>,
    ) -> Result<Self::Response, Self::Error> {
        Ok(self.status.into_response())
    }
}
