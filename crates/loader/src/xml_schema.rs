// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in in-memory XSD 1.0 cache for authored XML documents.
//! No COM registration, package identity, or guest pointer handling.
use std::collections::BTreeMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, Once};

// Serialize this backend on older host libxml2 versions.
static XML_LOCK: Mutex<()> = Mutex::new(());
static XML_INIT: Once = Once::new();
fn native_guard() -> Result<std::sync::MutexGuard<'static, ()>, SchemaError> {
    let guard = XML_LOCK.lock().map_err(|_| SchemaError::Backend)?;
    XML_INIT.call_once(|| unsafe { xmlInitParser() });
    Ok(guard)
}

const MAX_BYTES: usize = 1024 * 1024;
const MAX_TOTAL: usize = 4 * MAX_BYTES;
const MAX_SCHEMAS: usize = 16;
const MAX_NODES: usize = 32768;
const MAX_DEPTH: c_int = 64;
const OPTIONS: c_int = (1 << 5) | (1 << 6) | (1 << 11); // NOERROR, NOWARNING, NONET
const XSD_NS: &[u8] = b"http://www.w3.org/2001/XMLSchema";

#[link(name = "xml2")]
unsafe extern "C" {
    fn xmlInitParser();
    fn xmlReaderForMemory(buf: *const c_char, size: c_int, url: *const c_char, enc: *const c_char, options: c_int) -> *mut c_void;
    fn xmlFreeTextReader(reader: *mut c_void);
    fn xmlTextReaderRead(reader: *mut c_void) -> c_int;
    fn xmlTextReaderNodeType(reader: *mut c_void) -> c_int;
    fn xmlTextReaderDepth(reader: *mut c_void) -> c_int;
    fn xmlTextReaderConstLocalName(reader: *mut c_void) -> *const c_char;
    fn xmlTextReaderConstNamespaceUri(reader: *mut c_void) -> *const c_char;
    fn xmlTextReaderConstValue(reader: *mut c_void) -> *const c_char;
    fn xmlTextReaderMoveToAttribute(reader: *mut c_void, name: *const u8) -> c_int;
    fn xmlTextReaderMoveToElement(reader: *mut c_void) -> c_int;
    fn xmlReadMemory(buf: *const c_char, size: c_int, url: *const c_char, enc: *const c_char, options: c_int) -> *mut c_void;
    fn xmlFreeDoc(doc: *mut c_void);
    fn xmlSchemaNewMemParserCtxt(buf: *const c_char, size: c_int) -> *mut c_void;
    fn xmlSchemaFreeParserCtxt(ctx: *mut c_void);
    fn xmlSchemaParse(ctx: *mut c_void) -> *mut c_void;
    fn xmlSchemaFree(schema: *mut c_void);
    fn xmlSchemaNewValidCtxt(schema: *mut c_void) -> *mut c_void;
    fn xmlSchemaFreeValidCtxt(ctx: *mut c_void);
    fn xmlSchemaValidateDoc(ctx: *mut c_void, doc: *mut c_void) -> c_int;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaError {
    Limit, UnsupportedXml, MalformedXml, WrongNamespace, InvalidSchema,
    MissingSchema, InvalidDocument, Backend,
}

// Each handle is local to one operation and freed by its matching destructor.
struct Owned(NonNull<c_void>, unsafe extern "C" fn(*mut c_void));
impl Owned {
    fn new(p: *mut c_void, free: unsafe extern "C" fn(*mut c_void), error: SchemaError) -> Result<Self, SchemaError> {
        NonNull::new(p).map(|p| Self(p, free)).ok_or(error)
    }
    fn ptr(&self) -> *mut c_void { self.0.as_ptr() }
}
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle owns one allocation from the matching API.
        unsafe { (self.1)(self.ptr()) }
    }
}

fn equals(p: *const c_char, value: &[u8]) -> bool {
    // SAFETY: used only on borrowed reader strings before advancing the reader.
    !p.is_null() && unsafe { CStr::from_ptr(p) }.to_bytes() == value
}

fn preflight_locked(xml: &str, namespace: Option<&str>) -> Result<(), SchemaError> {
    if xml.len() > MAX_BYTES { return Err(SchemaError::Limit); }
    // Conservative subset: UTF-8 without declarations, DTDs, PIs, CDATA or
    // comments. Refuse schema-location hints and XSD composition (below).
    // NONET alone does not forbid local file loading.
    if xml.contains(['\0', '\u{feff}']) || xml.contains("<!") || xml.contains("<?")
        || xml.contains("schemaLocation") || xml.contains("noNamespaceSchemaLocation") {
        return Err(SchemaError::UnsupportedXml);
    }
    // SAFETY: input remains alive until the reader is freed; size is bounded.
    unsafe {
        let reader = Owned::new(xmlReaderForMemory(xml.as_ptr().cast(), xml.len() as c_int, ptr::null(), c"UTF-8".as_ptr(), OPTIONS), xmlFreeTextReader, SchemaError::MalformedXml)?;
        let p = reader.ptr();
        let mut nodes = 0;
        let mut root = false;
        loop {
            match xmlTextReaderRead(p) {
                0 => break,
                1 => (),
                _ => return Err(SchemaError::MalformedXml),
            }
            nodes += 1;
            if nodes > MAX_NODES || xmlTextReaderDepth(p) > MAX_DEPTH { return Err(SchemaError::Limit); }
            if xmlTextReaderNodeType(p) != 1 { continue; }
            let name = xmlTextReaderConstLocalName(p);
            let ns = xmlTextReaderConstNamespaceUri(p);
            if equals(ns, b"http://www.w3.org/2001/XInclude") ||
                [b"include".as_slice(), b"import", b"redefine", b"override"].iter().any(|v| equals(name, v)) {
                return Err(SchemaError::UnsupportedXml);
            }
            if !root {
                root = true;
                if let Some(expected) = namespace {
                    if !equals(name, b"schema") || !equals(ns, XSD_NS) { return Err(SchemaError::InvalidSchema); }
                    let found = xmlTextReaderMoveToAttribute(p, c"targetNamespace".as_ptr().cast());
                    let matches = match found {
                        0 => expected.is_empty(),
                        1 => equals(xmlTextReaderConstValue(p), expected.as_bytes()),
                        _ => false,
                    };
                    if found == 1 { xmlTextReaderMoveToElement(p); }
                    if !matches { return Err(SchemaError::WrongNamespace); }
                }
            }
        }
        if !root { return Err(SchemaError::MalformedXml); }
    }
    Ok(())
}

#[cfg(test)]
fn preflight(xml: &str, namespace: Option<&str>) -> Result<(), SchemaError> {
    let _guard = native_guard()?;
    preflight_locked(xml, namespace)
}

fn document(xml: &str) -> Result<Owned, SchemaError> {
    // SAFETY: preflight has checked the input, length and external-reference subset.
    unsafe { Owned::new(xmlReadMemory(xml.as_ptr().cast(), xml.len() as c_int, ptr::null(), c"UTF-8".as_ptr(), OPTIONS), xmlFreeDoc, SchemaError::MalformedXml) }
}

fn compile(xsd: &str) -> Result<Owned, SchemaError> {
    // SAFETY: source stays alive through parsing; native schema owns its parsed tree.
    unsafe {
        let ctx = Owned::new(xmlSchemaNewMemParserCtxt(xsd.as_ptr().cast(), xsd.len() as c_int), xmlSchemaFreeParserCtxt, SchemaError::Backend)?;
        Owned::new(xmlSchemaParse(ctx.ptr()), xmlSchemaFree, SchemaError::InvalidSchema)
    }
}

/// Stores bounded, independently compiled schema sources by namespace.
/// No external resolution, shared global error handlers or raw host pointers.
#[derive(Default)]
pub struct SchemaCache { schemas: BTreeMap<String, String>, bytes: usize }
impl SchemaCache {
    pub fn len(&self) -> usize { self.schemas.len() }
    pub fn is_empty(&self) -> bool { self.schemas.is_empty() }
    pub fn get(&self, namespace: &str) -> Option<&str> { self.schemas.get(namespace).map(String::as_str) }
    pub fn namespaces(&self) -> impl Iterator<Item = &str> { self.schemas.keys().map(String::as_str) }
    pub fn remove(&mut self, namespace: &str) -> bool {
        if let Some(old) = self.schemas.remove(namespace) {
            self.bytes -= old.len() + namespace.len(); true
        } else { false }
    }
    pub fn add(&mut self, namespace: &str, xsd: &str) -> Result<(), SchemaError> {
        if namespace.len() > 4096 || xsd.len() > MAX_BYTES { return Err(SchemaError::Limit); }
        let old = self.schemas.get(namespace);
        if old.is_none() && self.len() >= MAX_SCHEMAS { return Err(SchemaError::Limit); }
        let total = self.bytes - old.map_or(0, |s| s.len() + namespace.len()) + xsd.len() + namespace.len();
        if total > MAX_TOTAL { return Err(SchemaError::Limit); }
        let _guard = native_guard()?;
        preflight_locked(xsd, Some(namespace))?;
        let _schema = compile(xsd)?;
        // Only publish after successful compilation; failed replacement is atomic.
        self.schemas.insert(namespace.to_owned(), xsd.to_owned());
        self.bytes = total;
        Ok(())
    }
    pub fn validate(&self, namespace: &str, xml: &str) -> Result<(), SchemaError> {
        let xsd = self.get(namespace).ok_or(SchemaError::MissingSchema)?;
        let _guard = native_guard()?;
        preflight_locked(xml, None)?;
        let schema = compile(xsd)?;
        let instance = document(xml)?;
        // SAFETY: schema, validation context and document live through validation.
        let result = unsafe {
            let ctx = Owned::new(xmlSchemaNewValidCtxt(schema.ptr()), xmlSchemaFreeValidCtxt, SchemaError::Backend)?;
            xmlSchemaValidateDoc(ctx.ptr(), instance.ptr())
        };
        match result { 0 => Ok(()), n if n > 0 => Err(SchemaError::InvalidDocument), _ => Err(SchemaError::Backend) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SCHEMA: &str = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:fixture"><xs:element name="count" type="xs:int"/></xs:schema>"#;
    #[test]
    fn real_validation_and_namespace() {
        let mut c = SchemaCache::default();
        c.add("urn:fixture", SCHEMA).unwrap();
        assert_eq!(c.validate("urn:fixture", r#"<count xmlns="urn:fixture">42</count>"#), Ok(()));
        assert_eq!(c.validate("urn:fixture", r#"<count xmlns="urn:fixture">bad</count>"#), Err(SchemaError::InvalidDocument));
        assert_eq!(c.validate("urn:fixture", "<count>42</count>"), Err(SchemaError::InvalidDocument));
        assert_eq!(c.validate("missing", "<a/>"), Err(SchemaError::MissingSchema));
    }
    #[test]
    fn replacement_is_atomic_and_removal_reclaims() {
        let mut c = SchemaCache::default();
        c.add("urn:fixture", SCHEMA).unwrap();
        assert_eq!(c.add("urn:fixture", &SCHEMA.replace("xs:int", "xs:unknown")), Err(SchemaError::InvalidSchema));
        assert_eq!(c.get("urn:fixture"), Some(SCHEMA));
        assert_eq!(c.add("urn:other", SCHEMA), Err(SchemaError::WrongNamespace));
        assert_eq!(c.namespaces().collect::<Vec<_>>(), vec!["urn:fixture"]);
        assert!(c.remove("urn:fixture"));
        assert_eq!(c.bytes, 0);
        assert!(c.is_empty());
        assert!(!c.remove("urn:fixture"));
    }
    #[test]
    fn rejects_external_references_and_bad_input() {
        let mut c = SchemaCache::default();
        for xml in ["<!DOCTYPE x SYSTEM 'file:///tmp/test'><x/>", "<?xml version='1.0'?><x/>", r#"<x xmlns:xi="http://www.w3.org/2001/XInclude"><xi:include href="file:///tmp/test"/></x>"#, r#"<x schemaLocation="file:///tmp/test"/>"#] {
            assert_eq!(preflight(xml, None), Err(SchemaError::UnsupportedXml));
        }
        let external = SCHEMA.replace("<xs:element", "<xs:import namespace='urn:other'/><xs:element");
        assert_eq!(c.add("urn:fixture", &external), Err(SchemaError::UnsupportedXml));
        assert_eq!(preflight("<x>", None), Err(SchemaError::MalformedXml));
        assert_eq!(preflight(&"x".repeat(MAX_BYTES + 1), None), Err(SchemaError::Limit));
        assert!(c.is_empty());
    }
    #[test]
    fn parallel_independent_caches() {
        let threads: Vec<_> = (0..4).map(|_| std::thread::spawn(|| {
            for _ in 0..8 {
                let mut cache = SchemaCache::default();
                cache.add("urn:fixture", SCHEMA).unwrap();
                assert_eq!(cache.validate("urn:fixture", r#"<count xmlns="urn:fixture">42</count>"#), Ok(()));
            }
        })).collect();
        for thread in threads { thread.join().unwrap(); }
    }
    #[test]
    fn entry_budget_and_replacement() {
        let mut c = SchemaCache::default();
        for n in 0..MAX_SCHEMAS {
            let ns = format!("urn:fixture{n}");
            c.add(&ns, &SCHEMA.replace("urn:fixture", &ns)).unwrap();
        }
        assert_eq!(c.add("urn:fixture", SCHEMA), Err(SchemaError::Limit));
        assert!(c.remove("urn:fixture0"));
        assert_eq!(c.add("urn:fixture", SCHEMA), Ok(()));
    }
}

/// A bounded, read-only element tree. Text and attributes remain in the
/// original XML source; this is not a mutable DOM or an MSXML interface.
#[derive(Debug, PartialEq, Eq)]
pub struct XmlElement {
    pub parent: Option<usize>,
    pub local_name: String,
    pub namespace: String,
}
pub struct XmlDocument {
    source: String,
    elements: Vec<XmlElement>,
}
impl XmlDocument {
    pub fn source(&self) -> &str { &self.source }
    pub fn elements(&self) -> &[XmlElement] { &self.elements }
    pub fn parse(xml: &str) -> Result<Self, SchemaError> {
        let _guard = native_guard()?;
        preflight_locked(xml,None)?;
        let mut elements = Vec::new();
        let mut ancestors = Vec::new();
        let mut bytes = xml.len();
        // Reader and all borrowed native strings remain scoped to the lock.
        unsafe {
            let reader = Owned::new(xmlReaderForMemory(xml.as_ptr().cast(),xml.len() as c_int,ptr::null(),c"UTF-8".as_ptr(),OPTIONS),xmlFreeTextReader,SchemaError::MalformedXml)?;
            loop {
                match xmlTextReaderRead(reader.ptr()) {
                    0 => break, 1 => (), _ => return Err(SchemaError::MalformedXml),
                }
                if xmlTextReaderNodeType(reader.ptr()) != 1 { continue; }
                let depth = usize::try_from(xmlTextReaderDepth(reader.ptr())).map_err(|_|SchemaError::MalformedXml)?;
                if depth > MAX_DEPTH as usize || depth > ancestors.len() || elements.len() >= MAX_NODES { return Err(SchemaError::Limit); }
                ancestors.truncate(depth);
                let copy = |p: *const c_char| -> Result<String,SchemaError> {
                    if p.is_null() { return Ok(String::new()); }
                    CStr::from_ptr(p).to_str().map(str::to_owned).map_err(|_|SchemaError::MalformedXml)
                };
                let local_name = copy(xmlTextReaderConstLocalName(reader.ptr()))?;
                let namespace = copy(xmlTextReaderConstNamespaceUri(reader.ptr()))?;
                bytes = bytes.checked_add(local_name.len()).and_then(|v|v.checked_add(namespace.len())).ok_or(SchemaError::Limit)?;
                if bytes > MAX_TOTAL || local_name.is_empty() { return Err(SchemaError::Limit); }
                let parent = ancestors.last().copied();
                ancestors.push(elements.len());
                elements.push(XmlElement { parent,local_name,namespace });
            }
        }
        if elements.is_empty() { return Err(SchemaError::MalformedXml); }
        Ok(Self {source:xml.to_owned(),elements})
    }
}

#[cfg(test)]
mod document_tests {
    use super::*;
    #[test]
    fn phoenix_xliv_xlv_element_tree() {
        let doc=XmlDocument::parse(r#"<r xmlns="urn:r"><a/><b><x:c xmlns:x="urn:x"/></b><d/></r>"#).unwrap();
        assert_eq!(doc.elements().iter().map(|e|(e.local_name.as_str(),e.parent)).collect::<Vec<_>>(),vec![("r",None),("a",Some(0)),("b",Some(0)),("c",Some(2)),("d",Some(0))]);
        assert_eq!(doc.elements()[3].namespace,"urn:x");
        assert!(matches!(XmlDocument::parse("<r>"),Err(SchemaError::MalformedXml)));
        assert!(matches!(XmlDocument::parse("<!DOCTYPE r SYSTEM 'file:///tmp/no'><r/>"),Err(SchemaError::UnsupportedXml)));
    }
}
