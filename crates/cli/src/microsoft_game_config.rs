// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict, limited metadata validation for caller-provided MicrosoftGame.config.
//! This does NOT prove identity, Microsoft authorization or package validity.
use std::str;

pub const MAX_BYTES: usize = 256 * 1024;
const MAX_ELEMENTS: usize = 256;

pub struct Manifest {
    pub executable: String,
    pub target: Option<String>,
}

/// Fail closed on attributes and XML constructs that this deliberately tiny
/// parser cannot safely interpret. No DTD, entities, namespaces or CDATA.
/// Designed for a constrained, authored test fixture, not a general XML parser.
pub fn validate(bytes: &[u8], executable_name: &str) -> Result<Manifest, &'static str> {
    if bytes.len() > MAX_BYTES || bytes.is_empty() || bytes.contains(&0) {
        return Err("MicrosoftGame.config invalid size or NUL");
    }
    let xml = str::from_utf8(bytes).map_err(|_| "MicrosoftGame.config must be UTF-8")?;
    let xml = xml.trim_start_matches('\u{feff}').trim_start();
    let xml = if xml.starts_with("<?xml ") {
        let end = xml.find("?>").ok_or("unterminated XML declaration")?;
        &xml[end + 2..]
    } else {
        xml
    };
    if xml.contains("<!") || xml.contains("&") || xml.contains("<?") {
        return Err("MicrosoftGame.config unsupported XML construct");
    }
    let mut tail = xml;
    let mut count = 0;
    let mut root = false;
    let mut matches = 0;
    let mut matched_target = None;
    while let Some(start) = tail.find('<') {
        tail = &tail[start + 1..];
        let end = tail
            .find('>')
            .ok_or("MicrosoftGame.config unterminated tag")?;
        let tag = tail[..end].trim();
        tail = &tail[end + 1..];
        count += 1;
        if count > MAX_ELEMENTS {
            return Err("MicrosoftGame.config too many elements");
        }
        if tag.starts_with('/') {
            continue;
        }
        let name = tag
            .split_ascii_whitespace()
            .next()
            .unwrap_or("")
            .trim_end_matches('/');
        if !root {
            if name != "Game" {
                return Err("MicrosoftGame.config expected Game root");
            }
            root = true;
        }
        if name != "Executable" {
            continue;
        }
        let attributes = tag
            .strip_prefix("Executable")
            .ok_or("invalid Executable tag")?;
        let name = attribute(attributes, "Name").ok_or("Executable missing Name")?;
        if name.contains('/') || name.contains('\\') || name.contains(':') || name.contains("..") {
            return Err("Executable path must be a simple basename");
        }
        if !name.eq_ignore_ascii_case(executable_name) {
            continue;
        }
        matches += 1;
        let target = attribute(attributes, "TargetDeviceFamily");
        if let Some(ref value) = target {
            if !matches!(value.as_str(), "Scarlett" | "XboxOne" | "PC") {
                return Err("unsupported TargetDeviceFamily");
            }
        }
        matched_target = target;
    }
    if !root || matches != 1 {
        return Err("MicrosoftGame.config must declare the selected executable exactly once");
    }
    Ok(Manifest {
        executable: executable_name.to_owned(),
        target: matched_target,
    })
}

fn attribute(tag: &str, key: &str) -> Option<String> {
    // Only accept a complete whitespace-separated key="value" token.
    // Reject ambiguous/repeated attributes, single quotes and escaped values.
    let needle = format!("{key}=\"");
    let mut found = None;
    for token in tag.split_ascii_whitespace() {
        if let Some(value) = token
            .strip_prefix(&needle)
            .and_then(|s| s.strip_suffix('"'))
        {
            if found.is_some() || value.is_empty() {
                return None;
            }
            found = Some(value.to_owned());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn authored_manifest_is_admitted_without_trusting_identity() {
        let xml = br#"<Game configVersion="1"><ExecutableList><Executable Name="demo.exe" TargetDeviceFamily="Scarlett" /></ExecutableList></Game>"#;
        let manifest = validate(xml, "demo.exe").unwrap();
        assert_eq!(manifest.target.as_deref(), Some("Scarlett"));
        assert!(validate(xml, "different.exe").is_err());
    }
    #[test]
    fn invalid_or_unsafe_manifest_fails_closed() {
        for xml in [
            &b""[..],
            &b"<!DOCTYPE Game><Game/>"[..],
            &b"<Game><Executable Name=\"../demo.exe\" /></Game>"[..],
            &b"<Game><Executable Name=\"demo.exe\" /><Executable Name=\"demo.exe\" /></Game>"[..],
        ] {
            assert!(validate(xml, "demo.exe").is_err());
        }
    }
}
