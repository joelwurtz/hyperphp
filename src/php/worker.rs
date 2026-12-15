//! A PHP worker: a thread that takes requests from the queue and runs them one after the other.
//!
//! In classic mode, each request is a full request start up and shut down, as with php-fpm. In
//! worker mode, the worker script runs once and serves the requests itself, through
//! `hyperphp_handle_request()`: the state it builds (a booted framework) stays from one request to
//! the next.

use parking_lot::Mutex;

use crate::ipc::{self, Conn};
use std::{
    cell::Cell,
    ffi::{CStr, CString},
    panic::AssertUnwindSafe,
    ptr,
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant},
};

use ext_php_rs::{
    embed::PhpThreadGuard,
    ffi::{
        _zend_file_handle__bindgen_ty_1, PHP_INI_USER, ZEND_INI_STAGE_RUNTIME, ZEND_RESULT_CODE_SUCCESS,
        ext_php_rs_executor_globals, ext_php_rs_sapi_globals, php_execute_script, php_handle_auth_data,
        php_output_activate, php_output_deactivate, php_output_end_all, php_request_shutdown, php_request_startup,
        sapi_activate, sapi_deactivate_destroy, sapi_deactivate_module, sapi_send_headers, zend_activate_auto_globals,
        zend_alter_ini_entry_chars, zend_destroy_file_handle, zend_file_handle, zend_ini_deactivate, zend_ini_entry,
        zend_ini_long, zend_is_auto_global_str, zend_is_unwind_exit, zend_set_timeout, zend_stream_init_filename,
        zend_unset_timeout,
    },
    types::{ZendCallable, ZendStr},
    zend::{bailout, try_catch},
};
use http::StatusCode;

use super::{
    request::{Job, RequestBody, RequestInfo, ResponseHead, ResponseWriter, ServerVars},
    sapi::Context,
};

/// A worker script that stops before it served a request fails to boot: wait that long before
/// starting it again.
const MIN_WORKER_LIFETIME: Duration = Duration::from_secs(1);

/// What the workers run.
pub struct WorkerOptions {
    /// The worker script, in worker mode.
    pub script: Option<WorkerScript>,
}

pub struct WorkerScript {
    pub filename: CString,
    pub path: std::path::PathBuf,
    /// URL path of the script.
    pub name: String,
    pub document_root: String,
}

/// Where a worker takes its requests.
#[derive(Clone)]
pub enum Jobs {
    /// The queue of the HTTP threads of this process.
    Local(flume::Receiver<Job>),
    /// The master, from a worker process.
    Remote(Arc<Mutex<Conn>>),
}

impl Jobs {
    /// The next request, `None` once the server stops.
    fn recv(&self) -> Option<Box<Context>> {
        match self {
            Self::Local(jobs) => {
                let Job {
                    info,
                    server_vars,
                    body,
                    respond,
                } = jobs.recv().ok()?;

                Some(Box::new(Context {
                    writer: ResponseWriter::new(respond, info.head_only),
                    info,
                    server_vars,
                    body,
                }))
            }
            Self::Remote(conn) => {
                let (info, server_vars, buffered, more) = {
                    let mut conn = conn.lock();
                    let request = match conn.recv() {
                        Ok((ipc::REQUEST, request)) => ipc::decode_request(&request),
                        Ok((tag, _)) => Err(std::io::Error::other(format!("unexpected frame {tag}"))),
                        Err(err) => Err(err),
                    };
                    let request = match request {
                        Ok(request) => request,
                        // The master is gone, or retires this worker.
                        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return None,
                        Err(err) => {
                            tracing::error!("cannot read a request from the master: {err}");
                            return None;
                        }
                    };
                    conn.request_open = true;
                    request
                };

                Some(Box::new(Context {
                    writer: ResponseWriter::remote(conn.clone(), info.head_only),
                    info,
                    server_vars,
                    body: RequestBody::Remote {
                        buffered,
                        conn: conn.clone(),
                        more,
                    },
                }))
            }
        }
    }
}

/// Starts `count` workers on new threads. Needs a thread safe PHP.
pub fn spawn(
    count: usize,
    jobs: &flume::Receiver<Job>,
    options: &Arc<WorkerOptions>,
) -> std::io::Result<Vec<JoinHandle<()>>> {
    (0..count)
        .map(|id| {
            let jobs = Jobs::Local(jobs.clone());
            let options = options.clone();

            std::thread::Builder::new().name(format!("php-{id}")).spawn(move || {
                let _thread = PhpThreadGuard::new();
                work(&jobs, &options);
            })
        })
        .collect()
}

/// Runs the requests of `jobs` on this thread, until the server stops.
///
/// The thread must have its PHP globals: the thread that started PHP, or a thread with a
/// [`PhpThreadGuard`] with a thread safe PHP. Without ZTS, PHP only knows the stack of the thread
/// that started it (`zend_call_stack_init`), so only that thread can run requests.
pub fn work(jobs: &Jobs, options: &WorkerOptions) {
    crate::signals::unblock(&crate::signals::PHP_TIMERS);

    if let Some(script) = &options.script {
        return run_worker(jobs, script);
    }

    while let Some(context) = jobs.recv() {
        run_request(context);
    }
}

/// Makes `context` the request of this thread, for the next SAPI activation.
///
/// # Safety
///
/// `context` must stay alive and in place until [`uninstall`], or another `install`, after the
/// SAPI was deactivated.
unsafe fn install(context: &mut Context) {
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
    // SAFETY: `context` lives until `uninstall`, after `php_request_shutdown`.
    unsafe { install(&mut context) };

    // SAFETY: the request info and the server context of this thread are set.
    let started = try_catch(|| unsafe { php_request_startup() } == ZEND_RESULT_CODE_SUCCESS).unwrap_or(false);

    if started {
        let script = context.info.script_filename.as_c_str();
        // A bailout (fatal error, `exit`) ends the script: the request still shuts down below.
        let _ = try_catch(AssertUnwindSafe(|| execute_script(script)));
    } else {
        tracing::error!("PHP request start up failed");
        context
            .writer
            .set_head(ResponseHead::status(StatusCode::SERVICE_UNAVAILABLE));
    }

    // SAFETY: a request was started on this thread, or failed to start: both need the shut down.
    let _ = try_catch(|| unsafe { php_request_shutdown(ptr::null_mut()) });
    uninstall();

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
        php_execute_script(&raw mut file_handle);
        zend_destroy_file_handle(&raw mut file_handle);
    }
}

/// The state of the worker script running on this thread.
struct WorkerState {
    jobs: Jobs,
    /// The request the SAPI is active for: the start of the script, then the last request served.
    current: Box<Context>,
    /// Requests served since the script started.
    served: u64,
    /// The INI entries the script changed before its first request, `(name, value)`: they stay,
    /// while the changes of a request end with it.
    boot_ini: Option<Vec<(Vec<u8>, Vec<u8>)>>,
    /// The queue closed: the server stops.
    closed: bool,
}

thread_local! {
    /// Taken out while `hyperphp_handle_request` runs, so a nested call finds nothing.
    static WORKER: Cell<Option<Box<WorkerState>>> = const { Cell::new(None) };
}

/// Runs the worker script, and starts it again when it ends, until the queue closes.
fn run_worker(jobs: &Jobs, script: &WorkerScript) {
    loop {
        let started_at = Instant::now();
        let mut state = Box::new(WorkerState {
            jobs: jobs.clone(),
            current: boot_context(script),
            served: 0,
            boot_ini: None,
            closed: false,
        });

        // SAFETY: the boot context lives in `state` until the SAPI deactivates for it, in
        // `hyperphp_handle_request` or in `php_request_shutdown` below.
        unsafe { install(&mut state.current) };
        WORKER.set(Some(state));

        // SAFETY: the request info and the server context of this thread are set.
        let started = try_catch(|| unsafe { php_request_startup() } == ZEND_RESULT_CODE_SUCCESS).unwrap_or(false);

        if started {
            let _ = try_catch(AssertUnwindSafe(|| execute_script(&script.filename)));
        } else {
            tracing::error!("PHP request start up failed for the worker script");
        }

        // SAFETY: the script request was started, or failed to start: both need the shut down.
        let _ = try_catch(|| unsafe { php_request_shutdown(ptr::null_mut()) });
        uninstall();

        let Some(mut state) = WORKER.take() else {
            tracing::error!("the worker script state is gone");
            return;
        };
        state.current.writer.finish();

        if state.closed {
            return;
        }

        tracing::warn!("the worker script stopped, starting it again");
        if state.served == 0 && started_at.elapsed() < MIN_WORKER_LIFETIME {
            std::thread::sleep(MIN_WORKER_LIFETIME);
        }
    }
}

/// The request the worker script starts in: no client, its output is logged.
fn boot_context(script: &WorkerScript) -> Box<Context> {
    let mut server_vars = ServerVars::with_capacity(6);
    server_vars.push(
        b"SERVER_SOFTWARE",
        concat!("hyperphp/", env!("CARGO_PKG_VERSION")).as_bytes(),
    );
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
            let mut name = ZendStr::new(name, false);
            zend_alter_ini_entry_chars(
                name.as_mut_ptr(),
                value.as_ptr().cast(),
                value.len(),
                PHP_INI_USER as i32,
                ZEND_INI_STAGE_RUNTIME as i32,
            );
        }
    }
}

/// Sends the response of the request the SAPI is active for. The output written afterwards is
/// logged.
///
/// # Safety
///
/// A request must be active on this thread, for `context`.
unsafe fn finish(context: &mut Context) {
    // SAFETY: guaranteed by the caller.
    unsafe {
        let _ = try_catch(|| php_output_end_all());
        if (*ext_php_rs_sapi_globals()).headers_sent == 0 {
            sapi_send_headers();
        }
    }
    context.writer.finish();
}

/// `hyperphp_handle_request()`: waits for the next request, runs `handler` for it and sends the
/// response. Returns `false` once the server stops.
///
/// When `handler` throws or fails, the response stays open: PHP writes the error into it, as it
/// would for a script, and the script ends unless it catches the exception.
pub fn handle_request(handler: &ZendCallable) -> bool {
    let Some(mut state) = WORKER.take() else {
        tracing::error!("hyperphp_handle_request() is only available in a worker script, outside of a request");
        return false;
    };

    // SAFETY: a request is active on this thread, for `state.current`: the start of the script, or
    // the previous request when the script caught what its handler threw.
    unsafe {
        finish(&mut state.current);
        // Waiting is not running: the time limit only covers the requests.
        zend_unset_timeout();
    }

    let Some(context) = state.jobs.recv() else {
        state.closed = true;
        WORKER.set(Some(state));
        return false;
    };

    state.served += 1;

    // Ends the previous request, then activates the SAPI for this one, as `php_request_shutdown`
    // and `php_request_startup` do for the output, the SAPI and the superglobals, without touching
    // the state of the script.
    // SAFETY: a request is active on this thread. The previous context stays alive until the SAPI
    // deactivated for it (which reads the rest of its body), the new one until the next call or
    // the end of the script.
    unsafe {
        php_output_deactivate();
        sapi_deactivate_module();
        sapi_deactivate_destroy();
        restore_ini(&mut state.boot_ini);

        state.current = context;
        install(&mut state.current);

        php_output_activate();
        sapi_activate();
        zend_activate_auto_globals();
        // `$_SERVER` and `$_REQUEST` are only built when the code using them is compiled, which
        // the script did already: build them for this request.
        zend_is_auto_global_str(c"_SERVER".as_ptr(), 7);
        zend_is_auto_global_str(c"_REQUEST".as_ptr(), 8);

        let limit = zend_ini_long(c"max_execution_time".as_ptr(), 18, 0);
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
        unsafe {
            let globals = &mut *ext_php_rs_sapi_globals();
            if globals.headers_sent == 0 {
                globals.sapi_headers.http_response_code = 500;
            }
        }
    } else if result.as_ref().is_ok_and(Result::is_ok) {
        // SAFETY: the request of `state.current` is active on this thread.
        unsafe { finish(&mut state.current) };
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
