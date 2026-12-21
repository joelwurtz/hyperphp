//! The PHP engine of the process: started once, before any worker.

use std::{
    ffi::CString,
    path::PathBuf,
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

use ext_php_rs::{
    ffi::{
        ZEND_RESULT_CODE_SUCCESS, php_child_init, php_module_shutdown, php_module_startup, sapi_shutdown, sapi_startup,
    },
    sapi::{SapiModule, cleanup_sapi_allocations, ext_php_rs_sapi_shutdown, ext_php_rs_sapi_startup},
};

use crate::sapi;

/// PHP has one engine per process.
static STARTED: AtomicBool = AtomicBool::new(false);

/// This process is a worker process, forked from the zygote.
static WORKER_PROCESS: AtomicBool = AtomicBool::new(false);

/// PHP runs in a worker process, rather than in threads of the server.
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
pub(crate) fn in_worker_process() -> bool {
    WORKER_PROCESS.load(Ordering::Relaxed)
}

/// How PHP starts: its php.ini and INI entries.
#[derive(Debug, Clone, Default)]
pub struct EngineConfig {
    /// A php.ini file, or the directory of one. By default PHP looks for it as the other SAPIs
    /// do (`PHPRC`, then the configuration path PHP was built with), and loads the `.ini` files of
    /// its scan directory (`PHP_INI_SCAN_DIR`).
    pub php_ini: Option<PathBuf>,
    /// Load no php.ini file.
    pub no_php_ini: bool,
    /// INI entries, `name=value`: they win over the php.ini.
    pub defines: Vec<String>,
    /// Record OpenTelemetry spans for the requests (`otel` feature, ignored without).
    pub trace: Option<TraceConfig>,
    /// Sample the stacks of the requests ([`profile`](crate::profile), `otel` feature, ignored
    /// without).
    pub profile: bool,
    /// Give the server the route of Symfony of every request, not only of the traced ones
    /// (`otel` feature, ignored without): for metrics by route. PHP then runs with an observer, of
    /// `HttpKernel::handle` only.
    pub routes: bool,
    /// Log the stack of the requests that run longer than a timeout.
    pub slowlog: Option<crate::slowlog::SlowlogConfig>,
}

/// What the workers record in the trace of a request.
#[derive(Debug, Clone)]
pub struct TraceConfig {
    /// The PHP functions with a span of their own: `function`, `Class::method` or `Class::*` for
    /// every method of a class, case insensitive. Defaults to [`TraceConfig::DEFAULT_FUNCTIONS`].
    pub functions: Vec<String>,
}

impl TraceConfig {
    /// The calls that take time in a request: databases, HTTP, caches, and the handler and the
    /// templates of the usual frameworks.
    pub const DEFAULT_FUNCTIONS: &[&str] = &[
        "PDO::__construct",
        "PDO::connect",
        "PDO::exec",
        "PDO::query",
        "PDO::prepare",
        "PDO::beginTransaction",
        "PDO::commit",
        "PDO::rollBack",
        "PDOStatement::execute",
        "mysqli::__construct",
        "mysqli::connect",
        "mysqli::real_connect",
        "mysqli::query",
        "mysqli::real_query",
        "mysqli::multi_query",
        "mysqli::prepare",
        "mysqli_stmt::execute",
        "mysqli_connect",
        "mysqli_real_connect",
        "mysqli_query",
        "mysqli_real_query",
        "mysqli_multi_query",
        "mysqli_prepare",
        "mysqli_stmt_execute",
        "pg_connect",
        "pg_query",
        "pg_query_params",
        "pg_execute",
        "curl_exec",
        "Redis::*",
        "RedisCluster::*",
        "Memcached::*",
        "Predis\\Client::executeCommand",
        "Symfony\\Component\\HttpKernel\\HttpKernel::handle",
        "Illuminate\\Foundation\\Http\\Kernel::handle",
        "Twig\\Environment::render",
    ];
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self {
            functions: Self::DEFAULT_FUNCTIONS.iter().map(|&f| f.to_owned()).collect(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("cannot build the SAPI module: {0}")]
    Module(#[from] ext_php_rs::error::Error),
    #[error("an INI entry or the php.ini path has a NUL byte")]
    Nul(#[from] std::ffi::NulError),
    #[error("PHP failed to start")]
    Startup,
    #[error("PHP is already started in this process: it has one engine per process")]
    AlreadyStarted,
}

/// The PHP engine of the process.
pub struct Engine {
    module: Box<SapiModule>,
    ini_entries: CString,
}

impl Engine {
    /// Starts PHP, once per process, before any thread runs PHP.
    pub fn start(config: &EngineConfig) -> Result<Self, EngineError> {
        if STARTED.swap(true, Ordering::SeqCst) {
            return Err(EngineError::AlreadyStarted);
        }
        Self::start_once(config).inspect_err(|_| STARTED.store(false, Ordering::SeqCst))
    }

    fn start_once(config: &EngineConfig) -> Result<Self, EngineError> {
        #[cfg(feature = "otel")]
        if let Some(trace) = &config.trace {
            crate::trace::configure(&trace.functions);
        }
        #[cfg(feature = "otel")]
        if config.routes {
            crate::trace::report_routes();
        }

        let mut module = Box::new(sapi::build_module()?);
        // As the CLI does: a php.ini in the working directory is not loaded.
        module.php_ini_ignore_cwd = 1;
        module.php_ini_ignore = i32::from(config.no_php_ini);

        if let Some(path) = &config.php_ini {
            module.php_ini_path_override = CString::new(path.as_os_str().as_encoded_bytes())?.into_raw();
        }

        let ini_entries = CString::new(config.defines.iter().fold(String::new(), |mut ini, define| {
            ini.push_str(define);
            ini.push('\n');
            ini
        }))?;

        // SAFETY: the start-up sequence of a SAPI, once in the process, before any other thread
        // runs PHP. `module` and `ini_entries` live until `shutdown`. PHP only reads
        // `ini_entries`, `char *` before PHP 8.3 and `const char *` after.
        unsafe {
            ext_php_rs_sapi_startup();
            sapi_startup(&raw mut *module);
            module.ini_entries = ini_entries.as_ptr().cast_mut();

            if php_module_startup(&raw mut *module, crate::module::entry()) != ZEND_RESULT_CODE_SUCCESS {
                return Err(EngineError::Startup);
            }
            crate::env::startup(ext_php_rs::PHP_ZTS);
            crate::log::capture_stderr();
        }
        #[cfg(feature = "otel")]
        if config.profile {
            crate::profile::install();
        }
        if let Some(slowlog) = config.slowlog {
            crate::slowlog::install(slowlog);
        }

        Ok(Self { module, ini_entries })
    }

    /// Prepares PHP in a worker process, right after the fork: a new key for the free lists of its
    /// heap, which the worker would share with the zygote and the other workers otherwise.
    pub fn init_worker_process(&self) {
        // SAFETY: called in a forked worker process, before it runs PHP.
        unsafe { php_child_init() };
        WORKER_PROCESS.store(true, Ordering::Relaxed);
    }

    /// Stops PHP in a worker process, before it exits: closes what the extensions keep open, as
    /// the persistent connections. The master still owns the engine.
    pub fn shutdown_worker_process(&self) {
        // SAFETY: called in a forked worker process, once its PHP threads ended.
        unsafe { php_module_shutdown() };
    }

    /// Stops PHP. Every worker thread must have ended.
    pub fn shutdown(mut self) {
        // SAFETY: started in `start`, and no thread runs PHP any more.
        unsafe {
            php_module_shutdown();
            sapi_shutdown();
            ext_php_rs_sapi_shutdown();
            self.module.ini_entries = ptr::null_mut();
            cleanup_sapi_allocations(&raw mut *self.module);
        }
        drop(self.ini_entries);
        STARTED.store(false, Ordering::SeqCst);
    }
}
