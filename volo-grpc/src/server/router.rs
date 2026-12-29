use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use http_body::Body as HttpBody;
use motore::{BoxCloneService, Service};
use rustc_hash::FxHashMap;
use volo::Unwrap;

use super::NamedService;
use crate::{Request, Response, Status, body::BoxBody, context::ServerContext};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct RouteId(u32);

impl RouteId {
    fn next() -> Self {
        // `AtomicU64` isn't supported on all platforms
        static ID: AtomicU32 = AtomicU32::new(0);
        let id = ID.fetch_add(1, Ordering::Relaxed);
        if id == u32::MAX {
            panic!("Over `u32::MAX` routes created. If you need this, please file an issue.");
        }
        Self(id)
    }
}

pub struct Router<B = BoxBody> {
    // The server clones its service, and the router with it, for every request.
    inner: Arc<RouterInner<B>>,
}

struct RouterInner<B> {
    routes:
        FxHashMap<RouteId, BoxCloneService<ServerContext, Request<B>, Response<BoxBody>, Status>>,
    node: matchit::Router<RouteId>,
}

impl<B> Default for Router<B> {
    fn default() -> Self {
        Self {
            inner: Arc::new(RouterInner {
                routes: Default::default(),
                node: Default::default(),
            }),
        }
    }
}

impl<B> Clone for Router<B> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<B> Clone for RouterInner<B> {
    fn clone(&self) -> Self {
        Self {
            routes: self.routes.clone(),
            node: self.node.clone(),
        }
    }
}

impl<B> Router<B>
where
    B: HttpBody + 'static,
{
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_service<S>(mut self, service: S) -> Self
    where
        S: Service<ServerContext, Request<B>, Response = Response<BoxBody>, Error = Status>
            + NamedService
            + Clone
            + Send
            + Sync
            + 'static,
    {
        let path = format!("/{}/{{*rest}}", S::NAME);

        if path.is_empty() {
            panic!("[VOLO] Paths must start with a `/`. Use \"/\" for root routes");
        } else if !path.starts_with('/') {
            panic!("[VOLO] Paths must start with a `/`");
        }

        let id = RouteId::next();

        self.set_node(path, id);

        Arc::make_mut(&mut self.inner)
            .routes
            .insert(id, BoxCloneService::new(service));

        self
    }

    #[track_caller]
    fn set_node(&mut self, path: String, id: RouteId) {
        if let Err(err) = Arc::make_mut(&mut self.inner).node.insert(path, id) {
            panic!("[VOLO] Invalid route: {err}");
        }
    }
}

impl<B> Service<ServerContext, Request<B>> for Router<B>
where
    B: HttpBody + Send,
{
    type Response = Response<BoxBody>;
    type Error = Status;

    async fn call(
        &self,
        cx: &mut ServerContext,
        req: Request<B>,
    ) -> Result<Self::Response, Self::Error> {
        let path = cx.rpc_info.method();
        match self.inner.node.at(path) {
            Ok(match_) => {
                let id = match_.value;
                let route = self.inner.routes.get(id).volo_unwrap().clone();
                route.call(cx, req).await
            }
            Err(err) => Err(Status::unimplemented(err.to_string())),
        }
    }
}

impl<B> fmt::Debug for Router<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Router")
            .field("routes", &self.inner.routes)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use volo::{Service, context::Context};

    use super::Router;
    use crate::{
        Code, Request, Response, Status, body::BoxBody, context::ServerContext,
        server::NamedService,
    };

    struct Named<const FIRST: bool> {
        clones: Arc<AtomicUsize>,
    }

    impl<const FIRST: bool> Clone for Named<FIRST> {
        fn clone(&self) -> Self {
            self.clones.fetch_add(1, Ordering::Relaxed);
            Self {
                clones: self.clones.clone(),
            }
        }
    }

    impl<const FIRST: bool> NamedService for Named<FIRST> {
        const NAME: &'static str = if FIRST { "test.First" } else { "test.Second" };
    }

    impl<const FIRST: bool> Service<ServerContext, Request<BoxBody>> for Named<FIRST> {
        type Response = Response<BoxBody>;
        type Error = Status;

        async fn call(
            &self,
            _: &mut ServerContext,
            _: Request<BoxBody>,
        ) -> Result<Self::Response, Self::Error> {
            Err(Status::new(Code::Aborted, Self::NAME))
        }
    }

    async fn call(router: &Router, path: &'static str) -> Status {
        let mut cx = ServerContext::default();
        cx.rpc_info_mut().set_method(path.into());
        router
            .call(
                &mut cx,
                Request::new(crate::body::boxed(http_body_util::Empty::new())),
            )
            .await
            .err()
            .unwrap()
    }

    #[tokio::test]
    async fn clone_shares_services() {
        let clones = Arc::new(AtomicUsize::new(0));
        let first = Router::new().add_service(Named::<true> {
            clones: clones.clone(),
        });
        let cloned = first.clone();
        assert_eq!(clones.load(Ordering::Relaxed), 0);
        assert_eq!(
            call(&cloned, "/test.First/Call").await.message(),
            "test.First"
        );

        // Adding a service to a clone must not change the original.
        let both = cloned.add_service(Named::<false> { clones });
        assert_eq!(
            call(&both, "/test.First/Call").await.message(),
            "test.First"
        );
        assert_eq!(
            call(&both, "/test.Second/Call").await.message(),
            "test.Second"
        );
        assert_eq!(
            call(&first, "/test.Second/Call").await.code(),
            Code::Unimplemented
        );
    }
}
