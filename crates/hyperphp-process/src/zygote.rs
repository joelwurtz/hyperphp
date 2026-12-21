//! The zygote of `process` mode: a single threaded process that starts PHP once (the extensions,
//! the opcache shared memory) and forks the worker processes from it, as the php-fpm master does.
//!
//! The master runs threads, and a process with threads cannot fork safely: it starts the zygote by
//! running its own binary again (fork then exec), with `HYPERPHP_ZYGOTE_FD`. The binary calls
//! [`run_zygote_if_needed`] at the start of `main`, which runs the zygote instead of the program.
//! The master sends it how to start PHP, then, to get a worker, the descriptors the worker needs:
//! the zygote forks, and the worker takes the requests with them.

use std::{
    io::{self, IoSlice, IoSliceMut, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nix::{
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::{
        signal::{SigSet, SigmaskHow, Signal, pthread_sigmask},
        socket::{ControlMessage, ControlMessageOwned, MsgFlags, recvmsg, sendmsg},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::{ForkResult, Pid, fork},
};

use hyperphp_sapi::{
    Engine,
    signals::PHP_TIMERS,
    worker::{self, JobSource},
};

use crate::{
    ipc::{self, ZygoteConfig},
    pool::WorkerJobs,
};

const FD_ENV: &str = "HYPERPHP_ZYGOTE_FD";

/// `run_zygote_if_needed` ran in this process: the binary can start a zygote.
static CHECKED: AtomicBool = AtomicBool::new(false);

/// Runs this process as the zygote of a [`ProcessPool`](crate::ProcessPool), when the pool started
/// it, and exits once done. Returns at once otherwise.
///
/// Call it at the start of `main`, before the program starts any thread: the pool starts its zygote
/// by running the binary again, and the zygote must not run the program. Logging may be set up
/// before.
pub fn run_zygote_if_needed() {
    CHECKED.store(true, Ordering::SeqCst);
    let Some(fd) = std::env::var(FD_ENV).ok().and_then(|fd| fd.parse::<RawFd>().ok()) else {
        return;
    };
    std::process::exit(run(fd));
}

pub(crate) fn checked() -> bool {
    CHECKED.load(Ordering::SeqCst)
}

/// The master side of a zygote.
pub struct Zygote {
    socket: UnixStream,
    child: Option<Child>,
}

impl Zygote {
    pub fn start(config: &ZygoteConfig) -> io::Result<Self> {
        let (socket, theirs) = UnixStream::pair()?;
        let fd = theirs.as_raw_fd();

        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(std::env::args_os().skip(1))
            .env(FD_ENV, fd.to_string())
            // Out of the process group of the master: a Ctrl+C in a terminal only reaches the
            // master, which stops the workers once their requests are done.
            .process_group(0);

        // SAFETY: only `fcntl`, which is async-signal-safe, runs between the fork and the exec.
        unsafe {
            command.pre_exec(move || {
                // The socket pair is created close-on-exec: let the zygote keep its end.
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = command.spawn()?;
        drop(theirs);

        let mut zygote = Self {
            socket,
            child: Some(child),
        };
        let config = ipc::encode_zygote_config(config);
        zygote.socket.write_all(&(config.len() as u32).to_le_bytes())?;
        zygote.socket.write_all(&config)?;

        Ok(zygote)
    }

    /// Asks for a new worker process, which gets `fds` and `params`.
    pub fn spawn_worker(&mut self, params: &[u8], fds: &[RawFd]) -> io::Result<()> {
        sendmsg::<()>(
            self.socket.as_raw_fd(),
            &[IoSlice::new(params)],
            &[ControlMessage::ScmRights(fds)],
            MsgFlags::empty(),
            None,
        )?;

        let mut pid = [0; 4];
        self.socket.read_exact(&mut pid)?;
        tracing::debug!("worker process {} started", u32::from_le_bytes(pid));

        Ok(())
    }

    /// Stops the zygote once its workers stopped, waiting at most `timeout`.
    pub fn stop(&mut self, timeout: Duration) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        let Some(mut child) = self.child.take() else {
            return;
        };

        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) if Instant::now() >= deadline => {
                    tracing::warn!("the worker processes did not stop in time, killing them");
                    // The zygote leads the process group of its workers.
                    let _ = nix::sys::signal::killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL);
                    let _ = child.wait();
                    return;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

impl Drop for Zygote {
    /// A replaced zygote: it stops once the workers it forked stopped.
    fn drop(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        if let Some(mut child) = self.child.take() {
            std::thread::spawn(move || child.wait());
        }
    }
}

/// Runs this process as a zygote. Returns the exit code.
fn run(fd: RawFd) -> i32 {
    // SAFETY: no other thread runs yet.
    unsafe { std::env::remove_var(FD_ENV) };
    // SAFETY: the master gave this descriptor, open, to this process only.
    let mut socket = unsafe { UnixStream::from_raw_fd(fd) };

    // The workers inherit the mask: they stop when the master closes their socket, not on a signal.
    let mut blocked = SigSet::empty();
    for signal in [
        Signal::SIGHUP,
        Signal::SIGCHLD,
        Signal::SIGINT,
        Signal::SIGTERM,
        Signal::SIGQUIT,
    ]
    .into_iter()
    .chain(PHP_TIMERS)
    {
        blocked.add(signal);
    }
    let _ = pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&blocked), None);

    let config = match read_config(&mut socket) {
        Ok(config) => config,
        Err(err) => {
            tracing::error!("cannot read the configuration of the zygote: {err}");
            return 1;
        }
    };

    let engine = match Engine::start(&config.engine) {
        Ok(engine) => engine,
        Err(err) => {
            tracing::error!("{err}");
            return 1;
        }
    };

    loop {
        let mut fds = [PollFd::new(socket.as_fd(), PollFlags::POLLIN)];
        let ready = poll(&mut fds, PollTimeout::from(1000u16)).unwrap_or(0) > 0;
        reap(false);

        if !ready {
            continue;
        }

        let (message, fds) = match receive(&socket) {
            Ok(Some(received)) => received,
            // The master is gone, or replaced this zygote.
            Ok(None) => break,
            Err(err) => {
                tracing::error!("cannot receive a worker socket: {err}");
                break;
            }
        };

        // SAFETY: this process runs no other thread. The child only uses what it inherited.
        match unsafe { fork() } {
            Ok(ForkResult::Child) => {
                // SAFETY: closes the socket to the master in the child only, the parent keeps it.
                unsafe { libc::close(socket.as_raw_fd()) };
                engine.init_worker_process();

                let jobs = match WorkerJobs::new(
                    &message,
                    fds,
                    config.max_requests,
                    config.options.max_memory,
                    config.autoscale,
                ) {
                    Ok(jobs) => Arc::new(jobs) as Arc<dyn JobSource>,
                    Err(err) => {
                        tracing::error!("cannot start a worker process: {err}");
                        // SAFETY: ends the child without the destructors of the zygote.
                        unsafe { libc::_exit(1) }
                    }
                };
                // Each worker exports its spans and logs: the exporters have a thread, the zygote
                // has none. Its spans have the one of the server as parent: no rule samples them.
                #[cfg(feature = "otel")]
                let tracer = match &config.engine.trace {
                    Some(_) => crate::otel::install(Vec::new())
                        .inspect_err(|err| tracing::error!("cannot export the traces: {err}"))
                        .ok(),
                    None => None,
                };
                #[cfg(feature = "otel")]
                let profiler = match config.engine.profile {
                    true => crate::profile::install()
                        .inspect_err(|err| tracing::error!("cannot export the profiles: {err}"))
                        .ok(),
                    false => None,
                };
                #[cfg(feature = "otel")]
                let logger = match config.export_logs {
                    true => crate::otel::install_logs()
                        .inspect_err(|err| tracing::error!("cannot export the logs: {err}"))
                        .ok(),
                    false => None,
                };

                worker::work(&jobs, &config.options);
                drop(jobs);
                engine.shutdown_worker_process();

                #[cfg(feature = "otel")]
                if let Some(tracer) = tracer {
                    let _ = tracer.shutdown();
                }
                #[cfg(feature = "otel")]
                if let Some(profiler) = profiler {
                    profiler.shutdown();
                }
                #[cfg(feature = "otel")]
                if let Some(logger) = logger {
                    let _ = logger.shutdown();
                }

                // SAFETY: ends the child without the destructors of the zygote.
                unsafe { libc::_exit(0) }
            }
            Ok(ForkResult::Parent { child }) => {
                drop(fds);
                if (&socket).write_all(&(child.as_raw() as u32).to_le_bytes()).is_err() {
                    break;
                }
            }
            Err(err) => {
                tracing::error!("cannot fork a worker process: {err}");
                break;
            }
        }
    }

    // Each worker stops once the master closed its socket.
    reap(true);
    engine.shutdown();

    0
}

/// The first message of the master: its length, then the configuration.
fn read_config(socket: &mut UnixStream) -> io::Result<ZygoteConfig> {
    let mut len = [0; 4];
    socket.read_exact(&mut len)?;
    let mut config = vec![0; u32::from_le_bytes(len) as usize];
    socket.read_exact(&mut config)?;
    ipc::decode_zygote_config(&config)
}

/// A message of the master and its descriptors, `None` at the end of the stream.
fn receive(socket: &UnixStream) -> io::Result<Option<(Vec<u8>, Vec<OwnedFd>)>> {
    let mut data = [0; 64];
    let mut iov = [IoSliceMut::new(&mut data)];
    let mut space = nix::cmsg_space!([RawFd; 250]);
    let message = recvmsg::<()>(
        socket.as_raw_fd(),
        &mut iov,
        Some(&mut space),
        MsgFlags::MSG_CMSG_CLOEXEC,
    )?;

    if message.bytes == 0 {
        return Ok(None);
    }
    let len = message.bytes;

    let mut fds = Vec::new();
    for cmsg in message.cmsgs()? {
        if let ControlMessageOwned::ScmRights(received) = cmsg {
            // SAFETY: the kernel gave these descriptors to this process.
            fds.extend(received.into_iter().map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }));
        }
    }

    Ok(Some((data[..len].to_vec(), fds)))
}

/// Collects the workers that exited, all of them with `wait`.
fn reap(wait: bool) {
    let flags = if wait { None } else { Some(WaitPidFlag::WNOHANG) };

    loop {
        match waitpid(None, flags) {
            Ok(WaitStatus::Exited(pid, code)) if code != 0 => {
                tracing::warn!("worker process {pid} exited with exit code {code}");
            }
            Ok(WaitStatus::Signaled(pid, signal, _)) => {
                tracing::warn!("worker process {pid} exited with signal {signal}");
            }
            Ok(WaitStatus::StillAlive) | Err(_) => return,
            Ok(_) => {}
        }
    }
}
