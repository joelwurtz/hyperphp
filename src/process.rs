//! `process` mode, master side. The master serves HTTP with the same threads and the same queue
//! as `threads` mode: a request goes to the first free worker, whatever its connection. Each
//! worker process has a proxy thread that takes the requests from the queue and relays them over
//! the socket of the worker.
//!
//! The worker processes come from a [`Zygote`]. A proxy replaces its worker when it exits, after
//! `--max-requests` requests, and after a `SIGHUP`, which also starts a new zygote, so that it
//! reads the php.ini again.

use std::{
    io,
    os::{fd::AsFd, unix::net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use bytes::Bytes;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::{
    instance::Backend,
    ipc::{self, Conn},
    php::request::{Job, RequestBody, ResponseStart, STREAM_CHANNEL_SIZE},
    zygote::Zygote,
};

pub struct Pool {
    zygote: Mutex<Zygote>,
    /// Bumped on `SIGHUP`: the workers of an older generation are replaced.
    generation: AtomicU64,
    max_requests: u64,
}

impl Pool {
    pub fn start(max_requests: u64) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            zygote: Mutex::new(Zygote::start()?),
            generation: AtomicU64::new(0),
            max_requests,
        }))
    }

    pub fn backend(self: &Arc<Self>, workers: usize) -> Backend {
        let start = {
            let pool = self.clone();
            move |queue: flume::Receiver<Job>| {
                (0..workers)
                    .map(|id| {
                        let pool = pool.clone();
                        let queue = queue.clone();
                        std::thread::Builder::new()
                            .name(format!("proxy-{id}"))
                            .spawn(move || pool.proxy(&queue))
                    })
                    .collect::<io::Result<Vec<JoinHandle<()>>>>()
            }
        };

        let reload = {
            let pool = self.clone();
            move || {
                tracing::info!("reloading the worker processes");
                match Zygote::start() {
                    Ok(zygote) => {
                        // The old zygote stops once its workers are replaced.
                        *pool.zygote.lock() = zygote;
                        pool.generation.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(err) => tracing::error!("cannot start a new zygote: {err}"),
                }
            }
        };

        Backend {
            start: Box::new(start),
            reload: Box::new(reload),
        }
    }

    /// Stops the zygote once the workers stopped.
    pub fn stop(&self, timeout: Duration) {
        self.zygote.lock().stop(timeout);
    }

    fn spawn_worker(&self) -> io::Result<Conn> {
        self.zygote.lock().spawn_worker().and_then(Conn::new)
    }

    /// A new worker, retrying until the zygote gives one. `None` once the queue closed.
    fn worker(&self, queue: &flume::Receiver<Job>) -> Option<(Conn, u64)> {
        loop {
            if queue.is_disconnected() {
                return None;
            }

            let generation = self.generation.load(Ordering::SeqCst);
            match self.spawn_worker() {
                Ok(conn) => return Some((conn, generation)),
                Err(err) => {
                    tracing::error!("cannot start a worker process: {err}");
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }
    }

    /// Relays the requests of the queue to a worker process, replaced when needed, until the queue
    /// closes. Dropping the socket of a worker ends it: it stops once it reads the end of it.
    fn proxy(&self, queue: &flume::Receiver<Job>) {
        let mut worker = None;
        let mut served = 0;

        loop {
            if worker.is_none() {
                worker = self.worker(queue);
                served = 0;
            }
            let Some((conn, generation)) = &mut worker else {
                return;
            };
            let job = queue.recv_timeout(Duration::from_secs(1));
            // After the wait: a `SIGHUP` may have come meanwhile.
            let outdated = *generation != self.generation.load(Ordering::SeqCst);

            let job = match job {
                Ok(job) => job,
                Err(flume::RecvTimeoutError::Timeout) => {
                    if outdated {
                        worker = None;
                    }
                    continue;
                }
                Err(flume::RecvTimeoutError::Disconnected) => return,
            };

            // A worker that died between two requests, or of an older generation, is replaced
            // before it gets the request.
            if outdated || !is_alive(conn.stream()) {
                if !outdated {
                    tracing::warn!("a worker process exited, starting another one");
                }
                match self.worker(queue) {
                    Some(new) => {
                        worker = Some(new);
                        served = 0;
                    }
                    None => return,
                }
            }
            let Some((conn, _)) = &mut worker else {
                return;
            };

            if let Err(err) = relay(conn, job) {
                tracing::warn!("a worker process failed: {err}");
                worker = None;
                continue;
            }

            served += 1;
            if served == self.max_requests {
                worker = None;
            }
        }
    }
}

/// A worker writes nothing between two requests: something to read is its end.
fn is_alive(stream: &UnixStream) -> bool {
    let mut fds = [PollFd::new(stream.as_fd(), PollFlags::POLLIN)];
    matches!(poll(&mut fds, PollTimeout::ZERO), Ok(0))
}

/// Sends `job` to the worker, serves its body and relays its response.
fn relay(conn: &mut Conn, job: Job) -> io::Result<()> {
    let Job {
        info,
        server_vars,
        body,
        respond,
    } = job;

    let (buffered, mut rest) = match body {
        RequestBody::Empty => (Bytes::new(), None),
        RequestBody::Buffered(buffered) => (buffered, None),
        RequestBody::Streaming { buffered, rest } => (buffered, Some(rest)),
        RequestBody::Remote { .. } => unreachable!("a remote body is only read in a worker process"),
    };

    conn.send(
        ipc::REQUEST,
        &[&ipc::encode_request(&info, &server_vars, &buffered, rest.is_some())],
    )?;

    let mut respond = Some(respond);
    let mut stream: Option<mpsc::Sender<Bytes>> = None;

    loop {
        let (tag, payload) = conn.recv()?;

        match tag {
            ipc::READ_BODY => {
                let chunk = loop {
                    match rest.as_mut().and_then(mpsc::Receiver::blocking_recv) {
                        Some(chunk) if chunk.is_empty() => {}
                        Some(chunk) => break chunk,
                        None => {
                            rest = None;
                            break Bytes::new();
                        }
                    }
                };
                conn.send(ipc::BODY, &[&chunk])?;
            }
            ipc::FULL => {
                let (head, body) = ipc::decode_head(&payload)?;
                if let Some(respond) = respond.take() {
                    let _ = respond.send(ResponseStart::Full {
                        head,
                        body: Bytes::copy_from_slice(body),
                    });
                }
                return Ok(());
            }
            ipc::START => {
                let (head, first) = ipc::decode_head(&payload)?;
                let (sender, rest) = mpsc::channel(STREAM_CHANNEL_SIZE);
                if let Some(respond) = respond.take()
                    && respond
                        .send(ResponseStart::Stream {
                            head,
                            first: Bytes::copy_from_slice(first),
                            rest,
                        })
                        .is_ok()
                {
                    stream = Some(sender);
                }
            }
            ipc::CHUNK => {
                // A client that went away: the rest of the response is dropped.
                if let Some(sender) = &stream
                    && sender.blocking_send(Bytes::from(payload)).is_err()
                {
                    stream = None;
                }
            }
            ipc::END => return Ok(()),
            tag => return Err(io::Error::other(format!("unexpected frame {tag}"))),
        }
    }
}
