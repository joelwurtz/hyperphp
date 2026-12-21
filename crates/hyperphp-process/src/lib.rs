//! PHP in worker processes, as php-fpm runs it: a zygote starts PHP once, then forks the workers,
//! which take the requests from one queue they share. Works with any PHP, thread safe or not.
//!
//! The zygote is the binary itself, started again: the binary calls [`run_zygote_if_needed`] at
//! the start of `main`, before it starts any thread. [`ProcessPool::start`] fails without it.
//!
//! ```no_run
//! use hyperphp_process::{ProcessPool, ProcessPoolConfig, run_zygote_if_needed};
//!
//! fn main() {
//!     run_zygote_if_needed();
//!     hyperphp_sapi::signals::block_php_timers();
//!
//!     let pool = ProcessPool::start(ProcessPoolConfig {
//!         workers: 4,
//!         io_threads: 2,
//!         attached_threads: 0,
//!         engine: Default::default(),
//!         options: Default::default(),
//!         max_requests: 0,
//!         export_logs: false,
//!         autoscale: None,
//!     })
//!     .expect("cannot start the worker processes");
//!     // pool.submit(job) from any thread, then:
//!     pool.stop(std::time::Duration::from_secs(30));
//! }
//! ```

mod ipc;
#[cfg(feature = "otel")]
pub mod otel;
mod pool;
#[cfg(feature = "otel")]
pub mod profile;
mod shm;
mod zygote;

pub use pool::{ProcessPool, ProcessPoolConfig, ProcessPoolError};
pub use zygote::run_zygote_if_needed;
