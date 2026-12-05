// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Win32 fiber state and services.
//!
//! Fibers are cooperative execution contexts inside guest threads. The state
//! is process-local, bounded, and independent of host threading primitives.

use super::{
    ERROR_ALREADY_FIBER, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_FIBER,
    KERNEL32, PAGE_SIZE, ServicesState,
};
use crate::cpu::{CpuState, ExitReason, Register};
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
use crate::memory::{ALLOCATION_GRANULARITY, GuestMemory, MemoryError, MemoryPermissions};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(crate) const MAX_FIBERS: usize = 128;
pub(crate) const DEFAULT_FIBER_STACK: u64 = 256 * 1024;
pub(crate) const MAX_FIBER_STACK: u64 = 8 * 1024 * 1024;
pub(crate) const FIBER_FLAG_FLOAT_SWITCH: u64 = 1;
const TEB_STACK_BASE: u64 = 0x08;
const TEB_STACK_LIMIT: u64 = 0x10;
const TEB_FIBER_DATA: u64 = 0x20;
const FIBER_METADATA_SLOTS: u32 = 128;
const FIBER_METADATA_STRIDE: u64 = 16;

/// Return address under a fiber start routine. Reaching it is a guest ABI
/// violation rather than an implicit successful thread exit.
pub(crate) const FIBER_RETURN: u64 =
    super::threads::THREAD_RETURN - crate::imports::IMPORT_TRAMPOLINE_STRIDE;
const _: () = assert!(FIBER_RETURN & !0xFFF == crate::imports::RETURN_SENTINEL_PAGE);

#[derive(Clone)]
pub(crate) struct Fiber {
    pub(crate) handle: u64,
    pub(crate) flags: u64,
    pub(crate) stack_base: u64,
    pub(crate) stack_limit: u64,
    reservation: Option<(u64, u64)>,
    converted_thread: bool,
    pub(crate) active_teb: Option<u64>,
    cpu: CpuState,
}

impl Fiber {
    fn capture(&mut self, cpu: &CpuState) {
        self.cpu = cpu.clone();
    }

    fn restore_into(&self, cpu: &mut CpuState, float_switch: bool) {
        let saved_gs = cpu.gs_base;
        let current_xmm = cpu.xmm;
        let current_mxcsr = cpu.mxcsr;
        let current_x87 = cpu.x87;
        let current_x87_st = cpu.x87_st;
        let current_x87_tail = (
            cpu.x87_fip,
            cpu.x87_fdp,
            cpu.x87_fop,
            cpu.x87_fcs,
            cpu.x87_fds,
        );
        *cpu = self.cpu.clone();
        cpu.gs_base = saved_gs;
        if !float_switch {
            cpu.xmm = current_xmm;
            cpu.mxcsr = current_mxcsr;
            cpu.x87 = current_x87;
            cpu.x87_st = current_x87_st;
            (
                cpu.x87_fip,
                cpu.x87_fdp,
                cpu.x87_fop,
                cpu.x87_fcs,
                cpu.x87_fds,
            ) = current_x87_tail;
        }
    }
}

#[derive(Default)]
pub(crate) struct FiberSet {
    fibers: BTreeMap<u64, Fiber>,
    active: BTreeMap<u64, u64>,
    metadata_base: Option<u64>,
    free_metadata_slots: Vec<u32>,
    next_metadata_slot: u32,
}

impl FiberSet {
    pub(crate) fn active(&self, teb: u64) -> Option<u64> {
        self.active.get(&teb).copied()
    }

    pub(crate) fn owner_key(&self, teb: u64) -> u64 {
        self.active(teb).unwrap_or(teb)
    }

    fn allocate_handle(&mut self, memory: &mut GuestMemory, data: u64) -> Result<u64, MemoryError> {
        if self.metadata_base.is_none() {
            let base =
                memory.map_thread_region(0, PAGE_SIZE as usize, MemoryPermissions::READ_WRITE)?;
            self.metadata_base = Some(base);
        }
        let base = self.metadata_base.expect("metadata page inserted");
        let slot = if let Some(slot) = self.free_metadata_slots.pop() {
            slot
        } else {
            let slot = self.next_metadata_slot;
            if slot >= FIBER_METADATA_SLOTS {
                return Err(MemoryError::AllocationFailed);
            }
            self.next_metadata_slot += 1;
            slot
        };
        let handle = base + u64::from(slot) * FIBER_METADATA_STRIDE;
        memory.write_u64(handle, data)?;
        memory.write_u64(handle + 8, 0)?;
        Ok(handle)
    }

    fn release_handle(&mut self, handle: u64) {
        let Some(base) = self.metadata_base else {
            return;
        };
        if handle < base || !(handle - base).is_multiple_of(FIBER_METADATA_STRIDE) {
            return;
        }
        let slot = ((handle - base) / FIBER_METADATA_STRIDE) as u32;
        if slot < self.next_metadata_slot {
            self.free_metadata_slots.push(slot);
        }
    }

    fn insert(&mut self, fiber: Fiber) -> Option<u64> {
        if self.fibers.len() >= MAX_FIBERS {
            return None;
        }
        let handle = fiber.handle;
        self.fibers.insert(handle, fiber);
        Some(handle)
    }

    fn get_mut(&mut self, handle: u64) -> Option<&mut Fiber> {
        self.fibers.get_mut(&handle)
    }

    /// Remove the fiber selected on an ending thread. Inactive fibers are
    /// process state and may legally be selected by another thread later, so
    /// only the selected fiber is reclaimed here.
    pub(crate) fn retire_thread(&mut self, teb: u64) -> (Vec<u64>, Vec<(u64, u64)>) {
        let mut owners = Vec::new();
        let mut reservations = Vec::new();
        if let Some(handle) = self.active.remove(&teb)
            && let Some(fiber) = self.fibers.remove(&handle)
        {
            owners.push(handle);
            self.release_handle(handle);
            if let Some(reservation) = fiber.reservation {
                reservations.push(reservation);
            }
        }
        let strays: Vec<_> = self
            .fibers
            .values()
            .filter(|fiber| fiber.active_teb == Some(teb))
            .map(|fiber| fiber.handle)
            .collect();
        for handle in strays {
            if let Some(fiber) = self.fibers.remove(&handle) {
                owners.push(handle);
                self.release_handle(handle);
                if let Some(reservation) = fiber.reservation {
                    reservations.push(reservation);
                }
            }
        }
        (owners, reservations)
    }
}

struct FiberFlsCleanup {
    callbacks: std::vec::IntoIter<(u64, u64)>,
    result: u64,
}

impl CallbackTask for FiberFlsCleanup {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        match self.callbacks.next() {
            Some((entry, value)) => Ok(CallbackStep::Call {
                entry,
                args: [value, 0, 0, 0],
            }),
            None => Ok(CallbackStep::Return(self.result)),
        }
    }
}

fn fls_cleanup_start(mut callbacks: Vec<(u64, u64)>, result: u64) -> CallbackStart {
    let Some((entry, value)) = callbacks.first().copied() else {
        return CallbackStart::Return(result);
    };
    callbacks.remove(0);
    CallbackStart::Call {
        task: Box::new(FiberFlsCleanup {
            callbacks: callbacks.into_iter(),
            result,
        }),
        entry,
        args: [value, 0, 0, 0],
    }
}

fn service_return(cpu: &mut CpuState, memory: &GuestMemory, value: u64) -> Result<(), ExitReason> {
    let rsp = cpu.get(Register::Rsp);
    let ret = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
    cpu.set(Register::Rax, value);
    cpu.set(
        Register::Rsp,
        rsp.checked_add(8).ok_or(ExitReason::ServiceAbiViolation)?,
    );
    cpu.rip = ret;
    Ok(())
}

fn fail_return(
    state: &ServicesState,
    cpu: &mut CpuState,
    memory: &GuestMemory,
    error: u32,
    value: u64,
) -> Result<(), ExitReason> {
    state.fail(cpu.gs_base, error, value)?;
    service_return(cpu, memory, value)
}

fn write_teb_fiber(
    memory: &mut GuestMemory,
    teb: u64,
    fiber: Option<&Fiber>,
) -> Result<(), ExitReason> {
    let fault = ExitReason::MemoryFault;
    match fiber {
        Some(fiber) => {
            memory
                .write_u64(teb + TEB_STACK_BASE, fiber.stack_base)
                .and_then(|()| memory.write_u64(teb + TEB_STACK_LIMIT, fiber.stack_limit))
                .and_then(|()| memory.write_u64(teb + TEB_FIBER_DATA, fiber.handle))
                .map_err(fault)?;
        }
        None => {
            memory.write_u64(teb + TEB_FIBER_DATA, 0).map_err(fault)?;
        }
    }
    Ok(())
}

impl ServicesState {
    pub(crate) fn fls_owner_key(&self, teb: u64) -> u64 {
        self.fibers
            .lock()
            .expect("guest fiber state")
            .owner_key(teb)
    }

    pub(crate) fn convert_thread_to_fiber(
        &self,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
        parameter: u64,
        flags: u64,
    ) -> Result<u64, ExitReason> {
        let teb = cpu.gs_base;
        if self
            .fibers
            .lock()
            .expect("guest fiber state")
            .active(teb)
            .is_some()
        {
            return self.fail(teb, ERROR_ALREADY_FIBER, 0);
        }
        let stack_base = memory
            .read_u64(teb + TEB_STACK_BASE)
            .map_err(ExitReason::MemoryFault)?;
        let stack_limit = memory
            .read_u64(teb + TEB_STACK_LIMIT)
            .map_err(ExitReason::MemoryFault)?;
        let mut fibers = self.fibers.lock().expect("guest fiber state");
        if fibers.fibers.len() >= MAX_FIBERS {
            drop(fibers);
            return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        let handle = match fibers.allocate_handle(memory, parameter) {
            Ok(handle) => handle,
            Err(_) => {
                drop(fibers);
                return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
            }
        };
        let fiber = Fiber {
            handle,
            flags,
            stack_base,
            stack_limit,
            reservation: None,
            converted_thread: true,
            active_teb: Some(teb),
            cpu: cpu.clone(),
        };
        let Some(handle) = fibers.insert(fiber) else {
            drop(fibers);
            return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        fibers.active.insert(teb, handle);
        let fiber = fibers.fibers.get(&handle).expect("inserted fiber").clone();
        drop(fibers);
        write_teb_fiber(memory, teb, Some(&fiber))?;
        Ok(handle)
    }

    pub(crate) fn convert_fiber_to_thread_start(
        &self,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStart, ExitReason> {
        let (handle, fiber) = {
            let mut fibers = self.fibers.lock().expect("guest fiber state");
            let Some(handle) = fibers.active(teb) else {
                drop(fibers);
                self.fail(teb, ERROR_NOT_FIBER, 0)?;
                return Ok(CallbackStart::Return(0));
            };
            let valid = fibers
                .fibers
                .get(&handle)
                .is_some_and(|fiber| fiber.converted_thread);
            if !valid {
                drop(fibers);
                self.fail(teb, ERROR_INVALID_PARAMETER, 0)?;
                return Ok(CallbackStart::Return(0));
            }
            fibers.active.remove(&teb);
            let fiber = fibers.fibers.remove(&handle).expect("checked fiber");
            fibers.release_handle(handle);
            (handle, fiber)
        };
        memory
            .write_u64(teb + TEB_STACK_BASE, fiber.stack_base)
            .and_then(|()| memory.write_u64(teb + TEB_STACK_LIMIT, fiber.stack_limit))
            .and_then(|()| memory.write_u64(teb + TEB_FIBER_DATA, 0))
            .map_err(ExitReason::MemoryFault)?;
        let callbacks = self
            .synch
            .lock()
            .expect("guest synchronization state")
            .take_owner_fls_callbacks(handle);
        Ok(fls_cleanup_start(callbacks, 1))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_fiber(
        &self,
        teb: u64,
        memory: &mut GuestMemory,
        commit: u64,
        reserve: u64,
        flags: u64,
        start: u64,
        parameter: u64,
    ) -> Result<u64, ExitReason> {
        if start == 0 || flags & !FIBER_FLAG_FLOAT_SWITCH != 0 {
            return self.fail(teb, ERROR_INVALID_PARAMETER, 0);
        }
        let reserve = if reserve == 0 {
            DEFAULT_FIBER_STACK.max(commit)
        } else {
            reserve
        };
        if commit > reserve {
            return self.fail(teb, ERROR_INVALID_PARAMETER, 0);
        }
        let Some(stack) = reserve
            .checked_next_multiple_of(ALLOCATION_GRANULARITY)
            .filter(|&size| size <= MAX_FIBER_STACK)
        else {
            return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        let total = stack.saturating_add(2 * PAGE_SIZE);
        let Ok(reservation) = memory.virtual_reserve(0, total, 0x04, None) else {
            return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        let low = reservation + PAGE_SIZE;
        if memory
            .virtual_commit(low, stack, MemoryPermissions::READ_WRITE, false)
            .is_err()
        {
            let _ = memory.virtual_release(reservation, total);
            return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        let top = low + stack;
        let rsp = top - 40;
        if memory.write_u64(rsp, FIBER_RETURN).is_err() {
            let _ = memory.virtual_release(reservation, total);
            return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        let mut cpu = CpuState::new(start, rsp);
        cpu.set(Register::Rcx, parameter);
        cpu.gs_base = teb;
        let mut fibers = self.fibers.lock().expect("guest fiber state");
        if fibers.active(teb).is_none() {
            drop(fibers);
            let _ = memory.virtual_release(reservation, total);
            return self.fail(teb, ERROR_NOT_FIBER, 0);
        }
        if fibers.fibers.len() >= MAX_FIBERS {
            drop(fibers);
            let _ = memory.virtual_release(reservation, total);
            return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        let handle = match fibers.allocate_handle(memory, parameter) {
            Ok(handle) => handle,
            Err(_) => {
                drop(fibers);
                let _ = memory.virtual_release(reservation, total);
                return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
            }
        };
        let fiber = Fiber {
            handle,
            flags,
            stack_base: top,
            stack_limit: low,
            reservation: Some((reservation, total)),
            converted_thread: false,
            active_teb: None,
            cpu,
        };
        if fibers.insert(fiber).is_some() {
            return Ok(handle);
        }
        fibers.release_handle(handle);
        drop(fibers);
        let _ = memory.virtual_release(reservation, total);
        self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0)
    }

    pub(crate) fn delete_fiber_start(
        self: &Arc<Self>,
        teb: u64,
        memory: &mut GuestMemory,
        handle: u64,
    ) -> Result<CallbackStart, ExitReason> {
        enum Delete {
            Missing,
            Current,
            ActiveElsewhere,
            Inactive(Box<Fiber>),
        }
        let action = {
            let mut fibers = self.fibers.lock().expect("guest fiber state");
            if fibers.active(teb).is_none() {
                Delete::Missing
            } else if fibers.active(teb) == Some(handle) {
                Delete::Current
            } else {
                match fibers.fibers.get(&handle) {
                    None => Delete::Missing,
                    Some(fiber) if fiber.active_teb.is_some() => Delete::ActiveElsewhere,
                    Some(_) => {
                        let fiber = fibers.fibers.remove(&handle).expect("fiber");
                        fibers.release_handle(handle);
                        Delete::Inactive(Box::new(fiber))
                    }
                }
            }
        };
        match action {
            Delete::Current => self.start_thread_exit(teb, 0),
            Delete::Missing | Delete::ActiveElsewhere => {
                self.fail(teb, ERROR_INVALID_PARAMETER, 0)?;
                Ok(CallbackStart::Return(0))
            }
            Delete::Inactive(fiber) => {
                let fiber = *fiber;
                if let Some((base, size)) = fiber.reservation {
                    let _ = memory.virtual_release(base, size);
                }
                let callbacks = self
                    .synch
                    .lock()
                    .expect("guest synchronization state")
                    .take_owner_fls_callbacks(handle);
                Ok(fls_cleanup_start(callbacks, 0))
            }
        }
    }

    pub(crate) fn switch_to_fiber(
        &self,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
        target_handle: u64,
    ) -> Result<(), ExitReason> {
        let teb = cpu.gs_base;
        let rsp = cpu.get(Register::Rsp);
        let ret = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
        let after = rsp.checked_add(8).ok_or(ExitReason::ServiceAbiViolation)?;
        let mut fibers = self.fibers.lock().expect("guest fiber state");
        let Some(source_handle) = fibers.active(teb) else {
            drop(fibers);
            return fail_return(self, cpu, memory, ERROR_INVALID_PARAMETER, 0);
        };
        if target_handle == 0
            || target_handle == source_handle
            || !fibers.fibers.contains_key(&target_handle)
            || fibers
                .fibers
                .get(&target_handle)
                .is_some_and(|fiber| fiber.active_teb.is_some())
        {
            drop(fibers);
            return fail_return(self, cpu, memory, ERROR_INVALID_PARAMETER, 0);
        }
        let mut suspended = cpu.clone();
        suspended.rip = ret;
        suspended.set(Register::Rsp, after);
        suspended.set(Register::Rax, 0);
        let source_flags = fibers
            .fibers
            .get(&source_handle)
            .expect("active fiber")
            .flags;
        if let Some(source) = fibers.get_mut(source_handle) {
            let mut captured = suspended;
            if source_flags & FIBER_FLAG_FLOAT_SWITCH == 0 {
                captured.xmm = source.cpu.xmm;
                captured.mxcsr = source.cpu.mxcsr;
                captured.x87 = source.cpu.x87;
                captured.x87_st = source.cpu.x87_st;
                captured.x87_fip = source.cpu.x87_fip;
                captured.x87_fdp = source.cpu.x87_fdp;
                captured.x87_fop = source.cpu.x87_fop;
                captured.x87_fcs = source.cpu.x87_fcs;
                captured.x87_fds = source.cpu.x87_fds;
            }
            source.capture(&captured);
            source.active_teb = None;
        }
        let target = fibers
            .get_mut(target_handle)
            .expect("validated target fiber");
        target.active_teb = Some(teb);
        let target = target.clone();
        fibers.active.insert(teb, target_handle);
        drop(fibers);
        target.restore_into(cpu, target.flags & FIBER_FLAG_FLOAT_SWITCH != 0);
        cpu.gs_base = teb;
        write_teb_fiber(memory, teb, Some(&target))?;
        Ok(())
    }
}

pub(crate) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let s = Arc::clone(state);
    registry.register_context_service_with(
        KERNEL32,
        "SwitchToFiber",
        ServiceStatus::Partial,
        move |args, cpu, memory| s.switch_to_fiber(cpu, memory, args.rcx),
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "ConvertThreadToFiber",
        ServiceStatus::Partial,
        move |args, cpu, memory| s.convert_thread_to_fiber(cpu, memory, args.rcx, 0),
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "ConvertThreadToFiberEx",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            if args.rdx & !FIBER_FLAG_FLOAT_SWITCH != 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            s.convert_thread_to_fiber(cpu, memory, args.rcx, args.rdx)
        },
    );
    let s = Arc::clone(state);
    registry.register_callback_task(
        KERNEL32,
        "ConvertFiberToThread",
        ServiceStatus::Partial,
        move |_, teb, memory, _| s.convert_fiber_to_thread_start(teb, memory),
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CreateFiber",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            s.create_fiber(cpu.gs_base, memory, args.rcx, 0, 0, args.rdx, args.r8)
        },
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "CreateFiberEx",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let parameter = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
            s.create_fiber(
                cpu.gs_base,
                memory,
                args.rcx,
                args.rdx,
                args.r8,
                args.r9,
                parameter,
            )
        },
    );
    let s = Arc::clone(state);
    registry.register_callback_task(
        KERNEL32,
        "DeleteFiber",
        ServiceStatus::Partial,
        move |args, teb, memory, _| s.delete_fiber_start(teb, memory, args.rcx),
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        KERNEL32,
        "IsThreadAFiber",
        ServiceStatus::Partial,
        move |_, cpu, _| {
            Ok(u64::from(
                s.fibers
                    .lock()
                    .expect("guest fiber state")
                    .active(cpu.gs_base)
                    .is_some(),
            ))
        },
    );
    for symbol in [
        "ConvertThreadToFiber",
        "ConvertThreadToFiberEx",
        "ConvertFiberToThread",
        "CreateFiber",
        "CreateFiberEx",
        "DeleteFiber",
        "SwitchToFiber",
    ] {
        registry.alias("api-ms-win-core-fibers-l2-1-0.dll", KERNEL32, symbol);
        registry.alias("api-ms-win-core-fibers-l2-1-1.dll", KERNEL32, symbol);
    }
    registry.alias(
        "api-ms-win-core-fibers-l1-1-1.dll",
        KERNEL32,
        "IsThreadAFiber",
    );
    for symbol in ["FlsAlloc", "FlsFree", "FlsGetValue", "FlsSetValue"] {
        registry.alias("api-ms-win-core-fibers-l1-1-1.dll", KERNEL32, symbol);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::cpu::Register;
    use crate::imports::ImportRegistry;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    const TEB: u64 = 0x70000;
    const CALLER_STACK: u64 = 0x80000;
    const RET: u64 = 0x140001000;

    fn dispatch(
        registry: &ImportRegistry,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
        symbol: &str,
        args: [u64; 4],
        fifth: u64,
    ) {
        cpu.set(Register::Rcx, args[0]);
        cpu.set(Register::Rdx, args[1]);
        cpu.set(Register::R8, args[2]);
        cpu.set(Register::R9, args[3]);
        memory.write_u64(cpu.get(Register::Rsp), RET).unwrap();
        memory
            .write_u64(cpu.get(Register::Rsp) + 40, fifth)
            .unwrap();
        let index = registry.service_index(KERNEL32, symbol).unwrap();
        let trampoline = registry.dynamic_trampolines().expose(index);
        cpu.rip = trampoline;
        registry.dispatch(trampoline, cpu, memory).unwrap();
    }

    #[test]
    fn switch_to_fiber_preserves_cpu_context_and_updates_teb() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        crate::services::register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(TEB, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(CALLER_STACK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(TEB + 0x08, CALLER_STACK + 0x1000).unwrap();
        memory.write_u64(TEB + 0x10, CALLER_STACK).unwrap();
        let mut cpu = CpuState::new(0, CALLER_STACK + 0x800);
        cpu.gs_base = TEB;

        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "ConvertThreadToFiberEx",
            [0xA5, 1, 0, 0],
            0,
        );
        let main = cpu.get(Register::Rax);
        assert_ne!(main, 0);
        assert_eq!(memory.read_u64(TEB + 0x20), Ok(main));

        // Reset the caller frame after the ordinary service return.
        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "CreateFiberEx",
            [0, 0, 1, 0x50000],
            0xB6,
        );
        let child = cpu.get(Register::Rax);
        assert_ne!(child, 0);

        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        cpu.set(Register::Rbx, 0x1111);
        cpu.set(Register::R12, 0x1212);
        cpu.xmm[6] = 0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00;
        cpu.mxcsr.0 = 0x1f80;
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "SwitchToFiber",
            [child, 0, 0, 0],
            0,
        );
        assert_eq!(cpu.rip, 0x50000);
        assert_eq!(cpu.get(Register::Rcx), 0xB6);
        assert_eq!(cpu.get(Register::Rsp) & 15, 8);
        let dbg_main = state
            .fibers
            .lock()
            .unwrap()
            .fibers
            .get(&main)
            .unwrap()
            .cpu
            .get(Register::Rsp);
        assert_eq!(dbg_main, CALLER_STACK + 0x800 + 8, "captured main rsp");
        let dbg_active = state
            .fibers
            .lock()
            .unwrap()
            .fibers
            .get(&main)
            .unwrap()
            .active_teb;
        assert_eq!(dbg_active, None, "main active marker");
        assert_eq!(memory.read_u64(TEB + 0x20), Ok(child));
        assert_ne!(memory.read_u64(TEB + 0x08), Ok(CALLER_STACK + 0x1000));
        assert_eq!(cpu.xmm[6], 0);

        cpu.set(Register::Rbx, 0x2222);
        cpu.xmm[6] = 0xfeed_face_cafe_beef_0102_0304_0506_0708;
        cpu.mxcsr.0 = 0x1f40;
        memory.write_u64(cpu.get(Register::Rsp), RET).unwrap();
        cpu.set(Register::Rcx, main);
        let rsp = cpu.get(Register::Rsp);
        cpu.rip = registry
            .dynamic_trampolines()
            .expose(registry.service_index(KERNEL32, "SwitchToFiber").unwrap());
        let switch = cpu.rip;
        registry.dispatch(switch, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.rip, RET);
        assert_eq!(cpu.get(Register::Rsp), CALLER_STACK + 0x800 + 8);
        assert_eq!(cpu.get(Register::Rbx), 0x1111);
        assert_eq!(cpu.get(Register::R12), 0x1212);
        assert_eq!(cpu.xmm[6], 0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00);
        assert_eq!(cpu.mxcsr.0, 0x1f80);
        assert_eq!(memory.read_u64(TEB + 0x20), Ok(main));
        assert!(rsp != cpu.get(Register::Rsp));
    }

    fn harness() -> (Arc<ServicesState>, ImportRegistry, GuestMemory, CpuState) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        crate::services::register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(TEB, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(CALLER_STACK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(TEB + 0x08, CALLER_STACK + 0x1000).unwrap();
        memory.write_u64(TEB + 0x10, CALLER_STACK).unwrap();
        let mut cpu = CpuState::new(0, CALLER_STACK + 0x800);
        cpu.gs_base = TEB;
        (state, registry, memory, cpu)
    }

    fn dispatch_switch(
        registry: &ImportRegistry,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
        target: u64,
    ) {
        cpu.set(Register::Rcx, target);
        memory.write_u64(cpu.get(Register::Rsp), RET).unwrap();
        let index = registry.service_index(KERNEL32, "SwitchToFiber").unwrap();
        let trampoline = registry.dynamic_trampolines().expose(index);
        cpu.rip = trampoline;
        registry.dispatch(trampoline, cpu, memory).unwrap();
    }

    #[test]
    fn fiber_services_report_documented_invalid_states() {
        let (state, registry, mut memory, mut cpu) = harness();
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "ConvertFiberToThread",
            [0; 4],
            0,
        );
        assert_eq!(cpu.get(Register::Rax), 0);
        assert_eq!(state.last_error(TEB), ERROR_NOT_FIBER);

        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "CreateFiber",
            [0, 0x50000, 0x33, 0],
            0,
        );
        assert_eq!(cpu.get(Register::Rax), 0);
        assert_eq!(state.last_error(TEB), ERROR_NOT_FIBER);

        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "ConvertThreadToFiber",
            [0xdecaf, 0, 0, 0],
            0,
        );
        let main = cpu.get(Register::Rax);
        assert_ne!(main, 0);
        assert_eq!(memory.read_u64(main), Ok(0xdecaf));
        assert_eq!(memory.read_u64(TEB + 0x20), Ok(main));

        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "ConvertThreadToFiber",
            [0, 0, 0, 0],
            0,
        );
        assert_eq!(cpu.get(Register::Rax), 0);
        assert_eq!(state.last_error(TEB), ERROR_ALREADY_FIBER);

        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "CreateFiberEx",
            [0, 0, 2, 0x50000],
            0x34,
        );
        assert_eq!(cpu.get(Register::Rax), 0);
        assert_eq!(state.last_error(TEB), ERROR_INVALID_PARAMETER);

        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "CreateFiberEx",
            [0, MAX_FIBER_STACK + 0x10000, 1, 0x50000],
            0x34,
        );
        assert_eq!(cpu.get(Register::Rax), 0);
        assert_eq!(state.last_error(TEB), ERROR_NOT_ENOUGH_MEMORY);

        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "CreateFiberEx",
            [0, 0, 0, 0x50000],
            0x34,
        );
        let child = cpu.get(Register::Rax);
        assert_ne!(child, 0);
        assert_eq!(memory.read_u64(child), Ok(0x34));

        for invalid in [0, main] {
            cpu.set(Register::Rsp, CALLER_STACK + 0x800);
            dispatch_switch(&registry, &mut cpu, &mut memory, invalid);
            assert_eq!(cpu.rip, RET);
            assert_eq!(cpu.get(Register::Rsp), CALLER_STACK + 0x800 + 8);
            assert_eq!(state.last_error(TEB), ERROR_INVALID_PARAMETER);
        }

        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        dispatch_switch(&registry, &mut cpu, &mut memory, child);
        assert_eq!(cpu.rip, 0x50000);
        memory.write_u64(cpu.get(Register::Rsp), RET).unwrap();
        cpu.set(Register::Rcx, main);
        dispatch_switch(&registry, &mut cpu, &mut memory, main);
        assert_eq!(memory.read_u64(TEB + 0x20), Ok(main));

        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "ConvertFiberToThread",
            [0; 4],
            0,
        );
        assert_eq!(cpu.get(Register::Rax), 1);
        assert_eq!(memory.read_u64(TEB + 0x20), Ok(0));
    }

    #[test]
    fn fibers_without_float_switch_share_the_current_floating_state() {
        let (_state, registry, mut memory, mut cpu) = harness();
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "ConvertThreadToFiber",
            [0x51, 0, 0, 0],
            0,
        );
        let main = cpu.get(Register::Rax);
        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        dispatch(
            &registry,
            &mut cpu,
            &mut memory,
            "CreateFiberEx",
            [0, 0, 0, 0x50000],
            0x52,
        );
        let child = cpu.get(Register::Rax);

        cpu.set(Register::Rsp, CALLER_STACK + 0x800);
        cpu.xmm[6] = 0xaaaa;
        cpu.mxcsr.0 = 0x1f40;
        dispatch_switch(&registry, &mut cpu, &mut memory, child);
        assert_eq!(cpu.rip, 0x50000);
        assert_eq!(cpu.xmm[6], 0xaaaa);
        assert_eq!(cpu.mxcsr.0, 0x1f40);

        cpu.xmm[6] = 0xbbbb;
        cpu.mxcsr.0 = 0x1f80;
        memory.write_u64(cpu.get(Register::Rsp), RET).unwrap();
        dispatch_switch(&registry, &mut cpu, &mut memory, main);
        assert_eq!(cpu.rip, RET);
        assert_eq!(cpu.xmm[6], 0xbbbb);
        assert_eq!(cpu.mxcsr.0, 0x1f80);
    }

    #[test]
    fn fiber_return_stays_on_the_sentinel_page() {
        assert_ne!(FIBER_RETURN, super::super::threads::THREAD_RETURN);
        assert_eq!(FIBER_RETURN & !0xFFF, crate::imports::RETURN_SENTINEL_PAGE);
    }
}
