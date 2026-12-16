//! The zygote of `process` mode: a single threaded process that starts PHP once (the extensions,
//! the opcache shared memory) and forks the worker processes from it, as the php-fpm master does.
//!
//! The master runs threads, and a process with threads cannot fork safely: it starts the zygote by
//! running its own binary again (fork then exec), with `HYPERPHP_ZYGOTE_FD`. To get a worker, the
//! master sends the descriptors the worker needs: the zygote forks, and the worker takes the
//! requests with them.

use std::{
    io::{self, IoSlice, IoSliceMut, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, ExitCode},
    sync::Arc,
    time::{Duration, Instant},
};

use nix::{
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::{
        signal::Signal,
        socket::{ControlMessage, ControlMessageOwned, MsgFlags, recvmsg, sendmsg},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::{ForkResult, Pid, fork},
};

use crate::{
    config::Config,
    instance,
    php::{
        engine::Engine,
        worker::{self, Jobs, WorkerOptions},
    },
    signals,
};

const FD_ENV: &str = "HYPERPHP_ZYGOTE_FD";

/// The socket to the master, when this process is a zygote.
pub fn fd_from_env() -> Option<RawFd> {
    std::env::var(FD_ENV).ok()?.parse().ok()
}

/// The master side of a zygote.
pub struct Zygote {
    socket: UnixStream,
    child: Option<Child>,
}

impl Zygote {
    pub fn start() -> io::Result<Self> {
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

        Ok(Self {
            socket,
            child: Some(child),
        })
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

/// Runs this process as a zygote.
pub fn run(config: &Config, root: &Path, fd: RawFd) -> ExitCode {
    // SAFETY: no other thread runs yet.
    unsafe { std::env::remove_var(FD_ENV) };
    // SAFETY: the master gave this descriptor, open, to this process only.
    let socket = unsafe { UnixStream::from_raw_fd(fd) };

    // The workers inherit the mask: they stop when the master closes their socket, not on a signal.
    let mut blocked = vec![Signal::SIGHUP, Signal::SIGCHLD];
    blocked.extend(signals::STOP);
    signals::block(&blocked);
    signals::block(&signals::PHP_TIMERS);

    let engine = match Engine::start(config) {
        Ok(engine) => engine,
        Err(err) => {
            tracing::error!("{err}");
            return ExitCode::FAILURE;
        }
    };

    let options = WorkerOptions {
        script: instance::worker_script(config, root),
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

                let jobs = match worker_jobs(config, &message, fds) {
                    Ok(jobs) => jobs,
                    Err(err) => {
                        tracing::error!("cannot start a worker process: {err}");
                        // SAFETY: ends the child without the destructors of the zygote.
                        unsafe { libc::_exit(1) }
                    }
                };
                worker::work(&jobs, &options);
                drop(jobs);
                engine.shutdown_worker_process();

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

    ExitCode::SUCCESS
}

/// Where the worker process takes its requests, from the message of the master.
fn worker_jobs(config: &Config, message: &[u8], fds: Vec<OwnedFd>) -> io::Result<Jobs> {
    Ok(Jobs::Remote(Arc::new(crate::process::WorkerJobs::new(
        message,
        fds,
        config.max_requests,
    )?)))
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
