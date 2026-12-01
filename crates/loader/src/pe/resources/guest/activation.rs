// SPDX-License-Identifier: GPL-3.0-or-later

//! The bounded, identity-only activation context service. Sources are embedded
//! manifests in explicitly available guest PE files. No assembly probing,
//! external manifest files, process defaults, side-by-side binding redirects or
//! context inheritance are implemented. Context activation is thread-local.
//!
//! Public contract: https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-actctxw
//! https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-createactctxw
//! https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-activateactctx
//! https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-deactivateactctx
//! https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-getcurrentactctx
//! https://learn.microsoft.com/en-us/windows/win32/sbscs/reference-counting-activation-contexts

use super::{
    EN_US, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOACCESS, ERROR_NOT_ENOUGH_MEMORY,
    ERROR_NOT_SUPPORTED, ERROR_RESOURCE_LANG_NOT_FOUND, ERROR_RESOURCE_NAME_NOT_FOUND,
    ERROR_RESOURCE_TYPE_NOT_FOUND, Encoding, KERNEL32, ResourceRuntime, WinResult, register_call,
    register_call_with_failure,
};
use crate::imports::ImportRegistry;
use crate::memory::GuestMemory;
use crate::pe::resources::manifest::{Manifest, ManifestError, read_manifest};
use crate::pe::resources::{ResourceIdentifier, ResourceTable};
use crate::services::ServicesState;
use std::collections::BTreeMap;
use std::sync::Arc;

const ERROR_SXS_MANIFEST_FORMAT_ERROR: u32 = 14004;
const ERROR_SXS_MANIFEST_PARSE_ERROR: u32 = 14005;

// Both ACTCTXA and ACTCTXW have this layout on the guest's Win64 ABI.
const ACTCTX_SIZE: usize = 56;
const LANGID_VALID: u32 = 0x02;
const RESOURCE_NAME_VALID: u32 = 0x08;
const HMODULE_VALID: u32 = 0x80;
const DOCUMENTED_FLAGS: u32 = 0xbf;
const SUPPORTED_FLAGS: u32 = LANGID_VALID | RESOURCE_NAME_VALID | HMODULE_VALID;
const FORCE_EARLY_DEACTIVATION: u32 = 1;
const RT_MANIFEST: ResourceIdentifier = ResourceIdentifier::Id(24);

// Opaque process-local identities, disjoint from resource and ordinary handles.
const HANDLE_BASE: u64 = 0x0000_0007_fa00_0000;
const COOKIE_BASE: u64 = 0x0000_0007_fb00_0000;
const MAX_SERIAL: u64 = 0x00ff_ffff;
// Xenora policy limits, not Win32 limits.
const MAX_CONTEXTS: usize = 1024;
const MAX_ACTIVE_FRAMES: usize = 4096;
const MAX_IDENTITY_BYTES: usize = 8192;

struct Context {
    // The validated metadata survives the unloading of its source image.
    _manifest: Manifest,
    external_refs: u32,
    active_refs: u32,
}

#[derive(Clone, Copy)]
struct Frame {
    context: u64,
    cookie: u64,
}

#[derive(Default)]
pub(super) struct ActivationState {
    contexts: BTreeMap<u64, Context>,
    stacks: BTreeMap<u64, Vec<Frame>>,
    next_handle: u64,
    next_cookie: u64,
    active_frames: usize,
}

impl ActivationState {
    fn create(&mut self, manifest: Manifest) -> WinResult<u64> {
        let identity_size = manifest.name.len()
            + manifest
                .processor_architecture
                .as_ref()
                .map_or(0, String::len)
            + manifest.language.as_ref().map_or(0, String::len)
            + manifest.public_key_token.as_ref().map_or(0, String::len);
        if self.contexts.len() >= MAX_CONTEXTS
            || self.next_handle >= MAX_SERIAL
            || identity_size > MAX_IDENTITY_BYTES
        {
            return Err(ERROR_NOT_ENOUGH_MEMORY);
        }
        self.next_handle += 1;
        let handle = HANDLE_BASE + self.next_handle;
        self.contexts.insert(
            handle,
            Context {
                _manifest: manifest,
                external_refs: 1,
                active_refs: 0,
            },
        );
        Ok(handle)
    }

    fn add_ref(&mut self, handle: u64) -> WinResult<()> {
        if handle != 0 {
            let context = self.contexts.get_mut(&handle).ok_or(ERROR_INVALID_HANDLE)?;
            context.external_refs = context
                .external_refs
                .checked_add(1)
                .ok_or(ERROR_NOT_ENOUGH_MEMORY)?;
        }
        Ok(())
    }

    fn remove_unreferenced(&mut self, handle: u64) {
        if self
            .contexts
            .get(&handle)
            .is_some_and(|context| context.external_refs == 0 && context.active_refs == 0)
        {
            self.contexts.remove(&handle);
        }
    }

    fn release(&mut self, handle: u64) -> WinResult<()> {
        if handle != 0 {
            let context = self.contexts.get_mut(&handle).ok_or(ERROR_INVALID_HANDLE)?;
            context.external_refs = context
                .external_refs
                .checked_sub(1)
                .ok_or(ERROR_INVALID_HANDLE)?;
            self.remove_unreferenced(handle);
        }
        Ok(())
    }

    fn activate(
        &mut self,
        teb: u64,
        handle: u64,
        write_cookie: impl FnOnce(u64) -> WinResult<()>,
    ) -> WinResult<()> {
        if handle != 0 && !self.contexts.contains_key(&handle) {
            return Err(ERROR_INVALID_HANDLE);
        }
        if self.active_frames >= MAX_ACTIVE_FRAMES || self.next_cookie >= MAX_SERIAL {
            return Err(ERROR_NOT_ENOUGH_MEMORY);
        }
        let cookie = COOKIE_BASE + self.next_cookie + 1;
        // Failure to write to the guest has no activation effect.
        write_cookie(cookie)?;
        if let Some(context) = self.contexts.get_mut(&handle) {
            // Bounded by the process-wide active frame limit.
            context.active_refs += 1;
        }
        self.next_cookie += 1;
        self.active_frames += 1;
        self.stacks.entry(teb).or_default().push(Frame {
            context: handle,
            cookie,
        });
        Ok(())
    }

    fn drop_frames(&mut self, frames: impl IntoIterator<Item = Frame>) {
        for frame in frames {
            self.active_frames -= 1;
            if let Some(context) = self.contexts.get_mut(&frame.context) {
                context.active_refs -= 1;
                self.remove_unreferenced(frame.context);
            }
        }
    }

    fn deactivate(&mut self, teb: u64, flags: u32, cookie: u64) -> WinResult<()> {
        if flags != 0 && flags != FORCE_EARLY_DEACTIVATION {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let stack = self.stacks.get_mut(&teb).ok_or(ERROR_INVALID_PARAMETER)?;
        let index = stack
            .iter()
            .position(|frame| frame.cookie == cookie)
            .ok_or(ERROR_INVALID_PARAMETER)?;
        let at_top = index + 1 == stack.len();
        if flags == 0 && !at_top {
            // Windows raises STATUS_SXS_EARLY_DEACTIVATION. The exception
            // path is outside the bounded activation service; refuse without
            // altering the stack. Missing cookies also fail (Windows raises
            // STATUS_SXS_INVALID_DEACTIVATION).
            return Err(ERROR_NOT_SUPPORTED);
        }
        if flags == FORCE_EARLY_DEACTIVATION && at_top {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let removed = stack.split_off(index);
        if stack.is_empty() {
            self.stacks.remove(&teb);
        }
        self.drop_frames(removed);
        Ok(())
    }

    fn current(
        &mut self,
        teb: u64,
        write_handle: impl FnOnce(u64) -> WinResult<()>,
    ) -> WinResult<()> {
        let handle = self
            .stacks
            .get(&teb)
            .and_then(|stack| stack.last())
            .map_or(0, |frame| frame.context);
        if self
            .contexts
            .get(&handle)
            .is_some_and(|ctx| ctx.external_refs == u32::MAX)
        {
            return Err(ERROR_NOT_ENOUGH_MEMORY);
        }
        write_handle(handle)?;
        self.add_ref(handle)
    }

    pub(super) fn retire_thread(&mut self, teb: u64) {
        if let Some(stack) = self.stacks.remove(&teb) {
            self.drop_frames(stack);
        }
    }
}

fn manifest_from_image(
    bytes: &[u8],
    table: Option<&ResourceTable>,
    name: Option<&ResourceIdentifier>,
    language: Option<u16>,
) -> WinResult<Manifest> {
    let resource_type = table
        .and_then(|table| {
            table
                .types
                .iter()
                .find(|entry| entry.identifier == RT_MANIFEST)
        })
        .ok_or(ERROR_RESOURCE_TYPE_NOT_FOUND)?;
    // When no explicit name is supplied, search the first embedded manifest.
    let name = match name {
        Some(name) => name,
        None => {
            &resource_type
                .names
                .first()
                .ok_or(ERROR_RESOURCE_NAME_NOT_FOUND)?
                .identifier
        }
    };
    let resource_name = resource_type
        .names
        .iter()
        .find(|entry| &entry.identifier == name)
        .ok_or(ERROR_RESOURCE_NAME_NOT_FOUND)?;
    // Xenora's synthetic user and system locale is en-US. The manifest
    // contract tries the requested ID (including explicit neutral), then
    // the specific and primary language of the user/system, then neutral.
    let mut languages = language.into_iter().chain([EN_US, EN_US & 0x03ff, 0]);
    let data = languages
        .find_map(|id| {
            resource_name
                .languages
                .iter()
                .find(|entry| entry.language == id)
        })
        .map(|entry| &entry.data)
        .ok_or(ERROR_RESOURCE_LANG_NOT_FOUND)?;
    let payload = data.payload(bytes).ok_or(ERROR_SXS_MANIFEST_FORMAT_ERROR)?;
    let manifest = read_manifest(payload).map_err(|error| match error {
        ManifestError::TooLarge => ERROR_NOT_ENOUGH_MEMORY,
        ManifestError::InvalidEncoding | ManifestError::InvalidXml => {
            ERROR_SXS_MANIFEST_PARSE_ERROR
        }
        ManifestError::InvalidManifest => ERROR_SXS_MANIFEST_FORMAT_ERROR,
        ManifestError::UnsupportedXml | ManifestError::UnsupportedManifest => ERROR_NOT_SUPPORTED,
    })?;
    // The guest is AMD64. Identity metadata explicitly for another processor
    // or a shared signed assembly is outside the bounded private context.
    if manifest
        .processor_architecture
        .as_deref()
        .is_some_and(|arch| arch != "*" && !arch.eq_ignore_ascii_case("amd64"))
        || manifest.public_key_token.is_some()
    {
        return Err(ERROR_NOT_SUPPORTED);
    }
    Ok(manifest)
}

fn create_context(
    runtime: &ResourceRuntime,
    state: &ServicesState,
    memory: &GuestMemory,
    address: u64,
    encoding: Encoding,
) -> WinResult<u64> {
    let mut header = [0u8; 8];
    memory
        .read_bytes(address, &mut header)
        .map_err(|_| ERROR_NOACCESS)?;
    let size = u32::from_le_bytes(header[..4].try_into().unwrap());
    let flags = u32::from_le_bytes(header[4..].try_into().unwrap());
    if size as usize != ACTCTX_SIZE || flags & !DOCUMENTED_FLAGS != 0 {
        return Err(ERROR_INVALID_PARAMETER);
    }
    if flags & !SUPPORTED_FLAGS != 0 {
        return Err(ERROR_NOT_SUPPORTED);
    }
    let mut record = [0u8; ACTCTX_SIZE];
    memory
        .read_bytes(address, &mut record)
        .map_err(|_| ERROR_NOACCESS)?;
    let pointer = |at: usize| u64::from_le_bytes(record[at..at + 8].try_into().unwrap());
    let language =
        (flags & LANGID_VALID != 0).then(|| u16::from_le_bytes(record[18..20].try_into().unwrap()));
    let resource_name = if flags & RESOURCE_NAME_VALID != 0 {
        let value = pointer(32);
        if value == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        Some(encoding.read_identifier(memory, value)?)
    } else {
        None
    };
    let manifest = if flags & HMODULE_VALID != 0 {
        let handle = pointer(48);
        if handle == 0 {
            return Err(ERROR_INVALID_HANDLE);
        }
        let image = runtime.module(handle)?;
        manifest_from_image(
            &image.bytes,
            image.table.as_ref(),
            resource_name.as_ref(),
            language,
        )?
    } else {
        let source = pointer(8);
        if source == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let source = encoding.read_string(memory, source)?;
        runtime.with_file(state, &source, |bytes, table, _dll| {
            manifest_from_image(bytes, table, resource_name.as_ref(), language)
        })?
    };
    runtime
        .activation
        .lock()
        .expect("activation contexts")
        .create(manifest)
}

pub(super) fn register(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    runtime: &Arc<ResourceRuntime>,
) {
    for (symbol, encoding) in [
        ("CreateActCtxA", Encoding::Ansi),
        ("CreateActCtxW", Encoding::Wide),
    ] {
        register_call_with_failure(
            registry,
            state,
            runtime,
            KERNEL32,
            symbol,
            u64::MAX,
            move |runtime, state, args, _, memory| {
                create_context(runtime, state, memory, args.rcx, encoding)
            },
        );
    }
    register_call(
        registry,
        state,
        runtime,
        KERNEL32,
        "ActivateActCtx",
        |runtime, _, args, teb, memory| {
            runtime
                .activation
                .lock()
                .expect("activation contexts")
                .activate(teb, args.rcx, |cookie| {
                    memory
                        .write_u64(args.rdx, cookie)
                        .map_err(|_| ERROR_NOACCESS)
                })?;
            Ok(1)
        },
    );
    register_call(
        registry,
        state,
        runtime,
        KERNEL32,
        "DeactivateActCtx",
        |runtime, _, args, teb, _| {
            runtime
                .activation
                .lock()
                .expect("activation contexts")
                .deactivate(teb, args.rcx as u32, args.rdx)?;
            Ok(1)
        },
    );
    register_call(
        registry,
        state,
        runtime,
        KERNEL32,
        "AddRefActCtx",
        |runtime, _, args, _, _| {
            runtime
                .activation
                .lock()
                .expect("activation contexts")
                .add_ref(args.rcx)?;
            Ok(0)
        },
    );
    register_call(
        registry,
        state,
        runtime,
        KERNEL32,
        "ReleaseActCtx",
        |runtime, _, args, _, _| {
            runtime
                .activation
                .lock()
                .expect("activation contexts")
                .release(args.rcx)?;
            Ok(0)
        },
    );
    register_call(
        registry,
        state,
        runtime,
        KERNEL32,
        "GetCurrentActCtx",
        |runtime, _, args, teb, memory| {
            runtime
                .activation
                .lock()
                .expect("activation contexts")
                .current(teb, |handle| {
                    memory
                        .write_u64(args.rcx, handle)
                        .map_err(|_| ERROR_NOACCESS)
                })?;
            Ok(1)
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Manifest {
        Manifest {
            name: "Xenora.Activation".into(),
            version: [1, 2, 3, 4],
            language: None,
            processor_architecture: Some("amd64".into()),
            public_key_token: None,
        }
    }

    #[test]
    fn manifest_language_prefers_exact_then_specific_primary_and_neutral() {
        use crate::pe::resources::{ResourceData, ResourceLanguage, ResourceName, ResourceType};

        fn resource(languages: &[(u16, &str)]) -> (Vec<u8>, ResourceTable) {
            let mut bytes = Vec::new();
            let mut entries = Vec::new();
            for (language, identity) in languages {
                let xml = format!(
                    "<assembly xmlns='urn:schemas-microsoft-com:asm.v1' manifestVersion='1.0'><assemblyIdentity type='win32' name='{identity}' version='1.2.3.4'/></assembly>"
                );
                let data = ResourceData {
                    rva: 0,
                    size: xml.len() as u32,
                    code_page: 65001,
                    file_offset: bytes.len(),
                };
                bytes.extend_from_slice(xml.as_bytes());
                entries.push(ResourceLanguage {
                    language: *language,
                    data,
                });
            }
            let table = ResourceTable {
                directory_rva: 0,
                directory_size: 0,
                types: vec![ResourceType {
                    identifier: RT_MANIFEST,
                    names: vec![ResourceName {
                        identifier: ResourceIdentifier::Id(1),
                        languages: entries,
                    }],
                }],
            };
            (bytes, table)
        }

        let (bytes, table) = resource(&[
            (0, "Xenora.Neutral"),
            (9, "Xenora.Primary"),
            (0x40c, "Xenora.French"),
        ]);
        for language in [None, Some(0x411)] {
            assert_eq!(
                manifest_from_image(&bytes, Some(&table), None, language)
                    .unwrap()
                    .name,
                "Xenora.Primary"
            );
        }
        assert_eq!(
            manifest_from_image(&bytes, Some(&table), None, Some(0))
                .unwrap()
                .name,
            "Xenora.Neutral"
        );
        assert_eq!(
            manifest_from_image(&bytes, Some(&table), None, Some(0x40c))
                .unwrap()
                .name,
            "Xenora.French"
        );

        let (bytes, table) = resource(&[(0, "Xenora.Neutral"), (0x409, "Xenora.English")]);
        assert_eq!(
            manifest_from_image(&bytes, Some(&table), None, None)
                .unwrap()
                .name,
            "Xenora.English"
        );
        assert_eq!(
            manifest_from_image(&bytes, Some(&table), None, Some(0))
                .unwrap()
                .name,
            "Xenora.Neutral"
        );

        let (bytes, table) = resource(&[(0x40c, "Xenora.French")]);
        assert_eq!(
            manifest_from_image(&bytes, Some(&table), None, None),
            Err(ERROR_RESOURCE_LANG_NOT_FOUND)
        );
    }

    fn activate(state: &mut ActivationState, teb: u64, handle: u64) -> u64 {
        let mut result = 0;
        state
            .activate(teb, handle, |cookie| {
                result = cookie;
                Ok(())
            })
            .unwrap();
        result
    }

    fn current(state: &mut ActivationState, teb: u64) -> u64 {
        let mut result = u64::MAX;
        state
            .current(teb, |handle| {
                result = handle;
                Ok(())
            })
            .unwrap();
        result
    }

    #[test]
    fn threads_lifetime_null_mask_and_lifo() {
        let mut state = ActivationState::default();
        let handle = state.create(manifest()).unwrap();
        let cookie = activate(&mut state, 1, handle);
        state.release(handle).unwrap(); // activation holds an independent reference
        assert_eq!(current(&mut state, 2), 0);
        assert_eq!(current(&mut state, 1), handle); // owns a new external reference
        let top = activate(&mut state, 1, 0);
        assert_eq!(current(&mut state, 1), 0);
        assert_eq!(state.deactivate(2, 0, cookie), Err(ERROR_INVALID_PARAMETER));
        assert_eq!(state.deactivate(1, 0, cookie), Err(ERROR_NOT_SUPPORTED));
        state.deactivate(1, 0, top).unwrap();
        state.deactivate(1, 0, cookie).unwrap();
        assert_eq!(current(&mut state, 1), 0);
        state.release(handle).unwrap();
        assert_eq!(state.add_ref(handle), Err(ERROR_INVALID_HANDLE));
        assert_ne!(state.create(manifest()).unwrap(), handle);
    }

    #[test]
    fn early_deactivation_and_retirement_drop_active_refs() {
        let mut state = ActivationState::default();
        let first = state.create(manifest()).unwrap();
        let second = state.create(manifest()).unwrap();
        let bottom = activate(&mut state, 1, first);
        let top = activate(&mut state, 1, second);
        assert_eq!(
            state.deactivate(1, FORCE_EARLY_DEACTIVATION, top),
            Err(ERROR_INVALID_PARAMETER)
        );
        state.release(first).unwrap();
        state.release(second).unwrap();
        state
            .deactivate(1, FORCE_EARLY_DEACTIVATION, bottom)
            .unwrap();
        assert_eq!(state.active_frames, 0);
        assert!(state.contexts.is_empty());
        let handle = state.create(manifest()).unwrap();
        let cookie = activate(&mut state, 2, handle);
        state.release(handle).unwrap();
        state.retire_thread(2);
        assert_eq!(state.active_frames, 0);
        assert_eq!(state.deactivate(2, 0, cookie), Err(ERROR_INVALID_PARAMETER));
        assert!(state.contexts.is_empty());
    }

    #[test]
    fn invalid_output_leaves_reference_and_stack_state_unchanged() {
        let mut state = ActivationState::default();
        let handle = state.create(manifest()).unwrap();
        assert_eq!(
            state.activate(1, handle, |_| Err(ERROR_NOACCESS)),
            Err(ERROR_NOACCESS)
        );
        assert!(state.stacks.is_empty());
        assert_eq!(state.contexts[&handle].active_refs, 0);
        activate(&mut state, 1, handle);
        assert_eq!(
            state.current(1, |_| Err(ERROR_NOACCESS)),
            Err(ERROR_NOACCESS)
        );
        assert_eq!(state.contexts[&handle].external_refs, 1);
        state.release(handle).unwrap();
        state.retire_thread(1);
        assert!(state.contexts.is_empty());
    }
}
