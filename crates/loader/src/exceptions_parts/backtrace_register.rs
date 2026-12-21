/// Sentinel return addresses that mark the end of a guest call stack,
/// including the dispatcher callbacks this module installs.
fn backtrace_end(pc: u64) -> bool {
    pc == 0
        || end_of_stack(pc)
        || matches!(
            pc,
            EXCEPTION_RETURN
                | FILTER_RETURN
                | SCOPE_RETURN
                | EH3_RETURN
                | EH3_CATCH
                | VECTORED_RETURN
        )
}

/// Synthetic hash over the captured pointers. Windows documents that the hash
/// is derived from the returned pointers but not its algorithm, so this is a
/// stable FNV-1a over the little-endian pointer bytes, not a Windows hash.
fn backtrace_hash(addresses: &[u64]) -> u32 {
    let mut hash = BACKTRACE_HASH_BASIS;
    for &address in addresses {
        for byte in address.to_le_bytes() {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(BACKTRACE_HASH_PRIME);
        }
    }
    hash
}

/// `RtlCaptureStackBackTrace` for the synthetic guest stack.
///
/// The first pointer is the return address at the service call. Later pointers
/// are the saved return-address chain in mapped guest memory. This model does
/// not interpret unwind codes, frame-pointer chains or chained unwind data; it
/// stops at an unmapped or sentinel return address and caps the walk at
/// [`MAX_BACKTRACE_FRAMES`]. The status is therefore Partial.
fn capture_stack_backtrace(
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let skip = args.rcx as u32;
    let requested = args.rdx as u32;
    let output = args.r8;
    let hash_output = args.r9;
    let wanted = requested.min(MAX_BACKTRACE_FRAMES);
    if wanted == 0 || skip >= MAX_BACKTRACE_FRAMES {
        if hash_output != 0 {
            memory.check_write(hash_output, 4).map_err(fault)?;
            memory.write_u32(hash_output, 0).map_err(fault)?;
        }
        return Ok(0);
    }

    let call_rsp = cpu.get(Register::Rsp);
    let mut frame = cpu.clone();
    frame.rip = read_u64(memory, call_rsp)?;
    frame.set(Register::Rsp, at(call_rsp, 8)?);
    let mut rip = frame.rip;
    let mut addresses = Vec::with_capacity(wanted as usize);
    let mut seen = 0u32;
    while seen < MAX_BACKTRACE_FRAMES && (addresses.len() as u32) < wanted {
        if backtrace_end(rip) || !memory.can_read(rip, 1) {
            break;
        }
        if seen >= skip {
            addresses.push(rip);
        }
        seen += 1;
        if (addresses.len() as u32) >= wanted || seen >= MAX_BACKTRACE_FRAMES {
            break;
        }
        // A frame covered by .pdata has a layout described by its unwind
        // codes; the next raw qword is often part of its locals rather than a
        // return address. Frames without an entry keep the leaf fallback.
        if let Some((base, entry)) = lookup(memory, frame.rip)? {
            virtual_unwind(memory, base, entry, &mut frame, 0)?;
        } else {
            let rsp = frame.get(Register::Rsp);
            let Ok(next) = memory.read_u64(rsp) else {
                break;
            };
            frame.rip = next;
            let Some(next_rsp) = rsp.checked_add(8) else {
                break;
            };
            frame.set(Register::Rsp, next_rsp);
        }
        rip = frame.rip;
    }

    let hash = if addresses.is_empty() {
        0
    } else {
        backtrace_hash(&addresses)
    };
    if !addresses.is_empty() {
        memory
            .check_write(output, addresses.len() * 8)
            .map_err(fault)?;
    }
    if hash_output != 0 {
        memory.check_write(hash_output, 4).map_err(fault)?;
    }
    for (index, &address) in addresses.iter().enumerate() {
        let at = output
            .checked_add(index as u64 * 8)
            .ok_or_else(|| fault(MemoryError::Overflow))?;
        memory.write_u64(at, address).map_err(fault)?;
    }
    if hash_output != 0 {
        memory.write_u32(hash_output, hash).map_err(fault)?;
    }
    Ok(addresses.len() as u64)
}

pub(crate) fn register(registry: &mut ImportRegistry) {
    registry.register_context_service(
        KERNEL32,
        "RaiseException",
        ServiceStatus::Partial,
        raise_exception,
    );
    registry.register_context_service(KERNEL32, "RtlUnwindEx", ServiceStatus::Partial, unwind_ex);
    // PHOENIX 211: the four-argument API captures its own caller context,
    // exactly as this bounded RtlUnwindEx engine already does. No extra
    // arguments are read. Exit unwinds remain explicitly unsupported.
    registry.register_context_service(KERNEL32, "RtlUnwind", ServiceStatus::Partial, unwind_ex);
    registry.alias("api-ms-win-core-rtlsupport-l1-1-0.dll", KERNEL32, "RtlUnwind");
    registry.alias("ntdll.dll", KERNEL32, "RtlUnwind");
    scope::register(registry);
    msvc_eh3::register(registry);
    msvc_class_throw::register(registry);
    msvc_eh4::register(registry);
    registry.register_with_status(
        KERNEL32,
        "RtlCaptureContext",
        ServiceStatus::Implemented,
        |args, cpu, memory| {
            let (origin, _) = caller(cpu, memory)?;
            write_context(memory, args.rcx, &origin)?;
            Ok(0)
        },
    );
    registry.register_with_status(
        KERNEL32,
        "RtlCaptureStackBackTrace",
        ServiceStatus::Partial,
        capture_stack_backtrace,
    );
    for module in CAPTURE_STACK_BACKTRACE_APIS {
        registry.alias(module, KERNEL32, "RtlCaptureStackBackTrace");
    }
    registry.register_with_status(
        KERNEL32,
        "RtlLookupFunctionEntry",
        ServiceStatus::Implemented,
        |args, _, memory| {
            let Some((base, entry)) = lookup(memory, args.rcx)? else {
                return Ok(0);
            };
            if args.rdx != 0 {
                memory.write_u64(args.rdx, base).map_err(fault)?;
            }
            Ok(entry)
        },
    );
    registry.register_with_status(
        KERNEL32,
        "RtlVirtualUnwind",
        ServiceStatus::Partial,
        |args, cpu, memory| {
            let arg = |index| args.get(index, memory).map_err(fault);
            let (context, handler_data, establisher, pointers) =
                (arg(4)?, arg(5)?, arg(6)?, arg(7)?);
            let mut frame = cpu.clone();
            load_registers(memory, context, &mut frame)?;
            frame.rip = args.r8;
            let mut restores = NonvolatileRestores::default();
            let found = virtual_unwind_recording(
                memory,
                args.rdx,
                args.r9,
                &mut frame,
                args.rcx as u8,
                &mut restores,
            )?;
            store_registers(memory, context, &frame)?;
            if pointers != 0 {
                span(pointers, 256)?;
                for index in 0..16 {
                    if restores.floating_mask & (1 << index) != 0 {
                        memory
                            .write_u64(pointers + 8 * index as u64, restores.floating[index])
                            .map_err(fault)?;
                    }
                    if restores.integer_mask & (1 << index) != 0 {
                        memory
                            .write_u64(pointers + 128 + 8 * index as u64, restores.integer[index])
                            .map_err(fault)?;
                    }
                }
            }
            memory
                .write_u64(establisher, found.establisher)
                .map_err(fault)?;
            let Some((handler, data)) = found.handler else {
                return Ok(0);
            };
            memory.write_u64(handler_data, data).map_err(fault)?;
            Ok(handler)
        },
    );
    for symbol in [
        "RtlCaptureContext",
        "RtlLookupFunctionEntry",
        "RtlVirtualUnwind",
    ] {
        registry.alias("api-ms-win-core-rtlsupport-l1-1-0.dll", KERNEL32, symbol);
    }
}

