use std::{sync::Arc, time::Duration};

use parking_lot::{Condvar, Mutex};

/// Counts the PHP requests in flight in a worker process, so that it only accepts a connection
/// while a PHP worker is free. The other processes take the connections meanwhile.
pub struct Gate {
    inflight: Mutex<usize>,
    freed: Condvar,
    capacity: usize,
}

impl Gate {
    pub fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            inflight: Mutex::new(0),
            freed: Condvar::new(),
            capacity: capacity.max(1),
        })
    }

    pub fn enter(self: &Arc<Self>) -> Permit {
        *self.inflight.lock() += 1;
        Permit(self.clone())
    }

    /// Waits until a PHP worker is free. Returns `false` if none was after `timeout`.
    pub fn wait_free(&self, timeout: Duration) -> bool {
        let mut inflight = self.inflight.lock();

        if *inflight < self.capacity {
            return true;
        }

        self.freed.wait_for(&mut inflight, timeout);
        *inflight < self.capacity
    }
}

/// A request in flight, until dropped.
pub struct Permit(Arc<Gate>);

impl Drop for Permit {
    fn drop(&mut self) {
        *self.0.inflight.lock() -= 1;
        self.0.freed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_a_free_worker() {
        let gate = Gate::new(1);
        assert!(gate.wait_free(Duration::ZERO));

        let permit = gate.enter();
        assert!(!gate.wait_free(Duration::from_millis(10)));

        let waiter = {
            let gate = gate.clone();
            std::thread::spawn(move || gate.wait_free(Duration::from_secs(5)))
        };
        std::thread::sleep(Duration::from_millis(20));
        drop(permit);

        assert!(waiter.join().unwrap());
    }
}
