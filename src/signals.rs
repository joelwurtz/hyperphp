//! Signals are blocked in every thread and read with `sigtimedwait` by the main thread, so no
//! signal handler runs in the middle of a request.

use std::time::Duration;

use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask};

/// Stop gracefully.
pub const STOP: [Signal; 3] = [Signal::SIGINT, Signal::SIGTERM, Signal::SIGQUIT];

/// The signals of the PHP timers (`max_execution_time`). Without `ZEND_MAX_EXECUTION_TIMERS`, the
/// timer signals the process: only the PHP threads let it through, so that it interrupts PHP and
/// not an HTTP thread.
pub const PHP_TIMERS: [Signal; 2] = [Signal::SIGPROF, Signal::SIGALRM];

/// Blocks the signals in this thread and in the threads it starts afterwards.
pub fn block(signals: &[Signal]) -> SigSet {
    let set = set(signals);
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&set), None).expect("cannot block the signals");
    set
}

pub fn unblock(signals: &[Signal]) {
    pthread_sigmask(SigmaskHow::SIG_UNBLOCK, Some(&set(signals)), None).expect("cannot unblock the signals");
}

fn set(signals: &[Signal]) -> SigSet {
    let mut set = SigSet::empty();
    for signal in signals {
        set.add(*signal);
    }
    set
}

/// Waits for one of the blocked signals of `set`, at most `timeout`.
pub fn wait(set: &SigSet, timeout: Duration) -> Option<Signal> {
    let timeout = libc::timespec {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_nsec: libc::c_long::from(timeout.subsec_nanos()),
    };

    // SAFETY: `set` and `timeout` are valid for the call, the signal info is not asked for.
    let signal = unsafe { libc::sigtimedwait(set.as_ref(), std::ptr::null_mut(), &raw const timeout) };

    if signal < 0 {
        return None;
    }

    Signal::try_from(signal).ok()
}
