// SPDX-License-Identifier: GPL-3.0-or-later

//! Resource-exhaustion behaviour at existing bounded seams.
//!
//! Each case drives a real limit with synthetic input and records whether the
//! path recovers cleanly or leaks:
//!
//! - a zero-capacity and a full task queue ([`TaskQueue`]),
//! - cancellation of queued work versus cooperative cancellation of a
//!   running worker,
//! - deadline expiry and a panicking worker,
//! - the guest object-handle table (`MAX_OBJECT_HANDLES`),
//! - Metal timeline epoch allocation failure, which must leave the fence
//!   chain unchanged and retryable.
//!
//! No guest image is executed through the full startup path and no GPU work
//! is submitted.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use support::Guest;
use xenora_loader::tasks::{SubmitError, TaskQueue, TaskResult};
use xenora_metal::timeline::{FenceEpochChain, TimelineSharedEvent};

const IMPORTS: &[(&str, &str)] = &[
    ("KERNEL32.dll", "CreateEventA"),
    ("KERNEL32.dll", "CloseHandle"),
];

#[test]
fn zero_capacity_queue_refuses_all_work() {
    let mut queue = TaskQueue::<u32, u32>::new(0);
    assert_eq!(
        queue.submit(None, || Ok(1), |_, _| {}),
        Err(SubmitError::Full)
    );
    assert!(!queue.dispatch_work(Duration::ZERO));
    assert!(!queue.dispatch_completion());
}

#[test]
fn full_queue_recovers_after_the_completion_is_delivered() {
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&delivered);
    let mut queue = TaskQueue::<u32, u32>::new(1);
    let first = queue
        .submit(
            None,
            || Ok(7),
            move |id, result| sink.lock().unwrap().push((id, result)),
        )
        .expect("first task fits");
    assert_eq!(
        queue.submit(None, || Ok(8), |_, _| {}),
        Err(SubmitError::Full),
        "a queued task occupies the only slot"
    );
    assert!(queue.dispatch_work(Duration::ZERO));
    assert_eq!(
        queue.submit(None, || Ok(9), |_, _| {}),
        Err(SubmitError::Full),
        "an undelivered completion still occupies the only slot"
    );
    assert!(queue.dispatch_completion());
    assert_eq!(
        *delivered.lock().unwrap(),
        vec![(first, TaskResult::Finished(Ok(7)))]
    );
    let second = queue
        .submit(None, || Ok(9), |_, _| {})
        .expect("the slot is free once the completion is delivered");
    assert!(queue.cancel(second));
}

#[test]
fn cancelled_queued_task_delivers_cancelled_exactly_once() {
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&delivered);
    let mut queue = TaskQueue::<u32, u32>::new(2);
    let _first = queue.submit(None, || Ok(1), |_, _| {}).unwrap();
    let second = queue
        .submit(
            None,
            || Ok(2),
            move |id, result| sink.lock().unwrap().push((id, result)),
        )
        .unwrap();
    assert!(queue.cancel(second));
    assert!(!queue.cancel(second), "cancel is idempotent");
    assert!(queue.dispatch_completion());
    assert_eq!(
        *delivered.lock().unwrap(),
        vec![(second, TaskResult::Cancelled)]
    );
    assert!(!queue.dispatch_completion(), "no second delivery");
}

#[test]
fn expired_work_completes_without_running() {
    let ran = Arc::new(AtomicUsize::new(0));
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let mut queue = TaskQueue::<u32, u32>::new(1);
    let flag = Arc::clone(&ran);
    let sink = Arc::clone(&delivered);
    queue
        .submit(
            Some(Duration::from_millis(5)),
            move || {
                flag.fetch_add(1, Ordering::SeqCst);
                Ok(1)
            },
            move |id, result| sink.lock().unwrap().push((id, result)),
        )
        .unwrap();
    queue.advance_time(Duration::from_millis(10));
    assert!(!queue.dispatch_work(Duration::from_millis(10)));
    assert!(queue.dispatch_completion());
    assert_eq!(ran.load(Ordering::SeqCst), 0, "expired work must not run");
    let delivered = delivered.lock().unwrap();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].1, TaskResult::TimedOut);
}

#[test]
fn a_panicking_worker_is_reported_not_propagated() {
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&delivered);
    let mut queue = TaskQueue::<u32, u32>::new(1);
    queue
        .submit(
            None,
            || panic!("synthetic worker panic"),
            move |id, result| sink.lock().unwrap().push((id, result)),
        )
        .unwrap();
    assert!(queue.dispatch_work(Duration::ZERO));
    assert!(queue.dispatch_completion());
    let delivered = delivered.lock().unwrap();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].1, TaskResult::WorkerPanicked);
}

#[test]
fn dropping_a_queue_joins_a_non_cooperative_worker() {
    let mut queue = TaskQueue::<u32, u32>::new(1);
    let id = queue
        .submit(
            None,
            || {
                std::thread::sleep(Duration::from_millis(60));
                Ok(1)
            },
            |_, _| {},
        )
        .unwrap();
    assert!(queue.dispatch_background(Duration::ZERO).unwrap());
    assert!(
        !queue.cancel(id),
        "work submitted without a token cannot be cancelled"
    );
    let started = Instant::now();
    drop(queue);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(40),
        "TaskQueue::drop returned in {elapsed:?} without waiting for the worker"
    );
}

#[test]
fn guest_handle_table_exhaustion_recovers_after_close() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let mut handles = Vec::new();
    // The table is bounded (MAX_OBJECT_HANDLES); stop at the first refusal
    // instead of assuming the exact number of handles already in use.
    for _ in 0..2048 {
        let handle = guest.call("CreateEventA", &[0, 1, 0, 0]);
        if handle == 0 {
            break;
        }
        handles.push(handle);
    }
    assert!(!handles.is_empty(), "no event handle could be created");
    assert!(
        handles.len() < 2048,
        "the handle table never reported exhaustion"
    );
    assert_eq!(
        guest.call("CreateEventA", &[0, 1, 0, 0]),
        0,
        "an exhausted table must fail closed with a null handle"
    );
    for handle in handles {
        assert_ne!(guest.call("CloseHandle", &[handle]), 0);
    }
    assert_ne!(
        guest.call("CreateEventA", &[0, 1, 0, 0]),
        0,
        "closing handles must release capacity"
    );
}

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

#[test]
fn timeline_allocation_failure_leaves_the_fence_retryable() {
    let mut chain = FenceEpochChain::new(FakeEvent::new(0), 0);
    // A rewind/repeat needs a fresh shared event; refusing its allocation
    // must leave the chain unchanged.
    assert!(chain.encode_signal(0, || None).is_err());
    assert!(
        chain.encode_wait(1).is_some(),
        "the failed signal must not have advanced the fence"
    );
    let signals = chain
        .encode_signal(1, || Some(FakeEvent::new(0)))
        .expect("the same signal succeeds once allocation works");
    for (event, raw) in &signals {
        event.set_signaled_value(*raw);
    }
    assert!(chain.wait_satisfied(1));

    // The CPU signal path has the same retry contract.
    let mut rewound = FenceEpochChain::new(FakeEvent::new(5), 5);
    assert!(rewound.cpu_signal(1, || None).is_err());
    assert_eq!(rewound.completed(), 5, "a failed CPU signal changed state");
    rewound
        .cpu_signal(1, || Some(FakeEvent::new(5)))
        .expect("the CPU signal retries after allocation succeeds");
}
