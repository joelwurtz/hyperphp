//! `process` mode, master side. The master serves HTTP with the same threads as `threads` mode.
//! The PHP requests wait in one queue, in the order they came. A request that finds a free worker
//! process runs on it right away, from the HTTP thread that got it. When a worker is done, the
//! task that drives it takes the next request of the queue and sends it at once, on the same
//! thread and the same socket: a busy server goes from one request to the next without waking
//! another thread. A worker only gets free when the queue is empty.
//!
//! The worker processes come from a [`Zygote`]. A worker is replaced when it exits, after
//! `--max-requests` requests, and after a `SIGHUP`, which also starts a new zygote, so that it
//! reads the php.ini again.

use std::{
    collections::VecDeque,
    io,
    os::{fd::AsFd, unix::net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use http::StatusCode;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use parking_lot::Mutex;
use tokio::{io::AsyncWriteExt, sync::mpsc};

use crate::{
    ipc,
    php::request::{Job, RequestBody, ResponseHead, ResponseStart, STREAM_CHANNEL_SIZE},
    zygote::Zygote,
};

/// A worker process.
struct Worker {
    /// Non blocking. Registered in the runtime of a thread while a task drives the worker.
    stream: UnixStream,
    generation: u64,
    served: u64,
    /// What came from the worker after the last frame read.
    read: BytesMut,
    /// The frames written to the worker, reused from one request to the next.
    write: Vec<u8>,
}

struct Queued {
    job: Job,
    deadline: Instant,
}

/// Either a request waits, or a worker does, never both.
#[derive(Default)]
struct State {
    idle: Vec<Worker>,
    queue: VecDeque<Queued>,
}

pub struct Pool {
    zygote: Mutex<Zygote>,
    /// Bumped on `SIGHUP`: the workers of an older generation are replaced.
    generation: AtomicU64,
    max_requests: u64,
    queue_timeout: Duration,
    state: Mutex<State>,
    /// Asks the spawner thread for a new worker.
    spawn: Mutex<Option<flume::Sender<()>>>,
    spawner: Mutex<Option<JoinHandle<()>>>,
    stopping: AtomicBool,
}

impl Pool {
    pub fn start(workers: usize, max_requests: u64, queue_timeout: Duration) -> io::Result<Arc<Self>> {
        let (spawn, spawn_requests) = flume::unbounded();

        let pool = Arc::new(Self {
            zygote: Mutex::new(Zygote::start()?),
            generation: AtomicU64::new(0),
            max_requests,
            queue_timeout,
            state: Mutex::new(State::default()),
            spawn: Mutex::new(Some(spawn)),
            spawner: Mutex::new(None),
            stopping: AtomicBool::new(false),
        });

        let spawner = {
            let pool = pool.clone();
            std::thread::Builder::new()
                .name("spawner".into())
                .spawn(move || pool.run_spawner(&spawn_requests))?
        };
        *pool.spawner.lock() = Some(spawner);

        for _ in 0..workers {
            pool.replace();
        }

        Ok(pool)
    }

    /// Starts the workers, off the HTTP threads: it waits for the zygote. A new worker serves the
    /// waiting requests from this thread, until it gets free.
    fn run_spawner(self: Arc<Self>, requests: &flume::Receiver<()>) {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(err) => {
                tracing::error!("cannot start the runtime of the spawner: {err}");
                return;
            }
        };

        runtime.block_on(async {
            while requests.recv_async().await.is_ok() {
                loop {
                    if self.stopping.load(Ordering::SeqCst) {
                        return;
                    }

                    let generation = self.generation.load(Ordering::SeqCst);
                    let pool = self.clone();
                    let stream = tokio::task::spawn_blocking(move || pool.zygote.lock().spawn_worker())
                        .await
                        .unwrap_or_else(|err| Err(io::Error::other(err)))
                        .and_then(|stream| stream.set_nonblocking(true).map(|()| stream));

                    match stream {
                        Ok(stream) => {
                            let worker = Worker {
                                stream,
                                generation,
                                served: 0,
                                read: BytesMut::new(),
                                write: Vec::new(),
                            };
                            if let Some(job) = self.free(worker) {
                                tokio::spawn(self.clone().drive(job.0, job.1));
                            }
                            break;
                        }
                        Err(err) => {
                            tracing::error!("cannot start a worker process: {err}");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                }
            }
        });
    }

    /// Starts a worker in place of one that is gone.
    fn replace(&self) {
        if let Some(spawn) = &*self.spawn.lock() {
            let _ = spawn.send(());
        }
    }

    fn is_current(&self, worker: &Worker) -> bool {
        worker.generation == self.generation.load(Ordering::SeqCst)
    }

    /// The next request for `worker`, or `None` once it waits in the free workers.
    fn free(&self, worker: Worker) -> Option<(Worker, Job)> {
        let mut state = self.state.lock();
        match next_job(&mut state.queue) {
            Some(job) => Some((worker, job)),
            None => {
                state.idle.push(worker);
                None
            }
        }
    }

    /// Runs `job` on a free worker, or queues it. Called on an HTTP thread.
    pub fn submit(self: &Arc<Self>, job: Job) {
        let worker = {
            let mut state = self.state.lock();
            match state.idle.pop() {
                Some(worker) => worker,
                None => {
                    state.queue.push_back(Queued {
                        job,
                        deadline: Instant::now() + self.queue_timeout,
                    });
                    return;
                }
            }
        };

        // A task of its own: a client that goes away does not stop it before the worker is done,
        // so that the worker stays in sync.
        tokio::task::spawn_local(self.clone().drive(worker, job));
    }

    /// Runs `job` on `worker`, then the requests of the queue, until it is empty.
    async fn drive(self: Arc<Self>, mut worker: Worker, mut job: Job) {
        // A free worker writes nothing: something to read is its end. Checked before it gets the
        // request, so that a dead worker does not cost a request.
        while !is_alive(&worker.stream) || !self.is_current(&worker) {
            if self.is_current(&worker) {
                tracing::warn!("a worker process exited, starting another one");
            }
            self.replace();

            let next = {
                let mut state = self.state.lock();
                match state.idle.pop() {
                    Some(next) => next,
                    None => {
                        state.queue.push_front(Queued {
                            job,
                            deadline: Instant::now() + self.queue_timeout,
                        });
                        return;
                    }
                }
            };
            worker = next;
        }

        let Worker {
            stream,
            generation,
            mut served,
            mut read,
            mut write,
        } = worker;

        let mut io = match tokio::net::UnixStream::from_std(stream) {
            Ok(io) => io,
            Err(err) => {
                tracing::error!("cannot use the socket of a worker process: {err}");
                self.replace();
                drop(job);
                return;
            }
        };

        loop {
            let result = relay_job(&mut io, &mut read, &mut write, job).await;
            served += 1;

            if let Err(err) = result {
                tracing::warn!("a worker process failed: {err}");
                self.replace();
                return;
            }
            if served == self.max_requests || generation != self.generation.load(Ordering::SeqCst) {
                self.replace();
                return;
            }

            let mut state = self.state.lock();
            match next_job(&mut state.queue) {
                Some(next) => job = next,
                None => {
                    match io.into_std() {
                        Ok(stream) => state.idle.push(Worker {
                            stream,
                            generation,
                            served,
                            read,
                            write,
                        }),
                        Err(err) => {
                            tracing::error!("cannot release the socket of a worker process: {err}");
                            self.replace();
                        }
                    }
                    return;
                }
            }
        }
    }

    /// Starts a new zygote, and replaces the workers as they get free.
    pub fn reload(&self) {
        tracing::info!("reloading the worker processes");
        match Zygote::start() {
            Ok(zygote) => {
                // The old zygote stops once its workers are gone.
                *self.zygote.lock() = zygote;
                self.generation.fetch_add(1, Ordering::SeqCst);
            }
            Err(err) => {
                tracing::error!("cannot start a new zygote: {err}");
                return;
            }
        }

        let idle = std::mem::take(&mut self.state.lock().idle);
        for worker in idle {
            drop(worker);
            self.replace();
        }
    }

    /// Stops the workers, then the zygote. The HTTP threads must have stopped.
    pub fn stop(&self, timeout: Duration) {
        self.stopping.store(true, Ordering::SeqCst);
        self.spawn.lock().take();
        if let Some(spawner) = self.spawner.lock().take() {
            let _ = spawner.join();
        }
        // Each worker stops once its socket is closed.
        drop(std::mem::take(&mut *self.state.lock()));
        self.zygote.lock().stop(timeout);
    }
}

/// The next request that did not wait too long. The others get a 503.
fn next_job(queue: &mut VecDeque<Queued>) -> Option<Job> {
    let now = Instant::now();
    while let Some(queued) = queue.pop_front() {
        if queued.deadline > now {
            return Some(queued.job);
        }
        tracing::warn!("no PHP worker free in time");
        let _ = queued.job.respond.send(ResponseStart::Full {
            head: ResponseHead::status(StatusCode::SERVICE_UNAVAILABLE),
            body: Bytes::new(),
        });
    }
    None
}

fn is_alive(stream: &UnixStream) -> bool {
    let mut fds = [PollFd::new(stream.as_fd(), PollFlags::POLLIN)];
    matches!(poll(&mut fds, PollTimeout::ZERO), Ok(0))
}

async fn relay_job(
    io: &mut tokio::net::UnixStream,
    read: &mut BytesMut,
    write: &mut Vec<u8>,
    job: Job,
) -> io::Result<()> {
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

    ipc::frame_request(write, &info, &server_vars, &buffered, rest.is_some());
    io.write_all(write).await?;

    let mut respond = Some(respond);
    let mut stream: Option<mpsc::Sender<Bytes>> = None;

    loop {
        let (tag, payload) = ipc::read_frame(io, read).await?;

        match tag {
            ipc::READ_BODY => {
                let mut chunk = Bytes::new();
                while let Some(body) = rest.as_mut() {
                    match body.recv().await {
                        Some(next) if next.is_empty() => {}
                        Some(next) => {
                            chunk = next;
                            break;
                        }
                        None => rest = None,
                    }
                }
                ipc::frame(write, ipc::BODY, &chunk);
                io.write_all(write).await?;
            }
            ipc::FULL => {
                let (head, offset) = ipc::decode_head(&payload)?;
                if let Some(respond) = respond.take() {
                    let _ = respond.send(ResponseStart::Full {
                        head,
                        body: payload.slice(offset..),
                    });
                }
                return Ok(());
            }
            ipc::START => {
                let (head, offset) = ipc::decode_head(&payload)?;
                let (sender, receiver) = mpsc::channel(STREAM_CHANNEL_SIZE);
                if let Some(respond) = respond.take()
                    && respond
                        .send(ResponseStart::Stream {
                            head,
                            first: payload.slice(offset..),
                            rest: receiver,
                        })
                        .is_ok()
                {
                    stream = Some(sender);
                }
            }
            ipc::CHUNK => {
                // A client that went away: the rest of the response is read and dropped, so that
                // the worker can serve the next request.
                if let Some(sender) = &stream
                    && sender.send(payload).await.is_err()
                {
                    stream = None;
                }
            }
            ipc::END => return Ok(()),
            tag => return Err(io::Error::other(format!("unexpected frame {tag}"))),
        }
    }
}
