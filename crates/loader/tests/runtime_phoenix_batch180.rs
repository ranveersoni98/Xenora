// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH, THREAD_A, THREAD_B, routine};
const I: &[(&str, &str)] = &[
    ("ntdll.dll", "RtlSubscribeWnfStateChangeNotification"),
    (
        "ntdll.dll",
        "RtlUnsubscribeWnfNotificationWaitForCompletion",
    ),
    ("xenora_wnf.dll", "XenoraDispatchWnfNotification"),
];
#[test]
fn cancelled_subscription_cannot_dispatch_queued_change() {
    let mut g = Guest::new(I, &[vec![0x31, 0xc0, 0xc3]]);
    let name = 0x424242;
    assert!(g.state.publish_guest_wnf_state(name, 1, b"initial"));
    assert_eq!(
        g.call(I[0].1, &[SCRATCH, name, 1, routine(0), 0, 0, 0, 0]),
        0
    );
    let h = g.u64_at(SCRATCH);
    assert_ne!(h, 0);
    assert!(g.state.publish_guest_wnf_state(name, 2, b"pending"));
    assert_eq!(g.on(THREAD_B).call(I[1].1, &[h]), 0xc00000bb);
    assert_eq!(g.on(THREAD_A).call(I[1].1, &[h]), 0);
    assert_eq!(g.call(I[2].1, &[h]), 0xc000000d);
    assert_eq!(g.call(I[1].1, &[h]), 0xc000000d);
    assert_eq!(g.call(I[1].1, &[0]), 0xc000000d);
}
