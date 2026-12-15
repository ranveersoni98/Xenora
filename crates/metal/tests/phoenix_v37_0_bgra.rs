// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(all(target_arch = "aarch64", target_os = "macos", feature = "gpu-tests"))]
use xenora_metal::NativeCompute;
#[test]
fn phoenix_v37_0_bgra_clear_upload_readback() {
    let gpu = NativeCompute::new().unwrap();
    let t = gpu
        .phoenix_v370_place_typed(17, 9, 1, false, 65536, None, 87, 1)
        .unwrap();
    gpu.phoenix_v18_clear_msaa(&t, Some([255, 64, 32, 127]), None, None)
        .unwrap();
    assert_eq!(
        gpu.phoenix_v370_read_color(&t).unwrap(),
        [32, 64, 255, 127].repeat(17 * 9)
    );
    assert!(gpu.phoenix_v369_read_alpha(&t).is_err());
    let src: Vec<u8> = (0..17 * 9).flat_map(|i| [i as u8, 31, 127, 255]).collect();
    gpu.phoenix_v370_write_bgra(&t, &src).unwrap();
    assert_eq!(gpu.phoenix_v370_read_color(&t).unwrap(), src);
    assert!(gpu.phoenix_v370_write_bgra(&t, &src[..4]).is_err());
}
#[test]
fn tight_bgra_rows_preserve_distinct_pixels_on_repeated_uploads() {
    let gpu = NativeCompute::new().unwrap();
    // 64 BGRA pixels exactly fill a 256-byte staging row.
    let target = gpu
        .phoenix_v370_place_typed(64, 9, 1, false, 65536, None, 87, 1)
        .unwrap();
    gpu.phoenix_v18_clear_msaa(&target, Some([255, 64, 32, 127]), None, None)
        .unwrap();
    assert_eq!(
        gpu.phoenix_v370_read_color(&target).unwrap(),
        [32, 64, 255, 127].repeat(64 * 9)
    );
    for tag in [3, 197] {
        let pixels: Vec<u8> = (0..9)
            .flat_map(|y| (0..64).flat_map(move |x| [x, y, tag, 255]))
            .collect();
        gpu.phoenix_v370_write_bgra(&target, &pixels).unwrap();
        assert_eq!(gpu.phoenix_v370_read_color(&target).unwrap(), pixels);
    }
}

#[test]
fn phoenix_v77_fmt34_r16g16_float_placement() {
    // DXGI 34 (R16G16_FLOAT) placed single-sample textures must be admitted
    // natively as RG16Float; refusal surfaced as DXGI_ERROR_INVALID_CALL to
    // the guest, which then trapped on its null check (run 49 witness).
    let gpu = NativeCompute::new().unwrap();
    assert!(
        gpu.phoenix_v370_place_typed(17, 9, 1, false, 65536, None, 34, 1)
            .is_ok()
    );
    assert!(
        gpu.phoenix_v370_place_typed(17, 9, 1, false, 4, None, 34, 1)
            .is_err()
    );
    // DXGI 35 (R16G16_UNORM) likewise, as RG16Unorm (run 51 witness).
    assert!(
        gpu.phoenix_v370_place_typed(17, 9, 1, false, 65536, None, 35, 1)
            .is_ok()
    );
    assert!(
        gpu.phoenix_v370_place_typed(17, 9, 1, false, 4, None, 35, 1)
            .is_err()
    );
    // DXGI 16 (R32G32_FLOAT) likewise, as RG32Float (run 52 witness).
    assert!(
        gpu.phoenix_v370_place_typed(17, 9, 1, false, 65536, None, 16, 1)
            .is_ok()
    );
    assert!(
        gpu.phoenix_v370_place_typed(17, 9, 1, false, 4, None, 16, 1)
            .is_err()
    );
    // DXGI 41 (R32_FLOAT) likewise, as R32Float (run 53 witness).
    assert!(
        gpu.phoenix_v370_place_typed(17, 9, 1, false, 65536, None, 41, 1)
            .is_ok()
    );
    assert!(
        gpu.phoenix_v370_place_typed(17, 9, 1, false, 4, None, 41, 1)
            .is_err()
    );
}
