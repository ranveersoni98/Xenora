// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(all(target_arch="aarch64",target_os="macos",feature="gpu-tests"))]
use xenora_metal::NativeCompute;
#[test]
fn phoenix_v37_0_bgra_clear_upload_readback(){
    let gpu=NativeCompute::new().unwrap();let t=gpu.phoenix_v370_place_typed(17,9,1,false,65536,None,87,1).unwrap();
    gpu.phoenix_v18_clear_msaa(&t,Some([255,64,32,127]),None,None).unwrap();
    assert_eq!(gpu.phoenix_v370_read_color(&t).unwrap(),[32,64,255,127].repeat(17*9));
    assert!(gpu.phoenix_v369_read_alpha(&t).is_err());
    let src:Vec<u8>=(0..17*9).flat_map(|i|[i as u8,31,127,255]).collect();
    gpu.phoenix_v370_write_bgra(&t,&src).unwrap();assert_eq!(gpu.phoenix_v370_read_color(&t).unwrap(),src);
    assert!(gpu.phoenix_v370_write_bgra(&t,&src[..4]).is_err());
}
