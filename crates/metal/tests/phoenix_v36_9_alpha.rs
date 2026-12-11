// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(all(target_arch = "aarch64", target_os = "macos", feature = "gpu-tests"))]
use xenora_metal::NativeCompute;
#[test]
fn phoenix_v36_9_alpha_clear_and_readback() {
    let gpu = NativeCompute::new().unwrap();
    let a = gpu
        .phoenix_v16_place_msaa(17, 9, 1, false, 65536, None)
        .unwrap();
    for alpha in [0, 127, 255] {
        gpu.phoenix_v18_clear_msaa(&a, Some([255, 64, 32, alpha]), None, None)
            .unwrap();
        assert_eq!(
            gpu.phoenix_v369_read_alpha(&a).unwrap(),
            vec![alpha; 17 * 9]
        );
    }
}
