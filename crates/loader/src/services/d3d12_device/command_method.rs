fn command_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if name == "FenceSetEvent" {
        return fence_set_event(state, objects, a);
    }
    if name == "FenceCompletedCell" {
        return fence_completed_cell(state, objects, a, m);
    }
    if name == "ListResourceBarrier" {
        return list_resource_barrier(state, objects, a, m);
    }
    let mut ready_events = Vec::new();
    let mut wake_cells: Vec<u64> = Vec::new();
    // BMV #532: a pump failure must not skip the cell sync / event poll /
    // waiter wake below (queued signals are drained on the CPU by the
    // pumps even when a list fails). Record it, finish the wake path,
    // then return FAULT exactly as the early pump `?` did.
    let mut deferred_fault = false;
    let result = {
        let mut o = objects.lock().unwrap();
        // Null/unknown this: answer E_INVALIDARG the guest can handle
        // instead of a fatal FAULT trap (macbox #120 shape: methods on
        // not-yet-created/released objects during opening init).
        let Some(obj) = o.0.get(&a.rcx) else {
            return Ok(INVALID);
        };
        let mut g = state.graphics.lock().unwrap();
        match (name, obj.kind) {
            ("AllocatorReset", Kind::Allocator) => {
                Ok(if g.reset_command_allocator(obj.handle).is_ok() {
                    0
                } else {
                    INVALID
                })
            }
            ("ListClose", Kind::List) => Ok(if g.close_command_list(obj.handle).is_ok() {
                0
            } else {
                INVALID
            }),
            ("ListReset", Kind::List) => {
                if a.r8 != 0 || obj.parent != Some(a.rdx) {
                    return Ok(UNSUPPORTED);
                }
                let Some(alloc_handle) = o.0.get(&a.rdx).map(|x| x.handle) else {
                    return Ok(INVALID);
                };
                let list_handle = obj.handle;
                if g.reset_command_list(list_handle, alloc_handle).is_ok() {
                    if let Some(list_obj) = o.0.get_mut(&a.rcx) {
                        list_obj.dxil_mode = false;
                        list_obj.dxil_suppressed = false;
                        list_obj.multi_target = false;
                    }
                    Ok(0)
                } else {
                    Ok(INVALID)
                }
            }
            ("QueueExecute", Kind::Queue) => {
                // PHOENIX XII: bounded ExecuteCommandLists; no work before all
                // guest object references and the complete array are validated.
                let count = a.rdx as u32 as usize;
                if count == 0 {
                    return Ok(0);
                }
                let trace = std::env::var_os("XENORA_GRAPHICS_TRACE").is_some();
                // Whole array is validated below before any execution, and
                // the downstream queues already bound admitted jobs at
                // MAX_SUBMISSION_LISTS, so large batches are not chunked.
                if count > crate::graphics::MAX_SUBMISSION_LISTS
                    || a.r8 == 0
                    || !m.can_read(a.r8, count * 8)
                {
                    if trace {
                        eprintln!("[graphics-submit] rejected invalid list array count={count}");
                    }
                    return Err(FAULT);
                }
                let mut single = None;
                let mut batch = if count > 1 { Vec::with_capacity(count) } else { Vec::new() };
                for index in 0..count {
                    let at = a.r8.checked_add(index as u64 * 8).ok_or(FAULT)?;
                    let ptr = m.read_u64(at).map_err(ExitReason::MemoryFault)?;
                    let Some(list) = o.0.get(&ptr) else {
                        if trace {
                            eprintln!("[graphics-submit] invalid list at index={index}");
                        }
                        return Err(FAULT);
                    };
                    if list.kind != Kind::List {
                        if trace {
                            eprintln!("[graphics-submit] wrong object type at index={index}");
                        }
                        return Err(FAULT);
                    }
                    if count == 1 {
                        single = Some(list.handle);
                    } else {
                        batch.push(list.handle);
                    }
                }
                let lists = if count == 1 { single.as_slice() } else { batch.as_slice() };
                if trace {
                    eprintln!(
                        "[graphics-submit] queue={:#x} lists={count}",
                        obj.handle.to_u64()
                    );
                }
                // The title submits batches whose lists are still being
                // recorded by another thread (real threads on hardware
                // close them concurrently). Executing now would refuse
                // with CommandListNotRecording and the guest asserts on
                // the error, so hold the batch and let the V36 pump run
                // it once every list has closed, in submitted order.
                if g.has_deferred_execute(obj.handle)
                    || lists.iter().any(|&list| g.command_list_recording(list))
                {
                    g.defer_execute(obj.handle, if count == 1 { lists.to_vec() } else { batch });
                    return Ok(0);
                }
                if let Err(error) = g.phoenix_v27_execute_guest_lists(obj.handle, lists, m) {
                    if trace {
                        eprintln!("[graphics-submit] failed: {error:?}");
                    }
                    return Err(FAULT);
                }
                g.note_guest_submission(obj.handle, lists);
                let poll_key = || format!(
                    "QueueExecute queue={:#x} lists={lists:?}",
                    obj.handle.to_u64()
                );
                match g.poll_ready_fence_events() {
                    Ok(mut ready) => {
                        if super::events::fence_poll_diag_enabled() {
                            super::events::note_fence_poll_outcome(&poll_key(), !ready.is_empty());
                        }
                        ready_events.append(&mut ready);
                    }
                    Err(error) => {
                        if super::events::fence_poll_diag_enabled() {
                            super::events::note_fence_poll_error(&poll_key(), &error);
                        }
                    }
                }
                if trace {
                    eprintln!(
                        "[graphics-submit] lists={count} pending={}",
                        g.phoenix_v33_pending(obj.handle)
                    );
                }
                Ok(0)
            }
            ("QueueWait", Kind::Queue) => {
                let Some(f) = o.0.get(&a.rdx) else {
                    return Ok(INVALID);
                };
                if f.kind != Kind::Fence {
                    return Ok(INVALID);
                }
                match g.queue_wait(obj.handle, f.handle, a.r8) {
                    Ok(()) => Ok(0),
                    Err(err) => Ok(map_graphics_sync_error(err)),
                }
            }
            ("QueueSignal", Kind::Queue) => {
                let Some(f) = o.0.get(&a.rdx) else {
                    return Ok(INVALID);
                };
                if f.kind != Kind::Fence {
                    return Ok(INVALID);
                }
                let fence_handle = f.handle;
                let fence_cell = f.fence_completed_cell;
                let signal = g.queue_signal(obj.handle, fence_handle, a.r8);
                g.note_guest_signal(obj.handle, signal.is_ok());
                match signal {
                    Ok(()) => {
                        let cells = fence_cell_snapshot(&o);
                        if let Err(e) = g.phoenix_v33_pump_with_cells(m, &cells) {
                            eprintln!("[PHOENIX-V33-PUMP] {e:?}");
                            deferred_fault = true;
                        }
                        if let Err(e) = g.phoenix_v36_pump_with_cells(m, &cells) {
                            eprintln!("[PHOENIX-V36-PUMP] {e:?}");
                            deferred_fault = true;
                        }
                        let value = g.fence_completed_value(fence_handle).map_err(|_| FAULT)?;
                        sync_fence_completed_cell(fence_cell, m, value)?;
                        if let Some(cell) = fence_cell {
                            wake_cells.push(cell);
                        }
                        let poll_key = format!(
                            "QueueSignal queue={:#x} fence={:#x} value={:#x}",
                            obj.handle.to_u64(),
                            fence_handle.to_u64(),
                            a.r8
                        );
                        match g.poll_ready_fence_events() {
                            Ok(mut ready) => {
                                super::events::note_fence_poll_outcome(
                                    &poll_key,
                                    !ready.is_empty(),
                                );
                                ready_events.append(&mut ready);
                            }
                            Err(error) => super::events::note_fence_poll_error(&poll_key, &error),
                        }
                        Ok(0)
                    }
                    Err(error) => {
                        // Name the refusal: a failed queue poisons every
                        // later signal and the title asserts on the error,
                        // so the exact cause must be visible in the log.
                        eprintln!(
                            "[queue-submit] QueueSignal refused queue={:#x} fence={:#x} value={:#x}: {error:?}",
                            obj.handle.to_u64(),
                            fence_handle.to_u64(),
                            a.r8
                        );
                        // BMV #532: the signal may have landed on the CPU
                        // even though the submission failed (failed queue).
                        // Pump best-effort so drained signals publish
                        // their cells, then sync this fence's cell, poll
                        // ready events and wake waiters — and only then
                        // return the existing INVALID for the submission.
                        let cells = fence_cell_snapshot(&o);
                        let _ = g.phoenix_v33_pump_with_cells(m, &cells);
                        let _ = g.phoenix_v36_pump_with_cells(m, &cells);
                        if let Ok(value) = g.fence_completed_value(fence_handle)
                            && sync_fence_completed_cell(fence_cell, m, value).is_ok()
                            && let Some(cell) = fence_cell
                        {
                            wake_cells.push(cell);
                        }
                        let poll_key = format!(
                            "QueueSignal queue={:#x} fence={:#x} value={:#x}",
                            obj.handle.to_u64(),
                            fence_handle.to_u64(),
                            a.r8
                        );
                        match g.poll_ready_fence_events() {
                            Ok(mut ready) => {
                                super::events::note_fence_poll_outcome(
                                    &poll_key,
                                    !ready.is_empty(),
                                );
                                ready_events.append(&mut ready);
                            }
                            Err(error) => super::events::note_fence_poll_error(&poll_key, &error),
                        }
                        Ok(INVALID)
                    }
                }
            }
            ("FenceCompleted", Kind::Fence) => {
                let cells = fence_cell_snapshot(&o);
                if let Err(e) = g.phoenix_v33_pump_with_cells(m, &cells) {
                    eprintln!("[PHOENIX-V33-PUMP] {e:?}");
                    deferred_fault = true;
                }
                if let Err(e) = g.phoenix_v36_pump_with_cells(m, &cells) {
                    eprintln!("[PHOENIX-V36-PUMP] {e:?}");
                    deferred_fault = true;
                }
                let value = g.fence_completed_value(obj.handle).map_err(|_| FAULT)?;
                sync_fence_completed_cell(obj.fence_completed_cell, m, value)?;
                if let Some(cell) = obj.fence_completed_cell {
                    wake_cells.push(cell);
                }
                let poll_key = format!("FenceCompleted fence={:#x}", obj.handle.to_u64());
                match g.poll_ready_fence_events() {
                    Ok(mut ready) => {
                        super::events::note_fence_poll_outcome(&poll_key, !ready.is_empty());
                        ready_events.append(&mut ready);
                    }
                    Err(error) => super::events::note_fence_poll_error(&poll_key, &error),
                }
                Ok(value)
            }
            ("FenceSignal", Kind::Fence) => match g.fence_signal(obj.handle, a.rdx) {
                Ok(()) => {
                    let cells = fence_cell_snapshot(&o);
                    if let Err(e) = g.phoenix_v33_pump_with_cells(m, &cells) {
                        eprintln!("[PHOENIX-V33-PUMP] {e:?}");
                        deferred_fault = true;
                    }
                    if let Err(e) = g.phoenix_v36_pump_with_cells(m, &cells) {
                        eprintln!("[PHOENIX-V36-PUMP] {e:?}");
                        deferred_fault = true;
                    }
                    let value = g.fence_completed_value(obj.handle).map_err(|_| FAULT)?;
                    sync_fence_completed_cell(obj.fence_completed_cell, m, value)?;
                    if let Some(cell) = obj.fence_completed_cell {
                        wake_cells.push(cell);
                    }
                    let poll_key = format!(
                        "FenceSignal fence={:#x} value={:#x}",
                        obj.handle.to_u64(),
                        a.rdx
                    );
                    match g.poll_ready_fence_events() {
                        Ok(mut ready) => {
                            super::events::note_fence_poll_outcome(&poll_key, !ready.is_empty());
                            ready_events.append(&mut ready);
                        }
                        Err(error) => super::events::note_fence_poll_error(&poll_key, &error),
                    }
                    Ok(0)
                }
                Err(err) => Ok(map_graphics_sync_error(err)),
            },
            _ => Err(FAULT),
        }
    }?;
    for ev in ready_events {
        super::events::signal_event_handle(state, ev);
    }
    for cell in wake_cells {
        state.wake_address(cell, true);
    }
    if deferred_fault {
        return Err(FAULT);
    }
    Ok(result)
}

pub(super) fn read32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}
pub(super) fn read64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}
pub(super) fn read16(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
}
