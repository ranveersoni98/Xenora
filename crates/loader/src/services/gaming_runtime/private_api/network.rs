/// `XNetworkingGetPreferredUdpPort(&port)`: the documented default.
fn net_udp_port(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.rdx == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.rdx, 2).map_err(fault)?;
    memory.write_u16(args.rdx, NET_UDP_PORT).map_err(fault)?;
    Ok(S_OK)
}

/// `XNetworkingGetPreferredUdpPortAsync(block)`: done at once.
fn net_udp_port_async(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    async_complete(inner, state_ref, args, memory, args.rdx)
}

/// `XNetworkingGetPreferredUdpPortResult(block, &port)`.
fn net_udp_port_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 2).map_err(fault)?;
    memory.write_u16(args.r8, NET_UDP_PORT).map_err(fault)?;
    Ok(S_OK)
}

/// `XNetworkingSecurityInformationAsync(url, block)`: the allow list
/// comes from the service, which is unreachable offline — the block
/// completes with `ERROR_NETWORK_UNREACHABLE` instead of parking.
fn net_security_async(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    async_complete_with(inner, state_ref, args, memory, args.r8, NET_UNREACHABLE)
}

/// `XNetworkingSecurityInformationResultSize(block, &size)`: the failed
/// operation reports its error here rather than a size.
fn net_security_size(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let status = async_status(inner, state_ref, args, args.rdx);
    if status != 0 {
        return Ok(status);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 8).map_err(fault)?;
    memory.write_u64(args.r8, 0).map_err(fault)?;
    Ok(S_OK)
}

/// `XNetworkingSecurityInformationResult(block, ...)`: the failed
/// operation's error, nothing written.
fn net_security_result(
    inner: &Arc<Mutex<Inner>>,
    state_ref: &std::sync::Weak<ServicesState>,
    args: &Win64Args,
) -> u64 {
    async_status(inner, state_ref, args, args.rdx)
}

/// `XNetworkingVerifyCertificate(...)`: no security information can
/// exist offline, so no certificate passes.
fn net_verify_certificate(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    NET_UNREACHABLE
}

/// `XNetworkingGetConnectivityHint(&hint)`: initialized, no
/// connectivity (level 1), cost unknown (0), interface type 0, all
/// limit flags clear. The hint never changes in this session.
fn net_connectivity_hint(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.rdx == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.rdx, 16).map_err(fault)?;
    let mut hint = [0u8; 16];
    hint[0..4].copy_from_slice(&1_u32.to_le_bytes());
    hint[12] = 1;
    memory.write_bytes(args.rdx, &hint).map_err(fault)?;
    Ok(S_OK)
}

/// `XNetworkingRegisterConnectivityHintChanged(queue, ctx, cb, &token)`:
/// hands back a token; the callback never fires (the hint is fixed).
fn net_register_hint_changed(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = args.get(4, memory).map_err(fault)?;
    if output == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 8).map_err(fault)?;
    let token = {
        let mut inner = inner.lock().expect("private runtime state");
        let token = inner.next_token;
        inner.next_token = token.wrapping_add(1).max(1);
        token
    };
    memory.write_u64(output, token).map_err(fault)?;
    Ok(S_OK)
}

/// `XNetworkingUnregisterConnectivityHintChanged(token, wait)`.
fn net_unregister_hint_changed(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) { 1 } else { 0 }
}

/// `XDisplayTryEnableHdr(preference, info)`: Xenora presents SDR, so
/// HDR is disabled (2) and the info record is left untouched.
fn display_try_enable_hdr(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if !owned(inner, args.rcx) {
        return E_INVALIDARG;
    }
    2
}

