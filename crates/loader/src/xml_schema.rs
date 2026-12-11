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
    fn xmlReaderForMemory(
        buf: *const c_char,
        size: c_int,
        url: *const c_char,
        enc: *const c_char,
        options: c_int,
    ) -> *mut c_void;
    fn xmlFreeTextReader(reader: *mut c_void);
    fn xmlTextReaderRead(reader: *mut c_void) -> c_int;
    fn xmlTextReaderNodeType(reader: *mut c_void) -> c_int;
    fn xmlTextReaderDepth(reader: *mut c_void) -> c_int;
    fn xmlTextReaderConstLocalName(reader: *mut c_void) -> *const c_char;
    fn xmlTextReaderConstName(reader: *mut c_void) -> *const c_char;
    fn xmlTextReaderMoveToFirstAttribute(reader: *mut c_void) -> c_int;
    fn xmlTextReaderMoveToNextAttribute(reader: *mut c_void) -> c_int;
    fn xmlTextReaderIsEmptyElement(reader: *mut c_void) -> c_int;
    fn xmlTextReaderIsNamespaceDecl(reader: *mut c_void) -> c_int;
    fn xmlTextReaderConstNamespaceUri(reader: *mut c_void) -> *const c_char;
    fn xmlTextReaderConstValue(reader: *mut c_void) -> *const c_char;
    fn xmlTextReaderMoveToAttribute(reader: *mut c_void, name: *const u8) -> c_int;
    fn xmlTextReaderMoveToElement(reader: *mut c_void) -> c_int;
    fn xmlReadMemory(
        buf: *const c_char,
        size: c_int,
        url: *const c_char,
        enc: *const c_char,
        options: c_int,
    ) -> *mut c_void;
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
    Limit,
    UnsupportedXml,
    MalformedXml,
    WrongNamespace,
    InvalidSchema,
    MissingSchema,
    InvalidDocument,
    Backend,
}

// Each handle is local to one operation and freed by its matching destructor.
struct Owned(NonNull<c_void>, unsafe extern "C" fn(*mut c_void));
impl Owned {
    fn new(
        p: *mut c_void,
        free: unsafe extern "C" fn(*mut c_void),
        error: SchemaError,
    ) -> Result<Self, SchemaError> {
        NonNull::new(p).map(|p| Self(p, free)).ok_or(error)
    }
    fn ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }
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
    if xml.len() > MAX_BYTES {
        return Err(SchemaError::Limit);
    }
    // Conservative subset: UTF-8 without declarations, DTDs, PIs, CDATA or
    // comments. Refuse schema-location hints and XSD composition (below).
    // NONET alone does not forbid local file loading.
    if xml.contains(['\0', '\u{feff}'])
        || xml.contains("<!")
        || xml.contains("<?")
        || xml.contains("schemaLocation")
        || xml.contains("noNamespaceSchemaLocation")
    {
        return Err(SchemaError::UnsupportedXml);
    }
    // SAFETY: input remains alive until the reader is freed; size is bounded.
    unsafe {
        let reader = Owned::new(
            xmlReaderForMemory(
                xml.as_ptr().cast(),
                xml.len() as c_int,
                ptr::null(),
                c"UTF-8".as_ptr(),
                OPTIONS,
            ),
            xmlFreeTextReader,
            SchemaError::MalformedXml,
        )?;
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
            if nodes > MAX_NODES || xmlTextReaderDepth(p) > MAX_DEPTH {
                return Err(SchemaError::Limit);
            }
            if xmlTextReaderNodeType(p) != 1 {
                continue;
            }
            let name = xmlTextReaderConstLocalName(p);
            let ns = xmlTextReaderConstNamespaceUri(p);
            if equals(ns, b"http://www.w3.org/2001/XInclude")
                || [b"include".as_slice(), b"import", b"redefine", b"override"]
                    .iter()
                    .any(|v| equals(name, v))
            {
                return Err(SchemaError::UnsupportedXml);
            }
            if !root {
                root = true;
                if let Some(expected) = namespace {
                    if !equals(name, b"schema") || !equals(ns, XSD_NS) {
                        return Err(SchemaError::InvalidSchema);
                    }
                    let found = xmlTextReaderMoveToAttribute(p, c"targetNamespace".as_ptr().cast());
                    let matches = match found {
                        0 => expected.is_empty(),
                        1 => equals(xmlTextReaderConstValue(p), expected.as_bytes()),
                        _ => false,
                    };
                    if found == 1 {
                        xmlTextReaderMoveToElement(p);
                    }
                    if !matches {
                        return Err(SchemaError::WrongNamespace);
                    }
                }
            }
        }
        if !root {
            return Err(SchemaError::MalformedXml);
        }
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
    unsafe {
        Owned::new(
            xmlReadMemory(
                xml.as_ptr().cast(),
                xml.len() as c_int,
                ptr::null(),
                c"UTF-8".as_ptr(),
                OPTIONS,
            ),
            xmlFreeDoc,
            SchemaError::MalformedXml,
        )
    }
}

fn compile(xsd: &str) -> Result<Owned, SchemaError> {
    // SAFETY: source stays alive through parsing; native schema owns its parsed tree.
    unsafe {
        let ctx = Owned::new(
            xmlSchemaNewMemParserCtxt(xsd.as_ptr().cast(), xsd.len() as c_int),
            xmlSchemaFreeParserCtxt,
            SchemaError::Backend,
        )?;
        Owned::new(
            xmlSchemaParse(ctx.ptr()),
            xmlSchemaFree,
            SchemaError::InvalidSchema,
        )
    }
}

/// Stores bounded, independently compiled schema sources by namespace.
/// No external resolution, shared global error handlers or raw host pointers.
#[derive(Default)]
pub struct SchemaCache {
    schemas: BTreeMap<String, String>,
    bytes: usize,
}
impl SchemaCache {
    pub fn len(&self) -> usize {
        self.schemas.len()
    }
    pub fn is_empty(&self) -> bool {
        self.schemas.is_empty()
    }
    pub fn get(&self, namespace: &str) -> Option<&str> {
        self.schemas.get(namespace).map(String::as_str)
    }
    pub fn namespaces(&self) -> impl Iterator<Item = &str> {
        self.schemas.keys().map(String::as_str)
    }
    pub fn remove(&mut self, namespace: &str) -> bool {
        if let Some(old) = self.schemas.remove(namespace) {
            self.bytes -= old.len() + namespace.len();
            true
        } else {
            false
        }
    }
    pub fn add(&mut self, namespace: &str, xsd: &str) -> Result<(), SchemaError> {
        if namespace.len() > 4096 || xsd.len() > MAX_BYTES {
            return Err(SchemaError::Limit);
        }
        let old = self.schemas.get(namespace);
        if old.is_none() && self.len() >= MAX_SCHEMAS {
            return Err(SchemaError::Limit);
        }
        let total =
            self.bytes - old.map_or(0, |s| s.len() + namespace.len()) + xsd.len() + namespace.len();
        if total > MAX_TOTAL {
            return Err(SchemaError::Limit);
        }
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
            let ctx = Owned::new(
                xmlSchemaNewValidCtxt(schema.ptr()),
                xmlSchemaFreeValidCtxt,
                SchemaError::Backend,
            )?;
            xmlSchemaValidateDoc(ctx.ptr(), instance.ptr())
        };
        match result {
            0 => Ok(()),
            n if n > 0 => Err(SchemaError::InvalidDocument),
            _ => Err(SchemaError::Backend),
        }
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
        assert_eq!(
            c.validate("urn:fixture", r#"<count xmlns="urn:fixture">42</count>"#),
            Ok(())
        );
        assert_eq!(
            c.validate("urn:fixture", r#"<count xmlns="urn:fixture">bad</count>"#),
            Err(SchemaError::InvalidDocument)
        );
        assert_eq!(
            c.validate("urn:fixture", "<count>42</count>"),
            Err(SchemaError::InvalidDocument)
        );
        assert_eq!(
            c.validate("missing", "<a/>"),
            Err(SchemaError::MissingSchema)
        );
    }
    #[test]
    fn replacement_is_atomic_and_removal_reclaims() {
        let mut c = SchemaCache::default();
        c.add("urn:fixture", SCHEMA).unwrap();
        assert_eq!(
            c.add("urn:fixture", &SCHEMA.replace("xs:int", "xs:unknown")),
            Err(SchemaError::InvalidSchema)
        );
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
        for xml in [
            "<!DOCTYPE x SYSTEM 'file:///tmp/test'><x/>",
            "<?xml version='1.0'?><x/>",
            r#"<x xmlns:xi="http://www.w3.org/2001/XInclude"><xi:include href="file:///tmp/test"/></x>"#,
            r#"<x schemaLocation="file:///tmp/test"/>"#,
        ] {
            assert_eq!(preflight(xml, None), Err(SchemaError::UnsupportedXml));
        }
        let external = SCHEMA.replace(
            "<xs:element",
            "<xs:import namespace='urn:other'/><xs:element",
        );
        assert_eq!(
            c.add("urn:fixture", &external),
            Err(SchemaError::UnsupportedXml)
        );
        assert_eq!(preflight("<x>", None), Err(SchemaError::MalformedXml));
        assert_eq!(
            preflight(&"x".repeat(MAX_BYTES + 1), None),
            Err(SchemaError::Limit)
        );
        assert!(c.is_empty());
    }
    #[test]
    fn parallel_independent_caches() {
        let threads: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..8 {
                        let mut cache = SchemaCache::default();
                        cache.add("urn:fixture", SCHEMA).unwrap();
                        assert_eq!(
                            cache.validate(
                                "urn:fixture",
                                r#"<count xmlns="urn:fixture">42</count>"#
                            ),
                            Ok(())
                        );
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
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

/// Owned, bounded XML tree for the original document fixture. No native
/// pointers escape parsing and no external document resolution is enabled.
#[derive(Debug, PartialEq, Eq)]
pub struct XmlAttribute {
    pub qualified_name: String,
    pub local_name: String,
    pub namespace: String,
    pub value: String,
    pub namespace_declaration: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub struct XmlElement {
    pub parent: Option<usize>,
    pub local_name: String,
    pub namespace: String,
    pub qualified_name: String,
    pub attributes: Vec<XmlAttribute>,
    pub direct_text: String,
}
#[derive(Debug)]
enum XmlEvent {
    Start(usize),
    Text(String),
    End(usize),
}
#[derive(Debug)]
pub struct XmlDocument {
    source: String,
    elements: Vec<XmlElement>,
    events: Vec<XmlEvent>,
}
fn charge(bytes: &mut usize, amount: usize) -> Result<(), SchemaError> {
    *bytes = bytes.checked_add(amount).ok_or(SchemaError::Limit)?;
    if *bytes > MAX_TOTAL {
        return Err(SchemaError::Limit);
    }
    Ok(())
}
// Escape text/attribute data, preserving whitespace through XML normalization.
fn escape_xml(out: &mut String, text: &str) -> Result<(), SchemaError> {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            '\n' => out.push_str("&#10;"),
            '\t' => out.push_str("&#9;"),
            _ => out.push(c),
        }
        if out.len() > MAX_BYTES {
            return Err(SchemaError::Limit);
        }
    }
    Ok(())
}
impl XmlDocument {
    pub fn source(&self) -> &str {
        &self.source
    }
    pub fn elements(&self) -> &[XmlElement] {
        &self.elements
    }
    /// Expanded-name matching in document order; this is not XPath.
    pub fn find_elements(&self, namespace: &str, local_name: &str) -> Vec<usize> {
        self.elements
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                (e.namespace == namespace && e.local_name == local_name).then_some(i)
            })
            .collect()
    }
    pub fn children(&self, parent: usize) -> impl Iterator<Item = usize> + '_ {
        self.elements
            .iter()
            .enumerate()
            .filter_map(move |(i, e)| (e.parent == Some(parent)).then_some(i))
    }
    pub fn attribute(&self, index: usize, namespace: &str, name: &str) -> Option<&str> {
        self.elements
            .get(index)?
            .attributes
            .iter()
            .find(|a| !a.namespace_declaration && a.namespace == namespace && a.local_name == name)
            .map(|a| a.value.as_str())
    }
    /// Restricted mutation: replace one leaf's text. Reparse before publishing;
    /// invalid text, non-leaf targets or size-limit failures leave self unchanged.
    /// Lexical formatting may change, but element/attribute namespaces are kept.
    pub fn replace_leaf_text(&mut self, index: usize, text: &str) -> Result<(), SchemaError> {
        if index >= self.elements.len() || self.children(index).next().is_some() {
            return Err(SchemaError::UnsupportedXml);
        }
        if text.len() > MAX_BYTES {
            return Err(SchemaError::Limit);
        }
        let mut out = String::new();
        let mut active = Vec::new();
        for event in &self.events {
            match event {
                XmlEvent::Start(i) => {
                    let e = &self.elements[*i];
                    out.push('<');
                    out.push_str(&e.qualified_name);
                    for a in &e.attributes {
                        out.push(' ');
                        out.push_str(&a.qualified_name);
                        out.push_str("=\"");
                        escape_xml(&mut out, &a.value)?;
                        out.push('"');
                    }
                    out.push('>');
                    active.push(*i);
                    if *i == index {
                        escape_xml(&mut out, text)?;
                    }
                }
                XmlEvent::Text(value) => {
                    if active.last().copied() != Some(index) {
                        escape_xml(&mut out, value)?;
                    }
                }
                XmlEvent::End(i) => {
                    if active.pop() != Some(*i) {
                        return Err(SchemaError::Backend);
                    }
                    out.push_str("</");
                    out.push_str(&self.elements[*i].qualified_name);
                    out.push('>');
                }
            }
            if out.len() > MAX_BYTES {
                return Err(SchemaError::Limit);
            }
        }
        if !active.is_empty() {
            return Err(SchemaError::Backend);
        }
        let next = Self::parse(&out)?;
        *self = next;
        Ok(())
    }
    pub fn parse(xml: &str) -> Result<Self, SchemaError> {
        let _guard = native_guard()?;
        preflight_locked(xml, None)?;
        let mut elements: Vec<XmlElement> = Vec::new();
        let mut ancestors: Vec<usize> = Vec::new();
        let mut events = Vec::new();
        let mut bytes = xml.len();
        // Borrowed libxml2 strings are copied before the reader advances.
        unsafe {
            let reader = Owned::new(
                xmlReaderForMemory(
                    xml.as_ptr().cast(),
                    xml.len() as c_int,
                    ptr::null(),
                    c"UTF-8".as_ptr(),
                    OPTIONS,
                ),
                xmlFreeTextReader,
                SchemaError::MalformedXml,
            )?;
            let p = reader.ptr();
            let copy = |v: *const c_char| -> Result<String, SchemaError> {
                if v.is_null() {
                    return Ok(String::new());
                }
                CStr::from_ptr(v)
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|_| SchemaError::MalformedXml)
            };
            loop {
                match xmlTextReaderRead(p) {
                    0 => break,
                    1 => (),
                    _ => return Err(SchemaError::MalformedXml),
                }
                match xmlTextReaderNodeType(p) {
                    1 => {
                        let depth = usize::try_from(xmlTextReaderDepth(p))
                            .map_err(|_| SchemaError::MalformedXml)?;
                        if depth > MAX_DEPTH as usize
                            || depth != ancestors.len()
                            || elements.len() >= MAX_NODES
                        {
                            return Err(SchemaError::Limit);
                        }
                        let local_name = copy(xmlTextReaderConstLocalName(p))?;
                        let namespace = copy(xmlTextReaderConstNamespaceUri(p))?;
                        let qualified_name = copy(xmlTextReaderConstName(p))?;
                        charge(
                            &mut bytes,
                            local_name.len() + namespace.len() + qualified_name.len(),
                        )?;
                        let empty = xmlTextReaderIsEmptyElement(p);
                        if empty < 0 {
                            return Err(SchemaError::MalformedXml);
                        }
                        let mut attributes = Vec::new();
                        let mut attr = xmlTextReaderMoveToFirstAttribute(p);
                        while attr == 1 {
                            if attributes.len() >= 256 {
                                return Err(SchemaError::Limit);
                            }
                            let a = XmlAttribute {
                                qualified_name: copy(xmlTextReaderConstName(p))?,
                                local_name: copy(xmlTextReaderConstLocalName(p))?,
                                namespace: copy(xmlTextReaderConstNamespaceUri(p))?,
                                value: copy(xmlTextReaderConstValue(p))?,
                                namespace_declaration: xmlTextReaderIsNamespaceDecl(p) == 1,
                            };
                            charge(
                                &mut bytes,
                                a.qualified_name.len()
                                    + a.local_name.len()
                                    + a.namespace.len()
                                    + a.value.len()
                                    + 64,
                            )?;
                            attributes.push(a);
                            attr = xmlTextReaderMoveToNextAttribute(p);
                        }
                        if attr < 0 {
                            return Err(SchemaError::MalformedXml);
                        }
                        if !attributes.is_empty() && xmlTextReaderMoveToElement(p) != 1 {
                            return Err(SchemaError::MalformedXml);
                        }
                        let i = elements.len();
                        elements.push(XmlElement {
                            parent: ancestors.last().copied(),
                            local_name,
                            namespace,
                            qualified_name,
                            attributes,
                            direct_text: String::new(),
                        });
                        events.push(XmlEvent::Start(i));
                        if empty == 1 {
                            events.push(XmlEvent::End(i));
                        } else {
                            ancestors.push(i);
                        }
                    }
                    3 | 13 | 14 => {
                        let value = copy(xmlTextReaderConstValue(p))?;
                        charge(
                            &mut bytes,
                            value.len().checked_mul(2).ok_or(SchemaError::Limit)?,
                        )?;
                        if let Some(&i) = ancestors.last() {
                            elements[i].direct_text.push_str(&value);
                            events.push(XmlEvent::Text(value));
                        }
                    }
                    15 => {
                        let i = ancestors.pop().ok_or(SchemaError::MalformedXml)?;
                        events.push(XmlEvent::End(i));
                    }
                    // The preflight subset excludes comments, DTDs, CDATA and PIs.
                    _ => return Err(SchemaError::UnsupportedXml),
                }
                if events.len() > 2 * MAX_NODES {
                    return Err(SchemaError::Limit);
                }
            }
        }
        if elements.is_empty() || !ancestors.is_empty() {
            return Err(SchemaError::MalformedXml);
        }
        Ok(Self {
            source: xml.to_owned(),
            elements,
            events,
        })
    }
}

#[cfg(test)]
mod document_tests {
    use super::*;
    #[test]
    fn phoenix_xliv_xlv_element_tree() {
        let doc =
            XmlDocument::parse(r#"<r xmlns="urn:r"><a/><b><x:c xmlns:x="urn:x"/></b><d/></r>"#)
                .unwrap();
        assert_eq!(
            doc.elements()
                .iter()
                .map(|e| (e.local_name.as_str(), e.parent))
                .collect::<Vec<_>>(),
            vec![
                ("r", None),
                ("a", Some(0)),
                ("b", Some(0)),
                ("c", Some(2)),
                ("d", Some(0))
            ]
        );
        assert_eq!(doc.elements()[3].namespace, "urn:x");
        assert!(matches!(
            XmlDocument::parse("<r>"),
            Err(SchemaError::MalformedXml)
        ));
        assert!(matches!(
            XmlDocument::parse("<!DOCTYPE r SYSTEM 'file:///tmp/no'><r/>"),
            Err(SchemaError::UnsupportedXml)
        ));
    }
    #[test]
    fn phoenix_xlvi_li_attributes_and_mixed_text() {
        let d=XmlDocument::parse(r#"<r xmlns="urn:r" xmlns:p="urn:p" id="a&amp;b">before<p:c p:key="v"/>after<c>hello</c></r>"#).unwrap();
        assert_eq!(d.find_elements("urn:p", "c"), vec![1]);
        assert_eq!(d.find_elements("urn:r", "c"), vec![2]);
        assert_eq!(d.children(0).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(d.attribute(0, "", "id"), Some("a&b"));
        assert_eq!(d.attribute(1, "urn:p", "key"), Some("v"));
        assert_eq!(d.elements()[0].direct_text, "beforeafter");
        assert_eq!(d.elements()[2].direct_text, "hello");
    }
    #[test]
    fn phoenix_xlvi_li_atomic_mutation_and_namespace_preservation() {
        let mut d =
            XmlDocument::parse(r#"<r xmlns="urn:r" xmlns:p="urn:p">a<p:c p:x="a&#9;b"/>z</r>"#)
                .unwrap();
        d.replace_leaf_text(1, "<&\r\n").unwrap();
        assert_eq!(d.elements()[1].direct_text, "<&\r\n");
        assert_eq!(d.elements()[1].namespace, "urn:p");
        assert_eq!(d.attribute(1, "urn:p", "x"), Some("a\tb"));
        assert_eq!(d.elements()[0].direct_text, "az");
        let snapshot = d.source().to_owned();
        assert!(d.replace_leaf_text(0, "no").is_err());
        assert!(d.replace_leaf_text(1, "\0").is_err());
        assert!(d.replace_leaf_text(1, &"x".repeat(MAX_BYTES + 1)).is_err());
        assert_eq!(d.source(), snapshot);
    }
    #[test]
    fn phoenix_xlvi_li_mutated_document_revalidates() {
        let mut c = SchemaCache::default();
        c.add("urn:t",r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:t"><xs:element name="n" type="xs:int"/></xs:schema>"#).unwrap();
        let mut d = XmlDocument::parse(r#"<n xmlns="urn:t">42</n>"#).unwrap();
        assert_eq!(c.validate("urn:t", d.source()), Ok(()));
        d.replace_leaf_text(0, "bad").unwrap();
        assert_eq!(
            c.validate("urn:t", d.source()),
            Err(SchemaError::InvalidDocument)
        );
        d.replace_leaf_text(0, "7").unwrap();
        assert_eq!(c.validate("urn:t", d.source()), Ok(()));
    }
}

/// Scalar XPath 1.0 conversions for bounded, in-memory authored documents.
/// No extension functions, variables, external documents, or native pointers
/// are exposed. This is not the full MSXML XPath or DOM-node API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XPathKind {
    Boolean,
    Number,
    String,
}
#[derive(Debug, PartialEq)]
pub enum XPathValue {
    Boolean(bool),
    Number(f64),
    String(String),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XPathError {
    Limit,
    Unsupported,
    InvalidExpression,
    InvalidNamespace,
    Backend,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XmlDiagnostic {
    pub error: SchemaError,
    /// Best-effort parser position, not necessarily the offending token.
    pub line: Option<u32>,
    pub column: Option<u32>,
}

#[link(name = "xml2")]
unsafe extern "C" {
    fn xmlXPathNewContext(doc: *mut c_void) -> *mut c_void;
    fn xmlXPathFreeContext(ctx: *mut c_void);
    fn xmlXPathRegisterNs(ctx: *mut c_void, prefix: *const u8, uri: *const u8) -> c_int;
    fn xmlXPathEvalExpression(expr: *const u8, ctx: *mut c_void) -> *mut c_void;
    fn xmlXPathFreeObject(obj: *mut c_void);
    fn xmlXPathCastToBoolean(obj: *mut c_void) -> c_int;
    fn xmlXPathCastToNumber(obj: *mut c_void) -> f64;
    fn xmlXPathCastToString(obj: *mut c_void) -> *mut c_void;
    // libxml2 exposes xmlFree as an allocator function-pointer variable.
    #[link_name = "xmlFree"]
    static XPATH_XML_FREE: Option<unsafe extern "C" fn(*mut c_void)>;
    fn xmlTextReaderGetParserLineNumber(reader: *mut c_void) -> c_int;
    fn xmlTextReaderGetParserColumnNumber(reader: *mut c_void) -> c_int;
}

fn xpath_preflight(expr: &str) -> Result<(), XPathError> {
    if expr.is_empty() || expr.len() > 512 {
        return Err(XPathError::Limit);
    }
    // Deliberately conservative: reject variables, unions, explicit axes and
    // non-core functions. Count path/predicate complexity outside literals.
    let mut quote = None;
    let mut path = 0;
    let mut predicates = 0;
    let mut calls = 0;
    let mut token = String::new();
    for ch in expr.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                token.clear();
            }
            '\0' | '$' | '|' => return Err(XPathError::Unsupported),
            '/' => {
                path += 1;
                token.clear();
            }
            '[' => {
                predicates += 1;
                token.clear();
            }
            '(' => {
                calls += 1;
                if !matches!(
                    token.as_str(),
                    "count"
                        | "string"
                        | "number"
                        | "boolean"
                        | "not"
                        | "true"
                        | "false"
                        | "text"
                        | "position"
                        | "last"
                        | "contains"
                        | "starts-with"
                        | "normalize-space"
                        | "local-name"
                        | "namespace-uri"
                ) {
                    return Err(XPathError::Unsupported);
                }
                token.clear();
            }
            c if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.') => {
                token.push(c);
                if token.ends_with("::") {
                    return Err(XPathError::Unsupported);
                }
            }
            c if c.is_ascii_whitespace() => {}
            _ => token.clear(),
        }
    }
    if quote.is_some() {
        return Err(XPathError::InvalidExpression);
    }
    if path > 12 || predicates > 3 || calls > 6 {
        return Err(XPathError::Limit);
    }
    // At most one descendant traversal. This check also rejects some harmless
    // literals; the subset intentionally favors predictable workloads.
    if expr.matches("//").count() > 1 {
        return Err(XPathError::Limit);
    }
    Ok(())
}

impl XmlDocument {
    pub fn xpath(
        &self,
        expr: &str,
        namespaces: &[(&str, &str)],
        kind: XPathKind,
    ) -> Result<XPathValue, XPathError> {
        xpath_preflight(expr)?;
        if self.source.len() > 128 * 1024 || self.elements.len() > 4096 || namespaces.len() > 16 {
            return Err(XPathError::Limit);
        }
        let expr = std::ffi::CString::new(expr).map_err(|_| XPathError::InvalidExpression)?;
        let _guard = native_guard().map_err(|_| XPathError::Backend)?;
        let doc = document(&self.source).map_err(|_| XPathError::Backend)?;
        // SAFETY: all native objects are local and released in reverse order;
        // document and context outlive the result. No external callbacks added.
        unsafe {
            let ctx = Owned::new(
                xmlXPathNewContext(doc.ptr()),
                xmlXPathFreeContext,
                SchemaError::Backend,
            )
            .map_err(|_| XPathError::Backend)?;
            let mut seen = std::collections::BTreeSet::new();
            for &(prefix, uri) in namespaces {
                let mut chars = prefix.chars();
                if prefix.len() > 64
                    || uri.is_empty()
                    || uri.len() > 4096
                    || !chars
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                    || prefix == "xmlns"
                    || !seen.insert(prefix)
                {
                    return Err(XPathError::InvalidNamespace);
                }
                let p = std::ffi::CString::new(prefix).map_err(|_| XPathError::InvalidNamespace)?;
                let u = std::ffi::CString::new(uri).map_err(|_| XPathError::InvalidNamespace)?;
                if xmlXPathRegisterNs(ctx.ptr(), p.as_ptr().cast(), u.as_ptr().cast()) != 0 {
                    return Err(XPathError::InvalidNamespace);
                }
            }
            let obj = Owned::new(
                xmlXPathEvalExpression(expr.as_ptr().cast(), ctx.ptr()),
                xmlXPathFreeObject,
                SchemaError::Backend,
            )
            .map_err(|_| XPathError::InvalidExpression)?;
            Ok(match kind {
                XPathKind::Boolean => XPathValue::Boolean(xmlXPathCastToBoolean(obj.ptr()) != 0),
                XPathKind::Number => XPathValue::Number(xmlXPathCastToNumber(obj.ptr())),
                XPathKind::String => {
                    let free = XPATH_XML_FREE.ok_or(XPathError::Backend)?;
                    let value =
                        Owned::new(xmlXPathCastToString(obj.ptr()), free, SchemaError::Backend)
                            .map_err(|_| XPathError::Backend)?;
                    let s = CStr::from_ptr(value.ptr().cast())
                        .to_str()
                        .map_err(|_| XPathError::Backend)?;
                    if s.len() > MAX_BYTES {
                        return Err(XPathError::Limit);
                    }
                    XPathValue::String(s.to_owned())
                }
            })
        }
    }

    /// Parse with best-effort line and column diagnostics. Rejected policies
    /// and size limits are not retried with a less restrictive parser.
    pub fn parse_detailed(xml: &str) -> Result<Self, XmlDiagnostic> {
        Self::parse(xml).map_err(|error| {
            let mut diag = XmlDiagnostic {
                error,
                line: None,
                column: None,
            };
            if error != SchemaError::MalformedXml {
                return diag;
            }
            let Ok(_guard) = native_guard() else {
                return diag;
            };
            // SAFETY: only retry input that passed the lexical/size checks,
            // using the same non-network reader options. No global handlers.
            unsafe {
                let Ok(reader) = Owned::new(
                    xmlReaderForMemory(
                        xml.as_ptr().cast(),
                        xml.len() as c_int,
                        ptr::null(),
                        c"UTF-8".as_ptr(),
                        OPTIONS,
                    ),
                    xmlFreeTextReader,
                    SchemaError::MalformedXml,
                ) else {
                    return diag;
                };
                for _ in 0..=MAX_NODES {
                    match xmlTextReaderRead(reader.ptr()) {
                        1 => (),
                        0 => break,
                        _ => {
                            diag.line =
                                u32::try_from(xmlTextReaderGetParserLineNumber(reader.ptr()))
                                    .ok()
                                    .filter(|n| *n > 0);
                            diag.column =
                                u32::try_from(xmlTextReaderGetParserColumnNumber(reader.ptr()))
                                    .ok()
                                    .filter(|n| *n > 0);
                            break;
                        }
                    }
                }
            }
            diag
        })
    }
}

#[cfg(test)]
mod xpath_tests {
    use super::*;
    #[test]
    fn phoenix_lii_xpath_namespaces_predicates_and_scalar_conversions() {
        let doc =
            XmlDocument::parse(r#"<r xmlns="urn:r"><n id="a">42</n><n id="b">7</n></r>"#).unwrap();
        let ns = [("p", "urn:r")];
        assert_eq!(
            doc.xpath("count(/p:r/p:n)", &ns, XPathKind::Number),
            Ok(XPathValue::Number(2.0))
        );
        assert_eq!(
            doc.xpath("/p:r/p:n[@id='b']", &ns, XPathKind::String),
            Ok(XPathValue::String("7".into()))
        );
        assert_eq!(
            doc.xpath("/p:r/p:n[@id='a']", &ns, XPathKind::Boolean),
            Ok(XPathValue::Boolean(true))
        );
        assert_eq!(
            doc.xpath("/p:r/p:n[@id='absent']", &ns, XPathKind::Boolean),
            Ok(XPathValue::Boolean(false))
        );
        assert_eq!(
            doc.xpath("/r/n", &[], XPathKind::Boolean),
            Ok(XPathValue::Boolean(false))
        );
        assert!(doc.xpath("/p:r/p:n", &[], XPathKind::String).is_err());
        assert!(
            doc.xpath("/p:r", &[("", "urn:r")], XPathKind::String)
                .is_err()
        );
        assert!(
            doc.xpath(
                "/p:r",
                &[("p", "urn:r"), ("p", "urn:other")],
                XPathKind::String
            )
            .is_err()
        );
    }
    #[test]
    fn phoenix_lii_xpath_refuses_unsupported_or_excessive_queries() {
        let doc = XmlDocument::parse("<r><a/></r>").unwrap();
        for expression in [
            "document('file:///tmp/no')",
            "$v",
            "/r|/a",
            "//a//b",
            "/r/child::a",
            "x:count(/r)",
            "count(/r[",
        ] {
            assert!(
                doc.xpath(expression, &[], XPathKind::Number).is_err(),
                "{expression}"
            );
        }
        assert!(doc.xpath(&"x".repeat(513), &[], XPathKind::String).is_err());
        let big = XmlDocument::parse(&format!("<r>{}</r>", "x".repeat(128 * 1024))).unwrap();
        assert_eq!(
            big.xpath("/r", &[], XPathKind::String),
            Err(XPathError::Limit)
        );
    }
    #[test]
    fn phoenix_lii_parse_diagnostics_and_policy() {
        let err = XmlDocument::parse_detailed("<r>\n<a></r>").unwrap_err();
        assert_eq!(err.error, SchemaError::MalformedXml);
        let policy =
            XmlDocument::parse_detailed("<!DOCTYPE r SYSTEM 'file:///tmp/no'><r/>").unwrap_err();
        assert_eq!(
            policy,
            XmlDiagnostic {
                error: SchemaError::UnsupportedXml,
                line: None,
                column: None
            }
        );
        assert!(XmlDocument::parse_detailed("<r/>").is_ok());
    }
}

/// Normalize already-decoded public DOM input into the strict in-memory subset.
/// Validate the original text first so removing comments cannot repair malformed XML.
pub(crate) fn public_xml_source(xml: &str) -> Result<String, SchemaError> {
    if xml.len() > MAX_BYTES {
        return Err(SchemaError::Limit);
    }
    if xml.contains('\0') || xml.contains("<!DOCTYPE") || xml.contains("<!ENTITY") {
        return Err(SchemaError::UnsupportedXml);
    }
    let xml = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    {
        let _guard = native_guard()?;
        // No DTD loading, entity substitution, XInclude or network resolution.
        let reader = unsafe {
            Owned::new(
                xmlReaderForMemory(
                    xml.as_ptr().cast(),
                    xml.len() as c_int,
                    ptr::null(),
                    c"UTF-8".as_ptr(),
                    OPTIONS,
                ),
                xmlFreeTextReader,
                SchemaError::MalformedXml,
            )?
        };
        let p = reader.ptr();
        let mut count = 0usize;
        loop {
            match unsafe { xmlTextReaderRead(p) } {
                0 => break,
                1 => (),
                _ => return Err(SchemaError::MalformedXml),
            }
            count += 1;
            if count > MAX_NODES || unsafe { xmlTextReaderDepth(p) } > MAX_DEPTH {
                return Err(SchemaError::Limit);
            }
            // CDATA, entity references, PIs and DTDs remain outside this subset.
            if matches!(unsafe { xmlTextReaderNodeType(p) }, 4 | 5 | 6 | 7 | 10 | 16) {
                return Err(SchemaError::UnsupportedXml);
            }
        }
    }
    let mut rest = xml;
    if rest
        .strip_prefix("<?xml")
        .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_whitespace()))
    {
        let end = rest.find("?>").ok_or(SchemaError::MalformedXml)?;
        rest = &rest[end + 2..];
    }
    let mut out = String::with_capacity(rest.len());
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 4..];
        let end = tail.find("-->").ok_or(SchemaError::MalformedXml)?;
        rest = &tail[end + 3..];
    }
    out.push_str(rest);
    // Preserve all of the existing security and resource-limit checks.
    let _guard = native_guard()?;
    preflight_locked(&out, None)?;
    Ok(out)
}

#[cfg(test)]
mod public_xml_lvii_tests {
    use super::*;
    #[test]
    fn declaration_bom_comments_and_real_schema() {
        let raw = concat!(
            "\u{feff}",
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<!-- header --><xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"><!-- body --><xs:element name="n" type="xs:int"/></xs:schema>"#
        );
        let source = public_xml_source(raw).unwrap();
        let doc = XmlDocument::parse(&source).unwrap();
        let mut cache = SchemaCache::default();
        cache.add("", doc.source()).unwrap();
        assert!(cache.validate("", "<n>12</n>").is_ok());
        assert!(cache.validate("", "<n>bad</n>").is_err());
    }
    #[test]
    fn normalization_does_not_repair_invalid_or_external_xml() {
        for source in [
            "<r a<!--x-->='b'/>",
            "<r><!-- bad--comment --></r>",
            "<!DOCTYPE r SYSTEM 'file:///tmp/no'><r/>",
            "<r>\0</r>",
            "<r><![CDATA[x]]></r>",
            "<?other x?><r/>",
            "<r schemaLocation='file:///tmp/no'/>",
        ] {
            assert!(public_xml_source(source).is_err(), "{source:?}");
        }
    }
    #[test]
    fn original_fixture_policy_is_unchanged() {
        assert!(XmlDocument::parse("<?xml version='1.0'?><r/>").is_err());
        assert!(XmlDocument::parse("<!-- x --><r/>").is_err());
    }
}

// Read-only events for the bounded public DOM snapshot. No native handles.
impl XmlDocument {
    pub(crate) fn lx_events(&self) -> impl Iterator<Item = (u8, usize, &str)> + '_ {
        self.events.iter().map(|event| match event {
            XmlEvent::Start(i) => (0, *i, ""),
            XmlEvent::Text(s) => (1, 0, s.as_str()),
            XmlEvent::End(i) => (2, *i, ""),
        })
    }
}
