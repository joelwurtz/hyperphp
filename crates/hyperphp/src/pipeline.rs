//! What the server does around the application, for each request on an HTTP thread: the client
//! behind a trusted proxy.

use std::convert::Infallible;

use http::{Request, Response};
use hyper::body::Incoming;
use hyperphp_tower::ResponseBody;
use tower::ServiceExt;

use crate::{
    proxy::TrustedProxies,
    server::{App, ConnInfo},
};

/// The options of the HTTP side of the server.
#[derive(Default)]
pub struct HttpOptions {
    pub trusted_proxies: Option<TrustedProxies>,
}

/// Serves `request`, from the connection `info`, with `app`.
pub async fn call(
    app: App,
    mut request: Request<Incoming>,
    info: &ConnInfo,
    options: &HttpOptions,
) -> Result<Response<ResponseBody>, Infallible> {
    let mut info = info.clone();
    if let (Some(proxies), Some(peer)) = (&options.trusted_proxies, info.peer) {
        info.forwarded = proxies.forwarded(peer.ip(), &request);
    }
    request.extensions_mut().insert(info);

    app.oneshot(request).await
}
