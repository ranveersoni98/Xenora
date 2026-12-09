// SPDX-License-Identifier: GPL-3.0-or-later

//! Read-only device snapshots for `xenora doctor`.

#[derive(Default)]
pub(super) struct DeviceStatus {
    pub(super) audio_count: Option<u32>,
    pub(super) default_output: Option<bool>,
    pub(super) controller_count: Option<usize>,
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
pub(super) fn query() -> DeviceStatus {
    DeviceStatus::default()
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub(super) fn query() -> DeviceStatus {
    macos::query()
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod macos {
    use std::{ffi::c_void, ptr};

    use objc2::msg_send;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject};

    use super::DeviceStatus;

    // Public macOS SDK declarations in CoreAudio/AudioHardware{,Base}.h.
    const SYSTEM_OBJECT: u32 = 1;
    const UNKNOWN_OBJECT: u32 = 0;
    const DEVICE_ID_BYTES: u32 = size_of::<u32>() as u32;

    #[repr(C)]
    struct PropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    const fn global_main(selector: &[u8; 4]) -> PropertyAddress {
        PropertyAddress {
            selector: u32::from_be_bytes(*selector),
            scope: u32::from_be_bytes(*b"glob"),
            element: 0,
        }
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyDataSize(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: *mut u32,
        ) -> i32;
        fn AudioObjectGetPropertyData(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: *mut u32,
            data: *mut c_void,
        ) -> i32;
    }

    #[link(name = "GameController", kind = "framework")]
    unsafe extern "C" {}

    pub(super) fn query() -> DeviceStatus {
        DeviceStatus {
            audio_count: audio_device_count(),
            default_output: default_output_present(),
            controller_count: connected_controller_count(),
        }
    }

    fn audio_device_count() -> Option<u32> {
        let address = global_main(b"dev#");
        let mut size = 0;
        // SAFETY: The unqualified device-list property returns the byte size of an
        // array of AudioObjectIDs. The address and writable size live through the call.
        let status = unsafe {
            AudioObjectGetPropertyDataSize(SYSTEM_OBJECT, &address, 0, ptr::null(), &mut size)
        };
        (status == 0 && size.is_multiple_of(DEVICE_ID_BYTES)).then_some(size / DEVICE_ID_BYTES)
    }

    fn default_output_present() -> Option<bool> {
        let address = global_main(b"dOut");
        let mut size = DEVICE_ID_BYTES;
        let mut id = UNKNOWN_OBJECT;
        // SAFETY: The unqualified default-output property writes one AudioObjectID.
        // The size and output pointers designate writable storage of the declared size.
        let status = unsafe {
            AudioObjectGetPropertyData(
                SYSTEM_OBJECT,
                &address,
                0,
                ptr::null(),
                &mut size,
                (&mut id as *mut u32).cast(),
            )
        };
        (status == 0 && size == DEVICE_ID_BYTES).then_some(id != UNKNOWN_OBJECT)
    }

    fn connected_controller_count() -> Option<usize> {
        autoreleasepool(|_| {
            let class = AnyClass::get(c"GCController")?;
            // SAFETY: GameController/GCController.h declares +controllers returning
            // NSArray. The retained array stays live for Foundation's NSUInteger count.
            let controllers: Option<Retained<AnyObject>> = unsafe { msg_send![class, controllers] };
            let controllers = controllers?;
            Some(unsafe { msg_send![&*controllers, count] })
        })
    }
}
