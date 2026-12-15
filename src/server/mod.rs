//! The HTTP server. Accept threads take the connections and hand them in turn to the HTTP threads.
//! Each HTTP thread runs a single threaded runtime that serves its connections, and hands the PHP
//! requests to the PHP workers through one shared queue: a request goes to the first free worker,
//! whatever connection it came from.

mod conn;
pub mod gate;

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

use self::gate::{Gate, Permit};
use crate::{
    http::{App, ConnInfo},
    listener::{Listener, LocalInfo},
};

pub struct ServerOptions {
    pub io_threads: usize,
    pub header_read_timeout: Duration,
    pub shutdown_timeout: Duration,
}

enum Stream {
    Tcp(std::net::TcpStream, SocketAddr),
    Unix(std::os::unix::net::UnixStream),
}

struct Accepted {
    stream: Stream,
    local: Arc<LocalInfo>,
    /// Taken when the connection is accepted, so the process accepts no other connection before
    /// the first request of this one ran.
    permit: Option<Permit>,
}

/// A running server.
pub struct Server {
    threads: Vec<JoinHandle<()>>,
}

impl Server {
    /// Starts serving `listeners` until `shutdown` is cancelled.
    ///
    /// With a `gate`, connections are only accepted while a PHP worker is free.
    pub fn start(
        listeners: &[Listener],
        options: ServerOptions,
        app: Arc<App>,
        shutdown: CancellationToken,
        gate: Option<Arc<Gate>>,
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

                local.block_on(&runtime, serve(receiver, app, &options, shutdown));
            })?);
        }

        let listeners = listeners
            .iter()
            .map(|l| Ok((l.try_clone()?, Arc::new(l.local_info()))))
            .collect::<io::Result<Vec<_>>>()?;

        threads.push(
            std::thread::Builder::new()
                .name("accept".into())
                .spawn(move || accept(&listeners, &workers, &shutdown, gate.as_ref()))?,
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
    gate: Option<&Arc<Gate>>,
) {
    let next = AtomicUsize::new(0);
    let dispatch = |accepted| {
        let worker = next.fetch_add(1, Ordering::Relaxed) % workers.len();
        let _ = workers[worker].send(accepted);
    };

    while !shutdown.is_cancelled() {
        if let Some(gate) = gate
            && (!gate.wait_free(Duration::from_millis(100)) || shutdown.is_cancelled())
        {
            continue;
        }

        let mut fds = listeners
            .iter()
            .map(|(l, _)| match l {
                Listener::Tcp(l) => PollFd::new(l.as_fd(), PollFlags::POLLIN),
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

            // Drains the backlog, unless the workers are busy: other processes take the rest.
            loop {
                let accepted = match listener {
                    Listener::Tcp(l) => l.accept().map(|(s, addr)| Stream::Tcp(s, addr)),
                    Listener::Unix(l) => l.accept().map(|(s, _)| Stream::Unix(s)),
                };

                match accepted {
                    Ok(stream) => dispatch(Accepted {
                        stream,
                        local: local.clone(),
                        permit: gate.map(Gate::enter),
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

                if shutdown.is_cancelled() || gate.is_some_and(|gate| !gate.wait_free(Duration::ZERO)) {
                    break;
                }
            }
        }
    }
}

async fn serve(
    mut accepted: mpsc::UnboundedReceiver<Accepted>,
    app: Arc<App>,
    options: &ServerOptions,
    shutdown: CancellationToken,
) {
    let tracker = TaskTracker::new();
    let builder = Rc::new(conn::builder(options.header_read_timeout));

    // Ends once the accept thread stopped: a connection accepted right before is still served.
    while let Some(Accepted { stream, local, permit }) = accepted.recv().await {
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
                        tls: false,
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
                    },
                )
            }
        };

        let connection = conn_task(
            io,
            info,
            permit,
            app.clone(),
            builder.clone(),
            shutdown.clone(),
            options.shutdown_timeout,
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
    permit: Option<Permit>,
    app: Arc<App>,
    builder: Rc<conn::Builder>,
    shutdown: CancellationToken,
    shutdown_timeout: Duration,
) {
    match io {
        Io::Tcp(io) => conn::serve(io, info, permit, app, builder, shutdown, shutdown_timeout).await,
        Io::Unix(io) => conn::serve(io, info, permit, app, builder, shutdown, shutdown_timeout).await,
    }
}
