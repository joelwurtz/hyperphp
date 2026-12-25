//! What the server does around the application, for each request on an HTTP thread: the client
//! behind a trusted proxy, the site of the request, then for this site the access log,
//! `X-Sendfile`, the headers, the compression.

use std::convert::Infallible;

use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use hyperphp_tower::ResponseBody;
use tower::ServiceExt;

use crate::{
    compress::{self, Encoding},
    files,
    proxy::{TrustedProxies, own_host},
    router::Local,
    server::ConnInfo,
    sites::Sites,
};

/// The options of the HTTP side of the server.
pub struct HttpOptions {
    pub trusted_proxies: Option<TrustedProxies>,
    pub sites: Sites,
}

/// Serves `request`, from the connection `info`.
pub async fn call(
    mut request: Request<Incoming>,
    info: &ConnInfo,
    options: &HttpOptions,
) -> Result<Response<ResponseBody>, Infallible> {
    let mut info = info.clone();
    if let (Some(proxies), Some(peer)) = (&options.trusted_proxies, info.peer) {
        info.forwarded = proxies.forwarded(peer.ip(), &request);
    }
    let local = Local {
        port: info.local.map(|local| local.port()),
        tls: info.tls,
    };
    let forwarded_host = info.forwarded.as_ref().and_then(|f| f.host.as_deref());
    let site = options.sites.find(
        forwarded_host.or_else(|| own_host(&request)),
        local,
        request.uri().path(),
    );
    let log = site
        .access_log
        .as_ref()
        .map(|log| log.start_request(&request, info.client()));
    request.extensions_mut().insert(info);
    let encoding = match site.compress {
        Some(_) => Encoding::accepted(request.method(), request.headers()),
        None => Encoding::Identity,
    };

    let file = site.sendfile.as_ref().map(|sendfile| sendfile.prepare(&mut request));

    let mut response = match &site.app {
        Some(app) => app.clone().oneshot(request).await?,
        None => files::status(StatusCode::NOT_FOUND),
    };

    if let (Some(sendfile), Some(file)) = (&site.sendfile, file) {
        response = sendfile.respond(response, file).await;
    }

    for (name, value) in &site.headers {
        response.headers_mut().insert(name, value.clone());
    }

    if let Some(levels) = site.compress {
        response = compress::encode(response, encoding, levels);
    }

    Ok(match log {
        Some(log) => log.respond(response),
        None => response,
    })
}
