// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental public MSXML 6 subset for original authored programs.
//! Public ABI only. Unsupported operations fail, not fabricate results.
use super::schema_fixture::{read_bstr, schema_error};
use super::*;
use crate::xml_schema::{SchemaCache, XmlDocument};

const SCHEMA: [u8; 16] = [
    7, 0x6a, 0xd9, 0x88, 0x92, 0xf1, 0xd4, 0x11, 0xa6, 0x5f, 0, 0x40, 0x96, 0x32, 0x51, 0xe5,
];
const DOCUMENT: [u8; 16] = [
    5, 0x6a, 0xd9, 0x88, 0x92, 0xf1, 0xd4, 0x11, 0xa6, 0x5f, 0, 0x40, 0x96, 0x32, 0x51, 0xe5,
];
const SCHEMA_IID: [u8; 16] = [
    0xc8, 0x84, 0x39, 0x37, 0x45, 0xb8, 0x9b, 0x44, 0x91, 0xe7, 0x45, 0xac, 0x83, 3, 0x6a, 0xde,
];
const NODE_IID: [u8; 16] = [
    0x80, 0xbf, 0x33, 0x29, 0x36, 0x7b, 0xd2, 0x11, 0xb2, 0x0e, 0, 0xc0, 0x4f, 0x98, 0x3e, 0x60,
];
const DOC_IID: [u8; 16] = [
    0x81, 0xbf, 0x33, 0x29, 0x36, 0x7b, 0xd2, 0x11, 0xb2, 0x0e, 0, 0xc0, 0x4f, 0x98, 0x3e, 0x60,
];
const DOC2_IID: [u8; 16] = [
    0x95, 0xbf, 0x33, 0x29, 0x36, 0x7b, 0xd2, 0x11, 0xb2, 0x0e, 0, 0xc0, 0x4f, 0x98, 0x3e, 0x60,
];
const DOC3_IID: [u8; 16] = [
    0x96, 0xbf, 0x33, 0x29, 0x36, 0x7b, 0xd2, 0x11, 0xb2, 0x0e, 0, 0xc0, 0x4f, 0x98, 0x3e, 0x60,
];
const DISPATCH_IID: [u8; 16] = [0, 4, 2, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const POINTER: u64 = E_POINTER as u32 as u64;
const INVALID: u64 = E_INVALIDARG as u32 as u64;
const NOTIMPL: u64 = E_NOTIMPL as u32 as u64;
const NOINTERFACE: u64 = E_NOINTERFACE as u32 as u64;
const OUTOFMEMORY: u64 = E_OUTOFMEMORY as u32 as u64;
const TYPEMISMATCH: u64 = 0x80020005;
const BADINDEX: u64 = 0x8002000b;
const TRUE: u16 = 0xffff;

pub(super) struct DocumentOptions {
    pub(super) cache: Option<u64>,
    validate: bool,
    attempted: bool,
    lx_tree: Option<Arc<LxTree>>,
    resolve_externals: bool,
}
impl Default for DocumentOptions {
    fn default() -> Self {
        Self {
            cache: None,
            validate: true,
            attempted: false,
            lx_tree: None,
            resolve_externals: false,
        }
    }
}

pub(super) fn supports_public(class: Class, iid: &[u8; 16]) -> bool {
    match class {
        Class::PublicSchema => matches!(*iid, SCHEMA_IID | DISPATCH_IID),
        Class::PublicDocument => matches!(
            *iid,
            NODE_IID | DOC_IID | DOC2_IID | DOC3_IID | DISPATCH_IID
        ),
        _ => supports_lx(class, iid),
    }
}

// VARIANT is 24 bytes on Win64. A by-value argument is passed indirectly.
fn variant(memory: &GuestMemory, at: u64) -> Result<(u16, u64), ExitReason> {
    let mut bytes = [0u8; 24];
    memory.read_bytes(at, &mut bytes).map_err(fault)?;
    Ok((
        u16::from_le_bytes([bytes[0], bytes[1]]),
        u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
    ))
}
fn put32(memory: &mut GuestMemory, at: u64, val: u32) -> Result<u64, ExitReason> {
    if at == 0 {
        return Ok(POINTER);
    }
    memory.write_u32(at, val).map_err(fault)?;
    Ok(0)
}
fn put_bool(memory: &mut GuestMemory, at: u64, val: bool) -> Result<u64, ExitReason> {
    if at == 0 {
        return Ok(POINTER);
    }
    memory
        .write_bytes(at, &(if val { TRUE } else { 0 }).to_le_bytes())
        .map_err(fault)?;
    Ok(0)
}
fn put_string(
    state: &ServicesState,
    memory: &mut GuestMemory,
    at: u64,
    s: &str,
) -> Result<u64, ExitReason> {
    if at == 0 {
        return Ok(POINTER);
    }
    memory.check_write(at, 8).map_err(fault)?;
    let p = super::super::oleauto::alloc_bstr_units(
        state,
        memory,
        &s.encode_utf16().collect::<Vec<_>>(),
    )?;
    if p == 0 {
        memory.write_u64(at, 0).map_err(fault)?;
        return Ok(OUTOFMEMORY);
    }
    if let Err(e) = memory.write_u64(at, p) {
        let _ = super::super::oleauto::free_bstr(state, memory, p)?;
        return Err(fault(e));
    }
    Ok(0)
}
fn normalize_namespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

// Preserve the existing fixture lifetime semantics: a document owns one
// reference to its attached cache. During apartment retirement either object
// may already have been removed, so cleanup is deliberately order independent.
pub(super) fn drop_cache_ref(
    fixture: &mut Fixture,
    memory: &mut GuestMemory,
    cache: u64,
) -> Result<(), ExitReason> {
    let Some(obj) = fixture.objects.get_mut(&cache) else {
        return Ok(());
    };
    if obj.class != Class::PublicSchema || obj.kind != Kind::Object {
        return Err(UNSUPPORTED);
    }
    let next = obj.references.checked_sub(1).ok_or(UNSUPPORTED)?;
    if next == 0 {
        fixture.destroy(memory, cache)
    } else {
        obj.references = next;
        Ok(())
    }
}
fn attach(
    fixture: &mut Fixture,
    memory: &mut GuestMemory,
    doc: u64,
    apartment: ApartmentIdentity,
    cache: Option<u64>,
) -> Result<u64, ExitReason> {
    let prev = fixture
        .objects
        .get(&doc)
        .and_then(|o| o.public_document.as_ref())
        .ok_or(UNSUPPORTED)?
        .cache;
    if prev == cache {
        return Ok(0);
    }
    if let Some(p) = cache {
        let Some(obj) = fixture.objects.get_mut(&p) else {
            return Ok(NOINTERFACE);
        };
        if obj.class != Class::PublicSchema || obj.kind != Kind::Object {
            return Ok(NOINTERFACE);
        }
        if obj.apartment != apartment {
            return Ok(RPC_E_WRONG_THREAD);
        }
        obj.references = obj.references.checked_add(1).ok_or(UNSUPPORTED)?;
    }
    fixture
        .objects
        .get_mut(&doc)
        .ok_or(UNSUPPORTED)?
        .public_document
        .as_mut()
        .ok_or(UNSUPPORTED)?
        .cache = cache;
    if let Some(p) = prev {
        drop_cache_ref(fixture, memory, p)?;
    }
    Ok(0)
}
fn check_document(fixture: &Fixture, cache: Option<u64>, doc: &XmlDocument) -> bool {
    let Some(cache) = cache else {
        return true;
    };
    let Some(schemas) = fixture.objects.get(&cache).and_then(|o| o.schema.as_ref()) else {
        return false;
    };
    let Some(root) = doc.elements().first() else {
        return false;
    };
    schemas.validate(&root.namespace, doc.source()).is_ok()
}

// The complete inherited vtable *shape* is supplied, but a bounded subset
// of methods has semantics. All remaining slots return E_NOTIMPL.
// Slot numbers are from the public MSXML 6 IDL, not a private binary.
fn invoke_schema(
    fixture: &mut Fixture,
    state: &ServicesState,
    memory: &mut GuestMemory,
    slot: usize,
    args: &crate::imports::Win64Args,
    apartment: ApartmentIdentity,
) -> Result<u64, ExitReason> {
    match slot {
        3 => put32(memory, args.rdx, 0), // no type library exposed
        4 => {
            if args.r9 == 0 {
                return Ok(POINTER);
            }
            memory.write_u64(args.r9, 0).map_err(fault)?;
            Ok(BADINDEX)
        }
        7 => {
            let Some(ns) = read_bstr(memory, args.rdx)? else {
                return Ok(INVALID);
            };
            let ns = normalize_namespace(&ns);
            if args.r8 == 0 {
                return Ok(POINTER);
            }
            let (vt, ptr) = variant(memory, args.r8)?;
            // BSTR denotes a URL in this API, not inline XML. URL loading
            // is intentionally unsupported (no host or network file access).
            if vt == 8 {
                return Ok(NOTIMPL);
            }
            if vt != 9 && vt != 13 {
                return Ok(TYPEMISMATCH);
            }
            let Some(doc) = fixture.objects.get(&ptr) else {
                return Ok(NOINTERFACE);
            };
            if doc.class != Class::PublicDocument || doc.kind != Kind::Object {
                return Ok(NOINTERFACE);
            }
            if doc.apartment != apartment {
                return Ok(RPC_E_WRONG_THREAD);
            }
            let Some(source) = doc.document.as_ref().map(|d| d.source().to_owned()) else {
                return Ok(INVALID);
            };
            let cache = fixture
                .objects
                .get_mut(&args.rcx)
                .ok_or(UNSUPPORTED)?
                .schema
                .as_mut()
                .ok_or(UNSUPPORTED)?;
            // MSXML6 merges same-namespace schemas; the backend cannot merge.
            // Refuse overlaps rather than silently replacing declarations.
            if cache.get(&ns).is_some() {
                return Ok(NOTIMPL);
            }
            Ok(match cache.add(&ns, &source) {
                Ok(()) => 0,
                Err(e) => schema_error(e),
            })
        }
        8 => {
            if args.r8 == 0 {
                return Ok(POINTER);
            }
            memory.write_u64(args.r8, 0).map_err(fault)?;
            Ok(NOTIMPL)
        } // deprecated in 6.0
        9 => Ok(NOTIMPL), // deprecated in 6.0
        10 => {
            let n = fixture
                .objects
                .get(&args.rcx)
                .and_then(|o| o.schema.as_ref())
                .ok_or(UNSUPPORTED)?
                .len();
            put32(memory, args.rdx, n as u32)
        }
        11 => {
            if args.r8 == 0 {
                return Ok(POINTER);
            }
            let index = args.rdx as u32 as i32;
            let cache = fixture
                .objects
                .get(&args.rcx)
                .and_then(|o| o.schema.as_ref())
                .ok_or(UNSUPPORTED)?;
            let ns = if index < 0 {
                None
            } else {
                cache.namespaces().nth(index as usize)
            };
            match ns {
                Some(ns) => put_string(state, memory, args.r8, ns),
                None => {
                    memory.write_u64(args.r8, 0).map_err(fault)?;
                    Ok(INVALID)
                }
            }
        }
        12 => {
            let Some(other) = fixture.objects.get(&args.rdx) else {
                return Ok(NOINTERFACE);
            };
            if other.class != Class::PublicSchema || other.kind != Kind::Object {
                return Ok(NOINTERFACE);
            }
            if other.apartment != apartment {
                return Ok(RPC_E_WRONG_THREAD);
            }
            let other = other.schema.as_ref().ok_or(UNSUPPORTED)?;
            let current = fixture
                .objects
                .get(&args.rcx)
                .and_then(|o| o.schema.as_ref())
                .ok_or(UNSUPPORTED)?;
            let mut merged = SchemaCache::default();
            for cache in [current, other] {
                for ns in cache.namespaces() {
                    if merged.get(ns).is_some() {
                        return Ok(NOTIMPL);
                    }
                    if let Err(e) = merged.add(ns, cache.get(ns).ok_or(UNSUPPORTED)?) {
                        return Ok(schema_error(e));
                    }
                }
            }
            fixture
                .objects
                .get_mut(&args.rcx)
                .ok_or(UNSUPPORTED)?
                .schema = Some(merged);
            Ok(0)
        }
        13 => {
            if args.rdx == 0 {
                return Ok(POINTER);
            }
            memory.write_u64(args.rdx, 0).map_err(fault)?;
            Ok(NOTIMPL)
        }
        _ => Ok(NOTIMPL),
    }
}

// Decode only Unicode encodings, refusing contradictory declarations. A
// byte-order signature is consumed before the existing XML normalization.
fn decode_lix_xml(bytes: &[u8]) -> Option<String> {
    if bytes.len() > 2 * 1024 * 1024 {
        return None;
    }
    let (raw, order) = if let Some(b) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        (b, 0)
    } else if let Some(b) = bytes.strip_prefix(&[0xff, 0xfe]) {
        (b, 1)
    } else if let Some(b) = bytes.strip_prefix(&[0xfe, 0xff]) {
        (b, 2)
    } else if bytes.starts_with(&[b'<', 0]) {
        (bytes, 1)
    } else if bytes.starts_with(&[0, b'<']) {
        (bytes, 2)
    } else {
        (bytes, 0)
    };
    let xml = if order == 0 {
        std::str::from_utf8(raw).ok()?.to_owned()
    } else {
        if raw.len() % 2 != 0 {
            return None;
        }
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|b| {
                if order == 1 {
                    u16::from_le_bytes([b[0], b[1]])
                } else {
                    u16::from_be_bytes([b[0], b[1]])
                }
            })
            .collect();
        String::from_utf16(&units).ok()?
    };
    if xml.contains('\0') {
        return None;
    }
    if let Some(declaration) = xml
        .strip_prefix("<?xml")
        .filter(|s| s.starts_with(|c: char| c.is_ascii_whitespace()))
    {
        let declaration = declaration.split_once("?>")?.0;
        if let Some((_, rest)) = declaration.split_once("encoding") {
            let value = rest.trim_start().strip_prefix('=')?.trim_start();
            let quote = value.chars().next()?;
            if !matches!(quote, '\'' | '"') {
                return None;
            }
            let encoding = value[1..].split_once(quote)?.0.to_ascii_lowercase();
            if !match order {
                0 => encoding == "utf-8" || (encoding == "us-ascii" && xml.is_ascii()),
                1 => matches!(encoding.as_str(), "utf-16" | "utf-16le"),
                2 => matches!(encoding.as_str(), "utf-16" | "utf-16be"),
                _ => false,
            } {
                return None;
            }
        }
    }
    Some(xml)
}

fn invoke_document(
    fixture: &mut Fixture,
    state: &ServicesState,
    memory: &mut GuestMemory,
    slot: usize,
    args: &crate::imports::Win64Args,
    apartment: ApartmentIdentity,
) -> Result<u64, ExitReason> {
    let obj = fixture.objects.get(&args.rcx).ok_or(UNSUPPORTED)?;
    let opts = obj.public_document.as_ref().ok_or(UNSUPPORTED)?;
    match slot {
        3 => put32(memory, args.rdx, 0),
        4 => {
            if args.r9 == 0 {
                return Ok(POINTER);
            }
            memory.write_u64(args.r9, 0).map_err(fault)?;
            Ok(BADINDEX)
        }
        7 => put_string(state, memory, args.rdx, "#document"),
        8 | 11 | 12 | 13 | 14 | 15 | 16 | 17 | 23 | 26 | 39 | 40 | 41 | 46 => {
            lx_document(fixture, state, memory, slot, args, apartment)
        }
        10 => put32(memory, args.rdx, 9), // NODE_DOCUMENT
        22 | 38 => put_bool(memory, args.rdx, obj.document.is_some()),
        25 => put_string(state, memory, args.rdx, "document"),
        34 => put_string(
            state,
            memory,
            args.rdx,
            obj.document.as_ref().map_or("", |d| d.source()),
        ),
        58 => {
            if args.r8 == 0 {
                return Ok(POINTER);
            }
            memory.check_write(args.r8, 2).map_err(fault)?;
            if args.rdx == 0 {
                put_bool(memory, args.r8, false)?;
                return Ok(POINTER);
            }
            let (vt, ptr) = variant(memory, args.rdx)?;
            // VT_UNKNOWN/VT_DISPATCH containing a registered stream only.
            // Other public load sources remain explicitly unsupported.
            if !matches!(vt, 9 | 13) {
                put_bool(memory, args.r8, false)?;
                return Ok(if vt == 8 || vt == 0x2011 {
                    NOTIMPL
                } else {
                    TYPEMISMATCH
                });
            }
            if ptr == 0 {
                put_bool(memory, args.r8, false)?;
                return Ok(INVALID);
            }
            let bytes = match super::super::com_ext::read_xml_stream_lix(state, memory, ptr) {
                Ok(data) => data,
                Err(hr) => {
                    put_bool(memory, args.r8, false)?;
                    return Ok(hr);
                }
            };
            let parsed = match decode_lix_xml(&bytes) {
                Some(xml) => match crate::xml_schema::public_xml_source(&xml)
                    .and_then(|source| XmlDocument::parse(&source))
                {
                    Ok(doc) if !opts.validate || check_document(fixture, opts.cache, &doc) => {
                        Some(doc)
                    }
                    Ok(_) => {
                        if std::env::var_os("XENORA_MSXML_TRACE").is_some() {
                            eprintln!(
                                "[public-msxml-stream] stage=schema-validation result=failed"
                            );
                        }
                        None
                    }
                    Err(error) => {
                        if std::env::var_os("XENORA_MSXML_TRACE").is_some() {
                            eprintln!("[public-msxml-stream] stage=xml error={error:?}");
                        }
                        None
                    }
                },
                None => {
                    if std::env::var_os("XENORA_MSXML_TRACE").is_some() {
                        eprintln!("[public-msxml-stream] stage=decode result=failed");
                    }
                    None
                }
            };
            let success = parsed.is_some();
            let obj = fixture.objects.get_mut(&args.rcx).ok_or(UNSUPPORTED)?;
            obj.document = parsed;
            obj.public_document.as_mut().ok_or(UNSUPPORTED)?.lx_tree = None;
            obj.public_document.as_mut().ok_or(UNSUPPORTED)?.attempted = true;
            put_bool(memory, args.r8, success)?;
            if std::env::var_os("XENORA_MSXML_TRACE").is_some() {
                eprintln!(
                    "[public-msxml-stream] bytes={} loaded={success}",
                    bytes.len()
                );
            }
            Ok(if success { 0 } else { 1 })
        }
        59 => put32(memory, args.rdx, if opts.attempted { 4 } else { 0 }),
        62 => put_bool(memory, args.rdx, false), // synchronous subset
        69 => put_bool(memory, args.rdx, opts.resolve_externals),
        63 => {
            if args.rdx as u16 == 0 {
                Ok(0)
            } else {
                Ok(NOTIMPL)
            }
        }
        70 => {
            let value = args.rdx as u16;
            if !matches!(value, 0 | TRUE) {
                return Ok(INVALID);
            }
            // Record the documented property independently of validation.
            // External resolution itself is outside this isolated subset;
            // all loads continue to reject external resources, even if true.
            fixture
                .objects
                .get_mut(&args.rcx)
                .ok_or(UNSUPPORTED)?
                .public_document
                .as_mut()
                .ok_or(UNSUPPORTED)?
                .resolve_externals = value == TRUE;
            if std::env::var_os("XENORA_MSXML_TRACE").is_some() {
                eprintln!(
                    "[public-msxml-policy] resolveExternals={} external_io=blocked",
                    value == TRUE
                );
            }
            Ok(0)
        }
        65 => {
            if args.r8 == 0 {
                return Ok(POINTER);
            }
            memory.check_write(args.r8, 2).map_err(fault)?;
            let Some(xml) = read_bstr(memory, args.rdx)? else {
                return Ok(INVALID);
            };
            let parsed = match crate::xml_schema::public_xml_source(&xml)
                .and_then(|source| XmlDocument::parse(&source))
            {
                Ok(doc) if !opts.validate || check_document(fixture, opts.cache, &doc) => Some(doc),
                Ok(_) => {
                    if std::env::var_os("XENORA_MSXML_TRACE").is_some() {
                        eprintln!("[public-msxml-parse] stage=schema-validation result=failed");
                    }
                    None
                }
                Err(error) => {
                    if std::env::var_os("XENORA_MSXML_TRACE").is_some() {
                        eprintln!(
                            "[public-msxml-parse] stage=xml error={error:?} bytes={} bom={} declaration={} comments={} nul={} trailing_nul={}",
                            xml.len(),
                            xml.starts_with('\u{feff}'),
                            xml.trim_start_matches('\u{feff}').starts_with("<?xml"),
                            xml.contains("<!--"),
                            xml.contains('\0'),
                            xml.ends_with('\0')
                        );
                    }
                    None
                }
            };
            let success = parsed.is_some();
            let obj = fixture.objects.get_mut(&args.rcx).ok_or(UNSUPPORTED)?;
            obj.document = parsed;
            obj.public_document.as_mut().ok_or(UNSUPPORTED)?.lx_tree = None;
            obj.public_document.as_mut().ok_or(UNSUPPORTED)?.attempted = true;
            put_bool(memory, args.r8, success)?;
            Ok(if success { 0 } else { 1 })
        }
        67 => put_bool(memory, args.rdx, opts.validate),
        68 => {
            if !matches!(args.rdx as u16, 0 | TRUE) {
                return Ok(INVALID);
            }
            fixture
                .objects
                .get_mut(&args.rcx)
                .ok_or(UNSUPPORTED)?
                .public_document
                .as_mut()
                .ok_or(UNSUPPORTED)?
                .validate = args.rdx as u16 == TRUE;
            Ok(0)
        }
        78 => {
            if args.rdx == 0 {
                return Ok(POINTER);
            }
            let (vt, p) = variant(memory, args.rdx)?;
            match vt {
                0 | 1 => attach(fixture, memory, args.rcx, apartment, None),
                9 | 13 => attach(
                    fixture,
                    memory,
                    args.rcx,
                    apartment,
                    if p == 0 { None } else { Some(p) },
                ),
                _ => Ok(TYPEMISMATCH),
            }
        }
        _ => Ok(NOTIMPL),
    }
}

pub(crate) fn register_public(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    if !registry.has_binding(MODULE, "QueryInterface") {
        super::register(registry, state);
    }
    if registry.has_binding("xenora_msxml_public.dll", "SchemaSlot3") {
        return;
    }
    // Separate registration names from the synthetic fixture ABI.
    let mut schema = Vec::new();
    let mut document = Vec::new();
    for (class, limit, prefix, methods) in [
        (Class::PublicSchema, 14, "Schema", &mut schema),
        (Class::PublicDocument, 84, "Document", &mut document),
    ] {
        for slot in 3..limit {
            let name = format!("{prefix}Slot{slot}");
            let state = Arc::clone(state);
            registry.register_with_status(
                "xenora_msxml_public.dll",
                &name,
                ServiceStatus::Partial,
                move |args, cpu, memory| {
                    let apartment = caller_identity(&state, memory, cpu.gs_base)?;
                    let mut f = state.com_fixture.lock().expect("COM fixture");
                    if let Some(hr) = f.caller_error(args.rcx, apartment)? {
                        return Ok(hr);
                    }
                    let obj = f.objects.get(&args.rcx).ok_or(UNSUPPORTED)?;
                    if obj.class != class || obj.kind != Kind::Object {
                        return Ok(NOINTERFACE);
                    }
                    let apartment = apartment.ok_or(UNSUPPORTED)?;
                    let result = match class {
                        Class::PublicSchema => {
                            invoke_schema(&mut f, &state, memory, slot, args, apartment)
                        }
                        Class::PublicDocument => {
                            invoke_document(&mut f, &state, memory, slot, args, apartment)
                        }
                        _ => Err(UNSUPPORTED),
                    };
                    if std::env::var_os("XENORA_MSXML_TRACE").is_some() {
                        eprintln!("[public-msxml] {prefix} slot={slot} result={result:?}");
                    }
                    result
                },
            );
            methods.push(
                registry.dynamic_trampolines().expose(
                    registry
                        .service_index("xenora_msxml_public.dll", &name)
                        .expect("MSXML slot"),
                ),
            );
        }
    }
    let mut f = state.com_fixture.lock().expect("COM fixture");
    f.public_schema_methods = Some(schema);
    f.public_document_methods = Some(document);
    f.classes.insert(SCHEMA, Class::PublicSchema);
    f.classes.insert(DOCUMENT, Class::PublicDocument);
    drop(f);
    register_lx(registry, state);
}

// LX: read-only bounded snapshot DOM. Old views remain valid across reloads.
// Mutation, live collection updates, XPath and general IDispatch are not supported.
const LX_LIMIT: usize = 8192;
fn lx_iid(tag: u8) -> [u8; 16] {
    [
        tag, 0xbf, 0x33, 0x29, 0x36, 0x7b, 0xd2, 0x11, 0xb2, 0x0e, 0, 0xc0, 0x4f, 0x98, 0x3e, 0x60,
    ]
}
fn supports_lx(class: Class, iid: &[u8; 16]) -> bool {
    match class {
        Class::PublicLxElement => *iid == NODE_IID || *iid == DISPATCH_IID || *iid == lx_iid(0x86),
        Class::PublicLxAttribute => {
            *iid == NODE_IID || *iid == DISPATCH_IID || *iid == lx_iid(0x85)
        }
        Class::PublicLxText => *iid == NODE_IID || *iid == DISPATCH_IID,
        Class::PublicLxList => *iid == DISPATCH_IID || *iid == lx_iid(0x82),
        Class::PublicLxMap => *iid == DISPATCH_IID || *iid == lx_iid(0x83),
        _ => false,
    }
}
struct LxNode {
    kind: u32,
    name: String,
    local: String,
    ns: String,
    value: String,
    parent: Option<usize>,
    children: Vec<usize>,
    attrs: Vec<usize>,
}
impl LxNode {
    fn new(
        kind: u32,
        name: &str,
        local: &str,
        ns: &str,
        value: &str,
        parent: Option<usize>,
    ) -> Self {
        Self {
            kind,
            name: name.into(),
            local: local.into(),
            ns: ns.into(),
            value: value.into(),
            parent,
            children: vec![],
            attrs: vec![],
        }
    }
}
pub(super) struct LxTree {
    owner: u64,
    nodes: Vec<LxNode>,
}
#[derive(Clone)]
enum LxWhich {
    Node(usize),
    List(Arc<[usize]>, usize),
    Map(Arc<[usize]>, usize),
}
#[derive(Clone)]
pub(super) struct LxView {
    tree: Arc<LxTree>,
    which: LxWhich,
}
impl LxView {
    pub(super) fn owner(&self) -> u64 {
        self.tree.owner
    }
}
impl LxTree {
    fn build(owner: u64, doc: Option<&XmlDocument>) -> Option<Self> {
        let mut nodes = vec![LxNode::new(9, "#document", "", "", "", None)];
        let mut stack = vec![0usize];
        if let Some(doc) = doc {
            for (kind, index, text) in doc.lx_events() {
                let parent = *stack.last()?;
                match kind {
                    0 => {
                        let element = doc.elements().get(index)?;
                        if nodes.len().checked_add(1 + element.attributes.len())? > LX_LIMIT {
                            return None;
                        }
                        let id = nodes.len();
                        nodes.push(LxNode::new(
                            1,
                            &element.qualified_name,
                            &element.local_name,
                            &element.namespace,
                            "",
                            Some(parent),
                        ));
                        nodes[parent].children.push(id);
                        for a in &element.attributes {
                            let attr = nodes.len();
                            nodes.push(LxNode::new(
                                2,
                                &a.qualified_name,
                                &a.local_name,
                                &a.namespace,
                                &a.value,
                                None,
                            ));
                            nodes[id].attrs.push(attr);
                        }
                        stack.push(id);
                    }
                    1 => {
                        if text.is_empty() {
                            continue;
                        }
                        if let Some(&last) = nodes[parent].children.last() {
                            if nodes[last].kind == 3 {
                                nodes[last].value.push_str(text);
                                continue;
                            }
                        }
                        if nodes.len() >= LX_LIMIT {
                            return None;
                        }
                        let id = nodes.len();
                        nodes.push(LxNode::new(3, "#text", "", "", text, Some(parent)));
                        nodes[parent].children.push(id);
                    }
                    2 => {
                        if stack.len() <= 1 {
                            return None;
                        }
                        stack.pop();
                    }
                    _ => return None,
                }
            }
        }
        if stack.len() != 1 {
            return None;
        }
        Some(Self { owner, nodes })
    }
    fn text(&self, id: usize) -> String {
        let mut out = String::new();
        let mut pending = vec![id];
        while let Some(i) = pending.pop() {
            let n = &self.nodes[i];
            if matches!(n.kind, 2 | 3) {
                out.push_str(&n.value);
            } else {
                pending.extend(n.children.iter().rev().copied());
            }
        }
        out
    }
}
fn lx_tree(f: &mut Fixture, doc: u64) -> Result<Option<Arc<LxTree>>, ExitReason> {
    let obj = f.objects.get_mut(&doc).ok_or(UNSUPPORTED)?;
    let opts = obj.public_document.as_mut().ok_or(UNSUPPORTED)?;
    if opts.lx_tree.is_none() {
        opts.lx_tree = LxTree::build(doc, obj.document.as_ref()).map(Arc::new);
    }
    Ok(opts.lx_tree.clone())
}
// A view retains the owning document, independently of the caller's reference.
// Retirement can remove either object first, so missing owners are harmless.
pub(super) fn lx_release_owner(
    f: &mut Fixture,
    m: &mut GuestMemory,
    owner: u64,
) -> Result<(), ExitReason> {
    let Some(obj) = f.objects.get_mut(&owner) else {
        return Ok(());
    };
    if obj.class != Class::PublicDocument || obj.kind != Kind::Object {
        return Err(UNSUPPORTED);
    }
    let next = obj.references.checked_sub(1).ok_or(UNSUPPORTED)?;
    if next == 0 {
        f.destroy(m, owner)
    } else {
        obj.references = next;
        Ok(())
    }
}
fn lx_null(m: &mut GuestMemory, out: u64) -> Result<u64, ExitReason> {
    if out == 0 {
        return Ok(POINTER);
    }
    m.write_u64(out, 0).map_err(fault)?;
    Ok(1)
}
fn lx_return_existing(
    f: &mut Fixture,
    m: &mut GuestMemory,
    out: u64,
    p: u64,
) -> Result<u64, ExitReason> {
    if out == 0 {
        return Ok(POINTER);
    }
    m.check_write(out, 8).map_err(fault)?;
    let obj = f.objects.get_mut(&p).ok_or(UNSUPPORTED)?;
    let Some(next) = obj.references.checked_add(1) else {
        return Ok(OUTOFMEMORY);
    };
    m.write_u64(out, p).map_err(fault)?;
    obj.references = next;
    Ok(0)
}
fn lx_view(
    f: &mut Fixture,
    m: &mut GuestMemory,
    tree: Arc<LxTree>,
    which: LxWhich,
    out: u64,
    apartment: ApartmentIdentity,
) -> Result<u64, ExitReason> {
    if out == 0 {
        return Ok(POINTER);
    }
    m.check_write(out, 8).map_err(fault)?;
    m.write_u64(out, 0).map_err(fault)?;
    let class = match &which {
        LxWhich::Node(0) => {
            let owner = f.objects.get(&tree.owner).ok_or(UNSUPPORTED)?;
            let active = owner
                .public_document
                .as_ref()
                .and_then(|o| o.lx_tree.as_ref())
                .is_some_and(|t| Arc::ptr_eq(t, &tree));
            if !active {
                return Ok(1);
            }
            return lx_return_existing(f, m, out, tree.owner);
        }
        LxWhich::Node(i) => {
            let found = f.objects.iter().find_map(|(&p, o)| {
                let v = o.lx_view.as_ref()?;
                (o.apartment == apartment
                    && Arc::ptr_eq(&v.tree, &tree)
                    && matches!(&v.which,LxWhich::Node(j) if j==i))
                .then_some(p)
            });
            if let Some(p) = found {
                return lx_return_existing(f, m, out, p);
            }
            match tree.nodes.get(*i).ok_or(UNSUPPORTED)?.kind {
                1 => Class::PublicLxElement,
                2 => Class::PublicLxAttribute,
                3 => Class::PublicLxText,
                _ => return Ok(NOTIMPL),
            }
        }
        LxWhich::List(_, _) => Class::PublicLxList,
        LxWhich::Map(_, _) => Class::PublicLxMap,
    };
    let owner = f.objects.get(&tree.owner).ok_or(UNSUPPORTED)?;
    if owner.apartment != apartment {
        return Ok(RPC_E_WRONG_THREAD);
    }
    let Some(next) = owner.references.checked_add(1) else {
        return Ok(OUTOFMEMORY);
    };
    let p = f.allocate(m, Kind::Object, class, apartment)?;
    if p == 0 {
        return Ok(OUTOFMEMORY);
    }
    f.objects
        .get_mut(&tree.owner)
        .ok_or(UNSUPPORTED)?
        .references = next;
    f.objects.get_mut(&p).ok_or(UNSUPPORTED)?.lx_view = Some(LxView { tree, which });
    if let Err(e) = m.write_u64(out, p) {
        f.destroy(m, p)?;
        return Err(fault(e));
    }
    Ok(0)
}
fn lx_node_out(
    f: &mut Fixture,
    m: &mut GuestMemory,
    t: &Arc<LxTree>,
    id: Option<usize>,
    out: u64,
    a: ApartmentIdentity,
) -> Result<u64, ExitReason> {
    match id {
        Some(i) => lx_view(f, m, t.clone(), LxWhich::Node(i), out, a),
        None => lx_null(m, out),
    }
}
fn lx_list(
    f: &mut Fixture,
    m: &mut GuestMemory,
    t: &Arc<LxTree>,
    ids: Vec<usize>,
    map: bool,
    out: u64,
    a: ApartmentIdentity,
) -> Result<u64, ExitReason> {
    let ids = Arc::from(ids.into_boxed_slice());
    let w = if map {
        LxWhich::Map(ids, 0)
    } else {
        LxWhich::List(ids, 0)
    };
    lx_view(f, m, t.clone(), w, out, a)
}
fn lx_var_string(
    s: &ServicesState,
    m: &mut GuestMemory,
    out: u64,
    value: Option<&str>,
) -> Result<u64, ExitReason> {
    if out == 0 {
        return Ok(POINTER);
    }
    m.check_write(out, 24).map_err(fault)?;
    let mut buf = [0u8; 24];
    let p = if let Some(value) = value {
        let p = super::super::oleauto::alloc_bstr_units(
            s,
            m,
            &value.encode_utf16().collect::<Vec<_>>(),
        )?;
        if p == 0 {
            return Ok(OUTOFMEMORY);
        }
        buf[..2].copy_from_slice(&8u16.to_le_bytes());
        buf[8..16].copy_from_slice(&p.to_le_bytes());
        p
    } else {
        buf[..2].copy_from_slice(&1u16.to_le_bytes());
        0
    }; // VT_NULL
    if let Err(e) = m.write_bytes(out, &buf) {
        if p != 0 {
            let _ = super::super::oleauto::free_bstr(s, m, p)?;
        }
        return Err(fault(e));
    }
    Ok(0)
}
fn lx_node(
    f: &mut Fixture,
    s: &ServicesState,
    m: &mut GuestMemory,
    t: &Arc<LxTree>,
    id: usize,
    slot: usize,
    args: &crate::imports::Win64Args,
    a: ApartmentIdentity,
) -> Result<u64, ExitReason> {
    let n = t.nodes.get(id).ok_or(UNSUPPORTED)?;
    match slot {
        7 => put_string(s, m, args.rdx, &n.name),
        8 => lx_var_string(
            s,
            m,
            args.rdx,
            matches!(n.kind, 2 | 3).then_some(n.value.as_str()),
        ),
        10 => put32(m, args.rdx, n.kind),
        11 => lx_node_out(f, m, t, n.parent, args.rdx, a),
        12 => lx_list(f, m, t, n.children.clone(), false, args.rdx, a),
        13 => lx_node_out(f, m, t, n.children.first().copied(), args.rdx, a),
        14 => lx_node_out(f, m, t, n.children.last().copied(), args.rdx, a),
        15 | 16 => {
            let sib = n.parent.and_then(|p| {
                let xs = &t.nodes[p].children;
                let i = xs.iter().position(|v| *v == id)?;
                if slot == 15 {
                    i.checked_sub(1).and_then(|j| xs.get(j).copied())
                } else {
                    xs.get(i + 1).copied()
                }
            });
            lx_node_out(f, m, t, sib, args.rdx, a)
        }
        17 => {
            if n.kind == 1 {
                lx_list(f, m, t, n.attrs.clone(), true, args.rdx, a)
            } else {
                lx_null(m, args.rdx)
            }
        }
        22 => put_bool(m, args.rdx, !n.children.is_empty()),
        23 => {
            if id == 0 {
                lx_null(m, args.rdx)
            } else {
                lx_return_existing(f, m, args.rdx, t.owner)
            }
        }
        25 => put_string(
            s,
            m,
            args.rdx,
            match n.kind {
                1 => "element",
                2 => "attribute",
                3 => "text",
                9 => "document",
                _ => return Ok(NOTIMPL),
            },
        ),
        26 => put_string(s, m, args.rdx, &t.text(id)),
        38 => put_bool(m, args.rdx, true),
        39 => put_string(s, m, args.rdx, &n.ns),
        40 => put_string(
            s,
            m,
            args.rdx,
            n.name.split_once(':').map_or("", |(p, _)| p),
        ),
        41 => put_string(s, m, args.rdx, &n.local),
        44 if matches!(n.kind, 1 | 2) => put_string(s, m, args.rdx, &n.name),
        45 if n.kind == 2 => lx_var_string(s, m, args.rdx, Some(&n.value)),
        45 | 48 if n.kind == 1 => {
            let Some(name) = read_bstr(m, args.rdx)? else {
                return Ok(INVALID);
            };
            let attr = n.attrs.iter().copied().find(|&i| t.nodes[i].name == name);
            if slot == 45 {
                lx_var_string(s, m, args.r8, attr.map(|i| t.nodes[i].value.as_str()))
            } else {
                lx_node_out(f, m, t, attr, args.r8, a)
            }
        }
        _ => Ok(NOTIMPL),
    }
}
fn lx_collection(
    f: &mut Fixture,
    m: &mut GuestMemory,
    v: &LxView,
    slot: usize,
    args: &crate::imports::Win64Args,
    a: ApartmentIdentity,
) -> Result<u64, ExitReason> {
    let (ids, cursor, map) = match &v.which {
        LxWhich::List(ids, c) => (ids, *c, false),
        LxWhich::Map(ids, c) => (ids, *c, true),
        _ => return Ok(NOINTERFACE),
    };
    let (item, length, next, reset) = if map { (10, 11, 14, 15) } else { (7, 8, 9, 10) };
    if slot == length {
        return put32(m, args.rdx, ids.len() as u32);
    }
    if slot == item {
        let i = args.rdx as u32 as i32;
        return lx_node_out(
            f,
            m,
            &v.tree,
            usize::try_from(i).ok().and_then(|i| ids.get(i).copied()),
            args.r8,
            a,
        );
    }
    if slot == reset || slot == next {
        let hr = if slot == next {
            lx_node_out(f, m, &v.tree, ids.get(cursor).copied(), args.rdx, a)?
        } else {
            0
        };
        if hr == 0 {
            let w = &mut f
                .objects
                .get_mut(&args.rcx)
                .ok_or(UNSUPPORTED)?
                .lx_view
                .as_mut()
                .ok_or(UNSUPPORTED)?
                .which;
            match w {
                LxWhich::List(_, c) | LxWhich::Map(_, c) => {
                    *c = if slot == reset { 0 } else { cursor + 1 }
                }
                _ => return Err(UNSUPPORTED),
            }
        }
        return Ok(hr);
    }
    if map && matches!(slot, 7 | 12) {
        let Some(name) = read_bstr(m, args.rdx)? else {
            return Ok(INVALID);
        };
        let ns = if slot == 12 {
            let Some(ns) = read_bstr(m, args.r8)? else {
                return Ok(INVALID);
            };
            Some(ns)
        } else {
            None
        };
        let id = ids.iter().copied().find(|&i| {
            let n = &v.tree.nodes[i];
            match &ns {
                Some(ns) => n.local == name && n.ns == *ns,
                None => n.name == name,
            }
        });
        return lx_node_out(
            f,
            m,
            &v.tree,
            id,
            if slot == 12 { args.r9 } else { args.r8 },
            a,
        );
    }
    Ok(NOTIMPL)
}
fn lx_document(
    f: &mut Fixture,
    s: &ServicesState,
    m: &mut GuestMemory,
    slot: usize,
    args: &crate::imports::Win64Args,
    a: ApartmentIdentity,
) -> Result<u64, ExitReason> {
    let Some(tree) = lx_tree(f, args.rcx)? else {
        return Ok(OUTOFMEMORY);
    };
    if slot == 46 {
        return lx_node_out(
            f,
            m,
            &tree,
            tree.nodes[0]
                .children
                .iter()
                .copied()
                .find(|&i| tree.nodes[i].kind == 1),
            args.rdx,
            a,
        );
    }
    lx_node(f, s, m, &tree, 0, slot, args, a)
}
fn register_lx(r: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for (class, limit, prefix) in [
        (Class::PublicLxElement, 53, "Element"),
        (Class::PublicLxAttribute, 47, "Attribute"),
        (Class::PublicLxText, 44, "Text"),
        (Class::PublicLxList, 12, "NodeList"),
        (Class::PublicLxMap, 17, "NamedMap"),
    ] {
        let mut methods = vec![];
        for slot in 3..limit {
            let name = format!("{prefix}Slot{slot}");
            let st = Arc::clone(state);
            r.register_with_status(
                "xenora_msxml_public.dll",
                &name,
                ServiceStatus::Partial,
                move |args, cpu, m| {
                    let apartment = caller_identity(&st, m, cpu.gs_base)?;
                    let mut f = st.com_fixture.lock().expect("COM fixture");
                    if let Some(hr) = f.caller_error(args.rcx, apartment)? {
                        return Ok(hr);
                    }
                    let a = apartment.ok_or(UNSUPPORTED)?;
                    let obj = f.objects.get(&args.rcx).ok_or(UNSUPPORTED)?;
                    if obj.class != class || obj.kind != Kind::Object {
                        return Ok(NOINTERFACE);
                    }
                    let v = obj.lx_view.clone().ok_or(UNSUPPORTED)?;
                    let result = match slot {
                        3 => put32(m, args.rdx, 0),
                        4 => {
                            if args.r9 == 0 {
                                Ok(POINTER)
                            } else {
                                m.write_u64(args.r9, 0).map_err(fault)?;
                                Ok(BADINDEX)
                            }
                        }
                        _ => match &v.which {
                            LxWhich::Node(i) => lx_node(&mut f, &st, m, &v.tree, *i, slot, args, a),
                            _ => lx_collection(&mut f, m, &v, slot, args, a),
                        },
                    };
                    if std::env::var_os("XENORA_MSXML_TRACE").is_some() {
                        eprintln!("[public-msxml-lx] {prefix} slot={slot} result={result:?}");
                    }
                    result
                },
            );
            methods.push(
                r.dynamic_trampolines().expose(
                    r.service_index("xenora_msxml_public.dll", &name)
                        .expect("LX slot"),
                ),
            );
        }
        let mut f = state.com_fixture.lock().expect("COM fixture");
        match class {
            Class::PublicLxElement => f.lx_element_methods = Some(methods),
            Class::PublicLxAttribute => f.lx_attribute_methods = Some(methods),
            Class::PublicLxText => f.lx_text_methods = Some(methods),
            Class::PublicLxList => f.lx_list_methods = Some(methods),
            Class::PublicLxMap => f.lx_map_methods = Some(methods),
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::ServiceContext;
    use crate::services::{MockClock, register_standard_services};
    use crate::{CpuState, MemoryPermissions, Register};
    fn call(r: &ImportRegistry, m: &mut GuestMemory, o: u64, slot: u64, args: [u64; 4]) -> u64 {
        let addr = m.read_u64(m.read_u64(o).unwrap() + 8 * slot).unwrap();
        assert!(r.is_service_trampoline(addr));
        let mut cpu = CpuState::new(addr, 0x1ff00);
        cpu.gs_base = 1;
        for (reg, val) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, val);
        }
        m.write_u64(0x1ff00, 0x1234).unwrap();
        r.dispatch(addr, &mut cpu, m).unwrap();
        assert_eq!(cpu.rip, 0x1234);
        cpu.get(Register::Rax)
    }
    fn bstr(m: &mut GuestMemory, at: u64, s: &str) -> u64 {
        let b: Vec<_> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        m.write_u32(at, b.len() as u32).unwrap();
        m.write_bytes(at + 4, &b).unwrap();
        m.write_bytes(at + 4 + b.len() as u64, &[0, 0]).unwrap();
        at + 4
    }
    fn var(m: &mut GuestMemory, at: u64, vt: u16, p: u64) {
        let mut bytes = [0; 24];
        bytes[..2].copy_from_slice(&vt.to_le_bytes());
        bytes[8..16].copy_from_slice(&p.to_le_bytes());
        m.write_bytes(at, &bytes).unwrap();
    }

    #[test]
    fn public_msxml_lviii_resolve_externals_contract() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut r = ImportRegistry::new();
        register_standard_services(&mut r, Arc::clone(&state));
        register_public(&mut r, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10040, &DOCUMENT).unwrap();
        m.write_bytes(0x10060, &DOC2_IID).unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut m,
        };
        assert_eq!(
            super::super::super::com::co_initialize_ex(&mut ctx, 0, 0),
            Ok(0)
        );
        for out in [0x10108, 0x10110] {
            assert_eq!(
                super::super::super::com::co_create_instance(&mut ctx, 0x10040, 0, 1, 0x10060, out),
                Ok(0)
            );
        }
        let doc = m.read_u64(0x10108).unwrap();
        let other = m.read_u64(0x10110).unwrap();
        let out = 0x10130;
        // Default false, exact VARIANT_BOOL ABI, only low 16 bits significant.
        assert_eq!(call(&r, &mut m, doc, 69, [doc, out, 0, 0]), 0);
        assert_eq!(m.read_u16(out), Ok(0));
        assert_eq!(call(&r, &mut m, doc, 70, [doc, u64::MAX, 0, 0]), 0);
        assert_eq!(call(&r, &mut m, doc, 69, [doc, out, 0, 0]), 0);
        assert_eq!(m.read_u16(out), Ok(TRUE));
        assert_eq!(call(&r, &mut m, doc, 70, [doc, 1, 0, 0]), INVALID);
        assert_eq!(call(&r, &mut m, doc, 69, [doc, out, 0, 0]), 0);
        assert_eq!(m.read_u16(out), Ok(TRUE));
        assert_eq!(call(&r, &mut m, doc, 69, [doc, 0, 0, 0]), POINTER);
        // State is per-object, independent of asynchronous mode and validation.
        assert_eq!(call(&r, &mut m, other, 69, [other, out, 0, 0]), 0);
        assert_eq!(m.read_u16(out), Ok(0));
        assert_eq!(call(&r, &mut m, doc, 62, [doc, out, 0, 0]), 0);
        assert_eq!(m.read_u16(out), Ok(0));
        assert_eq!(call(&r, &mut m, doc, 63, [doc, u64::MAX, 0, 0]), NOTIMPL);
        assert_eq!(call(&r, &mut m, doc, 67, [doc, out, 0, 0]), 0);
        assert_eq!(m.read_u16(out), Ok(TRUE));
        // A true property value does not grant access to external resources.
        let good = bstr(&mut m, 0x11000, "<r>42</r>");
        let external = bstr(
            &mut m,
            0x12000,
            "<!DOCTYPE r SYSTEM 'file:///nonexistent.xml'><r/>",
        );
        let network = bstr(
            &mut m,
            0x13000,
            "<r xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance' xsi:noNamespaceSchemaLocation='https://example.invalid/schema.xsd'/>",
        );
        assert_eq!(call(&r, &mut m, doc, 65, [doc, good, out, 0]), 0);
        assert_eq!(m.read_u16(out), Ok(TRUE));
        for input in [external, network] {
            assert_eq!(call(&r, &mut m, doc, 65, [doc, input, out, 0]), 1);
            assert_eq!(m.read_u16(out), Ok(0));
        }
        assert_eq!(call(&r, &mut m, doc, 70, [doc, 0, 0, 0]), 0);
        assert_eq!(call(&r, &mut m, doc, 69, [doc, out, 0, 0]), 0);
        assert_eq!(m.read_u16(out), Ok(0));
        for o in [doc, other] {
            assert_eq!(call(&r, &mut m, o, 2, [o, 0, 0, 0]), 0);
        }
    }

    #[test]
    fn public_msxml_lix_stream_contract() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut r = ImportRegistry::new();
        register_standard_services(&mut r, Arc::clone(&state));
        register_public(&mut r, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10000, &SCHEMA).unwrap();
        m.write_bytes(0x10020, &SCHEMA_IID).unwrap();
        m.write_bytes(0x10040, &DOCUMENT).unwrap();
        m.write_bytes(0x10060, &DOC2_IID).unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut m,
        };
        assert_eq!(
            super::super::super::com::co_initialize_ex(&mut ctx, 0, 0),
            Ok(0)
        );
        for (c, i, o) in [
            (0x10000, 0x10020, 0x10100),
            (0x10040, 0x10060, 0x10108),
            (0x10040, 0x10060, 0x10110),
        ] {
            assert_eq!(
                super::super::super::com::co_create_instance(&mut ctx, c, 0, 1, i, o),
                Ok(0)
            );
        }
        let cache = m.read_u64(0x10100).unwrap();
        let schema = m.read_u64(0x10108).unwrap();
        let doc = m.read_u64(0x10110).unwrap();
        let out = 0x10130;
        let ns = bstr(&mut m, 0x11000, "urn:lix");
        let xsd = bstr(
            &mut m,
            0x12000,
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:lix"><xs:element name="n" type="xs:int"/></xs:schema>"#,
        );
        assert_eq!(call(&r, &mut m, schema, 65, [schema, xsd, out, 0]), 0);
        var(&mut m, 0x10200, 9, schema);
        assert_eq!(call(&r, &mut m, cache, 7, [cache, ns, 0x10200, 0]), 0);
        var(&mut m, 0x10200, 9, cache);
        assert_eq!(call(&r, &mut m, doc, 78, [doc, 0x10200, 0, 0]), 0);
        let good = br#"<?xml version="1.0" encoding="UTF-8"?><n xmlns="urn:lix">42</n>"#.to_vec();
        let utf16 = r#"<?xml version="1.0" encoding="UTF-16"?><n xmlns="urn:lix">42</n>"#;
        let mut le = vec![0xff, 0xfe];
        le.extend(utf16.encode_utf16().flat_map(u16::to_le_bytes));
        let mut be = vec![0xfe, 0xff];
        be.extend(utf16.encode_utf16().flat_map(u16::to_be_bytes));
        let cases = [
            (good, true),
            (le, true),
            (be, true),
            (br#"<n xmlns="urn:lix">bad</n>"#.to_vec(), false),
            (b"<!DOCTYPE n SYSTEM 'file:///no'><n/>".to_vec(), false),
            (vec![0xff, 0xfe, 0x3c], false),
        ];
        for (index, (bytes, valid)) in cases.into_iter().enumerate() {
            // Exercise the same public file-stream service with original,
            // explicitly provisioned XML data. No host file access.
            let filename = format!("lix-{index}.xml");
            state.provision_fixture_data(&filename, &bytes).unwrap();
            let path = format!("c:\\{filename}");
            let name = bstr(&mut m, 0x13000, &path);
            let method = r.dynamic_trampolines().expose(
                r.service_index(
                    "api-ms-win-shcore-stream-l1-1-0.dll",
                    "SHCreateStreamOnFileW",
                )
                .unwrap(),
            );
            let mut cpu = CpuState::new(method, 0x1ff00);
            cpu.gs_base = 1;
            cpu.set(Register::Rcx, name);
            cpu.set(Register::Rdx, 0x40);
            cpu.set(Register::R8, 0x10150);
            m.write_u64(0x1ff00, 0x1234).unwrap();
            r.dispatch(method, &mut cpu, &mut m).unwrap();
            assert_eq!(cpu.get(Register::Rax), 0);
            let stream = m.read_u64(0x10150).unwrap();
            var(&mut m, 0x10200, 13, stream);
            assert_eq!(call(&r, &mut m, doc, 58, [doc, 0x10200, 0, 0]), POINTER);
            assert_eq!(
                call(&r, &mut m, doc, 58, [doc, 0x10200, out, 0]),
                if valid { 0 } else { 1 }
            );
            assert_eq!(m.read_u16(out), Ok(if valid { TRUE } else { 0 }));
            // Cursor consumed, but the caller still owns the stream.
            assert!(
                super::super::super::com_ext::read_xml_stream_lix(&state, &m, stream)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(call(&r, &mut m, stream, 2, [stream, 0, 0, 0]), 0);
        }
        var(&mut m, 0x10200, 13, 0xdeadbeef);
        assert_eq!(
            call(&r, &mut m, doc, 58, [doc, 0x10200, out, 0]),
            NOINTERFACE
        );
        assert_eq!(m.read_u16(out), Ok(0));
        var(&mut m, 0x10200, 8, ns);
        assert_eq!(call(&r, &mut m, doc, 58, [doc, 0x10200, out, 0]), NOTIMPL);
        for o in [doc, schema, cache] {
            assert_eq!(call(&r, &mut m, o, 2, [o, 0, 0, 0]), 0);
        }
    }
    #[test]
    fn public_msxml_lix_encoding_contract() {
        assert_eq!(decode_lix_xml(b"\xef\xbb\xbf<r/>"), Some("<r/>".to_owned()));
        assert!(decode_lix_xml(b"<?xml version='1.0' encoding='UTF-16'?><r/>").is_none());
        assert!(decode_lix_xml(b"\xff\xfe\x00\xd8").is_none());
        assert!(decode_lix_xml(b"<r>\0</r>").is_none());
        assert!(decode_lix_xml(&vec![0; 2 * 1024 * 1024 + 1]).is_none());
    }

    #[test]
    fn public_msxml_lx_traversal_contract() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut r = ImportRegistry::new();
        register_standard_services(&mut r, Arc::clone(&state));
        register_public(&mut r, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10040, &DOCUMENT).unwrap();
        m.write_bytes(0x10060, &DOC2_IID).unwrap();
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
            super::super::super::com::co_create_instance(&mut ctx, 0x10040, 0, 1, 0x10060, 0x10108),
            Ok(0)
        );
        let d = m.read_u64(0x10108).unwrap();
        let out = 0x10130;
        let xml = bstr(
            &mut m,
            0x11000,
            "<r id='abc'>before<a>hello</a>after<b/></r>",
        );
        assert_eq!(call(&r, &mut m, d, 65, [d, xml, out, 0]), 0);
        assert_eq!(call(&r, &mut m, d, 12, [d, out, 0, 0]), 0);
        let list = m.read_u64(out).unwrap();
        assert_eq!(call(&r, &mut m, list, 8, [list, out, 0, 0]), 0);
        assert_eq!(m.read_u32(out), Ok(1));
        assert_eq!(call(&r, &mut m, list, 7, [list, 0, out, 0]), 0);
        let root = m.read_u64(out).unwrap();
        assert_eq!(call(&r, &mut m, d, 46, [d, out, 0, 0]), 0);
        assert_eq!(m.read_u64(out), Ok(root));
        assert_eq!(call(&r, &mut m, root, 2, [root, 0, 0, 0]), 1);
        assert_eq!(call(&r, &mut m, root, 12, [root, out, 0, 0]), 0);
        let kids = m.read_u64(out).unwrap();
        assert_eq!(call(&r, &mut m, kids, 8, [kids, out, 0, 0]), 0);
        assert_eq!(m.read_u32(out), Ok(4));
        assert_eq!(call(&r, &mut m, kids, 9, [kids, out, 0, 0]), 0);
        let text = m.read_u64(out).unwrap();
        assert_eq!(call(&r, &mut m, text, 10, [text, out, 0, 0]), 0);
        assert_eq!(m.read_u32(out), Ok(3));
        assert_eq!(call(&r, &mut m, text, 26, [text, out, 0, 0]), 0);
        let p = m.read_u64(out).unwrap();
        assert_eq!(read_bstr(&m, p).unwrap().as_deref(), Some("before"));
        assert!(super::super::super::oleauto::free_bstr(&state, &mut m, p).unwrap());
        assert_eq!(call(&r, &mut m, text, 16, [text, out, 0, 0]), 0);
        let child = m.read_u64(out).unwrap();
        assert_eq!(call(&r, &mut m, child, 7, [child, out, 0, 0]), 0);
        let p = m.read_u64(out).unwrap();
        assert_eq!(read_bstr(&m, p).unwrap().as_deref(), Some("a"));
        assert!(super::super::super::oleauto::free_bstr(&state, &mut m, p).unwrap());
        assert_eq!(call(&r, &mut m, root, 17, [root, out, 0, 0]), 0);
        let map = m.read_u64(out).unwrap();
        let name = bstr(&mut m, 0x12000, "id");
        assert_eq!(call(&r, &mut m, map, 7, [map, name, out, 0]), 0);
        let attr = m.read_u64(out).unwrap();
        assert_eq!(call(&r, &mut m, attr, 8, [attr, 0x10200, 0, 0]), 0);
        assert_eq!(m.read_u16(0x10200), Ok(8));
        let p = m.read_u64(0x10208).unwrap();
        assert_eq!(read_bstr(&m, p).unwrap().as_deref(), Some("abc"));
        assert!(super::super::super::oleauto::free_bstr(&state, &mut m, p).unwrap());
        assert_eq!(call(&r, &mut m, list, 7, [list, 99, out, 0]), 1);
        assert_eq!(m.read_u64(out), Ok(0));
        let replacement = bstr(&mut m, 0x13000, "<new/>");
        assert_eq!(call(&r, &mut m, d, 65, [d, replacement, out, 0]), 0);
        // Snapshot remains readable and retains owner after application release.
        assert!(call(&r, &mut m, d, 2, [d, 0, 0, 0]) > 0);
        assert_eq!(call(&r, &mut m, kids, 8, [kids, out, 0, 0]), 0);
        assert_eq!(m.read_u32(out), Ok(4));
        for p in [attr, map, child, text, kids, root, list] {
            assert_eq!(call(&r, &mut m, p, 2, [p, 0, 0, 0]), 0);
        }
        assert!(!state.com_fixture.lock().unwrap().objects.contains_key(&d));
    }

    #[test]
    fn public_msxml_lvi_schema_document_lifetime() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut r = ImportRegistry::new();
        register_standard_services(&mut r, Arc::clone(&state));
        register_public(&mut r, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10000, &SCHEMA).unwrap();
        m.write_bytes(0x10020, &SCHEMA_IID).unwrap();
        m.write_bytes(0x10040, &DOCUMENT).unwrap();
        m.write_bytes(0x10060, &DOC2_IID).unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut m,
        };
        assert_eq!(
            super::super::super::com::co_create_instance(&mut ctx, 0x10000, 0, 1, 0x10020, 0x10100),
            Ok(CO_E_NOTINITIALIZED)
        );
        assert_eq!(
            super::super::super::com::co_initialize_ex(&mut ctx, 0, 0),
            Ok(0)
        );
        for (c, i, o) in [
            (0x10000, 0x10020, 0x10100),
            (0x10040, 0x10060, 0x10108),
            (0x10040, 0x10060, 0x10110),
        ] {
            assert_eq!(
                super::super::super::com::co_create_instance(&mut ctx, c, 0, 1, i, o),
                Ok(0)
            );
        }
        let cache = m.read_u64(0x10100).unwrap();
        let schema = m.read_u64(0x10108).unwrap();
        let doc = m.read_u64(0x10110).unwrap();
        let ns = bstr(&mut m, 0x11000, "urn:lvi");
        let xsd = bstr(
            &mut m,
            0x12000,
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:lvi"><xs:element name="n" type="xs:int"/></xs:schema>"#,
        );
        let good = bstr(&mut m, 0x13000, r#"<n xmlns="urn:lvi">12</n>"#);
        let bad = bstr(&mut m, 0x14000, r#"<n xmlns="urn:lvi">bad</n>"#);
        assert_eq!(call(&r, &mut m, schema, 65, [schema, xsd, 0x10130, 0]), 0);
        var(&mut m, 0x10200, 9, schema);
        assert_eq!(call(&r, &mut m, cache, 7, [cache, ns, 0x10200, 0]), 0);
        assert_eq!(call(&r, &mut m, cache, 10, [cache, 0x10140, 0, 0]), 0);
        assert_eq!(m.read_u32(0x10140), Ok(1));
        assert_eq!(call(&r, &mut m, cache, 7, [cache, ns, 0x10200, 0]), NOTIMPL);
        assert_eq!(call(&r, &mut m, cache, 9, [cache, ns, 0, 0]), NOTIMPL);
        var(&mut m, 0x10200, 9, cache);
        assert_eq!(call(&r, &mut m, doc, 78, [doc, 0x10200, 0, 0]), 0);
        assert_eq!(call(&r, &mut m, cache, 2, [cache, 0, 0, 0]), 1); // document owns cache
        assert_eq!(call(&r, &mut m, doc, 65, [doc, good, 0x10130, 0]), 0);
        assert_eq!(m.read_u16(0x10130), Ok(TRUE));
        assert_eq!(call(&r, &mut m, doc, 65, [doc, bad, 0x10130, 0]), 1);
        assert_eq!(m.read_u16(0x10130), Ok(0));
        assert_eq!(call(&r, &mut m, doc, 2, [doc, 0, 0, 0]), 0);
        assert!(
            !state
                .com_fixture
                .lock()
                .unwrap()
                .objects
                .contains_key(&cache)
        );
        assert_eq!(call(&r, &mut m, schema, 2, [schema, 0, 0, 0]), 0);
    }
}
