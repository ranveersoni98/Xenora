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
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use xenora_profile::{GamertagComponent, GuestProfileStore, LocalUserDirectory, UserHandle};

const MODULE: &str = "xgameruntime.dll";
const E_INVALIDARG: u64 = 0x8007_0057;
const E_HANDLE: u64 = 0x8007_0006;
const E_INSUFFICIENT_BUFFER: u64 = 0x8007_007A;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const FIRST_USER_HANDLE: u64 = 0x5553_5200_0000_0001;
const MAX_USER_HANDLES: usize = 256;
pub(super) const LEGACY_FIXTURE_KEY: &str = "local-fixture-user";

fn host_user_directory() -> Option<LocalUserDirectory> {
    let Some(key) = std::env::var_os("XENORA_LOCAL_PROFILE") else {
        return Some(LocalUserDirectory::with_default_fixture());
    };
    let key = key.to_str()?;
    let root = PathBuf::from(std::env::var_os("XENORA_PROFILE_ROOT")?);
    if !root.is_absolute() {
        return None;
    }
    let store = GuestProfileStore::open_local(root, key).ok()?;
    let fixture = store.local_user_fixture(key).ok()?;
    LocalUserDirectory::new(vec![fixture]).ok()
}

fn synthetic_id(user: &UserHandle) -> Result<u64, u64> {
    let key = user.fixture_key().map_err(|_| E_HANDLE)?;
    if key == LEGACY_FIXTURE_KEY {
        return user
            .local_id()
            .map(|local| 0x5845_4e4f_0000_0000 | local)
            .map_err(|_| E_HANDLE);
    }
    let mut hash = Sha256::new();
    hash.update(b"xenora/local-profile-user-id/v1\0");
    hash.update(key.as_bytes());
    let digest = hash.finalize();
    // Reserve a distinct prefix for host-selected synthetic identities.
    let mut bytes = [0xd5; 8];
    bytes[1..].copy_from_slice(&digest[..7]);
    Ok(u64::from_be_bytes(bytes))
}

pub(crate) struct XUsers {
    directory: Option<LocalUserDirectory>,
    handles: BTreeMap<u64, UserHandle>,
    next_handle: u64,
    // Published before the async completion is scheduled, so a completion
    // routine calling XUserAddResult at once always finds its handle.
    add_results: BTreeMap<u64, Option<u64>>,
}

impl Default for XUsers {
    fn default() -> Self {
        Self {
            directory: host_user_directory(),
            handles: BTreeMap::new(),
            next_handle: FIRST_USER_HANDLE,
            add_results: BTreeMap::new(),
        }
    }
}

impl XUsers {
    fn open_default_handle(&mut self) -> Result<u64, u64> {
        let directory = self.directory.as_ref().ok_or(E_INVALIDARG)?;
        if self.handles.len() >= MAX_USER_HANDLES {
            return Err(E_OUTOFMEMORY);
        }
        let ids = directory.local_user_ids().map_err(|_| E_OUTOFMEMORY)?;
        let local_id = ids.first().copied().ok_or(E_OUTOFMEMORY)?;
        let user = directory.user_handle(local_id).map_err(|_| E_OUTOFMEMORY)?;
        let handle = self.next_handle;
        self.next_handle = handle.checked_add(1).ok_or(E_OUTOFMEMORY)?;
        self.handles.insert(handle, user);
        Ok(handle)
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
    _options: u64,
    block: u64,
) -> Result<u64, ExitReason> {
    // Options are accepted and ignored: the offline local user is added the
    // same way whatever the caller asked for.
    if block == 0 {
        return Ok(E_INVALIDARG);
    }
    let handle = {
        let mut users = state.xusers.lock().expect("XUser state");
        if users.add_results.contains_key(&block) {
            return Ok(E_INVALIDARG);
        }
        let handle = match users.open_default_handle() {
            Ok(handle) => handle,
            Err(error) => return Ok(error),
        };
        // Publish the result before completing: the completion routine may
        // run as soon as completion is scheduled and call XUserAddResult,
        // which must already find the handle instead of a pending slot.
        users.add_results.insert(block, Some(handle));
        handle
    };
    // XAsync takes its own operation and queue locks. Keep those outside
    // the XUser lock, including when completion scheduling fails.
    let result = super::xasync::complete_native_offline(state, memory, block, 0);
    if !matches!(result, Ok(0)) {
        let mut users = state.xusers.lock().expect("XUser state");
        users.add_results.remove(&block);
        drop(users.remove_handle(handle));
    }
    result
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
            let mut users = add_result.xusers.lock().expect("XUser state");
            let Some(&Some(handle)) = users.add_results.get(&block) else {
                return Ok(E_INVALIDARG);
            };
            write_u64(memory, output, handle).map_err(ExitReason::MemoryFault)?;
            users.add_results.remove(&block);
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
            let id = match users.user(args.rcx).and_then(synthetic_id) {
                Ok(id) => id,
                Err(error) => return Ok(error),
            };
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
            let Some(next_handle) = handle.checked_add(1) else {
                return Ok(E_OUTOFMEMORY);
            };
            write_u64(memory, args.rdx, handle).map_err(ExitReason::MemoryFault)?;
            users.next_handle = next_handle;
            users.handles.insert(handle, copied);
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

    // Permissive probe chain for the one offline local user: signed in,
    // never a guest, every privilege granted. These answer for any handle
    // value so a title's sign-in probing never stalls on identity checks
    // the synthetic fixture cannot fail meaningfully; token calls are not
    // registered here and stay fail-fast.
    registry.register_with_status(
        MODULE,
        "XUserGetState",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            // 0: signed in.
            memory
                .write_u32(args.rdx, 0)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    registry.register_with_status(
        MODULE,
        "XUserGetIsGuest",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            memory
                .write_bytes(args.rdx, &[0])
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    registry.register_with_status(
        MODULE,
        "XUserCheckPrivilege",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.r9 == 0 {
                return Ok(E_INVALIDARG);
            }
            // Granted; deny reason 0 (none), written when a reason slot is
            // supplied in the fifth argument.
            let reason = args.get(4, memory).unwrap_or(0);
            if reason != 0 {
                memory
                    .write_u32(reason, 0)
                    .map_err(ExitReason::MemoryFault)?;
            }
            memory
                .write_bytes(args.r9, &[1])
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );

    let resolve = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserResolvePrivilegeAsync",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            super::xasync::complete_native_offline(&resolve, memory, args.r8, 0)
        },
    );

    let resolve_result = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XUserResolvePrivilegeResult",
        ServiceStatus::Partial,
        move |args, _cpu, _memory| {
            Ok(super::xasync::native_offline_status(
                &resolve_result,
                args.rcx,
            ))
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use std::sync::Arc;

    #[test]
    fn user_async_and_duplicate_fail_without_losing_results_or_handles() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        // The fixture is independent of host profile selection.
        state.xusers.lock().unwrap().directory = Some(LocalUserDirectory::with_default_fixture());
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let call = |name, rcx, rdx, memory: &mut GuestMemory| {
            let handler = &registry.binding(MODULE, name).unwrap().handler;
            let args = Win64Args {
                rcx,
                rdx,
                r8: 0,
                r9: 0,
                rsp: 0,
            };
            handler(&args, &mut CpuState::new(0, 0), memory)
        };
        let open = || state.xusers.lock().unwrap().active_runtime_resources();
        let block = 0x1000;
        let output = 0x1200;
        let unmapped = 0x3000;

        assert!(matches!(
            call("XUserAddAsync", 1, unmapped, &mut memory),
            Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(address)))
                if address == unmapped
        ));
        assert_eq!(open(), 0);
        assert!(state.xusers.lock().unwrap().add_results.is_empty());

        // An invalid queue reaches completion setup but never publishes a result.
        memory.write_u64(block, 0xdead).unwrap();
        assert_eq!(
            call("XUserAddAsync", 1, block, &mut memory),
            Ok(E_INVALIDARG)
        );
        assert_eq!(open(), 0);
        assert!(state.xusers.lock().unwrap().add_results.is_empty());

        memory.write_u64(block, 0).unwrap();
        assert_eq!(call("XUserAddAsync", 1, block, &mut memory), Ok(0));
        assert_eq!(open(), 1);
        assert_eq!(
            call("XUserAddAsync", 1, block, &mut memory),
            Ok(E_INVALIDARG)
        );
        assert_eq!(open(), 1);
        assert!(matches!(
            call("XUserAddResult", block, unmapped, &mut memory),
            Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(address)))
                if address == unmapped
        ));
        assert_eq!(call("XUserAddResult", block, output, &mut memory), Ok(0));
        let user = memory.read_u64(output).unwrap();
        assert_eq!(
            call("XUserAddResult", block, output, &mut memory),
            Ok(E_INVALIDARG)
        );

        // A block naming a completion routine on the default (ThreadPool)
        // process queue completes like any other: the routine is queued on
        // the completion port and the result stays queryable.
        let pool_block = 0x1400;
        memory
            .map_region_with_data(0x3000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        memory.write_u64(pool_block, 0).unwrap();
        memory.write_u64(pool_block + 16, 0x3000).unwrap();
        // Arbitrary options bits are accepted and ignored.
        assert_eq!(
            call("XUserAddAsync", 0xffff, pool_block, &mut memory),
            Ok(0)
        );
        assert_eq!(
            call("XUserAddResult", pool_block, output, &mut memory),
            Ok(0)
        );
        assert_ne!(memory.read_u64(output).unwrap(), 0);
        assert_eq!(
            call(
                "XUserCloseHandle",
                memory.read_u64(output).unwrap(),
                0,
                &mut memory
            ),
            Ok(0)
        );

        // Permissive probes: signed in, not a guest, every privilege
        // granted, privilege resolution completes at once.
        let probe = output + 0x40;
        memory.write_u64(probe, u64::MAX).unwrap();
        assert_eq!(call("XUserGetState", 12345, probe, &mut memory), Ok(0));
        assert_eq!(memory.read_u64(probe).unwrap() & 0xffff_ffff, 0);
        memory.write_bytes(probe + 8, &[9]).unwrap();
        assert_eq!(
            call("XUserGetIsGuest", 12345, probe + 8, &mut memory),
            Ok(0)
        );
        let mut byte = [0u8; 1];
        memory.read_bytes(probe + 8, &mut byte).unwrap();
        assert_eq!(byte, [0]);
        memory.write_u64(probe + 24, u64::MAX).unwrap();
        memory.write_bytes(probe + 16, &[9]).unwrap();
        memory.write_u64(0x1828, probe + 24).unwrap();
        let privilege_handler = &registry
            .binding(MODULE, "XUserCheckPrivilege")
            .unwrap()
            .handler;
        assert_eq!(
            privilege_handler(
                &Win64Args {
                    rcx: 12345,
                    rdx: 0,
                    r8: 0,
                    r9: probe + 16,
                    rsp: 0x1800,
                },
                &mut CpuState::new(0, 0),
                &mut memory,
            ),
            Ok(0)
        );
        memory.read_bytes(probe + 16, &mut byte).unwrap();
        assert_eq!(byte, [1]);
        assert_eq!(memory.read_u64(probe + 24).unwrap() & 0xffff_ffff, 0);
        let resolve_block = 0x1500;
        memory.write_u64(resolve_block, 0).unwrap();
        let resolve_handler = &registry
            .binding(MODULE, "XUserResolvePrivilegeAsync")
            .unwrap()
            .handler;
        assert_eq!(
            resolve_handler(
                &Win64Args {
                    rcx: 12345,
                    rdx: 0,
                    r8: resolve_block,
                    r9: 0,
                    rsp: 0,
                },
                &mut CpuState::new(0, 0),
                &mut memory,
            ),
            Ok(0)
        );
        assert_eq!(
            call("XUserResolvePrivilegeResult", resolve_block, 0, &mut memory),
            Ok(0)
        );

        let next = state.xusers.lock().unwrap().next_handle;
        assert!(matches!(
            call("XUserDuplicateHandle", user, unmapped, &mut memory),
            Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(address)))
                if address == unmapped
        ));
        assert_eq!(open(), 1);
        assert_eq!(state.xusers.lock().unwrap().next_handle, next);
        assert_eq!(
            call("XUserDuplicateHandle", user, output, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u64(output).unwrap(), next);
        assert_eq!(call("XUserCloseHandle", next, 0, &mut memory), Ok(0));
        state.xusers.lock().unwrap().next_handle = u64::MAX;
        assert_eq!(
            call("XUserDuplicateHandle", user, output, &mut memory),
            Ok(E_OUTOFMEMORY)
        );
        assert_eq!(memory.read_u64(output).unwrap(), next);
        assert_eq!(call("XUserCloseHandle", user, 0, &mut memory), Ok(0));
        assert_eq!(open(), 0);
    }
}
