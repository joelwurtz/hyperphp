use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body::Body;
use http_body_util::{BodyExt, combinators::UnsyncBoxBody};
use tower_layer::Layer;
use tower_service::Service;

use crate::{Pool, ResolveScript, request};

/// The error of a boxed body.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The body of the responses of a [`PhpService`]: PHP's, or the one of the next service.
pub type ResponseBody = UnsyncBoxBody<Bytes, BoxError>;

#[derive(Debug, Clone, Copy)]
struct Options {
    body_buffer_size: usize,
    queue_timeout: Duration,
}

/// Runs PHP for the requests its [`ResolveScript`] finds a script for, and hands the others to
/// the next service.
///
/// What goes wrong on the PHP side becomes a response: 503 when no worker takes the request
/// within the queue timeout, 500 when the worker dies, 400 when the request body cannot be read.
pub struct PhpLayer<R> {
    pool: Pool,
    resolver: Arc<R>,
    options: Options,
    #[cfg(feature = "metrics")]
    metrics: Option<Arc<crate::metrics::PhpMetrics>>,
}

impl<R> Clone for PhpLayer<R> {
    fn clone(&self) -> Self {
        Self {
            pool: self.pool.clone(),
            resolver: self.resolver.clone(),
            options: self.options,
            #[cfg(feature = "metrics")]
            metrics: self.metrics.clone(),
        }
    }
}

impl<R> PhpLayer<R> {
    pub fn new(pool: Pool, resolver: R) -> Self {
        Self {
            pool,
            resolver: Arc::new(resolver),
            options: Options {
                body_buffer_size: 1024 * 1024,
                queue_timeout: Duration::from_secs(30),
            },
            #[cfg(feature = "metrics")]
            metrics: None,
        }
    }

    /// Request bodies up to this size are read before they go to PHP, so that a slow client does
    /// not hold a worker. Larger bodies are streamed to PHP. Defaults to 1 MiB.
    pub fn body_buffer_size(mut self, size: usize) -> Self {
        self.options.body_buffer_size = size;
        self
    }

    /// Time a request waits for a worker before a 503. Defaults to 30 s.
    pub fn queue_timeout(mut self, timeout: Duration) -> Self {
        self.options.queue_timeout = timeout;
        self
    }

    /// Counts the PHP requests in `metrics`.
    #[cfg(feature = "metrics")]
    pub fn metrics(mut self, metrics: Arc<crate::metrics::PhpMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }
}

impl<S, R> Layer<S> for PhpLayer<R> {
    type Service = PhpService<S, R>;

    fn layer(&self, inner: S) -> Self::Service {
        PhpService {
            inner,
            pool: self.pool.clone(),
            resolver: self.resolver.clone(),
            options: self.options,
            #[cfg(feature = "metrics")]
            metrics: self.metrics.clone(),
        }
    }
}

/// The service of a [`PhpLayer`].
pub struct PhpService<S, R> {
    inner: S,
    pool: Pool,
    resolver: Arc<R>,
    options: Options,
    #[cfg(feature = "metrics")]
    metrics: Option<Arc<crate::metrics::PhpMetrics>>,
}

impl<S: Clone, R> Clone for PhpService<S, R> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            pool: self.pool.clone(),
            resolver: self.resolver.clone(),
            options: self.options,
            #[cfg(feature = "metrics")]
            metrics: self.metrics.clone(),
        }
    }
}

impl<S, R, B, InnerBody> Service<Request<B>> for PhpService<S, R>
where
    S: Service<Request<B>, Response = Response<InnerBody>> + Clone + Send + 'static,
    S::Future: Send,
    R: ResolveScript + Send + Sync + 'static,
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Send,
    InnerBody: Body<Data = Bytes> + Send + 'static,
    InnerBody::Error: Into<BoxError>,
{
    type Response = Response<ResponseBody>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        let (parts, body) = request.into_parts();

        let Some(script) = self.resolver.resolve(&parts) else {
            // The ready service handles the request, a fresh clone stays for the next one.
            let clone = self.inner.clone();
            let mut inner = std::mem::replace(&mut self.inner, clone);
            return Box::pin(async move {
                let response = inner.call(Request::from_parts(parts, body)).await?;
                Ok(response.map(|body| body.map_err(Into::into).boxed_unsync()))
            });
        };

        let pool = self.pool.clone();
        let options = self.options;
        #[cfg(feature = "metrics")]
        let metrics = self.metrics.clone().map(crate::metrics::RequestMetrics::start);

        Box::pin(async move {
            let response = php(&pool, options, &parts, &script, body).await;

            #[cfg(feature = "metrics")]
            if let Some(mut metrics) = metrics {
                let queue_time = response.extensions().get::<crate::QueueTime>().map(|t| t.0);
                metrics.respond(response.status(), queue_time);
                return Ok(response.map(|body| {
                    crate::metrics::MeteredBody {
                        body,
                        _metrics: metrics,
                    }
                    .map_err(|never| match never {})
                    .boxed_unsync()
                }));
            }

            Ok(response.map(|body| body.map_err(|never| match never {}).boxed_unsync()))
        })
    }
}

async fn php<B>(
    pool: &Pool,
    options: Options,
    parts: &http::request::Parts,
    script: &crate::PhpScript,
    body: B,
) -> Response<crate::PhpBody>
where
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Send,
{
    let deadline = Instant::now() + options.queue_timeout;

    let body = match request::read_body(body, options.body_buffer_size).await {
        Ok(body) => body,
        Err(_) => {
            tracing::debug!("cannot read the request body");
            return request::status(StatusCode::BAD_REQUEST);
        }
    };

    let Some((job, response)) = request::job(parts, script, body, deadline) else {
        return request::status(StatusCode::BAD_REQUEST);
    };

    if let Err(status) = pool.submit(job).await {
        return request::status(status);
    }

    match response.recv_async().await {
        Ok(start) => request::response(start),
        // The worker went away before it answered.
        Err(_) => request::status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}
