//! The SAPI callbacks. PHP calls them on the thread running the request, whose `SG(server_context)`
//! points to the [`Context`] of that request.

use std::{
    cell::Cell,
    ffi::{CStr, c_char, c_int, c_void},
    io::Write,
};

use ext_php_rs::{
    builders::SapiBuilder,
    ffi::{
        PARSE_SERVER, ZEND_RESULT_CODE_FAILURE, ZEND_RESULT_CODE_SUCCESS, ext_php_rs_sapi_globals,
        php_register_variable_safe, sapi_header_struct, sapi_headers_struct, sapi_module, sapi_send_headers,
    },
    sapi::SapiModule,
    types::Zval,
};
use http::{HeaderName, HeaderValue, StatusCode};

use crate::request::{RequestBody, RequestInfo, ResponseHead, ResponseWriter, ServerVars};

pub const NAME: &str = "hyperphp";

/// `send_headers` handled every header: PHP does not call `send_header`.
const SAPI_HEADER_SENT_SUCCESSFULLY: c_int = 1;

/// The state of the request running on this thread.
pub struct Context {
    pub info: RequestInfo,
    pub server_vars: ServerVars,
    pub body: RequestBody,
    pub writer: ResponseWriter,
}

pub fn build_module() -> ext_php_rs::error::Result<SapiModule> {
    SapiBuilder::new(NAME, "hyperphp HTTP server")
        .ub_write_function(ub_write)
        .flush_function(flush)
        .send_headers_function(send_headers)
        .send_header_function(send_header)
        .read_post_function(read_post)
        .read_cookies_function(read_cookies)
        .register_server_variables_function(register_server_variables)
        .log_message_function(log_message)
        .get_request_time_function(get_request_time)
        .build()
}

thread_local! {
    /// PHP starts the request on this thread: it reads the body itself, not the script.
    static STARTING: Cell<bool> = const { Cell::new(false) };
}

/// Runs `start`, a start of request: PHP reads the body (form data), the script does not.
pub(crate) fn starting<T>(start: impl FnOnce() -> T) -> T {
    STARTING.set(true);
    let result = start();
    STARTING.set(false);
    result
}

/// The context of the request running on this thread, `None` outside of a request (module
/// startup).
pub(crate) fn context<'a>() -> Option<&'a mut Context> {
    // SAFETY: `SG` is the SAPI globals of this thread. `server_context` is null, or points to the
    // `Context` that the worker owns until it resets the pointer, after the request
    // ended. PHP calls the callbacks one at a time on this thread, so the reference is unique.
    unsafe {
        let context = (*ext_php_rs_sapi_globals()).server_context;
        context.cast::<Context>().as_mut()
    }
}

extern "C" fn ub_write(str: *const c_char, len: usize) -> usize {
    if str.is_null() || len == 0 {
        return 0;
    }

    // SAFETY: PHP passes `len` readable bytes.
    let data = unsafe { std::slice::from_raw_parts(str.cast::<u8>(), len) };

    let aborted = match context() {
        Some(context) => {
            let was_aborted = context.writer.is_aborted();
            context.writer.write(data);
            !was_aborted && context.writer.is_aborted()
        }
        // Startup errors with `display_startup_errors`.
        None => {
            let _ = std::io::stderr().write_all(data);
            false
        }
    };

    if aborted {
        // SAFETY: during a request on this thread. It may jump out (`zend_bailout`): nothing of
        // this frame needs a destructor any more.
        unsafe { crate::lifecycle::handle_aborted_connection() };
    }

    len
}

extern "C" fn flush(_server_context: *mut c_void) {
    let Some(context) = context() else {
        return;
    };

    // `flush()` before any output: the head is not known yet.
    if !context.writer.has_head() {
        // SAFETY: called by PHP during a request on this thread. `sapi_send_headers` does nothing
        // when the headers were sent already.
        unsafe { sapi_send_headers() };
    }

    let was_aborted = context.writer.is_aborted();
    context.writer.flush();

    if !was_aborted && context.writer.is_aborted() {
        // SAFETY: during a request on this thread. It may jump out (`zend_bailout`): nothing of
        // this frame needs a destructor any more.
        unsafe { crate::lifecycle::handle_aborted_connection() };
    }
}

extern "C" fn send_headers(headers: *mut sapi_headers_struct) -> c_int {
    let Some(context) = context() else {
        return SAPI_HEADER_SENT_SUCCESSFULLY;
    };

    // SAFETY: PHP passes the `SG(sapi_headers)` of this request, valid during the call.
    let Some(headers) = (unsafe { headers.as_mut() }) else {
        return SAPI_HEADER_SENT_SUCCESSFULLY;
    };

    let status = match headers.http_response_code {
        0 => StatusCode::OK,
        code => u16::try_from(code)
            .ok()
            .and_then(|code| StatusCode::from_u16(code).ok())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
    };

    let mut head = ResponseHead {
        status,
        // SAFETY: null, or the status line PHP keeps until the headers are sent.
        reason: unsafe { headers.http_status_line.as_ref() }
            .and_then(|_| reason_phrase(unsafe { CStr::from_ptr(headers.http_status_line) }.to_bytes(), status)),
        headers: Vec::with_capacity(8),
        queue_time: None,
        route: None,
    };

    for header in headers.headers() {
        if let Some(header) = parse_header(header) {
            head.headers.push(header);
        }
    }

    context.writer.set_head(head);

    SAPI_HEADER_SENT_SUCCESSFULLY
}

/// The reason phrase of a status line `HTTP/1.1 399 Choose Your Own Adventure`, when its code is
/// `status`: PHP drops the line when the code changes afterwards, but check anyway.
fn reason_phrase(line: &[u8], status: StatusCode) -> Option<bytes::Bytes> {
    let mut parts = line.splitn(3, |&b| b == b' ');
    let (_version, code, reason) = (parts.next()?, parts.next()?, parts.next()?);
    let reason = reason.trim_ascii();
    (code == status.as_str().as_bytes() && !reason.is_empty()).then(|| bytes::Bytes::copy_from_slice(reason))
}

pub(crate) fn parse_header(header: &sapi_header_struct) -> Option<(HeaderName, HeaderValue)> {
    if header.header.is_null() {
        return None;
    }

    // SAFETY: PHP keeps `header_len` bytes at `header` for every header of the list.
    let line = unsafe { std::slice::from_raw_parts(header.header.cast::<u8>(), header.header_len) };
    let colon = line.iter().position(|&b| b == b':')?;
    let name = HeaderName::from_bytes(line[..colon].trim_ascii()).ok()?;
    let value = HeaderValue::from_bytes(line[colon + 1..].trim_ascii()).ok()?;

    Some((name, value))
}

extern "C" fn send_header(_header: *mut sapi_header_struct, _server_context: *mut c_void) {}

extern "C" fn read_post(buffer: *mut c_char, len: usize) -> usize {
    if buffer.is_null() || len == 0 {
        return 0;
    }

    let Some(context) = context() else {
        return 0;
    };

    // SAFETY: PHP passes a buffer of `len` writable bytes.
    let out = unsafe { std::slice::from_raw_parts_mut(buffer.cast::<u8>(), len) };

    let read = context.body.read(out);

    if context.body.is_incomplete() {
        // SAFETY: during a request on this thread. When PHP reads the body to start the request,
        // the worker answers 400 afterwards; when the script reads it, it gets an exception.
        unsafe { crate::lifecycle::body_incomplete(!STARTING.get()) };
        return 0;
    }

    read
}

extern "C" fn read_cookies() -> *mut c_char {
    // PHP does not free `cookie_data`: the context owns it until the request ended.
    context()
        .and_then(|context| context.info.cookie.as_ref())
        .map_or(std::ptr::null_mut(), |cookie| cookie.as_ptr().cast_mut())
}

extern "C" fn register_server_variables(track_vars: *mut Zval) {
    let Some(context) = context() else {
        return;
    };

    // The environment of the process first, as the CLI: the request wins.
    // SAFETY: `track_vars` is the array PHP passed.
    unsafe { crate::env::import(track_vars.cast()) };

    // SAFETY: PHP is started: its SAPI module does not change any more.
    let input_filter = unsafe { sapi_module.input_filter };

    for (name, value) in context.server_vars.iter() {
        let name = name.as_ptr().cast::<c_char>();
        let mut filtered = value.as_ptr().cast::<c_char>().cast_mut();
        let mut len = value.len();

        // SAFETY: `name` is NUL terminated, `value` has `value.len()` bytes and `track_vars` is
        // the array PHP passed. PHP copies the name and the value. The filter extension keeps the
        // value for `filter_input()` and registers it itself, then returns 0. It only replaces
        // `filtered` for `parse_str()`.
        unsafe {
            if input_filter.is_none_or(|filter| {
                filter(
                    PARSE_SERVER as c_int,
                    name,
                    &raw mut filtered,
                    value.len(),
                    &raw mut len,
                ) != 0
            }) {
                php_register_variable_safe(name.cast_mut(), filtered, len, track_vars.cast());
            }
        }
    }
}

extern "C" fn log_message(message: *const c_char, syslog_type: c_int) {
    if message.is_null() {
        return;
    }

    // SAFETY: PHP passes a NUL terminated message.
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    // The syslog level of the error: `LOG_ERR` for an error, `LOG_NOTICE` for a notice...
    crate::log::php_error(&message, syslog_type);
}

extern "C" fn get_request_time(time: *mut f64) -> c_int {
    match (context(), unsafe { time.as_mut() }) {
        (Some(context), Some(time)) => {
            *time = context.info.request_time;
            ZEND_RESULT_CODE_SUCCESS as c_int
        }
        _ => ZEND_RESULT_CODE_FAILURE as c_int,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(line: &[u8]) -> Option<(HeaderName, HeaderValue)> {
        parse_header(&sapi_header_struct {
            header: line.as_ptr().cast_mut().cast(),
            header_len: line.len(),
        })
    }

    #[test]
    fn reason_phrases() {
        let status = StatusCode::from_u16(399).unwrap();
        assert_eq!(
            reason_phrase(b"HTTP/1.1 399 Choose Your Own Adventure", status).as_deref(),
            Some(&b"Choose Your Own Adventure"[..])
        );
        assert_eq!(reason_phrase(b"HTTP/1.1 399", status), None);
        assert_eq!(reason_phrase(b"HTTP/1.1 404 Not Found", status), None);
    }

    #[test]
    fn headers() {
        let (name, value) = header(b"Content-Type: text/html; charset=UTF-8").unwrap();
        assert_eq!(name, "content-type");
        assert_eq!(value, "text/html; charset=UTF-8");

        let (name, value) = header(b"X-Empty:").unwrap();
        assert_eq!(name, "x-empty");
        assert_eq!(value, "");

        assert!(header(b"no colon").is_none());
        assert!(header(b"bad name: x").is_none());
        assert!(header(b"X-Bad: a\nb").is_none());
    }
}
