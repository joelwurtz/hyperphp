//! A request for PHP from an HTTP request, and an HTTP response from what PHP answers.

use std::{
    ffi::CString,
    time::{Instant, SystemTime},
};

use bytes::{Buf, Bytes, BytesMut};
use http::{HeaderMap, Method, Response, StatusCode, Version, header, request::Parts};
use http_body::Body;
use http_body_util::BodyExt;
use hyperphp_sapi::request::{
    BodyIncomplete, Job, RequestBody, RequestInfo, ResponseStart, ServerVars, TraceParent, monotonic_ns,
    respond_channel,
};

use crate::{PhpScript, body::PhpBody};

/// Chunks of a streamed request body waiting for PHP.
const REQUEST_STREAM_CHANNEL_SIZE: usize = 8;

/// The request for PHP, and where its response comes. `None` when a header or the URL cannot go
/// to PHP (a NUL byte).
pub(crate) fn job(
    parts: &Parts,
    script: &PhpScript,
    body: RequestBody,
    deadline: Instant,
    trace: Option<TraceParent>,
    traceparent: Option<String>,
) -> Option<(Job, flume::Receiver<ResponseStart>)> {
    let mut info = request_info(parts, script)?;
    info.trace = trace;
    let mut server_vars = server_vars(parts, script);
    // After the variables of the script: the server has the last word on its trace.
    #[cfg(feature = "otel")]
    if let Some(traceparent) = traceparent {
        server_vars.push(crate::otel::TRACEPARENT_SERVER_VAR.as_bytes(), traceparent.as_bytes());
    }
    #[cfg(not(feature = "otel"))]
    let _ = traceparent;
    let (respond, response) = respond_channel();

    Some((
        Job {
            info,
            server_vars,
            body,
            respond,
            deadline,
        },
        response,
    ))
}

/// The HTTP response of what PHP answered.
/// In the extensions of a response of PHP: how long its request waited for a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueTime(pub std::time::Duration);

/// In the extensions of a response of PHP: the route the application named for the request
/// (`hyperphp_set_route()`, or Symfony's route when the request is traced or the pool exports its
/// metrics).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhpRoute(pub String);

pub(crate) fn response(start: ResponseStart) -> Response<PhpBody> {
    let (head, body) = match start {
        ResponseStart::Full { head, body } => (head, PhpBody::full(body)),
        ResponseStart::Stream { head, first, rest } => (head, PhpBody::stream(first, rest)),
    };

    let mut response = Response::new(body);
    *response.status_mut() = head.status;
    if let Some(queue_time) = head.queue_time {
        response.extensions_mut().insert(QueueTime(queue_time));
    }
    if let Some(route) = head.route {
        response.extensions_mut().insert(PhpRoute(route));
    }
    // HTTP/1.1 sends it in the status line, HTTP/2 has none.
    if let Some(reason) = head.reason
        && let Ok(reason) = hyper::ext::ReasonPhrase::try_from(reason)
    {
        response.extensions_mut().insert(reason);
    }
    let headers = response.headers_mut();
    headers.reserve(head.headers.len());

    for (name, value) in head.headers {
        // Connection specific: the server writes them.
        if name == header::CONNECTION || name == header::TRANSFER_ENCODING || name.as_str() == "keep-alive" {
            continue;
        }
        headers.append(name, value);
    }

    response
}

pub(crate) fn status(status: StatusCode) -> Response<PhpBody> {
    let mut response = Response::new(PhpBody::empty());
    *response.status_mut() = status;
    response
}

fn server_vars(parts: &Parts, script: &PhpScript) -> ServerVars {
    let mut vars = ServerVars::with_capacity(24 + parts.headers.len() + script.server_vars.len());
    let document_root = script.document_root.as_os_str().as_encoded_bytes();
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
    vars.push(b"DOCUMENT_ROOT", document_root);
    vars.push(b"SCRIPT_FILENAME", script.filename.as_os_str().as_encoded_bytes());
    vars.push(b"SCRIPT_NAME", script.name.as_bytes());

    let mut php_self = String::with_capacity(script.name.len() + script.path_info.len());
    php_self.push_str(&script.name);
    php_self.push_str(&script.path_info);
    vars.push(b"PHP_SELF", php_self.as_bytes());
    vars.push(b"DOCUMENT_URI", php_self.as_bytes());

    if !script.path_info.is_empty() {
        vars.push(b"PATH_INFO", script.path_info.as_bytes());
        let mut translated = document_root.to_vec();
        translated.extend_from_slice(script.path_info.as_bytes());
        vars.push(b"PATH_TRANSLATED", &translated);
    }

    vars.push(b"REQUEST_SCHEME", if script.https { b"https" } else { b"http" });
    if script.https {
        vars.push(b"HTTPS", b"on");
    }

    let host = parts
        .headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()));

    // Without a socket address (a unix socket), applications still read them: empty, and the port
    // of the host or of the scheme, as nginx gives them.
    match script.remote_addr {
        Some(peer) => {
            vars.push(b"REMOTE_ADDR", peer.ip().to_string().as_bytes());
            // 0: unknown, as the address a proxy gives.
            if peer.port() != 0 {
                vars.push(b"REMOTE_PORT", peer.port().to_string().as_bytes());
            }
        }
        None => vars.push(b"REMOTE_ADDR", b""),
    }
    match script.local_addr {
        Some(local) => {
            vars.push(b"SERVER_ADDR", local.ip().to_string().as_bytes());
            vars.push(b"SERVER_PORT", local.port().to_string().as_bytes());
        }
        None => {
            let port = host
                .and_then(host_port)
                .unwrap_or(if script.https { "443" } else { "80" });
            vars.push(b"SERVER_PORT", port.as_bytes());
        }
    }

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

    for (name, value) in &script.server_vars {
        vars.push(name.as_bytes(), value.as_bytes());
    }

    vars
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

fn request_info(parts: &Parts, script: &PhpScript) -> Option<RequestInfo> {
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
        queued_at: monotonic_ns(),
        trace: None,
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

/// The port of `host`, `example.com:8080` or `[::1]:8080`.
fn host_port(host: &str) -> Option<&str> {
    let after = match host.strip_prefix('[') {
        Some(rest) => rest.split_once(']')?.1,
        None => host,
    };
    after
        .rsplit_once(':')
        .map(|(_, port)| port)
        .filter(|port| !port.is_empty())
}

fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        return host.split_once(']').map_or(host, |(ip, _)| &host[..=ip.len()]);
    }

    host.rsplit_once(':').map_or(host, |(name, _)| name)
}

/// Reads the body up to `limit` bytes. Beyond, the rest is streamed to PHP as it comes.
pub(crate) async fn read_body<B>(body: B, limit: usize) -> Result<RequestBody, B::Error>
where
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Send,
{
    if body.is_end_stream() {
        return Ok(RequestBody::Empty);
    }

    let mut body = Box::pin(body);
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

        let Ok(mut data) = frame?.into_data() else {
            continue;
        };
        let data = data.copy_to_bytes(data.remaining());

        if first.is_none() && buffered.is_empty() {
            first = Some(data);
        } else {
            buffered.extend_from_slice(&data);
        }
    };

    let (sender, rest) = flume::bounded(REQUEST_STREAM_CHANNEL_SIZE);

    tokio::spawn(async move {
        while let Some(frame) = body.frame().await {
            let Ok(frame) = frame else {
                // The client went away, or sent less than its `content-length`.
                let _ = sender.send_async(Err(BodyIncomplete)).await;
                return;
            };
            if let Ok(mut data) = frame.into_data()
                && sender
                    .send_async(Ok(data.copy_to_bytes(data.remaining())))
                    .await
                    .is_err()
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
        assert_eq!(host_port("example.com:8080"), Some("8080"));
        assert_eq!(host_port("example.com"), None);
        assert_eq!(host_port("[::1]:8080"), Some("8080"));
        assert_eq!(host_port("[::1]"), None);
    }

    #[test]
    fn server_vars_without_socket_addresses() {
        let vars = |host: &str, https: bool| {
            let (parts, ()) = http::Request::builder()
                .uri("/")
                .header("host", host)
                .body(())
                .unwrap()
                .into_parts();
            let script = PhpScript::new("/srv", "/srv/index.php", "/index.php").with_https(https);
            server_vars(&parts, &script)
                .iter()
                .map(|(name, value)| (String::from_utf8_lossy(name).into_owned(), value.to_vec()))
                .collect::<std::collections::HashMap<_, _>>()
        };

        let plain = vars("example.com", false);
        assert_eq!(plain["REMOTE_ADDR\0"], b"");
        assert_eq!(plain["SERVER_PORT\0"], b"80");
        assert_eq!(vars("example.com", true)["SERVER_PORT\0"], b"443");
        assert_eq!(vars("example.com:8080", false)["SERVER_PORT\0"], b"8080");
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
