//! The HTTP server. An accept thread takes the connections and hands them in turn to the HTTP
//! threads. Each HTTP thread runs a single threaded runtime that serves its connections with the
//! [`App`] service: the PHP layer, which hands the PHP requests to the PHP workers, then the static
//! files.

mod conn;

use std::{
    io,
    net::SocketAddr,
    os::fd::AsFd,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use tokio::sync::mpsc;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::listener::{Listener, LocalInfo};

/// What serves the requests.
pub type App = hyperphp_tower::PhpService<crate::files::StaticFiles, crate::resolve::Routes>;

/// What a connection knows about itself, in the extensions of its requests.
#[derive(Debug, Clone)]
pub struct ConnInfo {
    pub local: Option<SocketAddr>,
    pub peer: Option<SocketAddr>,
    pub tls: bool,
    /// The client behind a trusted proxy, per request.
    pub forwarded: Option<crate::proxy::Forwarded>,
}

impl ConnInfo {
    /// The address of the client: behind a trusted proxy, the one it gives, without a port.
    pub fn client(&self) -> Option<SocketAddr> {
        match &self.forwarded {
            Some(forwarded) => Some(SocketAddr::new(forwarded.ip, 0)),
            None => self.peer,
        }
    }

    /// The client came with TLS, to the server or to its trusted proxy.
    pub fn https(&self) -> bool {
        self.forwarded.as_ref().and_then(|f| f.https).unwrap_or(self.tls)
    }
}

pub struct ServerOptions {
    pub io_threads: usize,
    /// Called on each HTTP thread, in its `LocalSet`, before it serves.
    pub on_thread_start: Arc<dyn Fn() + Send + Sync>,
    pub header_read_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub http: crate::pipeline::HttpOptions,
    /// The TLS of the `tls://` listeners.
    pub tls: Option<Arc<rustls::ServerConfig>>,
}

enum Stream {
    Tcp(std::net::TcpStream, SocketAddr),
    Unix(std::os::unix::net::UnixStream),
}

struct Accepted {
    stream: Stream,
    local: Arc<LocalInfo>,
}

/// A running server.
pub struct Server {
    threads: Vec<JoinHandle<()>>,
}

impl Server {
    /// Starts serving `listeners` until `shutdown` is cancelled.
    pub fn start(
        listeners: &[Listener],
        options: ServerOptions,
        app: App,
        shutdown: CancellationToken,
    ) -> io::Result<Self> {
        let mut threads = Vec::with_capacity(options.io_threads + 1);
        let mut workers = Vec::with_capacity(options.io_threads);
        let options = Arc::new(options);

        for id in 0..options.io_threads {
            let (sender, receiver) = mpsc::unbounded_channel();
            workers.push(sender);

            let app = app.clone();
            let options = options.clone();
            let shutdown = shutdown.clone();

            threads.push(std::thread::Builder::new().name(format!("http-{id}")).spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("cannot create the runtime of an HTTP thread");
                let local = tokio::task::LocalSet::new();

                local.block_on(&runtime, async {
                    (options.on_thread_start)();
                    serve(receiver, app, options, shutdown).await;
                });
            })?);
        }

        let listeners = listeners
            .iter()
            .map(|l| Ok((l.try_clone()?, Arc::new(l.local_info()))))
            .collect::<io::Result<Vec<_>>>()?;

        threads.push(
            std::thread::Builder::new()
                .name("accept".into())
                .spawn(move || accept(&listeners, &workers, &shutdown))?,
        );

        Ok(Self { threads })
    }

    /// Waits until every connection closed, once the server was asked to stop.
    pub fn join(self) {
        for thread in self.threads {
            let _ = thread.join();
        }
    }
}

/// Accepts the connections and hands them to the HTTP threads in turn: an HTTP thread accepting
/// for itself would get more than its share of the long lived connections.
fn accept(
    listeners: &[(Listener, Arc<LocalInfo>)],
    workers: &[mpsc::UnboundedSender<Accepted>],
    shutdown: &CancellationToken,
) {
    let next = AtomicUsize::new(0);
    let dispatch = |accepted| {
        let worker = next.fetch_add(1, Ordering::Relaxed) % workers.len();
        let _ = workers[worker].send(accepted);
    };

    while !shutdown.is_cancelled() {
        let mut fds = listeners
            .iter()
            .map(|(l, _)| match l {
                Listener::Tcp(l) | Listener::Tls(l) => PollFd::new(l.as_fd(), PollFlags::POLLIN),
                Listener::Unix(l) => PollFd::new(l.as_fd(), PollFlags::POLLIN),
            })
            .collect::<Vec<_>>();

        // The timeout bounds how long a stop waits for this thread.
        match poll(&mut fds, PollTimeout::from(100u16)) {
            Ok(0) | Err(nix::errno::Errno::EINTR) => continue,
            Ok(_) if shutdown.is_cancelled() => break,
            Ok(_) => {}
            Err(err) => {
                tracing::error!("cannot wait for connections: {err}");
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        }

        let ready = fds
            .iter()
            .map(|fd| fd.revents().is_some_and(|r| !r.is_empty()))
            .collect::<Vec<_>>();
        drop(fds);

        for ((listener, local), ready) in listeners.iter().zip(ready) {
            if !ready {
                continue;
            }

            // Drains the backlog: one wakeup may stand for many connections.
            loop {
                let accepted = match listener {
                    Listener::Tcp(l) | Listener::Tls(l) => l.accept().map(|(s, addr)| Stream::Tcp(s, addr)),
                    Listener::Unix(l) => l.accept().map(|(s, _)| Stream::Unix(s)),
                };

                match accepted {
                    Ok(stream) => dispatch(Accepted {
                        stream,
                        local: local.clone(),
                    }),
                    // Another process took it.
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        tracing::error!("cannot accept a connection: {err}");
                        // Out of file descriptors and the like: let the situation settle.
                        std::thread::sleep(Duration::from_millis(50));
                        break;
                    }
                }

                if shutdown.is_cancelled() {
                    break;
                }
            }
        }
    }
}

async fn serve(
    mut accepted: mpsc::UnboundedReceiver<Accepted>,
    app: App,
    options: Arc<ServerOptions>,
    shutdown: CancellationToken,
) {
    let tracker = TaskTracker::new();
    let builder = Rc::new(conn::builder(options.header_read_timeout));

    // Ends once the accept thread stopped: a connection accepted right before is still served.
    while let Some(Accepted { stream, local }) = accepted.recv().await {
        let (io, info) = match stream {
            Stream::Tcp(stream, peer) => {
                let Ok(stream) = stream
                    .set_nonblocking(true)
                    .and_then(|()| tokio::net::TcpStream::from_std(stream))
                else {
                    continue;
                };
                let _ = stream.set_nodelay(true);

                (
                    Io::Tcp(stream),
                    ConnInfo {
                        local: local.addr,
                        peer: Some(peer),
                        tls: local.tls,
                        forwarded: None,
                    },
                )
            }
            Stream::Unix(stream) => {
                let Ok(stream) = stream
                    .set_nonblocking(true)
                    .and_then(|()| tokio::net::UnixStream::from_std(stream))
                else {
                    continue;
                };

                (
                    Io::Unix(stream),
                    ConnInfo {
                        local: None,
                        peer: None,
                        tls: false,
                        forwarded: None,
                    },
                )
            }
        };

        let connection = conn_task(
            io,
            info,
            app.clone(),
            options.clone(),
            builder.clone(),
            shutdown.clone(),
        );
        tracker.spawn_local(connection);
    }

    tracker.close();
    tracker.wait().await;
}

enum Io {
    Tcp(tokio::net::TcpStream),
    Unix(tokio::net::UnixStream),
}

async fn conn_task(
    io: Io,
    info: ConnInfo,
    app: App,
    options: Arc<ServerOptions>,
    builder: Rc<conn::Builder>,
    shutdown: CancellationToken,
) {
    let shutdown_timeout = options.shutdown_timeout;
    match io {
        Io::Tcp(io) if info.tls => {
            let Some(tls) = options.tls.clone() else {
                return;
            };
            let accepted = tokio::time::timeout(
                options.header_read_timeout,
                tokio_rustls::TlsAcceptor::from(tls).accept(io),
            );
            let io = match accepted.await {
                Ok(Ok(io)) => io,
                Ok(Err(err)) => return tracing::debug!("TLS handshake failed: {err}"),
                Err(_) => return tracing::debug!("TLS handshake timed out"),
            };
            // The authority checked the certificate of its challenge: nothing else comes.
            if io.get_ref().1.alpn_protocol() == Some(crate::tls::ACME_TLS_ALPN) {
                return;
            }
            conn::serve(io, info, app, options, builder, shutdown, shutdown_timeout).await;
        }
        Io::Tcp(io) => conn::serve(io, info, app, options, builder, shutdown, shutdown_timeout).await,
        Io::Unix(io) => conn::serve(io, info, app, options, builder, shutdown, shutdown_timeout).await,
    }
}
