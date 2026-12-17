// SPDX-License-Identifier: GPL-3.0-or-later
//! Host-thread primitives for the token-serialized hybrid scheduler
//! (`XENORA_THREADS=host`).
//!
//! Guest code still runs on one thread at a time: a thread executes only
//! while it holds the single [`ExecutionToken`]. A guest thread that
//! blocks releases the token and parks on a [`HostParker`]; a post from
//! the token holder wakes it through the OS, and it re-acquires the token
//! to recheck its guest state. That gives the guest's lock protocols the
//! preemption semantics they assume without ever running two guest
//! threads concurrently, so guest memory and HLE state stay sequential.
//!
//! Both primitives are built to lose no wakeup: a wake that arrives
//! before its park is remembered in the generation word, so the park
//! returns immediately instead of sleeping forever.

use std::sync::{Condvar, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};

/// The single execution token: only its holder runs guest code.
#[derive(Default)]
pub(crate) struct ExecutionToken {
    held: Mutex<bool>,
    released: Condvar,
}

impl ExecutionToken {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Take the token, waiting while another thread holds it.
    pub(crate) fn acquire(&self) {
        let mut held = self.held.lock().expect("execution token");
        while *held {
            held = self.released.wait(held).expect("execution token");
        }
        *held = true;
    }

    /// Release the token and wake one waiter.
    pub(crate) fn release(&self) {
        let mut held = self.held.lock().expect("execution token");
        *held = false;
        self.released.notify_one();
    }
}

/// A one-word parker whose wakeups are counted, not latched: `wake`
/// increments the generation and `park(expected)` returns as soon as the
/// generation differs from `expected`, so a wake between the caller's
/// check and its park is observed instead of lost.
#[derive(Default)]
pub(crate) struct HostParker {
    generation: AtomicU64,
    lock: Mutex<()>,
    changed: Condvar,
}

impl HostParker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The current generation; snapshot it before checking guest state
    /// and pass it to [`Self::park`].
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Wake every parked waiter.
    pub(crate) fn wake(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        // Notify under the lock so a waiter that observed the generation
        // change cannot re-check between our increment and notification.
        let _guard = self.lock.lock().expect("host parker");
        self.changed.notify_all();
    }

    /// Park until the generation differs from `expected`, or until
    /// `deadline` (`performance_count` units) passes; returns the current
    /// generation. Returns immediately when a wake already happened.
    pub(crate) fn park(&self, expected: u64, deadline: Option<u64>) -> u64 {
        let mut guard = self.lock.lock().expect("host parker");
        loop {
            let now = self.generation.load(Ordering::Acquire);
            if now != expected {
                return now;
            }
            guard = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_sub(self.clock_now());
                    if remaining == 0 {
                        return now;
                    }
                    self.changed
                        .wait_timeout(guard, std::time::Duration::from_micros(remaining))
                        .expect("host parker")
                        .0
                }
                None => self.changed.wait(guard).expect("host parker"),
            };
        }
    }

    /// Monotonic microseconds for deadlines. Injectable so tests do not
    /// sleep on the wall clock.
    fn clock_now(&self) -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let start = START.get_or_init(std::time::Instant::now);
        start.elapsed().as_micros() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn token_serializes_holders() {
        let token = Arc::new(ExecutionToken::new());
        let inside = Arc::new(AtomicU64::new(0));
        let peak = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let token = Arc::clone(&token);
            let inside = Arc::clone(&inside);
            let peak = Arc::clone(&peak);
            handles.push(std::thread::spawn(move || {
                for _ in 0..50 {
                    token.acquire();
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    inside.fetch_sub(1, Ordering::SeqCst);
                    token.release();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1, "two guest threads ran together");
    }

    #[test]
    fn wake_before_park_is_not_lost() {
        let parker = Arc::new(HostParker::new());
        let seen = parker.generation();
        parker.wake();
        // The wake already happened: parking on the stale generation
        // must return immediately instead of blocking.
        let start = std::time::Instant::now();
        let now = parker.park(seen, None);
        assert_ne!(now, seen);
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn park_wakes_on_concurrent_wake() {
        let parker = Arc::new(HostParker::new());
        let seen = parker.generation();
        let waiter = {
            let parker = Arc::clone(&parker);
            std::thread::spawn(move || parker.park(seen, None))
        };
        std::thread::sleep(Duration::from_millis(20));
        parker.wake();
        let woke = waiter.join().unwrap();
        assert_ne!(woke, seen);
    }

    #[test]
    fn park_deadline_expires_without_wake() {
        let parker = HostParker::new();
        let seen = parker.generation();
        let start = std::time::Instant::now();
        let now = parker.park(seen, Some(parker.clock_now() + 20_000));
        assert_eq!(now, seen);
        assert!(start.elapsed() >= Duration::from_millis(15));
    }
}
