// SPDX-License-Identifier: GPL-3.0-or-later

//! Repeated create/destroy of independent sessions returns to baseline.
//!
//! One iteration builds a fresh guest session (DBT engine, guest memory and
//! service state), calls a handle-allocating service, closes the handle and
//! drops the session. It also runs one CPU-side Metal timeline planning cycle
//! that retains a resource until its fence value is paid. After `N`
//! iterations the test asserts that
//!
//! - live heap bytes (a counting global allocator) are back at baseline,
//! - open file descriptors (`/dev/fd`) are back at baseline,
//! - host threads (`proc_pidinfo(PROC_PIDTASKINFO)`) are back at baseline,
//! - every retained timeline resource was released exactly once.
//!
//! The outer test re-executes itself with `--nocapture` so the harness does
//! not retain captured output in the heap being measured; the inner run does
//! the measurement and its exit status is the outer test's assertion.
//!
//! The Metal part drives the real [`FenceEpochChain`] bookkeeping with a fake
//! shared event, exactly as the timeline unit tests do. It proves resource
//! lifetime planning, not GPU execution.

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

use support::Guest;
use xenora_metal::timeline::{FenceEpochChain, TimelineSharedEvent};

const IMPORTS: &[(&str, &str)] = &[
    ("KERNEL32.dll", "CreateEventA"),
    ("KERNEL32.dll", "CloseHandle"),
];

/// Iterations of the create/destroy cycle.
const SESSIONS: usize = 24;

/// Set in the re-executed child that performs the measurement.
const CHILD_ENV: &str = "XENORA_LIFECYCLE_CHILD";

struct CountingAllocator;

static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwards the same layout to the system allocator.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::SeqCst);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as isize, Ordering::SeqCst);
        // SAFETY: the pointer came from this allocator with the same layout.
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwards the same pointer and layout to the system allocator.
        let new = unsafe { System.realloc(pointer, layout, new_size) };
        if !new.is_null() {
            LIVE_BYTES.fetch_add(new_size as isize - layout.size() as isize, Ordering::SeqCst);
        }
        new
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn live_bytes() -> isize {
    LIVE_BYTES.load(Ordering::SeqCst)
}

fn open_descriptors() -> usize {
    std::fs::read_dir("/dev/fd")
        .expect("macOS exposes open descriptors through /dev/fd")
        .count()
}

fn host_threads() -> i32 {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    // SAFETY: the buffer is a correctly sized, writable proc_taskinfo and the
    // call only writes within it. getpid() is the current process.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast::<c_void>(),
            std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int,
        )
    };
    assert_eq!(
        written as usize,
        std::mem::size_of::<libc::proc_taskinfo>(),
        "proc_pidinfo(PROC_PIDTASKINFO) did not fill the task info"
    );
    // SAFETY: the successful call above initialized the whole structure.
    unsafe { info.assume_init() }.pti_threadnum
}

/// Stand-in for a shared event: a plain counter, exactly as the timeline
/// module's own unit tests use. It proves planning only.
#[derive(Clone, Debug)]
struct FakeEvent(Arc<AtomicUsize>);

impl FakeEvent {
    fn new(value: usize) -> Self {
        Self(Arc::new(AtomicUsize::new(value)))
    }
}

impl TimelineSharedEvent for FakeEvent {
    fn signaled_value(&self) -> u64 {
        self.0.load(Ordering::SeqCst) as u64
    }

    fn set_signaled_value(&self, value: u64) {
        self.0.store(value as usize, Ordering::SeqCst);
    }
}

/// A resource retained by a queued timeline submission. Its drop count is
/// the evidence that the submission table released it.
struct RetainedResource {
    drops: Arc<AtomicUsize>,
}

impl RetainedResource {
    fn new(drops: &Arc<AtomicUsize>) -> Self {
        Self {
            drops: Arc::clone(drops),
        }
    }
}

impl Drop for RetainedResource {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

/// One session: guest runtime plus one Metal timeline planning cycle.
fn run_session(drops: &Arc<AtomicUsize>) {
    let mut guest = Guest::new(IMPORTS, &[]);
    let event = guest.call("CreateEventA", &[0, 1, 0, 0]);
    assert_ne!(event, 0, "CreateEventA returned no handle");
    let closed = guest.call("CloseHandle", &[event]);
    assert_ne!(closed, 0, "CloseHandle rejected a live handle");
    drop(guest);

    // The chain owns the only reference to the queued resource until its
    // fence value is paid. Dropping the chain afterwards must release it.
    let mut chain = FenceEpochChain::new(FakeEvent::new(0), 0);
    let mut queued = Some(RetainedResource::new(drops));
    let signals = chain
        .encode_signal(1, || Some(FakeEvent::new(0)))
        .expect("timeline plans a signal");
    for (event, raw) in &signals {
        event.set_signaled_value(*raw);
    }
    if chain.wait_satisfied(1) {
        queued = None;
    }
    assert!(
        queued.is_none(),
        "timeline read stayed queued after payment"
    );
    drop(signals);
    drop(chain);
}

#[test]
fn independent_sessions_return_to_baseline() {
    if std::env::var_os(CHILD_ENV).is_none() {
        // Re-run this one test without output capture: the harness's captured
        // output buffer is heap that would otherwise grow with every trace
        // line and be counted as session growth.
        let status = std::process::Command::new(
            std::env::current_exe().expect("the test executable path is known"),
        )
        .args([
            "--exact",
            "independent_sessions_return_to_baseline",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .status()
        .expect("the child lifecycle test starts");
        assert!(
            status.success(),
            "the child lifecycle test failed: {status}"
        );
        return;
    }

    // Warm every lazily initialized cache so the baseline is steady state.
    let warm_drops = Arc::new(AtomicUsize::new(0));
    run_session(&warm_drops);
    assert_eq!(warm_drops.load(Ordering::SeqCst), 1);

    let descriptors = open_descriptors();
    let threads = host_threads();
    // Owned by the test for its whole life, so it is part of the baseline.
    let drops = Arc::new(AtomicUsize::new(0));
    let bytes = live_bytes();

    for _ in 0..SESSIONS {
        run_session(&drops);
    }

    let observed_drops = drops.load(Ordering::SeqCst);
    let observed_descriptors = open_descriptors();
    let observed_threads = host_threads();
    let observed_bytes = live_bytes();
    eprintln!(
        "lifecycle: {SESSIONS} sessions; heap {bytes} -> {observed_bytes} bytes, \
         fds {descriptors} -> {observed_descriptors}, threads {threads} -> {observed_threads}, \
         retained resources {observed_drops}"
    );

    assert_eq!(
        observed_drops, SESSIONS,
        "a Metal timeline resource was retained past its fence"
    );
    assert_eq!(
        observed_descriptors, descriptors,
        "a session leaked an open file descriptor"
    );
    assert_eq!(observed_threads, threads, "a session leaked a host thread");
    assert_eq!(
        observed_bytes,
        bytes,
        "a session leaked {} heap bytes",
        observed_bytes - bytes
    );
}
