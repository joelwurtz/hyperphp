//! What the requests of a thread must not leak to the others: the strings they intern and the
//! environment they change.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::{CStr, OsStr, c_char},
    os::unix::ffi::OsStrExt,
    sync::OnceLock,
};

use ext_php_rs::{
    args::Arg,
    builders::FunctionBuilder,
    ffi::{
        _zend_hash_init, IS_STRING, ZEND_INTERNAL_FUNCTION, ext_php_rs_compiler_globals, zend_array, zend_function,
        zend_hash_copy, zend_hash_extend, zend_hash_str_find, zend_hash_update,
        zend_interned_strings_set_request_storage_handlers, zend_interned_strings_switch_storage,
        zend_new_interned_string, zend_string, zend_string_init_existing_interned, zend_string_init_interned,
        zend_string_init_interned_func_t, zval,
    },
    flags::DataType,
    types::Zval,
    zend::ExecuteData,
};

use crate::ffi::hyperphp_persistent_string;

thread_local! {
    /// The thread runs a worker script.
    static WORKER: Cell<bool> = const { Cell::new(false) };
    /// What `putenv()` changed in the request, with a thread safe PHP: `None` unsets.
    static SANDBOX: RefCell<HashMap<Vec<u8>, Option<Vec<u8>>>> = RefCell::new(HashMap::new());
}

/// `zend_string_init_interned` before [`startup`] replaced it.
static DEFAULT_INIT_INTERNED: OnceLock<zend_string_init_interned_func_t> = OnceLock::new();

/// The environment of the process when PHP started, for `$_SERVER`: a persistent array, copied
/// into each request.
struct Snapshot(*mut zend_array);

// SAFETY: built once before any request, then only read.
unsafe impl Send for Snapshot {}
// SAFETY: same.
unsafe impl Sync for Snapshot {}

static ENVIRONMENT: OnceLock<Snapshot> = OnceLock::new();

/// The thread runs a worker script, or no longer does.
pub(crate) fn set_worker_thread(worker: bool) {
    WORKER.set(worker);
}

/// After `php_module_startup`. `thread_safe`: several threads run PHP in the process, so
/// `putenv()` must not change the environment they share.
///
/// # Safety
///
/// PHP is started, and no request runs yet.
pub(crate) unsafe fn startup(thread_safe: bool) {
    // SAFETY: guaranteed by the caller: nothing reads the handlers meanwhile.
    unsafe {
        if DEFAULT_INIT_INTERNED.set(zend_string_init_interned).is_ok() {
            zend_interned_strings_set_request_storage_handlers(
                zend_new_interned_string,
                Some(init_interned),
                zend_string_init_existing_interned,
            );
            zend_interned_strings_switch_storage(true);
        }

        if thread_safe {
            replace_function(c"putenv", FunctionBuilder::new("putenv", sandboxed_putenv));
            replace_function(c"getenv", FunctionBuilder::new("getenv", sandboxed_getenv));
        }

        let _ = ENVIRONMENT.set(Snapshot(snapshot()));
    }
}

/// The environment of the process, in a persistent array.
///
/// # Safety
///
/// PHP is started.
unsafe fn snapshot() -> *mut zend_array {
    // SAFETY: guaranteed by the caller. The array and its strings live as long as the process.
    unsafe {
        let array = Box::into_raw(Box::new(std::mem::zeroed::<zend_array>()));
        _zend_hash_init(array, 64, None, true);
        for (name, value) in std::env::vars_os() {
            let (name, value) = (name.as_encoded_bytes(), value.as_encoded_bytes());
            let mut zval: zval = std::mem::zeroed();
            zval.value.str_ = hyperphp_persistent_string(value.as_ptr().cast(), value.len());
            zval.u1.type_info = IS_STRING;
            let name = hyperphp_persistent_string(name.as_ptr().cast(), name.len());
            zend_hash_update(array, name, &raw mut zval);
        }
        array
    }
}

/// Adds the environment of the process when PHP started to `track_vars` (`$_SERVER`), as the CLI
/// does. Without the lock PHP takes to read it with a thread safe PHP.
///
/// # Safety
///
/// `track_vars` is an array of the request.
pub(crate) unsafe fn import(track_vars: *mut zval) {
    let Some(Snapshot(environment)) = ENVIRONMENT.get() else {
        return;
    };
    // SAFETY: guaranteed by the caller. The snapshot only holds interned strings: copying them
    // counts no reference.
    unsafe {
        let array = (*track_vars).value.arr;
        zend_hash_extend(array, (*array).nNumOfElements + (**environment).nNumOfElements, false);
        zend_hash_copy(array, *environment, None);
    }
}

/// Like OPcache: a worker script never empties the interned strings of the request, so the names
/// a client sends (request variables...) must not go in them. A classic request empties them when
/// it ends.
unsafe extern "C" fn init_interned(str: *const c_char, size: usize, permanent: bool) -> *mut zend_string {
    // SAFETY: the handlers PHP had, called as PHP would call them.
    unsafe {
        let handler = if permanent || !WORKER.get() {
            DEFAULT_INIT_INTERNED.get().copied().flatten()
        } else {
            zend_string_init_existing_interned
        };
        handler.map_or(std::ptr::null_mut(), |handler| handler(str, size, permanent))
    }
}

/// Runs `builder`'s handler for the internal function `name`.
///
/// # Safety
///
/// PHP is started, and no request runs yet.
unsafe fn replace_function(name: &CStr, builder: FunctionBuilder<'_>) {
    let Ok((entry, _)) = builder.build() else {
        return;
    };
    // SAFETY: guaranteed by the caller. The function table holds `zend_function` pointers.
    unsafe {
        let table = (*ext_php_rs_compiler_globals()).function_table;
        let found = zend_hash_str_find(table, name.as_ptr(), name.count_bytes());
        if let Some(function) = found
            .as_ref()
            .and_then(|zv| zv.value.ptr.cast::<zend_function>().as_mut())
            && u32::from(function.type_) == ZEND_INTERNAL_FUNCTION
        {
            function.internal_function.handler = entry.handler;
        }
    }
}

/// Ends what `putenv()` did in the request, with a thread safe PHP.
pub(crate) fn reset() {
    SANDBOX.with_borrow_mut(HashMap::clear);
}

/// `putenv()` with a thread safe PHP: the change stays in the thread, for the request. The
/// environment of the process is shared by the threads, and `setenv` races with their `getenv`.
extern "C" fn sandboxed_putenv(ex: &mut ExecuteData, retval: &mut Zval) {
    let mut setting = Arg::new("assignment", DataType::String);
    if ex.parser().arg(&mut setting).parse().is_err() {
        return;
    }
    let Some(setting) = setting.zval().and_then(|zval| zval.zend_str()) else {
        return;
    };
    let setting = setting.as_bytes();
    // As `putenv()`: cut at the first NUL byte.
    let setting = setting.split(|&b| b == 0).next().unwrap_or_default();

    if setting.is_empty() || setting[0] == b'=' {
        ext_php_rs::exception::PhpException::new(
            "putenv(): Argument #1 ($assignment) must have a valid syntax".into(),
            0,
            ext_php_rs::zend::ce::value_error(),
        )
        .throw();
        return;
    }

    SANDBOX.with_borrow_mut(|sandbox| match setting.iter().position(|&b| b == b'=') {
        Some(eq) => sandbox.insert(setting[..eq].to_vec(), Some(setting[eq + 1..].to_vec())),
        None => sandbox.insert(setting.to_vec(), None),
    });
    retval.set_bool(true);
}

/// `getenv()` with a thread safe PHP: what `putenv()` changed in the request, then the
/// environment of the process.
extern "C" fn sandboxed_getenv(ex: &mut ExecuteData, retval: &mut Zval) {
    let mut name = Arg::new("name", DataType::String).allow_null();
    let mut local_only = Arg::new("local_only", DataType::Bool);
    if ex
        .parser()
        .not_required()
        .arg(&mut name)
        .arg(&mut local_only)
        .parse()
        .is_err()
    {
        return;
    }

    let Some(name) = name.zval().and_then(|zval| zval.zend_str()) else {
        let mut env: HashMap<Vec<u8>, Vec<u8>> = std::env::vars_os()
            .map(|(name, value)| (name.into_encoded_bytes(), value.into_encoded_bytes()))
            .collect();
        SANDBOX.with_borrow(|sandbox| {
            for (name, value) in sandbox {
                match value {
                    Some(value) => env.insert(name.clone(), value.clone()),
                    None => env.remove(name),
                };
            }
        });
        let mut array = ext_php_rs::types::ZendHashTable::new();
        for (name, value) in env {
            let _ = array.insert(String::from_utf8_lossy(&name).as_ref(), binary_string(&value));
        }
        retval.set_hashtable(array);
        return;
    };

    let name = name.as_bytes();
    let value = SANDBOX
        .with_borrow(|sandbox| sandbox.get(name).cloned())
        .unwrap_or_else(|| std::env::var_os(OsStr::from_bytes(name)).map(std::ffi::OsString::into_encoded_bytes));

    match value {
        Some(value) => *retval = binary_string(&value),
        None => retval.set_bool(false),
    }
}

/// A PHP string of `value`, any bytes.
pub(crate) fn binary_string(value: &[u8]) -> Zval {
    let mut zval = Zval::new();
    zval.set_binary(value.to_vec());
    zval
}
