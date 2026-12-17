//! What PHP logs: `php://stderr` (Monolog's default) and the errors PHP logs itself.
//!
//! The lines of `php://stderr` go to the stderr of the process as they are written, as the other
//! SAPIs send them, and each one is also a `tracing` event of the target `php::stderr`, at the level
//! of the Monolog record it holds. The errors PHP logs are events of the target `php`. With the
//! `otel` feature, the events of a traced request carry its trace: a log exporter links them.

use std::{cell::RefCell, ffi::c_char, io::Write};

use tracing::Level;

thread_local! {
    /// The start of a line not ended yet.
    static PARTIAL: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Sends `php://stderr` here. Once PHP started, before a thread runs PHP.
pub(crate) fn capture_stderr() {
    // SAFETY: PHP started and no other thread runs it yet: the wrapper table is not read.
    unsafe { crate::ffi::hyperphp_capture_stderr(stderr_write) };
}

unsafe extern "C" fn stderr_write(buf: *const c_char, len: usize) {
    if buf.is_null() || len == 0 {
        return;
    }
    // SAFETY: PHP passes `len` bytes at `buf`.
    let data = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) };
    let _ = std::io::stderr().write_all(data);

    PARTIAL.with_borrow_mut(|partial| {
        let mut rest = data;
        while let Some(end) = rest.iter().position(|&b| b == b'\n') {
            if partial.is_empty() {
                stderr_line(&rest[..end]);
            } else {
                partial.extend_from_slice(&rest[..end]);
                stderr_line(partial);
                partial.clear();
            }
            rest = &rest[end + 1..];
        }
        partial.extend_from_slice(rest);
    });
}

/// Ends the line the request left open, at the end of a request.
pub(crate) fn flush() {
    PARTIAL.with_borrow_mut(|partial| {
        if !partial.is_empty() {
            stderr_line(partial);
            partial.clear();
        }
    });
}

fn stderr_line(line: &[u8]) {
    let line = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line));
    if line.trim().is_empty() {
        return;
    }
    emit("php::stderr", record_level(&line).unwrap_or(Level::INFO), &line);
}

/// An error PHP logs, at its syslog level (`LOG_ERR`, `LOG_NOTICE`...). `error_log()` logs at
/// notice: the level of the record it holds wins.
pub(crate) fn php_error(message: &str, syslog_level: i32) {
    let level = match syslog_level {
        ..=3 => Level::ERROR,
        4 => Level::WARN,
        5 | 6 => record_level(message).unwrap_or(Level::INFO),
        _ => Level::DEBUG,
    };
    emit("php", level, message);
}

fn emit(target: &'static str, level: Level, message: &str) {
    crate::trace::in_request(|| match (target, level) {
        ("php", Level::ERROR) => tracing::error!(name: "php.log", target: "php", "{message}"),
        ("php", Level::WARN) => tracing::warn!(name: "php.log", target: "php", "{message}"),
        ("php", Level::INFO) => tracing::info!(name: "php.log", target: "php", "{message}"),
        ("php", _) => tracing::debug!(name: "php.log", target: "php", "{message}"),
        (_, Level::ERROR) => tracing::error!(name: "php.stderr", target: "php::stderr", "{message}"),
        (_, Level::WARN) => tracing::warn!(name: "php.stderr", target: "php::stderr", "{message}"),
        (_, Level::INFO) => tracing::info!(name: "php.stderr", target: "php::stderr", "{message}"),
        _ => tracing::debug!(name: "php.stderr", target: "php::stderr", "{message}"),
    });
}

/// The PSR-3 levels, upper case as Monolog names them.
const LEVELS: [(&str, Level); 8] = [
    ("DEBUG", Level::DEBUG),
    ("INFO", Level::INFO),
    ("NOTICE", Level::INFO),
    ("WARNING", Level::WARN),
    ("ERROR", Level::ERROR),
    ("CRITICAL", Level::ERROR),
    ("ALERT", Level::ERROR),
    ("EMERGENCY", Level::ERROR),
];

/// The level of a log record, as the loggers of PHP write it: Monolog's `JsonFormatter`
/// (`"level_name":"ERROR"`) and `LineFormatter` (`app.ERROR: ...`), Symfony's logger without
/// Monolog (`[error] ...`). `None` for another line.
fn record_level(line: &str) -> Option<Level> {
    let level = |name: &str| {
        LEVELS
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, l)| *l)
    };

    if let Some(at) = line.find("\"level_name\":\"") {
        let name = &line[at + 14..];
        return level(&name[..name.find('"')?]);
    }
    // `.LEVEL:` after the channel, or `[level]`, before the message.
    line.char_indices().find_map(|(at, c)| {
        let rest = &line[at + 1..];
        match c {
            '.' => LEVELS
                .iter()
                .find(|(name, _)| rest.strip_prefix(name).is_some_and(|r| r.starts_with(':')))
                .map(|(_, l)| *l),
            '[' => level(&rest[..rest.find(']')?]).filter(|_| rest.starts_with(|c: char| c.is_ascii_lowercase())),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_of_the_records() {
        assert_eq!(
            record_level(r#"{"message":"boom","level":400,"level_name":"ERROR","channel":"app"}"#),
            Some(Level::ERROR)
        );
        assert_eq!(
            record_level("[2026-12-17T10:00:00.000000+00:00] request.WARNING: no route [] []"),
            Some(Level::WARN)
        );
        assert_eq!(record_level("[2026-12-17] app.DEBUG: a.b: c [] []"), Some(Level::DEBUG));
        assert_eq!(record_level("[2026-12-17] php.CRITICAL: Uncaught"), Some(Level::ERROR));
        // Symfony's logger, without Monolog.
        assert_eq!(record_level("[critical] Uncaught PHP Exception"), Some(Level::ERROR));
        assert_eq!(
            record_level("2026-12-17T10:00:00+00:00 [warning] slow"),
            Some(Level::WARN)
        );
        assert_eq!(record_level("[ERROR] not a PSR-3 tag"), None);
        assert_eq!(record_level("plain text, version 1.2 [x]"), None);
    }
}
