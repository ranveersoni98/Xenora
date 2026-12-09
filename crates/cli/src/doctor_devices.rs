// SPDX-License-Identifier: GPL-3.0-or-later

//! Read-only device snapshots for `xenora doctor`.

#[derive(Default)]
pub(super) struct DeviceStatus {
    pub(super) audio_count: Option<u32>,
    pub(super) default_output: Option<bool>,
    pub(super) controller_count: Option<usize>,
    /// Name of the system-default Metal device, as reported by Metal itself.
    /// `Some(None)` means the query ran and found no device; `None` means the
    /// query was unavailable on this build target.
    pub(super) metal_default_device: Option<Option<String>>,
    /// `-[MTLDevice recommendedMaxWorkingSetSize]` in bytes, when queried.
    pub(super) metal_recommended_working_set_bytes: Option<u64>,
    /// `-[MTLDevice maxBufferLength]` in bytes, when queried.
    pub(super) metal_max_buffer_length: Option<u64>,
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

    #[link(name = "Metal", kind = "framework")]
    unsafe extern "C" {
        // MTLCreateSystemDefaultDevice returns a retained (+1) MTLDevice or null.
        fn MTLCreateSystemDefaultDevice() -> *mut c_void;
    }

    pub(super) fn query() -> DeviceStatus {
        let (name, working_set, max_buffer) = metal_device_facts();
        DeviceStatus {
            audio_count: audio_device_count(),
            default_output: default_output_present(),
            controller_count: connected_controller_count(),
            metal_default_device: Some(name),
            metal_recommended_working_set_bytes: working_set,
            metal_max_buffer_length: max_buffer,
        }
    }

    fn metal_device_facts() -> (Option<String>, Option<u64>, Option<u64>) {
        autoreleasepool(|_| {
            // SAFETY: MTLCreateSystemDefaultDevice follows the Create rule; the
            // retained device is released by dropping the Retained wrapper.
            let raw = unsafe { MTLCreateSystemDefaultDevice() };
            if raw.is_null() {
                return (None, None, None);
            }
            // SAFETY: raw is a +1 retained MTLDevice from the Create rule.
            let Some(device) = (unsafe { Retained::<AnyObject>::from_raw(raw.cast()) }) else {
                return (None, None, None);
            };
            let name = metal_device_name(&device);
            // MTLDevice.h properties; both return NSUInteger byte counts.
            let working_set: usize = unsafe { msg_send![&*device, recommendedMaxWorkingSetSize] };
            let max_buffer: usize = unsafe { msg_send![&*device, maxBufferLength] };
            (
                name,
                (working_set > 0).then_some(working_set as u64),
                (max_buffer > 0).then_some(max_buffer as u64),
            )
        })
    }

    fn metal_device_name(device: &Retained<AnyObject>) -> Option<String> {
        let name: Option<Retained<AnyObject>> = unsafe { msg_send![&**device, name] };
        let name = name?;
        // SAFETY: -[NSString UTF8String] returns a NUL-terminated pointer
        // owned by the string, which outlives this copy.
        let utf8: *const std::ffi::c_char = unsafe { msg_send![&*name, UTF8String] };
        if utf8.is_null() {
            return None;
        }
        let text = unsafe { std::ffi::CStr::from_ptr(utf8) }
            .to_str()
            .ok()?
            .to_owned();
        // Only a short printable label without separators is reportable;
        // anything else stays unreported rather than leaking through.
        (!text.is_empty()
            && text.len() <= 64
            && text.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            && !text.contains(['/', '\\', ':']))
        .then_some(text)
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
