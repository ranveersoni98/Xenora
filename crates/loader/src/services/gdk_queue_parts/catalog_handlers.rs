use crate::runtime::ServiceContext;

// Catalog handlers for the task-queue handle lifecycle. The submission,
// termination and dispatch services stay handwritten below: they reach the
// thread machinery, host time and the task-wait contracts the catalog does
// not model.

/// XTaskQueueCreate: open a queue whose port modes are dispatchable. A mode
/// beyond the documented range is invalid; automatic pool modes need the host
/// thread attachment.
pub fn xtask_queue_create(
    context: &mut ServiceContext<'_>,
    work_mode: u32,
    completion_mode: u32,
    output: u64,
) -> Result<u32, ExitReason> {
    let modes = [work_mode, completion_mode];
    if modes.iter().any(|mode| *mode > IMMEDIATE) {
        return Ok(guest_hresult(Err(ERROR_INVALID_PARAMETER)) as u32);
    }
    if modes
        .iter()
        .any(|mode| matches!(*mode, THREAD_POOL | SERIALIZED_THREAD_POOL))
        && !context.state.hooks.is_attached()
    {
        return Ok(guest_hresult(Err(ERROR_NOT_SUPPORTED)) as u32);
    }
    let mut queues = context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table");
    Ok(guest_hresult(queues.open(None, None, modes, output, context.memory)) as u32)
}

/// XTaskQueueDuplicateHandle: a second handle on the same queue object,
/// with the object's own modes.
pub fn xtask_queue_duplicate_handle(
    context: &mut ServiceContext<'_>,
    handle: u64,
    output: u64,
) -> Result<u32, ExitReason> {
    let mut queues = context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table");
    let Some(&object) = queues.queues.get(&handle) else {
        return Ok(guest_hresult(Err(ERROR_INVALID_HANDLE)) as u32);
    };
    Ok(guest_hresult(queues.open(Some(object), None, object.modes, output, context.memory)) as u32)
}

/// XTaskQueueCloseHandle: release one handle; waiters observe the change.
pub fn xtask_queue_close_handle(
    context: &mut ServiceContext<'_>,
    handle: u64,
) -> Result<(), ExitReason> {
    context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table")
        .close(handle);
    context.state.gdk_queue_changed.notify_all();
    Ok(())
}

/// XTaskQueueGetPort: read one port value of a live queue.
pub fn xtask_queue_get_port(
    context: &mut ServiceContext<'_>,
    handle: u64,
    port_index: u32,
    output: u64,
) -> Result<u32, ExitReason> {
    let result = (|| {
        let queues = context
            .state
            .gdk_queues
            .lock()
            .expect("GDK queue handle table");
        let ports = queues.queues.get(&handle).ok_or(ERROR_INVALID_HANDLE)?;
        let port = ports
            .ports
            .get(port_index as usize)
            .ok_or(ERROR_INVALID_PARAMETER)?;
        if output == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        context
            .memory
            .write_u64(output, *port)
            .map_err(|_| ERROR_INVALID_PARAMETER)
    })();
    Ok(guest_hresult(result) as u32)
}

/// XTaskQueueCreateComposite: one queue forwarding onto two existing ports,
/// both of which must belong to live queues. Preserves the dispatch mode of
/// each source port.
pub fn xtask_queue_create_composite(
    context: &mut ServiceContext<'_>,
    work_port: u64,
    completion_port: u64,
    output: u64,
) -> Result<u32, ExitReason> {
    let mut queues = context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table");
    let ports = [work_port, completion_port];
    let (Some(work_mode), Some(completion_mode)) = (
        queues.port_mode(work_port),
        queues.port_mode(completion_port),
    ) else {
        return Ok(guest_hresult(Err(ERROR_INVALID_HANDLE)) as u32);
    };
    Ok(guest_hresult(queues.open(
        None,
        Some(ports),
        [work_mode, completion_mode],
        output,
        context.memory,
    )) as u32)
}

/// XTaskQueueGetCurrentProcessTaskQueue: the machine-wide slot the blockless
/// XAsync operations fall back to, zero when nothing was set.
pub fn xtask_queue_get_current_process(
    context: &mut ServiceContext<'_>,
    output: u64,
) -> Result<bool, ExitReason> {
    let mut queues = context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table");
    Ok(queues.get_process_queue(output, context.memory))
}

/// XTaskQueueSetCurrentProcessTaskQueue: store the handle as given; a dead
/// one simply fails the operations that later resolve through it, as the
/// void documentation validates nothing.
pub fn xtask_queue_set_current_process(
    context: &mut ServiceContext<'_>,
    handle: u64,
) -> Result<(), ExitReason> {
    context
        .state
        .gdk_queues
        .lock()
        .expect("GDK queue handle table")
        .set_process_queue(handle);
    Ok(())
}
