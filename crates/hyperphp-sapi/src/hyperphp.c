/*
 * What Rust cannot reach through the bindings of ext-php-rs: macros, as the globals of the
 * standard and session extensions (BG, PS) over structures its headers leave out.
 */

#include "php.h"
#include "ext/standard/basic_functions.h"
#include "ext/standard/php_fopen_wrappers.h"
#include "ext/standard/url_scanner_ex.h"
#include "zend_smart_str.h"
#ifdef HAVE_PHP_SESSION
#include "ext/session/php_session.h"
#endif

/* The url_scanner RSHUTDOWN, not exported. */
static void reset_url_scanner(url_adapt_state_ex_t *ctx) {
  smart_str_free(&ctx->result);
  smart_str_free(&ctx->buf);
  smart_str_free(&ctx->tag);
  smart_str_free(&ctx->arg);
  smart_str_free(&ctx->attr_val);
  smart_str_free(&ctx->form_app);
  smart_str_free(&ctx->url_app);
  ctx->active = 0;
  ctx->tag_type = 0;
  ctx->attr_type = 0;
}

/* The request state of the standard extension, without its RSHUTDOWN: puts back the variables
 * putenv() changed, and ends output_add_rewrite_var(). */
void hyperphp_basic_request_reset(void) {
  zend_hash_clean(&BG(putenv_ht));
  reset_url_scanner(&BG(url_adapt_session_ex));
  reset_url_scanner(&BG(url_adapt_output_ex));
}

/* Ends the session of the request, as php_rshutdown_session_globals() and
 * php_rinit_session_globals(), keeping the save handler the script set. Returns false when the
 * session extension is not built in: reset it through its module instead. */
bool hyperphp_session_reset(void) {
#ifdef HAVE_PHP_SESSION
  if (PS(id) != NULL) {
    /* A session writes its ID to SID: emptied rather than removed, compiled code may point to
     * it. */
    zval *sid = zend_get_constant_str(ZEND_STRL("SID"));
    if (sid != NULL) {
      zval_ptr_dtor(sid);
      ZVAL_EMPTY_STRING(sid);
    }
  }

  if (PS(session_status) == php_session_active) {
    /* A fatal error of the save handler must not leave the session to the next request. */
    zend_try { php_session_flush(1); }
    zend_end_try();
  }

  if (!Z_ISUNDEF(PS(http_session_vars))) {
    zval_ptr_dtor(&PS(http_session_vars));
    ZVAL_UNDEF(&PS(http_session_vars));
  }

  if (PS(mod_data) || PS(mod_user_implemented)) {
    zend_try { PS(mod)->s_close(&PS(mod_data)); }
    zend_end_try();
  }

  if (PS(id)) {
    zend_string_release_ex(PS(id), 0);
    PS(id) = NULL;
  }

  if (PS(session_vars)) {
    zend_string_release_ex(PS(session_vars), 0);
    PS(session_vars) = NULL;
  }

#if PHP_VERSION_ID >= 80300
  if (PS(session_started_filename)) {
    zend_string_release(PS(session_started_filename));
    PS(session_started_filename) = NULL;
    PS(session_started_lineno) = 0;
  }
#endif

  PS(session_status) = php_session_none;
  PS(in_save_handler) = 0;
  PS(set_handler) = 0;
  PS(mod_data) = NULL;
  PS(mod_user_is_open) = 0;
  PS(define_sid) = 1;
  return true;
#else
  return false;
#endif
}

/* Lets the INI entry session.save_handler be set to "user", which only session_set_save_handler()
 * can do otherwise: to put back the save handler the worker script set. */
void hyperphp_session_allow_user_handler(bool allow) {
#ifdef HAVE_PHP_SESSION
  PS(set_handler) = allow;
#endif
}

/* The index the next register_shutdown_function() gets. */
zend_long hyperphp_shutdown_functions_next(void) {
  HashTable *functions = BG(user_shutdown_function_names);
  return functions && functions->nNextFreeElement > 0 ? functions->nNextFreeElement : 0;
}

/* Runs and frees the shutdown functions registered from the index `first`, as the end of a request
 * does. The ones before stay, for the end of the script. */
void hyperphp_shutdown_functions_run(zend_long first) {
  HashTable *functions = BG(user_shutdown_function_names);
  zend_long next = hyperphp_shutdown_functions_next();
  if (first >= next) {
    return;
  }

  HashTable *ended;
  dtor_func_t dtor = functions->pDestructor;
  ALLOC_HASHTABLE(ended);
  zend_hash_init(ended, 0, NULL, dtor, 0);
  /* Moved: the destructor frees them with their new table. */
  functions->pDestructor = NULL;
  for (zend_long index = first; index < next; index++) {
    void *function = zend_hash_index_find_ptr(functions, index);
    if (function) {
      zend_hash_next_index_insert_ptr(ended, function);
      zend_hash_index_del(functions, index);
    }
  }
  functions->pDestructor = dtor;

  /* Both catch the fatal errors. A function can register another one, which runs too. */
  BG(user_shutdown_function_names) = ended;
  php_call_shutdown_functions();
  php_free_shutdown_functions();
  BG(user_shutdown_function_names) = functions;
}

/* php_stream_truncate_set_size() is a macro, over a function renamed in PHP 8.6. */
void hyperphp_stream_truncate(php_stream *stream, size_t size) {
  php_stream_truncate_set_size(stream, size);
}

/* A string for the whole life of the process, shared by the threads: hashed once, and marked
 * interned so requests never count references to it. Macros (GC_ADD_FLAGS...). */
zend_string *hyperphp_persistent_string(const char *str, size_t len) {
  zend_string *string = zend_string_init(str, len, 1);
  zend_string_hash_val(string);
  GC_ADD_FLAGS(string, IS_STR_INTERNED);
  return string;
}

/* php://stderr goes to `stderr_write`, the other php:// streams to the wrapper of PHP. Stream ops
 * and the STREAMS_DC arguments of debug builds are macros and structures of PHP. */
static void (*stderr_write)(const char *buf, size_t len);

static ssize_t stderr_stream_write(php_stream *stream, const char *buf, size_t count) {
  stderr_write(buf, count);
  return (ssize_t)count;
}

static ssize_t stderr_stream_read(php_stream *stream, char *buf, size_t count) {
  return -1;
}

static int stderr_stream_close(php_stream *stream, int close_handle) {
  return 0;
}

static int stderr_stream_flush(php_stream *stream) {
  return 0;
}

static const php_stream_ops stderr_stream_ops = {
  stderr_stream_write, stderr_stream_read, stderr_stream_close, stderr_stream_flush,
  "hyperphp stderr", NULL, NULL, NULL, NULL,
};

static php_stream *php_stream_opener(php_stream_wrapper *wrapper, const char *path, const char *mode,
                                     int options, zend_string **opened_path,
                                     php_stream_context *context STREAMS_DC) {
  const char *name = strncasecmp(path, "php://", 6) == 0 ? path + 6 : path;
  if (strcasecmp(name, "stderr") == 0) {
    return php_stream_alloc_rel(&stderr_stream_ops, NULL, NULL, mode);
  }
  return php_stream_php_wrapper.wops->stream_opener(wrapper, path, mode, options, opened_path,
                                                    context STREAMS_REL_CC);
}

static const php_stream_wrapper_ops php_wrapper_ops = {
  php_stream_opener, NULL, NULL, NULL, NULL, "PHP", NULL, NULL, NULL, NULL, NULL,
};

static const php_stream_wrapper php_wrapper = {&php_wrapper_ops, NULL, 0};

/* Replaces the php:// wrapper, once PHP started: the standard extension registers it. */
void hyperphp_capture_stderr(void (*write)(const char *buf, size_t len)) {
  stderr_write = write;
  php_unregister_url_stream_wrapper("php");
  php_register_url_stream_wrapper("php", &php_wrapper);
}
