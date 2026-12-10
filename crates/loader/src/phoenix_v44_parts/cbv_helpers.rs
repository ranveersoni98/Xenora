// A table offset is in *public descriptor slots*, not native metadata dwords.
// Find the exact CBV register and register space; APPEND is handled by RTS0.
// Only the authored explicit path uses register lookup; numeric records state
// the descriptor slot, which is disambiguated by `phoenix_v44_cbv_slot`.
#[cfg(test)]
fn phoenix_v44_cbv_offset(
    ranges: &[Rts0Range],
    register: u32,
    space: u32,
) -> Result<u32, GraphicsError> {
    let offsets = RootSignature::table_offsets(ranges)?;
    let mut found = None;
    for (r, base) in ranges.iter().zip(offsets) {
        if r.kind != 2 || r.space != space || r.flags & !1 != 0 {
            continue;
        }
        let Some(delta) = register.checked_sub(r.register) else {
            continue;
        };
        if delta >= r.count {
            continue;
        }
        let offset = base
            .checked_add(delta)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if found.replace(offset).is_some() {
            return Err(GraphicsError::InvalidDescriptor);
        }
    }
    found.ok_or(GraphicsError::InvalidDescriptor)
}

// Validate a descriptor slot against the CBV ranges and recover the register
// space the range declares. Both the slot and the numeric register must agree;
// a register alone is not enough because a table can expose the same register
// in more than one range.
fn phoenix_v44_cbv_slot(
    ranges: &[Rts0Range],
    offset: u32,
    register: u32,
) -> Result<u32, GraphicsError> {
    let offsets = RootSignature::table_offsets(ranges)?;
    let mut found = None;
    for (r, base) in ranges.iter().zip(offsets) {
        if r.kind != 2 || r.flags & !1 != 0 {
            continue;
        }
        let end = base
            .checked_add(r.count)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if offset < base || offset >= end {
            continue;
        }
        if r.register.checked_add(offset - base) != Some(register) {
            continue;
        }
        if found.replace(r.space).is_some() {
            return Err(GraphicsError::InvalidDescriptor);
        }
    }
    found.ok_or(GraphicsError::InvalidDescriptor)
}

fn phoenix_v44_check_binding(
    layout: &RootSignature,
    b: &PhoenixV44Binding,
) -> Result<Option<u32>, GraphicsError> {
    if b.metal == 0
        || b.metal >= 30
        || b.bytes == 0
        || b.bytes % 4 != 0
        || b.bytes > 65536
        || !matches!(b.visibility, 1 | 5)
    {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let p = layout
        .model
        .parameters
        .get(phoenix_v44_parameter(b))
        .ok_or(GraphicsError::InvalidDescriptor)?;
    if p.visibility != 0 && u32::from(p.visibility) != b.visibility {
        return Err(GraphicsError::InvalidDescriptor);
    }
    match (&p.binding, &b.source) {
        (
            Binding::Constants {
                register,
                space,
                count,
            },
            PhoenixV44Source::Constants {
                register: r,
                space: s,
                first,
                ..
            },
        ) if register == r
            && space == s
            && first
                .checked_add(b.bytes / 4)
                .is_some_and(|end| end <= *count) =>
        {
            Ok(None)
        }
        (
            Binding::Descriptor {
                kind,
                register,
                space,
                flags: 0,
            },
            PhoenixV44Source::Direct {
                kind: k,
                register: r,
                space: s,
                ..
            },
        ) if kind == k && register == r && space == s && matches!(*kind, 2 | 3) => Ok(None),
        (Binding::Table(_), PhoenixV44Source::NativeTableCbv { parameter, offset })
        | (
            Binding::Table(_),
            PhoenixV44Source::NativeTableCbvIndexed {
                parameter, offset, ..
            },
        ) => {
            phoenix_v64_validate_slot(layout, *parameter, *offset, b.visibility, false)?;
            Ok(Some(*offset))
        }
        (Binding::Table(_), PhoenixV44Source::NativeTableCbvDynamic { .. }) => {
            if !phoenix_v64_enabled() {
                return Err(GraphicsError::Unsupported(
                    "V66 dynamic descriptor requires the V64 native table path",
                ));
            }
            if b.bytes != 65536 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            Ok(None)
        }
        // SRV counterpart of the dynamic CBV arm: same native-table gate, but
        // the descriptor is resolved from the SRV heap (sampler=false) by the
        // texture plan at draw time, so there is no 64 KiB buffer extent to
        // require here. It must never be admitted as a CBV binding.
        (Binding::Table(_), PhoenixV44Source::NativeTableSrvDynamic { .. }) => {
            if !phoenix_v64_enabled() {
                return Err(GraphicsError::Unsupported(
                    "V66 dynamic descriptor requires the V64 native table path",
                ));
            }
            Ok(None)
        }
        (
            Binding::Table(ranges),
            PhoenixV44Source::TableCbv {
                register,
                space,
                offset,
                ..
            },
        )
        | (
            Binding::Table(ranges),
            PhoenixV44Source::TableCbvIndexed {
                register,
                space,
                offset,
                ..
            },
        ) => {
            if phoenix_v44_cbv_slot(ranges, *offset, *register)? != *space {
                return Err(GraphicsError::InvalidDescriptor);
            }
            Ok(Some(*offset))
        }
        _ => Err(GraphicsError::InvalidDescriptor),
    }
}

