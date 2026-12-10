/// Maps the supported names and numeric literals without consulting DNS or
/// the host's name service. Both initial sends and redirects pass through
/// this policy immediately before opening a socket. IPv4-mapped IPv6
/// addresses are outside the supported literal forms, including mapped IPv4
/// loopback addresses.
fn loopback_addresses(server: &str, port: u16) -> Result<Vec<SocketAddr>, u32> {
    if server.eq_ignore_ascii_case("localhost") {
        return Ok(vec![
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
        ]);
    }
    let address = if let Some(literal) = server
        .strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
    {
        literal.parse::<Ipv6Addr>().map(IpAddr::V6)
    } else {
        server.parse::<IpAddr>()
    }
    .map_err(|_| ERROR_WINHTTP_CANNOT_CONNECT)?;
    if !address.is_loopback() {
        return Err(ERROR_WINHTTP_CANNOT_CONNECT);
    }
    Ok(vec![SocketAddr::new(address, port)])
}

fn connect_tcp(server: &str, port: u16, timeouts: TimeoutSettings) -> Result<TcpStream, u32> {
    let addresses = loopback_addresses(server, port)?;
    let mut saw_timeout = false;
    for address in addresses {
        let result = match timeout_duration(timeouts.connect) {
            Some(duration) => TcpStream::connect_timeout(&address, duration),
            None => TcpStream::connect(address),
        };
        match result {
            Ok(stream) => {
                stream
                    .set_read_timeout(timeout_duration(timeouts.receive))
                    .map_err(io_winhttp_error)?;
                stream
                    .set_write_timeout(timeout_duration(timeouts.send))
                    .map_err(io_winhttp_error)?;
                return Ok(stream);
            }
            Err(error) => {
                saw_timeout |= matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                );
            }
        }
    }
    if saw_timeout {
        Err(ERROR_WINHTTP_TIMEOUT)
    } else {
        Err(ERROR_WINHTTP_CANNOT_CONNECT)
    }
}

fn io_winhttp_error(error: std::io::Error) -> u32 {
    if matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) {
        ERROR_WINHTTP_TIMEOUT
    } else {
        ERROR_WINHTTP_CONNECTION_ERROR
    }
}

fn fail_transport(transport: &Mutex<TransportState>) {
    transport.lock().expect("WinHTTP transport").phase = TransportPhase::Failed;
}

fn read_crlf_line(reader: &mut BufReader<TcpStream>) -> Result<Vec<u8>, u32> {
    let mut line = Vec::new();
    loop {
        if line.len() >= MAX_HEADER_LINE_BYTES {
            return Err(ERROR_WINHTTP_HEADER_SIZE_OVERFLOW);
        }
        let mut byte = [0];
        reader.read_exact(&mut byte).map_err(io_winhttp_error)?;
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
    }
    if line.pop() != Some(b'\r') {
        return Err(ERROR_WINHTTP_INVALID_SERVER_RESPONSE);
    }
    Ok(line)
}

fn parse_one_response_head(reader: &mut BufReader<TcpStream>) -> Result<ResponseHead, u32> {
    let status_line = read_crlf_line(reader)?;
    let mut total = status_line.len() + 2;
    let status_text =
        String::from_utf8(status_line).map_err(|_| ERROR_WINHTTP_INVALID_SERVER_RESPONSE)?;
    let mut raw = format!("{status_text}\r\n");
    let mut parts = status_text.splitn(3, ' ');
    let version = parts.next().ok_or(ERROR_WINHTTP_INVALID_SERVER_RESPONSE)?;
    let status = parts.next().ok_or(ERROR_WINHTTP_INVALID_SERVER_RESPONSE)?;
    let status_text = parts.next().unwrap_or("").to_owned();
    if !matches!(version, "HTTP/1.0" | "HTTP/1.1")
        || status.len() != 3
        || !status.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(ERROR_WINHTTP_INVALID_SERVER_RESPONSE);
    }
    let status = status
        .parse::<u32>()
        .map_err(|_| ERROR_WINHTTP_INVALID_SERVER_RESPONSE)?;
    let mut headers = Vec::new();
    loop {
        let line = read_crlf_line(reader)?;
        total += line.len() + 2;
        if total > MAX_RESPONSE_HEAD_BYTES {
            return Err(ERROR_WINHTTP_HEADER_SIZE_OVERFLOW);
        }
        if line.is_empty() {
            break;
        }
        let line = String::from_utf8(line).map_err(|_| ERROR_WINHTTP_INVALID_SERVER_RESPONSE)?;
        raw.push_str(&line);
        raw.push_str("\r\n");
        let Some((name, value)) = line.split_once(':') else {
            return Err(ERROR_WINHTTP_INVALID_SERVER_RESPONSE);
        };
        let value = value.trim_matches(|byte| byte == ' ' || byte == '\t');
        if !valid_header_name(name) || !valid_header_value(value) {
            return Err(ERROR_WINHTTP_INVALID_SERVER_RESPONSE);
        }
        headers.push((name.to_owned(), value.to_owned()));
    }
    Ok(ResponseHead {
        status,
        status_text,
        headers,
        raw,
    })
}

fn parse_response(
    reader: &mut BufReader<TcpStream>,
    verb: &str,
) -> Result<(ResponseHead, BodyKind), u32> {
    let head = loop {
        let head = parse_one_response_head(reader)?;
        if !(100..200).contains(&head.status) || head.status == 101 {
            break head;
        }
    };
    let no_body = verb.eq_ignore_ascii_case("HEAD")
        || (100..200).contains(&head.status)
        || head.status == 204
        || head.status == 304;
    let body = if no_body {
        BodyKind::Empty
    } else if head
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"))
    {
        let transfer_encodings = head
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"))
            .map(|(_, value)| value)
            .collect::<Vec<_>>();
        if transfer_encodings.len() != 1 {
            return Err(ERROR_WINHTTP_INVALID_SERVER_RESPONSE);
        }
        if !transfer_encodings[0].eq_ignore_ascii_case("chunked") {
            return Err(ERROR_NOT_SUPPORTED);
        }
        BodyKind::Chunked
    } else {
        let mut length = None;
        for (name, value) in &head.headers {
            if name.eq_ignore_ascii_case("content-length") {
                let parsed = value
                    .parse::<u64>()
                    .map_err(|_| ERROR_WINHTTP_INVALID_SERVER_RESPONSE)?;
                if let Some(previous) = length {
                    if previous != parsed {
                        return Err(ERROR_WINHTTP_INVALID_SERVER_RESPONSE);
                    }
                } else {
                    length = Some(parsed);
                }
            }
        }
        if let Some(length) = length {
            BodyKind::Fixed(length)
        } else {
            BodyKind::UntilClose { eof: false }
        }
    };
    Ok((head, body))
}

fn fill_chunked_queue(
    reader: &mut BufReader<TcpStream>,
    state: &mut ChunkedState,
    target: usize,
) -> Result<(), u32> {
    while state.queued.len() < target {
        match state.position {
            ChunkedPosition::Eof => break,
            ChunkedPosition::SizeLine => {
                let line = read_crlf_line(reader)?;
                let text =
                    String::from_utf8(line).map_err(|_| ERROR_WINHTTP_INVALID_SERVER_RESPONSE)?;
                let size_text = text.split(';').next().unwrap_or("").trim();
                if size_text.is_empty()
                    || size_text.len() > 16
                    || !size_text.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(ERROR_WINHTTP_INVALID_SERVER_RESPONSE);
                }
                let size = u64::from_str_radix(size_text, 16)
                    .map_err(|_| ERROR_WINHTTP_INVALID_SERVER_RESPONSE)?;
                state.chunk_remaining = size;
                state.position = if size == 0 {
                    ChunkedPosition::Trailers
                } else {
                    ChunkedPosition::Data
                };
            }
            ChunkedPosition::Data => {
                let wanted = (target - state.queued.len())
                    .min(state.chunk_remaining as usize)
                    .min(MAX_READ_CHUNK_BYTES);
                if wanted == 0 {
                    continue;
                }
                let mut bytes = vec![0; wanted];
                let count = reader.read(&mut bytes).map_err(io_winhttp_error)?;
                if count == 0 {
                    return Err(ERROR_WINHTTP_CONNECTION_ERROR);
                }
                bytes.truncate(count);
                state.queued.extend(bytes);
                state.chunk_remaining -= count as u64;
                if state.chunk_remaining == 0 {
                    state.position = ChunkedPosition::DataCrLf;
                }
                break;
            }
            ChunkedPosition::DataCrLf => {
                let mut crlf = [0; 2];
                reader.read_exact(&mut crlf).map_err(io_winhttp_error)?;
                if &crlf != b"\r\n" {
                    return Err(ERROR_WINHTTP_INVALID_SERVER_RESPONSE);
                }
                state.position = ChunkedPosition::SizeLine;
            }
            ChunkedPosition::Trailers => loop {
                let line = read_crlf_line(reader)?;
                state.trailer_bytes += line.len() + 2;
                if state.trailer_bytes > MAX_RESPONSE_HEAD_BYTES {
                    return Err(ERROR_WINHTTP_HEADER_SIZE_OVERFLOW);
                }
                if line.is_empty() {
                    state.position = ChunkedPosition::Eof;
                    break;
                }
                let line =
                    String::from_utf8(line).map_err(|_| ERROR_WINHTTP_INVALID_SERVER_RESPONSE)?;
                let Some((name, value)) = line.split_once(':') else {
                    return Err(ERROR_WINHTTP_INVALID_SERVER_RESPONSE);
                };
                let value = value.trim_matches(|byte| byte == ' ' || byte == '\t');
                if !valid_header_name(name) || !valid_header_value(value) {
                    return Err(ERROR_WINHTTP_INVALID_SERVER_RESPONSE);
                }
            },
        }
    }
    Ok(())
}
