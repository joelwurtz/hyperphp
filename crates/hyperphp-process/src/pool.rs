//! The master side of the worker processes, forked by a [`Zygote`]. The requests come from any
//! thread, the pool hands them to its IO threads, which queue them and relay the responses.
//!
//! The workers take the requests from one queue they share, in order: a free worker takes the next
//! request itself, and no request waits behind a busy worker.
//!
//! - The queue is a ring of request slots in shared memory, which every worker reads, and a pipe
//!   that counts its entries: the master writes one byte per request, a free worker reads one byte,
//!   then takes the oldest entry. The kernel wakes one waiting worker per byte.
//! - The request goes in the shared memory of its slot, or over a socket when it is too large.
//! - Each worker has a socket pair with each IO thread: the worker sends the response of a request
//!   to the thread that waits for it, and asks it for the rest of the body. The thread sees the
//!   worker exit when the socket closes.
//! - A table in shared memory has the state of each request (queued, taken by a worker, given up by
//!   its client): a request that timed out in the queue, or whose client went away, is withdrawn
//!   and never runs.

use std::{
    cell::{Cell, RefCell},
    io,
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use http::StatusCode;
use hyperphp_sapi::{
    Context, EngineConfig,
    request::{
        BodyChunk, BodyIncomplete, Job, Link, RequestBody, ResponseHead, ResponseStart, ResponseWriter,
        STREAM_CHANNEL_SIZE, SharedLink, respond_status,
    },
    worker::{Autoscale, JobSource, PoolStats, WorkerOptions},
};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use parking_lot::{Mutex, RwLock};
use tokio::{io::AsyncWriteExt, sync::mpsc};

use crate::{
    ipc::{self, Conn, ZygoteConfig},
    shm::{CLAIMED, FREE, QUEUED, STATE, Shm, Slots, generation_of, set_nonblocking, word, worker_of},
    zygote::{self, Zygote},
};

/// Requests in flight on one IO thread, waiting or running.
const SLOTS_PER_THREAD: usize = 512;
/// The shared memory of a slot: the length of the request, then the request.
const SLOT_SIZE: usize = 16 * 1024;
/// Body bytes that go with the request, the worker asks for the rest.
const INLINE_BODY: usize = 8 * 1024;
/// Entries of the ring, a power of two. More than the slots: an entry withdrawn by the master
/// stays until a worker skips it. The pipe holds one byte per entry (16 KiB at least).
const RING_SIZE: usize = 16 * 1024;
/// An entry of the ring that stops the worker that takes it.
const STOP: u64 = u64::MAX;
/// The length of a request too large for the shared memory: the worker asks for it.
const LARGE: u32 = u32::MAX;

/// Worker to master: the request, too large for the shared memory.
const FETCH: u8 = 20;

/// A bounded queue for many producers and many consumers, in shared memory (Dmitry Vyukov's).
/// Each cell has a sequence: equal to its position when free, to its position + 1 once written.
struct Ring {
    shm: Shm,
    mask: u64,
}

const RING_HEADER: usize = 128;

impl Ring {
    fn create() -> io::Result<Self> {
        let ring = Self::new(Shm::create(RING_HEADER + RING_SIZE * 16)?)?;
        for position in 0..RING_SIZE as u64 {
            ring.sequence(position).store(position, Ordering::Relaxed);
        }
        Ok(ring)
    }

    fn new(shm: Shm) -> io::Result<Self> {
        let cells = shm.len().saturating_sub(RING_HEADER) / 16;
        if !cells.is_power_of_two() {
            return Err(io::Error::other("invalid ring"));
        }
        Ok(Self {
            shm,
            mask: cells as u64 - 1,
        })
    }

    fn atomic(&self, offset: usize) -> &AtomicU64 {
        self.shm.atomic(offset).expect("in the ring")
    }

    fn tail(&self) -> &AtomicU64 {
        self.atomic(0)
    }

    /// On its own cache line.
    fn head(&self) -> &AtomicU64 {
        self.atomic(64)
    }

    /// The workers of this generation: the master adds some while requests wait, an idle worker
    /// takes itself off before it exits, down to the minimum. The master starts workers up to it.
    fn workers(&self) -> &AtomicU64 {
        self.atomic(32)
    }

    fn sequence(&self, position: u64) -> &AtomicU64 {
        self.atomic(RING_HEADER + (position & self.mask) as usize * 16)
    }

    fn value(&self, position: u64) -> &AtomicU64 {
        self.atomic(RING_HEADER + (position & self.mask) as usize * 16 + 8)
    }

    /// `false` when full.
    fn push(&self, value: u64) -> bool {
        let mut position = self.tail().load(Ordering::Relaxed);
        loop {
            let sequence = self.sequence(position).load(Ordering::Acquire);
            match (sequence as i64).wrapping_sub(position as i64) {
                0 => match self.tail().compare_exchange_weak(
                    position,
                    position + 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        self.value(position).store(value, Ordering::Relaxed);
                        self.sequence(position).store(position + 1, Ordering::Release);
                        return true;
                    }
                    Err(actual) => position = actual,
                },
                diff if diff < 0 => return false,
                _ => position = self.tail().load(Ordering::Relaxed),
            }
        }
    }

    /// `None` when empty, or when the producer of the oldest entry did not finish writing it.
    fn pop(&self) -> Option<u64> {
        let mut position = self.head().load(Ordering::Relaxed);
        loop {
            let sequence = self.sequence(position).load(Ordering::Acquire);
            match (sequence as i64).wrapping_sub(position as i64 + 1) {
                0 => match self.head().compare_exchange_weak(
                    position,
                    position + 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        let value = self.value(position).load(Ordering::Relaxed);
                        self.sequence(position)
                            .store(position + self.mask + 1, Ordering::Release);
                        return Some(value);
                    }
                    Err(actual) => position = actual,
                },
                diff if diff < 0 => return None,
                _ => position = self.head().load(Ordering::Relaxed),
            }
        }
    }
}

/// The queue the workers of a generation read.
struct Queue {
    generation: u64,
    ring: Ring,
    /// The master writes one byte per entry.
    tokens: OwnedFd,
    /// Given to the workers.
    take: OwnedFd,
}

impl Queue {
    fn new(generation: u64, workers: usize) -> io::Result<Self> {
        let (take, tokens) = pipe()?;
        set_nonblocking(&tokens)?;
        let ring = Ring::create()?;
        ring.workers().store(workers as u64, Ordering::Relaxed);
        Ok(Self {
            generation,
            ring,
            tokens,
            take,
        })
    }

    fn push(&self, value: u64) -> io::Result<()> {
        if !self.ring.push(value) {
            return Err(io::Error::other("the queue is full"));
        }
        loop {
            // SAFETY: writes one byte from a valid buffer.
            match unsafe { libc::write(self.tokens.as_raw_fd(), [0u8].as_ptr().cast(), 1) } {
                1 => return Ok(()),
                _ => {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
            }
        }
    }
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors.
    #[cfg(target_os = "linux")]
    let result = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    // SAFETY: as above.
    #[cfg(not(target_os = "linux"))]
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe` returned these descriptors, open.
    let fds = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    #[cfg(not(target_os = "linux"))]
    for fd in [&fds.0, &fds.1] {
        // SAFETY: a valid descriptor.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(fds)
}

fn entry(slot: usize, generation: u32) -> u64 {
    ((slot as u64) << 32) | u64::from(generation)
}

/// The sockets of the new workers for an IO thread, with the id of the worker.
type NewSockets = mpsc::UnboundedReceiver<(u32, OwnedFd)>;

/// How the worker processes start, and what they run.
#[derive(Debug, Clone)]
pub struct ProcessPoolConfig {
    /// Worker processes.
    pub workers: usize,
    /// Threads of the pool that relay the requests and the responses of the workers.
    pub io_threads: usize,
    /// Threads of the program that call [`ProcessPool::attach_current_thread`]: they queue their
    /// requests and relay the responses themselves, without a hop to an IO thread.
    pub attached_threads: usize,
    /// How PHP starts, in the zygote.
    pub engine: EngineConfig,
    /// What the workers run.
    pub options: WorkerOptions,
    /// Requests a worker serves before it is replaced (0: never).
    pub max_requests: u64,
    /// Between `min` and `max` workers instead of `workers`: more while requests wait, fewer once
    /// some wait for requests longer than `idle`.
    pub autoscale: Option<Autoscale>,
    /// Each worker process exports its logs with OTLP (`otel` feature, [`otel::log_layer`](crate::otel::log_layer)).
    pub export_logs: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ProcessPoolError {
    #[error(
        "the binary does not call `run_zygote_if_needed()` at the start of `main`: it cannot start the zygote process"
    )]
    NoZygoteHook,
    #[error("cannot start the worker processes: {0}")]
    Io(#[from] io::Error),
}

/// Worker processes forked from a zygote, which take the requests from one shared queue.
pub struct ProcessPool {
    /// IO threads of the pool, then the attached threads: each has its slots, and a socket with
    /// each worker.
    lanes: usize,
    /// The requests and the new sockets of the attached threads, until they attach.
    attachable: Mutex<Vec<(usize, mpsc::UnboundedReceiver<Job>, NewSockets)>>,
    slots: Slots,
    autoscale: Option<Autoscale>,
    /// The requests, `SLOT_SIZE` bytes per slot.
    requests: Shm,
    queue: RwLock<Arc<Queue>>,
    /// The requests for the IO threads, then for the attached threads once they attached. `None`
    /// once the pool stops.
    jobs: RwLock<Option<Jobs>>,
    next_thread: AtomicUsize,
    /// The sockets of the new workers, one channel per IO thread.
    sockets: Vec<mpsc::UnboundedSender<(u32, OwnedFd)>>,
    next_worker: AtomicU32,
    zygote: ZygoteConfig,
    wake: OwnedFd,
    reload: AtomicBool,
    stopping: AtomicBool,
    /// Workers that asked for a request: they started, and their worker script booted.
    ready: AtomicUsize,
    stop_timeout: Mutex<Duration>,
    monitor: Mutex<Option<JoinHandle<()>>>,
    threads: Mutex<Vec<(JoinHandle<()>, tokio::sync::oneshot::Sender<()>)>>,
}

/// The ways to the threads that queue the requests.
struct Jobs {
    io_threads: Vec<mpsc::UnboundedSender<Job>>,
    attached: Vec<mpsc::UnboundedSender<Job>>,
    /// The ones of the attached threads, until they attach.
    unattached: Vec<Option<mpsc::UnboundedSender<Job>>>,
}

thread_local! {
    /// The pool this thread attached to (its address), and its state.
    static ATTACHED: RefCell<Option<(usize, Rc<IoThread>)>> = const { RefCell::new(None) };
}

impl ProcessPool {
    /// Starts the zygote, the worker processes and the IO threads. The binary must call
    /// [`run_zygote_if_needed`](crate::run_zygote_if_needed) at the start of `main`.
    pub fn start(config: ProcessPoolConfig) -> Result<Arc<Self>, ProcessPoolError> {
        if !zygote::checked() {
            return Err(ProcessPoolError::NoZygoteHook);
        }

        let io_threads = if config.attached_threads == 0 {
            config.io_threads.max(1)
        } else {
            config.io_threads
        };
        let lanes = io_threads + config.attached_threads;
        let slots = lanes * SLOTS_PER_THREAD;
        let (sockets, mut receivers): (Vec<_>, Vec<_>) = (0..lanes).map(|_| mpsc::unbounded_channel()).unzip();
        let (mut jobs, mut job_receivers): (Vec<_>, Vec<_>) = (0..lanes).map(|_| mpsc::unbounded_channel()).unzip();
        let attachable = job_receivers
            .split_off(io_threads)
            .into_iter()
            .zip(receivers.split_off(io_threads))
            .enumerate()
            .map(|(i, (jobs, sockets))| (io_threads + i, jobs, sockets))
            .rev()
            .collect();
        let unattached = jobs.split_off(io_threads).into_iter().map(Some).collect();
        let (wake_read, wake) = pipe()?;
        set_nonblocking(&wake_read)?;
        set_nonblocking(&wake)?;

        let pool = Arc::new(Self {
            lanes,
            attachable: Mutex::new(attachable),
            slots: Slots::create(slots)?,
            autoscale: config.autoscale,
            requests: Shm::create(slots * SLOT_SIZE)?,
            queue: RwLock::new(Arc::new(Queue::new(
                0,
                config.autoscale.map_or(config.workers, |scale| scale.min).max(1),
            )?)),
            jobs: RwLock::new(Some(Jobs {
                io_threads: jobs,
                attached: Vec::new(),
                unattached,
            })),
            next_thread: AtomicUsize::new(0),
            sockets,
            next_worker: AtomicU32::new(0),
            zygote: ZygoteConfig {
                engine: config.engine,
                options: config.options,
                max_requests: config.max_requests,
                export_logs: config.export_logs,
                autoscale: config.autoscale,
            },
            wake,
            reload: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            ready: AtomicUsize::new(0),
            stop_timeout: Mutex::new(Duration::ZERO),
            monitor: Mutex::new(None),
            threads: Mutex::new(Vec::new()),
        });

        for (index, (jobs, sockets)) in job_receivers.into_iter().zip(receivers).enumerate() {
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let thread = {
                let pool = pool.clone();
                std::thread::Builder::new()
                    .name(format!("php-io-{index}"))
                    .spawn(move || IoThread::run(pool, index, jobs, sockets, stopped))?
            };
            pool.threads.lock().push((thread, stop));
        }

        let zygote = Zygote::start(&pool.zygote)?;
        let monitor = {
            let pool = pool.clone();
            std::thread::Builder::new()
                .name("php-monitor".into())
                .spawn(move || pool.run_monitor(zygote, &wake_read))?
        };
        *pool.monitor.lock() = Some(monitor);

        Ok(pool)
    }

    /// Makes this thread queue its requests and relay their responses itself, from its tokio
    /// `LocalSet`: a request skips the hop to an IO thread. Call it once per thread, from a task of
    /// a `LocalSet` that runs as long as the thread serves requests. `false` when every place for
    /// an attached thread (`attached_threads`) is taken.
    pub fn attach_current_thread(self: &Arc<Self>) -> bool {
        let id = Arc::as_ptr(self) as usize;
        if ATTACHED.with(|a| a.borrow().as_ref().is_some_and(|(pool, _)| *pool == id)) {
            return true;
        }
        let Some((index, jobs, sockets)) = self.attachable.lock().pop() else {
            return false;
        };

        let thread = IoThread::start(self.clone(), index, jobs, sockets);
        ATTACHED.with(|a| *a.borrow_mut() = Some((id, thread)));

        if let Some(all) = self.jobs.write().as_mut()
            && let Some(sender) = all
                .unattached
                .get_mut(index - all.io_threads.len())
                .and_then(Option::take)
        {
            all.attached.push(sender);
        }
        true
    }

    /// The requests a worker runs, and the ones that wait for a worker in the shared queue.
    pub fn stats(&self) -> PoolStats {
        let (queued, busy) = self.slots.states();
        PoolStats {
            workers: self.queue.read().ring.workers().load(Ordering::Relaxed) as usize,
            busy,
            queued,
            ready: self.ready.load(Ordering::Relaxed),
        }
    }

    /// Queues `job`, from any thread. The response comes through `job.respond`.
    pub fn submit(&self, job: Job) {
        let id = std::ptr::from_ref(self) as usize;
        let attached = ATTACHED.with(|a| {
            a.borrow()
                .as_ref()
                .filter(|(pool, _)| *pool == id)
                .map(|(_, thread)| thread.clone())
        });
        if let Some(thread) = attached {
            if self.jobs.read().is_none() {
                respond_status(&job.respond, StatusCode::SERVICE_UNAVAILABLE);
                return;
            }
            thread.submit(job);
            return;
        }

        let jobs = self.jobs.read();
        let Some(jobs) = jobs.as_ref() else {
            respond_status(&job.respond, StatusCode::SERVICE_UNAVAILABLE);
            return;
        };
        let senders = if jobs.io_threads.is_empty() {
            &jobs.attached
        } else {
            &jobs.io_threads
        };
        if senders.is_empty() {
            respond_status(&job.respond, StatusCode::SERVICE_UNAVAILABLE);
            return;
        }
        let thread = self.next_thread.fetch_add(1, Ordering::Relaxed) % senders.len();
        if let Err(mpsc::error::SendError(job)) = senders[thread].send(job) {
            respond_status(&job.respond, StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    /// Replaces the worker processes, and their zygote, once their requests are done: they load
    /// the PHP code again.
    pub fn reload(&self) {
        self.reload.store(true, Ordering::SeqCst);
        self.wake();
    }

    /// Takes no more requests, stops the workers once the queued requests are done, then the
    /// zygote and the IO threads. Waits at most `timeout` for the workers.
    pub fn stop(&self, timeout: Duration) {
        drop(self.jobs.write().take());
        *self.stop_timeout.lock() = timeout;
        self.stopping.store(true, Ordering::SeqCst);
        self.wake();
        if let Some(monitor) = self.monitor.lock().take() {
            let _ = monitor.join();
        }
        for (thread, stop) in std::mem::take(&mut *self.threads.lock()) {
            let _ = stop.send(());
            let _ = thread.join();
        }
    }

    fn wake(&self) {
        // SAFETY: writes one byte from a valid buffer. A full pipe already wakes the monitor.
        unsafe { libc::write(self.wake.as_raw_fd(), [0u8].as_ptr().cast(), 1) };
    }

    /// Starts the workers and replaces them as they exit, on its own thread.
    fn run_monitor(self: Arc<Self>, mut zygote: Zygote, wake: &OwnedFd) {
        struct Live {
            generation: u64,
            /// The worker writes a byte when it asks for its first request. Closed by the kernel
            /// when the worker exits.
            control: UnixStream,
            ready: bool,
        }

        let mut live: Vec<Live> = Vec::new();

        loop {
            let queue = self.queue.read().clone();
            let mut failing = false;
            if !self.stopping.load(Ordering::SeqCst) {
                let running = live.iter().filter(|w| w.generation == queue.generation).count();
                if let Some(scale) = self.autoscale {
                    self.scale_up(&queue, running, scale);
                }
                let target = queue.ring.workers().load(Ordering::Relaxed) as usize;
                for _ in running..target {
                    match self.spawn(&mut zygote, &queue) {
                        Ok(control) => live.push(Live {
                            generation: queue.generation,
                            control,
                            ready: false,
                        }),
                        Err(err) => {
                            tracing::error!("cannot start a worker process: {err}");
                            failing = true;
                            break;
                        }
                    }
                }
            }

            let mut fds = Vec::with_capacity(live.len() + 1);
            fds.push(PollFd::new(wake.as_fd(), PollFlags::POLLIN));
            fds.extend(live.iter().map(|w| PollFd::new(w.control.as_fd(), PollFlags::POLLIN)));
            // While it scales, it checks the queue often.
            let timeout = match (failing, self.autoscale) {
                (true, _) => 1000u16,
                (false, Some(_)) => 20,
                (false, None) => 5000,
            };
            if poll(&mut fds, PollTimeout::from(timeout)).is_err() {
                continue;
            }

            let woken = fds
                .iter()
                .map(|fd| fd.revents().is_some_and(|r| !r.is_empty()))
                .collect::<Vec<_>>();
            drop(fds);

            let mut index = 0;
            live.retain_mut(|worker| {
                index += 1;
                if !woken[index] {
                    return true;
                }
                let mut byte = [0; 1];
                match io::Read::read(&mut worker.control, &mut byte) {
                    Ok(1..) if !worker.ready => {
                        worker.ready = true;
                        self.ready.fetch_add(1, Ordering::Relaxed);
                        true
                    }
                    Ok(1..) => true,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => true,
                    // Exited.
                    _ => {
                        if worker.ready {
                            self.ready.fetch_sub(1, Ordering::Relaxed);
                        }
                        false
                    }
                }
            });

            if !woken[0] {
                continue;
            }
            let mut bytes = [0; 64];
            // SAFETY: reads into a valid buffer.
            while unsafe { libc::read(wake.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) } > 0 {}

            if self.stopping.load(Ordering::SeqCst) {
                for _ in &live {
                    let _ = queue.push(STOP);
                }
                drop(live);
                zygote.stop(*self.stop_timeout.lock());
                return;
            }

            if self.reload.swap(false, Ordering::SeqCst) {
                tracing::info!("reloading the worker processes");
                let workers = queue.ring.workers().load(Ordering::Relaxed) as usize;
                match (Zygote::start(&self.zygote), Queue::new(queue.generation + 1, workers)) {
                    (Ok(new_zygote), Ok(new_queue)) => {
                        // The IO threads push under the read lock: nothing goes in the old queue
                        // after its stops.
                        let old = std::mem::replace(&mut *self.queue.write(), Arc::new(new_queue));
                        for _ in live.iter().filter(|w| w.generation == old.generation) {
                            let _ = old.push(STOP);
                        }
                        // The old zygote stops once its workers are gone.
                        zygote = new_zygote;
                    }
                    (Err(err), _) | (_, Err(err)) => tracing::error!("cannot reload the worker processes: {err}"),
                }
            }
        }
    }

    /// Adds workers while requests wait and every worker is busy: as many as run, at most, up to the
    /// maximum.
    fn scale_up(&self, queue: &Queue, running: usize, scale: Autoscale) {
        let (queued, busy) = self.slots.states();
        let workers = queue.ring.workers().load(Ordering::Relaxed) as usize;
        if queued == 0 || busy < running || running < workers || workers >= scale.max {
            return;
        }
        let more = queued.min(running.max(1)).min(scale.max - workers);
        queue.ring.workers().fetch_add(more as u64, Ordering::Relaxed);
        tracing::debug!("{} worker processes: requests wait", workers + more);
    }

    /// Starts a worker on `queue`, returns its control socket.
    fn spawn(&self, zygote: &mut Zygote, queue: &Queue) -> io::Result<UnixStream> {
        let id = self.next_worker.fetch_add(1, Ordering::Relaxed) & 0xff_ffff;
        let (control, worker_control) = UnixStream::pair()?;
        let pairs = (0..self.lanes)
            .map(|_| UnixStream::pair())
            .collect::<io::Result<Vec<_>>>()?;

        let mut fds = vec![
            self.slots.fd().as_raw_fd(),
            self.requests.fd().as_raw_fd(),
            queue.ring.shm.fd().as_raw_fd(),
            queue.take.as_raw_fd(),
            worker_control.as_raw_fd(),
        ];
        fds.extend(pairs.iter().map(|(_, theirs)| theirs.as_raw_fd()));
        zygote.spawn_worker(&id.to_le_bytes(), &fds)?;

        for (sockets, (ours, _)) in self.sockets.iter().zip(pairs) {
            let _ = sockets.send((id, OwnedFd::from(ours)));
        }
        Ok(control)
    }
}

/// A request of this IO thread, waiting for its response.
struct Pending {
    generation: u32,
    respond: Option<hyperphp_sapi::request::Respond>,
    /// A request too large for the shared memory.
    large: Option<Vec<u8>>,
    /// What did not go with the request.
    buffered: Bytes,
    rest: Option<flume::Receiver<BodyChunk>>,
    deadline: Instant,
}

/// The state of an IO thread.
struct IoThread {
    pool: Arc<ProcessPool>,
    /// The first slot of this thread.
    base: usize,
    pending: RefCell<Vec<Option<Pending>>>,
    in_flight: Cell<usize>,
    free: RefCell<Vec<u32>>,
    encoder: RefCell<Vec<u8>>,
}

impl IoThread {
    /// Runs the IO thread `index` until `stop`.
    fn run(
        pool: Arc<ProcessPool>,
        index: usize,
        jobs: mpsc::UnboundedReceiver<Job>,
        sockets: NewSockets,
        stop: tokio::sync::oneshot::Receiver<()>,
    ) {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(err) => {
                tracing::error!("cannot create the runtime of an IO thread: {err}");
                return;
            }
        };
        let local = tokio::task::LocalSet::new();

        local.block_on(&runtime, async move {
            let _thread = Self::start(pool, index, jobs, sockets);
            // Once the pool stopped: the queued requests still run, their responses come through
            // this thread.
            let _ = stop.await;
        });
    }

    /// The state of the thread that has the slots `index`, and its tasks on the current
    /// `LocalSet`: the sockets of the new workers, the withdrawal of requests, and the requests
    /// of the other threads.
    fn start(
        pool: Arc<ProcessPool>,
        index: usize,
        mut jobs: mpsc::UnboundedReceiver<Job>,
        sockets: NewSockets,
    ) -> Rc<Self> {
        let thread = Rc::new(Self {
            pool,
            base: index * SLOTS_PER_THREAD,
            pending: RefCell::new((0..SLOTS_PER_THREAD).map(|_| None).collect()),
            in_flight: Cell::new(0),
            free: RefCell::new((0..SLOTS_PER_THREAD as u32).rev().collect()),
            encoder: RefCell::new(Vec::new()),
        });
        tokio::task::spawn_local(thread.clone().accept(sockets));
        tokio::task::spawn_local(thread.clone().sweep());
        tokio::task::spawn_local({
            let thread = thread.clone();
            async move {
                while let Some(job) = jobs.recv().await {
                    thread.submit(job);
                }
            }
        });
        thread
    }

    fn slot(&self, local: u32) -> &std::sync::atomic::AtomicU64 {
        self.pool
            .slots
            .get(self.base + local as usize)
            .expect("the slots of an IO thread are in the table")
    }

    fn submit(self: &Rc<Self>, job: Job) {
        let Job {
            info,
            server_vars,
            body,
            respond,
            deadline,
        } = job;

        let Some(local) = self.free.borrow_mut().pop() else {
            tracing::warn!("too many requests waiting for a PHP worker");
            respond_status(&respond, StatusCode::SERVICE_UNAVAILABLE);
            return;
        };
        let slot = self.base + local as usize;

        let (mut buffered, rest) = match body {
            RequestBody::Empty => (Bytes::new(), None),
            RequestBody::Buffered(buffered) => (buffered, None),
            RequestBody::Streaming { buffered, rest } => (buffered, Some(rest)),
            RequestBody::Remote { .. } | RequestBody::Incomplete => {
                unreachable!("a remote or incomplete body is only read in a worker process")
            }
        };
        let inline = buffered.split_to(buffered.len().min(INLINE_BODY));
        let more = !buffered.is_empty() || rest.is_some();

        let state = self.slot(local);
        let generation = generation_of(state.load(Ordering::Acquire)).wrapping_add(1);

        let mut encoder = ipc::Encoder(std::mem::take(&mut *self.encoder.borrow_mut()));
        encoder.0.clear();
        ipc::encode_request(&mut encoder, &info, &server_vars, &inline, more);
        let request = encoder.0;

        let large = if request.len() + 4 <= SLOT_SIZE {
            // SAFETY: a free slot of this thread: no worker reads its memory until it is queued.
            unsafe {
                self.pool
                    .requests
                    .write(slot * SLOT_SIZE, &(request.len() as u32).to_le_bytes());
                self.pool.requests.write(slot * SLOT_SIZE + 4, &request);
            }
            *self.encoder.borrow_mut() = request;
            None
        } else {
            // SAFETY: as above.
            unsafe { self.pool.requests.write(slot * SLOT_SIZE, &LARGE.to_le_bytes()) };
            Some(request)
        };

        self.pending.borrow_mut()[local as usize] = Some(Pending {
            generation,
            respond: Some(respond),
            large,
            buffered,
            rest,
            deadline,
        });
        self.in_flight.set(self.in_flight.get() + 1);
        state.store(word(generation, QUEUED, 0), Ordering::Release);

        let queued = self.pool.queue.read().push(entry(slot, generation));
        if let Err(err) = queued {
            tracing::error!("cannot queue a request: {err}");
            // Only if no worker took it: the entry may be in the ring.
            if state
                .compare_exchange(
                    word(generation, QUEUED, 0),
                    word(generation, FREE, 0),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
                && let Some(pending) = self.release(local, generation)
                && let Some(respond) = pending.respond
            {
                respond_status(&respond, StatusCode::SERVICE_UNAVAILABLE);
            }
        }
    }

    fn release(&self, local: u32, generation: u32) -> Option<Pending> {
        let mut pending = self.pending.borrow_mut();
        let entry = &mut pending[local as usize];
        if entry.as_ref().is_none_or(|p| p.generation != generation) {
            return None;
        }
        let taken = entry.take();
        drop(pending);

        self.slot(local).store(word(generation, FREE, 0), Ordering::Release);
        self.free.borrow_mut().push(local);
        self.in_flight.set(self.in_flight.get() - 1);
        taken
    }

    /// Serves the sockets of the new workers.
    async fn accept(self: Rc<Self>, mut sockets: NewSockets) {
        while let Some((worker, socket)) = sockets.recv().await {
            let socket = UnixStream::from(socket);
            match socket
                .set_nonblocking(true)
                .and_then(|()| tokio::net::UnixStream::from_std(socket))
            {
                Ok(socket) => {
                    tokio::task::spawn_local(self.clone().serve(worker, socket));
                }
                Err(err) => tracing::error!("cannot use the socket of a worker process: {err}"),
            }
        }
    }

    /// Serves the requests of this thread that a worker runs, one after the other.
    async fn serve(self: Rc<Self>, worker: u32, mut socket: tokio::net::UnixStream) {
        let mut read = BytesMut::new();
        let mut write = Vec::new();
        let mut stream: Option<flume::Sender<Bytes>> = None;

        loop {
            let Ok((tag, payload)) = ipc::read_frame(&mut socket, &mut read).await else {
                break;
            };
            if payload.len() < 8 {
                break;
            }
            let slot = u32::from_le_bytes(payload[0..4].try_into().unwrap_or_default()) as usize;
            let generation = u32::from_le_bytes(payload[4..8].try_into().unwrap_or_default());
            let data = payload.slice(8..);
            let Some(local) = slot
                .checked_sub(self.base)
                .filter(|l| *l < SLOTS_PER_THREAD)
                .map(|l| l as u32)
            else {
                break;
            };

            let result = match tag {
                FETCH => {
                    let request = self
                        .with_pending(local, generation, |p| p.large.take())
                        .flatten()
                        .unwrap_or_default();
                    ipc::frame(&mut write, ipc::REQUEST, &request);
                    socket.write_all(&write).await
                }
                ipc::READ_BODY => {
                    match self.next_body(local, generation).await {
                        Ok(chunk) => ipc::frame(&mut write, ipc::BODY, &chunk),
                        Err(BodyIncomplete) => ipc::frame(&mut write, ipc::BODY_INCOMPLETE, &[]),
                    }
                    socket.write_all(&write).await
                }
                ipc::FULL => {
                    let respond = self.release(local, generation).and_then(|p| p.respond);
                    match ipc::decode_head(&data) {
                        Ok((head, offset)) => {
                            if let Some(respond) = respond {
                                let _ = respond.send(ResponseStart::Full {
                                    head,
                                    body: data.slice(offset..),
                                });
                            }
                            Ok(())
                        }
                        Err(err) => Err(err),
                    }
                }
                ipc::START => match ipc::decode_head(&data) {
                    Ok((head, offset)) => {
                        let (sender, rest) = flume::bounded(STREAM_CHANNEL_SIZE);
                        let respond = self.with_pending(local, generation, |p| p.respond.take()).flatten();
                        if let Some(respond) = respond
                            && respond
                                .send(ResponseStart::Stream {
                                    head,
                                    first: data.slice(offset..),
                                    rest,
                                })
                                .is_ok()
                        {
                            stream = Some(sender);
                        } else {
                            self.pool.slots.cancel(slot, generation);
                        }
                        Ok(())
                    }
                    Err(err) => Err(err),
                },
                ipc::CHUNK => {
                    // Waits for the client: this worker waits meanwhile, the others do not.
                    if let Some(sender) = &stream
                        && sender.send_async(data).await.is_err()
                    {
                        stream = None;
                        self.pool.slots.cancel(slot, generation);
                    }
                    Ok(())
                }
                ipc::END => {
                    stream = None;
                    self.release(local, generation);
                    Ok(())
                }
                tag => Err(io::Error::other(format!("unexpected frame {tag}"))),
            };

            if let Err(err) = result {
                tracing::error!("cannot serve a worker process: {err}");
                break;
            }
        }

        // The worker exited: what it ran on this thread ends, with a 500 if it did not start.
        self.worker_exited(worker);
    }

    fn with_pending<R>(&self, local: u32, generation: u32, f: impl FnOnce(&mut Pending) -> R) -> Option<R> {
        self.pending.borrow_mut()[local as usize]
            .as_mut()
            .filter(|p| p.generation == generation)
            .map(f)
    }

    /// The next chunk of the body of a request, empty at its end.
    /// The next chunk of the body of a request, empty at its end.
    async fn next_body(&self, local: u32, generation: u32) -> BodyChunk {
        let Some((buffered, rest)) = self.with_pending(local, generation, |p| {
            if p.buffered.is_empty() {
                (Bytes::new(), p.rest.take())
            } else {
                (std::mem::take(&mut p.buffered), None)
            }
        }) else {
            return Ok(Bytes::new());
        };
        if !buffered.is_empty() {
            return Ok(buffered);
        }
        let Some(rest) = rest else {
            return Ok(Bytes::new());
        };

        let mut chunk = Bytes::new();
        while let Ok(next) = rest.recv_async().await {
            let next = next?;
            if !next.is_empty() {
                chunk = next;
                break;
            }
        }
        if !chunk.is_empty() {
            self.with_pending(local, generation, |p| p.rest = Some(rest));
        }
        Ok(chunk)
    }

    /// Ends the requests `worker` was running on this thread.
    fn worker_exited(&self, worker: u32) {
        if self.in_flight.get() == 0 {
            return;
        }

        let lost = self
            .pending
            .borrow()
            .iter()
            .enumerate()
            .filter_map(|(local, pending)| {
                let pending = pending.as_ref()?;
                let current = self.slot(local as u32).load(Ordering::Acquire);
                (generation_of(current) == pending.generation
                    && current & STATE == CLAIMED
                    && worker_of(current) == worker)
                    .then_some((local as u32, pending.generation))
            })
            .collect::<Vec<_>>();

        for (local, generation) in lost {
            tracing::warn!("a worker process exited during a request");
            self.release(local, generation);
        }
    }

    /// Withdraws the requests that waited too long, or whose client went away.
    async fn sweep(self: Rc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tick.tick().await;
            if self.in_flight.get() == 0 {
                continue;
            }

            let now = Instant::now();
            let mut withdrawn = Vec::new();

            for (local, pending) in self.pending.borrow().iter().enumerate() {
                let Some(pending) = pending else { continue };
                let state = self.slot(local as u32);
                let current = state.load(Ordering::Acquire);
                if generation_of(current) != pending.generation {
                    continue;
                }
                let gone = pending.respond.as_ref().is_some_and(flume::Sender::is_disconnected);

                match current & STATE {
                    QUEUED if gone || pending.deadline <= now => {
                        // Fails if a worker took it in the meantime.
                        if state
                            .compare_exchange(
                                current,
                                word(pending.generation, FREE, 0),
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            withdrawn.push((local as u32, pending.generation, !gone));
                        }
                    }
                    CLAIMED if gone => self.pool.slots.cancel(self.base + local, pending.generation),
                    _ => {}
                }
            }

            for (local, generation, expired) in withdrawn {
                if let Some(pending) = self.release(local, generation)
                    && expired
                    && let Some(respond) = pending.respond
                {
                    tracing::warn!("no PHP worker free in time");
                    respond_status(&respond, StatusCode::SERVICE_UNAVAILABLE);
                }
            }
        }
    }
}

/// Where a worker process takes its requests.
pub struct WorkerJobs {
    requests: Shm,
    ring: Ring,
    take: OwnedFd,
    /// Closed when this process exits: the master sees it. The master closes it when it stops.
    control: OwnedFd,
    link: Arc<Mutex<WorkerLink>>,
    max_requests: u64,
    /// Above this private memory after a request, the worker stops to be replaced.
    max_memory: Option<u64>,
    autoscale: Option<Autoscale>,
    served: AtomicU64,
    /// The master knows this worker asked for a request.
    announced: AtomicBool,
}

impl WorkerJobs {
    /// `fds`: the table, the requests, the ring, the pipe, the control socket, then a socket per
    /// IO thread.
    pub fn new(
        params: &[u8],
        fds: Vec<OwnedFd>,
        max_requests: u64,
        max_memory: Option<u64>,
        autoscale: Option<Autoscale>,
    ) -> io::Result<Self> {
        let id = u32::from_le_bytes(
            params
                .get(..4)
                .and_then(|p| p.try_into().ok())
                .ok_or_else(|| io::Error::other("no worker id"))?,
        );
        let mut fds = fds.into_iter();
        let (Some(slots), Some(requests), Some(ring), Some(take), Some(control)) =
            (fds.next(), fds.next(), fds.next(), fds.next(), fds.next())
        else {
            return Err(io::Error::other("missing worker descriptors"));
        };
        let conns = fds
            .map(|fd| Conn::new(UnixStream::from(fd)))
            .collect::<io::Result<Vec<_>>>()?;

        Ok(Self {
            requests: Shm::map(requests)?,
            ring: Ring::new(Shm::map(ring)?)?,
            take,
            control,
            link: Arc::new(Mutex::new(WorkerLink {
                slots: Slots::map(slots)?,
                conns,
                id,
                slot: 0,
                generation: 0,
                thread: 0,
                open: false,
            })),
            max_requests,
            max_memory,
            autoscale,
            served: AtomicU64::new(0),
            announced: AtomicBool::new(false),
        })
    }
}

impl JobSource for WorkerJobs {
    /// The next request, `None` once this worker stops.
    fn recv(&self) -> Option<Box<Context>> {
        loop {
            let served = self.served.load(Ordering::Relaxed);
            if self.max_requests > 0 && served >= self.max_requests {
                return None;
            }
            if served > 0
                && let Some(max) = self.max_memory
                && let Some(used) = private_memory()
                && used > max
            {
                tracing::info!(
                    "the worker process uses {} MiB after {served} requests, above the {} MiB of max_memory: replacing it",
                    used >> 20,
                    max >> 20
                );
                return None;
            }
            if !self.announced.swap(true, Ordering::Relaxed) {
                // SAFETY: writes one byte from a valid buffer. The master reads it.
                unsafe { libc::write(self.control.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
            }

            if let Some(scale) = self.autoscale
                && !self.wait_or_retire(scale)
            {
                return None;
            }

            let mut token = [0; 1];
            loop {
                match nix::unistd::read(&self.take, &mut token) {
                    // The master is gone.
                    Ok(0) => return None,
                    Ok(_) => break,
                    Err(Errno::EINTR) => {}
                    Err(err) => {
                        tracing::error!("cannot read the queue: {err}");
                        return None;
                    }
                }
            }

            // The token comes once an entry is written, but the oldest entry may still be.
            let entry = loop {
                if let Some(entry) = self.ring.pop() {
                    break entry;
                }
                std::thread::yield_now();
            };
            if entry == STOP {
                return None;
            }
            let slot = (entry >> 32) as usize;
            let generation = entry as u32;

            let mut link = self.link.lock();
            // Withdrawn by the master: timed out, or its client went away.
            if !link.slots.claim(slot, generation, link.id) {
                continue;
            }
            link.begin(slot, generation);

            let request = self.read_request(&mut link, slot);
            let decoded = request.and_then(|request| ipc::decode_request(&request));
            let (info, server_vars, buffered, more) = match decoded {
                Ok(request) => request,
                Err(err) => {
                    tracing::error!("invalid request from the master: {err}");
                    let _ = link.send_head(true, &ResponseHead::status(StatusCode::INTERNAL_SERVER_ERROR), &[]);
                    link.end();
                    continue;
                }
            };
            drop(link);
            self.served.fetch_add(1, Ordering::Relaxed);

            let link: SharedLink = self.link.clone();
            return Some(Box::new(Context {
                writer: ResponseWriter::remote(link.clone(), info.head_only),
                info,
                server_vars,
                body: RequestBody::Remote {
                    buffered,
                    conn: link,
                    more,
                },
            }));
        }
    }

    /// The master closes the control socket when it stops, and never writes to it.
    fn closed(&self) -> bool {
        let mut fds = [PollFd::new(self.control.as_fd(), PollFlags::POLLIN)];
        poll(&mut fds, PollTimeout::ZERO).is_ok_and(|_| fds[0].revents().is_some_and(|r| !r.is_empty()))
    }
}

/// The memory of this process that is its own: resident, without the pages shared with the other
/// processes, as the opcache. Linux only.
fn private_memory() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let mut fields = statm.split_whitespace().skip(1).map(|f| f.parse::<u64>().ok());
    let (resident, shared) = (fields.next()??, fields.next()??);
    // SAFETY: `sysconf` has no precondition.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    Some(resident.saturating_sub(shared) * page)
}

impl WorkerJobs {
    /// Waits for a request: `false` once this worker waited longer than `scale.idle` and took
    /// itself off the workers, above the minimum. The read of the request may still wait, when
    /// another worker took it.
    fn wait_or_retire(&self, scale: Autoscale) -> bool {
        let idle = PollTimeout::try_from(scale.idle).unwrap_or(PollTimeout::MAX);
        loop {
            let mut fds = [PollFd::new(self.take.as_fd(), PollFlags::POLLIN)];
            match poll(&mut fds, idle) {
                Ok(0) => {}
                Ok(_) => return true,
                Err(Errno::EINTR) => continue,
                Err(_) => return true,
            }
            let workers = self.ring.workers();
            let current = workers.load(Ordering::Relaxed);
            if current > scale.min as u64
                && workers
                    .compare_exchange(current, current - 1, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                tracing::debug!("{} worker processes: one was idle", current - 1);
                return false;
            }
        }
    }

    fn read_request(&self, link: &mut WorkerLink, slot: usize) -> io::Result<std::borrow::Cow<'_, [u8]>> {
        let offset = slot * SLOT_SIZE;
        if offset + SLOT_SIZE > self.requests.len() {
            return Err(io::Error::other("invalid slot"));
        }
        // SAFETY: the slot is claimed by this worker: the master does not write it until the
        // response ends.
        let len = u32::from_le_bytes(unsafe { self.requests.bytes(offset, 4) }.try_into().unwrap_or_default());
        if len == LARGE {
            return link.fetch().map(std::borrow::Cow::Owned);
        }
        let len = len as usize;
        if len > SLOT_SIZE - 4 {
            return Err(io::Error::other("invalid request length"));
        }
        // SAFETY: as above.
        Ok(std::borrow::Cow::Borrowed(unsafe {
            self.requests.bytes(offset + 4, len)
        }))
    }
}

/// The request a worker process runs, and the sockets to answer it.
struct WorkerLink {
    slots: Slots,
    /// One per IO thread.
    conns: Vec<Conn>,
    id: u32,
    slot: usize,
    generation: u32,
    thread: usize,
    open: bool,
}

impl WorkerLink {
    fn begin(&mut self, slot: usize, generation: u32) {
        self.slot = slot;
        self.generation = generation;
        self.thread = slot / SLOTS_PER_THREAD;
        self.open = true;
    }

    fn conn(&mut self) -> io::Result<&mut Conn> {
        self.conns
            .get_mut(self.thread)
            .ok_or_else(|| io::Error::other("no socket for this IO thread"))
    }

    fn header(&self) -> [u8; 8] {
        let mut header = [0; 8];
        header[..4].copy_from_slice(&(self.slot as u32).to_le_bytes());
        header[4..].copy_from_slice(&self.generation.to_le_bytes());
        header
    }

    fn fetch(&mut self) -> io::Result<Vec<u8>> {
        let header = self.header();
        let conn = self.conn()?;
        conn.send(FETCH, &[&header])?;
        match conn.recv()? {
            (ipc::REQUEST, request) => Ok(request),
            (tag, _) => Err(io::Error::other(format!("unexpected frame {tag}"))),
        }
    }
}

impl WorkerLink {
    fn send(&mut self, tag: u8, parts: &[&[u8]]) -> io::Result<()> {
        let header = self.header();
        let mut all = Vec::with_capacity(parts.len() + 1);
        all.push(&header[..]);
        all.extend_from_slice(parts);
        self.conn()?.send(tag, &all)
    }
}

impl Link for WorkerLink {
    fn send_head(&mut self, full: bool, head: &ResponseHead, body: &[u8]) -> io::Result<()> {
        let mut encoder = ipc::Encoder::default();
        ipc::encode_head(head, &mut encoder);
        self.send(if full { ipc::FULL } else { ipc::START }, &[&encoder.0, body])
    }

    fn send_chunk(&mut self, data: &[u8]) -> io::Result<()> {
        self.send(ipc::CHUNK, &[data])
    }

    fn send_end(&mut self) -> io::Result<()> {
        self.send(ipc::END, &[])
    }

    fn read_body(&mut self) -> Result<Bytes, BodyIncomplete> {
        if !self.open {
            return Ok(Bytes::new());
        }
        let header = self.header();
        let conn = self.conn().map_err(|_| BodyIncomplete)?;
        conn.send(ipc::READ_BODY, &[&header]).map_err(|_| BodyIncomplete)?;
        match conn.recv().map_err(|_| BodyIncomplete)? {
            (ipc::BODY, chunk) => Ok(Bytes::from(chunk)),
            _ => Err(BodyIncomplete),
        }
    }

    fn end(&mut self) {
        self.open = false;
    }

    fn cancelled(&self) -> bool {
        self.slots.is_cancelled(self.slot, self.generation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_is_fifo_and_bounded() {
        let ring = Ring::create().unwrap();
        assert_eq!(ring.pop(), None);
        for value in 0..RING_SIZE as u64 {
            assert!(ring.push(value));
        }
        assert!(!ring.push(0), "full");
        for value in 0..RING_SIZE as u64 {
            assert_eq!(ring.pop(), Some(value));
        }
        assert_eq!(ring.pop(), None);
        // The positions wrap around the cells.
        assert!(ring.push(7));
        assert_eq!(ring.pop(), Some(7));
    }

    #[test]
    fn ring_gives_each_entry_once() {
        let ring = Arc::new(Ring::create().unwrap());
        let producers = (0..4u64)
            .map(|p| {
                let ring = ring.clone();
                std::thread::spawn(move || {
                    for i in 0..10_000 {
                        while !ring.push(p * 1_000_000 + i) {
                            std::thread::yield_now();
                        }
                    }
                })
            })
            .collect::<Vec<_>>();
        let consumers = (0..4)
            .map(|_| {
                let ring = ring.clone();
                std::thread::spawn(move || {
                    let mut got = Vec::new();
                    while got.len() < 10_000 {
                        match ring.pop() {
                            Some(value) => got.push(value),
                            None => std::thread::yield_now(),
                        }
                    }
                    got
                })
            })
            .collect::<Vec<_>>();

        for producer in producers {
            producer.join().unwrap();
        }
        let mut all = consumers
            .into_iter()
            .flat_map(|c| c.join().unwrap())
            .collect::<Vec<_>>();
        all.sort_unstable();
        let expected = (0..4u64)
            .flat_map(|p| (0..10_000).map(move |i| p * 1_000_000 + i))
            .collect::<Vec<_>>();
        assert_eq!(all, expected);
    }
}
