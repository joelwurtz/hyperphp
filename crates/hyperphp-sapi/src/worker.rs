//! A PHP worker: a thread that takes requests from a [`JobSource`] and runs them one after the
//! other.
//!
//! In classic mode, each request is a full request start up and shut down, as with php-fpm. In
//! worker mode, the worker script runs once and serves the requests itself, through
//! `hyperphp_handle_request()`: the state it builds (a booted framework) stays from one request to
//! the next.

use std::{
    cell::Cell,
    ffi::{CStr, CString},
    panic::AssertUnwindSafe,
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};

use ext_php_rs::{
    ffi::{
        _zend_file_handle__bindgen_ty_1, PHP_INI_USER, ZEND_INI_STAGE_RUNTIME, ZEND_RESULT_CODE_SUCCESS,
        ext_php_rs_executor_globals, ext_php_rs_sapi_globals, php_execute_script, php_handle_auth_data,
        php_output_end_all, php_request_shutdown, php_request_startup, sapi_send_headers, zend_alter_ini_entry_chars,
        zend_destroy_file_handle, zend_file_handle, zend_ini_deactivate, zend_ini_entry, zend_ini_long,
        zend_is_unwind_exit, zend_long, zend_set_timeout, zend_stream_init_filename, zend_unset_timeout,
    },
    types::{ZendCallable, ZendStr},
    zend::{bailout, try_catch},
};
use http::StatusCode;

use crate::{
    ffi::{hyperphp_session_allow_user_handler, hyperphp_shutdown_functions_next, hyperphp_shutdown_functions_run},
    lifecycle,
    request::{Job, RequestBody, RequestInfo, ResponseHead, ResponseWriter, ServerVars, monotonic_ns},
    sapi::{Context, starting},
    trace,
};

/// A worker script that stops before it served a request fails to boot: wait that long before
/// starting it again.
const MIN_WORKER_LIFETIME: Duration = Duration::from_secs(1);

/// What the workers run.
#[derive(Debug, Clone, Default)]
pub struct WorkerOptions {
    /// The worker script, in worker mode.
    pub script: Option<WorkerScript>,
    /// The worker script starts again when the memory PHP uses (`memory_get_usage()`) is above
    /// this after a request, in bytes.
    pub max_memory: Option<u64>,
}

/// A worker script: started once per worker, it serves the requests in a loop with
/// `hyperphp_handle_request()`.
#[derive(Debug, Clone)]
pub struct WorkerScript {
    pub filename: CString,
    pub path: std::path::PathBuf,
    /// URL path of the script.
    pub name: String,
    pub document_root: String,
}

impl WorkerScript {
    /// `script` in `document_root`, relative to it or absolute. `None` when the path has a NUL byte.
    pub fn new(document_root: &std::path::Path, script: &std::path::Path) -> Option<Self> {
        let path = document_root.join(script);
        let name = path
            .strip_prefix(document_root)
            .map_or_else(|_| String::from("/"), |relative| format!("/{}", relative.display()));

        Some(Self {
            filename: CString::new(path.as_os_str().as_encoded_bytes()).ok()?,
            path,
            name,
            document_root: document_root.to_string_lossy().into_owned(),
        })
    }
}

/// What the workers of a pool do at a moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolStats {
    pub workers: usize,
    /// Workers running a request.
    pub busy: usize,
    /// Requests waiting for a worker.
    pub queued: usize,
    /// Workers that started and wait for requests or run one: their worker script booted.
    pub ready: usize,
}

/// Where a worker takes its requests.
pub trait JobSource: Send + Sync {
    /// The next request, `None` once the worker stops.
    fn recv(&self) -> Option<Box<Context>>;

    /// The server stops: no request comes any more. Takes no request.
    fn closed(&self) -> bool;

    /// Changes when the workers must load the PHP code again: a worker script whose generation
    /// changed since it started ends after its request, and starts again.
    fn generation(&self) -> u64 {
        0
    }
}

/// How many workers a pool runs: between `min` and `max`, more while requests wait for a worker,
/// fewer once some wait for requests longer than `idle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Autoscale {
    pub min: usize,
    pub max: usize,
    pub idle: Duration,
}

/// The context of a request of this process.
pub(crate) fn context(job: Job) -> Box<Context> {
    let Job {
        info,
        server_vars,
        body,
        respond,
        deadline: _,
    } = job;

    Box::new(Context {
        writer: ResponseWriter::new(respond, info.head_only),
        info,
        server_vars,
        body,
    })
}

/// The queue of the PHP threads of this process.
impl JobSource for flume::Receiver<Job> {
    fn recv(&self) -> Option<Box<Context>> {
        flume::Receiver::recv(self).ok().map(context)
    }

    fn closed(&self) -> bool {
        self.is_disconnected()
    }
}

/// Runs the requests of `jobs` on this thread, until the server stops.
///
/// The thread must have its PHP globals: the thread that started PHP, or a thread with a
/// [`PhpThreadGuard`](ext_php_rs::sapi::PhpThreadGuard) with a thread safe PHP. Without ZTS, PHP only knows the stack of the thread
/// that started it (`zend_call_stack_init`), so only that thread can run requests.
pub fn work(jobs: &Arc<dyn JobSource>, options: &WorkerOptions) {
    crate::signals::unblock_php_timers();

    if let Some(script) = &options.script {
        run_worker(jobs, script, options.max_memory);
    } else {
        while let Some(context) = jobs.recv() {
            run_request(context);
        }
    }
    #[cfg(feature = "otel")]
    crate::profile::thread_end();
    crate::slowlog::thread_end();
}

/// Makes `context` the request of this thread, for the next SAPI activation: the `served`-th
/// request of the worker, 0 for the run of the worker script outside of a request.
///
/// # Safety
///
/// `context` must stay alive and in place until [`uninstall`], or another `install`, after the
/// SAPI was deactivated.
unsafe fn install(context: &mut Context, served: u64) {
    trace::start(&context.info, served);
    crate::slowlog::request(served > 0);
    if context.info.queued_at != 0 {
        let waited = monotonic_ns().saturating_sub(context.info.queued_at);
        context.writer.set_queue_time(Duration::from_nanos(waited));
    }

    // SAFETY: `SG` is the SAPI globals of this thread, which runs one request at a time.
    unsafe {
        let globals = &mut *ext_php_rs_sapi_globals();
        let info = &context.info;
        let request = &mut globals.request_info;

        request.request_method = info.method.as_ptr();
        request.query_string = info.query_string.as_ptr().cast_mut();
        request.request_uri = info.request_uri.as_ptr().cast_mut();
        request.path_translated = info.script_filename.as_ptr().cast_mut();
        request.content_type = info.content_type.as_ref().map_or(ptr::null(), |c| c.as_ptr());
        request.content_length = info.content_length;
        request.proto_num = info.proto_num;
        // `sapi_activate` keeps the status of the previous request: the SAPI resets it, as CGI does.
        globals.sapi_headers.http_response_code = 200;

        // Fills `auth_user`, `auth_password` or `auth_digest` with request memory, freed when the
        // SAPI deactivates.
        if let Some(authorization) = &info.authorization {
            php_handle_auth_data(authorization.as_ptr());
        }

        globals.server_context = ptr::from_mut(context).cast();
    }
}

fn uninstall() {
    crate::slowlog::request(false);
    // SAFETY: the request ended, PHP does not use these pointers any more.
    unsafe {
        let globals = &mut *ext_php_rs_sapi_globals();
        let request = &mut globals.request_info;

        globals.server_context = ptr::null_mut();
        request.request_method = ptr::null();
        request.query_string = ptr::null_mut();
        request.request_uri = ptr::null_mut();
        request.path_translated = ptr::null_mut();
        request.content_type = ptr::null();
        request.cookie_data = ptr::null_mut();
        request.content_length = 0;
    }
}

/// Runs one request on this thread, with a full request start up and shut down.
fn run_request(mut context: Box<Context>) {
    let served = SERVED.get() + 1;
    SERVED.set(served);
    // SAFETY: `context` lives until `uninstall`, after `php_request_shutdown`.
    unsafe { install(&mut context, served) };

    // SAFETY: the request info and the server context of this thread are set.
    let started = trace::phase("startup", || {
        starting(|| try_catch(|| unsafe { php_request_startup() } == ZEND_RESULT_CODE_SUCCESS).unwrap_or(false))
    });

    if !started {
        tracing::error!("PHP request start up failed");
        context
            .writer
            .set_head(ResponseHead::status(StatusCode::SERVICE_UNAVAILABLE));
    } else if context.body.is_incomplete() {
        // PHP read the form data, which ended early: the script would take a part for the whole.
        context.writer.set_head(ResponseHead::status(StatusCode::BAD_REQUEST));
    } else {
        let script = context.info.script_filename.as_c_str();
        // A bailout (fatal error, `exit`) ends the script: the request still shuts down below.
        let _ = try_catch(AssertUnwindSafe(|| execute_script(script)));
    }

    // SAFETY: a request was started on this thread, or failed to start: both need the shut down.
    trace::phase("shutdown", || {
        let _ = try_catch(|| unsafe { php_request_shutdown(ptr::null_mut()) });
    });
    crate::log::flush();
    trace::finish();
    uninstall();
    crate::env::reset();

    context.writer.finish();
}

fn execute_script(script: &CStr) {
    let mut file_handle = zend_file_handle {
        handle: _zend_file_handle__bindgen_ty_1 { fp: ptr::null_mut() },
        filename: ptr::null_mut(),
        opened_path: ptr::null_mut(),
        type_: 0,
        primary_script: false,
        in_list: false,
        buf: ptr::null_mut(),
        len: 0,
    };

    // SAFETY: a request is started on this thread. `zend_destroy_file_handle` frees what
    // `zend_stream_init_filename` and the execution allocated in the handle.
    unsafe {
        zend_stream_init_filename(&raw mut file_handle, script.as_ptr());
        file_handle.primary_script = true;
        if lifecycle::check_primary_script(script) {
            php_execute_script(&raw mut file_handle);
        }
        zend_destroy_file_handle(&raw mut file_handle);
    }
}

/// The state of the worker script running on this thread.
struct WorkerState {
    jobs: Arc<dyn JobSource>,
    script: WorkerScript,
    /// The last request: the start of the script, then the last request served. The SAPI stays
    /// pointed at it between two requests, for the output of the script, which is logged.
    current: Box<Context>,
    /// A request is active for `current`: the start of the script, a request whose handler failed
    /// or the rest of the script once the server stops.
    active: bool,
    /// Requests served since the script started.
    served: u64,
    /// The INI entries the script changed before its first request, `(name, value)`: they stay,
    /// while the changes of a request end with it.
    boot_ini: Option<Vec<(Vec<u8>, Vec<u8>)>>,
    /// The index of the first shutdown function of the request: the ones before are the script's.
    shutdown_functions: zend_long,
    /// The queue closed: the server stops.
    closed: bool,
    max_memory: Option<u64>,
    /// The script used more than `max_memory`, or the server reloads: it starts again.
    recycled: bool,
    /// The generation of the jobs when the script started.
    generation: u64,
}

thread_local! {
    /// Requests served by this thread, without a worker script.
    static SERVED: Cell<u64> = const { Cell::new(0) };
    /// Taken out while `hyperphp_handle_request` runs, so a nested call finds nothing.
    static WORKER: Cell<Option<Box<WorkerState>>> = const { Cell::new(None) };
    /// A request taken by a worker script that ended to load the code again: the next one serves
    /// it.
    static PENDING: Cell<Option<Box<Context>>> = const { Cell::new(None) };
}

/// Runs the worker script, and starts it again when it ends, until the queue closes.
fn run_worker(jobs: &Arc<dyn JobSource>, script: &WorkerScript, max_memory: Option<u64>) {
    lifecycle::set_worker_thread(true);
    run_worker_script(jobs, script, max_memory);
    lifecycle::set_worker_thread(false);
}

fn run_worker_script(jobs: &Arc<dyn JobSource>, script: &WorkerScript, max_memory: Option<u64>) {
    loop {
        let started_at = Instant::now();
        let mut state = Box::new(WorkerState {
            jobs: jobs.clone(),
            script: script.clone(),
            current: boot_context(script),
            active: true,
            served: 0,
            boot_ini: None,
            shutdown_functions: 0,
            closed: false,
            max_memory,
            recycled: false,
            generation: jobs.generation(),
        });

        // SAFETY: the boot context lives in `state` until the SAPI deactivates for it, in
        // `hyperphp_handle_request` or in `php_request_shutdown` below.
        unsafe { install(&mut state.current, 0) };
        WORKER.set(Some(state));

        // SAFETY: the request info and the server context of this thread are set.
        let started = try_catch(|| unsafe { php_request_startup() } == ZEND_RESULT_CODE_SUCCESS).unwrap_or(false);

        if started {
            let _ = try_catch(AssertUnwindSafe(|| execute_script(&script.filename)));
        } else {
            tracing::error!("PHP request start up failed for the worker script");
        }

        let Some(mut state) = WORKER.take() else {
            tracing::error!("the worker script state is gone");
            return;
        };
        // The script returned after a request ended: the shut down needs one.
        // SAFETY: the script ended on this thread.
        if started && !state.active {
            unsafe { start_idle(&mut state) };
        }

        // SAFETY: the script request was started, or failed to start: both need the shut down.
        let _ = try_catch(|| unsafe { php_request_shutdown(ptr::null_mut()) });
        // A request the script ended with a fatal error.
        crate::log::flush();
        trace::finish();
        uninstall();
        crate::env::reset();
        lifecycle::worker_script_end();
        state.current.writer.finish();

        // A script that fails before its first request never sees the queue close: check it.
        if state.closed || jobs.closed() {
            return;
        }

        if !state.recycled {
            tracing::warn!("the worker script stopped, starting it again");
        }
        if state.served == 0 && started_at.elapsed() < MIN_WORKER_LIFETIME {
            let restart_at = Instant::now() + MIN_WORKER_LIFETIME;
            while Instant::now() < restart_at {
                if jobs.closed() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// The request the worker script starts in: no client, its output is logged.
fn boot_context(script: &WorkerScript) -> Box<Context> {
    let mut server_vars = ServerVars::with_capacity(8);
    server_vars.push(
        b"SERVER_SOFTWARE",
        concat!("hyperphp/", env!("CARGO_PKG_VERSION")).as_bytes(),
    );
    server_vars.push(b"REQUEST_METHOD", b"GET");
    server_vars.push(b"REQUEST_URI", script.name.as_bytes());
    server_vars.push(b"DOCUMENT_ROOT", script.document_root.as_bytes());
    server_vars.push(b"SCRIPT_FILENAME", script.filename.as_bytes());
    server_vars.push(b"SCRIPT_NAME", script.name.as_bytes());
    server_vars.push(b"PHP_SELF", script.name.as_bytes());

    Box::new(Context {
        info: RequestInfo {
            method: c"GET".to_owned(),
            request_uri: CString::new(script.name.as_str()).unwrap_or_default(),
            query_string: CString::default(),
            script_filename: script.filename.clone(),
            content_type: None,
            content_length: 0,
            cookie: None,
            authorization: None,
            proto_num: 1100,
            request_time: std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64()),
            head_only: false,
            queued_at: 0,
            trace: None,
        },
        server_vars,
        body: RequestBody::Empty,
        writer: ResponseWriter::log(),
    })
}

/// Puts back the INI entries as the script left them before its first request, as
/// `php_request_shutdown` puts them back as the php.ini sets them.
///
/// # Safety
///
/// A request must be active on this thread.
unsafe fn restore_ini(boot_ini: &mut Option<Vec<(Vec<u8>, Vec<u8>)>>) {
    // SAFETY: guaranteed by the caller. `modified_ini_directives` holds `zend_ini_entry` pointers.
    unsafe {
        if boot_ini.is_none() {
            let modified = (*ext_php_rs_executor_globals()).modified_ini_directives;
            *boot_ini = Some(
                modified
                    .as_ref()
                    .map(|modified| {
                        modified
                            .values()
                            .filter_map(|entry| {
                                let entry = entry.value.ptr.cast::<zend_ini_entry>().as_ref()?;
                                let name = entry.name.as_ref()?;
                                let value = entry.value.as_ref()?;
                                Some((name.as_bytes().to_vec(), value.as_bytes().to_vec()))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            );
        }

        zend_ini_deactivate();

        for (name, value) in boot_ini.iter().flatten() {
            let Ok(name) = std::str::from_utf8(name) else {
                continue;
            };
            // The script called `session_set_save_handler()`.
            let user_handler = name == "session.save_handler" && value == b"user";
            if user_handler {
                hyperphp_session_allow_user_handler(true);
            }
            let mut name = ZendStr::new(name, false);
            zend_alter_ini_entry_chars(
                name.as_mut_ptr(),
                value.as_ptr().cast(),
                value.len(),
                PHP_INI_USER as i32,
                ZEND_INI_STAGE_RUNTIME as i32,
            );
            if user_handler {
                hyperphp_session_allow_user_handler(false);
            }
        }
    }
}

/// Sends the response of the request the SAPI is active for. The output written afterwards is
/// logged. Returns `false` when PHP code it runs (output handlers, `header_register_callback()`)
/// fails: the response is not ended.
///
/// # Safety
///
/// A request must be active on this thread, for `context`.
unsafe fn finish(context: &mut Context) -> bool {
    // SAFETY: guaranteed by the caller.
    unsafe {
        let _ = try_catch(|| php_output_end_all());
        if failed() {
            return false;
        }
        let _ = try_catch(|| {
            if (*ext_php_rs_sapi_globals()).headers_sent == Default::default() {
                sapi_send_headers();
            }
        });
        if failed() {
            return false;
        }
    }
    context.writer.finish();
    true
}

/// PHP code that just ran hit a fatal error, or left an exception.
fn failed() -> bool {
    // SAFETY: the executor globals of this thread, which runs PHP.
    lifecycle::bailed_out() || unsafe { !(*ext_php_rs_executor_globals()).exception.is_null() }
}

/// Answers 500, unless the head of the response is sent already.
///
/// # Safety
///
/// A request must be active on this thread.
unsafe fn set_failed_status() {
    // SAFETY: guaranteed by the caller.
    unsafe {
        let globals = &mut *ext_php_rs_sapi_globals();
        if globals.headers_sent == Default::default() {
            globals.sapi_headers.http_response_code = 500;
        }
    }
}

/// Runs the shutdown functions of the request of `state.current`, sends its response and ends it.
/// Returns `false` when PHP code it runs fails: the request stays active when its response is not
/// sent, as when the handler fails.
///
/// # Safety
///
/// A request of the worker script is active on this thread, for `state.current`.
unsafe fn complete_request(state: &mut WorkerState) -> bool {
    // SAFETY: guaranteed by the caller.
    unsafe {
        // The ones of the boot are the script's.
        if state.served > 0 {
            hyperphp_shutdown_functions_run(state.shutdown_functions);
        }
        if failed() || !finish(&mut state.current) {
            // `exit()` in a shutdown function is not an error.
            let exception = (*ext_php_rs_executor_globals()).exception;
            if exception.is_null() || !zend_is_unwind_exit(exception) {
                set_failed_status();
            }
            return false;
        }
        end_request(state);
    }
    !failed()
}

/// Goes back to the script after [`complete_request`] failed: with the exception, or by ending it
/// after a fatal error.
///
/// # Safety
///
/// Called by `hyperphp_handle_request()`, whose frame has nothing left to drop.
unsafe fn give_up(state: Box<WorkerState>) -> bool {
    WORKER.set(Some(state));
    if lifecycle::bailed_out() {
        // SAFETY: guaranteed by the caller. The script ends, its request shuts down, then it starts
        // again.
        unsafe { bailout() };
    }
    true
}

/// Ends the request of `state.current`, once its response is sent.
///
/// # Safety
///
/// A request of the worker script is active on this thread, for `state.current`.
unsafe fn end_request(state: &mut WorkerState) {
    // SAFETY: guaranteed by the caller.
    trace::phase("shutdown", || unsafe {
        lifecycle::worker_request_shutdown();
        let _ = try_catch(AssertUnwindSafe(|| restore_ini(&mut state.boot_ini)));
    });
    crate::log::flush();
    trace::finish();
    crate::slowlog::request(false);
    state.active = false;
}

/// Starts a request with no client for the rest of the script: its output is logged, and
/// `php_request_shutdown` ends it.
///
/// # Safety
///
/// The worker script runs on this thread, between two requests.
unsafe fn start_idle(state: &mut WorkerState) {
    state.current = boot_context(&state.script);
    // SAFETY: guaranteed by the caller. `state.current` lives until the end of the script.
    unsafe {
        install(&mut state.current, 0);
        lifecycle::worker_request_startup();
    }
    state.active = true;
}

/// `hyperphp_handle_request()`: waits for the next request, runs `handler` for it, sends the
/// response and ends the request. Returns `false` once the server stops.
///
/// When `handler` throws or fails, the request stays open: PHP writes the error into it, as it
/// would for a script, and the script ends unless it catches the exception.
pub fn handle_request(handler: &ZendCallable) -> bool {
    let Some(mut state) = WORKER.take() else {
        tracing::error!("hyperphp_handle_request() is only available in a worker script, outside of a request");
        return false;
    };

    // The start of the script, or a request whose handler threw and the script caught it.
    if state.active {
        // SAFETY: a request is active on this thread, for `state.current`.
        unsafe {
            if !complete_request(&mut state) {
                return give_up(state);
            }
        }
    }

    loop {
        // Waiting is not running: the time limit only covers the requests.
        // SAFETY: the worker script runs on this thread.
        unsafe { zend_unset_timeout() };

        if state.jobs.generation() != state.generation {
            tracing::info!("reloading the worker script");
            state.recycled = true;
            // SAFETY: the worker script runs on this thread, between two requests.
            unsafe { start_idle(&mut state) };
            WORKER.set(Some(state));
            return false;
        }

        if state.served > 0
            && let Some(max) = state.max_memory
        {
            // SAFETY: the worker script runs on this thread, between two requests.
            let used = unsafe { ext_php_rs::ffi::zend_memory_usage(false) } as u64;
            if used > max {
                tracing::info!(
                    "the worker script uses {} MiB after {} requests, above the {} MiB of max_memory: starting it again",
                    used >> 20,
                    state.served,
                    max >> 20
                );
                state.recycled = true;
                // SAFETY: the worker script runs on this thread, between two requests.
                unsafe { start_idle(&mut state) };
                WORKER.set(Some(state));
                return false;
            }
        }

        let pending = PENDING.take();
        let taken = pending.is_none();
        let Some(context) = pending.or_else(|| state.jobs.recv()) else {
            state.closed = true;
            // SAFETY: the worker script runs on this thread, between two requests.
            unsafe { start_idle(&mut state) };
            WORKER.set(Some(state));
            return false;
        };

        // The server reloaded while this worker waited: the request goes to the script started
        // again.
        if taken && state.jobs.generation() != state.generation {
            tracing::info!("reloading the worker script");
            PENDING.set(Some(context));
            state.recycled = true;
            // SAFETY: the worker script runs on this thread, between two requests.
            unsafe { start_idle(&mut state) };
            WORKER.set(Some(state));
            return false;
        }

        state.served += 1;
        // The SAPI ended the previous request: nothing points to it any more once the new one is
        // installed.
        state.current = context;

        // SAFETY: the worker script runs on this thread, between two requests. `state.current`
        // lives until the next call or the end of the script.
        let started = unsafe {
            state.shutdown_functions = hyperphp_shutdown_functions_next();
            install(&mut state.current, state.served);
            trace::phase("startup", || starting(|| lifecycle::worker_request_startup()))
        };
        state.active = true;

        if !started {
            // The engine cannot run the script after a bailout: end it, its request shuts down.
            state
                .current
                .writer
                .set_head(ResponseHead::status(StatusCode::INTERNAL_SERVER_ERROR));
            WORKER.set(Some(state));
            // SAFETY: nothing of this frame needs a destructor any more.
            unsafe { bailout() };
        }

        if state.current.body.is_incomplete() {
            // PHP read the form data, which ended early: the handler would take a part for the
            // whole.
            state
                .current
                .writer
                .set_head(ResponseHead::status(StatusCode::BAD_REQUEST));
            // SAFETY: the request of `state.current` is active on this thread.
            unsafe {
                if !complete_request(&mut state) {
                    return give_up(state);
                }
            }
            continue;
        }

        break;
    }

    // SAFETY: the request of `state.current` is active on this thread.
    unsafe {
        let limit = zend_ini_long(c"max_execution_time".as_ptr(), 18, Default::default());
        if limit > 0 {
            zend_set_timeout(limit, false);
        }
    }

    // A fatal error in the handler jumps out of it: catch it to set the status, then go on with
    // it.
    let result = try_catch(AssertUnwindSafe(|| handler.try_call(vec![])));

    // SAFETY: the request of `state.current` is active on this thread.
    let failed = unsafe {
        let exception = (*ext_php_rs_executor_globals()).exception;
        // `exit()` throws `UnwindExit`: the script ends, but the request did not fail.
        result.is_err() || (!exception.is_null() && !zend_is_unwind_exit(exception))
    };

    if failed {
        // SAFETY: the request of `state.current` is active on this thread.
        unsafe { set_failed_status() };
    } else if result.as_ref().is_ok_and(Result::is_ok) {
        drop(result);
        // SAFETY: the request of `state.current` is active on this thread. This frame has nothing
        // left to drop.
        unsafe {
            if !complete_request(&mut state) {
                return give_up(state);
            }
        }
        WORKER.set(Some(state));
        return true;
    }

    let bailed_out = result.is_err();
    drop(result);
    WORKER.set(Some(state));

    if bailed_out {
        // SAFETY: nothing of this frame needs a destructor any more: the state is back in its
        // thread local and the result dropped. The script ends, its request shuts down and sends
        // the response, then the script starts again.
        unsafe { bailout() };
    }

    true
}
