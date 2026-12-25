//! A tower layer that runs PHP: put PHP behind a hyper or axum server.
//!
//! 1. Start the PHP workers with [`Pool::builder`]: worker processes (`process` feature, the
//!    default, any PHP) or PHP threads in this process (`threads` feature, thread safe PHP).
//! 2. Wrap a service with a [`PhpLayer`]: it runs PHP for the requests its [`ResolveScript`]
//!    finds a script for, as [`FrontController`] does for every request, and hands the others to
//!    the service, as `tower_http::services::ServeDir` for the static files.
//!
//! PHP constraints the binary must follow:
//!
//! - one pool of PHP threads per process: PHP has one engine per process. Each pool of worker
//!   processes has its own, there can be several;
//! - with worker processes, call [`run_zygote_if_needed`] at the start of `main`, before any
//!   thread starts: the zygote is the binary started again;
//! - the PHP timers (`max_execution_time`) are signals: call [`block_php_timers`] before any thread
//!   starts.
//!
//! See `examples/axum.rs`.

mod body;
mod layer;
#[cfg(feature = "metrics")]
pub mod metrics;
#[cfg(feature = "otel")]
pub mod otel;
mod pool;
mod request;
mod script;

pub use body::PhpBody;
#[cfg(feature = "process")]
pub use hyperphp_process::run_zygote_if_needed;
pub use hyperphp_sapi::{signals::block_php_timers, slowlog::SlowlogConfig, worker::PoolStats};
pub use layer::{BoxError, PhpLayer, PhpService, ResponseBody};
pub use pool::{Mode, Pool, PoolBuilder, PoolError};
pub use request::{PhpRoute, QueueTime};
pub use script::{FrontController, PhpScript, ResolveScript};
