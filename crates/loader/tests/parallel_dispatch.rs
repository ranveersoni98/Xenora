#[path = "../src/parallel/dispatch.rs"]
mod dispatch;

use dispatch::{
    Claim, Dispatch, DispatchError, Lease, MAX_LIVE_GUESTS, MAX_SESSION_GUESTS, MAX_WORKERS,
    Quiescence,
};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

fn limit() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn wait_until_parked(dispatch: &Dispatch, worker: usize) {
    let deadline = limit();
    while dispatch.waiting_workers().unwrap() & (1 << worker) == 0 {
        assert!(Instant::now() < deadline, "worker never parked");
        thread::sleep(Duration::from_millis(1));
    }
}

fn take(dispatch: &Dispatch, worker: usize) -> Lease<'_> {
    match dispatch.claim(worker, limit()).unwrap() {
        Claim::Work(lease) => lease,
        _ => panic!("expected a guest lease"),
    }
}

#[test]
fn logical_topology_and_affinity_are_checked() {
    assert!(matches!(
        Dispatch::new(0),
        Err(DispatchError::InvalidWorkerCount)
    ));
    assert!(matches!(
        Dispatch::new(MAX_WORKERS + 1),
        Err(DispatchError::InvalidWorkerCount)
    ));
    assert_eq!(
        Dispatch::new(MAX_WORKERS).unwrap().affinity_mask(),
        u64::MAX
    );
    let host = Dispatch::for_host(2).unwrap();
    assert_eq!(
        host.workers(),
        thread::available_parallelism().unwrap().get().min(2)
    );
    let dispatch = Dispatch::new(2).unwrap();
    assert_eq!(dispatch.affinity_mask(), 0b11);
    assert_eq!(
        dispatch.submit(1, 0, 0),
        Err(DispatchError::InvalidAffinity)
    );
    assert_eq!(
        dispatch.submit(1, 0, 0b100),
        Err(DispatchError::InvalidAffinity)
    );
    assert!(matches!(
        dispatch.claim(2, limit()),
        Err(DispatchError::InvalidWorker)
    ));
    assert_eq!(dispatch.wake(100), Err(DispatchError::UnknownGuest));
    dispatch.submit(1, 0, 1).unwrap();
    assert_eq!(dispatch.submit(1, 0, 1), Err(DispatchError::DuplicateGuest));
    take(&dispatch, 0).complete().unwrap();
    assert_eq!(dispatch.submit(1, 0, 1), Err(DispatchError::DuplicateGuest));
    dispatch.seal().unwrap();
    assert_eq!(dispatch.submit(2, 0, 1), Err(DispatchError::Closed));
    assert_eq!(dispatch.quiescence().unwrap(), Quiescence::Complete);
    assert!(matches!(
        dispatch.claim(0, limit()).unwrap(),
        Claim::Complete
    ));
}

#[test]
fn priority_fifo_and_worker_affinity_select_only_eligible_guests() {
    let dispatch = Dispatch::new(2).unwrap();
    dispatch.submit(1, 5, 0b11).unwrap();
    dispatch.submit(2, 5, 0b11).unwrap();
    dispatch.submit(3, 0, 0b01).unwrap();
    dispatch.submit(4, 10, 0b10).unwrap();
    dispatch.submit(5, 5, 0b11).unwrap();
    dispatch.seal().unwrap();
    let first = take(&dispatch, 0);
    assert_eq!(first.id(), 1);
    let high = take(&dispatch, 1);
    assert_eq!(high.id(), 4);
    assert!(matches!(
        dispatch.claim(0, limit()),
        Err(DispatchError::WorkerBusy)
    ));
    high.complete().unwrap();
    first.yield_ready().unwrap();
    for expected in [2, 5, 1, 3] {
        let lease = take(&dispatch, 0);
        assert_eq!(lease.id(), expected);
        lease.complete().unwrap();
    }
    assert_eq!(dispatch.quiescence().unwrap(), Quiescence::Complete);
}

#[test]
fn native_workers_hold_distinct_guest_leases_at_the_same_time() {
    let dispatch = Arc::new(Dispatch::new(2).unwrap());
    for id in [10, 11] {
        dispatch.submit(id, 0, 0b11).unwrap();
    }
    dispatch.seal().unwrap();
    let (claimed_tx, claimed_rx) = mpsc::channel();
    let mut workers = Vec::new();
    let mut releases = Vec::new();
    for worker in 0..2 {
        let dispatch = Arc::clone(&dispatch);
        let claimed = claimed_tx.clone();
        let (release_tx, release_rx) = mpsc::channel();
        releases.push(release_tx);
        workers.push(thread::spawn(move || {
            let lease = take(&dispatch, worker);
            claimed.send((worker, lease.id())).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            lease.complete().unwrap();
        }));
    }
    let first = claimed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let second = claimed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_ne!(first.0, second.0);
    let mut guests = [first.1, second.1];
    guests.sort_unstable();
    assert_eq!(guests, [10, 11]);
    assert_eq!(dispatch.quiescence().unwrap(), Quiescence::Active);
    for release in releases {
        release.send(()).unwrap();
    }
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(dispatch.quiescence().unwrap(), Quiescence::Complete);
}

#[test]
fn wake_during_wait_probe_cannot_be_lost_before_park() {
    let dispatch = Arc::new(Dispatch::new(2).unwrap());
    dispatch.submit(7, 0, 0b11).unwrap();
    let lease = take(&dispatch, 0);
    let other = Arc::clone(&dispatch);
    let (woken_tx, woken_rx) = mpsc::channel();
    let sender = thread::spawn(move || {
        other.wake(7).unwrap();
        other.wake(7).unwrap();
        woken_tx.send(()).unwrap();
    });
    woken_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    lease.block(None).unwrap();
    sender.join().unwrap();
    let retry = take(&dispatch, 1);
    assert_eq!(retry.id(), 7);
    retry.block(None).unwrap();
    dispatch.seal().unwrap();
    assert_eq!(dispatch.quiescence().unwrap(), Quiescence::Deadlocked);
    assert!(matches!(
        dispatch.claim(0, limit()).unwrap(),
        Claim::Deadlocked
    ));
    dispatch.wake(7).unwrap();
    take(&dispatch, 0).complete().unwrap();
    assert_eq!(dispatch.quiescence().unwrap(), Quiescence::Complete);
}

#[test]
fn claim_wakes_when_blocked_guest_is_signalled() {
    let dispatch = Arc::new(Dispatch::new(2).unwrap());
    dispatch.submit(7, 0, 0b10).unwrap();
    take(&dispatch, 1).block(None).unwrap();
    let waiting = Arc::clone(&dispatch);
    let (started_tx, started_rx) = mpsc::channel();
    let waiter = thread::spawn(move || {
        started_tx.send(()).unwrap();
        let retry = take(&waiting, 1);
        assert_eq!(retry.id(), 7);
        retry.complete().unwrap();
    });
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    wait_until_parked(&dispatch, 1);
    assert!(matches!(
        dispatch.claim(1, limit()),
        Err(DispatchError::WorkerBusy)
    ));
    dispatch.wake(7).unwrap();
    waiter.join().unwrap();
    dispatch.seal().unwrap();
    assert_eq!(dispatch.quiescence().unwrap(), Quiescence::Complete);
}

#[test]
fn deadline_retry_and_claim_timeout_are_bounded() {
    let dispatch = Dispatch::new(2).unwrap();
    dispatch.submit(9, 0, 0b10).unwrap();
    let deadline = Instant::now() + Duration::from_millis(50);
    take(&dispatch, 1).block(Some(deadline)).unwrap();
    dispatch.seal().unwrap();
    assert!(matches!(
        dispatch.claim(0, Instant::now()).unwrap(),
        Claim::Timeout
    ));
    let retry = take(&dispatch, 1);
    assert_eq!(retry.id(), 9);
    assert!(Instant::now() >= deadline);
    retry.complete().unwrap();
    assert!(matches!(
        dispatch.claim(0, limit()).unwrap(),
        Claim::Complete
    ));

    let open = Dispatch::new(1).unwrap();
    let deadline = Instant::now() + Duration::from_millis(10);
    assert!(matches!(open.claim(0, deadline).unwrap(), Claim::Timeout));
    assert!(Instant::now() >= deadline);
}

#[test]
fn cancellation_wakes_waiters_and_drains_in_flight_leases() {
    let dispatch = Arc::new(Dispatch::new(2).unwrap());
    dispatch.submit(1, 0, 0b01).unwrap();
    let running = take(&dispatch, 0);
    let waiting = Arc::clone(&dispatch);
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let waiter = thread::spawn(move || {
        started_tx.send(()).unwrap();
        assert!(matches!(
            waiting.claim(1, limit()).unwrap(),
            Claim::Cancelled
        ));
        done_tx.send(()).unwrap();
    });
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    wait_until_parked(&dispatch, 1);
    dispatch.cancel().unwrap();
    assert_eq!(dispatch.quiescence().unwrap(), Quiescence::Cancelling);
    assert_eq!(dispatch.wake(1), Err(DispatchError::Closed));
    // The waiter must observe cancellation before its claim deadline and
    // while the running guest still holds its lease.
    done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(dispatch.waiting_workers().unwrap(), 0);
    running.yield_ready().unwrap();
    waiter.join().unwrap();
    assert_eq!(dispatch.quiescence().unwrap(), Quiescence::Cancelled);
    assert!(matches!(
        dispatch.claim(0, limit()).unwrap(),
        Claim::Cancelled
    ));
}

#[test]
fn abandoning_a_lease_is_terminal_cancellation() {
    let dispatch = Dispatch::new(1).unwrap();
    dispatch.submit(1, 0, 1).unwrap();
    dispatch.seal().unwrap();
    drop(take(&dispatch, 0));
    assert_eq!(dispatch.quiescence().unwrap(), Quiescence::Cancelled);
    assert!(matches!(
        dispatch.claim(0, limit()).unwrap(),
        Claim::Cancelled
    ));
}

#[test]
fn capacity_bounds_live_guests_and_retained_ids() {
    let dispatch = Dispatch::new(1).unwrap();
    for id in 0..MAX_LIVE_GUESTS as u32 {
        dispatch.submit(id, 0, 1).unwrap();
    }
    assert_eq!(
        dispatch.submit(MAX_LIVE_GUESTS as u32, 0, 1),
        Err(DispatchError::Capacity)
    );
    for id in 0..MAX_LIVE_GUESTS as u32 {
        let lease = take(&dispatch, 0);
        assert_eq!(lease.id(), id);
        lease.complete().unwrap();
    }
    for id in MAX_LIVE_GUESTS as u32..MAX_SESSION_GUESTS as u32 {
        dispatch.submit(id, 0, 1).unwrap();
        take(&dispatch, 0).complete().unwrap();
    }
    assert_eq!(
        dispatch.submit(MAX_SESSION_GUESTS as u32, 0, 1),
        Err(DispatchError::Capacity)
    );
    assert_eq!(dispatch.submit(0, 0, 1), Err(DispatchError::DuplicateGuest));
    dispatch.seal().unwrap();
    assert_eq!(dispatch.quiescence().unwrap(), Quiescence::Complete);
}
