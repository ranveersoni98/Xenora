// SPDX-License-Identifier: GPL-3.0-or-later

//! Process-local, bounded host synchronization for synthetic asset streaming.

use std::fmt;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Maximum permitted duration of a single fence or event wait.
pub const MAX_SIGNAL_WAIT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitError {
    /// The requested wait exceeds [`MAX_SIGNAL_WAIT`].
    TimeoutLimit,
}

impl fmt::Display for WaitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimeoutLimit => write!(f, "signal wait exceeds the 60-second limit"),
        }
    }
}

impl std::error::Error for WaitError {}

fn check_timeout(timeout: Duration) -> Result<(), WaitError> {
    if timeout > MAX_SIGNAL_WAIT {
        return Err(WaitError::TimeoutLimit);
    }
    Ok(())
}

/// A monotonically advancing host completion value.
#[derive(Debug)]
pub struct StreamFence {
    value: Mutex<u64>,
    changed: Condvar,
}

impl StreamFence {
    pub fn new(initial: u64) -> Self {
        Self {
            value: Mutex::new(initial),
            changed: Condvar::new(),
        }
    }

    pub fn value(&self) -> u64 {
        *self.value.lock().expect("stream fence")
    }

    /// Advance to `max(current, value)`. Equal or earlier values have no
    /// effect, including when different host threads signal concurrently.
    pub fn signal(&self, value: u64) {
        let mut current = self.value.lock().expect("stream fence");
        if value > *current {
            *current = value;
            self.changed.notify_all();
        }
    }

    /// Wait until the value reaches `target`. Return false on expiry, or
    /// true immediately if the fence has already reached the target.
    /// A request above [`MAX_SIGNAL_WAIT`] is always rejected.
    pub fn wait_at_least(&self, target: u64, timeout: Duration) -> Result<bool, WaitError> {
        check_timeout(timeout)?;
        let current = self.value.lock().expect("stream fence");
        let (current, _) = self
            .changed
            .wait_timeout_while(current, timeout, |current| *current < target)
            .expect("stream fence");
        Ok(*current >= target)
    }
}

/// Manual reset retains the signal until reset. Auto reset retains one
/// coalescing signal until one waiter consumes it or it is reset explicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventMode {
    ManualReset,
    AutoReset,
}

#[derive(Debug)]
struct EventState {
    set: bool,
    /// A manual-reset signal releases all waiters that were already waiting,
    /// even if another thread resets the persistent signal before they run.
    generation: u64,
}

/// A process-local host event. A zero-duration wait acts as an immediate
/// probe and consumes an available auto-reset signal. Auto-reset waiters
/// compete for one signal without a promised scheduling order.
#[derive(Debug)]
pub struct StreamEvent {
    mode: EventMode,
    state: Mutex<EventState>,
    changed: Condvar,
}

impl StreamEvent {
    pub fn new(mode: EventMode, initial: bool) -> Self {
        Self {
            mode,
            state: Mutex::new(EventState {
                set: initial,
                generation: 0,
            }),
            changed: Condvar::new(),
        }
    }

    /// Set the event. Repeated sets while signaled do not accumulate permits.
    pub fn set(&self) {
        let mut state = self.state.lock().expect("stream event");
        if state.set {
            return;
        }
        state.set = true;
        match self.mode {
            EventMode::ManualReset => {
                state.generation = state.generation.wrapping_add(1);
                self.changed.notify_all();
            }
            EventMode::AutoReset => self.changed.notify_one(),
        }
    }

    /// Clear the persistent signal without releasing additional waiters.
    pub fn reset(&self) {
        self.state.lock().expect("stream event").set = false;
    }

    /// Inspect the current persistent signal without consuming it.
    pub fn is_set(&self) -> bool {
        self.state.lock().expect("stream event").set
    }

    /// Wait for a signal. Return false on expiry. A manual-reset set releases
    /// all current waiters; an auto-reset signal is consumed by one waiter.
    pub fn wait(&self, timeout: Duration) -> Result<bool, WaitError> {
        check_timeout(timeout)?;
        let state = self.state.lock().expect("stream event");
        let generation = state.generation;
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |state| {
                !state.set && state.generation == generation
            })
            .expect("stream event");
        match self.mode {
            EventMode::ManualReset => Ok(state.set || state.generation != generation),
            EventMode::AutoReset => {
                let signaled = state.set;
                state.set = false;
                Ok(signaled)
            }
        }
    }
}
