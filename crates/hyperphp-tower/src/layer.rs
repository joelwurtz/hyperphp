use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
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
    #[cfg(feature = "otel")]
    tracing: Option<Arc<crate::otel::Tracing>>,
    #[cfg(feature = "otel")]
    meters: Option<Arc<crate::otel::Meters>>,
}

impl<R> Clone for PhpLayer<R> {
    fn clone(&self) -> Self {
        Self {
            pool: self.pool.clone(),
            resolver: self.resolver.clone(),
            options: self.options,
            #[cfg(feature = "metrics")]
            metrics: self.metrics.clone(),
            #[cfg(feature = "otel")]
            tracing: self.tracing.clone(),
            #[cfg(feature = "otel")]
            meters: self.meters.clone(),
        }
    }
}

impl<R> PhpLayer<R> {
    /// Traces the requests when the workers of `pool` do ([`PoolBuilder::trace`](crate::PoolBuilder::trace)),
    /// with the tracer provider of the process as it is now, and counts them in the metrics when
    /// `pool` was built for it ([`PoolBuilder::export_metrics`](crate::PoolBuilder::export_metrics)),
    /// with its meter provider as it is now.
    pub fn new(pool: Pool, resolver: R) -> Self {
        Self {
            #[cfg(feature = "otel")]
            meters: pool.metered().then(|| Arc::new(crate::otel::Meters::new(&pool))),
            #[cfg(feature = "otel")]
            tracing: pool.traced().then(|| {
                let redacted = crate::otel::DEFAULT_REDACTED_QUERY_PARAMETERS
                    .iter()
                    .map(|&name| name.to_owned());
                Arc::new(crate::otel::Tracing::new(redacted.collect()))
            }),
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

    /// This layer with another resolver: the same pool, options, metrics and traces. For a server
    /// with several sites, one layer for each.
    pub fn with_resolver<T>(&self, resolver: T) -> PhpLayer<T> {
        PhpLayer {
            pool: self.pool.clone(),
            resolver: Arc::new(resolver),
            options: self.options,
            #[cfg(feature = "metrics")]
            metrics: self.metrics.clone(),
            #[cfg(feature = "otel")]
            tracing: self.tracing.clone(),
            #[cfg(feature = "otel")]
            meters: self.meters.clone(),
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

    /// The value of the query parameter `name` is `REDACTED` in the traces (`url.query`), as the
    /// ones of [`DEFAULT_REDACTED_QUERY_PARAMETERS`](crate::otel::DEFAULT_REDACTED_QUERY_PARAMETERS):
    /// for a secret in the query, as a token. The name is compared as the client sends it.
    #[cfg(feature = "otel")]
    pub fn redact_query_parameter(mut self, name: impl Into<String>) -> Self {
        if let Some(tracing) = &self.tracing {
            let mut redacted = tracing.redacted_query().to_vec();
            redacted.push(name.into());
            self.tracing = Some(Arc::new(crate::otel::Tracing::new(redacted)));
        }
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
            #[cfg(feature = "otel")]
            tracing: self.tracing.clone(),
            #[cfg(feature = "otel")]
            meters: self.meters.clone(),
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
    #[cfg(feature = "otel")]
    tracing: Option<Arc<crate::otel::Tracing>>,
    #[cfg(feature = "otel")]
    meters: Option<Arc<crate::otel::Meters>>,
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
            #[cfg(feature = "otel")]
            tracing: self.tracing.clone(),
            #[cfg(feature = "otel")]
            meters: self.meters.clone(),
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
        let mut metrics = self.metrics.clone().map(crate::metrics::RequestMetrics::start);
        #[cfg(feature = "otel")]
        let mut meter = (self.meters.clone()).map(|meters| crate::otel::RequestMeter::start(meters, &parts, &script));
        #[cfg(feature = "otel")]
        let (mut span, trace) = match &self.tracing {
            Some(tracing) => {
                let (span, trace) = crate::otel::RequestSpan::start(tracing, &parts, &script);
                (Some(span), trace)
            }
            None => (None, None),
        };
        #[cfg(not(feature = "otel"))]
        let trace = None;

        Box::pin(async move {
            let response = php(
                &pool,
                options,
                &parts,
                &script,
                body,
                trace,
                #[cfg(feature = "otel")]
                span.as_ref(),
            )
            .await;

            #[cfg(feature = "metrics")]
            if let Some(metrics) = &mut metrics {
                let queue_time = response.extensions().get::<crate::QueueTime>().map(|t| t.0);
                metrics.respond(response.status(), queue_time);
            }
            #[cfg(feature = "otel")]
            {
                let route = response.extensions().get::<crate::PhpRoute>().map(|r| r.0.as_str());
                if let Some(span) = &mut span {
                    span.respond(response.status(), route);
                }
                if let Some(meter) = &mut meter {
                    let queue_time = response.extensions().get::<crate::QueueTime>().map(|t| t.0);
                    meter.respond(response.status(), route, queue_time);
                }
            }

            let guard = ResponseGuard {
                #[cfg(feature = "metrics")]
                _metrics: metrics,
                #[cfg(feature = "otel")]
                _meter: meter,
                #[cfg(feature = "otel")]
                span,
            };
            Ok(response.map(|body| GuardedBody { body, _guard: guard }.boxed_unsync()))
        })
    }
}

/// What a PHP response keeps until its body ends, or the client goes away: the metrics and the
/// span of its request.
struct ResponseGuard {
    #[cfg(feature = "metrics")]
    _metrics: Option<crate::metrics::RequestMetrics>,
    #[cfg(feature = "otel")]
    _meter: Option<crate::otel::RequestMeter>,
    #[cfg(feature = "otel")]
    span: Option<crate::otel::RequestSpan>,
}

struct GuardedBody {
    body: crate::PhpBody,
    _guard: ResponseGuard,
}

impl Body for GuardedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        let frame = Pin::new(&mut this.body).poll_frame(cx);
        #[cfg(feature = "otel")]
        if let (Poll::Ready(Some(Ok(frame))), Some(span)) = (&frame, &mut this._guard.span)
            && let Some(data) = frame.data_ref()
        {
            span.sent(data.len());
        }
        frame.map_err(|never| match never {})
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

async fn php<B>(
    pool: &Pool,
    options: Options,
    parts: &http::request::Parts,
    script: &crate::PhpScript,
    body: B,
    trace: Option<hyperphp_sapi::request::TraceParent>,
    #[cfg(feature = "otel")] span: Option<&crate::otel::RequestSpan>,
) -> Response<crate::PhpBody>
where
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Send,
{
    let deadline = Instant::now() + options.queue_timeout;

    #[cfg(feature = "otel")]
    let read_from = (!body.is_end_stream()).then(std::time::SystemTime::now);
    let body = request::read_body(body, options.body_buffer_size).await;
    #[cfg(feature = "otel")]
    if let (Some(span), Some(start)) = (span, read_from) {
        span.body_read(start);
    }
    let body = match body {
        Ok(body) => body,
        Err(_) => {
            tracing::debug!("cannot read the request body");
            return request::status(StatusCode::BAD_REQUEST);
        }
    };

    #[cfg(feature = "otel")]
    let traceparent = span.map(crate::otel::RequestSpan::traceparent);
    #[cfg(not(feature = "otel"))]
    let traceparent = None;
    let Some((job, response)) = request::job(parts, script, body, deadline, trace, traceparent) else {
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
