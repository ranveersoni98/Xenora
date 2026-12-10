fn register_wsa_byteorder(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    symbol: &'static str,
    wide: bool,
) {
    let state = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        symbol,
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let result = (|| {
                state
                    .winsock
                    .lock()
                    .expect("guest Winsock state")
                    .socket(args.rcx)?;
                if args.r8 == 0 {
                    return Err(WSAEFAULT);
                }
                if wide {
                    memory.check_write(args.r8, 4).map_err(|_| WSAEFAULT)?;
                    memory
                        .write_u32(args.r8, (args.rdx as u32).swap_bytes())
                        .map_err(|_| WSAEFAULT)?;
                } else {
                    memory.check_write(args.r8, 2).map_err(|_| WSAEFAULT)?;
                    memory
                        .write_u16(args.r8, (args.rdx as u16).swap_bytes())
                        .map_err(|_| WSAEFAULT)?;
                }
                Ok(0)
            })();
            socket_result(&state, cpu.gs_base, result)
        },
    );
}

fn read_inet_text(memory: &GuestMemory, address: u64, unicode: bool) -> Result<String, u32> {
    let mut text = String::new();
    // No valid IPv4 or IPv6 presentation exceeds 45 characters. A string
    // still unterminated after that point is simply not a valid address.
    for index in 0..=45u64 {
        let unit = if unicode {
            memory
                .read_u16(address + index * 2)
                .map_err(|_| WSAEFAULT)?
        } else {
            u16::from(memory.read_u8(address + index).map_err(|_| WSAEFAULT)?)
        };
        if unit == 0 {
            return Ok(text);
        }
        if unit > 0x7f {
            text.push('\u{1}');
        } else {
            text.push(char::from(unit as u8));
        }
    }
    Ok(text)
}

fn write_inet_output(
    memory: &mut GuestMemory,
    output: u64,
    text: &str,
    unicode: bool,
    capacity: u64,
) -> Result<(), u32> {
    let required = text.len() as u64 + 1;
    if capacity < required {
        return Err(ERROR_INVALID_PARAMETER);
    }
    if unicode {
        let bytes = required.checked_mul(2).ok_or(ERROR_INVALID_PARAMETER)?;
        memory
            .check_write(output, bytes as usize)
            .map_err(|_| WSAEFAULT)?;
        for (index, unit) in text.encode_utf16().chain([0]).enumerate() {
            memory
                .write_u16(output + index as u64 * 2, unit)
                .map_err(|_| WSAEFAULT)?;
        }
    } else {
        memory
            .check_write(output, required as usize)
            .map_err(|_| WSAEFAULT)?;
        memory
            .write_bytes(output, text.as_bytes())
            .map_err(|_| WSAEFAULT)?;
        memory
            .write_u8(output + text.len() as u64, 0)
            .map_err(|_| WSAEFAULT)?;
    }
    Ok(())
}

fn register_address_conversion(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for symbol in ["htons", "ntohs"] {
        registry.register(MODULE, symbol, |args, _, _| {
            Ok(u64::from((args.rcx as u16).swap_bytes()))
        });
    }
    for symbol in ["htonl", "ntohl"] {
        registry.register(MODULE, symbol, |args, _, _| {
            Ok(u64::from((args.rcx as u32).swap_bytes()))
        });
    }
    for (symbol, wide) in [
        ("WSAHtonl", true),
        ("WSAHtons", false),
        ("WSANtohl", true),
        ("WSANtohs", false),
    ] {
        register_wsa_byteorder(registry, state, symbol, wide);
    }
    for (symbol, unicode) in [("inet_ntop", false), ("InetNtopW", true)] {
        let format_state = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let result = (|| {
                    let family = args.rcx as u32;
                    if family != 2 && family != 23 {
                        return Err(WSAEAFNOSUPPORT);
                    }
                    if args.r8 == 0 || args.r9 == 0 {
                        return Err(ERROR_INVALID_PARAMETER);
                    }
                    if args.rdx == 0 {
                        return Err(WSAEFAULT);
                    }
                    let text = match family {
                        2 => {
                            let mut address = [0; 4];
                            memory
                                .read_bytes(args.rdx, &mut address)
                                .map_err(|_| WSAEFAULT)?;
                            std::net::Ipv4Addr::from(address).to_string()
                        }
                        _ => {
                            let mut address = [0; 16];
                            memory
                                .read_bytes(args.rdx, &mut address)
                                .map_err(|_| WSAEFAULT)?;
                            super::network::format_ipv6_windows(address)
                        }
                    };
                    write_inet_output(memory, args.r8, &text, unicode, args.r9)?;
                    Ok(args.r8)
                })();
                match result {
                    Ok(value) => Ok(value),
                    Err(error) => format_state.fail(cpu.gs_base, error, 0),
                }
            },
        );
    }
    for (symbol, unicode) in [("inet_pton", false), ("InetPtonW", true)] {
        let parse_state = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let result = (|| {
                    let family = args.rcx as u32;
                    if family != 2 && family != 23 {
                        return Err(WSAEAFNOSUPPORT);
                    }
                    if args.rdx == 0 || args.r8 == 0 {
                        return Err(WSAEFAULT);
                    }
                    let text = read_inet_text(memory, args.rdx, unicode)?;
                    let bytes = match family {
                        2 => text
                            .parse::<std::net::Ipv4Addr>()
                            .ok()
                            .map(|address| address.octets().to_vec()),
                        _ => text
                            .parse::<std::net::Ipv6Addr>()
                            .ok()
                            .map(|address| address.octets().to_vec()),
                    };
                    let Some(bytes) = bytes else {
                        return Ok(0);
                    };
                    memory.write_bytes(args.r8, &bytes).map_err(|_| WSAEFAULT)?;
                    Ok(1)
                })();
                match result {
                    Ok(value) => Ok(value),
                    Err(error) => parse_state.fail(cpu.gs_base, error, SOCKET_ERROR),
                }
            },
        );
    }
}

