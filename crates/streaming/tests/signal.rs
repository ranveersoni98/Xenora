// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use xenora_streaming::signal::{EventMode, MAX_SIGNAL_WAIT, StreamEvent, StreamFence, WaitError};

const ZERO: Duration = Duration::ZERO;
const WAIT: Duration = Duration::from_secs(2);
const SHORT: Duration = Duration::from_millis(25);

#[test]
fn fence_values_are_monotonic_and_pre_signaled_waits_succeed() {
    let fence = StreamFence::new(7);
    assert_eq!(fence.value(), 7);
    assert_eq!(fence.wait_at_least(6, ZERO), Ok(true));
    assert_eq!(fence.wait_at_least(7, ZERO), Ok(true));
    assert_eq!(fence.wait_at_least(8, ZERO), Ok(false));
    fence.signal(4);
    fence.signal(7);
    assert_eq!(fence.value(), 7);
    fence.signal(u64::MAX);
    assert_eq!(fence.wait_at_least(u64::MAX, ZERO), Ok(true));
    fence.signal(0);
    assert_eq!(fence.value(), u64::MAX);
}

#[test]
fn fence_releases_waiters_only_after_their_targets_are_reached() {
    let fence = Arc::new(StreamFence::new(0));
    let ready = Arc::new(Barrier::new(3));
    let mut workers = Vec::new();
    let mut receivers = Vec::new();
    for target in [3, 5] {
        let (send, receive) = mpsc::channel();
        let fence = Arc::clone(&fence);
        let ready = Arc::clone(&ready);
        workers.push(thread::spawn(move || {
            ready.wait();
            send.send(fence.wait_at_least(target, WAIT)).unwrap();
        }));
        receivers.push(receive);
    }
    ready.wait();
    fence.signal(3);
    assert_eq!(receivers[0].recv_timeout(WAIT).unwrap(), Ok(true));
    assert_eq!(receivers[1].try_recv(), Err(mpsc::TryRecvError::Empty));
    fence.signal(2);
    assert_eq!(fence.value(), 3);
    fence.signal(5);
    assert_eq!(receivers[1].recv_timeout(WAIT).unwrap(), Ok(true));
    for worker in workers {
        worker.join().unwrap();
    }
}

#[test]
fn manual_reset_releases_all_waiters_and_retains_signal_until_reset() {
    let event = Arc::new(StreamEvent::new(EventMode::ManualReset, false));
    let ready = Arc::new(Barrier::new(4));
    let mut workers = Vec::new();
    for _ in 0..3 {
        let event = Arc::clone(&event);
        let ready = Arc::clone(&ready);
        workers.push(thread::spawn(move || {
            ready.wait();
            event.wait(WAIT)
        }));
    }
    ready.wait();
    event.set();
    for worker in workers {
        assert_eq!(worker.join().unwrap(), Ok(true));
    }
    assert!(event.is_set());
    assert_eq!(event.wait(ZERO), Ok(true));
    assert_eq!(event.wait(ZERO), Ok(true));
    event.reset();
    assert!(!event.is_set());
    assert_eq!(event.wait(ZERO), Ok(false));
    event.set();
    assert_eq!(event.wait(ZERO), Ok(true));
}

#[test]
fn auto_reset_grants_one_waiter_and_repeated_sets_coalesce() {
    let event = Arc::new(StreamEvent::new(EventMode::AutoReset, false));
    let ready = Arc::new(Barrier::new(3));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let event = Arc::clone(&event);
        let ready = Arc::clone(&ready);
        workers.push(thread::spawn(move || {
            ready.wait();
            event.wait(Duration::from_secs(1)).unwrap()
        }));
    }
    ready.wait();
    event.set();
    let released = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .filter(|&signaled| signaled)
        .count();
    assert_eq!(released, 1);
    assert!(!event.is_set());

    event.set();
    event.set();
    assert!(event.is_set());
    assert_eq!(event.wait(ZERO), Ok(true));
    assert!(!event.is_set());
    assert_eq!(event.wait(ZERO), Ok(false));
    event.set();
    event.reset();
    assert_eq!(event.wait(ZERO), Ok(false));

    let initially_set = StreamEvent::new(EventMode::AutoReset, true);
    assert_eq!(initially_set.wait(ZERO), Ok(true));
    assert_eq!(initially_set.wait(ZERO), Ok(false));
}

#[test]
fn waits_use_real_timeouts_and_refuse_values_above_limit() {
    let fence = StreamFence::new(0);
    let start = Instant::now();
    assert_eq!(fence.wait_at_least(1, SHORT), Ok(false));
    assert!(start.elapsed() >= SHORT);
    for mode in [EventMode::ManualReset, EventMode::AutoReset] {
        let event = StreamEvent::new(mode, false);
        let start = Instant::now();
        assert_eq!(event.wait(SHORT), Ok(false));
        assert!(start.elapsed() >= SHORT);
        let excessive = MAX_SIGNAL_WAIT + Duration::from_nanos(1);
        assert_eq!(event.wait(excessive), Err(WaitError::TimeoutLimit));
        event.set();
        assert_eq!(event.wait(excessive), Err(WaitError::TimeoutLimit));
        assert!(event.is_set());
        assert_eq!(event.wait(MAX_SIGNAL_WAIT), Ok(true));
    }
    assert_eq!(
        fence.wait_at_least(0, MAX_SIGNAL_WAIT + Duration::from_nanos(1)),
        Err(WaitError::TimeoutLimit)
    );
    assert_eq!(fence.wait_at_least(0, MAX_SIGNAL_WAIT), Ok(true));
}
