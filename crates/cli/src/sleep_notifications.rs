// SPDX-License-Identifier: GPL-3.0-or-later

//! Sleep/wake policy for the present-window run loop.
//!
//! # Verdict
//!
//! Xenora does not observe system sleep or wake today: no `NSWorkspace`
//! notification is registered anywhere in the workspace. The present-window
//! loop anchors its frame grid on `std::time::Instant`
//! (`crates/cli/src/present_window.rs:3098-3141`) and the guest performance
//! counter (QPC) is `OnceLock<Instant>` elapsed time
//! (`crates/loader/src/services_parts/clock.rs:10-20`). Nothing rebases either
//! across a sleep, so the loop currently depends on the host clock's sleep
//! semantics by accident rather than by policy. This module supplies that
//! policy as a pure state machine; the `NSWorkspace` observer itself is not
//! implemented here (the integration plan is below).
//!
//! # What AppKit posts (primary source)
//!
//! - `NSWorkspaceWillSleepNotification`: "A notification that the workspace
//!   posts before the device goes to sleep." An observer "can delay sleep for
//!   up to 30 seconds while handling this notification."
//! - `NSWorkspaceDidWakeNotification`: "A notification that the workspace
//!   posts when the device wakes from sleep."
//! - `NSWorkspaceWillPowerOffNotification`: "A notification that the workspace
//!   posts when the user requests a logout or powers off the device."
//!
//! Apple requires all three to be observed on `NSWorkspace.notificationCenter`
//! (the default notification center never receives them). Header:
//! `AppKit.framework/Versions/C/Headers/NSWorkspace.h:319-326`.
//!
//! Docs:
//! - <https://developer.apple.com/documentation/appkit/nsworkspace/willsleepnotification>
//! - <https://developer.apple.com/documentation/appkit/nsworkspace/didwakenotification>
//! - <https://developer.apple.com/documentation/appkit/nsworkspace/willpoweroffnotification>
//!
//! # Policy
//!
//! The machine has four states, `Running -> WillSleep -> Slept -> Awake`; a
//! second sleep cycle starts from `Awake`. It is clock-source agnostic: it
//! derives how much of the sleep the monotonic clock counted from the two
//! readings supplied at the notification boundaries, rather than assuming
//! whether macOS `Instant` counts sleep.
//!
//! - **On suspend** (`WillSleep`, `WillPowerOff`): pause the display link and
//!   remember both readings. Nothing else -- the process is frozen after the
//!   handler returns, so no join or flush can run to completion anyway.
//! - **On wake** (`DidWake`): rebase the frame grid and the `[fps]` sampler,
//!   hold the guest QPC by the sleep portion of the monotonic advance, resume
//!   the display link, release parked waits, and mark pre-sleep frames stale.
//!   Deadlines are *rebased*, never drained: an eight-hour sleep must not fire
//!   thousands of catch-up ticks.
//! - **Parked waits**: the mailbox condvar wait
//!   (`present_window.rs:3126-3140`) must stay bounded by its
//!   `condvar_deadline`, because the main thread has to return to the run loop
//!   before AppKit can deliver the wake notification at all. The AppKit wait
//!   uses `NSDate` (wall clock, which counts sleep) so it expires promptly on
//!   wake; the condvar `wait_timeout` clock is the one whose sleep semantics
//!   must not be assumed.
//! - **Wall clock**: only QPC is held. `now_filetime` (`clock.rs:6-7`) must
//!   keep jumping across sleep, because it models a wall clock.
//!
//! # Integration plan (not implemented here)
//!
//! Line references are to the tree as of this writing.
//!
//! 1. **Platform observer.** `objc2-app-kit`'s `NSWorkspace` feature is not
//!    enabled (`crates/cli/Cargo.toml:39-52`), so the observer cannot compile
//!    without a dependency change outside this task's file scope. Planned
//!    shape: register block observers for the three notifications on
//!    `NSWorkspace::sharedWorkspace().notificationCenter()` on the main
//!    thread, feed each event plus a [`ClockReading`] (monotonic: `Instant`;
//!    continuous: `mach_continuous_time`) into a shared [`SleepMachine`],
//!    publish the returned [`SleepTransition`], and `notify_all` the mailbox
//!    condvar. Keep it behind `#[cfg(all(target_arch = "aarch64",
//!    target_os = "macos"))]` like the rest of the platform layer.
//! 2. **Run-loop consumption.** Apply pending transitions at the loop top
//!    (`present_window.rs:3063`) and after the blocking wait returns
//!    (`present_window.rs:3141`).
//! 3. **Frame grid.** On wake set `last_drained_at = Some(Instant::now())`
//!    (`present_window.rs:3098-3109`, late-wait re-anchor at `:3104`) so the
//!    next wait is one full period out instead of firing on a stale deadline.
//! 4. **`[fps]` sampler.** `poll` advances one bucket per elapsed second
//!    (`present_window.rs:777-784`) and the catch-up loops drain those empty
//!    buckets (`:919-924`, `:958-963`). On wake set `bucket_start = now` and
//!    `last_presented_at = Some(now)` instead of draining the whole sleep.
//! 5. **Guest clock.** Subtract the accumulated QPC hold in
//!    `performance_count` (`clock.rs:10-20`), and only there.
//! 6. **Stale frames.** Reuse the existing drain-and-count-as-dropped path
//!    (`present_window.rs:1440-1466`) so the present/dropped conservation
//!    still holds.
//! 7. **Display link.** Extend the existing pause policy
//!    (`present_window.rs:3323-3332`) to suspend while asleep and resume only
//!    after the rebase.

use std::time::Duration;

/// One reading of the host time sources, taken at a notification boundary.
///
/// The two clocks exist because they disagree across sleep: `monotonic` is
/// the timebase the guest QPC is derived from (host `Instant`), `continuous`
/// counts through sleep (`mach_continuous_time`). Which of them counts sleep
/// on a given macOS release is deliberately not assumed: [`SleepMachine`]
/// compares the two deltas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockReading {
    /// Monotonic reading, the timebase QPC is derived from.
    pub monotonic: Duration,
    /// Reading of a clock that keeps counting while the machine sleeps.
    pub continuous: Duration,
}

impl ClockReading {
    pub const fn new(monotonic: Duration, continuous: Duration) -> Self {
        Self {
            monotonic,
            continuous,
        }
    }
}

/// State of the sleep machine: `Running -> WillSleep -> Slept -> Awake`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SleepState {
    /// Normal operation, before the first sleep.
    #[default]
    Running,
    /// A sleep (or power-off) notification was received; the process may be
    /// frozen at any moment.
    WillSleep,
    /// A wake notification was processed and its rebase computed, but the run
    /// loop has not acknowledged applying it yet.
    Slept,
    /// Post-wake steady state; equivalent to [`Self::Running`] for all
    /// behavior, kept distinct so the full sequence is observable.
    Awake,
}

impl SleepState {
    /// Whether the machine can start a new sleep cycle.
    pub const fn is_running(self) -> bool {
        matches!(self, Self::Running | Self::Awake)
    }

    /// Whether the process may currently be asleep.
    pub const fn is_suspended(self) -> bool {
        matches!(self, Self::WillSleep | Self::Slept)
    }
}

/// Inputs to [`SleepMachine::on_event`], one per observed notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepEvent {
    /// `NSWorkspaceWillSleepNotification`.
    WillSleep,
    /// `NSWorkspaceDidWakeNotification`.
    DidWake,
    /// `NSWorkspaceWillPowerOffNotification`; treated as a suspend without an
    /// expected wake (a cancelled logout still delivers `DidWake`).
    WillPowerOff,
    /// Host acknowledgement: the run loop applied the wake actions. Moves
    /// `Slept -> Awake` so a duplicate `DidWake` cannot rebase twice.
    Resumed,
}

/// Tunables for what the machine asks the run loop to do. Defaults enable
/// every safe action; a test or a lean configuration can disable them
/// individually without changing the clock accounting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleepPolicy {
    pub pause_display_link_on_sleep: bool,
    pub resume_display_link_on_wake: bool,
    pub wake_parked_waits_on_wake: bool,
    pub rebase_frame_grid_on_wake: bool,
    pub reset_fps_sampler_on_wake: bool,
    pub drop_stale_frames_on_wake: bool,
}

impl Default for SleepPolicy {
    fn default() -> Self {
        Self {
            pause_display_link_on_sleep: true,
            resume_display_link_on_wake: true,
            wake_parked_waits_on_wake: true,
            rebase_frame_grid_on_wake: true,
            reset_fps_sampler_on_wake: true,
            drop_stale_frames_on_wake: true,
        }
    }
}

/// Side effects the run loop should apply for one transition. All fields
/// default to "do nothing", so an ignored or duplicate event yields
/// `SleepActions::default()`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SleepActions {
    /// Suspend the display link before sleep.
    pub pause_display_link: bool,
    /// Resume the display link after the rebase.
    pub resume_display_link: bool,
    /// `notify_all` parked waits so they recompute their deadlines.
    pub wake_parked_waits: bool,
    /// Re-anchor the frame grid to "now".
    pub rebase_frame_grid: bool,
    /// Re-anchor the `[fps]` sampler instead of draining catch-up buckets.
    pub reset_fps_sampler: bool,
    /// Discard frames captured before the sleep (counted as dropped).
    pub drop_queued_frames: bool,
    /// Amount to add to the guest QPC offset so the guest clock does not
    /// advance across the sleep. Zero when the monotonic clock already froze.
    pub qpc_hold: Duration,
    /// Continuous time elapsed across the sleep, for logging. Never fed into
    /// `[fps]` gap statistics.
    pub slept: Duration,
}

/// Result of one event: the new state and the side effects to apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleepTransition {
    pub state: SleepState,
    pub actions: SleepActions,
}

/// Pure sleep state machine; see the module documentation for the policy.
#[derive(Clone, Debug)]
pub struct SleepMachine {
    policy: SleepPolicy,
    state: SleepState,
    /// Readings captured at suspend, consumed by the matching wake.
    suspended_at: Option<ClockReading>,
    /// Monotonic time held back from the guest QPC across all sleeps so far.
    qpc_hold: Duration,
    /// Sum of the continuous sleep durations observed so far.
    total_slept: Duration,
}

impl Default for SleepMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl SleepMachine {
    pub fn new() -> Self {
        Self::with_policy(SleepPolicy::default())
    }

    pub fn with_policy(policy: SleepPolicy) -> Self {
        Self {
            policy,
            state: SleepState::Running,
            suspended_at: None,
            qpc_hold: Duration::ZERO,
            total_slept: Duration::ZERO,
        }
    }

    pub const fn state(&self) -> SleepState {
        self.state
    }

    /// Accumulated hold between raw monotonic time and guest QPC.
    pub const fn qpc_hold(&self) -> Duration {
        self.qpc_hold
    }

    /// Total continuous time spent asleep since construction.
    pub const fn total_slept(&self) -> Duration {
        self.total_slept
    }

    /// Guest QPC reading for a raw monotonic reading: the monotonic clock
    /// minus everything held back across sleeps. Saturating, so it is
    /// monotonic for any input.
    pub fn guest_qpc(&self, monotonic: Duration) -> Duration {
        monotonic.saturating_sub(self.qpc_hold)
    }

    /// Feed one notification. Duplicate and spurious events are ignored
    /// (they return the current state with no actions), which is what makes
    /// the machine safe to drive from an observer that may deliver twice.
    #[must_use]
    pub fn on_event(&mut self, event: SleepEvent, now: ClockReading) -> SleepTransition {
        let actions = match event {
            SleepEvent::WillSleep | SleepEvent::WillPowerOff => self.begin_sleep(now),
            SleepEvent::DidWake => self.wake(now),
            SleepEvent::Resumed => self.resume(),
        };
        SleepTransition {
            state: self.state,
            actions,
        }
    }

    fn begin_sleep(&mut self, now: ClockReading) -> SleepActions {
        // Only a running machine can suspend; a repeat notification while
        // already suspended must not overwrite the captured reading.
        if !self.state.is_running() {
            return SleepActions::default();
        }
        self.state = SleepState::WillSleep;
        self.suspended_at = Some(now);
        SleepActions {
            pause_display_link: self.policy.pause_display_link_on_sleep,
            ..SleepActions::default()
        }
    }

    fn wake(&mut self, now: ClockReading) -> SleepActions {
        if self.state != SleepState::WillSleep {
            return SleepActions::default();
        }
        let Some(then) = self.suspended_at.take() else {
            return SleepActions::default();
        };
        self.state = SleepState::Slept;

        let slept = now.continuous.saturating_sub(then.continuous);
        let advanced = now.monotonic.saturating_sub(then.monotonic);
        // The part of the monotonic advance attributable to the sleep. A
        // frozen clock advances ~0, a clock that counts sleep advances ~slept,
        // and the clamp keeps a clock running ahead of the continuous one from
        // holding more than actually slept.
        let qpc_hold = advanced.min(slept);

        self.total_slept = self.total_slept.saturating_add(slept);
        self.qpc_hold = self.qpc_hold.saturating_add(qpc_hold);

        SleepActions {
            resume_display_link: self.policy.resume_display_link_on_wake,
            wake_parked_waits: self.policy.wake_parked_waits_on_wake,
            rebase_frame_grid: self.policy.rebase_frame_grid_on_wake,
            reset_fps_sampler: self.policy.reset_fps_sampler_on_wake,
            drop_queued_frames: self.policy.drop_stale_frames_on_wake,
            qpc_hold,
            slept,
            ..SleepActions::default()
        }
    }

    fn resume(&mut self) -> SleepActions {
        if self.state == SleepState::Slept {
            self.state = SleepState::Awake;
        }
        SleepActions::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);
    const HOUR: Duration = Duration::from_secs(3600);

    fn reading(monotonic: Duration, continuous: Duration) -> ClockReading {
        ClockReading::new(monotonic, continuous)
    }

    /// One test over synthetic event sequences: each block is an independent
    /// scenario on a fresh (or deliberately continued) machine.
    #[test]
    fn synthetic_sleep_sequences() {
        // 1. The monotonic clock counts sleep: the whole gap is held, the
        //    guest QPC is continuous, and the full state sequence is walked.
        let mut machine = SleepMachine::new();
        assert_eq!(machine.state(), SleepState::Running);
        let before = machine.guest_qpc(SEC * 10);
        assert_eq!(before, SEC * 10);

        let suspend = machine.on_event(SleepEvent::WillSleep, reading(SEC * 10, SEC * 100));
        assert_eq!(suspend.state, SleepState::WillSleep);
        assert!(suspend.actions.pause_display_link);
        assert!(!suspend.actions.resume_display_link);
        assert_eq!(suspend.actions.qpc_hold, Duration::ZERO);

        let wake = machine.on_event(
            SleepEvent::DidWake,
            reading(SEC * 10 + HOUR * 8, SEC * 100 + HOUR * 8),
        );
        assert_eq!(wake.state, SleepState::Slept);
        assert_eq!(wake.actions.slept, HOUR * 8);
        assert_eq!(wake.actions.qpc_hold, HOUR * 8);
        assert!(wake.actions.rebase_frame_grid);
        assert!(wake.actions.reset_fps_sampler);
        assert!(wake.actions.resume_display_link);
        assert!(wake.actions.wake_parked_waits);
        assert!(wake.actions.drop_queued_frames);
        assert_eq!(
            machine.guest_qpc(SEC * 10 + HOUR * 8),
            before,
            "QPC must not advance across a sleep"
        );

        let resumed = machine.on_event(
            SleepEvent::Resumed,
            reading(SEC * 10 + HOUR * 8, SEC * 100 + HOUR * 8),
        );
        assert_eq!(resumed.state, SleepState::Awake);
        assert_eq!(resumed.actions, SleepActions::default());

        // A duplicate wake after acknowledgement must not rebase again.
        let duplicate = machine.on_event(SleepEvent::DidWake, reading(SEC * 11, SEC * 110));
        assert_eq!(duplicate.state, SleepState::Awake);
        assert_eq!(duplicate.actions, SleepActions::default());

        // A second cycle from Awake accumulates the hold.
        let guest_before_second = machine.guest_qpc(SEC * 10 + HOUR * 8 + SEC * 5);
        assert_eq!(guest_before_second, SEC * 15);
        let _ = machine.on_event(
            SleepEvent::WillSleep,
            reading(
                SEC * 10 + HOUR * 8 + SEC * 5,
                SEC * 100 + HOUR * 8 + SEC * 5,
            ),
        );
        let second_wake = machine.on_event(
            SleepEvent::DidWake,
            reading(
                SEC * 10 + HOUR * 9 + SEC * 5,
                SEC * 100 + HOUR * 9 + SEC * 5,
            ),
        );
        assert_eq!(second_wake.actions.slept, HOUR);
        assert_eq!(second_wake.actions.qpc_hold, HOUR);
        assert_eq!(
            machine.guest_qpc(SEC * 10 + HOUR * 9 + SEC * 5),
            guest_before_second
        );
        assert_eq!(machine.qpc_hold(), HOUR * 9);
        assert_eq!(machine.total_slept(), HOUR * 9);

        // 2. The monotonic clock froze across sleep: nothing to hold, and the
        //    guest QPC is already continuous.
        let mut frozen = SleepMachine::new();
        let _ = frozen.on_event(SleepEvent::WillSleep, reading(SEC * 7, SEC * 50));
        let wake = frozen.on_event(SleepEvent::DidWake, reading(SEC * 7, SEC * 50 + HOUR * 2));
        assert_eq!(wake.actions.slept, HOUR * 2);
        assert_eq!(wake.actions.qpc_hold, Duration::ZERO);
        assert_eq!(frozen.guest_qpc(SEC * 7), SEC * 7);

        // 3. Partial advance: the clock counted a third of the sleep.
        let mut partial = SleepMachine::new();
        let _ = partial.on_event(
            SleepEvent::WillSleep,
            reading(Duration::ZERO, Duration::ZERO),
        );
        let wake = partial.on_event(SleepEvent::DidWake, reading(HOUR, HOUR * 3));
        assert_eq!(wake.actions.slept, HOUR * 3);
        assert_eq!(wake.actions.qpc_hold, HOUR);
        assert_eq!(partial.guest_qpc(HOUR), Duration::ZERO);

        // 4. Duplicate suspend keeps the first reading and does not re-pause.
        let mut repeated = SleepMachine::new();
        let _ = repeated.on_event(
            SleepEvent::WillSleep,
            reading(Duration::ZERO, Duration::ZERO),
        );
        let again = repeated.on_event(SleepEvent::WillSleep, reading(SEC * 100, SEC * 100));
        assert_eq!(again.state, SleepState::WillSleep);
        assert_eq!(again.actions, SleepActions::default());
        let wake = repeated.on_event(SleepEvent::DidWake, reading(SEC * 10, SEC * 10));
        assert_eq!(wake.actions.slept, SEC * 10, "first reading must win");

        // 5. Spurious events in Running are ignored.
        let mut idle = SleepMachine::new();
        for event in [SleepEvent::DidWake, SleepEvent::Resumed] {
            let transition = idle.on_event(event, reading(SEC, SEC));
            assert_eq!(transition.state, SleepState::Running, "{event:?}");
            assert_eq!(transition.actions, SleepActions::default(), "{event:?}");
        }

        // 6. Power-off suspends like sleep; a cancelled logout still wakes.
        let mut power = SleepMachine::new();
        let off = power.on_event(SleepEvent::WillPowerOff, reading(SEC, SEC));
        assert_eq!(off.state, SleepState::WillSleep);
        assert!(off.actions.pause_display_link);
        let wake = power.on_event(SleepEvent::DidWake, reading(SEC * 2, SEC * 2));
        assert_eq!(wake.state, SleepState::Slept);
        assert_eq!(wake.actions.slept, SEC);

        // 7. Policy switches suppress side effects but not clock accounting.
        let mut lean = SleepMachine::with_policy(SleepPolicy {
            pause_display_link_on_sleep: false,
            resume_display_link_on_wake: false,
            wake_parked_waits_on_wake: false,
            rebase_frame_grid_on_wake: false,
            reset_fps_sampler_on_wake: false,
            drop_stale_frames_on_wake: false,
        });
        let suspend = lean.on_event(
            SleepEvent::WillSleep,
            reading(Duration::ZERO, Duration::ZERO),
        );
        assert_eq!(suspend.actions, SleepActions::default());
        let wake = lean.on_event(SleepEvent::DidWake, reading(HOUR, HOUR));
        assert!(!wake.actions.resume_display_link);
        assert!(!wake.actions.rebase_frame_grid);
        assert_eq!(wake.actions.qpc_hold, HOUR);
        assert_eq!(wake.actions.slept, HOUR);
    }
}
