//! The PHP module of hyperphp, registered as a bundled extension when PHP starts.

use ext_php_rs::{
    boxed::ZBox,
    ffi::{ext_php_rs_sapi_globals, php_output_end_all, sapi_send_headers},
    prelude::*,
    types::{ZendCallable, ZendHashTable},
    zend::try_catch,
};

use crate::{
    env::binary_string,
    sapi::{context, parse_header},
};

/// Waits for the next request, runs `$handler` for it and sends the response. Returns `false` once
/// the server stops. Only available in a worker script (`--worker`).
#[php_function]
pub fn hyperphp_handle_request(handler: ZendCallable) -> bool {
    crate::worker::handle_request(&handler)
}

/// Sends the response now, while the script goes on: its output is dropped, as with php-fpm.
/// `false` when the response was sent already.
#[php_function]
pub fn fastcgi_finish_request() -> bool {
    let Some(context) = context() else {
        return false;
    };
    if context.writer.is_finished() {
        return false;
    }

    // SAFETY: a request is active on this thread.
    unsafe {
        let _ = try_catch(|| php_output_end_all());
        if (*ext_php_rs_sapi_globals()).headers_sent == Default::default() {
            sapi_send_headers();
        }
    }
    context.writer.finish_request();
    true
}

/// Names the route of the application that handles the request (`/products/{id}`, or the name
/// of the route), for the traces: the server span is named after it. Symfony's is found without
/// it. `false` outside of a request.
#[php_function]
pub fn hyperphp_set_route(route: String) -> bool {
    let Some(context) = context() else {
        return false;
    };
    context.writer.set_route(route);
    true
}

/// The headers of the request, named as the client would (`Content-Type`), as php-fpm gives them.
#[php_function]
pub fn getallheaders() -> Option<ZBox<ZendHashTable>> {
    request_headers()
}

/// Same as `getallheaders()`.
#[php_function]
pub fn apache_request_headers() -> Option<ZBox<ZendHashTable>> {
    request_headers()
}

/// The headers of the response so far.
#[php_function]
pub fn apache_response_headers() -> Option<ZBox<ZendHashTable>> {
    context()?;
    let mut headers = ZendHashTable::new();
    // SAFETY: a request is active on this thread: PHP keeps its headers in `SG(sapi_headers)`.
    let list = unsafe { &mut (*ext_php_rs_sapi_globals()).sapi_headers };
    for header in list.headers() {
        if let Some((name, value)) = parse_header(header) {
            let _ = headers.insert(
                header_case(name.as_str().as_bytes()).as_str(),
                binary_string(value.as_bytes()),
            );
        }
    }
    Some(headers)
}

fn request_headers() -> Option<ZBox<ZendHashTable>> {
    let context = context()?;
    let mut headers = ZendHashTable::new();
    for (name, value) in context.server_vars.iter() {
        let name = name.strip_suffix(b"\0").unwrap_or(name);
        let name = match name {
            b"CONTENT_TYPE" | b"CONTENT_LENGTH" => name,
            _ => match name.strip_prefix(b"HTTP_") {
                Some(name) => name,
                None => continue,
            },
        };
        let _ = headers.insert(header_case(name).as_str(), binary_string(value));
    }
    Some(headers)
}

/// `ACCEPT_ENCODING` or `accept-encoding`: `Accept-Encoding`.
fn header_case(name: &[u8]) -> String {
    let mut upper = true;
    name.iter()
        .map(|&b| {
            let c = match b {
                b'_' | b'-' => '-',
                b if upper => b.to_ascii_uppercase() as char,
                b => b.to_ascii_lowercase() as char,
            };
            upper = c == '-';
            c
        })
        .collect()
}

#[php_module]
pub fn module(module: ModuleBuilder) -> ModuleBuilder {
    let module = module
        .function(wrap_function!(hyperphp_handle_request))
        .function(wrap_function!(hyperphp_set_route))
        .function(wrap_function!(fastcgi_finish_request))
        .function(wrap_function!(getallheaders))
        .function(wrap_function!(apache_request_headers))
        .function(wrap_function!(apache_response_headers));

    // Only when traced, or for the routes: with an observer, PHP compiles every function with the
    // observer calls.
    #[cfg(feature = "otel")]
    if crate::trace::observed() {
        return module.fcall_observer(|| crate::trace::Observer);
    }
    module
}

/// The module entry, for `php_module_startup`.
pub fn entry() -> *mut ext_php_rs::zend::ModuleEntry {
    get_module()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_names() {
        assert_eq!(header_case(b"ACCEPT_ENCODING"), "Accept-Encoding");
        assert_eq!(header_case(b"x-request-id"), "X-Request-Id");
        assert_eq!(header_case(b"HOST"), "Host");
    }
}
