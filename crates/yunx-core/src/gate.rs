use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// First-launch import gate: blocks lazy core initialization until the user decides
/// whether to import legacy data from `~/.yunx-desktop` (or until timeout).
#[derive(Clone, Default)]
pub struct ImportGate {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl ImportGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Block core initialization until `release()` is called.
    pub fn arm(&self) {
        let mut armed = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        *armed = true;
    }

    /// Release all waiting core initializers (idempotent).
    pub fn release(&self) {
        let (lock, cv) = &*self.inner;
        let mut armed = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *armed {
            *armed = false;
            cv.notify_all();
        }
    }

    pub fn is_armed(&self) -> bool {
        *self.inner.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait until disarmed or `timeout` elapses. Returns `true` if released, `false` on timeout.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut armed = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *armed {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, res) = cv
                .wait_timeout(armed, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            armed = next;
            if res.timed_out() && *armed {
                return false;
            }
        }
        true
    }
}
