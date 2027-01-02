// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

#[test]
#[ignore = "requires macOS 26 and a Metal 4 device"]
fn capture_compute_pipeline_script() {
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    let source = "#include <metal_stdlib>\nusing namespace metal;\n\
        kernel void capture_entry(device uint *out [[buffer(0)]]) { out[0] = 7u; }";
    let bytes = gpu
        .capture_compute_pipeline_script(source, "capture_entry")
        .expect("capture script");
    assert!(!bytes.is_empty());
    assert!(
        gpu.capture_compute_pipeline_script(source, "absent")
            .is_err()
    );
}
