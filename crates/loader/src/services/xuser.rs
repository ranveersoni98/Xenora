// SPDX-License-Identifier: GPL-3.0-or-later

//! Local offline subset of the public GDK `XUser` API.
//!
//! The model is backed by `xenora-profile`'s deterministic synthetic local
//! users. It implements no Microsoft account, Xbox Live, network, token or
//! UI capability. Public Microsoft Learn pages are the ABI source; the local
//! user is a test fixture identity, not a real XUID.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};
use std::collections::BTreeMap;
use xenora_profile::{GamertagComponent, LocalUserDirectory, UserHandle};

const MODULE: &str = "xgameruntime.dll";
const E_INVALIDARG: u64 = 0x8007_0057;
const E_HANDLE: u64 = 0x8007_0006;
const E_INSUFFICIENT_BUFFER: u64 = 0x8007_007A;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const FIRST_USER_HANDLE: u64 = 0x5553_5200_0000_0001;
const MAX_USER_HANDLES: usize = 256;

pub(crate) struct XUsers {
    directory: LocalUserDirectory,
    handles: BTreeMap<u64, UserHandle>,
    next_handle: u64,
    add_results: BTreeMap<u64, u64>,
}

impl Default for XUsers {
    fn default() -> Self {
        Self {
            directory: LocalUserDirectory::with_default_fixture(),
            handles: BTreeMap::new(),
            next_handle: FIRST_USER_HANDLE,
            add_results: BTreeMap::new(),
        }
    }
}

impl XUsers {
    fn open_default_handle(&mut self) -> Option<u64> {
        if self.handles.len() >= MAX_USER_HANDLES {
            return None;
        }
        let local_id = self.directory.local_user_ids().ok()?.first().copied()?;
        let user = self.directory.user_handle(local_id).ok()?;
        let handle = self.next_handle;
        self.next_handle = self.next_handle.checked_add(1)?;
        self.handles.insert(handle, user);
        Some(handle)
    }

    pub(crate) fn user(&self, handle: u64) -> Result<&UserHandle, u64> {
        if handle == 0 {
            return Err(E_INVALIDARG);
        }
        self.handles.get(&handle).ok_or(E_HANDLE)
    }

    pub(crate) fn active_runtime_resources(&self) -> usize {
        self.handles.len()
    }

    fn remove_handle(&mut self, handle: u64) -> Result<UserHandle, u64> {
        self.handles.remove(&handle).ok_or(E_HANDLE)
    }
}

fn write_u64(memory: &mut GuestMemory, address: u64, value: u64) -> Result<(), MemoryError> {
    memory.write_u64(address, value)
}

fn add_async(
    state: &ServicesState,
    memory: &mut GuestMemory,
    options: u64,
    block: u64,
) -> Result<u64, ExitReason> {
    if options & !0x7 != 0 || block == 0 {
        return Ok(E_INVALIDARG);
    }
    let handle = {
        let mut users = state.xusers.lock().expect("XUser state");
        match users.open_default_handle() {
            Some(handle) => handle,
            None => return Ok(E_OUTOFMEMORY),
        }
    };
    let result = super::xasync::complete_native_offline(state, memory, block, 0)?;
    if result != 0 {
        let mut users = state.xusers.lock().expect("XUser state");
        drop(users.remove_handle(handle));
        return Ok(result);
    }
    state
        .xusers
        .lock()
        .expect("XUser state")
        .add_results
        .insert(block, handle);
    Ok(0)
}

pub(super) fn register(registry: &mut ImportRegistry, state: &std::sync::Arc<ServicesState>) {
    let add = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserAddAsync",
        ServiceStatus::Partial,
        move |args, _cpu, memory| add_async(&add, memory, args.rcx, args.rdx),
    );

    let add_result = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserAddResult",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let block = args.rcx;
            let output = args.rdx;
            let handle = {
                let mut users = add_result.xusers.lock().expect("XUser state");
                users.add_results.remove(&block)
            };
            let Some(handle) = handle else {
                return Ok(E_INVALIDARG);
            };
            write_u64(memory, output, handle).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    let get_id = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserGetId",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let users = get_id.xusers.lock().expect("XUser state");
            let user = match users.user(args.rcx) {
                Ok(user) => user,
                Err(error) => return Ok(error),
            };
            // This is deliberately not a Microsoft XUID. It is a stable,
            // nonzero synthetic identity derived from the deterministic local
            // fixture ID so callers can compare identities within a session.
            let local = match user.local_id() {
                Ok(local) => local,
                Err(_) => return Ok(E_HANDLE),
            };
            let id = 0x5845_4e4f_0000_0000u64 | local;
            drop(users);
            write_u64(memory, args.rdx, id).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    let get_local = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserGetLocalId",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let users = get_local.xusers.lock().expect("XUser state");
            let local = match users
                .user(args.rcx)
                .and_then(|user| user.local_id().map_err(|_| E_HANDLE))
            {
                Ok(local) => local,
                Err(error) => return Ok(error),
            };
            drop(users);
            write_u64(memory, args.rdx, local).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    let gamertag = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserGetGamertag",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let component = match args.rdx as u32 {
                0 => GamertagComponent::Classic,
                1 => GamertagComponent::Modern,
                2 => GamertagComponent::ModernSuffix,
                3 => GamertagComponent::UniqueModern,
                _ => return Ok(E_INVALIDARG),
            };
            let size = args.r8 as usize;
            let output = args.r9;
            let used = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
            let users = gamertag.xusers.lock().expect("XUser state");
            let text = match users
                .user(args.rcx)
                .and_then(|user| user.gamertag_string(component).map_err(|_| E_HANDLE))
            {
                Ok(text) => text,
                Err(error) => return Ok(error),
            };
            drop(users);
            let required = text.len() + 1;
            if used != 0 {
                memory
                    .write_u64(used, required as u64)
                    .map_err(ExitReason::MemoryFault)?;
            }
            if size < required {
                return Ok(E_INSUFFICIENT_BUFFER);
            }
            if output == 0 {
                return Ok(E_INVALIDARG);
            }
            memory
                .write_bytes(output, text.as_bytes())
                .and_then(|_| memory.write_bytes(output + text.len() as u64, &[0]))
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    let duplicate = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserDuplicateHandle",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let mut users = duplicate.xusers.lock().expect("XUser state");
            if users.handles.len() >= MAX_USER_HANDLES {
                return Ok(E_HANDLE);
            }
            let copied = match users
                .user(args.rcx)
                .and_then(|user| user.duplicate().map_err(|_| E_HANDLE))
            {
                Ok(user) => user,
                Err(error) => return Ok(error),
            };
            let handle = users.next_handle;
            users.next_handle = users.next_handle.wrapping_add(1);
            users.handles.insert(handle, copied);
            drop(users);
            write_u64(memory, args.rdx, handle).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    let close = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserCloseHandle",
        ServiceStatus::Partial,
        move |args, _cpu, _memory| {
            let mut users = close.xusers.lock().expect("XUser state");
            if let Ok(user) = users.remove_handle(args.rcx) {
                user.close();
            }
            Ok(0)
        },
    );
}
