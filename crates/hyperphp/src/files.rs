//! The static files of the document root, with `tower_http`'s `ServeDir`.

use std::{
    convert::Infallible,
    future::Future,
    path::Path,
    pin::Pin,
    task::{Context, Poll},
};

use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Empty};
use hyperphp_tower::ResponseBody;
use tower::Service;
use tower_http::services::ServeDir;

use crate::resolve::is_forbidden;

/// Serves the files of the document root, and a 403 for a path that leaves it.
#[derive(Clone)]
pub struct StaticFiles {
    dir: ServeDir,
}

impl StaticFiles {
    /// With `precompressed`, a `.br` or `.gz` file next to the one asked for goes instead, as the
    /// client accepts it.
    pub fn new(root: &Path, precompressed: bool) -> Self {
        // A directory without an index script is a 404, not its `index.html`.
        let mut dir = ServeDir::new(root).append_index_html_on_directories(false);
        if precompressed {
            dir = dir.precompressed_br().precompressed_gzip();
        }
        Self { dir }
    }
}

impl<B: Send + 'static> Service<Request<B>> for StaticFiles {
    type Response = Response<ResponseBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        if is_forbidden(request.uri().path()) {
            let mut response = Response::new(Empty::new().map_err(|never| match never {}).boxed_unsync());
            *response.status_mut() = StatusCode::FORBIDDEN;
            return Box::pin(std::future::ready(Ok(response)));
        }

        let served = self.dir.call(request);
        Box::pin(async move {
            let response = served.await?;
            Ok(response.map(|body| body.map_err(Into::into).boxed_unsync()))
        })
    }
}
