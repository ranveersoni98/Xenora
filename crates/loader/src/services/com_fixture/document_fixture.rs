// SPDX-License-Identifier: GPL-3.0-or-later
//! Original in-memory XML document fixture. No Microsoft class aliases.
use super::schema_fixture::{read_bstr, schema_error};
use super::*;
use crate::xml_schema::{SchemaError, XmlDocument};

pub const DOCUMENT_CLASS_ID: [u8; 16] = [
    0x51, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41, 0xa0, 0x58, 0x63, 0x6f, 0x6d, 0, 0, 7,
];
pub const IID_DOCUMENT_FIXTURE: [u8; 16] = [
    0x52, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41, 0xa0, 0x58, 0x63, 0x6f, 0x6d, 0, 0, 7,
];
const INVALID: u64 = E_INVALIDARG as u32 as u64;
const POINTER: u64 = E_POINTER as u32 as u64;

/// Inherits IUnknown, followed by LoadXml(BSTR), ValidateWithCache(cache,
/// BSTR namespace), GetElementCount(UINT32*), Clear(). A cache is borrowed
/// for a single call, not retained; both objects must belong to the caller.
pub fn register_document_fixture(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    super::register_schema_dispatch_fixture(registry, state);
    if registry.has_binding(MODULE, "DocumentFixtureLoad") {
        return;
    }
    let names = [
        "DocumentFixtureLoad",
        "DocumentFixtureValidate",
        "DocumentFixtureCount",
        "DocumentFixtureClear",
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
                if let Some(hr) = fixture.caller_error(args.rcx, apartment)? {
                    return Ok(hr);
                }
                let obj = fixture.objects.get(&args.rcx).ok_or(UNSUPPORTED)?;
                if obj.class != Class::Document || obj.kind != Kind::Object {
                    return Ok(E_NOINTERFACE as u32 as u64);
                }
                match slot {
                    0 => {
                        let Some(source) = read_bstr(memory, args.rdx)? else {
                            return Ok(INVALID);
                        };
                        let doc = match XmlDocument::parse(&source) {
                            Ok(doc) => doc,
                            Err(e) => return Ok(schema_error(e)),
                        };
                        // Parse completely before publishing a replacement.
                        fixture
                            .objects
                            .get_mut(&args.rcx)
                            .ok_or(UNSUPPORTED)?
                            .document = Some(doc);
                        Ok(0)
                    }
                    1 => {
                        if args.rdx == 0 {
                            return Ok(POINTER);
                        }
                        let Some(cache_object) = fixture.objects.get(&args.rdx) else {
                            return Ok(INVALID);
                        };
                        if Some(cache_object.apartment) != apartment {
                            return Ok(RPC_E_WRONG_THREAD);
                        }
                        let Some(cache) = cache_object.schema.as_ref() else {
                            return Ok(E_NOINTERFACE as u32 as u64);
                        };
                        let Some(doc) = obj.document.as_ref() else {
                            return Ok(INVALID);
                        };
                        let Some(ns) = read_bstr(memory, args.r8)? else {
                            return Ok(INVALID);
                        };
                        Ok(match cache.validate(&ns, doc.source()) {
                            Ok(()) => 0,
                            Err(SchemaError::InvalidDocument) => 1,
                            Err(e) => schema_error(e),
                        })
                    }
                    2 => {
                        if args.rdx == 0 {
                            return Ok(POINTER);
                        }
                        let count = obj.document.as_ref().map_or(0, |d| d.elements().len());
                        memory.write_u32(args.rdx, count as u32).map_err(fault)?;
                        Ok(0)
                    }
                    3 => {
                        fixture
                            .objects
                            .get_mut(&args.rcx)
                            .ok_or(UNSUPPORTED)?
                            .document = None;
                        Ok(0)
                    }
                    _ => unreachable!(),
                }
            },
        );
    }
    let trampolines = registry.dynamic_trampolines();
    let methods = names.map(|name| {
        trampolines.expose(
            registry
                .service_index(MODULE, name)
                .expect("document fixture method"),
        )
    });
    let mut fixture = state.com_fixture.lock().expect("COM fixture");
    fixture.document_methods = Some(methods);
    fixture.classes.insert(DOCUMENT_CLASS_ID, Class::Document);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::ServiceContext;
    use crate::services::{MockClock, register_standard_services};
    use crate::{CpuState, MemoryPermissions, Register};
    fn call(r: &ImportRegistry, m: &mut GuestMemory, o: u64, slot: u64, args: [u64; 4]) -> u64 {
        let entry = m.read_u64(m.read_u64(o).unwrap() + slot * 8).unwrap();
        assert!(r.is_service_trampoline(entry));
        let mut cpu = CpuState::new(entry, 0x1ff00);
        cpu.gs_base = 1;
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
    fn bstr(m: &mut GuestMemory, at: u64, s: &str) -> u64 {
        let data: Vec<_> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        m.write_u32(at, data.len() as u32).unwrap();
        m.write_bytes(at + 4, &data).unwrap();
        m.write_bytes(at + 4 + data.len() as u64, &[0, 0]).unwrap();
        at + 4
    }
    #[test]
    fn phoenix_xliv_xlv_document_schema_roundtrip() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut r = ImportRegistry::new();
        register_standard_services(&mut r, Arc::clone(&state));
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10000, &DOCUMENT_CLASS_ID).unwrap();
        m.write_bytes(0x10020, &IID_DOCUMENT_FIXTURE).unwrap();
        m.write_bytes(0x10040, &SCHEMA_CLASS_ID).unwrap();
        m.write_bytes(0x10060, &IID_SCHEMA_FIXTURE).unwrap();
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
            Ok(super::super::super::com::REGDB_E_CLASSNOTREG)
        );
        register_document_fixture(&mut r, &state);
        assert_eq!(
            super::super::super::com::co_create_instance(&mut ctx, 0x10000, 0, 1, 0x10020, 0x10100),
            Ok(0)
        );
        assert_eq!(
            super::super::super::com::co_create_instance(&mut ctx, 0x10040, 0, 1, 0x10060, 0x10108),
            Ok(0)
        );
        let d = m.read_u64(0x10100).unwrap();
        let c = m.read_u64(0x10108).unwrap();
        let ns = bstr(&mut m, 0x11000, "urn:document-fixture");
        let xsd = bstr(
            &mut m,
            0x12000,
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:document-fixture"><xs:element name="n" type="xs:int"/></xs:schema>"#,
        );
        let good = bstr(&mut m, 0x13000, r#"<n xmlns="urn:document-fixture">42</n>"#);
        let bad = bstr(
            &mut m,
            0x14000,
            r#"<n xmlns="urn:document-fixture">bad</n>"#,
        );
        let malformed = bstr(&mut m, 0x15000, "<n>");
        assert_eq!(call(&r, &mut m, c, 3, [c, ns, xsd, 0]), 0);
        assert_eq!(call(&r, &mut m, d, 3, [d, good, 0, 0]), 0);
        assert_eq!(call(&r, &mut m, d, 4, [d, c, ns, 0]), 0);
        assert_ne!(call(&r, &mut m, d, 3, [d, malformed, 0, 0]), 0);
        assert_eq!(call(&r, &mut m, d, 4, [d, c, ns, 0]), 0);
        assert_eq!(call(&r, &mut m, d, 3, [d, bad, 0, 0]), 0);
        assert_eq!(call(&r, &mut m, d, 4, [d, c, ns, 0]), 1);
        assert_eq!(call(&r, &mut m, d, 5, [d, 0x10120, 0, 0]), 0);
        assert_eq!(m.read_u32(0x10120), Ok(1));
        assert_eq!(call(&r, &mut m, d, 6, [d, 0, 0, 0]), 0);
        assert_eq!(call(&r, &mut m, d, 5, [d, 0x10120, 0, 0]), 0);
        assert_eq!(m.read_u32(0x10120), Ok(0));
        assert_ne!(call(&r, &mut m, d, 4, [d, c, ns, 0]), 0);
        assert_eq!(call(&r, &mut m, c, 2, [c, 0, 0, 0]), 0);
        assert_ne!(call(&r, &mut m, d, 4, [d, c, ns, 0]), 0);
        assert_eq!(call(&r, &mut m, d, 2, [d, 0, 0, 0]), 0);
        assert!(state.com_fixture.lock().unwrap().objects.is_empty());
    }
}
