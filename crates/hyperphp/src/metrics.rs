//! The Prometheus metrics, served on their own address by a thread of their own, with the health
//! of the server: `/healthz` while it runs, `/ready` while each pool has workers
//! ready for requests.

use std::{
    convert::Infallible,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::Full;
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use hyperphp_tower::PoolStats;
use prometheus_client::{
    encoding::{EncodeLabelSet, text::encode},
    metrics::{family::Family, gauge::Gauge},
    registry::Registry,
};
use serde_json::json;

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

/// What `/ready` reads: the workers of the pools, and whether the server stops.
pub struct Health {
    pub pools: Arc<crate::pools::Pools>,
    pub stopping: Arc<AtomicBool>,
}

/// Serves `registry` on `GET /metrics`, and the health, until the process exits.
pub fn serve(listener: Listener, registry: Registry, health: Health) -> io::Result<()> {
    let registry = Arc::new(registry);
    let health = Arc::new(health);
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
                let (registry, health) = (registry.clone(), health.clone());
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        let response = respond(&registry, &health, &request);
                        async move { Ok::<_, Infallible>(response) }
                    });
                    let _ = http1::Builder::new().serve_connection(io, service).await;
                });
            }
        });
    })?;
    Ok(())
}

fn respond(registry: &Registry, health: &Health, request: &Request<Incoming>) -> Response<Full<Bytes>> {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return status(StatusCode::METHOD_NOT_ALLOWED);
    }
    match request.uri().path() {
        "/metrics" => {}
        "/healthz" => return text(StatusCode::OK, "ok\n".into()),
        "/ready" => {
            let stopping = health.stopping.load(Ordering::Relaxed);
            let stats = health.pools.stats().collect::<Vec<_>>();
            let code = match stats.iter().all(|(_, stats)| stats.ready > 0) && !stopping {
                true => StatusCode::OK,
                false => StatusCode::SERVICE_UNAVAILABLE,
            };
            let mut body = health_of(stats.iter().map(|(_, stats)| stats));
            body["stopping"] = stopping.into();
            body["pools"] = stats
                .iter()
                .map(|(name, stats)| ((*name).to_owned(), health_of(std::iter::once(stats))))
                .collect::<serde_json::Map<_, _>>()
                .into();
            let body = format!("{body}\n");
            let mut response = text(code, body);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/json"),
            );
            return response;
        }
        _ => return status(StatusCode::NOT_FOUND),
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

/// The workers of `pools` together, for `/ready`.
fn health_of<'a>(pools: impl Iterator<Item = &'a PoolStats> + Clone) -> serde_json::Value {
    let sum = |read: fn(&PoolStats) -> usize| pools.clone().map(read).sum::<usize>();
    json!({
        "ready": sum(|stats| stats.ready),
        "workers": sum(|stats| stats.workers),
        "busy": sum(|stats| stats.busy),
        "queued": sum(|stats| stats.queued),
    })
}

fn text(status: StatusCode, body: String) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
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
            Listener::Tls(_) => return Err(io::Error::other("the metrics are served without TLS")),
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
