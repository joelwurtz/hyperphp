//! The Prometheus metrics, served on their own address by a thread of their own.

use std::{convert::Infallible, io, sync::Arc};

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::Full;
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use prometheus_client::{
    encoding::{EncodeLabelSet, text::encode},
    metrics::{family::Family, gauge::Gauge},
    registry::Registry,
};

use crate::listener::Listener;

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct InfoLabels {
    version: &'static str,
    mode: &'static str,
}

/// Adds `hyperphp_info{version, mode} 1`.
pub fn register_info(registry: &mut Registry, mode: &'static str) {
    let info = Family::<InfoLabels, Gauge>::default();
    info.get_or_create(&InfoLabels {
        version: env!("CARGO_PKG_VERSION"),
        mode,
    })
    .set(1);
    registry.register("hyperphp_info", "The version of hyperphp and its mode", info);
}

/// Serves `registry` on `GET /metrics`, until the process exits.
pub fn serve(listener: Listener, registry: Registry) -> io::Result<()> {
    let registry = Arc::new(registry);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;

    std::thread::Builder::new().name("metrics".into()).spawn(move || {
        runtime.block_on(async move {
            let accept = match Accept::new(listener) {
                Ok(accept) => accept,
                Err(err) => return tracing::error!("cannot serve the metrics: {err}"),
            };
            loop {
                let io = match accept.next().await {
                    Ok(io) => io,
                    // Out of file descriptors, as the HTTP threads: wait for some to close.
                    Err(_) => {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let registry = registry.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        let response = respond(&registry, &request);
                        async move { Ok::<_, Infallible>(response) }
                    });
                    let _ = http1::Builder::new().serve_connection(io, service).await;
                });
            }
        });
    })?;
    Ok(())
}

fn respond(registry: &Registry, request: &Request<Incoming>) -> Response<Full<Bytes>> {
    if request.uri().path() != "/metrics" {
        return status(StatusCode::NOT_FOUND);
    }
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return status(StatusCode::METHOD_NOT_ALLOWED);
    }

    let mut body = String::new();
    if encode(&mut body, registry).is_err() {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let mut response = Response::new(Full::new(Bytes::from(body)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/openmetrics-text; version=1.0.0; charset=utf-8"),
    );
    response
}

fn status(status: StatusCode) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = status;
    response
}

enum Accept {
    Tcp(tokio::net::TcpListener),
    Unix(tokio::net::UnixListener),
}

/// A connection of either kind of socket.
type Io = TokioIo<Box<dyn Stream>>;

trait Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}

impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> Stream for T {}

impl Accept {
    fn new(listener: Listener) -> io::Result<Self> {
        Ok(match listener {
            Listener::Tcp(listener) => Self::Tcp(tokio::net::TcpListener::from_std(listener)?),
            Listener::Unix(listener) => Self::Unix(tokio::net::UnixListener::from_std(listener)?),
        })
    }

    async fn next(&self) -> io::Result<Io> {
        Ok(match self {
            Self::Tcp(listener) => TokioIo::new(Box::new(listener.accept().await?.0)),
            Self::Unix(listener) => TokioIo::new(Box::new(listener.accept().await?.0)),
        })
    }
}
