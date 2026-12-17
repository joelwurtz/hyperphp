/*
 * What Rust cannot reach through the bindings of ext-php-rs: macros, as the globals of the
 * standard and session extensions (BG, PS) over structures its headers leave out.
 */

#include "php.h"
#include "ext/standard/basic_functions.h"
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
    php_session_flush(1);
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
