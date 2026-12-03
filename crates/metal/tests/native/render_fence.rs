// SPDX-License-Identifier: GPL-3.0-or-later

//! Native render-fence timing: only an enqueued producer value can be waited
//! on, a reached value completes a zero-budget wait, and signal values are
//! monotonic.

use std::time::Duration;

use xenora_metal::MetalRenderFence;

use super::{context, native};

const DEADLINE: Duration = Duration::from_secs(1);

fn fence(initial: u64) -> MetalRenderFence {
    native(context().new_render_fence(initial))
}

#[test]
fn an_uncommitted_producer_value_is_refused_instead_of_succeeding() {
    let fence = fence(0);
    let error = fence
        .queue_wait(3, DEADLINE)
        .expect_err("an unenqueued value cannot be waited on");
    assert!(
        error.to_string().contains("not been enqueued"),
        "unexpected error: {error}"
    );
    // The refusal must not have changed the event.
    assert_eq!(native(fence.completed_value()), 0);
}

#[test]
fn a_committed_signal_completes_host_and_queue_waits() {
    let fence = fence(0);
    native(fence.signal(5));
    assert_eq!(native(fence.host_wait(5, DEADLINE)), 5);
    assert!(native(fence.completed_value()) >= 5);

    // A reached value completes immediately, including with a zero budget.
    assert_eq!(native(fence.queue_wait(5, Duration::ZERO)), 5);
}

#[test]
fn queue_waits_only_see_enqueued_values() {
    let fence = fence(0);
    native(fence.signal(7));
    assert_eq!(native(fence.queue_wait(7, DEADLINE)), 7);
    assert!(native(fence.completed_value()) >= 7);
    // A higher value was never enqueued even though the fence is live.
    let error = fence
        .queue_wait(9, DEADLINE)
        .expect_err("value 9 was never enqueued");
    assert!(
        error.to_string().contains("not been enqueued"),
        "unexpected error: {error}"
    );
}

#[test]
fn signal_values_are_monotonic_and_reserved_values_are_refused() {
    let fence = fence(2);
    native(fence.signal(6));
    assert_eq!(native(fence.host_wait(6, DEADLINE)), 6);
    assert!(fence.signal(5).is_err(), "decreasing signal must fail");
    assert!(fence.signal(u64::MAX).is_err(), "reserved value must fail");

    let error = match context().new_render_fence(u64::MAX) {
        Ok(_) => panic!("reserved initial value must fail"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("reserved initial value"),
        "unexpected error: {error}"
    );
}
