//! The PHP module of hyperphp, registered as a bundled extension when PHP starts.

use ext_php_rs::{prelude::*, types::ZendCallable};

/// Waits for the next request, runs `$handler` for it and sends the response. Returns `false` once
/// the server stops. Only available in a worker script (`--worker`).
#[php_function]
pub fn hyperphp_handle_request(handler: ZendCallable) -> bool {
    crate::worker::handle_request(&handler)
}

#[php_module]
pub fn module(module: ModuleBuilder) -> ModuleBuilder {
    module.function(wrap_function!(hyperphp_handle_request))
}

/// The module entry, for `php_module_startup`.
pub fn entry() -> *mut ext_php_rs::zend::ModuleEntry {
    get_module()
}
