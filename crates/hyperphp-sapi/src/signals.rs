//! The signals of the PHP timers (`max_execution_time`).
//!
//! Without `ZEND_MAX_EXECUTION_TIMERS`, the timer signals the process, and any thread may take it.
//! Block them with [`block_php_timers`] before the process starts any thread: only the threads
//! that run PHP let them through, so that they interrupt PHP and not another thread.

use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask};

/// `SIGPROF` and `SIGALRM`.
pub const PHP_TIMERS: [Signal; 2] = [Signal::SIGPROF, Signal::SIGALRM];

/// Blocks the PHP timers in this thread and in the threads it starts afterwards. Call it at the
/// start of `main`, before any thread starts.
pub fn block_php_timers() {
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&timers()), None).expect("cannot block the signals");
}

/// Lets the PHP timers through on this thread, which runs PHP.
pub(crate) fn unblock_php_timers() {
    pthread_sigmask(SigmaskHow::SIG_UNBLOCK, Some(&timers()), None).expect("cannot unblock the signals");
}

fn timers() -> SigSet {
    let mut set = SigSet::empty();
    for signal in PHP_TIMERS {
        set.add(signal);
    }
    set
}
