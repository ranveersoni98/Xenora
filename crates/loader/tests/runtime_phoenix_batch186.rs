// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH};
const IMPORTS: &[(&str, &str)] = &[
    ("shell32.dll", "ShellExecuteW"),
    ("kernel32.dll", "GetLastError"),
];
#[test]
fn restricted_shell_returns_access_denied_without_guest_mutation() {
    let mut g = Guest::new(IMPORTS, &[]);
    g.memory.write_u64(SCRATCH, 0xfeed1234).unwrap();
    assert_eq!(g.call("ShellExecuteW", &[0, 0, SCRATCH, 0, 0, 1]), 5);
    assert_eq!(g.call("GetLastError", &[]), 5);
    assert_eq!(g.memory.read_u64(SCRATCH).unwrap(), 0xfeed1234);
}
