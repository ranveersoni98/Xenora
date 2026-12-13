/// What follows a one-letter drive prefix (`g:` in `g:\name` or
/// `g:name`). Every drive letter names the one synthetic volume here -
/// the package drive `G:` a title opens beside its executable spells
/// the same root as `C:` - so the prefix is recognised for any letter,
/// not only `c:` (`None` when the path carries no drive prefix).
fn drive_letter_rest(path: &str) -> Option<&str> {
    let bytes = path.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':').then(|| &path[2..])
}

/// The rooted form a drive prefix canonicalises to: `g:\name` anchors
/// at the volume root exactly as `\name` does, while a drive-relative
/// `g:name` keeps its prefix for the working-directory resolution.
fn rooted_drive_name(path: &str) -> String {
    match drive_letter_rest(path) {
        Some(rest) if rest.starts_with('\\') => rest.to_owned(),
        _ => path.to_owned(),
    }
}

/// The `platform:` scheme a title builds for its package-relative data
/// (`platform:/shaders/v2`, then a file name appended): the scheme names
/// the volume root exactly as a rooted drive does, so `platform:/x`,
/// `platform:\x`, `platform://x` and the slash-less `platform:x` all
/// anchor at the root instead of resolving against the working
/// directory. The match is ASCII case-insensitive (the readers already
/// lowercase, but direct callers need not). Only the exact scheme is
/// stripped: `platformx:/x` keeps its colon and stays the invalid name
/// it was. Leading and trailing separators of the remainder collapse
/// into the single root anchor, so a trailing slash on the directory
/// form (`platform:/shaders/v2/`) still names the directory; interior
/// double separators keep the rejection they have everywhere else, and
/// dot segments resolve lexically at the root, so no `..` climbs out of
/// the volume.
fn platform_rest(path: &str) -> Option<&str> {
    path.as_bytes()
        .get(..9)
        .filter(|prefix| prefix.eq_ignore_ascii_case(b"platform:"))
        .map(|_| &path[9..])
}

fn platform_rooted(path: &str) -> String {
    let rest = platform_rest(path).unwrap_or(path).replace('/', "\\");
    let rest = rest.trim_start_matches('\\').trim_end_matches('\\');
    if rest.is_empty() {
        "\\".to_owned()
    } else {
        format!("\\{rest}")
    }
}

fn rooted_scheme_name(path: &str) -> String {
    if platform_rest(path).is_some() {
        platform_rooted(path)
    } else {
        rooted_drive_name(path)
    }
}

fn read_guest_path(memory: &GuestMemory, address: u64) -> Result<Option<String>, MemoryError> {
    if address == 0 {
        return Ok(None);
    }
    let mut units = Vec::new();
    for index in 0..260 {
        let slot = address
            .checked_add(index * 2)
            .ok_or(MemoryError::Overflow)?;
        let unit = memory.read_u16(slot)?;
        if unit == 0 {
            let Ok(path) = String::from_utf16(&units) else {
                return Ok(None);
            };
            // The empty string is no path at all: every operation on it
            // fails as invalid. Dot components stay untouched here - the
            // consumers resolve them at the point the path becomes
            // root-anchored, because a relative `..` must first join the
            // working directory before it knows what it climbs.
            if path.is_empty() {
                return Ok(None);
            }
            let path = path.replace('/', "\\").to_lowercase();
            // A drive-rooted `g:\foo` (any drive letter, `G:` included)
            // is an absolute path: it anchors at the volume root exactly
            // as a leading separator does, so it keeps its anchor rather
            // than collapsing into the relative `foo` - which would
            // resolve against the working directory and stop resolving
            // the moment the process leaves its start directory (#1342).
            return Ok(Some(rooted_scheme_name(&path)));
        }
        units.push(unit);
    }
    Ok(None)
}

// The object keys of the drive are relative to its root, so a leading
// separator - which anchors the path at the drive root on Windows - is
// consumed rather than validated as a component: the anchor itself names no
// component. Exactly one separator is consumed. A second would be the UNC
// prefix this model cannot express, and stays invalid through the empty
// leading component it leaves behind; so does the bare root, which no
// object operation names. Consumers that resolve paths lexically against
// the working directory read the raw form instead, because the anchor is
// load-bearing there.
fn strip_root_anchor(name: &str) -> &str {
    name.strip_prefix('\\').unwrap_or(name)
}

/// The NUL device, as DOS device names resolve: the final component's base
/// name - before any extension - is `nul`, in any directory position. The
/// device needs no directory behind it, and nothing traverses into it: a
/// component after the device name cannot resolve. The paths the drive
/// compares here are already lowercase.
pub(super) fn is_nul_path(path: &str) -> bool {
    let final_component = path.rsplit('\\').next().unwrap_or_default();
    final_component.split('.').next().unwrap_or_default() == "nul"
}

/// The lexical resolution the path rules document: `.` is the directory the
/// path is already in and drops, `..` is its parent and pops one component,
/// and a `..` at the root stays at the root because there is nothing to pop.
/// The resolution is purely lexical - `a\..\b` is exactly `b` whether or
/// not `a` ever existed - and it runs ahead of validation, so the dot
/// components are never file names at all while a real name ending with a
/// dot stays rejected exactly as before.
fn resolve_dots(path: &str) -> String {
    let mut components: Vec<&str> = Vec::new();
    for component in path.split('\\') {
        match component {
            "." => {}
            ".." => {
                // The leading empty component of an anchored path is no real
                // component: the root cannot be climbed past, so it stays.
                if components.last().is_some_and(|last| !last.is_empty()) {
                    components.pop();
                }
            }
            _ => components.push(component),
        }
    }
    components.join("\\")
}

fn valid_key(name: &str) -> bool {
    // The empty key is the root: a path of dot components resolves to it.
    if name.is_empty() {
        return true;
    }
    if is_nul_path(name) {
        // The device resolves in any directory position; the components
        // before its name still have to be valid ones, and a trailing
        // component after the device name makes the path no device path at
        // all - it is rejected as a component, exactly as before.
        let directory = parent(name);
        return directory.is_empty() || directory.split('\\').all(valid_component);
    }
    name.split('\\').all(valid_component)
}

/// The bare drive key a guest path names, resolved as the drive resolves
/// every path: separators of either kind fold, dot segments resolve against
/// the process working directory, the drive prefix drops, and the empty key
/// is the volume root. `None` when any component is not a name the drive
/// accepts.
fn resolve_bare_path(state: &ServicesState, name: &str) -> Option<String> {
    let cwd = state.crt_streams().working_directory();
    resolve_bare_path_from(&cwd, name)
}

fn resolve_bare_path_from(cwd: &str, name: &str) -> Option<String> {
    // A drive prefix (`g:` included) anchors at the volume; what
    // remains resolves against the working directory, dot segments
    // included.
    let stripped = name.replace('/', "\\");
    // The `platform:` scheme anchors at the volume root like a rooted
    // drive, whatever the working directory is; the rooted form keeps
    // the shape validation below (interior double separators and the
    // like stay rejected) while the scheme's own leading and trailing
    // separators collapse in `platform_rooted`.
    let platform_owned;
    let body: &str = if platform_rest(&stripped).is_some() {
        platform_owned = platform_rooted(&stripped);
        &platform_owned
    } else {
        drive_letter_rest(&stripped).unwrap_or(&stripped)
    };
    // `resolve_directory` deliberately drops empty segments while resolving
    // dot components against the working directory. Validate the raw shape
    // first so that an empty drive key or a single leading separator stays
    // the volume root, but a second separator, an interior double separator
    // or a trailing separator after a name still names no object. This
    // restores the rejection the object-key entrance applied before kernel32
    // paths were resolved with their anchor intact (#1562).
    let shape_ok = if body.is_empty() || body == "\\" {
        true
    } else {
        let mut components = body.split('\\');
        if body.starts_with('\\') {
            components.next();
        }
        components.all(|part| !part.is_empty())
    };
    if !shape_ok {
        return None;
    }
    let resolved = super::crt::resolve_directory(cwd, body);
    if resolved
        .split('\\')
        .all(|part| part.is_empty() || valid_component(part))
    {
        Some(resolved)
    } else {
        None
    }
}

/// The kernel32 path entrance: every service resolves a relative name
/// against the working directory exactly as the kernel32 paths of Windows
/// do, so the services share one reader-resolver pair per width.
fn kernel32_path_a(
    state: &ServicesState,
    memory: &GuestMemory,
    address: u64,
) -> Result<Option<String>, MemoryError> {
    // The raw name keeps its root anchor: stripping it before the working
    // directory resolution would read an absolute path as relative and
    // prefix the working directory a second time.
    Ok(read_guest_path_a(memory, address)?.and_then(|name| resolve_bare_path(state, &name)))
}

fn kernel32_path_w(
    state: &ServicesState,
    memory: &GuestMemory,
    address: u64,
) -> Result<Option<String>, MemoryError> {
    Ok(read_guest_path(memory, address)?.and_then(|name| resolve_bare_path(state, &name)))
}

fn guest_path(memory: &GuestMemory, address: u64) -> Result<Option<String>, MemoryError> {
    Ok(read_guest_path(memory, address)?
        .map(|name| resolve_dots(strip_root_anchor(&name)))
        .filter(|name| valid_key(name)))
}

/// The narrow form of `read_guest_path`: the process code page is UTF-8, so
/// the bytes are UTF-8 and no code page conversion applies. Invalid UTF-8
/// is no path, like an invalid wide string.
fn read_guest_path_a(memory: &GuestMemory, address: u64) -> Result<Option<String>, MemoryError> {
    if address == 0 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    for index in 0..260u64 {
        let slot = address.checked_add(index).ok_or(MemoryError::Overflow)?;
        let byte = memory.read_u8(slot)?;
        if byte == 0 {
            let Ok(path) = String::from_utf8(bytes) else {
                return Ok(None);
            };
            if path.is_empty() {
                return Ok(None);
            }
            let path = path.replace('/', "\\").to_lowercase();
            // A drive-rooted `g:\foo` (any drive letter, `G:` included)
            // is an absolute path: it anchors at the volume root exactly
            // as a leading separator does, so it keeps its anchor rather
            // than collapsing into the relative `foo` - which would
            // resolve against the working directory and stop resolving
            // the moment the process leaves its start directory (#1342).
            return Ok(Some(rooted_scheme_name(&path)));
        }
        bytes.push(byte);
    }
    Ok(None)
}

fn guest_path_a(memory: &GuestMemory, address: u64) -> Result<Option<String>, MemoryError> {
    Ok(read_guest_path_a(memory, address)?
        .map(|name| resolve_dots(strip_root_anchor(&name)))
        .filter(|name| valid_key(name)))
}

#[cfg(test)]
mod drive_letter_tests {
    use super::{
        guest_path, guest_path_a, read_guest_path, read_guest_path_a, resolve_bare_path_from,
    };
    use crate::memory::{GuestMemory, MemoryPermissions};

    fn mapped_memory() -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("map");
        memory
    }

    fn narrow_at(memory: &mut GuestMemory, address: u64, text: &str) {
        memory.write_bytes(address, text.as_bytes()).expect("write");
        memory
            .write_u8(address + text.len() as u64, 0)
            .expect("terminator");
    }

    fn wide_at(memory: &mut GuestMemory, address: u64, text: &str) {
        for (index, unit) in text.encode_utf16().enumerate() {
            memory
                .write_u16(address + index as u64 * 2, unit)
                .expect("write");
        }
        memory
            .write_u16(address + text.len() as u64 * 2, 0)
            .expect("terminator");
    }

    /// The package drive `G:` names the same synthetic volume as `C:`:
    /// a rooted `G:\appdata0.rpf` keeps its root anchor through both
    /// readers and resolves to the root key the stream admission
    /// provisioned, where the `g:` component alone failed `valid_key`
    /// and read as an invalid name - the shape a package mount reports
    /// as missing when only `C:` was recognised.
    #[test]
    fn any_drive_letter_anchors_at_the_volume_root_like_c() {
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1000, "G:\\appdata0.rpf");
        assert_eq!(
            read_guest_path_a(&memory, 0x1000).expect("read"),
            Some("\\appdata0.rpf".to_owned())
        );
        assert_eq!(
            guest_path_a(&memory, 0x1000).expect("read"),
            Some("appdata0.rpf".to_owned())
        );
        narrow_at(&mut memory, 0x1100, "g:/appdata0.rpf");
        assert_eq!(
            read_guest_path_a(&memory, 0x1100).expect("read"),
            Some("\\appdata0.rpf".to_owned())
        );
        wide_at(&mut memory, 0x1200, "G:\\appdata0.rpf");
        assert_eq!(
            read_guest_path(&memory, 0x1200).expect("read"),
            Some("\\appdata0.rpf".to_owned())
        );
        assert_eq!(
            guest_path(&memory, 0x1200).expect("read"),
            Some("appdata0.rpf".to_owned())
        );
        // A rooted drive ignores the working directory; a
        // drive-relative one resolves inside it, like `c:` always did.
        assert_eq!(
            resolve_bare_path_from("sub", "g:\\appdata0.rpf"),
            Some("appdata0.rpf".to_owned())
        );
        assert_eq!(
            resolve_bare_path_from("sub", "g:appdata0.rpf"),
            Some("sub\\appdata0.rpf".to_owned())
        );
        assert_eq!(
            resolve_bare_path_from("", "g:\\data\\levels.rpf"),
            Some("data\\levels.rpf".to_owned())
        );
        assert_eq!(
            resolve_bare_path_from("sub", "c:\\appdata0.rpf"),
            Some("appdata0.rpf".to_owned())
        );
    }

    /// The `platform:` scheme a title builds for its package data names
    /// the volume (asset) root in every spelling: through both readers
    /// it keeps the root anchor the drive letters keep, case folds with
    /// the rest of the path, and the resolved key ignores the working
    /// directory - where the unschemed `platform:\...` form used to die
    /// in name validation on its colon.
    #[test]
    fn platform_scheme_anchors_at_the_volume_root() {
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1000, "platform:/shaders/v2/tex.pso");
        assert_eq!(
            read_guest_path_a(&memory, 0x1000).expect("read"),
            Some("\\shaders\\v2\\tex.pso".to_owned())
        );
        assert_eq!(
            guest_path_a(&memory, 0x1000).expect("read"),
            Some("shaders\\v2\\tex.pso".to_owned())
        );
        wide_at(&mut memory, 0x1100, "PLATFORM:\\Shaders\\V2\\Tex.PSO");
        assert_eq!(
            read_guest_path(&memory, 0x1100).expect("read"),
            Some("\\shaders\\v2\\tex.pso".to_owned())
        );
        assert_eq!(
            guest_path(&memory, 0x1100).expect("read"),
            Some("shaders\\v2\\tex.pso".to_owned())
        );
        // The scheme alone is the root, a doubled separator after it
        // still roots once, the slash-less form roots too, and a
        // trailing separator names the directory without it.
        narrow_at(&mut memory, 0x1200, "platform:/");
        assert_eq!(
            read_guest_path_a(&memory, 0x1200).expect("read"),
            Some("\\".to_owned())
        );
        assert_eq!(
            guest_path_a(&memory, 0x1200).expect("read"),
            Some(String::new())
        );
        narrow_at(&mut memory, 0x1300, "platform://shaders/v2/");
        assert_eq!(
            read_guest_path_a(&memory, 0x1300).expect("read"),
            Some("\\shaders\\v2".to_owned())
        );
        assert_eq!(
            resolve_bare_path_from("sub", "platform:shaders/v2/tex.pso"),
            Some("shaders\\v2\\tex.pso".to_owned())
        );
        assert_eq!(
            resolve_bare_path_from("sub", "platform:/shaders/v2/"),
            Some("shaders\\v2".to_owned())
        );
        // Dot segments resolve inside the root: a `..` at the scheme
        // root stays there, so nothing climbs out of the volume.
        assert_eq!(
            resolve_bare_path_from("sub", "platform:/../outside"),
            Some("outside".to_owned())
        );
        assert_eq!(
            resolve_bare_path_from("sub", "platform:/shaders/../shaders/v2"),
            Some("shaders\\v2".to_owned())
        );
        // Only the exact scheme maps: a longer prefix keeps its colon
        // and stays the invalid name it always was.
        assert_eq!(resolve_bare_path_from("sub", "platformx:/shaders"), None);
        narrow_at(&mut memory, 0x1400, "platformx:/shaders");
        assert_eq!(guest_path_a(&memory, 0x1400).expect("read"), None);
    }
}
