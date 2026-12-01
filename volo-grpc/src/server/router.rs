use std::{
    fmt,
    net::SocketAddr,
    sync::atomic::{AtomicU32, Ordering},
};

use http_body::Body as HttpBody;
use motore::{BoxCloneService, Service};
use rustc_hash::FxHashMap;
use volo::{Unwrap, net::Addr};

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

/// Routes requests to the services added with [`add_service`](Self::add_service) by their
/// service name.
///
/// `A` is the address type of the server's contexts; it defaults to [`SocketAddr`], the address
/// of the built-in socket transport.
pub struct Router<B = BoxBody, A: Addr = SocketAddr> {
    #[allow(clippy::type_complexity)]
    routes: FxHashMap<
        RouteId,
        BoxCloneService<ServerContext<A>, Request<B>, Response<BoxBody>, Status>,
    >,
    node: matchit::Router<RouteId>,
}

impl<B, A> Clone for Router<B, A>
where
    A: Addr,
{
    fn clone(&self) -> Self {
        Self {
            routes: self.routes.clone(),
            node: self.node.clone(),
        }
    }
}

impl<B, A> Default for Router<B, A>
where
    B: HttpBody + 'static,
    A: Addr,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<B, A> Router<B, A>
where
    B: HttpBody + 'static,
    A: Addr,
{
    pub fn new() -> Self {
        Self {
            routes: Default::default(),
            node: Default::default(),
        }
    }

    pub fn add_service<S>(mut self, service: S) -> Self
    where
        S: Service<ServerContext<A>, Request<B>, Response = Response<BoxBody>, Error = Status>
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

        self.routes.insert(id, BoxCloneService::new(service));

        self
    }

    #[track_caller]
    fn set_node(&mut self, path: String, id: RouteId) {
        if let Err(err) = self.node.insert(path, id) {
            panic!("[VOLO] Invalid route: {err}");
        }
    }
}

impl<B, A> Service<ServerContext<A>, Request<B>> for Router<B, A>
where
    B: HttpBody + Send,
    A: Addr,
{
    type Response = Response<BoxBody>;
    type Error = Status;

    async fn call(
        &self,
        cx: &mut ServerContext<A>,
        req: Request<B>,
    ) -> Result<Self::Response, Self::Error> {
        let path = cx.rpc_info.method();
        match self.node.at(path) {
            Ok(match_) => {
                let id = match_.value;
                let route = self.routes.get(id).volo_unwrap().clone();
                route.call(cx, req).await
            }
            Err(err) => Err(Status::unimplemented(err.to_string())),
        }
    }
}

impl<B, A> fmt::Debug for Router<B, A>
where
    A: Addr,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Router")
            .field("routes", &self.routes)
            .finish()
    }
}
