//! `process` mode: the master starts PHP, then forks the workers, as php-fpm does. The workers
//! inherit the listening sockets and the started engine (and the opcache shared memory), each
//! serves HTTP itself and runs one PHP request at a time. The master replaces the workers that
//! exit, and all of them on `SIGHUP`.

use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, Instant},
};

use nix::{
    sys::{
        signal::{SigSet, Signal, kill},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::{ForkResult, Pid, fork},
};

use crate::{
    config::Config,
    instance::{self, InstanceOptions},
    listener::Listener,
    php::engine::Engine,
    signals,
};

/// A worker exiting sooner after its start is crashing: wait before replacing it.
const MIN_LIFETIME: Duration = Duration::from_secs(1);

struct Child {
    started: Instant,
    /// Asked to stop: not replaced when it exits.
    retiring: bool,
}

struct Master<'a> {
    config: &'a Config,
    root: &'a Path,
    listeners: &'a [Listener],
    engine: &'a Engine,
    signals: &'a SigSet,
    children: HashMap<Pid, Child>,
}

pub fn run(config: &Config, root: &Path, listeners: &[Listener], engine: &Engine, signals: &SigSet) -> i32 {
    let mut master = Master {
        config,
        root,
        listeners,
        engine,
        signals,
        children: HashMap::new(),
    };

    for _ in 0..config.workers() {
        if let Err(err) = master.spawn() {
            tracing::error!("cannot start a worker process: {err}");
            master.stop_all(Signal::SIGKILL);
            return 1;
        }
    }

    let mut stopping: Option<Instant> = None;

    loop {
        match signals::wait(signals, Duration::from_secs(1)) {
            Some(Signal::SIGHUP) if stopping.is_none() => master.reload(),
            Some(signal) if signals::STOP.contains(&signal) && stopping.is_none() => {
                tracing::info!("stopping");
                stopping = Some(Instant::now());
                master.stop_all(Signal::SIGTERM);
            }
            _ => {}
        }

        master.reap(stopping.is_some());

        if let Some(since) = stopping {
            if master.children.is_empty() {
                return 0;
            }

            if since.elapsed() > config.shutdown_timeout + Duration::from_secs(1) {
                tracing::warn!(
                    "{} worker process(es) still running, killing them",
                    master.children.len()
                );
                master.stop_all(Signal::SIGKILL);
            }
        }
    }
}

impl Master<'_> {
    fn spawn(&mut self) -> nix::Result<()> {
        // SAFETY: the master runs no other thread, the child only uses what it inherited.
        match unsafe { fork() }? {
            ForkResult::Parent { child } => {
                self.children.insert(
                    child,
                    Child {
                        started: Instant::now(),
                        retiring: false,
                    },
                );
                Ok(())
            }
            ForkResult::Child => {
                #[cfg(target_os = "linux")]
                // SAFETY: plain syscall. The child stops with the master.
                unsafe {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                }

                let code = instance::run(
                    self.config,
                    self.root,
                    self.listeners,
                    &InstanceOptions {
                        // On this thread, where PHP started.
                        php_workers: 0,
                        io_threads: 1,
                        max_requests: self.config.max_requests,
                        gate: true,
                    },
                    self.signals,
                );

                self.engine.shutdown_worker_process();

                // SAFETY: ends the child without running the destructors of the master's state.
                unsafe { libc::_exit(code) }
            }
        }
    }

    /// Replaces every worker: the new ones start before the old ones stop.
    fn reload(&mut self) {
        tracing::info!("reloading the worker processes");
        let old = self
            .children
            .iter()
            .filter(|(_, child)| !child.retiring)
            .map(|(pid, _)| *pid)
            .collect::<Vec<_>>();

        for pid in old {
            if let Err(err) = self.spawn() {
                tracing::error!("cannot start a worker process: {err}");
                return;
            }

            if let Some(child) = self.children.get_mut(&pid) {
                child.retiring = true;
            }
            let _ = kill(pid, Signal::SIGTERM);
        }
    }

    fn stop_all(&mut self, signal: Signal) {
        for (pid, child) in &mut self.children {
            child.retiring = true;
            let _ = kill(*pid, signal);
        }
    }

    fn reap(&mut self, stopping: bool) {
        loop {
            let (pid, status) = match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::Exited(pid, code)) => (pid, (code != 0).then(|| format!("exit code {code}"))),
                Ok(WaitStatus::Signaled(pid, signal, _)) => (pid, Some(format!("signal {signal}"))),
                Ok(WaitStatus::StillAlive) | Err(_) => return,
                Ok(_) => continue,
            };

            let Some(child) = self.children.remove(&pid) else {
                continue;
            };

            if let Some(status) = &status {
                tracing::warn!("worker process {pid} exited with {status}");
            }

            if stopping || child.retiring {
                continue;
            }

            if status.is_some() && child.started.elapsed() < MIN_LIFETIME {
                std::thread::sleep(MIN_LIFETIME);
            }

            if let Err(err) = self.spawn() {
                tracing::error!("cannot start a worker process: {err}");
            }
        }
    }
}
