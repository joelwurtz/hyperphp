use std::{cell::Cell, convert::Infallible, future::Future, rc::Rc, sync::Arc, time::Duration};

use hyper::{body::Incoming, service::service_fn};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::conn::auto,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::Notify,
};
use tokio_util::sync::CancellationToken;

use super::gate::Permit;
use crate::http::{App, ConnInfo};

/// Runs the tasks of a connection (h2 streams) on the thread of the connection.
#[derive(Clone, Copy)]
pub struct LocalExec;

impl<F> hyper::rt::Executor<F> for LocalExec
where
    F: Future + 'static,
{
    fn execute(&self, future: F) {
        tokio::task::spawn_local(future);
    }
}

pub type Builder = auto::Builder<LocalExec>;

/// Time given to a connection accepted right before a stop to send its request.
const FIRST_REQUEST_GRACE: Duration = Duration::from_secs(1);

pub fn builder(header_read_timeout: Duration) -> Builder {
    let mut builder = auto::Builder::new(LocalExec);
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(header_read_timeout)
        .keep_alive(true);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(Duration::from_secs(20))
        .keep_alive_timeout(Duration::from_secs(20));
    builder
}

/// Serves the requests of a connection, HTTP/1 or HTTP/2 (prior knowledge), until it closes or
/// the server stops.
pub async fn serve<IO>(
    io: IO,
    info: ConnInfo,
    permit: Option<Permit>,
    app: Arc<App>,
    builder: Rc<Builder>,
    shutdown: CancellationToken,
    shutdown_timeout: Duration,
) where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let info = Rc::new(info);
    let seen_request = Rc::new(Cell::new(false));
    let first_request = Rc::new(Notify::new());
    let permit = Rc::new(Cell::new(permit));

    let service = {
        let seen_request = seen_request.clone();
        let first_request = first_request.clone();

        service_fn(move |request: http::Request<Incoming>| {
            if !seen_request.replace(true) {
                first_request.notify_one();
            }

            let app = app.clone();
            let info = info.clone();
            let permit = permit.take();
            async move { Ok::<_, Infallible>(app.handle(request, &info, permit).await) }
        })
    };

    let connection = builder.serve_connection_with_upgrades(TokioIo::new(io), service);
    tokio::pin!(connection);

    tokio::select! {
        res = connection.as_mut() => return log_connection_error(res),
        () = shutdown.cancelled() => {}
    }

    // Accepted right before the stop: the client is sending its request, answer it rather than
    // close the connection under it.
    if !seen_request.get() {
        tokio::select! {
            res = connection.as_mut() => return log_connection_error(res),
            () = first_request.notified() => {}
            () = tokio::time::sleep(FIRST_REQUEST_GRACE) => {}
        }
    }

    connection.as_mut().graceful_shutdown();
    match tokio::time::timeout(shutdown_timeout, connection).await {
        Ok(res) => log_connection_error(res),
        Err(_) => tracing::warn!("connection still open after the shutdown timeout, closing it"),
    }
}

fn log_connection_error(res: Result<(), Box<dyn std::error::Error + Send + Sync>>) {
    if let Err(err) = res {
        tracing::debug!("connection error: {err}");
    }
}
