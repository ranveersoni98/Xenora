use std::borrow::Cow;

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
/// Both answers are slices of `path`, so nothing is copied.
fn rooted_drive_name(path: &str) -> Cow<'_, str> {
    match drive_letter_rest(path) {
        Some(rest) if rest.starts_with('\\') => Cow::Borrowed(rest),
        _ => Cow::Borrowed(path),
    }
}

/// Device prefixes that name the package (asset) volume root. A title
/// spells that one root more than one way: `platform:/...` for its
/// package data, and `xg:/...` for its Xbox package resources - the
/// introductory splash image the boot flow opens is
/// `xg:/xbs_splash.png`, admitted beside the executable as
/// `xbs_splash.png`. Only these exact schemes (ASCII case-insensitive)
/// anchor at the root; any other `<word>:` prefix keeps its colon and
/// stays the invalid name it was, so a misspelt scheme never silently
/// resolves to a file (`platformx:/x` is still rejected).
const DEVICE_SCHEMES: [&str; 2] = ["platform:", "xg:"];

/// The device scheme a title builds for its package-relative data
/// (`platform:/shaders/v2`, `xg:/xbs_splash.png`): the scheme names the
/// volume root exactly as a rooted drive does, so `xg:/x`, `xg:\x`,
/// `xg://x` and the slash-less `xg:x` all anchor at the root instead of
/// resolving against the working directory. The match is ASCII
/// case-insensitive (the readers already lowercase, but direct callers
/// need not). Only an exact scheme from [`DEVICE_SCHEMES`] is stripped.
/// Leading and trailing separators of the remainder collapse into the
/// single root anchor, so a trailing slash on the directory form
/// (`platform:/shaders/v2/`) still names the directory; interior double
/// separators keep the rejection they have everywhere else, and dot
/// segments resolve lexically at the root, so no `..` climbs out of the
/// volume.
fn scheme_rest(path: &str) -> Option<&str> {
    DEVICE_SCHEMES.iter().find_map(|scheme| {
        path.as_bytes()
            .get(..scheme.len())
            .filter(|prefix| prefix.eq_ignore_ascii_case(scheme.as_bytes()))
            .map(|_| &path[scheme.len()..])
    })
}

/// Root what follows a scheme prefix: fold the separators, then collapse
/// the leading and trailing ones into the single root anchor. Taking the
/// remainder rather than the whole path keeps the scheme parse with the
/// caller that already did it.
fn root_scheme_rest(rest: &str) -> String {
    let rest = rest.replace('/', "\\");
    let rest = rest.trim_start_matches('\\').trim_end_matches('\\');
    if rest.is_empty() {
        "\\".to_owned()
    } else {
        format!("\\{rest}")
    }
}

fn scheme_rooted(path: &str) -> String {
    root_scheme_rest(scheme_rest(path).unwrap_or(path))
}

fn rooted_scheme_name(path: &str) -> Cow<'_, str> {
    match scheme_rest(path) {
        Some(rest) => Cow::Owned(root_scheme_rest(rest)),
        None => rooted_drive_name(path),
    }
}

/// Whether a path names the title's text database set (`ttdb`). Both the
/// UI database (`ttdb_ui.ttpf`) and its siblings (`props`, `lighting`,
/// `vfx`, `platform`) carry the fragment, so a run that opens the family
/// but never the UI member is distinguishable from one that opens none.
fn is_ttdb_path(path: &str) -> bool {
    path.contains("ttdb")
}

/// Opt-in diagnostic: `XENORA_FILE_PATH_TRACE=1` logs every guest path the
/// file entrances read - after separator folding and case folding, before
/// root anchoring - with the key it anchors to. Bounded: the first 64
/// reads, then every 256th, plus every read whose path names a splash (the
/// boot flow's `xg:/xbs_splash.png` lookup is what this exists for) or a
/// `ttdb` database (see [`is_ttdb_path`]). Off by default; the disabled
/// path is one atomic load per read.
fn trace_guest_path(path: &str, rooted: &str) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    static ENABLED: AtomicBool = AtomicBool::new(false);
    static PROBED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    if !ENABLED.load(Ordering::Relaxed) {
        let probed = *PROBED.get_or_init(|| {
            matches!(
                std::env::var_os("XENORA_FILE_PATH_TRACE")
                    .as_deref()
                    .and_then(|value| value.to_str()),
                Some("1") | Some("true")
            )
        });
        if !probed {
            return;
        }
        ENABLED.store(true, Ordering::Relaxed);
    }
    let total = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
    if total <= 64 || total % 256 == 0 || path.contains("splash") || is_ttdb_path(path) {
        eprintln!("[file-path] n={total} raw={path:?} rooted={rooted:?}");
    }
}

/// Capped ttdb open trace, filtered on [`is_ttdb_path`]: one line per stage
/// of a `CreateFile` attempt on the text database set (attempt with the
/// access/share/disposition/flags, resolved key, admission refusal or
/// opened handle). An `attempt` line with no terminal line is an open that
/// failed at a gate this trace does not name, exactly the `[bink-file]`
/// convention. The first 512 lines print, then every 16th.
fn trace_ttdb_open(path: &str, stage: &str, detail: &str) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    if !is_ttdb_path(path) {
        return;
    }
    let n = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 512 || n % 16 == 0 {
        eprintln!("[ttdb-open] n={n} stage={stage} path={path:?} {detail}");
    }
}

/// Movie paths the `[bink-file]` traces below filter on: a `.bik`/`.bk2`
/// movie, the `movies\` directory, or the movies archive itself. Paths
/// here are the drive's resolved bare keys (already separator-folded and
/// case-folded), except the open-attempt trace, which filters on the
/// reader's rooted form before resolving - both spellings end/contain
/// the same fragments.
fn is_movie_path(path: &str) -> bool {
    path.ends_with(".bik")
        || path.ends_with(".bk2")
        // The archive itself, rooted (`\movies.rpf`, the form the
        // readers' rooted spelling of a drive path such as
        // `G:\movies.rpf` takes) or in any directory: an exact
        // `movies.rpf` comparison alone missed the rooted spelling
        // the guest uses, so its opens traced nothing while the
        // reads through the opened handle did.
        || path == "movies.rpf"
        || path.ends_with("\\movies.rpf")
        || path.starts_with("movies\\")
        || path.starts_with("\\movies\\")
}

/// Capped movie-open attempt trace. A buffered `CreateFile` on a movie
/// path otherwise leaves no line in a run log at all (only the
/// no-buffering branch in `create_file_typed` and `GetFileAttributes`
/// print, and only under `XENORA_MODULE_TRACE`): the wr114 log shows
/// the `.rpf` probes through those two accidental windows and no movie
/// open at all. This trace runs at `create_file_typed` entry, before
/// the access/flags gates, so an attempt refused there still prints
/// the exact access/share/disposition/flags that were refused; an
/// attempt line with no following `[bink-file] read` line is an open
/// that never produced a handle the guest could read through.
/// Unconditional but path-filtered and capped (first 64 movie opens),
/// so the next run needs no new environment variable to discriminate.
fn trace_bink_file_open(
    state: &ServicesState,
    memory: &GuestMemory,
    path_ptr: u64,
    narrow: bool,
    access: u32,
    share: u32,
    disposition: u32,
    flags: u32,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    let read = if narrow {
        read_guest_path_a(memory, path_ptr)
    } else {
        read_guest_path(memory, path_ptr)
    };
    let Ok(Some(raw)) = read else {
        return;
    };
    if !is_movie_path(&raw) {
        return;
    }
    let path = resolve_bare_path(state, &raw).unwrap_or(raw);
    let n = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 64 {
        eprintln!(
            "[bink-file] open path={path:?} access={access:#010x} share={share} disposition={disposition} flags={flags:#010x} narrow={narrow}"
        );
    }
}

/// Capped movie transfer trace (reads and writes): `offset` is the
/// 64-bit file offset the transfer read or wrote at, `transferred`
/// the bytes it placed. First 32 movie transfers, then every 256th.
fn trace_bink_file_io(
    path: &str,
    handle: u64,
    offset: u64,
    requested: u64,
    transferred: u64,
    writing: bool,
    overlapped: bool,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    if !is_movie_path(path) {
        return;
    }
    let n = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 32 || n % 256 == 0 {
        eprintln!(
            "[bink-file] {} handle={handle:#x} path={path:?} offset={offset:#x} requested={requested} transferred={transferred} overlapped={overlapped}",
            if writing { "write" } else { "read" }
        );
    }
}

/// Capped movie seek trace: the 64-bit position a successful
/// `SetFilePointer`/`SetFilePointerEx` landed on. First 32 movie
/// seeks, then every 256th.
fn trace_bink_file_seek(path: &str, handle: u64, position: u64) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    if !is_movie_path(path) {
        return;
    }
    let n = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 32 || n % 256 == 0 {
        eprintln!(
            "[bink-file] seek handle={handle:#x} path={path:?} position={position:#x}"
        );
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
            let rooted = rooted_scheme_name(&path);
            trace_guest_path(&path, &rooted);
            return Ok(Some(rooted.into_owned()));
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
    resolve_bare_path_from(state.crt_streams().working_directory_ref(), name)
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
    // separators collapse in `root_scheme_rest`.
    let scheme_owned;
    let body: &str = match scheme_rest(&stripped) {
        // The scheme is parsed once: its remainder goes straight to the
        // root folding rather than through `scheme_rooted`'s second parse.
        Some(rest) => {
            scheme_owned = root_scheme_rest(rest);
            &scheme_owned
        }
        None => drive_letter_rest(&stripped).unwrap_or(&stripped),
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
    let resolved = super::crt::resolve_directory_folded(cwd, body);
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
            let rooted = rooted_scheme_name(&path);
            trace_guest_path(&path, &rooted);
            return Ok(Some(rooted.into_owned()));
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

    /// The introductory splash the boot flow opens is addressed through
    /// the Xbox package scheme: `xg:/xbs_splash.png`, resolved against
    /// the package (volume) root exactly as `platform:` data is. Before
    /// the scheme was recognised the colon survived into the key, name
    /// validation rejected it, and the splash lookup answered "absent"
    /// on a run whose asset root did hold the file.
    #[test]
    fn xg_scheme_anchors_at_the_volume_root() {
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1000, "xg:/xbs_splash.png");
        assert_eq!(
            read_guest_path_a(&memory, 0x1000).expect("read"),
            Some("\\xbs_splash.png".to_owned())
        );
        assert_eq!(
            guest_path_a(&memory, 0x1000).expect("read"),
            Some("xbs_splash.png".to_owned())
        );
        wide_at(&mut memory, 0x1100, "XG:\\XBS_Splash.PNG");
        assert_eq!(
            read_guest_path(&memory, 0x1100).expect("read"),
            Some("\\xbs_splash.png".to_owned())
        );
        assert_eq!(
            guest_path(&memory, 0x1100).expect("read"),
            Some("xbs_splash.png".to_owned())
        );
        // The scheme anchors wherever the working directory is, and the
        // slash-less spelling roots as well.
        assert_eq!(
            resolve_bare_path_from("sub", "xg:/xbs_splash.png"),
            Some("xbs_splash.png".to_owned())
        );
        assert_eq!(
            resolve_bare_path_from("sub", "xg:xbs_splash.png"),
            Some("xbs_splash.png".to_owned())
        );
        assert_eq!(
            resolve_bare_path_from("", "xg:\\data\\x.rpf"),
            Some("data\\x.rpf".to_owned())
        );
        // Only the exact scheme maps: a near-miss keeps its colon and
        // stays the invalid name it always was.
        assert_eq!(resolve_bare_path_from("sub", "xgx:/xbs_splash.png"), None);
        assert_eq!(resolve_bare_path_from("sub", "xgsub:/x"), None);
    }

    /// The `[bink-file]` trace filter matches the movie spellings in
    /// both forms it is applied to (resolved bare keys and the readers'
    /// rooted forms) and nothing else: ordinary archives and shaders
    /// stay untraced.
    #[test]
    fn movie_path_filter_matches_movie_spellings_only() {
        use super::is_movie_path;
        for path in [
            "movies\\intro.bik",
            "\\movies\\intro.bik",
            "intro.bik",
            "media\\a.bk2",
            "movies.rpf",
            // Rooted/drive spellings of the archive: the readers fold
            // `G:\movies.rpf` to `\movies.rpf`, and the bare keys the
            // drive stores may carry a directory (`data\movies.rpf`).
            "\\movies.rpf",
            "data\\movies.rpf",
            "\\data\\movies.rpf",
            "movies\\intro.bk2",
        ] {
            assert!(is_movie_path(path), "expected movie path: {path:?}");
        }
        for path in [
            "levels.rpf",
            "data\\levels.rpf",
            "movies2\\intro.bik.bak",
            "shaders\\v2\\tex.pso",
            "xbs_splash.png",
            "notmovies.rpf",
            "\\notmovies.rpf",
            "data\\notmovies.rpf",
        ] {
            assert!(!is_movie_path(path), "expected non-movie path: {path:?}");
        }
    }
}
