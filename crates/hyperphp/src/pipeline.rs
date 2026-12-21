//! What the server does around the application, for each request on an HTTP thread: the client
//! behind a trusted proxy, the access log, `X-Sendfile`, the compression.

use std::convert::Infallible;

use http::{Request, Response};
use hyper::body::Incoming;
use hyperphp_tower::ResponseBody;
use tower::ServiceExt;

use crate::{
    access_log::AccessLog,
    compress::{self, Encoding},
    proxy::TrustedProxies,
    sendfile::Sendfile,
    server::{App, ConnInfo},
};

/// The options of the HTTP side of the server.
#[derive(Default)]
pub struct HttpOptions {
    pub trusted_proxies: Option<TrustedProxies>,
    pub access_log: Option<AccessLog>,
    /// Compress the responses, at these levels.
    pub compress: Option<compress::Levels>,
    pub sendfile: Option<Sendfile>,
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
    let log = options
        .access_log
        .as_ref()
        .map(|log| log.start_request(&request, info.client()));
    request.extensions_mut().insert(info);
    let encoding = match options.compress {
        Some(_) => Encoding::accepted(request.method(), request.headers()),
        None => Encoding::Identity,
    };

    let file = options.sendfile.as_ref().map(|sendfile| sendfile.prepare(&mut request));

    let mut response = app.oneshot(request).await?;

    if let (Some(sendfile), Some(file)) = (&options.sendfile, file) {
        response = sendfile.respond(response, file).await;
    }

    if let Some(levels) = options.compress {
        response = compress::encode(response, encoding, levels);
    }

    Ok(match log {
        Some(log) => log.respond(response),
        None => response,
    })
}
