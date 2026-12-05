// SPDX-License-Identifier: GPL-3.0-or-later

//! The opt-in package drive `P:` as original x86-64 PE guests see it, on the
//! interpreter and on the ARM64 translator. The guest checks what each call
//! answers and exits with the failing line of `entry.c`. The host fills the
//! package directory with its own bytes, then checks the directories: nothing
//! outside the overlay may ever change.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::ENTRY_RETURN;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::pe::ParsedPe;
use xenora_loader::scheduler::{Outcome, Scheduler};
use xenora_loader::services::{PackageDriveConfig, PackageDriveError};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[derive(Clone, Copy, Debug)]
enum Engine {
    Translator,
    Interpreter,
}

const ENGINES: [Engine; 2] = [Engine::Translator, Engine::Interpreter];

/// A temporary directory removed when the test ends.
struct Tree(PathBuf);

impl Tree {
    fn empty(name: &str) -> Self {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "package-drive-{name}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    /// `package/` as the guest expects it, and `outside/` beside it, which
    /// only links lead to.
    fn with_package(name: &str) -> Self {
        let tree = Self::empty(name);
        let level: Vec<u8> = (0..12345u32)
            .map(|offset| u8::try_from((offset * 31 + 7) % 251).unwrap())
            .collect();
        let files: [(&str, &[u8]); 12] = [
            ("package/assets/level.bin", &level),
            ("package/assets/Notes.TXT", b"notes\n"),
            ("package/assets/.xnwhiteout-level.bin", b""),
            ("package/config.ini", b"mode=package\n"),
            ("package/Docs/Readme.txt", b"readme\n"),
            ("package/doomed.txt", b"doomed\n"),
            ("package/moved/from.txt", b"travel\n"),
            ("package/scratch.dat", &[b'S'; 4000]),
            ("package/untouched.bin", &[b'U'; 64]),
            ("package/mapped.src", &[b'm'; 32]),
            ("package/crt/read.txt", b"alpha\nbeta\n"),
            ("outside/secret.txt", b"secret"),
        ];
        for (path, bytes) in files {
            tree.put(path, bytes);
        }
        for (link, target) in [
            ("package/link-out", "../outside/secret.txt"),
            ("package/linkdir", "../outside"),
        ] {
            std::os::unix::fs::symlink(target, tree.path(link)).unwrap();
        }
        tree
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    fn put(&self, relative: &str, bytes: &[u8]) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn drive(&self, overlay: bool) -> PackageDriveConfig {
        PackageDriveConfig {
            package_root: self.path("package"),
            overlay_root: overlay.then(|| self.path("overlay")),
        }
    }

    /// Everything the guest must never change.
    fn protected(&self) -> [BTreeMap<String, Entry>; 2] {
        [
            snapshot(&self.path("package")),
            snapshot(&self.path("outside")),
        ]
    }

    /// The files of the overlay, by relative path.
    fn overlay_files(&self) -> BTreeMap<String, Vec<u8>> {
        snapshot(&self.path("overlay"))
            .into_iter()
            .filter_map(|(name, entry)| match entry {
                Entry::File(bytes) => Some((name, bytes)),
                Entry::Directory => None,
                Entry::Link(target) => panic!("link {name} -> {}", target.display()),
            })
            .collect()
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Entry {
    Directory,
    File(Vec<u8>),
    Link(PathBuf),
}

fn snapshot(root: &Path) -> BTreeMap<String, Entry> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            let kind = fs::symlink_metadata(&path).unwrap().file_type();
            let value = if kind.is_symlink() {
                Entry::Link(fs::read_link(&path).unwrap())
            } else if kind.is_dir() {
                pending.push(path);
                Entry::Directory
            } else {
                Entry::File(fs::read(&path).unwrap())
            };
            found.insert(name, value);
        }
    }
    found
}

fn expected(files: &[(&str, &[u8])]) -> BTreeMap<String, Vec<u8>> {
    files
        .iter()
        .map(|&(name, bytes)| (name.to_owned(), bytes.to_vec()))
        .collect()
}

fn image() -> &'static [u8] {
    static IMAGE: OnceLock<Vec<u8>> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let output = Tree::empty("fixture");
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/guest-package-overlay-vfs/build.sh");
        let build = Command::new("sh")
            .arg(script)
            .arg(&output.0)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{}{}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        fs::read(output.path("guest-package-overlay-vfs.exe")).unwrap()
    })
}

fn layout() -> StartupLayout {
    StartupLayout {
        image_base: 0x1_5000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    }
}

fn map(memory: &mut GuestMemory, region: std::ops::Range<u64>) {
    memory
        .map_region(
            region.start,
            usize::try_from(region.end - region.start).unwrap(),
            MemoryPermissions::READ_WRITE,
        )
        .unwrap();
}

/// The initial context of this TLS-free executable at its preferred base.
fn interpreter_context(image: &[u8], registry: &mut ImportRegistry) -> (GuestMemory, CpuState) {
    let layout = layout();
    let pe = ParsedPe::parse(image).unwrap();
    assert_eq!(pe.image_base, layout.image_base);
    let mut loaded = pe.load_into_memory(image).unwrap();
    let memory = &mut loaded.memory;
    map(memory, layout.stack_range(Some(image)).unwrap());
    map(memory, layout.tls_array_range().unwrap());
    let teb = layout.teb_range().unwrap();
    let gs_base = teb.start;
    map(memory, teb);
    memory.write_u64(gs_base + 0x30, gs_base).unwrap();
    memory.write_u64(gs_base + 0x58, layout.tls_base).unwrap();
    registry
        .bind_imports(&pe, image, pe.image_base, memory)
        .unwrap();
    let rsp = layout.stack_top - 40;
    memory.write_u64(rsp, ENTRY_RETURN).unwrap();
    let mut cpu = CpuState::new(loaded.entry_point, rsp);
    cpu.gs_base = gs_base;
    (loaded.memory, cpu)
}

/// How one run of the guest ended.
enum Ending {
    Exited(u32),
    OutOfBudget,
    Other(String),
}

/// Runs one scenario of the guest in a fresh process state.
fn start(
    engine: Engine,
    scenario: &str,
    drive: Option<&PackageDriveConfig>,
    budget: usize,
) -> (Arc<ServicesState>, Ending) {
    const QUANTUM: usize = 1024;
    let image = image();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    if let Some(drive) = drive {
        state.mount_package_drive(drive).unwrap();
    }
    state.set_environment_variable("XENORA_SCENARIO", Some(scenario));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let ending = match engine {
        Engine::Translator => {
            let result = run_synthetic_startup_scheduled(
                image,
                layout(),
                registry,
                Arc::clone(&state),
                budget,
                QUANTUM,
                |_| {},
            )
            .unwrap();
            match result.execution.exit_reason {
                ExitReason::ProcessExit(status) => Ending::Exited(status),
                ExitReason::StepLimitExceeded => Ending::OutOfBudget,
                other => Ending::Other(format!("{other:?}")),
            }
        }
        Engine::Interpreter => {
            let (mut memory, cpu) = interpreter_context(image, &mut registry);
            let report = Scheduler::new(Arc::clone(&state), QUANTUM)
                .run_interpreter(&registry, &mut memory, &cpu, budget)
                .unwrap();
            match report.outcome {
                Outcome::Fault {
                    reason: ExitReason::ProcessExit(status),
                    ..
                } => Ending::Exited(status),
                Outcome::BudgetExhausted => Ending::OutOfBudget,
                other => Ending::Other(format!("{other:?}")),
            }
        }
    };
    (state, ending)
}

/// Runs a scenario that has to exit with status 0.
fn run(engine: Engine, scenario: &str, drive: Option<&PackageDriveConfig>) -> Arc<ServicesState> {
    let (state, ending) = start(engine, scenario, drive, 5_000_000);
    match ending {
        Ending::Exited(0) => state,
        Ending::Exited(line) => panic!("{scenario} on {engine:?} failed at entry.c:{line}"),
        Ending::OutOfBudget => panic!("{scenario} on {engine:?} ran out of budget"),
        Ending::Other(reason) => panic!("{scenario} on {engine:?} stopped: {reason}"),
    }
}

/// Runs a scenario that never ends until its instruction budget is gone.
fn stopped_by_budget(
    engine: Engine,
    scenario: &str,
    drive: &PackageDriveConfig,
) -> Arc<ServicesState> {
    let (state, ending) = start(engine, scenario, Some(drive), 20_000);
    match ending {
        Ending::OutOfBudget => state,
        Ending::Exited(status) => panic!("{scenario} on {engine:?} exited with {status}"),
        Ending::Other(reason) => panic!("{scenario} on {engine:?} stopped: {reason}"),
    }
}

/// A scenario that closes everything it opens, followed by the host's final
/// synchronization.
fn run_closed(engine: Engine, scenario: &str, drive: &PackageDriveConfig) {
    let state = run(engine, scenario, Some(drive));
    assert_eq!(state.open_handle_count(), 0, "{engine:?} {scenario}");
    state.sync_package_drive().unwrap();
}

#[test]
fn a_read_only_mount_serves_reads_and_listings_and_refuses_every_change() {
    for engine in ENGINES {
        let tree = Tree::with_package("read-only");
        let before = snapshot(&tree.0);
        for scenario in ["read", "deny"] {
            run_closed(engine, scenario, &tree.drive(false));
        }
        assert_eq!(snapshot(&tree.0), before, "{engine:?}");
    }
}

#[test]
fn changes_stay_in_the_overlay_and_a_later_session_reads_them() {
    let mapped = [b"M".as_slice(), &[b'm'; 31]].concat();
    let changed = expected(&[
        ("P/Docs/Readme.txt", b"readme\nappended\n"),
        ("P/assets/Notes.TXT", b"replaced"),
        ("P/config.ini", b"mode=OVERLAY\n"),
        ("P/mapped.src", &mapped),
        ("P/saves/Settings.cfg", b"volume=7\n"),
        ("P/scratch.dat", b"short"),
    ]);
    for writer in ENGINES {
        let tree = Tree::with_package("copy-on-write");
        let protected = tree.protected();
        let drive = tree.drive(true);
        run_closed(writer, "write", &drive);
        assert_eq!(tree.protected(), protected, "{writer:?}");
        assert_eq!(tree.overlay_files(), changed, "{writer:?}");
        for reader in ENGINES {
            run_closed(reader, "reread", &drive);
        }
        assert_eq!(tree.protected(), protected, "{writer:?}");
        assert_eq!(tree.overlay_files(), changed, "{writer:?}");
    }
}

#[test]
fn deleted_and_moved_package_files_stay_hidden_without_touching_the_package() {
    let changed = expected(&[
        ("P/.xnwhiteout-doomed.txt", b""),
        ("P/moved/.xnwhiteout-from.txt", b""),
        ("P/moved/to.txt", b"other"),
    ]);
    for writer in ENGINES {
        let tree = Tree::with_package("whiteout");
        let protected = tree.protected();
        let drive = tree.drive(true);
        run_closed(writer, "delete", &drive);
        for reader in ENGINES {
            run_closed(reader, "after-delete", &drive);
        }
        assert_eq!(tree.protected(), protected, "{writer:?}");
        assert_eq!(tree.overlay_files(), changed, "{writer:?}");
    }
}

#[test]
fn traversal_reserved_names_links_and_sharing_conflicts_change_nothing() {
    for engine in ENGINES {
        let tree = Tree::with_package("guards");
        let protected = tree.protected();
        run_closed(engine, "guards", &tree.drive(true));
        assert_eq!(tree.protected(), protected, "{engine:?}");
        assert_eq!(tree.overlay_files(), BTreeMap::new(), "{engine:?}");
        assert!(!tree.path("escape.txt").exists());
    }
}

#[test]
fn the_file_and_overlay_byte_bounds_stop_growth() {
    for engine in ENGINES {
        let tree = Tree::with_package("bounds");
        // Sparse host files: they count against the bound without using disk.
        fs::create_dir_all(tree.path("overlay/P")).unwrap();
        for index in 0..4 {
            let fill = fs::File::create(tree.path(&format!("overlay/P/fill{index}.bin"))).unwrap();
            fill.set_len(60 << 20).unwrap();
        }
        run_closed(engine, "bounds", &tree.drive(true));
        let extra = fs::metadata(tree.path("overlay/P/extra.bin")).unwrap();
        assert_eq!(extra.len(), 1 << 20, "{engine:?}");
    }
}

#[test]
fn open_handles_still_answer_when_the_content_cache_is_full() {
    for engine in ENGINES {
        let tree = Tree::with_package("crowded");
        let protected = tree.protected();
        run_closed(engine, "crowded", &tree.drive(true));
        assert_eq!(tree.protected(), protected, "{engine:?}");
        let overlay = tree.overlay_files();
        assert_eq!(overlay.len(), 512, "{engine:?}");
        assert!(overlay.values().all(Vec::is_empty), "{engine:?}");
    }
}

#[test]
fn the_c_runtime_follows_the_package_drive() {
    for engine in ENGINES {
        let tree = Tree::with_package("crt");
        let protected = tree.protected();
        run_closed(engine, "crt", &tree.drive(true));
        assert_eq!(tree.protected(), protected, "{engine:?}");
        assert_eq!(
            tree.overlay_files(),
            expected(&[
                ("P/.xnwhiteout-config.ini", b""),
                ("P/crt/read.txt", b"alpha+beta\n"),
            ]),
            "{engine:?}"
        );
        assert!(tree.path("overlay/P/crt/Folder").is_dir(), "{engine:?}");
    }
}

#[test]
fn without_a_mount_package_names_reach_no_host_file() {
    for engine in ENGINES {
        let state = run(engine, "unmounted", None);
        assert_eq!(state.open_handle_count(), 0, "{engine:?}");
        assert_eq!(
            state.file_contents(r"C:\plain.txt").as_deref(),
            Some(b"plain".as_slice())
        );
        state.sync_package_drive().unwrap();
    }
}

#[test]
fn services_without_a_package_route_never_fall_back_to_the_synthetic_drive() {
    for engine in ENGINES {
        let tree = Tree::with_package("unrouted");
        let protected = tree.protected();
        run_closed(engine, "unrouted", &tree.drive(true));
        assert_eq!(tree.protected(), protected, "{engine:?}");
        assert_eq!(tree.overlay_files(), BTreeMap::new(), "{engine:?}");
    }
}

#[test]
fn process_exit_commits_a_handle_left_open() {
    for engine in ENGINES {
        let tree = Tree::with_package("left-open");
        let state = run(engine, "leave-open", Some(&tree.drive(true)));
        assert_eq!(state.open_handle_count(), 0, "{engine:?}");
        assert_eq!(
            tree.overlay_files(),
            expected(&[("P/left-open.txt", b"left open")]),
            "{engine:?}"
        );
    }
}

#[test]
fn an_interrupted_guest_is_committed_by_the_host_synchronization() {
    for engine in ENGINES {
        let tree = Tree::with_package("interrupted");
        let state = stopped_by_budget(engine, "interrupted", &tree.drive(true));
        assert_eq!(state.open_handle_count(), 1, "{engine:?}");
        // Creation is recorded at once, the content when something commits it.
        assert_eq!(
            tree.overlay_files(),
            expected(&[("P/left-open.txt", b"")]),
            "{engine:?}"
        );
        state.sync_package_drive().unwrap();
        assert_eq!(
            tree.overlay_files(),
            expected(&[("P/left-open.txt", b"left open")]),
            "{engine:?}"
        );
    }
}

#[test]
fn the_host_mount_refuses_links_overlap_and_a_second_drive() {
    let tree = Tree::with_package("admission");
    let protected = tree.protected();
    let fresh = || ServicesState::new(Arc::new(MockClock::new(0)));
    let refused = |package_root: PathBuf, overlay_root: Option<PathBuf>| {
        let config = PackageDriveConfig {
            package_root,
            overlay_root,
        };
        assert!(
            matches!(
                fresh().mount_package_drive(&config),
                Err(PackageDriveError::Mount(_))
            ),
            "{config:?}"
        );
    };

    std::os::unix::fs::symlink(tree.path("package"), tree.path("package-link")).unwrap();
    fs::create_dir(tree.path("real-overlay")).unwrap();
    std::os::unix::fs::symlink(tree.path("real-overlay"), tree.path("overlay-link")).unwrap();
    fs::create_dir(tree.path("linked-overlay")).unwrap();
    std::os::unix::fs::symlink(tree.path("outside"), tree.path("linked-overlay/P")).unwrap();

    refused(tree.path("absent"), None);
    refused(tree.path("package/config.ini"), None);
    refused(tree.path("package-link"), None);
    refused(tree.path("package"), Some(tree.path("package")));
    refused(tree.path("package"), Some(tree.path("package/changes")));
    refused(tree.path("package"), Some(tree.0.clone()));
    refused(tree.path("package"), Some(tree.path("overlay-link")));
    refused(tree.path("package"), Some(tree.path("linked-overlay")));
    assert_eq!(tree.protected(), protected);

    let state = fresh();
    state.mount_package_drive(&tree.drive(true)).unwrap();
    assert_eq!(
        state.mount_package_drive(&tree.drive(false)),
        Err(PackageDriveError::AlreadyMounted)
    );
}
