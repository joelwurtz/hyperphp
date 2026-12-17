//! A PHP SAPI: runs PHP requests and worker scripts from Rust, without a web server.
//!
//! - [`Engine`] starts PHP, once per process.
//! - [`worker::work`] runs the requests of a [`JobSource`](worker::JobSource) on the calling
//!   thread, one after the other: each one a full PHP request, or a call of the handler of a worker
//!   script (`hyperphp_handle_request()`), which keeps its state between requests.
//! - [`request`] has what goes to PHP ([`Job`](request::Job)) and what comes back
//!   ([`ResponseStart`](request::ResponseStart)).
//! - With the `threads` feature, [`threads::ThreadPool`] runs PHP threads in this process. It needs
//!   a thread safe (ZTS) PHP: the build fails otherwise.
//!
//! PHP constraints the host must follow:
//!
//! - one engine per process;
//! - without ZTS, PHP only runs on the thread that started it;
//! - the PHP timers are signals: call [`signals::block_php_timers`] before the process starts any
//!   thread.

pub mod engine;
mod env;
mod ffi;
mod lifecycle;
mod module;
pub mod request;
mod sapi;
pub mod signals;
#[cfg(feature = "threads")]
pub mod threads;
pub mod worker;

pub use engine::{Engine, EngineConfig, EngineError};
pub use sapi::Context;

#[cfg(feature = "threads")]
const _: () = assert!(
    ext_php_rs::PHP_ZTS,
    "the `threads` feature needs a thread safe (ZTS) PHP: build PHP with --enable-zts, or use the worker processes"
);
