use std::{
    future::Future,
    marker::PhantomData,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};

use futures_util::future::BoxFuture;
use http::request::Parts;
use motore::service::Service;
use volo::net::Addr;

use super::{
    IntoResponse,
    extract::{FromContext, FromRequest},
    middleware::Next,
};
use crate::{
    context::ServerContext,
    request::Request,
    response::Response,
    utils::macros::{all_the_tuples, all_the_tuples_with_special_case},
};

pub trait Handler<T, B, E, A: Addr = SocketAddr>: Sized {
    fn handle(
        self,
        cx: &mut ServerContext<A>,
        req: Request<B>,
    ) -> impl Future<Output = Response> + Send;

    fn into_service(self) -> HandlerService<Self, T, B, E, A> {
        HandlerService {
            handler: self,
            _marker: PhantomData,
        }
    }
}

impl<F, Fut, Res, B, E, A> Handler<((),), B, E, A> for F
where
    F: FnOnce() -> Fut + Clone + Send,
    Fut: Future<Output = Res> + Send,
    Res: IntoResponse,
    B: Send,
    A: Addr,
{
    async fn handle(self, _cx: &mut ServerContext<A>, _: Request<B>) -> Response {
        self().await.into_response()
    }
}

macro_rules! impl_handler {
    (
        [$($ty:ident),*], $last:ident
    ) => {
        #[allow(non_snake_case, unused_mut, unused_variables)]
        impl<F, Fut, Res, M, $($ty,)* $last, B, E, A: Addr> Handler<(M, $($ty,)* $last,), B, E, A> for F
        where
            F: FnOnce($($ty,)* $last) -> Fut + Clone + Send,
            Fut: Future<Output = Res> + Send,
            Res: IntoResponse,
            $( for<'r> $ty: FromContext<A> + Send + 'r, )*
            for<'r> $last: FromRequest<B, A, M> + Send + 'r,
            B: Send,
        {
            async fn handle(self, cx: &mut ServerContext<A>, req: Request<B>) -> Response {
                let (mut parts, body) = req.into_parts();
                $(
                    let $ty = match $ty::from_context(cx, &mut parts).await {
                        Ok(value) => value,
                        Err(rejection) => return rejection.into_response(),
                    };
                )*
                let $last = match $last::from_request(cx, parts, body).await {
                    Ok(value) => value,
                    Err(rejection) => return rejection.into_response(),
                };
                cx.stats.record_handle_start();
                let result = self($($ty,)* $last).await;
                cx.stats.record_handle_finish();
                result.into_response()
            }
        }
    };
}

all_the_tuples_with_special_case!(impl_handler);

pub struct HandlerService<H, T, B, E, A> {
    handler: H,
    _marker: PhantomData<fn(T, B, E, A)>,
}

impl<H, T, B, E, A> Clone for HandlerService<H, T, B, E, A>
where
    H: Clone,
{
    fn clone(&self) -> Self {
        Self {
            handler: self.handler.clone(),
            _marker: self._marker,
        }
    }
}

impl<H, T, B, E, A> Service<ServerContext<A>, Request<B>> for HandlerService<H, T, B, E, A>
where
    H: Handler<T, B, E, A> + Clone + Send + Sync,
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
        Ok(self.handler.clone().handle(cx, req).await)
    }
}

pub trait HandlerWithoutRequest<T, Ret, A: Addr = SocketAddr>: Sized {
    fn handle(
        self,
        cx: &mut ServerContext<A>,
        parts: &mut Parts,
    ) -> impl Future<Output = Result<Ret, Response>> + Send;
}

impl<F, Fut, Ret, A> HandlerWithoutRequest<(), Ret, A> for F
where
    F: FnOnce() -> Fut + Clone + Send,
    Fut: Future<Output = Ret> + Send,
    A: Addr,
{
    async fn handle(self, _: &mut ServerContext<A>, _: &mut Parts) -> Result<Ret, Response> {
        Ok(self().await)
    }
}

macro_rules! impl_handler_without_request {
    (
        $($ty:ident),* $(,)?
    ) => {
        #[allow(non_snake_case, unused_mut, unused_variables)]
        impl<F, Fut, Ret, $($ty,)* A: Addr> HandlerWithoutRequest<($($ty,)*), Ret, A> for F
        where
            F: FnOnce($($ty,)*) -> Fut + Clone + Send,
            Fut: Future<Output = Ret> + Send,
            $( for<'r> $ty: FromContext<A> + Send + 'r, )*
        {
            async fn handle(
                self,
                cx: &mut ServerContext<A>,
                parts: &mut Parts,
            ) -> Result<Ret, Response> {
                $(
                    let $ty = match $ty::from_context(cx, parts).await {
                        Ok(value) => value,
                        Err(rejection) => return Err(rejection.into_response()),
                    };
                )*
                Ok(self($($ty,)*).await)
            }
        }
    };
}

all_the_tuples!(impl_handler_without_request);

pub trait MiddlewareHandlerFromFn<'r, T, B, B2, E2, A: Addr = SocketAddr>: Sized {
    type Future: Future<Output = Response> + Send + 'r;

    fn handle(
        &self,
        cx: &'r mut ServerContext<A>,
        req: Request<B>,
        next: Next<B2, E2, A>,
    ) -> Self::Future;
}

impl<'r, F, Fut, Res, B, B2, E2, A> MiddlewareHandlerFromFn<'r, (), B, B2, E2, A> for F
where
    F: Fn(&'r mut ServerContext<A>, Request<B>, Next<B2, E2, A>) -> Fut + Copy + Send + Sync + 'r,
    Fut: Future<Output = Res> + Send + 'r,
    Res: IntoResponse + 'r,
    B: Send + 'r,
    B2: Send + 'r,
    E2: 'r,
    A: Addr,
{
    type Future = ResponseFuture<'r, Response>;

    fn handle(
        &self,
        cx: &'r mut ServerContext<A>,
        req: Request<B>,
        next: Next<B2, E2, A>,
    ) -> Self::Future {
        let f = *self;

        let future = Box::pin(async move { f(cx, req, next).await.into_response() });

        ResponseFuture { inner: future }
    }
}

macro_rules! impl_middleware_handler_from_fn {
    (
        $($ty:ident),* $(,)?
    ) => {
        #[allow(non_snake_case, unused_mut, unused_variables)]
        impl<'r, F, Fut, Res, $($ty,)* B, B2, E2, A: Addr>
            MiddlewareHandlerFromFn<'r, ($($ty,)*), B, B2, E2, A> for F
        where
            F: Fn($($ty,)* &'r mut ServerContext<A>, Request<B>, Next<B2, E2, A>) -> Fut
                + Copy
                + Send
                + Sync
                + 'r,
            Fut: Future<Output = Res> + Send + 'r,
            Res: IntoResponse + 'r,
            $( $ty: FromContext<A> + Send + 'r, )*
            B: Send + 'r,
            B2: Send + 'r,
            E2: 'r,
        {
            type Future = ResponseFuture<'r, Response>;

            fn handle(
                &self,
                cx: &'r mut ServerContext<A>,
                req: Request<B>,
                next: Next<B2, E2, A>,
            ) -> Self::Future {
                let f = *self;

                let future = Box::pin(async move {
                    let (mut parts, body) = req.into_parts();
                    $(
                        let $ty = match $ty::from_context(cx, &mut parts).await {
                            Ok(value) => value,
                            Err(rejection) => return rejection.into_response(),
                        };
                    )*
                    let req = Request::from_parts(parts, body);
                    f($($ty,)* cx, req, next).await.into_response()
                });

                ResponseFuture {
                    inner: future,
                }
            }
        }
    };
}

all_the_tuples!(impl_middleware_handler_from_fn);

pub trait MiddlewareHandlerMapResponse<'r, T, R1, R2, A: Addr = SocketAddr>: Sized {
    type Future: Future<Output = R2> + Send + 'r;
    fn handle(&self, cx: &'r mut ServerContext<A>, resp: R1) -> Self::Future;
}

impl<'r, F, Fut, R1, R2, A> MiddlewareHandlerMapResponse<'r, ((),), R1, R2, A> for F
where
    F: Fn(R1) -> Fut + Copy + Send + Sync + 'r,
    Fut: Future<Output = R2> + Send + 'r,
    R2: 'r,
    A: Addr,
{
    type Future = ResponseFuture<'r, R2>;

    fn handle(&self, _: &'r mut ServerContext<A>, resp: R1) -> Self::Future {
        let f = *self;

        ResponseFuture {
            inner: Box::pin(f(resp)),
        }
    }
}

impl<'r, F, Fut, R1, R2, A> MiddlewareHandlerMapResponse<'r, (ServerContext<A>,), R1, R2, A> for F
where
    F: Fn(&'r mut ServerContext<A>, R1) -> Fut + Copy + Send + Sync + 'r,
    Fut: Future<Output = R2> + Send + 'r,
    R2: 'r,
    A: Addr,
{
    type Future = ResponseFuture<'r, R2>;

    fn handle(&self, cx: &'r mut ServerContext<A>, resp: R1) -> Self::Future {
        let f = *self;

        ResponseFuture {
            inner: Box::pin(f(cx, resp)),
        }
    }
}

pub struct ResponseFuture<'r, Res> {
    inner: BoxFuture<'r, Res>,
}

impl<'r, Res> Future for ResponseFuture<'r, Res>
where
    Res: 'r,
{
    type Output = Res;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.inner.as_mut().poll(cx)
    }
}

#[cfg(test)]
mod handler_tests {
    #![deny(unused)]

    use std::convert::Infallible;

    use faststr::FastStr;
    use http::{method::Method, status::StatusCode, uri::Uri};
    use hyper::body::Incoming;

    use super::{Handler, MiddlewareHandlerMapResponse};
    use crate::{
        context::ServerContext,
        request::Request,
        response::Response,
        server::{
            handler::{HandlerWithoutRequest, MiddlewareHandlerFromFn},
            middleware::Next,
        },
    };

    #[test]
    fn normal_handlers() {
        // If the param is not a handler, it will fail to compile.
        fn assert_handler<H, T>(_: H)
        where
            H: Handler<T, Incoming, Infallible>,
        {
        }

        async fn nothing() {}
        async fn one_part(_: Uri) {}
        async fn one_body(_: String) {}
        async fn ret() -> String {
            unimplemented!()
        }
        async fn many_things(_: Method, _: Uri, _: std::net::SocketAddr, _: String) -> String {
            unimplemented!()
        }

        assert_handler(nothing);
        assert_handler(one_part);
        assert_handler(one_body);
        assert_handler(ret);
        assert_handler(many_things);
    }

    #[test]
    fn handlers_without_req() {
        fn assert_handler<H, T>(_: H)
        where
            H: HandlerWithoutRequest<T, String>,
        {
        }

        async fn nothing() -> String {
            unimplemented!()
        }
        async fn one_part(_: Uri) -> String {
            unimplemented!()
        }
        async fn many_things(_: Method, _: Uri, _: std::net::SocketAddr) -> String {
            unimplemented!()
        }

        assert_handler(nothing);
        assert_handler(one_part);
        assert_handler(many_things);
    }

    #[test]
    fn from_fn_handlers() {
        fn assert_handler<H, T, B1, B2, E>(_: H)
        where
            H: for<'r> MiddlewareHandlerFromFn<'r, T, B1, B2, E>,
        {
        }

        async fn simple_mw(_: &mut ServerContext, _: Request, _: Next) -> Response {
            unimplemented!()
        }
        async fn simple_mw_with_parts(
            _: Method,
            _: Uri,
            _: &mut ServerContext,
            _: Request,
            _: Next,
        ) -> Response {
            unimplemented!()
        }
        async fn with_error(
            _: &mut ServerContext,
            _: Request,
            _: Next<Incoming, StatusCode>,
        ) -> Response {
            unimplemented!()
        }
        async fn convert_body(
            _: &mut ServerContext,
            _: Request<FastStr>,
            _: Next<String, StatusCode>,
        ) -> Response {
            unimplemented!()
        }

        assert_handler(simple_mw);
        assert_handler(simple_mw_with_parts);
        assert_handler(with_error);
        assert_handler(convert_body);
    }

    #[test]
    fn map_response_handler() {
        fn assert_handler<F, T, R1, R2>(_: F)
        where
            F: for<'r> MiddlewareHandlerMapResponse<'r, T, R1, R2>,
        {
        }

        async fn without_cx(_: Response) -> Response {
            unimplemented!()
        }

        async fn with_cx(_: &mut ServerContext, _: Response) -> Response {
            unimplemented!()
        }

        assert_handler(without_cx);
        assert_handler(with_cx);
    }
}
