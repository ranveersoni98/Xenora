// SPDX-License-Identifier: GPL-3.0-or-later
//! Original opt-in COM schema fixture. Not an implementation of MSXML's
//! IXMLDOMSchemaCollection or its URL/DOM-node VARIANT semantics.
use super::*;
use crate::xml_schema::SchemaError;

pub const SCHEMA_CLASS_ID: [u8; 16] = [
    0x51, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41, 0xa0, 0x58, 0x63, 0x6f, 0x6d, 0, 0, 5,
];
pub const IID_SCHEMA_FIXTURE: [u8; 16] = [
    0x52, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41, 0xa0, 0x58, 0x63, 0x6f, 0x6d, 0, 0, 5,
];
const E_FAIL: u64 = 0x8000_4005;
const MAX_BSTR_BYTES: u32 = 2 * 1024 * 1024;

// BSTR length is a byte count, not a NUL-terminated UTF-16 length. The
// original fixture accepts a null BSTR as an empty string. No ownership transfer.
pub(super) fn read_bstr(memory: &GuestMemory, pointer: u64) -> Result<Option<String>, ExitReason> {
    if pointer == 0 {
        return Ok(Some(String::new()));
    }
    let Some(prefix) = pointer.checked_sub(4) else {
        return Ok(None);
    };
    let bytes = memory.read_u32(prefix).map_err(fault)?;
    if bytes > MAX_BSTR_BYTES || bytes % 2 != 0 {
        return Ok(None);
    }
    let mut data = vec![0u8; bytes as usize];
    memory.read_bytes(pointer, &mut data).map_err(fault)?;
    let units: Vec<_> = data
        .chunks_exact(2)
        .map(|p| u16::from_le_bytes([p[0], p[1]]))
        .collect();
    Ok(String::from_utf16(&units).ok())
}

pub(super) fn schema_error(error: SchemaError) -> u64 {
    match error {
        SchemaError::Limit => E_OUTOFMEMORY as u32 as u64,
        SchemaError::Backend => E_FAIL,
        _ => E_INVALIDARG as u32 as u64,
    }
}

/// Original interface inherits IUnknown, then adds four methods:
/// AddSchema(BSTR namespace, BSTR source), ValidateXml(BSTR namespace, BSTR xml),
/// RemoveSchema(BSTR namespace), GetCount(UINT32* count). ValidateXml returns
/// S_FALSE only for a well-formed document that fails schema validation.
/// RemoveSchema returns S_FALSE when the entry was absent.
pub fn register_schema_fixture(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    if !registry.has_binding(MODULE, "QueryInterface") {
        super::register(registry, state);
    }
    if registry.has_binding(MODULE, "SchemaFixtureAdd") {
        return;
    }
    let names = [
        "SchemaFixtureAdd",
        "SchemaFixtureValidate",
        "SchemaFixtureRemove",
        "SchemaFixtureCount",
    ];
    for (slot, name) in names.into_iter().enumerate() {
        let state = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            name,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let apartment = caller_identity(&state, memory, cpu.gs_base)?;
                let mut fixture = state.com_fixture.lock().expect("COM fixture");
                if let Some(error) = fixture.caller_error(args.rcx, apartment)? {
                    return Ok(error);
                }
                let object = fixture.objects.get_mut(&args.rcx).ok_or(UNSUPPORTED)?;
                let Some(cache) = object.schema.as_mut() else {
                    return Ok(E_NOINTERFACE as u32 as u64);
                };
                if slot == 3 {
                    if args.rdx == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory
                        .write_u32(args.rdx, cache.len() as u32)
                        .map_err(fault)?;
                    return Ok(0);
                }
                let Some(ns) = read_bstr(memory, args.rdx)? else {
                    return Ok(E_INVALIDARG as u32 as u64);
                };
                if slot == 2 {
                    return Ok(u64::from(!cache.remove(&ns)));
                }
                let Some(source) = read_bstr(memory, args.r8)? else {
                    return Ok(E_INVALIDARG as u32 as u64);
                };
                let result = if slot == 0 {
                    cache.add(&ns, &source)
                } else {
                    cache.validate(&ns, &source)
                };
                Ok(match result {
                    Ok(()) => 0,
                    Err(SchemaError::InvalidDocument) if slot == 1 => 1,
                    Err(error) => schema_error(error),
                })
            },
        );
    }
    let trampolines = registry.dynamic_trampolines();
    let methods = names.map(|name| {
        trampolines.expose(
            registry
                .service_index(MODULE, name)
                .expect("schema fixture method"),
        )
    });
    let mut fixture = state.com_fixture.lock().expect("COM fixture");
    fixture.schema_methods = Some(methods);
    fixture.classes.insert(SCHEMA_CLASS_ID, Class::Schema);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::ServiceContext;
    use crate::services::{MockClock, register_standard_services};
    use crate::{CpuState, MemoryPermissions, Register};
    const TEB: u64 = 1;
    const NS: &str = "urn:authored-test";
    const XSD: &str = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:authored-test"><xs:element name="n" type="xs:int"/></xs:schema>"#;
    fn call(r: &ImportRegistry, m: &mut GuestMemory, o: u64, slot: u64, args: [u64; 4]) -> u64 {
        let table = m.read_u64(o).unwrap();
        let entry = m.read_u64(table + slot * 8).unwrap();
        assert!(r.is_service_trampoline(entry));
        let mut cpu = CpuState::new(entry, 0x1ff00);
        cpu.gs_base = TEB;
        for (reg, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        m.write_u64(0x1ff00, 0x1234).unwrap();
        r.dispatch(entry, &mut cpu, m).unwrap();
        assert_eq!(cpu.rip, 0x1234);
        cpu.get(Register::Rax)
    }
    fn bstr(m: &mut GuestMemory, base: u64, s: &str) -> u64 {
        let data: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        m.write_u32(base, data.len() as u32).unwrap();
        m.write_bytes(base + 4, &data).unwrap();
        m.write_bytes(base + 4 + data.len() as u64, &[0, 0])
            .unwrap();
        base + 4
    }
    #[test]
    fn phoenix_xl_xli_factory_schema_dispatch_and_lifetime() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10000, &SCHEMA_CLASS_ID).unwrap();
        m.write_bytes(0x10020, &IID_SCHEMA_FIXTURE).unwrap();
        m.write_bytes(0x10040, &IID_FACTORY).unwrap();
        m.write_bytes(0x10060, &IID_UNKNOWN).unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: TEB,
            memory: &mut m,
        };
        assert_eq!(
            super::super::super::com::co_initialize_ex(&mut ctx, 0, 0),
            Ok(0)
        );
        assert_eq!(
            super::super::super::com::co_create_instance(&mut ctx, 0x10000, 0, 1, 0x10020, 0x10100),
            Ok(super::super::super::com::REGDB_E_CLASSNOTREG)
        );
        register_schema_fixture(&mut registry, &state);
        assert_eq!(
            super::super::super::com::co_get_class_object(
                &mut ctx, 0x10000, 1, 0, 0x10040, 0x10100
            ),
            Ok(0)
        );
        let f = m.read_u64(0x10100).unwrap();
        assert_eq!(call(&registry, &mut m, f, 3, [f, 0, 0x10020, 0x10108]), 0);
        let o = m.read_u64(0x10108).unwrap();
        let ns = bstr(&mut m, 0x11000, NS);
        let xsd = bstr(&mut m, 0x12000, XSD);
        let good = bstr(&mut m, 0x13000, r#"<n xmlns="urn:authored-test">42</n>"#);
        let bad = bstr(&mut m, 0x14000, r#"<n xmlns="urn:authored-test">bad</n>"#);
        let invalid = bstr(&mut m, 0x15000, &XSD.replace("xs:int", "xs:unknown"));
        assert_eq!(call(&registry, &mut m, o, 3, [o, ns, xsd, 0]), 0);
        assert_eq!(call(&registry, &mut m, o, 4, [o, ns, good, 0]), 0);
        assert_eq!(call(&registry, &mut m, o, 4, [o, ns, bad, 0]), 1);
        assert_ne!(call(&registry, &mut m, o, 3, [o, ns, invalid, 0]), 0);
        assert_eq!(call(&registry, &mut m, o, 4, [o, ns, good, 0]), 0);
        assert_eq!(call(&registry, &mut m, o, 6, [o, 0x10120, 0, 0]), 0);
        assert_eq!(m.read_u32(0x10120), Ok(1));
        assert_eq!(call(&registry, &mut m, o, 0, [o, 0x10060, 0x10128, 0]), 0);
        assert_eq!(m.read_u64(0x10128), Ok(o));
        assert_eq!(call(&registry, &mut m, o, 5, [o, ns, 0, 0]), 0);
        assert_eq!(call(&registry, &mut m, o, 5, [o, ns, 0, 0]), 1);
        assert_ne!(call(&registry, &mut m, o, 4, [o, ns, good, 0]), 0);
        assert_eq!(call(&registry, &mut m, o, 2, [o, 0, 0, 0]), 1);
        assert_eq!(call(&registry, &mut m, o, 2, [o, 0, 0, 0]), 0);
        assert_eq!(call(&registry, &mut m, f, 2, [f, 0, 0, 0]), 0);
        assert!(state.com_fixture.lock().unwrap().objects.is_empty());
    }
}
