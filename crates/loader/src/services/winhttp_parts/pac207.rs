/// Register the implemented handle-lifecycle and utility subset. Every object
/// function remains partial because documented proxy, asynchronous and
/// transport-related flag combinations are intentionally refused rather than
/// silently accepted.
// PHOENIX 207: only explicitly supplied, constant DIRECT PAC scripts.
// No host discovery, credentials, external network, or arbitrary JS execution.
impl ServicesState {
    pub fn provision_winhttp_direct_pac207(&self, url: &str, script: &str) -> bool {
        if !pac_url207(url) || script.len() > 4096 { return false; }
        // Recognize a single bounded grammar, not arbitrary JavaScript.
        // Remove whitespace only outside the literal by tokenizing its fixed shape.
        let words: String = script.trim().chars().filter(|c| !c.is_ascii_whitespace()).collect();
        if !matches!(words.as_str(),
            "functionFindProxyForURL(url,host){return\"DIRECT\";}" |
            "functionFindProxyForURL(url,host){return'DIRECT';}") { return false; }
        // Whitespace removal is only a preliminary check: require literal DIRECT
        // and exact keyword boundaries before accepting the supported grammar.
        let s = script.trim();
        let Some(s) = s.strip_prefix("function") else {return false;};
        if !s.starts_with(|c: char| c.is_ascii_whitespace()) {return false;}
        let Some(s) = s.trim_start().strip_prefix("FindProxyForURL") else {return false;};
        let Some(s) = s.trim_start().strip_prefix('(') else {return false;};
        let Some(s) = s.trim_start().strip_prefix("url") else {return false;};
        let Some(s) = s.trim_start().strip_prefix(',') else {return false;};
        let Some(s) = s.trim_start().strip_prefix("host") else {return false;};
        let Some(s) = s.trim_start().strip_prefix(')') else {return false;};
        let Some(s) = s.trim_start().strip_prefix('{') else {return false;};
        let Some(s) = s.trim_start().strip_prefix("return") else {return false;};
        // Reject line terminators after return (JS automatic semicolon insertion).
        let s = s.trim_start_matches([' ', '\t']);
        let Some(s) = s.strip_prefix("\"DIRECT\"").or_else(|| s.strip_prefix("'DIRECT'")) else {return false;};
        let Some(s) = s.trim_start().strip_prefix(';') else {return false;};
        if s.trim() != "}" {return false;}
        let mut table=self.winhttp.lock().expect("WinHTTP handle table");
        if table.pac207.len() >= 64 && !table.pac207.contains_key(url) {return false;}
        table.pac207.insert(url.to_owned(), ());
        true
    }
}
fn pac_url207(s: &str) -> bool {
    if s.len() > 2048 || !s.is_ascii() || s.bytes().any(|b| b <= 32 || b == 127 || b == b'\\') {return false;}
    let Some(rest) = s.strip_prefix("http://").or_else(|| s.strip_prefix("https://")) else {return false;};
    let authority=rest.split(['/', '?', '#']).next().unwrap_or("");
    !authority.is_empty() && !authority.contains('@') && !s.contains('#')
}
