// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH};
const I: &[(&str, &str)] = &[
    ("gameconfighelper.dll", "GetCurrentPackageGameConfig"),
    (
        "api-ms-win-appmodel-runtime-l1-1-0.dll",
        "GetCurrentPackageId",
    ),
];
#[test]
fn no_package_hresult_preserves_configuration_object() {
    let mut g = Guest::new(I, &[]);
    let original: Vec<u8> = (0..0x600).map(|i| (i % 251) as u8).collect();
    g.memory.write_bytes(SCRATCH, &original).unwrap();
    let hr = g.call(I[0].1, &[SCRATCH]);
    assert_eq!(hr, 0x8007_3d54);
    assert!((hr as u32 as i32) < 0);
    let mut after = vec![0; original.len()];
    g.memory.read_bytes(SCRATCH, &mut after).unwrap();
    assert_eq!(after, original);
    g.memory.write_u32(SCRATCH + 0x800, 32).unwrap();
    assert_eq!(g.call(I[1].1, &[SCRATCH + 0x800, 0]), 15700);
}
#[test]
fn no_package_path_never_dereferences_unavailable_output() {
    let mut g = Guest::new(I, &[]);
    assert_eq!(g.call(I[0].1, &[0]), 0x8007_3d54);
    assert_eq!(g.call(I[0].1, &[u64::MAX]), 0x8007_3d54);
}
