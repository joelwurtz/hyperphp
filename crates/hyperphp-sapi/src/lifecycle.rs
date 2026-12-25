//! The start and the end of a request of a worker script: `php_request_startup` and
//! `php_request_shutdown`, without what would end the state of the script.
//!
//! Also what both kinds of requests need around them: the script opened as php-fpm opens it, the
//! client that went away, the request body that ended early.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::{CStr, c_void},
    ptr,
    sync::OnceLock,
};

use ext_php_rs::{
    ffi::{
        IS_ARRAY, IS_REFERENCE, IS_UNDEF, PHP_CONNECTION_ABORTED, PHP_CONNECTION_NORMAL, PHP_OUTPUT_HANDLER_STDFLAGS,
        PHP_VERSION, TRACK_VARS_FILES, ext_php_rs_compiler_globals, ext_php_rs_executor_globals,
        ext_php_rs_output_activated, ext_php_rs_process_globals, ext_php_rs_sapi_globals, module_registry,
        php_file_le_stream, php_handle_aborted_connection, php_output_activate, php_output_deactivate,
        php_output_end_all, php_output_set_implicit_flush, php_output_start_user, php_output_write, php_stream,
        sapi_activate, sapi_add_header_ex, sapi_deactivate_destroy, sapi_deactivate_module, zend_array,
        zend_auto_global, zend_empty_array, zend_hash_find, zend_hash_index_find, zend_hash_str_del,
        zend_hash_str_find, zend_ini_string_ex, zend_list_delete, zend_module_entry, zend_resource, zend_string, zval,
    },
    types::Zval,
    zend::try_catch,
};

use crate::ffi::{hyperphp_basic_request_reset, hyperphp_session_reset, hyperphp_stream_truncate};

/// Modules whose request state lives in their own globals: ended and started again with each
/// request of a worker.
const RELOADED_MODULES: &[&CStr] = &[c"filter"];

thread_local! {
    /// The thread runs a worker script.
    static WORKER: Cell<bool> = const { Cell::new(false) };
    /// The session extension is not built in: its module is ended and started again instead.
    static RELOAD_SESSION: Cell<bool> = const { Cell::new(false) };
    /// Request bodies a `php://input` stream of the script still reads, by resource handle.
    static KEPT_BODIES: RefCell<HashMap<u64, usize>> = RefCell::new(HashMap::new());
}

/// Mirrors `php_stream_input_t` (`ext/standard/php_fopen_wrapper.c`): the state of a
/// `php://input` stream.
#[repr(C)]
struct StreamInput {
    body: *mut php_stream,
    position: i64,
}

/// The thread runs a worker script, or no longer does.
pub(crate) fn set_worker_thread(worker: bool) {
    WORKER.set(worker);
    crate::env::set_worker_thread(worker);
}

/// The bytes of a `zend_string`.
///
/// # Safety
///
/// `string` is null or a valid `zend_string`.
unsafe fn bytes<'a>(string: *const zend_string) -> &'a [u8] {
    // SAFETY: guaranteed by the caller: `len` bytes follow `val`.
    unsafe {
        string
            .as_ref()
            .map_or(&[], |s| std::slice::from_raw_parts(s.val.as_ptr().cast(), s.len))
    }
}

/// The `zval` pointers a hash table holds (`IS_PTR` values).
///
/// # Safety
///
/// `table` is a valid hash table, not changed while the pointers are used.
unsafe fn pointers<'a, T>(table: *const zend_array) -> impl Iterator<Item = *mut T> + 'a {
    // SAFETY: guaranteed by the caller.
    unsafe { table.as_ref() }
        .into_iter()
        .flat_map(|table| table.values().map(|zv| unsafe { zv.value.ptr }.cast::<T>()))
}

/// The module `name` of the registry.
///
/// # Safety
///
/// PHP is started.
unsafe fn module(name: &CStr) -> Option<&'static mut zend_module_entry> {
    // SAFETY: guaranteed by the caller. The registry holds `zend_module_entry` pointers.
    unsafe {
        zend_hash_str_find(&raw const module_registry, name.as_ptr(), name.count_bytes())
            .as_ref()
            .and_then(|zv| zv.value.ptr.cast::<zend_module_entry>().as_mut())
    }
}

/// The modules to end and start again with each request.
fn reloaded_modules() -> impl Iterator<Item = &'static CStr> {
    let session = RELOAD_SESSION.get().then_some(c"session");
    RELOADED_MODULES.iter().copied().chain(session)
}

/// Starts a request of the worker script, once its request info and server context are set.
/// Returns `false` when it fails.
///
/// # Safety
///
/// The worker script runs on this thread, between two requests.
pub(crate) unsafe fn worker_request_startup() -> bool {
    // SAFETY: guaranteed by the caller.
    unsafe {
        let executor = &mut *ext_php_rs_executor_globals();
        // The error handler of the script would run for the errors of the request (too many
        // input variables...), before the script can handle them.
        let error_handler = ptr::read(&raw const executor.user_error_handler);
        executor.user_error_handler.u1.type_info = IS_UNDEF;

        let started = try_catch(|| {
            // The output layer of the time between two requests.
            if ext_php_rs_output_activated() {
                php_output_deactivate();
            }
            php_output_activate();

            let core = &mut *ext_php_rs_process_globals();
            core.header_is_being_sent = Default::default();
            core.connection_status = PHP_CONNECTION_NORMAL as _;

            sapi_activate();

            if core.expose_php != Default::default() {
                static HEADER: OnceLock<String> = OnceLock::new();
                let header = HEADER.get_or_init(|| {
                    let version = CStr::from_bytes_with_nul(PHP_VERSION).map_or("", |v| v.to_str().unwrap_or_default());
                    format!("X-Powered-By: PHP/{version}")
                });
                // PHP copies the header (`duplicate`).
                sapi_add_header_ex(header.as_ptr().cast_mut().cast(), header.len(), true, true);
            }

            start_output_handler(core.output_buffering, core.implicit_flush != Default::default());
            reset_super_globals();

            for name in reloaded_modules() {
                if let Some(module) = module(name)
                    && let Some(startup) = module.request_startup_func
                {
                    startup(module.type_.into(), module.module_number);
                }
            }
        })
        .is_ok();

        executor.user_error_handler = error_handler;
        started
    }
}

/// `output_handler`, `output_buffering` or `implicit_flush`, as `php_request_startup` starts them.
///
/// # Safety
///
/// The output layer of the request is active.
unsafe fn start_output_handler(output_buffering: i64, implicit_flush: bool) {
    // SAFETY: guaranteed by the caller.
    unsafe {
        let name = c"output_handler";
        let handler = zend_ini_string_ex(
            name.as_ptr().cast_mut(),
            name.count_bytes(),
            // `int` before PHP 8.6, `bool` after.
            Default::default(),
            ptr::null_mut(),
        );
        if let Some(handler) = handler.as_ref().map(|h| CStr::from_ptr(h)).filter(|h| !h.is_empty()) {
            let mut zval = Zval::new();
            let _ = zval.set_string(&handler.to_string_lossy(), false);
            php_output_start_user(ptr::from_mut(&mut zval).cast(), 0, PHP_OUTPUT_HANDLER_STDFLAGS as i32);
        } else if output_buffering != 0 {
            let size = if output_buffering > 1 {
                output_buffering as usize
            } else {
                0
            };
            php_output_start_user(ptr::null_mut(), size, PHP_OUTPUT_HANDLER_STDFLAGS as i32);
        } else if implicit_flush {
            php_output_set_implicit_flush(1);
        }
    }
}

/// Builds the superglobals of the new request, except `$_ENV`, which stays.
///
/// # Safety
///
/// The SAPI is active for the new request.
unsafe fn reset_super_globals() {
    // SAFETY: guaranteed by the caller.
    unsafe {
        // The others are replaced when built again, `$_FILES` would be kept.
        let files = &mut (*ext_php_rs_process_globals()).http_globals[TRACK_VARS_FILES as usize];
        drop(ptr::read(ptr::from_mut(files).cast::<Zval>()));
        files.u1.type_info = IS_UNDEF;

        let symbols = &raw const (*ext_php_rs_executor_globals()).symbol_table;
        for global in pointers::<zend_auto_global>((*ext_php_rs_compiler_globals()).auto_globals) {
            let global = &mut *global;
            let name = global.name;
            let build = || global.auto_global_callback.is_some_and(|callback| callback(name));
            global.armed = match bytes(name) {
                b"_ENV" => continue,
                b"_SERVER" => build(),
                // `$GLOBALS` is the script's. `$_REQUEST` is built again when the script uses it
                // already, otherwise when it compiles code using it.
                b"_REQUEST" if global.jit => {
                    if zend_hash_find(symbols, name).is_null() {
                        continue;
                    }
                    build()
                }
                _ if global.jit => continue,
                _ if global.auto_global_callback.is_some() => build(),
                // `$_SESSION`
                _ => false,
            };
        }
    }
}

/// Ends the request of the worker script once its response is sent: its output layer, session,
/// superglobals, request body and uploaded files. The script itself stays.
///
/// # Safety
///
/// A request of the worker script is active on this thread.
pub(crate) unsafe fn worker_request_shutdown() {
    // SAFETY: guaranteed by the caller.
    unsafe {
        let _ = try_catch(|| php_output_end_all());

        // Without the session extension built in, its module ends below instead.
        let _ = try_catch(|| {
            if !hyperphp_session_reset() {
                RELOAD_SESSION.set(true);
            }
        });

        for name in reloaded_modules() {
            if let Some(module) = module(name)
                && let Some(shutdown) = module.request_shutdown_func
            {
                let _ = try_catch(|| shutdown(module.type_.into(), module.module_number));
            }
        }

        let _ = try_catch(|| php_output_deactivate());
        hyperphp_basic_request_reset();
        crate::env::reset();

        let sapi = &mut *ext_php_rs_sapi_globals();
        // The SAPI forgets the request body without closing it.
        let body = sapi.request_info.request_body;

        let _ = try_catch(|| {
            sapi_deactivate_module();
            sapi_deactivate_destroy();
        });
        // Freed without being cleared before PHP 8.6: `php_request_shutdown` would free them
        // again.
        sapi.request_info.content_type_dup = ptr::null_mut();
        sapi.request_info.current_user = ptr::null_mut();

        let _ = try_catch(|| release_request_bodies(body.cast()));
        // Between two requests, the output of the script goes to the SAPI, which logs it.
        php_output_activate();
        // Their destructors run now, not while the next request runs.
        let _ = try_catch(|| release_super_globals());
    }
}

/// A fatal error happened since the script started, even one caught since. The script cannot go on:
/// PHP does not run the destructors of its objects any more.
pub(crate) fn bailed_out() -> bool {
    // SAFETY: the compiler globals of this thread, which runs PHP.
    unsafe { (*ext_php_rs_compiler_globals()).unclean_shutdown }
}

/// Empties the superglobals of the request.
///
/// # Safety
///
/// A request of the worker script ends on this thread.
unsafe fn release_super_globals() {
    // SAFETY: guaranteed by the caller.
    unsafe {
        let symbols = &raw mut (*ext_php_rs_executor_globals()).symbol_table;
        // A destructor can fill a superglobal again.
        loop {
            let mut released = zend_hash_str_del(symbols, c"_SESSION".as_ptr(), 8) == 0;

            for global in pointers::<zend_auto_global>((*ext_php_rs_compiler_globals()).auto_globals) {
                let global = &*global;
                if bytes(global.name) == b"_ENV" || global.auto_global_callback.is_none() {
                    continue;
                }
                let Some(value) = zend_hash_find(symbols, global.name).as_mut() else {
                    continue;
                };

                let mut array: *mut zval = value;
                if u32::from((*array).u1.v.type_) == IS_REFERENCE {
                    array = &raw mut (*(*array).value.ref_).val;
                }
                if u32::from((*array).u1.v.type_) == IS_ARRAY && (*(*array).value.arr).nNumOfElements == 0 {
                    continue;
                }

                let garbage = ptr::read(ptr::from_mut(value).cast::<Zval>());
                value.value.arr = (&raw const zend_empty_array).cast_mut();
                value.u1.type_info = IS_ARRAY;
                drop(garbage);
                released = true;
            }

            if !released {
                break;
            }
        }
    }
}

/// `php://input` streams: the request body each one reads.
///
/// # Safety
///
/// A request is active on this thread.
unsafe fn input_streams(resources: &[*mut zend_resource]) -> Vec<*mut php_stream> {
    // SAFETY: guaranteed by the caller. Stream resources hold `php_stream` pointers.
    unsafe {
        let stream_type = php_file_le_stream();
        resources
            .iter()
            .filter_map(|&resource| {
                let resource = resource.as_ref()?;
                if resource.type_ != stream_type {
                    return None;
                }
                let stream = resource.ptr.cast::<php_stream>().as_ref()?;
                let label = stream.ops.as_ref().map(|ops| CStr::from_ptr(ops.label))?;
                let wrapper = stream
                    .wrapper
                    .as_ref()?
                    .wops
                    .as_ref()
                    .map(|ops| CStr::from_ptr(ops.label))?;
                (label == c"Input" && wrapper == c"PHP")
                    .then(|| stream.abstract_.cast::<StreamInput>().as_ref().map(|input| input.body))
                    .flatten()
            })
            .collect()
    }
}

/// Frees the request body, unless a `php://input` stream the script kept still reads it: then at
/// the end of a later request, once the stream is closed.
///
/// # Safety
///
/// A request of the worker script ends on this thread.
unsafe fn release_request_bodies(body: *mut php_stream) {
    let kept = KEPT_BODIES.with_borrow(HashMap::is_empty);
    if body.is_null() && kept {
        return;
    }

    // SAFETY: guaranteed by the caller.
    unsafe {
        let list = &raw mut (*ext_php_rs_executor_globals()).regular_list;
        let resources = pointers::<zend_resource>(list).collect::<Vec<_>>();
        let read = input_streams(&resources);

        KEPT_BODIES.with_borrow_mut(|kept| {
            kept.retain(|&handle, &mut stream| {
                let resource = zend_hash_index_find(list, handle).as_ref().map(|zv| zv.value.res);
                let alive = resource.is_some_and(|resource| (*resource).ptr == stream as *mut c_void);
                if alive && read.contains(&(stream as *mut php_stream)) {
                    return true;
                }
                if let Some(resource) = resource.filter(|_| alive) {
                    zend_list_delete(resource);
                }
                false
            });
        });

        if body.is_null() {
            return;
        }
        let Some(resource) = resources
            .into_iter()
            .find(|&resource| resource.as_ref().is_some_and(|r| r.ptr == body.cast()))
        else {
            return;
        };

        if read.contains(&body) {
            KEPT_BODIES.with_borrow_mut(|kept| kept.insert((*resource).handle as u64, body as usize));
        } else {
            zend_list_delete(resource);
        }
    }
}

/// The worker script ended: its resources are gone.
pub(crate) fn worker_script_end() {
    KEPT_BODIES.with_borrow_mut(HashMap::clear);
}

/// Checks that the script can be read before compiling it, to answer as php-fpm when it cannot:
/// 403 when it is not readable, 404 when it does not exist. One `faccessat`: opening it would
/// cost more, and OPcache does not open a script it has.
///
/// # Safety
///
/// A request is active on this thread.
pub(crate) unsafe fn check_primary_script(script: &CStr) -> bool {
    use nix::{
        errno::Errno,
        fcntl::AT_FDCWD,
        unistd::{AccessFlags, faccessat},
    };

    let (status, message): (i32, &[u8]) =
        match faccessat(AT_FDCWD, script, AccessFlags::R_OK, nix::fcntl::AtFlags::AT_EACCESS) {
            Ok(()) => return true,
            Err(Errno::EACCES) => (403, b"Access denied.\n"),
            Err(_) => (404, b"No input file specified.\n"),
        };

    // SAFETY: guaranteed by the caller.
    unsafe {
        (*ext_php_rs_sapi_globals()).sapi_headers.http_response_code = status;
        let _ = try_catch(|| php_output_write(message.as_ptr().cast(), message.len()));
        (*ext_php_rs_executor_globals()).exit_status = 255;
    }
    false
}

/// The client went away: ends the script unless it ignores it (`ignore_user_abort`), as php-fpm
/// does. A worker script serves the next request instead.
///
/// # Safety
///
/// A request is active on this thread. It may jump out (`zend_bailout`): the caller has nothing
/// left to drop.
pub(crate) unsafe fn handle_aborted_connection() {
    // SAFETY: guaranteed by the caller.
    unsafe {
        let core = &mut *ext_php_rs_process_globals();
        // A bailout would fail the start of the request: the first write of the script sees it.
        if core.during_request_startup != Default::default() {
            return;
        }
        if WORKER.get() {
            core.connection_status |= PHP_CONNECTION_ABORTED as i16;
            return;
        }
        php_handle_aborted_connection();
    }
}

/// The request body ended before its end: drops what PHP kept of it, so a script reading it again
/// does not take a part for the whole. Throws when `throw`: the script reads it.
///
/// # Safety
///
/// A request is active on this thread.
pub(crate) unsafe fn body_incomplete(throw: bool) {
    // SAFETY: guaranteed by the caller.
    unsafe {
        let body = (*ext_php_rs_sapi_globals()).request_info.request_body;
        if !body.is_null() {
            hyperphp_stream_truncate(body.cast(), 0);
        }

        let executor = &*ext_php_rs_executor_globals();
        if throw && !executor.current_execute_data.is_null() && executor.exception.is_null() {
            let runtime = ext_php_rs::zend::ClassEntry::try_find("RuntimeException");
            if let Some(runtime) = runtime {
                let _ = ext_php_rs::exception::throw(runtime, "Request body incomplete");
            }
        }
    }
}
