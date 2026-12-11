// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded IDispatch subset for an original XML schema cache class.
//! No Microsoft class registration, type library, URL loading, or DOM interface.
use super::schema_fixture::{read_bstr, schema_error};
use super::*;
use crate::xml_schema::SchemaError;

pub const SCHEMA_DISPATCH_CLASS_ID: [u8; 16] = [
    0x51, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41, 0xa0, 0x58, 0x63, 0x6f, 0x6d, 0, 0, 6,
];
pub const IID_DISPATCH: [u8; 16] = [0, 4, 2, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const UNKNOWN_NAME: u64 = 0x8002_0006;
const UNKNOWN_INTERFACE: u64 = 0x8002_0001;
const MEMBER_NOT_FOUND: u64 = 0x8002_0003;
const TYPE_MISMATCH: u64 = 0x8002_0005;
const NONAMEDARGS: u64 = 0x8002_0007;
const BAD_INDEX: u64 = 0x8002_000b;
const BAD_PARAM_COUNT: u64 = 0x8002_000e;
const POINTER: u64 = E_POINTER as u32 as u64;
const INVALID: u64 = E_INVALIDARG as u32 as u64;
const VT_BSTR: u16 = 8;
const VT_BOOL: u16 = 11;
const VT_I4: u16 = 3;

fn name(memory: &GuestMemory, address: u64) -> Result<Option<i32>, ExitReason> {
    if address == 0 {
        return Ok(None);
    }
    let mut units = Vec::new();
    for i in 0..128u64 {
        let Some(at) = address.checked_add(i * 2) else {
            return Ok(None);
        };
        let mut bytes = [0; 2];
        memory.read_bytes(at, &mut bytes).map_err(fault)?;
        let unit = u16::from_le_bytes(bytes);
        if unit == 0 {
            return Ok(String::from_utf16(&units).ok().and_then(|s| {
                match s.to_ascii_lowercase().as_str() {
                    "addschema" => Some(1),
                    "validatexml" => Some(2),
                    "removeschema" => Some(3),
                    "count" => Some(4),
                    _ => None,
                }
            }));
        }
        units.push(unit);
    }
    Ok(None)
}

fn borrowed_string(
    memory: &GuestMemory,
    base: u64,
    index: u32,
) -> Result<Option<String>, ExitReason> {
    let Some(at) = base.checked_add(u64::from(index) * 24) else {
        return Ok(None);
    };
    let mut v = [0u8; 24];
    memory.read_bytes(at, &mut v).map_err(fault)?;
    if u16::from_le_bytes([v[0], v[1]]) != VT_BSTR {
        return Ok(None);
    }
    read_bstr(memory, u64::from_le_bytes(v[8..16].try_into().unwrap()))
}
fn scalar(vt: u16, bits: u32) -> [u8; 24] {
    let mut v = [0; 24];
    v[..2].copy_from_slice(&vt.to_le_bytes());
    v[8..12].copy_from_slice(&bits.to_le_bytes());
    v
}

/// Original class; explicitly enabled in an authored session only.
pub fn register_schema_dispatch_fixture(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    super::register_schema_fixture(registry, state);
    if registry.has_binding(MODULE, "SchemaDispatchInvoke") {
        return;
    }
    let names = [
        "SchemaDispatchTypeInfoCount",
        "SchemaDispatchTypeInfo",
        "SchemaDispatchNames",
        "SchemaDispatchInvoke",
    ];
    for (slot, symbol) in names.into_iter().enumerate() {
        let state = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let apartment = caller_identity(&state, memory, cpu.gs_base)?;
                let mut fixture = state.com_fixture.lock().expect("COM fixture");
                if let Some(error) = fixture.caller_error(args.rcx, apartment)? {
                    return Ok(error);
                }
                let object = fixture.objects.get_mut(&args.rcx).ok_or(UNSUPPORTED)?;
                if object.class != Class::SchemaDispatch {
                    return Ok(E_NOINTERFACE as u32 as u64);
                }
                let Some(cache) = object.schema.as_mut() else {
                    return Ok(E_NOINTERFACE as u32 as u64);
                };
                if slot == 0 {
                    if args.rdx == 0 {
                        return Ok(POINTER);
                    }
                    memory.write_u32(args.rdx, 0).map_err(fault)?;
                    return Ok(0);
                }
                if slot == 1 {
                    if args.r9 == 0 {
                        return Ok(POINTER);
                    }
                    memory.write_u64(args.r9, 0).map_err(fault)?;
                    return Ok(BAD_INDEX);
                }
                if slot == 2 {
                    let output = args.get(5, memory).map_err(fault)?;
                    if output == 0 || args.rdx == 0 || args.r8 == 0 {
                        return Ok(POINTER);
                    }
                    if args.r9 as u32 != 1 {
                        return Ok(BAD_PARAM_COUNT);
                    }
                    memory.check_write(output, 4).map_err(fault)?;
                    memory.write_u32(output, u32::MAX).map_err(fault)?;
                    if read_guid(memory, args.rdx)? != [0; 16] {
                        return Ok(UNKNOWN_INTERFACE);
                    }
                    let ptr = memory.read_u64(args.r8).map_err(fault)?;
                    let Some(id) = name(memory, ptr)? else {
                        return Ok(UNKNOWN_NAME);
                    };
                    memory.write_u32(output, id as u32).map_err(fault)?;
                    return Ok(0);
                }
                if args.r8 == 0 {
                    return Ok(POINTER);
                }
                if read_guid(memory, args.r8)? != [0; 16] {
                    return Ok(UNKNOWN_INTERFACE);
                }
                let flags = args.get(4, memory).map_err(fault)? as u16;
                let params = args.get(5, memory).map_err(fault)?;
                let result = args.get(6, memory).map_err(fault)?;
                let arg_error = args.get(8, memory).map_err(fault)?;
                let id = args.rdx as i32;
                let expected = match (id, flags) {
                    (1 | 2, 1) => 2,
                    (3, 1) => 1,
                    (4, 2 | 1) => 0,
                    _ => return Ok(MEMBER_NOT_FOUND),
                };
                if params == 0 {
                    return Ok(POINTER);
                }
                let mut dp = [0; 24];
                memory.read_bytes(params, &mut dp).map_err(fault)?;
                let base = u64::from_le_bytes(dp[..8].try_into().unwrap());
                let count = u32::from_le_bytes(dp[16..20].try_into().unwrap());
                let named = u32::from_le_bytes(dp[20..24].try_into().unwrap());
                if named != 0 {
                    return Ok(NONAMEDARGS);
                }
                if count != expected {
                    return Ok(BAD_PARAM_COUNT);
                }
                if count != 0 && base == 0 {
                    return Ok(POINTER);
                }
                if result != 0 {
                    memory.check_write(result, 24).map_err(fault)?;
                }
                if arg_error != 0 {
                    memory.check_write(arg_error, 4).map_err(fault)?;
                }
                // Automation stores positional arguments in reverse order.
                let mut strings = Vec::new();
                for index in (0..count).rev() {
                    let Some(value) = borrowed_string(memory, base, index)? else {
                        if arg_error != 0 {
                            memory.write_u32(arg_error, index).map_err(fault)?;
                        }
                        return Ok(TYPE_MISMATCH);
                    };
                    strings.push(value);
                }
                let value = match id {
                    1 => match cache.add(&strings[0], &strings[1]) {
                        Ok(()) => [0; 24],
                        Err(e) => return Ok(schema_error(e)),
                    },
                    2 => match cache.validate(&strings[0], &strings[1]) {
                        Ok(()) => scalar(VT_BOOL, 0xffff),
                        Err(SchemaError::InvalidDocument) => scalar(VT_BOOL, 0),
                        Err(e) => return Ok(schema_error(e)),
                    },
                    3 => scalar(VT_BOOL, if cache.remove(&strings[0]) { 0xffff } else { 0 }),
                    4 => scalar(VT_I4, cache.len() as u32),
                    _ => return Ok(INVALID),
                };
                // These outputs are scalars or VT_EMPTY, never owned allocations.
                // Invoke's output is caller-provided uninitialized VARIANT storage.
                if result != 0 {
                    memory.write_bytes(result, &value).map_err(fault)?;
                }
                Ok(0)
            },
        );
    }
    let trampolines = registry.dynamic_trampolines();
    let methods = names.map(|n| {
        trampolines.expose(
            registry
                .service_index(MODULE, n)
                .expect("schema dispatch method"),
        )
    });
    let mut fixture = state.com_fixture.lock().expect("COM fixture");
    fixture.schema_dispatch_methods = Some(methods);
    fixture
        .classes
        .insert(SCHEMA_DISPATCH_CLASS_ID, Class::SchemaDispatch);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::ServiceContext;
    use crate::services::{MockClock, register_standard_services};
    use crate::{CpuState, MemoryPermissions, Register};
    fn call(r: &ImportRegistry, m: &mut GuestMemory, o: u64, slot: u64, args: [u64; 9]) -> u64 {
        let entry = m.read_u64(m.read_u64(o).unwrap() + 8 * slot).unwrap();
        assert!(r.is_service_trampoline(entry));
        let sp = 0x1ff00;
        let mut cpu = CpuState::new(entry, sp);
        cpu.gs_base = 1;
        for (reg, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        for (i, value) in args[4..].iter().enumerate() {
            m.write_u64(sp + 40 + i as u64 * 8, *value).unwrap();
        }
        m.write_u64(sp, 0x1234).unwrap();
        r.dispatch(entry, &mut cpu, m).unwrap();
        assert_eq!(cpu.rip, 0x1234);
        cpu.get(Register::Rax)
    }
    fn bstr(m: &mut GuestMemory, base: u64, s: &str) -> u64 {
        let bytes: Vec<_> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        m.write_u32(base, bytes.len() as u32).unwrap();
        m.write_bytes(base + 4, &bytes).unwrap();
        m.write_bytes(base + 4 + bytes.len() as u64, &[0, 0])
            .unwrap();
        base + 4
    }
    fn variant(m: &mut GuestMemory, at: u64, p: u64) {
        let mut v = [0; 24];
        v[0] = 8;
        v[8..16].copy_from_slice(&p.to_le_bytes());
        m.write_bytes(at, &v).unwrap();
    }
    #[test]
    fn phoenix_xlii_xliii_dispatch_schema_roundtrip() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut r = ImportRegistry::new();
        register_standard_services(&mut r, Arc::clone(&state));
        register_schema_dispatch_fixture(&mut r, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10000, &SCHEMA_DISPATCH_CLASS_ID).unwrap();
        m.write_bytes(0x10020, &IID_DISPATCH).unwrap();
        m.write_bytes(0x10040, &[0; 16]).unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut m,
        };
        assert_eq!(
            super::super::super::com::co_initialize_ex(&mut ctx, 0, 0),
            Ok(0)
        );
        assert_eq!(
            super::super::super::com::co_create_instance(&mut ctx, 0x10000, 0, 1, 0x10020, 0x10100),
            Ok(0)
        );
        let o = m.read_u64(0x10100).unwrap();
        let ns = bstr(&mut m, 0x11000, "urn:authored-dispatch");
        let xsd = bstr(
            &mut m,
            0x12000,
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:authored-dispatch"><xs:element name="n" type="xs:int"/></xs:schema>"#,
        );
        let good = bstr(&mut m, 0x13000, r#"<n xmlns="urn:authored-dispatch">2</n>"#);
        let bad = bstr(
            &mut m,
            0x14000,
            r#"<n xmlns="urn:authored-dispatch">bad</n>"#,
        );
        let label = bstr(&mut m, 0x15000, "aDdScHeMa");
        m.write_u64(0x10200, label).unwrap();
        assert_eq!(
            call(
                &r,
                &mut m,
                o,
                5,
                [o, 0x10040, 0x10200, 1, 0, 0x10208, 0, 0, 0]
            ),
            0
        );
        assert_eq!(m.read_u32(0x10208), Ok(1));
        m.write_u64(0x10300, 0x10400).unwrap();
        m.write_u32(0x10310, 2).unwrap();
        variant(&mut m, 0x10400, xsd);
        variant(&mut m, 0x10418, ns);
        let invoke = |id, flags| [o, id, 0x10040, 0, flags, 0x10300, 0x10500, 0, 0x10600];
        assert_eq!(call(&r, &mut m, o, 6, invoke(1, 1)), 0);
        variant(&mut m, 0x10400, good);
        assert_eq!(call(&r, &mut m, o, 6, invoke(2, 1)), 0);
        assert_eq!(m.read_u32(0x10508), Ok(0xffff));
        variant(&mut m, 0x10400, bad);
        assert_eq!(call(&r, &mut m, o, 6, invoke(2, 1)), 0);
        assert_eq!(m.read_u32(0x10508), Ok(0));
        m.write_u32(0x10400, 3).unwrap();
        assert_eq!(call(&r, &mut m, o, 6, invoke(2, 1)), TYPE_MISMATCH);
        assert_eq!(m.read_u32(0x10600), Ok(0));
        m.write_u32(0x10310, 0).unwrap();
        assert_eq!(call(&r, &mut m, o, 6, invoke(4, 2)), 0);
        assert_eq!(m.read_u32(0x10508), Ok(1));
        m.write_u32(0x10310, 1).unwrap();
        variant(&mut m, 0x10400, ns);
        assert_eq!(call(&r, &mut m, o, 6, invoke(3, 1)), 0);
        assert_eq!(m.read_u32(0x10508), Ok(0xffff));
        assert_eq!(call(&r, &mut m, o, 2, [o, 0, 0, 0, 0, 0, 0, 0, 0]), 0);
        assert!(state.com_fixture.lock().unwrap().objects.is_empty());
    }
}
