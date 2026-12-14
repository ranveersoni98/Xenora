    pub fn standard_stream(context: &mut ServiceContext<'_>, index: u32) -> Outcome<u64> {
        context.state.crt_streams().file(context.memory, index)
    }

    pub fn vfwprintf(
        context: &mut ServiceContext<'_>,
        options: u64,
        stream: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");

            streams.print_wide(
                context.memory,
                &mut drive,
                options,
                stream,
                format,
                locale,
                arguments,
            )
        };

        or_errno(context, outcome)
    }

    pub fn vfprintf(
        context: &mut ServiceContext<'_>,
        options: u64,
        stream: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.print(
                context.memory,
                &mut drive,
                options,
                stream,
                format,
                locale,
                arguments,
            )
        };
        or_errno(context, outcome)
    }

    pub fn fwrite(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
        count: u64,
        stream: u64,
    ) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.write_items(context.memory, &mut drive, buffer, size, count, stream)
        };
        or_errno(context, outcome)
    }

    pub fn fread(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u64,
        count: u64,
        stream: u64,
    ) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.read_items(context.memory, &drive, buffer, size, count, stream)
        };
        or_errno(context, outcome)
    }

    pub fn fgetc(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.read_character_file(&drive, stream)
        };
        or_errno(context, outcome)
    }

    /// `fseek`: the 32-bit form, as `long` is 32 bits on Win64. It is the
    /// 64-bit one with the offset narrowed, which loses nothing a 32-bit
    /// guest argument could have held.
    pub fn fseek(
        context: &mut ServiceContext<'_>,
        stream: u64,
        offset: i32,
        origin: i32,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            if origin < 0 {
                Ok(Err(crt_streams::Failed(-1, crt::EINVAL)))
            } else {
                streams.seek(&drive, stream, i64::from(offset), origin as u32)
            }
        };
        or_errno(context, outcome)
    }

    /// `ftell`: the 32-bit form. A position past what `long` holds is
    /// `EINVAL`, as the documentation of `_ftelli64` gives no other answer
    /// for the narrow form there.
    pub fn ftell(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            match streams.tell(stream)? {
                Ok(at) => match i32::try_from(at) {
                    Ok(at) => Ok(Ok(at)),
                    Err(_) => Ok(Err(crt_streams::Failed(-1_i32, crt::EINVAL))),
                },
                Err(crt_streams::Failed(_, errno)) => Ok(Err(crt_streams::Failed(-1_i32, errno))),
            }
        };
        or_errno(context, outcome)
    }

    pub fn rewind(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<()> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.rewind_file(&drive, stream)
        };
        or_errno(context, outcome)
    }

    // The buffer forms of printf, and the secure forms (#466). They share the
    // formatter through `crt_streams`; the stream state only serves `putchar`
    // and `vfprintf_s`.

    #[allow(clippy::too_many_arguments)]
    pub fn vswscanf(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = crt_scan::scan_wide_string(
            context.memory,
            options,
            buffer,
            count,
            format,
            locale,
            arguments,
        );

        or_errno(context, outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vsscanf(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = crt_scan::scan_string(
            context.memory,
            options,
            buffer,
            count,
            format,
            locale,
            arguments,
        );
        or_errno(context, outcome)
    }

    pub fn vsprintf(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let encoding = if locale == 0 {
            Some(crt_format::GuestEncoding::Windows1252)
        } else {
            context
                .state
                .crt_format_locales
                .lock()
                .expect("format locales")
                .get(&locale)
                .copied()
        };
        let outcome = match encoding {
            Some(encoding) => crt_streams::print_to_buffer_with_encoding(
                context.memory,
                options,
                buffer,
                count,
                format,
                0, // The locale handle was validated against this process state.
                arguments,
                encoding,
            ),
            None => crt_streams::print_to_buffer(
                context.memory,
                options,
                buffer,
                count,
                format,
                locale,
                arguments,
            ),
        };
        or_errno(context, outcome)
    }

    pub fn vswprintf(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = crt_streams::print_to_wide_buffer(
            context.memory,
            options,
            buffer,
            count,
            format,
            locale,
            arguments,
        );
        or_errno(context, outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vsprintf_s(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = crt_streams::print_to_buffer_secure(
            context.memory,
            options,
            buffer,
            count,
            format,
            locale,
            arguments,
        );
        or_errno(context, outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vswprintf_s(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let result = crt_streams::print_to_wide_secure(
            context.memory,
            options,
            buffer,
            count,
            None,
            format,
            locale,
            arguments,
        );
        or_errno(context, result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn vsnwprintf_s(
        context: &mut ServiceContext<'_>,
        options: u64,
        buffer: u64,
        count: u64,
        maximum: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let result = crt_streams::print_to_wide_secure(
            context.memory,
            options,
            buffer,
            count,
            Some(maximum),
            format,
            locale,
            arguments,
        );
        or_errno(context, result)
    }

    pub fn vfprintf_s(
        context: &mut ServiceContext<'_>,
        options: u64,
        stream: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        // The secure stream form validates what the plain one validates, and
        // `%n` is invalid in both, so they are the same here.
        vfprintf(context, options, stream, format, locale, arguments)
    }

    // Formatted input (#605): `crt_scan.rs` holds the rules. The string form
    // needs no stream state; the stream form reads `stdin` or a file.

    pub fn vfscanf(
        context: &mut ServiceContext<'_>,
        options: u64,
        stream: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.scan(
                context.memory,
                &drive,
                options,
                stream,
                format,
                locale,
                arguments,
            )
        };
        or_errno(context, outcome)
    }

    pub fn putchar(context: &mut ServiceContext<'_>, character: i32) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.put_character_stdout(&mut drive, character)
        };
        or_errno(context, outcome)
    }

    pub fn fputs(context: &mut ServiceContext<'_>, text: u64, stream: u64) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.put_string(context.memory, &mut drive, text, stream)
        };
        or_errno(context, outcome)
    }

    /// `puts`: the string and a newline to stdout. Returns a nonnegative
    /// value, or `EOF` with `errno` set.
    pub fn puts(context: &mut ServiceContext<'_>, text: u64) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.put_line_stdout(context.memory, &mut drive, text)
        };
        or_errno(context, outcome)
    }

    pub fn getchar(context: &mut ServiceContext<'_>) -> Outcome<i32> {
        Ok(context.state.crt_streams().character_stdin())
    }

    pub fn feof(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = context.state.crt_streams().end_of_file(stream);
        or_errno(context, outcome)
    }

    pub fn ferror(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = context.state.crt_streams().error_indicator(stream);
        or_errno(context, outcome)
    }

    pub fn fflush(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        context.state.crt_streams().flush(stream)
    }

    pub fn setvbuf(
        context: &mut ServiceContext<'_>,
        stream: u64,
        _buffer: u64,
        mode: i32,
        size: u64,
    ) -> Outcome<i32> {
        let outcome = context.state.crt_streams().set_buffer(stream, mode, size);
        or_errno(context, outcome)
    }

    pub fn setbuf(context: &mut ServiceContext<'_>, stream: u64, _buffer: u64) -> Outcome<()> {
        let outcome = context.state.crt_streams().set_buffer_legacy(stream);
        or_errno(context, outcome)
    }

    fn fiopen_common(
        context: &mut ServiceContext<'_>,
        name: u64,
        flags: i32,
        protection: i32,
        wide: bool,
    ) -> Outcome<u64> {
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;

        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");

            streams.open_msvc_file(
                context.memory,
                &mut drive,
                name,
                flags as u32,
                protection as u32,
                wide,
                default_binary,
            )
        };

        or_errno(context, outcome)
    }

    pub fn fiopen_narrow(
        context: &mut ServiceContext<'_>,
        name: u64,
        flags: i32,
        protection: i32,
    ) -> Outcome<u64> {
        fiopen_common(context, name, flags, protection, false)
    }

    pub fn fiopen_wide(
        context: &mut ServiceContext<'_>,
        name: u64,
        flags: i32,
        protection: i32,
    ) -> Outcome<u64> {
        fiopen_common(context, name, flags, protection, true)
    }

    pub fn fopen(context: &mut ServiceContext<'_>, name: u64, mode: u64) -> Outcome<u64> {
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.open(context.memory, &mut drive, name, mode, default_binary)
        };
        or_errno(context, outcome)
    }

    pub fn fclose(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.close(context.memory, &mut drive, stream)
        };
        or_errno(context, outcome)
    }

    pub fn tmpfile(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.open_temporary(context.memory, &mut drive)
        };
        or_errno(context, outcome)
    }

    pub fn tmpnam(context: &mut ServiceContext<'_>, buffer: u64) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.temporary_name(context.memory, &drive, buffer)
        };
        or_errno(context, outcome)
    }

    pub fn fgets(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        count: i32,
        stream: u64,
    ) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.get_line(context.memory, &drive, buffer, count, stream)
        };
        or_errno(context, outcome)
    }

    pub fn fputws(context: &mut ServiceContext<'_>, text: u64, stream: u64) -> Outcome<u32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.write_wide_string(context.memory, &mut drive, text, stream)
        };
        or_errno(context, outcome)
    }

    pub fn fgetws(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        count: i32,
        stream: u64,
    ) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.read_wide_line(
                context.memory,
                &mut drive,
                buffer,
                count as u32 as u64,
                stream,
            )
        };
        or_errno(context, outcome)
    }

    pub fn putwchar(context: &mut ServiceContext<'_>, unit: u32) -> Outcome<u32> {
        let outcome = context.state.crt_streams().wide_character_stdout(unit);
        or_errno(context, outcome)
    }

    pub fn fputwc(context: &mut ServiceContext<'_>, unit: u32, stream: u64) -> Outcome<u32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.write_wide_unit(&mut drive, unit, stream)
        };
        or_errno(context, outcome)
    }

    pub fn getwchar(context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(context.state.crt_streams().wide_character_stdin())
    }

    pub fn _ftelli64(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<u64> {
        let outcome = context.state.crt_streams().tell(stream);
        or_errno(context, outcome).map(|position| position as u64)
    }

    pub fn _fseeki64(
        context: &mut ServiceContext<'_>,
        stream: u64,
        offset: u64,
        origin: i32,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.seek(&drive, stream, offset as i64, origin as u32)
        };
        or_errno(context, outcome)
    }

    pub fn fgetpos(context: &mut ServiceContext<'_>, stream: u64, position: u64) -> Outcome<i32> {
        let outcome = context
            .state
            .crt_streams()
            .get_position(context.memory, stream, position);
        or_errno(context, outcome)
    }

    pub fn fsetpos(context: &mut ServiceContext<'_>, stream: u64, position: u64) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.set_position(context.memory, &drive, stream, position)
        };
        or_errno(context, outcome)
    }

    pub fn remove(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.remove_file(context.memory, &mut drive, name)
        };
        or_errno(context, outcome)
    }

    pub fn rename(context: &mut ServiceContext<'_>, from: u64, to: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.rename_file(context.memory, &mut drive, from, to)
        };
        or_errno(context, outcome)
    }

    pub fn _open(
        context: &mut ServiceContext<'_>,
        name: u64,
        flags: i32,
        mode: i32,
    ) -> Outcome<i32> {
        open_descriptor_path(context, name, flags, mode, false)
    }

    pub fn _wopen(
        context: &mut ServiceContext<'_>, name: u64, flags: i32, mode: i32,
    ) -> Outcome<i32> {
        open_descriptor_path(context, name, flags, mode, true)
    }

    fn open_descriptor_path(
        context: &mut ServiceContext<'_>, name: u64, flags: i32, _mode: i32, wide: bool,
    ) -> Outcome<i32> {
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.open_descriptor(
                context.memory,
                &mut drive,
                name,
                flags as u32,
                default_binary,
                wide,
            )
        };
        or_errno(context, outcome)
    }

    pub fn _locking(
        context: &mut ServiceContext<'_>,
        fd: i32,
        mode: i32,
        nbytes: i32,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            streams.lock_descriptor(fd, mode, nbytes)
        };
        or_errno(context, outcome)
    }

    pub fn _commit(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            streams.commit_descriptor(fd)
        };
        or_errno(context, outcome)
    }

    pub fn _close(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.close_descriptor(context.memory, &mut drive, fd)
        };
        or_errno(context, outcome)
    }

    pub fn _read(
        context: &mut ServiceContext<'_>,
        fd: i32,
        buffer: u64,
        count: u32,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.read_descriptor(context.memory, &drive, fd, buffer, count)
        };
        or_errno(context, outcome)
    }

    pub fn _write(
        context: &mut ServiceContext<'_>,
        fd: i32,
        buffer: u64,
        count: u32,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.write_descriptor(context.memory, &mut drive, fd, buffer, count)
        };
        or_errno(context, outcome)
    }

    pub fn _lseek(
        context: &mut ServiceContext<'_>,
        fd: i32,
        offset: i32,
        origin: i32,
    ) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.seek_descriptor(&drive, fd, offset, origin)
        };
        or_errno(context, outcome)
    }

    pub fn _lseeki64(
        context: &mut ServiceContext<'_>,
        fd: i32,
        offset: u64,
        origin: i32,
    ) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.seek_descriptor64(&drive, fd, offset as i64, origin)
        };
        let outcome =
            outcome.map(|inner| {
                inner.map(|position| position as u64).map_err(
                    |crt_streams::Failed(value, errno)| crt_streams::Failed(value as u64, errno),
                )
            });
        or_errno(context, outcome)
    }

    pub fn _telli64(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.tell_descriptor64(&drive, fd)
        };
        let outcome =
            outcome.map(|inner| {
                inner.map(|position| position as u64).map_err(
                    |crt_streams::Failed(value, errno)| crt_streams::Failed(value as u64, errno),
                )
            });
        or_errno(context, outcome)
    }

    pub fn set_current_directory_a(context: &mut ServiceContext<'_>, path: u64) -> Outcome<bool> {
        if path == 0 {
            return context.state.fail(context.teb, 87, 0).map(|v| v != 0);
        }
        let bytes = crt_streams::c_string(context.memory, path, 32768)
            .map_err(ExitReason::MemoryFault)?;
        let input = bytes.into_iter().map(char::from).collect::<String>().replace('/', "\\");
        super::win32_compat_batch196::setcwd_path(context.state, context.teb, input)
            .map(|v| v != 0)
    }

    pub fn _wutime64(context: &mut ServiceContext<'_>, name: u64, times: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.utime_wide(context.memory, &mut drive, name, times, context.state.clock.now_filetime())
        };
        or_errno(context, outcome)
    }

    pub fn _wfsopen(
        context: &mut ServiceContext<'_>, name: u64, mode: u64, share: i32,
    ) -> Outcome<u64> {
        // The guest drive supports shared access without deny locks.
        if share != 0x40 {
            crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
            return Ok(0);
        }
        _wfopen(context, name, mode)
    }

    pub fn _wfopen_s(
        context: &mut ServiceContext<'_>, file: u64, name: u64, mode: u64,
    ) -> Outcome<i32> {
        if file == 0 {
            crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
            return Ok(crt::EINVAL as i32);
        }
        context.memory.write_u64(file, 0).map_err(ExitReason::MemoryFault)?;
        let stream = _wfopen(context, name, mode)?;
        if stream == 0 {
            let address = context.memory.crt_errno_address(context.teb).map_err(ExitReason::MemoryFault)?;
            return context.memory.read_u32(address).map(|e| e as i32).map_err(ExitReason::MemoryFault);
        }
        context.memory.write_u64(file, stream).map_err(ExitReason::MemoryFault)?;
        Ok(0)
    }

    pub fn _wfopen(context: &mut ServiceContext<'_>, name: u64, mode: u64) -> Outcome<u64> {
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.open_wide(context.memory, &mut drive, name, mode, default_binary)
        };
        or_errno(context, outcome)
    }

    pub fn _wunlink(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.unlink_file(context.memory, &mut drive, name, true)
        };
        or_errno(context, outcome)
    }

    pub fn _waccess(context: &mut ServiceContext<'_>, name: u64, mode: i32) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.access_file(context.memory, &mut drive, name, true, mode as u32)
        };
        or_errno(context, outcome)
    }

    pub fn _wmkdir(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.make_dir_wide(context.memory, &mut drive, name)
        };
        or_errno(context, outcome)
    }

    pub fn _chmod(context: &mut ServiceContext<'_>, name: u64, mode: i32) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.chmod(context.memory, &mut drive, name, mode as u32)
        };
        or_errno(context, outcome)
    }

    pub fn _wchmod(context: &mut ServiceContext<'_>, name: u64, mode: i32) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.chmod_wide(context.memory, &mut drive, name, mode as u32)
        };
        or_errno(context, outcome)
    }

    pub fn _wstat64(context: &mut ServiceContext<'_>, name: u64, output: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.stat_wide(context.memory, &mut drive, name, output, true)
        };
        or_errno(context, outcome)
    }

    pub fn _wstat64i32(context: &mut ServiceContext<'_>, name: u64, output: u64) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.stat_wide(context.memory, &mut drive, name, output, false)
        };
        or_errno(context, outcome)
    }

    pub fn _assert(
        context: &mut ServiceContext<'_>,
        expression: u64,
        file: u64,
        line: u32,
    ) -> Outcome<()> {
        let mut streams = context.state.crt_streams();
        let mut drive = context.state.objects.lock().expect("guest object state");
        streams.assert_failure(context.memory, &mut drive, expression, file, line)
    }

    /// `_beginthreadex`: the CRT spelling of CreateThread. The answer is the
    /// handle itself, with 0 and an errno for a failure instead of the
    /// kernel32 INVALID_HANDLE_VALUE and last error. The CRT passes the
    /// security attributes through, so they are refused exactly as
    /// CreateThread refuses them; the errno mapping is EINVAL for the
    /// arguments and the environment, ENOMEM for the machine having no room.
    pub fn _beginthreadex(
        context: &mut ServiceContext<'_>,
        security: u64,
        stack_size: u64,
        start: u64,
        arglist: u64,
        initflag: u32,
        thrdaddr: u64,
    ) -> Outcome<u64> {
        use crate::services::crt_files::{EINVAL, ENOMEM};
        fn failure(context: &mut ServiceContext<'_>, errno: u32) -> Result<u64, ExitReason> {
            crt::set_errno(context.memory, context.teb, errno)?;
            Ok(0)
        }
        if security != 0
            || initflag & !(threads::CREATE_SUSPENDED | threads::STACK_SIZE_PARAM_IS_A_RESERVATION)
                != 0
            || start == 0
        {
            return failure(context, EINVAL);
        }
        // Detached callers (DLLs spawning workers during load, before the
        // first scheduler attach) still get a real thread: `create_thread`
        // queues it Ready/suspended and the next attach runs it. Mirrors the
        // CreateThread detached fix in services/threads.rs.
        let request = threads::ThreadRequest {
            stack: stack_size,
            start,
            parameter: arglist,
            suspended: initflag & threads::CREATE_SUSPENDED != 0,
            reservation: initflag & threads::STACK_SIZE_PARAM_IS_A_RESERVATION != 0,
            id_output: thrdaddr,
        };
        let handle = context
            .state
            .create_thread(context.teb, context.memory, &request)?;
        if handle != 0 {
            return Ok(handle);
        }
        let errno = match context.state.last_error(context.teb) {
            8 => ENOMEM,
            _ => EINVAL,
        };
        failure(context, errno)
    }

    /// `_endthreadex`: the CRT spelling of ExitThread. Unlike `_endthread` it
    /// does not close the thread's handle, which is exactly what the kernel32
    /// service does not do either, so the two share their semantics.
    pub fn _endthreadex(context: &mut ServiceContext<'_>, code: u32) -> Outcome<()> {
        let mut table = context.state.threads.lock().expect("guest thread table");
        let Some(id) = table.id_of(context.teb) else {
            return Err(ExitReason::IllegalInstruction(0xFE));
        };
        table.threads.get_mut(&id).expect("thread found above").exit = Some(code);
        Err(ExitReason::GuestThreadExited)
    }

    /// `_mkdir` and `_rmdir` are drive operations the descriptor layer is no
    /// part of: the narrow path resolves as every drive path does.
    pub fn _pipe(context: &mut ServiceContext<'_>, fds: u64, size: u32, mode: i32) -> Outcome<i32> {
        let _ = (size, mode);
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.pipe_create(context.memory, &mut drive, fds)
        };
        or_errno(context, outcome)
    }

    pub fn _mkdir(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        let bytes =
            crt_streams::c_string(context.memory, name, 260).map_err(ExitReason::MemoryFault)?;
        let resolved = context.state.crt_streams().resolve_path(&bytes);
        let outcome = {
            let mut drive = context.state.objects.lock().expect("guest object state");
            match resolved {
                Some(path) => drive
                    .drive_mkdir(&path)
                    .map(|()| 0)
                    .map_err(|errno| crt_streams::Failed(-1, errno)),
                None => Err(crt_streams::Failed(-1, crt::EINVAL)),
            }
        };
        or_errno(context, Ok(outcome))
    }

    pub fn _rmdir(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        let bytes =
            crt_streams::c_string(context.memory, name, 260).map_err(ExitReason::MemoryFault)?;
        let resolved = context.state.crt_streams().resolve_path(&bytes);
        let outcome = {
            let mut drive = context.state.objects.lock().expect("guest object state");
            match resolved {
                Some(path) => drive
                    .drive_rmdir(&path)
                    .map(|()| 0)
                    .map_err(|errno| crt_streams::Failed(-1, errno)),
                None => Err(crt_streams::Failed(-1, crt::EINVAL)),
            }
        };
        or_errno(context, Ok(outcome))
    }

    pub fn _fstat64(context: &mut ServiceContext<'_>, fd: i32, buffer: u64) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.stat_descriptor64(context.memory, &drive, fd, buffer)
        };
        or_errno(context, outcome)
    }

    pub fn _fdopen(context: &mut ServiceContext<'_>, fd: i32, mode: u64) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.fdopen_stream(context.memory, &drive, fd, mode)
        };
        or_errno(context, outcome)
    }

    pub fn _creat(context: &mut ServiceContext<'_>, name: u64, mode: i32) -> Outcome<i32> {
        let _ = mode;
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.create_descriptor(context.memory, &mut drive, name, default_binary)
        };
        or_errno(context, outcome)
    }

    pub fn _mktemp(context: &mut ServiceContext<'_>, template: u64) -> Outcome<u64> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let drive = context.state.objects.lock().expect("guest object state");
            streams.make_temporary_name(context.memory, &drive, template)
        };
        or_errno(context, outcome)
    }

    pub fn _dup(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            streams.duplicate_descriptor(fd)
        };
        or_errno(context, outcome)
    }

    pub fn _dup2(context: &mut ServiceContext<'_>, fd: i32, target: i32) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.duplicate_descriptor2(context.memory, &mut drive, fd, target)
        };
        or_errno(context, outcome)
    }

    pub fn _setmode(context: &mut ServiceContext<'_>, fd: i32, mode: i32) -> Outcome<i32> {
        let outcome = {
            let mut streams = context.state.crt_streams();
            streams.set_descriptor_mode(fd, mode)
        };
        or_errno(context, outcome)
    }

    pub fn _fileno(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = context.state.crt_streams().descriptor_of(stream);
        or_errno(context, outcome)
    }

    pub fn _isatty(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<i32> {
        let outcome = context.state.crt_streams().is_terminal(fd);
        or_errno(context, outcome)
    }

    pub fn ungetc(context: &mut ServiceContext<'_>, c: i32, stream: u64) -> Outcome<i32> {
        let outcome = context.state.crt_streams().ungetc(c, stream);
        or_errno(context, outcome)
    }

    /// `_open_osfhandle`. The descriptor number wrapping the kernel handle,
    /// which the CRT takes ownership of. The flags are the stream mode bits
    /// the hosted runtime's descriptors do not carry: the pipe ends know
    /// their direction already, so only the append bit would matter and no
    /// pipe honors it.
    pub fn _open_osfhandle(
        context: &mut ServiceContext<'_>,
        osfhandle: u64,
        flags: i32,
    ) -> Outcome<i32> {
        let outcome = {
            let drive = context.state.objects.lock().expect("guest object state");
            context
                .state
                .crt_streams()
                .open_osfhandle(&drive, osfhandle)
        };
        let _ = flags;
        or_errno(context, outcome)
    }

    /// `_get_osfhandle`. The kernel handle a descriptor wraps, or -1 with
    /// `EBADF` for one that is no file at all. A CRT-opened file answers
    /// the kernel object the real CRT always has behind its descriptors,
    /// synthesized the first time a guest asks (#1312).
    pub fn _get_osfhandle(context: &mut ServiceContext<'_>, fd: i32) -> Outcome<u64> {
        let outcome = {
            let mut drive = context.state.objects.lock().expect("guest object state");
            context.state.crt_streams().get_osfhandle(&mut drive, fd)
        };
        or_errno(context, outcome)
    }

    /// `_filbuf`. The byte read as an unsigned char, or EOF at the end of
    /// the stream or for one that is not open and readable. The streams
    /// here are unbuffered, so the byte is simply the next one.
    pub fn _filbuf(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<i32> {
        let outcome = {
            let drive = context.state.objects.lock().expect("guest object state");
            context.state.crt_streams().filbuf(&drive, stream)
        };
        or_errno(context, outcome)
    }

    /// `_flsbuf`. The byte written, or EOF for a stream that is not open
    /// and writable.
    pub fn _flsbuf(context: &mut ServiceContext<'_>, c: i32, stream: u64) -> Outcome<i32> {
        let outcome = {
            let mut drive = context.state.objects.lock().expect("guest object state");
            context.state.crt_streams().flsbuf(&mut drive, c, stream)
        };
        or_errno(context, outcome)
    }

    pub fn _access(context: &mut ServiceContext<'_>, name: u64, mode: i32) -> Outcome<i32> {
        let outcome = {
            let streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.access_file(context.memory, &mut drive, name, false, mode as u32)
        };
        or_errno(context, outcome)
    }

    pub fn _unlink(context: &mut ServiceContext<'_>, name: u64) -> Outcome<i32> {
        // `_unlink` is `remove` by another name, as Microsoft's page says.
        remove(context, name)
    }

    pub fn fopen_s(
        context: &mut ServiceContext<'_>,
        file: u64,
        name: u64,
        mode: u64,
    ) -> Outcome<i32> {
        let default_binary = context
            .state
            .crt_startup()
            .file_mode_binary(context.memory)?;
        let outcome = {
            let mut streams = context.state.crt_streams();
            let mut drive = context.state.objects.lock().expect("guest object state");
            streams.open_secure(context.memory, &mut drive, file, name, mode, default_binary)
        };
        or_errno(context, outcome)
    }

    pub fn clearerr(context: &mut ServiceContext<'_>, stream: u64) -> Outcome<()> {
        if stream == 0 {
            // The invalid parameter handler is not modelled; `errno` is
            // EINVAL, as the Microsoft page for `clearerr` says.
            crt::set_errno(context.memory, context.teb, crt::EINVAL)?;
        }
        context.state.crt_streams().clear_errors(stream)
    }

    pub fn perror(context: &mut ServiceContext<'_>, message: u64) -> Outcome<()> {
        let address = context
            .memory
            .crt_errno_address(context.teb)
            .map_err(ExitReason::MemoryFault)?;
        let errno = context
            .memory
            .read_u32(address)
            .map_err(ExitReason::MemoryFault)?;
        let mut streams = context.state.crt_streams();
        let mut drive = context.state.objects.lock().expect("guest object state");
        streams.report(context.memory, &mut drive, message, errno)
    }
