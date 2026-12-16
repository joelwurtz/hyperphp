//! What an HTTP thread does with a request: serves a static file, or hands the request to a PHP
//! worker and relays its response.

pub mod body;
pub mod resolve;
pub mod static_files;

use std::{
    ffi::CString,
    net::SocketAddr,
    time::{Duration, SystemTime},
};

use bytes::{Bytes, BytesMut};
use http::{HeaderMap, Method, Request, Response, StatusCode, Version, header};
use http_body::Body as _;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use tokio::sync::{mpsc, oneshot};

use self::{
    body::ResponseBody,
    resolve::{Resolver, Script, Target},
};
use crate::php::request::{Job, RequestBody, RequestInfo, ResponseStart, ServerVars};

/// Chunks of a streamed request body waiting for PHP.
const REQUEST_STREAM_CHANNEL_SIZE: usize = 8;

/// What a connection knows about itself.
#[derive(Debug, Clone)]
pub struct ConnInfo {
    pub local: Option<SocketAddr>,
    pub peer: Option<SocketAddr>,
    pub tls: bool,
}

/// Where the PHP requests go.
pub enum Dispatch {
    /// The queue of the PHP threads of this process (`threads` mode).
    Local(flume::Sender<Job>),
    /// The worker processes (`process` mode).
    Remote(std::sync::Arc<crate::process::Pool>),
}

pub struct App {
    pub resolver: Resolver,
    pub document_root: String,
    pub dispatch: Dispatch,
    /// The worker script, filename and URL path, in worker mode.
    pub worker: Option<(std::path::PathBuf, String)>,
    pub queue_timeout: Duration,
    pub body_buffer_size: usize,
}

pub fn status(status: StatusCode) -> Response<ResponseBody> {
    let mut response = Response::new(ResponseBody::empty());
    *response.status_mut() = status;
    response
}

impl App {
    pub async fn handle(&self, request: Request<Incoming>, conn: &ConnInfo) -> Response<ResponseBody> {
        let target = self.resolver.resolve(request.uri().path());

        if let Some((filename, name)) = &self.worker
            && matches!(target, Target::Php(_) | Target::NotFound)
        {
            let script = Script {
                filename: filename.clone(),
                name: name.clone(),
                path_info: String::new(),
            };
            return self.php(request, conn, script).await;
        }

        match target {
            Target::Php(script) => self.php(request, conn, script).await,
            Target::Static(path) => static_files::serve(&request, &path).await,
            Target::NotFound => status(StatusCode::NOT_FOUND),
            Target::Forbidden => status(StatusCode::FORBIDDEN),
        }
    }

    async fn php(&self, request: Request<Incoming>, conn: &ConnInfo, script: Script) -> Response<ResponseBody> {
        let (parts, body) = request.into_parts();

        let Some(info) = request_info(&parts, &script) else {
            return status(StatusCode::BAD_REQUEST);
        };
        let server_vars = self.server_vars(&parts, conn, &script);

        let body = match read_body(body, self.body_buffer_size).await {
            Ok(body) => body,
            Err(err) => {
                tracing::debug!("cannot read the request body: {err}");
                return status(StatusCode::BAD_REQUEST);
            }
        };

        let (respond, response) = oneshot::channel();
        let job = Job {
            info,
            server_vars,
            body,
            respond,
        };

        match &self.dispatch {
            Dispatch::Local(jobs) => match tokio::time::timeout(self.queue_timeout, jobs.send_async(job)).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return status(StatusCode::SERVICE_UNAVAILABLE),
                Err(_) => {
                    tracing::warn!("no PHP worker free after {:?}", self.queue_timeout);
                    return status(StatusCode::SERVICE_UNAVAILABLE);
                }
            },
            Dispatch::Remote(pool) => {
                pool.submit(job);
            }
        }

        let Ok(start) = response.await else {
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        };

        let (head, body) = match start {
            ResponseStart::Full { head, body } => (head, ResponseBody::full(body)),
            ResponseStart::Stream { head, first, rest } => (
                head,
                ResponseBody::Stream {
                    first: Some(first),
                    rest,
                },
            ),
        };

        let mut response = Response::new(body);
        *response.status_mut() = head.status;
        let headers = response.headers_mut();
        headers.reserve(head.headers.len());

        for (name, value) in head.headers {
            // Connection specific: hyper writes them.
            if name == header::CONNECTION || name == header::TRANSFER_ENCODING || name.as_str() == "keep-alive" {
                continue;
            }
            headers.append(name, value);
        }

        response
    }

    fn server_vars(&self, parts: &http::request::Parts, conn: &ConnInfo, script: &Script) -> ServerVars {
        let mut vars = ServerVars::with_capacity(24 + parts.headers.len());
        let uri = &parts.uri;

        vars.push(
            b"SERVER_SOFTWARE",
            concat!("hyperphp/", env!("CARGO_PKG_VERSION")).as_bytes(),
        );
        vars.push(b"GATEWAY_INTERFACE", b"CGI/1.1");
        vars.push(b"SERVER_PROTOCOL", protocol(parts.version).as_bytes());
        vars.push(b"REQUEST_METHOD", parts.method.as_str().as_bytes());
        vars.push(
            b"REQUEST_URI",
            uri.path_and_query().map_or("/", |p| p.as_str()).as_bytes(),
        );
        vars.push(b"QUERY_STRING", uri.query().unwrap_or_default().as_bytes());
        vars.push(b"DOCUMENT_ROOT", self.document_root.as_bytes());
        vars.push(b"SCRIPT_FILENAME", script.filename.as_os_str().as_encoded_bytes());
        vars.push(b"SCRIPT_NAME", script.name.as_bytes());

        let mut php_self = String::with_capacity(script.name.len() + script.path_info.len());
        php_self.push_str(&script.name);
        php_self.push_str(&script.path_info);
        vars.push(b"PHP_SELF", php_self.as_bytes());
        vars.push(b"DOCUMENT_URI", php_self.as_bytes());

        if !script.path_info.is_empty() {
            vars.push(b"PATH_INFO", script.path_info.as_bytes());
            let mut translated = self.document_root.clone();
            translated.push_str(&script.path_info);
            vars.push(b"PATH_TRANSLATED", translated.as_bytes());
        }

        vars.push(b"REQUEST_SCHEME", if conn.tls { b"https" } else { b"http" });
        if conn.tls {
            vars.push(b"HTTPS", b"on");
        }

        if let Some(peer) = conn.peer {
            vars.push(b"REMOTE_ADDR", peer.ip().to_string().as_bytes());
            vars.push(b"REMOTE_PORT", peer.port().to_string().as_bytes());
        }
        if let Some(local) = conn.local {
            vars.push(b"SERVER_ADDR", local.ip().to_string().as_bytes());
            vars.push(b"SERVER_PORT", local.port().to_string().as_bytes());
        }

        let host = parts
            .headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .or_else(|| uri.authority().map(|a| a.as_str()));
        if let Some(host) = host {
            vars.push(b"SERVER_NAME", strip_port(host).as_bytes());
            // HTTP/2 requests carry the host in `:authority`.
            if !parts.headers.contains_key(header::HOST) {
                vars.push(b"HTTP_HOST", host.as_bytes());
            }
        }

        if let Some(content_type) = parts.headers.get(header::CONTENT_TYPE) {
            vars.push(b"CONTENT_TYPE", content_type.as_bytes());
        }
        if let Some(content_length) = parts.headers.get(header::CONTENT_LENGTH) {
            vars.push(b"CONTENT_LENGTH", content_length.as_bytes());
        }

        push_headers(&mut vars, &parts.headers);

        vars
    }
}

fn push_headers(vars: &mut ServerVars, headers: &HeaderMap) {
    let mut joined = Vec::new();

    for name in headers.keys() {
        // Already in `CONTENT_TYPE` and `CONTENT_LENGTH`. `Proxy` would become `HTTP_PROXY`, which
        // HTTP clients read as their proxy (httpoxy).
        if name == header::CONTENT_TYPE || name == header::CONTENT_LENGTH || name == "proxy" {
            continue;
        }

        let mut values = headers.get_all(name).iter();
        let Some(first) = values.next() else {
            continue;
        };

        match values.next() {
            None => vars.push_header(name.as_str(), first.as_bytes()),
            Some(second) => {
                let separator: &[u8] = if name == header::COOKIE { b"; " } else { b", " };
                joined.clear();
                joined.extend_from_slice(first.as_bytes());
                for value in std::iter::once(second).chain(values) {
                    joined.extend_from_slice(separator);
                    joined.extend_from_slice(value.as_bytes());
                }
                vars.push_header(name.as_str(), &joined);
            }
        }
    }
}

fn request_info(parts: &http::request::Parts, script: &Script) -> Option<RequestInfo> {
    let headers = &parts.headers;
    let uri = &parts.uri;

    let cookie = {
        let mut cookies = headers.get_all(header::COOKIE).iter();
        match (cookies.next(), cookies.next()) {
            (None, _) => None,
            (Some(cookie), None) => Some(CString::new(cookie.as_bytes()).ok()?),
            // HTTP/2 may split the cookies in several headers.
            (Some(first), Some(second)) => {
                let mut joined = first.as_bytes().to_vec();
                for cookie in std::iter::once(second).chain(cookies) {
                    joined.extend_from_slice(b"; ");
                    joined.extend_from_slice(cookie.as_bytes());
                }
                Some(CString::new(joined).ok()?)
            }
        }
    };

    let content_length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);

    let optional = |name| match headers.get(name) {
        Some(value) => CString::new(value.as_bytes()).map(Some),
        None => Ok(None),
    };

    Some(RequestInfo {
        method: CString::new(parts.method.as_str()).ok()?,
        request_uri: CString::new(uri.path_and_query().map_or("/", |p| p.as_str())).ok()?,
        query_string: CString::new(uri.query().unwrap_or_default()).ok()?,
        script_filename: CString::new(script.filename.as_os_str().as_encoded_bytes()).ok()?,
        content_type: optional(header::CONTENT_TYPE).ok()?,
        content_length,
        cookie,
        authorization: optional(header::AUTHORIZATION).ok()?,
        proto_num: match parts.version {
            Version::HTTP_09 => 900,
            Version::HTTP_10 => 1000,
            Version::HTTP_11 => 1100,
            Version::HTTP_2 => 2000,
            _ => 3000,
        },
        request_time: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64()),
        head_only: parts.method == Method::HEAD,
    })
}

fn protocol(version: Version) -> &'static str {
    match version {
        Version::HTTP_09 => "HTTP/0.9",
        Version::HTTP_10 => "HTTP/1.0",
        Version::HTTP_11 => "HTTP/1.1",
        Version::HTTP_2 => "HTTP/2.0",
        _ => "HTTP/3.0",
    }
}

fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        return host.split_once(']').map_or(host, |(ip, _)| &host[..=ip.len()]);
    }

    host.rsplit_once(':').map_or(host, |(name, _)| name)
}

/// Reads the body up to `limit` bytes. Beyond, the rest is streamed to PHP as it comes.
async fn read_body(mut body: Incoming, limit: usize) -> Result<RequestBody, hyper::Error> {
    if body.is_end_stream() {
        return Ok(RequestBody::Empty);
    }

    let mut first: Option<Bytes> = None;
    let mut buffered = BytesMut::new();

    let buffered = loop {
        let len = first.as_ref().map_or(0, Bytes::len) + buffered.len();

        if len > limit {
            break match first.take() {
                Some(first) if buffered.is_empty() => first,
                Some(first) => {
                    let mut joined = BytesMut::with_capacity(len);
                    joined.extend_from_slice(&first);
                    joined.extend_from_slice(&buffered);
                    joined.freeze()
                }
                None => buffered.freeze(),
            };
        }

        let Some(frame) = body.frame().await else {
            // A single chunk is kept as is, without a copy.
            return Ok(match first {
                Some(first) if buffered.is_empty() => RequestBody::Buffered(first),
                Some(first) => {
                    let mut joined = BytesMut::with_capacity(len);
                    joined.extend_from_slice(&first);
                    joined.extend_from_slice(&buffered);
                    RequestBody::Buffered(joined.freeze())
                }
                None if buffered.is_empty() => RequestBody::Empty,
                None => RequestBody::Buffered(buffered.freeze()),
            });
        };

        let Ok(data) = frame?.into_data() else {
            continue;
        };

        if first.is_none() && buffered.is_empty() {
            first = Some(data);
        } else {
            buffered.extend_from_slice(&data);
        }
    };

    let (sender, rest) = mpsc::channel(REQUEST_STREAM_CHANNEL_SIZE);

    tokio::task::spawn_local(async move {
        while let Some(frame) = body.frame().await {
            let Ok(frame) = frame else {
                // PHP sees the body end early.
                return;
            };
            if let Ok(data) = frame.into_data()
                && sender.send(data).await.is_err()
            {
                return;
            }
        }
    });

    Ok(RequestBody::Streaming { buffered, rest })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        assert_eq!(strip_port("example.com"), "example.com");
        assert_eq!(strip_port("example.com:8080"), "example.com");
        assert_eq!(strip_port("[::1]:8080"), "[::1]");
        assert_eq!(strip_port("[::1]"), "[::1]");
    }

    #[test]
    fn joined_headers() {
        let mut headers = HeaderMap::new();
        headers.append("accept", "a".parse().unwrap());
        headers.append("accept", "b".parse().unwrap());
        headers.append("cookie", "x=1".parse().unwrap());
        headers.append("cookie", "y=2".parse().unwrap());
        headers.append("proxy", "http://evil".parse().unwrap());
        headers.append("content-type", "text/plain".parse().unwrap());

        let mut vars = ServerVars::default();
        push_headers(&mut vars, &headers);
        let vars = vars.iter().collect::<Vec<_>>();

        assert_eq!(
            vars,
            [
                (&b"HTTP_ACCEPT\0"[..], &b"a, b"[..]),
                (&b"HTTP_COOKIE\0"[..], &b"x=1; y=2"[..]),
            ]
        );
    }
}
