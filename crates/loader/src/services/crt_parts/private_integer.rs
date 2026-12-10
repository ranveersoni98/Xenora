fn private_integer_errno(
    memory: &mut GuestMemory,
    teb: u64,
    error: u32,
) -> Result<(), ExitReason> {
    let address = memory.private_crt_errno_address(teb)
        .map_err(ExitReason::MemoryFault)?;

    memory.write_u32(address, error)
        .map_err(ExitReason::MemoryFault)
}

pub(super) fn register_private_integer(
    registry: &mut ImportRegistry
) {
    const PRIVATE: &str =
        "api-ms-win-crt-private-l1-1-0.dll";

    for (name, signed, wide_result, wide_input) in [
        ("_o_strtol", true, false, false),
        ("_o__wcstoi64", true, true, true),
        ("_o__wcstoui64", false, true, true),
        ("_o_wcstoul", false, false, true),
        ("_o_wcstoull", false, true, true),
    ] {
        registry.register_with_status(
            PRIVATE,
            name,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                parse_integer(
                    memory,
                    args.rcx,
                    args.rdx,
                    args.r8 as u32,
                    cpu.gs_base,
                    signed,
                    wide_result,
                    if wide_input {
                        StringUnit::Wide
                    } else {
                        StringUnit::Byte
                    },
                    private_integer_errno,
                )
            },
        );
    }
}
