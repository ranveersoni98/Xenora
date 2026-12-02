// SPDX-License-Identifier: GPL-3.0-or-later

//! A narrow reader for embedded, identity-only application manifests. The
//! assembly namespace, version and identity requirements come from Microsoft's
//! "Application manifests" documentation:
//! https://learn.microsoft.com/en-us/windows/win32/sbscs/application-manifests
//!
//! This is deliberately not a general XML or side-by-side assembly parser.
//! It accepts unprefixed assembly and assemblyIdentity elements, optional XML
//! declaration and comments, UTF-8 and BOM-marked UTF-16. Other elements,
//! namespaces, processing instructions, DTDs and entity references are refused.
//! No files, URLs, assemblies or other external references are resolved.

use std::borrow::Cow;
use std::collections::BTreeMap;

/// Xenora's resource-reading budget, not a Win32 manifest format constraint.
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const ASSEMBLY_NAMESPACE: &str = "urn:schemas-microsoft-com:asm.v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    TooLarge,
    InvalidEncoding,
    InvalidXml,
    UnsupportedXml,
    InvalidManifest,
    UnsupportedManifest,
}

/// Identity metadata only. Reading it does not resolve or activate assemblies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub name: String,
    pub version: [u16; 4],
    pub processor_architecture: Option<String>,
    pub language: Option<String>,
    pub public_key_token: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

fn decode(bytes: &[u8]) -> Result<(Cow<'_, str>, Encoding), ManifestError> {
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge);
    }
    let (text, encoding) = if let Some(payload) = bytes.strip_prefix(&[0xff, 0xfe]) {
        (
            decode_utf16(payload, u16::from_le_bytes)?,
            Encoding::Utf16Le,
        )
    } else if let Some(payload) = bytes.strip_prefix(&[0xfe, 0xff]) {
        (
            decode_utf16(payload, u16::from_be_bytes)?,
            Encoding::Utf16Be,
        )
    } else {
        let payload = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
        let text = std::str::from_utf8(payload).map_err(|_| ManifestError::InvalidEncoding)?;
        (Cow::Borrowed(text), Encoding::Utf8)
    };
    // XML 1.0 character range, including whitespace but excluding NUL, lone
    // surrogates (checked by UTF decoding), and noncharacters FFFE and FFFF.
    if text.chars().any(|ch| {
        !matches!(ch, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
    }) {
        return Err(ManifestError::InvalidXml);
    }
    Ok((text, encoding))
}

fn decode_utf16(
    bytes: &[u8],
    from_bytes: fn([u8; 2]) -> u16,
) -> Result<Cow<'_, str>, ManifestError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(ManifestError::InvalidEncoding);
    }
    let units: Vec<_> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| from_bytes(*pair))
        .collect();
    String::from_utf16(&units)
        .map(Cow::Owned)
        .map_err(|_| ManifestError::InvalidEncoding)
}

fn is_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

fn skip_space(input: &mut &str) -> bool {
    let trimmed = input.trim_start_matches(is_space);
    let skipped = trimmed.len() != input.len();
    *input = trimmed;
    skipped
}

fn consume(input: &mut &str, prefix: &str) -> bool {
    if let Some(rest) = input.strip_prefix(prefix) {
        *input = rest;
        true
    } else {
        false
    }
}

fn expect(input: &mut &str, prefix: &str) -> Result<(), ManifestError> {
    if consume(input, prefix) {
        Ok(())
    } else {
        Err(ManifestError::InvalidXml)
    }
}

fn skip_comments_and_space(input: &mut &str) -> Result<(), ManifestError> {
    loop {
        skip_space(input);
        if !consume(input, "<!--") {
            return Ok(());
        }
        let (body, rest) = input.split_once("-->").ok_or(ManifestError::InvalidXml)?;
        if body.contains("--") || body.ends_with('-') {
            return Err(ManifestError::InvalidXml);
        }
        *input = rest;
    }
}

fn name<'a>(input: &mut &'a str) -> Result<&'a str, ManifestError> {
    // The supported schema uses these ASCII unprefixed XML names only.
    let is_start = |c: char| c.is_ascii_alphabetic() || c == '_';
    if !input.starts_with(is_start) {
        return Err(ManifestError::InvalidXml);
    }
    let end = input
        .find(|c: char| !is_start(c) && !c.is_ascii_digit() && c != '-' && c != '.')
        .unwrap_or(input.len());
    let (name, rest) = input.split_at(end);
    *input = rest;
    Ok(name)
}

fn read_attribute<'a>(input: &mut &'a str) -> Result<(&'a str, &'a str), ManifestError> {
    let key = name(input)?;
    skip_space(input);
    expect(input, "=")?;
    skip_space(input);
    let quote = match input.as_bytes().first() {
        Some(b'\'') => '\'',
        Some(b'"') => '"',
        _ => return Err(ManifestError::InvalidXml),
    };
    *input = &input[1..];
    let (value, rest) = input.split_once(quote).ok_or(ManifestError::InvalidXml)?;
    if value.contains('&') {
        return Err(ManifestError::UnsupportedXml);
    }
    if value.contains('<') {
        return Err(ManifestError::InvalidXml);
    }
    // Reject attribute whitespace that would require XML normalization.
    if value.contains(['\t', '\r', '\n']) {
        return Err(ManifestError::UnsupportedXml);
    }
    *input = rest;
    Ok((key, value))
}

fn read_declaration(input: &mut &str, encoding: Encoding) -> Result<(), ManifestError> {
    if !consume(input, "<?xml") {
        return Ok(());
    }
    if !skip_space(input) || read_attribute(input)? != ("version", "1.0") {
        return Err(ManifestError::UnsupportedXml);
    }
    let mut seen_encoding = false;
    let mut seen_standalone = false;
    loop {
        let separated = skip_space(input);
        if consume(input, "?>") {
            return Ok(());
        }
        if !separated {
            return Err(ManifestError::InvalidXml);
        }
        match read_attribute(input)? {
            ("encoding", value) if !seen_encoding && !seen_standalone => {
                let matches = match encoding {
                    Encoding::Utf8 => value.eq_ignore_ascii_case("UTF-8"),
                    Encoding::Utf16Le => {
                        value.eq_ignore_ascii_case("UTF-16")
                            || value.eq_ignore_ascii_case("UTF-16LE")
                    }
                    Encoding::Utf16Be => {
                        value.eq_ignore_ascii_case("UTF-16")
                            || value.eq_ignore_ascii_case("UTF-16BE")
                    }
                };
                if !matches {
                    return Err(ManifestError::InvalidEncoding);
                }
                seen_encoding = true;
            }
            ("standalone", "yes" | "no") if !seen_standalone => seen_standalone = true,
            _ => return Err(ManifestError::UnsupportedXml),
        }
    }
}

fn read_element<'a>(
    input: &mut &'a str,
    expected: &str,
) -> Result<(BTreeMap<&'a str, &'a str>, bool), ManifestError> {
    if input.starts_with("<!") || input.starts_with("<?") {
        return Err(ManifestError::UnsupportedXml);
    }
    expect(input, "<")?;
    if name(input)? != expected {
        return Err(ManifestError::UnsupportedManifest);
    }
    let mut attributes = BTreeMap::new();
    loop {
        let separated = skip_space(input);
        if consume(input, "/>") {
            return Ok((attributes, true));
        }
        if consume(input, ">") {
            return Ok((attributes, false));
        }
        if !separated {
            return Err(ManifestError::InvalidXml);
        }
        let (key, value) = read_attribute(input)?;
        if attributes.insert(key, value).is_some() {
            return Err(ManifestError::InvalidXml);
        }
    }
}

fn close_element(input: &mut &str, expected: &str) -> Result<(), ManifestError> {
    if !input.starts_with("</") {
        return Err(ManifestError::UnsupportedManifest);
    }
    expect(input, "</")?;
    if name(input)? != expected {
        return Err(ManifestError::InvalidXml);
    }
    skip_space(input);
    expect(input, ">")
}

fn parse_version(value: &str) -> Result<[u16; 4], ManifestError> {
    let mut parts = value.split('.');
    let mut version = [0; 4];
    for part in &mut version {
        let value = parts.next().ok_or(ManifestError::InvalidManifest)?;
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ManifestError::InvalidManifest);
        }
        *part = value.parse().map_err(|_| ManifestError::InvalidManifest)?;
    }
    if parts.next().is_some() {
        return Err(ManifestError::InvalidManifest);
    }
    Ok(version)
}

/// Read an identity-only embedded application manifest. The root and its
/// identity are fully consumed; a manifest containing dependency, file,
/// compatibility, trust, noInherit, or other directives is unsupported rather
/// than accepted with ignored effects.
pub fn read_manifest(bytes: &[u8]) -> Result<Manifest, ManifestError> {
    let (text, encoding) = decode(bytes)?;
    let mut input = text.as_ref();
    read_declaration(&mut input, encoding)?;
    skip_comments_and_space(&mut input)?;
    let (mut assembly, empty) = read_element(&mut input, "assembly")?;
    if empty
        || assembly.remove("xmlns") != Some(ASSEMBLY_NAMESPACE)
        || assembly.remove("manifestVersion") != Some("1.0")
    {
        return Err(ManifestError::InvalidManifest);
    }
    if !assembly.is_empty() {
        return Err(ManifestError::UnsupportedManifest);
    }
    skip_comments_and_space(&mut input)?;
    let (mut identity, empty) = read_element(&mut input, "assemblyIdentity")?;
    if identity.remove("type") != Some("win32") {
        return Err(ManifestError::InvalidManifest);
    }
    let name = identity
        .remove("name")
        .filter(|value| !value.trim_matches(is_space).is_empty())
        .ok_or(ManifestError::InvalidManifest)?;
    let version = parse_version(
        identity
            .remove("version")
            .ok_or(ManifestError::InvalidManifest)?,
    )?;
    let processor_architecture = identity.remove("processorArchitecture");
    if processor_architecture.is_some_and(|value| {
        !["*", "x86", "amd64", "arm", "arm64"]
            .iter()
            .any(|architecture| value.eq_ignore_ascii_case(architecture))
    }) {
        return Err(ManifestError::InvalidManifest);
    }
    let language = identity.remove("language");
    if language.is_some_and(|value| value.trim().is_empty()) {
        return Err(ManifestError::InvalidManifest);
    }
    let public_key_token = identity.remove("publicKeyToken");
    if public_key_token
        .is_some_and(|value| value.len() != 16 || !value.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(ManifestError::InvalidManifest);
    }
    if !identity.is_empty() {
        return Err(ManifestError::UnsupportedManifest);
    }
    skip_comments_and_space(&mut input)?;
    if !empty {
        close_element(&mut input, "assemblyIdentity")?;
        skip_comments_and_space(&mut input)?;
    }
    close_element(&mut input, "assembly")?;
    skip_comments_and_space(&mut input)?;
    if !input.is_empty() {
        return Err(ManifestError::InvalidXml);
    }
    Ok(Manifest {
        name: name.to_owned(),
        version,
        processor_architecture: processor_architecture.map(str::to_owned),
        language: language.map(str::to_owned),
        public_key_token: public_key_token.map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = "<assembly xmlns='urn:schemas-microsoft-com:asm.v1' manifestVersion='1.0'>\n\
        <!-- identity --> <assemblyIdentity type='win32' name='Xenora.Example'\n\
        version='1.2.3.65535' processorArchitecture='amd64' language='*'/>\n</assembly>";

    #[test]
    fn identity_only_manifest_in_documented_namespace() {
        let text = format!("<?xml version='1.0' encoding='UTF-8' standalone='yes'?>\n{BODY}");
        let expected = Manifest {
            name: "Xenora.Example".into(),
            version: [1, 2, 3, 65535],
            processor_architecture: Some("amd64".into()),
            language: Some("*".into()),
            public_key_token: None,
        };
        assert_eq!(read_manifest(text.as_bytes()), Ok(expected.clone()));
        let mut bom_utf8 = vec![0xef, 0xbb, 0xbf];
        bom_utf8.extend_from_slice(text.as_bytes());
        assert_eq!(read_manifest(&bom_utf8), Ok(expected));
    }

    #[test]
    fn bom_marked_utf16_is_decoded_and_declaration_checked() {
        let text = format!("<?xml version='1.0' encoding='UTF-16'?>{BODY}");
        let mut le = vec![0xff, 0xfe];
        le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(read_manifest(&le).unwrap().name, "Xenora.Example");
        let mut be = vec![0xfe, 0xff];
        be.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(read_manifest(&be), read_manifest(&le));
        assert_eq!(
            read_manifest(text.as_bytes()),
            Err(ManifestError::InvalidEncoding)
        );
        assert_eq!(
            read_manifest(&[0xff, 0xfe, 0]),
            Err(ManifestError::InvalidEncoding)
        );
        assert_eq!(
            read_manifest(&[0xff, 0xfe, 0, 0xd8]),
            Err(ManifestError::InvalidEncoding)
        );
    }

    #[test]
    fn invalid_or_unsupported_manifest_is_refused() {
        for text in [
            BODY.replace("win32", "Win32"),
            BODY.replace("language='*'", "language=' '"),
            BODY.replace("1.2.3.65535", "1.2.3.65536"),
            BODY.replace("manifestVersion='1.0'", "manifestVersion='2.0'"),
            BODY.replace(
                "xmlns='urn:schemas-microsoft-com:asm.v1'",
                "xmlns='urn:example'",
            ),
        ] {
            assert_eq!(
                read_manifest(text.as_bytes()),
                Err(ManifestError::InvalidManifest)
            );
        }
        let dependency = BODY.replace("</assembly>", "<dependency/></assembly>");
        assert_eq!(
            read_manifest(dependency.as_bytes()),
            Err(ManifestError::UnsupportedManifest)
        );
        let dtd = format!("<!DOCTYPE assembly SYSTEM 'external.xml'>{BODY}");
        assert_eq!(
            read_manifest(dtd.as_bytes()),
            Err(ManifestError::UnsupportedXml)
        );
        let entity = BODY.replace("Xenora.Example", "&unknown;");
        assert_eq!(
            read_manifest(entity.as_bytes()),
            Err(ManifestError::UnsupportedXml)
        );
    }

    #[test]
    fn malformed_xml_is_rejected() {
        let duplicate = BODY.replace("type='win32'", "type='win32' type='win32'");
        assert_eq!(
            read_manifest(duplicate.as_bytes()),
            Err(ManifestError::InvalidXml)
        );
        let wrong_close = BODY.replace("</assembly>", "</other>");
        assert_eq!(
            read_manifest(wrong_close.as_bytes()),
            Err(ManifestError::InvalidXml)
        );
        let trailing = format!("{BODY}junk");
        assert_eq!(
            read_manifest(trailing.as_bytes()),
            Err(ManifestError::InvalidXml)
        );
        assert_eq!(
            read_manifest(&[0; MAX_MANIFEST_BYTES + 1]),
            Err(ManifestError::TooLarge)
        );
    }
}
