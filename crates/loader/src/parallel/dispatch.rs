// SPDX-License-Identifier: GPL-3.0-or-later

//! Standalone dispatch policy for native worker threads. The default guest
//! scheduler is unchanged. Worker indices describe logical dispatch slots;
//! the operating system decides on which physical processors workers execute.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Instant;

pub type GuestId = u32;
pub const MAX_WORKERS: usize = 64;
/// Match the cooperative runtime's existing limit on simultaneously live guests.
pub const MAX_LIVE_GUESTS: usize = 64;
/// Completed IDs are retained to reject reuse, so bound the lifetime registry
/// separately. A dispatch session must explicitly fail admission at this limit.
pub const MAX_SESSION_GUESTS: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchError {
    InvalidWorkerCount,
    HostParallelismUnavailable,
    InvalidWorker,
    WorkerBusy,
    InvalidAffinity,
    DuplicateGuest,
    Capacity,
    UnknownGuest,
    Closed,
    Poisoned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quiescence {
    Active,
    Waiting,
    /// A sealed dispatch has no running or ready guests and no timed retry.
    /// An external wake can still change this observation.
    Deadlocked,
    Complete,
    Cancelling,
    Cancelled,
}

pub enum Claim<'a> {
    Work(Lease<'a>),
    /// The caller's deadline expired.
    Timeout,
    /// No further work can run without an external wake.
    Deadlocked,
    Complete,
    Cancelled,
}

#[derive(Clone, Copy)]
enum Phase {
    Ready,
    Running { woken: bool },
    Blocked { deadline: Option<Instant> },
    Complete,
}

struct Guest {
    priority: i32,
    affinity: u64,
    phase: Phase,
}

struct State {
    guests: BTreeMap<GuestId, Guest>,
    ready: VecDeque<GuestId>,
    blocked: VecDeque<GuestId>,
    // A bit is set while its logical worker holds a guest lease.
    active: u64,
    // Logical workers currently parked in claim(), distinct from active leases.
    waiting: u64,
    sealed: bool,
    cancelled: bool,
}

impl State {
    fn ready(&mut self, id: GuestId) {
        self.guests.get_mut(&id).expect("registered guest").phase = Phase::Ready;
        self.ready.push_back(id);
    }

    fn retry_expired(&mut self, now: Instant) {
        let count = self.blocked.len();
        for _ in 0..count {
            let id = self.blocked.pop_front().expect("blocked queue");
            if matches!(self.guests[&id].phase,
                Phase::Blocked { deadline: Some(deadline) } if deadline <= now)
            {
                self.ready(id);
            } else {
                self.blocked.push_back(id);
            }
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.blocked
            .iter()
            .filter_map(|id| match self.guests[id].phase {
                Phase::Blocked { deadline } => deadline,
                _ => unreachable!("blocked queue"),
            })
            .min()
    }

    fn quiescence(&self) -> Quiescence {
        if self.cancelled {
            return if self.active == 0 {
                Quiescence::Cancelled
            } else {
                Quiescence::Cancelling
            };
        }
        if self.active != 0 || !self.ready.is_empty() {
            return Quiescence::Active;
        }
        if !self.sealed || self.next_deadline().is_some() {
            return Quiescence::Waiting;
        }
        if self.blocked.is_empty() {
            Quiescence::Complete
        } else {
            Quiescence::Deadlocked
        }
    }
}

pub struct Dispatch {
    workers: usize,
    state: Mutex<State>,
    changed: Condvar,
}

impl Dispatch {
    /// Runtime selection with a caller-provided upper bound.
    pub fn for_host(max_workers: usize) -> Result<Self, DispatchError> {
        Self::validate_worker_count(max_workers)?;
        let available = std::thread::available_parallelism()
            .map_err(|_| DispatchError::HostParallelismUnavailable)?;
        Self::new(available.get().min(max_workers))
    }

    /// Explicit logical topology, including for deterministic policy tests.
    pub fn new(workers: usize) -> Result<Self, DispatchError> {
        Self::validate_worker_count(workers)?;
        Ok(Self {
            workers,
            state: Mutex::new(State {
                guests: BTreeMap::new(),
                ready: VecDeque::new(),
                blocked: VecDeque::new(),
                active: 0,
                waiting: 0,
                sealed: false,
                cancelled: false,
            }),
            changed: Condvar::new(),
        })
    }

    fn validate_worker_count(workers: usize) -> Result<(), DispatchError> {
        if (1..=MAX_WORKERS).contains(&workers) {
            Ok(())
        } else {
            Err(DispatchError::InvalidWorkerCount)
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, DispatchError> {
        self.state.lock().map_err(|_| {
            self.changed.notify_all();
            DispatchError::Poisoned
        })
    }

    pub fn workers(&self) -> usize {
        self.workers
    }

    pub fn affinity_mask(&self) -> u64 {
        u64::MAX >> (MAX_WORKERS - self.workers)
    }

    /// Higher numeric priorities run first; equal priorities retain the order
    /// in which guests became runnable. Guest IDs cannot be reused.
    pub fn submit(&self, id: GuestId, priority: i32, affinity: u64) -> Result<(), DispatchError> {
        if affinity == 0 || affinity & !self.affinity_mask() != 0 {
            return Err(DispatchError::InvalidAffinity);
        }
        let mut state = self.lock()?;
        if state.sealed || state.cancelled {
            return Err(DispatchError::Closed);
        }
        if state.guests.contains_key(&id) {
            return Err(DispatchError::DuplicateGuest);
        }
        let live = state.ready.len() + state.blocked.len() + state.active.count_ones() as usize;
        if live >= MAX_LIVE_GUESTS || state.guests.len() >= MAX_SESSION_GUESTS {
            return Err(DispatchError::Capacity);
        }
        state.guests.insert(
            id,
            Guest {
                priority,
                affinity,
                phase: Phase::Ready,
            },
        );
        state.ready.push_back(id);
        self.changed.notify_all();
        Ok(())
    }

    /// Close admission of new guests; already admitted guests can still run,
    /// yield, block, and be woken.
    pub fn seal(&self) -> Result<(), DispatchError> {
        self.lock()?.sealed = true;
        self.changed.notify_all();
        Ok(())
    }

    /// Stop new claims. Existing leases must be returned before cancellation
    /// is quiescent; execution itself must honor its own bounded run quantum.
    pub fn cancel(&self) -> Result<(), DispatchError> {
        self.lock()?.cancelled = true;
        self.changed.notify_all();
        Ok(())
    }

    /// Request retry of a blocked guest. If a guest is executing a wait probe,
    /// keep its wake pending until the lease is returned. The execution layer
    /// must publish its service-state change before requesting the retry.
    pub fn wake(&self, id: GuestId) -> Result<(), DispatchError> {
        let mut state = self.lock()?;
        if state.cancelled {
            return Err(DispatchError::Closed);
        }
        let guest = state
            .guests
            .get_mut(&id)
            .ok_or(DispatchError::UnknownGuest)?;
        match guest.phase {
            Phase::Running { ref mut woken } => *woken = true,
            Phase::Blocked { .. } => {
                let position = state
                    .blocked
                    .iter()
                    .position(|&blocked| blocked == id)
                    .expect("blocked guest queued");
                state.blocked.remove(position);
                state.ready(id);
            }
            Phase::Ready | Phase::Complete => {}
        }
        self.changed.notify_all();
        Ok(())
    }

    pub fn quiescence(&self) -> Result<Quiescence, DispatchError> {
        let mut state = self.lock()?;
        if !state.cancelled {
            state.retry_expired(Instant::now());
        }
        let status = state.quiescence();
        if status == Quiescence::Active {
            self.changed.notify_all();
        }
        Ok(status)
    }

    /// Snapshot logical worker slots parked for work. A second claim for a
    /// parked worker is rejected just as for a running worker.
    pub fn waiting_workers(&self) -> Result<u64, DispatchError> {
        Ok(self.lock()?.waiting)
    }

    /// Wait for eligible work up to a finite caller deadline. The mutex is
    /// released while sleeping and while the returned lease executes.
    pub fn claim(&self, worker: usize, deadline: Instant) -> Result<Claim<'_>, DispatchError> {
        if worker >= self.workers {
            return Err(DispatchError::InvalidWorker);
        }
        let worker_bit = 1 << worker;
        let mut state = self.lock()?;
        loop {
            if (state.active | state.waiting) & worker_bit != 0 {
                return Err(DispatchError::WorkerBusy);
            }
            if state.cancelled {
                return Ok(Claim::Cancelled);
            }
            let now = Instant::now();
            state.retry_expired(now);
            match state.quiescence() {
                Quiescence::Complete => return Ok(Claim::Complete),
                Quiescence::Deadlocked => return Ok(Claim::Deadlocked),
                _ => {}
            }
            let mut best = None;
            for (position, id) in state.ready.iter().enumerate() {
                let guest = &state.guests[id];
                if guest.affinity & worker_bit != 0
                    && best.is_none_or(|(_, priority)| guest.priority > priority)
                {
                    best = Some((position, guest.priority));
                }
            }
            if let Some((position, _)) = best {
                let id = state.ready.remove(position).expect("ready guest queued");
                state.guests.get_mut(&id).expect("registered guest").phase =
                    Phase::Running { woken: false };
                state.active |= worker_bit;
                return Ok(Claim::Work(Lease {
                    dispatch: self,
                    id,
                    worker_bit,
                    returned: false,
                }));
            }
            // The deadline bounds waiting, not work that is already eligible:
            // a caller polling with an expired deadline still gets a ready
            // guest instead of a timeout that starves it for another turn.
            if now >= deadline {
                return Ok(Claim::Timeout);
            }
            let until = state
                .next_deadline()
                .map_or(deadline, |time| time.min(deadline));
            state.waiting |= worker_bit;
            let (next, _) = self
                .changed
                .wait_timeout(state, until.saturating_duration_since(now))
                .map_err(|_| {
                    self.changed.notify_all();
                    DispatchError::Poisoned
                })?;
            state = next;
            state.waiting &= !worker_bit;
        }
    }
}

enum Return {
    Complete,
    Yield,
    Block(Option<Instant>),
}

/// Exclusive authority to run a guest ID on one logical worker. Dropping an
/// unreturned lease cancels dispatch so abandoned work cannot look complete.
pub struct Lease<'a> {
    dispatch: &'a Dispatch,
    id: GuestId,
    worker_bit: u64,
    returned: bool,
}

impl Lease<'_> {
    pub fn id(&self) -> GuestId {
        self.id
    }

    pub fn complete(mut self) -> Result<(), DispatchError> {
        self.finish(Return::Complete)
    }

    pub fn yield_ready(mut self) -> Result<(), DispatchError> {
        self.finish(Return::Yield)
    }

    /// Return an unsuccessful wait probe for retry on a wake or deadline.
    /// A wake concurrent with the probe forces another ready turn.
    pub fn block(mut self, deadline: Option<Instant>) -> Result<(), DispatchError> {
        self.finish(Return::Block(deadline))
    }

    fn finish(&mut self, disposition: Return) -> Result<(), DispatchError> {
        let mut state = self.dispatch.lock()?;
        let guest = state.guests.get_mut(&self.id).expect("leased guest");
        let Phase::Running { woken } = guest.phase else {
            unreachable!("one lease per running guest");
        };
        match disposition {
            Return::Complete => guest.phase = Phase::Complete,
            Return::Yield => state.ready(self.id),
            Return::Block(deadline) => {
                if woken || deadline.is_some_and(|time| time <= Instant::now()) {
                    state.ready(self.id);
                } else {
                    guest.phase = Phase::Blocked { deadline };
                    state.blocked.push_back(self.id);
                }
            }
        }
        state.active &= !self.worker_bit;
        self.returned = true;
        self.dispatch.changed.notify_all();
        Ok(())
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if self.returned {
            return;
        }
        // A poisoned state is terminal. Do not revisit its invariants or panic
        // in this destructor, which may itself run while unwinding a panic.
        if let Ok(mut state) = self.dispatch.state.lock() {
            if let Some(guest) = state.guests.get_mut(&self.id) {
                guest.phase = Phase::Complete;
            }
            state.cancelled = true;
            state.active &= !self.worker_bit;
        }
        self.dispatch.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::catch_unwind;
    use std::time::Duration;

    #[test]
    fn poisoned_state_reports_failure_and_lease_drop_does_not_panic_again() {
        let dispatch = Dispatch::new(1).unwrap();
        dispatch.submit(1, 0, 1).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // The state guard unwinds before the lease, leaving Drop to encounter
        // a poisoned lock while the original panic is still unwinding.
        let panic = catch_unwind(|| {
            let Claim::Work(_lease) = dispatch.claim(0, deadline).unwrap() else {
                panic!("expected lease");
            };
            let _guard = dispatch.state.lock().unwrap();
            panic!("simulate failure during a state transition");
        });
        assert!(panic.is_err());
        assert!(matches!(
            dispatch.claim(0, deadline),
            Err(DispatchError::Poisoned)
        ));
        assert_eq!(dispatch.quiescence(), Err(DispatchError::Poisoned));
        assert_eq!(dispatch.waiting_workers(), Err(DispatchError::Poisoned));
        assert_eq!(dispatch.cancel(), Err(DispatchError::Poisoned));
        assert_eq!(dispatch.seal(), Err(DispatchError::Poisoned));
        assert_eq!(dispatch.wake(1), Err(DispatchError::Poisoned));
        assert_eq!(dispatch.submit(2, 0, 1), Err(DispatchError::Poisoned));
    }

    #[test]
    fn returning_a_lease_after_lock_poison_reports_error() {
        let dispatch = Dispatch::new(1).unwrap();
        dispatch.submit(1, 0, 1).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let Claim::Work(lease) = dispatch.claim(0, deadline).unwrap() else {
            panic!("expected lease");
        };
        let panic = catch_unwind(|| {
            let _guard = dispatch.state.lock().unwrap();
            panic!("simulate failure during a state transition");
        });
        assert!(panic.is_err());
        assert_eq!(lease.complete(), Err(DispatchError::Poisoned));
    }

    #[test]
    fn ready_work_is_claimed_even_at_an_expired_deadline() {
        let dispatch = Dispatch::new(1).unwrap();
        dispatch.submit(1, 0, 1).unwrap();
        // The deadline bounds waiting, not work that is already eligible: a
        // poll with an expired deadline must take the ready guest instead of
        // reporting a timeout and starving it for another turn.
        let Claim::Work(lease) = dispatch.claim(0, Instant::now()).unwrap() else {
            panic!("ready work must be claimed before the deadline is reported");
        };
        assert_eq!(lease.id(), 1);
        lease.complete().unwrap();
    }
}
