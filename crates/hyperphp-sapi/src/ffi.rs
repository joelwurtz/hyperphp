//! The C helpers of `hyperphp.c`: the macros of PHP ext-php-rs cannot bind.

use std::ffi::c_char;

use ext_php_rs::ffi::{php_stream, zend_string};

unsafe extern "C" {
    /// Puts back the variables `putenv()` changed, and ends `output_add_rewrite_var()`.
    pub fn hyperphp_basic_request_reset();
    /// Ends the session of the request, keeping the save handler. `false` when the session
    /// extension is not built in.
    pub fn hyperphp_session_reset() -> bool;
    /// `php_stream_truncate_set_size()`.
    pub fn hyperphp_stream_truncate(stream: *mut php_stream, size: usize);
    /// A string for the life of the process, shared by the threads.
    pub fn hyperphp_persistent_string(str: *const c_char, len: usize) -> *mut zend_string;
    /// Sends what PHP writes to `php://stderr` to `write`, instead of the stderr of the process.
    /// Once PHP started, before a thread runs PHP.
    pub fn hyperphp_capture_stderr(write: unsafe extern "C" fn(buf: *const c_char, len: usize));
}
