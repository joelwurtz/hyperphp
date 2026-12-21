//! The slow log, as the one of php-fpm: the stack of a request still running after a timeout.
//!
//! A thread of the process watches the PHP threads running a request. Once one runs longer than
//! the timeout, it sets the interrupt flag of its executor (`EG(vm_interrupt)`), as
//! `max_execution_time` does; PHP calls `zend_interrupt_function` at its next safe point, on its
//! own thread, which logs its stack there. Once per request. A request that waits in a call (a
//! query, `sleep()`) logs its stack when the call returns.

use std::{
    cell::RefCell,
    ffi::CStr,
    fmt::Write as _,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use ext_php_rs::ffi::{
    ZEND_USER_FUNCTION, ext_php_rs_executor_globals, ext_php_rs_sapi_globals, zend_atomic_bool, zend_atomic_bool_store,
    zend_execute_data, zend_interrupt_function, zend_string,
};
use parking_lot::Mutex;

use crate::request::monotonic_ns;

/// How the slow log runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlowlogConfig {
    /// A request running longer logs its stack.
    pub timeout: Duration,
    /// The frames logged, from the one running.
    pub max_frames: usize,
}

impl Default for SlowlogConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(5),
            max_frames: 50,
        }
    }
}

static CONFIG: OnceLock<SlowlogConfig> = OnceLock::new();
static PREVIOUS: OnceLock<Option<unsafe extern "C" fn(*mut zend_execute_data)>> = OnceLock::new();
/// The PHP threads that ran a request, for the watchdog.
static THREADS: Mutex<Vec<Arc<Watched>>> = Mutex::new(Vec::new());
static WATCHDOG: OnceLock<()> = OnceLock::new();

/// A PHP thread, as the watchdog sees it.
struct Watched {
    /// `EG(vm_interrupt)` of the thread.
    vm_interrupt: usize,
    /// When its request started, on the monotonic clock; 0 between two requests.
    started: AtomicU64,
    /// The watchdog asked for the stack of the request.
    dump: AtomicBool,
}

thread_local! {
    static WATCHED: RefCell<Option<Arc<Watched>>> = const { RefCell::new(None) };
}

/// Chains the slow log to `zend_interrupt_function`, after PHP started.
pub(crate) fn install(config: SlowlogConfig) {
    let _ = CONFIG.set(config);
    // SAFETY: PHP started on this thread, and no other thread runs PHP yet.
    unsafe {
        let _ = PREVIOUS.set(zend_interrupt_function);
        zend_interrupt_function = Some(on_interrupt);
    }
}

/// A request starts on this thread, or ends with `false`.
pub(crate) fn request(running: bool) {
    if CONFIG.get().is_none() {
        return;
    }
    WATCHED.with_borrow_mut(|watched| {
        let watched = watched.get_or_insert_with(watch);
        watched.dump.store(false, Ordering::Relaxed);
        let started = if running { monotonic_ns().max(1) } else { 0 };
        watched.started.store(started, Ordering::Release);
    });
}

/// This PHP thread ends: the watchdog forgets it.
pub(crate) fn thread_end() {
    if let Some(watched) = WATCHED.take() {
        THREADS.lock().retain(|thread| !Arc::ptr_eq(thread, &watched));
    }
}

fn watch() -> Arc<Watched> {
    // SAFETY: the executor globals of this thread, which runs PHP: they live as long as it.
    let vm_interrupt = unsafe { &raw mut (*ext_php_rs_executor_globals()).vm_interrupt } as usize;
    let watched = Arc::new(Watched {
        vm_interrupt,
        started: AtomicU64::new(0),
        dump: AtomicBool::new(false),
    });
    THREADS.lock().push(watched.clone());
    // In a worker process, after the fork: the threads of the zygote do not survive it.
    WATCHDOG.get_or_init(|| {
        if let Err(err) = std::thread::Builder::new()
            .name("hyperphp-slowlog".into())
            .spawn(watchdog)
        {
            tracing::error!("cannot start the slow log: {err}");
        }
    });
    watched
}

/// Interrupts the PHP threads whose request runs longer than the timeout, once per request.
fn watchdog() {
    let timeout = CONFIG.get().map_or(Duration::from_secs(5), |c| c.timeout);
    let timeout_ns = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
    let interval = (timeout / 10).clamp(Duration::from_millis(10), Duration::from_secs(1));
    loop {
        std::thread::sleep(interval);
        let now = monotonic_ns();
        for thread in THREADS.lock().iter() {
            let started = thread.started.load(Ordering::Acquire);
            if started == 0 || now.saturating_sub(started) < timeout_ns {
                continue;
            }
            // Once: the next request sets its own start.
            if thread
                .started
                .compare_exchange(started, u64::MAX, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                thread.dump.store(true, Ordering::Release);
                // SAFETY: the flag of a PHP thread, which lives as long as the process while it is
                // watched, set atomically as PHP sets it from its timer signal.
                unsafe { zend_atomic_bool_store(thread.vm_interrupt as *mut zend_atomic_bool, true) };
            }
        }
    }
}

/// `zend_interrupt_function`: PHP reached a safe point after an interrupt.
unsafe extern "C" fn on_interrupt(execute_data: *mut zend_execute_data) {
    let dump = WATCHED.with_borrow(|watched| watched.as_ref().is_some_and(|w| w.dump.swap(false, Ordering::AcqRel)));
    if dump {
        let max_frames = CONFIG.get().map_or(50, |c| c.max_frames);
        // SAFETY: PHP gives the frame running on this thread.
        let stack = unsafe { stack(execute_data, max_frames) };
        // SAFETY: the request info of this thread, set for the request running.
        let (method, uri) = unsafe {
            let request = &(*ext_php_rs_sapi_globals()).request_info;
            (text(request.request_method), text(request.request_uri.cast_const()))
        };
        let timeout = CONFIG.get().map_or(Duration::ZERO, |c| c.timeout);
        crate::trace::in_request(|| {
            tracing::warn!(
                target: "hyperphp::slowlog",
                "{method} {uri} still running after {timeout:?}:\n{stack}"
            );
        });
    }
    if let Some(Some(previous)) = PREVIOUS.get() {
        // SAFETY: the function PHP had, called as PHP would have.
        unsafe { previous(execute_data) };
    }
}

/// `#0 App\Kernel->handle() /app/src/Kernel.php:42`, from the frame running.
///
/// # Safety
///
/// `execute_data` is the frame running on this thread, or null.
unsafe fn stack(mut execute_data: *mut zend_execute_data, max_frames: usize) -> String {
    let mut out = String::new();
    let mut index = 0;
    // SAFETY: the frames of the stack of this thread, from the one running to the root, live while
    // PHP waits for this function.
    while let Some(frame) = unsafe { execute_data.as_ref() } {
        execute_data = frame.prev_execute_data;
        // SAFETY: a running frame has its function, or none for a frame of the engine.
        let Some(function) = (unsafe { frame.func.as_ref() }) else {
            continue;
        };
        if index == max_frames {
            out.push_str("...\n");
            break;
        }
        // SAFETY: every kind of function starts with the common part. The names of a function and
        // of its class, and the file of a function of PHP code, live as long as them.
        let common = unsafe { &function.common };
        let name = unsafe { common.function_name.as_ref() }.map(string);
        let class = unsafe { common.scope.as_ref().and_then(|class| class.name.as_ref()) }.map(string);
        let user = u32::from(common.type_) == ZEND_USER_FUNCTION;
        let _ = write!(out, "#{index} ");
        match (class, name) {
            (Some(class), Some(name)) => {
                let _ = write!(out, "{class}::{name}()");
            }
            (None, Some(name)) => {
                let _ = write!(out, "{name}()");
            }
            (_, None) => out.push_str("{main}"),
        }
        if user {
            // SAFETY: the frame of a function of PHP code has its file, and its current
            // instruction, saved at the safe point for the frame running.
            let file = unsafe { function.op_array.filename.as_ref() }.map(string);
            let line = unsafe { frame.opline.as_ref() }.map(|op| op.lineno);
            if let Some(file) = file {
                let _ = write!(out, " {file}:{}", line.unwrap_or(0));
            }
        }
        out.push('\n');
        index += 1;
    }
    out
}

fn string(string: &zend_string) -> std::borrow::Cow<'_, str> {
    // SAFETY: a zend_string holds `len` bytes from `val`.
    String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(string.val.as_ptr().cast::<u8>(), string.len) })
}

/// # Safety
///
/// `ptr` is null or a C string.
unsafe fn text(ptr: *const std::ffi::c_char) -> String {
    if ptr.is_null() {
        return "-".into();
    }
    // SAFETY: guaranteed by the caller.
    unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
}
