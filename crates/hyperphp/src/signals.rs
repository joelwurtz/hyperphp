//! Signals are blocked in every thread and read with `sigtimedwait` by the main thread, so no
//! signal handler runs in the middle of a request.

use std::time::Duration;

use nix::sys::{
    signal::{SigSet, SigmaskHow, Signal, pthread_sigmask},
    time::TimeSpec,
};

/// Stop gracefully.
pub const STOP: [Signal; 3] = [Signal::SIGINT, Signal::SIGTERM, Signal::SIGQUIT];

/// Blocks the signals in this thread and in the threads it starts afterwards.
pub fn block(signals: &[Signal]) -> SigSet {
    let set = set(signals);
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&set), None).expect("cannot block the signals");
    set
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
    let timeout = TimeSpec::from_duration(timeout);

    // SAFETY: `set` and `timeout` are valid for the call, the signal info is not asked for.
    let signal = unsafe { libc::sigtimedwait(set.as_ref(), std::ptr::null_mut(), timeout.as_ref()) };

    if signal < 0 {
        return None;
    }

    Signal::try_from(signal).ok()
}
