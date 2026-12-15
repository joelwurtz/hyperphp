//! A PHP worker: a thread that takes requests from the queue and runs them one after the other,
//! with a full request start up and shut down each time, as php-fpm does.

use std::{
    ffi::CStr,
    panic::AssertUnwindSafe,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread::JoinHandle,
};

use ext_php_rs::{
    embed::PhpThreadGuard,
    ffi::{
        _zend_file_handle__bindgen_ty_1, ZEND_RESULT_CODE_SUCCESS, ext_php_rs_sapi_globals, php_execute_script,
        php_handle_auth_data, php_request_shutdown, php_request_startup, zend_destroy_file_handle, zend_file_handle,
        zend_stream_init_filename,
    },
    zend::try_catch,
};
use http::StatusCode;

use super::{
    request::{Job, ResponseHead, ResponseWriter},
    sapi::Context,
};

/// Called by the workers.
pub struct WorkerHooks {
    /// Requests a worker serves before it stops (0: no limit).
    pub max_requests: u64,
    /// Called once by a worker that reached `max_requests`.
    pub on_max_requests: Box<dyn Fn() + Send + Sync>,
    pub served: AtomicU64,
}

/// Starts `count` workers on new threads. Needs a thread safe PHP.
pub fn spawn(
    count: usize,
    jobs: flume::Receiver<Job>,
    hooks: Arc<WorkerHooks>,
) -> std::io::Result<Vec<JoinHandle<()>>> {
    (0..count)
        .map(|id| {
            let jobs = jobs.clone();
            let hooks = hooks.clone();

            std::thread::Builder::new().name(format!("php-{id}")).spawn(move || {
                let _thread = PhpThreadGuard::new();
                work(&jobs, &hooks);
            })
        })
        .collect()
}

/// Runs the requests of the queue on this thread, until the queue closes.
///
/// The thread must have its PHP globals: the thread that started PHP, or a thread with a
/// [`PhpThreadGuard`] with a thread safe PHP. Without ZTS, PHP only knows the stack of the thread
/// that started it (`zend_call_stack_init`), so only that thread can run requests.
pub fn work(jobs: &flume::Receiver<Job>, hooks: &WorkerHooks) {
    crate::signals::unblock(&crate::signals::PHP_TIMERS);
    let mut served = 0;

    // Serves until the queue closes: requests queued after `max_requests` still get an answer.
    while let Ok(job) = jobs.recv() {
        served += 1;

        // Before the request frees its slot: the server must not take a new connection then.
        if served == hooks.max_requests {
            (hooks.on_max_requests)();
        }

        run_request(job);
        hooks.served.fetch_add(1, Ordering::Relaxed);
    }
}

/// Runs one request on this thread.
pub fn run_request(job: Job) {
    let Job {
        info,
        server_vars,
        body,
        respond,
        permit,
    } = job;
    let head_only = info.head_only;
    let mut context = Box::new(Context {
        writer: ResponseWriter::new(respond, head_only),
        info,
        server_vars,
        body,
    });

    // SAFETY: `SG` is the SAPI globals of this thread, which runs no other request. The strings
    // and `context` live until the pointers are reset below, after `php_request_shutdown`.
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

        // Fills `auth_user`, `auth_password` or `auth_digest` with request memory, freed by
        // `php_request_shutdown`.
        if let Some(authorization) = &info.authorization {
            php_handle_auth_data(authorization.as_ptr());
        }

        globals.server_context = (&raw mut *context).cast();
    }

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

    let Context { writer, .. } = *context;
    writer.finish();
    drop(permit);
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
