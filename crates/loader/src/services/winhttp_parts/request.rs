fn read_wide_string(memory: &GuestMemory, address: u64, limit: usize) -> Result<String, u32> {
    if address == 0 {
        return Err(ERROR_INVALID_PARAMETER);
    }
    let mut units = Vec::new();
    for index in 0..limit {
        let unit_address = address
            .checked_add(2 * index as u64)
            .ok_or(ERROR_INVALID_PARAMETER)?;
        let unit = memory
            .read_u16(unit_address)
            .map_err(|_| ERROR_INVALID_PARAMETER)?;
        if unit == 0 {
            return Ok(String::from_utf16_lossy(&units));
        }
        units.push(unit);
    }
    Err(ERROR_INVALID_PARAMETER)
}

fn read_optional_wide_string(memory: &GuestMemory, address: u64) -> Result<Option<String>, u32> {
    if address == 0 {
        Ok(None)
    } else {
        read_wide_string(memory, address, MAX_WIDE_UNITS).map(Some)
    }
}

fn valid_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b' ' && byte != b'\t')
}

fn valid_server_name(text: &str) -> bool {
    !text.is_empty()
        && text.is_ascii()
        && text.bytes().all(|byte| byte > 0x20 && byte != 0x7f)
        && !text
            .bytes()
            .any(|byte| matches!(byte, b'/' | b'\\' | b'?' | b'#'))
}

fn valid_header_name(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn valid_header_value(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte == b'\t' || (0x20..=0x7e).contains(&byte))
}

fn parse_request_headers(
    text: &str,
    require_final_crlf: bool,
) -> Result<Vec<(String, String)>, u32> {
    let mut headers = Vec::new();
    if text.is_empty() {
        return Ok(headers);
    }
    if require_final_crlf && !text.ends_with("\r\n") {
        return Err(ERROR_INVALID_PARAMETER);
    }
    for line in text.split_terminator("\r\n") {
        if line.is_empty() || line.len() > MAX_HEADER_LINE_BYTES {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(ERROR_INVALID_PARAMETER);
        };
        let value = value.trim_matches(|byte| byte == ' ' || byte == '\t');
        if !valid_header_name(name) || !valid_header_value(value) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let lowered = name.to_ascii_lowercase();
        if matches!(lowered.as_str(), "host" | "content-length" | "connection")
            || (lowered == "transfer-encoding" && !value.eq_ignore_ascii_case("chunked"))
        {
            return Err(ERROR_NOT_SUPPORTED);
        }
        headers.push((name.to_owned(), value.to_owned()));
    }
    Ok(headers)
}

fn read_exact_wide_string(memory: &GuestMemory, address: u64, units: usize) -> Result<String, u32> {
    if address == 0 || units > MAX_ADDITIONAL_HEADER_UNITS {
        return Err(ERROR_INVALID_PARAMETER);
    }
    let mut wide = Vec::with_capacity(units);
    for index in 0..units {
        let unit_address = address
            .checked_add(2 * index as u64)
            .ok_or(ERROR_INVALID_PARAMETER)?;
        let unit = memory
            .read_u16(unit_address)
            .map_err(|_| ERROR_INVALID_PARAMETER)?;
        wide.push(unit);
    }
    Ok(String::from_utf16_lossy(&wide))
}

fn read_request_headers(
    memory: &GuestMemory,
    address: u64,
    units: u32,
    require_final_crlf: bool,
) -> Result<Vec<(String, String)>, u32> {
    if address == 0 {
        return if units == 0 {
            Ok(Vec::new())
        } else {
            Err(ERROR_INVALID_PARAMETER)
        };
    }
    let text = if units == u32::MAX {
        read_wide_string(memory, address, MAX_ADDITIONAL_HEADER_UNITS)?
    } else {
        read_exact_wide_string(memory, address, units as usize)?
    };
    if !text.is_ascii() {
        return Err(ERROR_INVALID_PARAMETER);
    }
    parse_request_headers(&text, require_final_crlf)
}

fn request_path(object_name: &str) -> Result<String, u32> {
    if object_name.is_empty() {
        return Ok("/".to_owned());
    }
    if object_name.starts_with('/')
        && object_name.is_ascii()
        && object_name.bytes().all(|byte| byte > 0x20 && byte != 0x7f)
    {
        Ok(object_name.to_owned())
    } else {
        Err(ERROR_WINHTTP_INVALID_URL)
    }
}

fn effective_port(port: u32, secure: bool) -> u16 {
    if port != 0 {
        port as u16
    } else if secure {
        443
    } else {
        80
    }
}

fn build_request_wire(
    snapshot: &RequestSnapshot,
    configured_headers: &[(String, String)],
    additional_headers: &[(String, String)],
    total_length: u32,
) -> Result<Vec<u8>, u32> {
    let path = request_path(&snapshot.object_name)?;
    let port = effective_port(snapshot.port, snapshot.secure);
    let default_port = if snapshot.secure { 443 } else { 80 };
    let host = if snapshot.server.parse::<Ipv6Addr>().is_ok() {
        format!("[{}]", snapshot.server)
    } else {
        snapshot.server.clone()
    };
    let host = if port == default_port {
        host
    } else {
        format!("{host}:{port}")
    };
    let mut request = format!(
        "{} {} {}\r\nHost: {}\r\n",
        snapshot.verb, path, snapshot.version, host
    );
    for (name, value) in configured_headers.iter().chain(additional_headers) {
        if !valid_header_value(value) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    if total_length != 0 {
        request.push_str("Content-Length: ");
        request.push_str(&total_length.to_string());
        request.push_str("\r\n");
    }
    request.push_str("Connection: close\r\n\r\n");
    Ok(request.into_bytes())
}

fn request_parts(
    handles: &WinHttpHandles,
    handle: u64,
) -> Result<(RequestSnapshot, Arc<Mutex<TransportState>>), u32> {
    match handles.kind(handle) {
        Some(HandleKind::Request {
            server,
            port,
            verb,
            object_name,
            version,
            secure,
            timeouts,
            transport,
            ..
        }) => Ok((
            RequestSnapshot {
                server: server.clone(),
                port: *port,
                verb: verb.clone(),
                object_name: object_name.clone(),
                version: version.clone(),
                secure: *secure,
                timeouts: *timeouts.lock().expect("WinHTTP timeouts"),
            },
            Arc::clone(transport),
        )),
        Some(_) => Err(ERROR_WINHTTP_INCORRECT_HANDLE_TYPE),
        None => Err(ERROR_INVALID_HANDLE),
    }
}

fn request_transport(
    handles: &WinHttpHandles,
    handle: u64,
) -> Result<Arc<Mutex<TransportState>>, u32> {
    match handles.kind(handle) {
        Some(HandleKind::Request { transport, .. }) => Ok(Arc::clone(transport)),
        Some(_) => Err(ERROR_WINHTTP_INCORRECT_HANDLE_TYPE),
        None => Err(ERROR_INVALID_HANDLE),
    }
}
