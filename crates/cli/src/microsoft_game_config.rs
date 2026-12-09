// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded extraction of a selected executable declaration from MicrosoftGame.config.

use std::{collections::BTreeMap, str};

pub const MAX_BYTES: usize = 256 * 1024;
const MAX_ELEMENTS: usize = 256;
const XML_SPACE: [char; 4] = [' ', '\t', '\r', '\n'];
const INVALID_XML: &str = "MicrosoftGame.config malformed XML in supported subset";
const UNSUPPORTED_XML: &str = "MicrosoftGame.config unsupported XML construct";

pub struct Manifest {
    pub executable: String,
    pub target: Option<String>,
}

/// Validate the XML structure needed to match one host-selected basename.
/// DTDs, entities, namespaces, processing instructions and CDATA are outside
/// this subset. The result carries declared metadata only.
pub fn validate(bytes: &[u8], executable_name: &str) -> Result<Manifest, &'static str> {
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return Err("MicrosoftGame.config invalid size");
    }
    let xml = str::from_utf8(bytes).map_err(|_| "MicrosoftGame.config must be UTF-8")?;
    if xml
        .chars()
        .any(|c| (c < ' ' && !XML_SPACE.contains(&c)) || matches!(c, '\u{fffe}' | '\u{ffff}'))
    {
        return Err(INVALID_XML);
    }
    let mut tail = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    if let Some(declaration) = tail.strip_prefix("<?xml") {
        tail = read_declaration(declaration)?;
    }

    let mut elements = 0;
    let mut root_seen = false;
    let mut executable_list_seen = false;
    let mut stack = Vec::new();
    let mut matched = None;
    while !tail.is_empty() {
        let start = tail.find('<').unwrap_or(tail.len());
        let text = &tail[..start];
        if (stack.is_empty() && !text.trim_matches(XML_SPACE).is_empty())
            || text.contains('&')
            || text.contains("]]>")
        {
            return Err(INVALID_XML);
        }
        tail = &tail[start..];
        if tail.is_empty() {
            break;
        }
        elements += 1;
        if elements > MAX_ELEMENTS {
            return Err("MicrosoftGame.config too many elements");
        }
        if let Some(comment) = tail.strip_prefix("<!--") {
            let (body, rest) = comment.split_once("-->").ok_or(INVALID_XML)?;
            if body.contains("--") || body.ends_with('-') {
                return Err(INVALID_XML);
            }
            tail = rest;
            continue;
        }
        if tail.starts_with("<!") || tail.starts_with("<?") {
            return Err(UNSUPPORTED_XML);
        }
        if let Some(closing) = tail.strip_prefix("</") {
            tail = closing;
            let name = read_name(&mut tail)?;
            if stack.pop() != Some(name) {
                return Err(INVALID_XML);
            }
            tail = tail
                .trim_start_matches(XML_SPACE)
                .strip_prefix('>')
                .ok_or(INVALID_XML)?;
            continue;
        }
        tail = tail.strip_prefix('<').ok_or(INVALID_XML)?;
        let name = read_name(&mut tail)?;
        let attributes = read_attributes(&mut tail, &["/>", ">"])?;
        if stack.is_empty() {
            if root_seen || name != "Game" {
                return Err("MicrosoftGame.config expected a single Game root");
            }
            root_seen = true;
        } else if name == "Game" || stack.last() == Some(&"Executable") {
            return Err(INVALID_XML);
        }
        if name == "ExecutableList" {
            if stack.as_slice() != ["Game"] {
                return Err("ExecutableList must be a direct child of Game");
            }
            if executable_list_seen {
                return Err("MicrosoftGame.config must contain only one ExecutableList");
            }
            executable_list_seen = true;
        }
        if name == "Executable" {
            if stack.as_slice() != ["Game", "ExecutableList"] {
                return Err("Executable must be a direct child of Game/ExecutableList");
            }
            let declared = attributes
                .get("Name")
                .copied()
                .ok_or("Executable missing Name")?;
            if declared.is_empty()
                || declared.contains(['/', '\\', ':'])
                || declared.contains("..")
                || declared.chars().any(char::is_control)
            {
                return Err("Executable path must be a simple basename");
            }
            let target = attributes.get("TargetDeviceFamily").copied();
            if target.is_some_and(|target| !matches!(target, "Scarlett" | "XboxOne" | "PC")) {
                return Err("unsupported TargetDeviceFamily");
            }
            if declared.eq_ignore_ascii_case(executable_name) {
                if matched.is_some() {
                    return Err(
                        "MicrosoftGame.config must declare the selected executable exactly once",
                    );
                }
                matched = Some(target);
            }
        }
        if let Some(rest) = tail.strip_prefix("/>") {
            tail = rest;
        } else {
            tail = tail.strip_prefix('>').ok_or(INVALID_XML)?;
            stack.push(name);
        }
    }
    if !stack.is_empty() {
        return Err(INVALID_XML);
    }
    let target =
        matched.ok_or("MicrosoftGame.config must declare the selected executable exactly once")?;
    Ok(Manifest {
        executable: executable_name.to_owned(),
        target: target.map(str::to_owned),
    })
}

fn read_name<'a>(tail: &mut &'a str) -> Result<&'a str, &'static str> {
    if !tail
        .as_bytes()
        .first()
        .is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_')
    {
        return Err(INVALID_XML);
    }
    let end = tail
        .bytes()
        .take_while(|&b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        .count();
    let (name, rest) = tail.split_at(end);
    *tail = rest;
    Ok(name)
}

fn read_declaration(mut tail: &str) -> Result<&str, &'static str> {
    let (key, version) = read_attribute(&mut tail)?;
    if key != "version" || !matches!(version, "1.0" | "1.1") {
        return Err(UNSUPPORTED_XML);
    }
    if tail.trim_start_matches(XML_SPACE).starts_with("encoding") {
        let (key, encoding) = read_attribute(&mut tail)?;
        if key != "encoding" || !encoding.eq_ignore_ascii_case("utf-8") {
            return Err(UNSUPPORTED_XML);
        }
    }
    if tail.trim_start_matches(XML_SPACE).starts_with("standalone") {
        let (key, standalone) = read_attribute(&mut tail)?;
        if key != "standalone" || !matches!(standalone, "yes" | "no") {
            return Err(UNSUPPORTED_XML);
        }
    }
    tail.trim_start_matches(XML_SPACE)
        .strip_prefix("?>")
        .ok_or(INVALID_XML)
}

fn read_attributes<'a>(
    tail: &mut &'a str,
    terminators: &[&str],
) -> Result<BTreeMap<&'a str, &'a str>, &'static str> {
    let mut attributes = BTreeMap::new();
    loop {
        let trimmed = tail.trim_start_matches(XML_SPACE);
        if terminators
            .iter()
            .any(|terminator| trimmed.starts_with(*terminator))
        {
            *tail = trimmed;
            return Ok(attributes);
        }
        let (key, value) = read_attribute(tail)?;
        if attributes.insert(key, value).is_some() {
            return Err(INVALID_XML);
        }
    }
}

fn read_attribute<'a>(tail: &mut &'a str) -> Result<(&'a str, &'a str), &'static str> {
    let trimmed = tail.trim_start_matches(XML_SPACE);
    if trimmed.len() == tail.len() {
        return Err(INVALID_XML);
    }
    *tail = trimmed;
    let key = read_name(tail)?;
    if key == "xmlns" {
        return Err(UNSUPPORTED_XML);
    }
    *tail = tail
        .trim_start_matches(XML_SPACE)
        .strip_prefix('=')
        .ok_or(INVALID_XML)?;
    *tail = tail.trim_start_matches(XML_SPACE);
    let quote = match tail.as_bytes().first() {
        Some(b'\'' | b'"') => tail.as_bytes()[0] as char,
        _ => return Err(INVALID_XML),
    };
    let (value, rest) = tail[1..].split_once(quote).ok_or(INVALID_XML)?;
    if value.contains(['<', '&']) {
        return Err(INVALID_XML);
    }
    *tail = rest;
    Ok((key, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn authored_manifest_is_admitted_without_trusting_identity() {
        let xml = br#"<?xml version='1.0' encoding="UTF-8"?>
          <!-- Metadata example with literal > and &. -->
          <Game configVersion="1">
            <Identity Publisher="Example Publisher" />
            <ExecutableList>
              <Executable Name = "Demo &gt;.exe" TargetDeviceFamily='Scarlett' />
            </ExecutableList>
          </Game>"#;
        assert!(validate(xml, "demo >.exe").is_err());
        let xml = br#"<?xml version='1.0' encoding="UTF-8"?>
          <!-- Metadata example with literal > and &. -->
          <Game configVersion="1">
            <Identity Publisher="Example Publisher" />
            <ExecutableList>
              <Executable Name = "Demo Game.exe" TargetDeviceFamily='Scarlett'
                          OverrideDisplayName="Chapter > 1"></Executable>
              <Executable Name="other.exe"/>
            </ExecutableList>
            <TitleId>12345678</TitleId>
          </Game>"#;
        let manifest = validate(xml, "demo game.exe").unwrap();
        assert_eq!(manifest.executable, "demo game.exe");
        assert_eq!(manifest.target.as_deref(), Some("Scarlett"));
        assert!(validate(xml, "different.exe").is_err());
        assert_eq!(validate(xml, "other.exe").unwrap().target, None);
    }

    #[test]
    fn declaration_must_precede_the_document_and_list_attributes_in_order() {
        let body = r#"<Game><ExecutableList><Executable Name="demo.exe"/></ExecutableList></Game>"#;
        for declaration in [
            "",
            " \n",
            "<?xml version='1.0'?>",
            "<?xml version='1.0' standalone='yes'?>",
            "\u{feff}<?xml version='1.0' encoding='UTF-8' standalone='no' ?>\n",
        ] {
            let xml = format!("{declaration}{body}");
            assert!(validate(xml.as_bytes(), "demo.exe").is_ok(), "{xml:?}");
        }
        for declaration in [
            " <?xml version='1.0'?>",
            "<!-- first --><?xml version='1.0'?>",
            "<?xml encoding='UTF-8' version='1.0'?>",
            "<?xml version='1.0' standalone='no' encoding='UTF-8'?>",
            "<?xml version='1.0' version='1.0'?>",
            "<?xml version='1.0'encoding='UTF-8'?>",
        ] {
            let xml = format!("{declaration}{body}");
            assert!(validate(xml.as_bytes(), "demo.exe").is_err(), "{xml:?}");
        }
    }

    #[test]
    fn invalid_or_unsafe_manifest_fails_closed() {
        for xml in [
            &b""[..],
            &b"<!DOCTYPE Game><Game/>"[..],
            &br#"<Game><ExecutableList><Executable Name="../demo.exe" /></ExecutableList></Game>"#[..],
            &br#"<Game/><Game><ExecutableList><Executable Name="demo.exe"/></ExecutableList></Game>"#[..],
            &br#"<Game></Game><ExecutableList><Executable Name="demo.exe"/></ExecutableList>"#[..],
            &br#"<Game><Executable Name="demo.exe"/></Game>"#[..],
            &br#"<Game><ExecutableList/><ExecutableList><Executable Name="demo.exe"/></ExecutableList></Game>"#[..],
            &br#"<Game><ExecutableList><Executable Name="demo.exe"/></Game>"#[..],
            &br#"<Game><ExecutableList><Executable Name="demo.exe"/></ExecutableList>"#[..],
            &br#"<Game><ExecutableList><Executable Name="demo.exe" Name="other.exe"/></ExecutableList></Game>"#[..],
            &br#"<Game><ExecutableList><Executable Name="demo.exe" TargetDeviceFamily="PC" TargetDeviceFamily="Scarlett"/></ExecutableList></Game>"#[..],
            &br#"<Game><ExecutableList><Executable Name="demo.exe" TargetDeviceFamily=PC/></ExecutableList></Game>"#[..],
            &br#"<Game><ExecutableList><Executable Name="demo.exe" TargetDeviceFamily=""/></ExecutableList></Game>"#[..],
            &br#"<Game><ExecutableList><Executable Name="demo.exe"/><Executable Name="DEMO.exe"/></ExecutableList></Game>"#[..],
            &br#"<Game xmlns="hidden"><ExecutableList><Executable Name="demo.exe"/></ExecutableList></Game>"#[..],
            &br#"<!-- invalid -- comment --><Game><ExecutableList><Executable Name="demo.exe"/></ExecutableList></Game>"#[..],
        ] {
            assert!(validate(xml, "demo.exe").is_err(), "{xml:?}");
        }
    }
}
