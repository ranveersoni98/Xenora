#[cfg(test)]
mod tests {
    use super::super::ObjectState;
    use super::{
        EPOCH_FILETIME3, create_file_typed, find_first_file_typed, get_file_attributes_typed,
        read_guest_path, read_guest_path_a, read_write_file_typed,
    };
    use crate::memory::GuestMemory;
    use crate::services::{Clock, MockClock, ServicesState};
    use std::sync::Arc;

    #[test]
    fn phoenix_cxii_multiple_asset_snapshots() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let a = vec![0x5a; 8880];
        let b = vec![0xa5; 7 * 1024 * 1024];
        assert!(state.provision_asset_snapshot("small.rpf", &a).is_ok());
        assert!(state.provision_asset_snapshot("large.rpf", &b).is_ok());
        assert_eq!(
            state.file_contents("small.rpf").as_deref(),
            Some(a.as_slice())
        );
        assert_eq!(
            state.file_contents("large.rpf").as_deref(),
            Some(b.as_slice())
        );
        assert!(state.provision_fixture_data("oversize.txt", &b).is_err());
        assert!(
            state
                .provision_asset_snapshot("LARGE.RPF", b"replacement")
                .is_err()
        );
        assert!(
            state
                .provision_asset_snapshot("../outside.rpf", &a)
                .is_err()
        );
        // Nonzero bytes consume actual sparse page storage. The two extra
        // 7 MiB admissions would exceed the unchanged 16 MiB drive limit.
        assert!(state.provision_asset_snapshot("extra.rpf", &b).is_ok());
        assert!(state.provision_asset_snapshot("excess.rpf", &b).is_err());
        assert!(state.file_contents("excess.rpf").is_none());
        assert_eq!(
            state.file_contents("large.rpf").as_deref(),
            Some(b.as_slice())
        );
    }

    #[test]
    fn phoenix_cvi_asset_snapshot_contract() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut memory = mapped_memory();
        let bytes = b"\x00\x01\xffauthored-binary-test";
        assert!(state.provision_fixture_data("sample.rpf", bytes).is_err());
        assert!(state.provision_asset_snapshot("Sample.rpf", bytes).is_ok());
        assert_eq!(
            state.file_contents("sample.rpf").as_deref(),
            Some(bytes.as_slice())
        );
        assert!(
            state
                .provision_asset_snapshot("SAMPLE.RPF", b"replacement")
                .is_err()
        );
        assert_eq!(
            state.file_contents("sample.rpf").as_deref(),
            Some(bytes.as_slice())
        );
        for bad in [
            "",
            "../outside.rpf",
            "C:\\outside.rpf",
            "nested/file.rpf",
            "file.exe",
            ".hidden.rpf",
        ] {
            assert!(state.provision_asset_snapshot(bad, bytes).is_err());
        }
        assert!(
            state
                .provision_asset_snapshot("oversize.rpf", &vec![0; 8 * 1024 * 1024 + 1])
                .is_err()
        );
        narrow_at(&mut memory, 0x1000, "C:\\Sample.rpf");
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1000, true),
            Ok(0x80)
        );
        let wide: Vec<u8> = "sample.rpf\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        memory.write_bytes(0x1100, &wide).unwrap();
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1100, false),
            Ok(0x80)
        );
    }

    #[test]
    fn phoenix_xxx_fixture_data_snapshot() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut memory = mapped_memory();
        let bytes = b"<Fixture><Value>42</Value></Fixture>";
        assert!(state.provision_fixture_data("Authored.xml", bytes).is_ok());
        assert_eq!(
            state.file_contents("C:\\AUTHORED.XML").as_deref(),
            Some(bytes.as_slice())
        );
        assert!(
            state
                .provision_fixture_data("authored.XML", b"overwrite")
                .is_err()
        );
        for bad in [
            "",
            "..\\outside.xml",
            "C:\\outside.xml",
            "a/b.xml",
            "a.dll",
            "a.exe",
        ] {
            assert!(state.provision_fixture_data(bad, b"x").is_err());
        }
        assert!(
            state
                .provision_fixture_data("big.txt", &vec![0u8; 1024 * 1024 + 1])
                .is_err()
        );
        narrow_at(&mut memory, 0x1000, "C:\\Authored.xml");
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1000, true),
            Ok(0x80)
        );
        let wide: Vec<u8> = "C:\\Authored.xml\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        memory.write_bytes(0x1100, &wide).unwrap();
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1100, false),
            Ok(0x80)
        );
        assert_eq!(
            state.file_contents("authored.xml").as_deref(),
            Some(bytes.as_slice())
        );
        let other = ServicesState::new(Arc::new(MockClock::new(0)));
        assert!(other.file_contents("authored.xml").is_none());
    }

    #[test]
    fn drive_root_has_directory_attributes_in_both_path_widths() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1000, "C:\\");
        let wide: Vec<u8> = "C:\\\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        memory.write_bytes(0x1100, &wide).unwrap();
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1000, true),
            Ok(0x10)
        );
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1100, false),
            Ok(0x10)
        );
        memory.write_u16(0x1100, 0).unwrap();
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1100, false),
            Ok(u32::MAX as u64)
        );
    }

    fn narrow_at(memory: &mut GuestMemory, address: u64, text: &str) {
        memory.write_bytes(address, text.as_bytes()).expect("write");
        memory
            .write_u8(address + text.len() as u64, 0)
            .expect("terminator");
    }

    fn mapped_memory() -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, crate::memory::MemoryPermissions::READ_WRITE)
            .expect("map");
        memory
    }

    /// The write time moves with the clock on creation, writes and
    /// truncation, exactly as Windows moves it: creation and access stay at
    /// the birth, and a bare drive without a clock stamps the fixed epoch
    /// as before. The freshness lattice of `find -newer` and make's
    /// rebuild decisions reads exactly this.
    #[test]
    fn file_times_follow_the_drive_clock() {
        use std::sync::Arc;
        let clock = Arc::new(crate::services::MockClock::new(
            EPOCH_FILETIME3[0] + 10_000_000,
        ));
        let mut objects = ObjectState {
            clock: Some(Arc::clone(&clock) as Arc<dyn crate::services::Clock>),
            ..ObjectState::default()
        };
        let born = clock.now_filetime();
        assert!(objects.drive_create("timed.txt"));
        assert_eq!(objects.file_times["timed.txt"], [born; 3]);
        // A write later moves only the write time.
        clock.advance(10_000_000);
        let written = clock.now_filetime();
        assert_eq!(objects.drive_write("timed.txt", 0, b"abc"), Some(true));
        assert_eq!(objects.file_times["timed.txt"], [born, born, written]);
        // Truncation is a write: the write time moves again.
        clock.advance(10_000_000);
        let truncated = clock.now_filetime();
        assert!(objects.drive_truncate("timed.txt"));
        assert_eq!(objects.file_times["timed.txt"], [born, born, truncated]);
        // A bare drive stamps the fixed epoch exactly as before.
        let mut bare = ObjectState::default();
        assert!(bare.drive_create("plain.txt"));
        assert_eq!(bare.file_times["plain.txt"], EPOCH_FILETIME3);
        assert_eq!(bare.drive_write("plain.txt", 0, b"x"), Some(true));
        assert_eq!(bare.file_times["plain.txt"], EPOCH_FILETIME3);
    }

    /// Unicode names are the names NTFS holds: the narrow path arrives as
    /// the UTF-8 of the process code page, and the folding is the Unicode
    /// lowercase, so `fünf.txt` and `FÜNF.TXT` name the one file exactly as
    /// `plain.txt` and `PLAIN.TXT` do. Before the acceptance the CRT entry
    /// point rejected every non-ASCII name outright (#1510).
    #[test]
    fn unicode_names_fold_like_the_ascii_ones() {
        assert_eq!(
            ObjectState::drive_path("fünf.txt".as_bytes()),
            Some("fünf.txt".to_owned())
        );
        // The uppercase form folds onto the same key, accented letters
        // included - pure ASCII folding would leave the Ü untouched.
        assert_eq!(
            ObjectState::drive_path("FÜNF.TXT".as_bytes()),
            Some("fünf.txt".to_owned())
        );
        // ASCII folding is unchanged.
        assert_eq!(
            ObjectState::drive_path(b"PLAIN.TXT"),
            Some("plain.txt".to_owned())
        );
        let mut objects = ObjectState::default();
        assert!(objects.drive_create("fünf.txt"));
        objects.drive_write("fünf.txt", 0, "données".as_bytes());
        assert_eq!(
            objects.drive_file_bytes("fünf.txt").as_deref(),
            Some("données".as_bytes())
        );
    }

    /// Hard links share the one file under several names, exactly as the
    /// directory entries of Windows do: content written through either name
    /// reads back through both, deleting one name keeps the file alive
    /// through the other - with the first surviving alias taking over the
    /// canonical entry when the canonical name goes - and renaming a link
    /// moves only that name.
    #[test]
    fn hard_links_share_one_file_under_several_names() {
        let mut objects = ObjectState::default();
        objects.directories.insert("d".to_owned());
        assert!(objects.drive_create("d\\orig"));
        objects.drive_write("d\\orig", 0, b"one");

        // The link is a second name of the same file, not a copy.
        assert!(objects.drive_hardlink("d\\orig", "d\\alias"));
        assert_eq!(
            objects.drive_file_bytes("d\\alias").as_deref(),
            Some(b"one".as_slice())
        );
        // A write through either name is visible through both.
        objects.drive_write("d\\alias", 3, b"two");
        assert_eq!(
            objects.drive_file_bytes("d\\orig").as_deref(),
            Some(b"onetwo".as_slice())
        );
        objects.drive_write("d\\orig", 6, b"three");
        assert_eq!(
            objects.drive_file_bytes("d\\alias").as_deref(),
            Some(b"onetwothree".as_slice())
        );

        // Linking a link links the file rather than chaining.
        assert!(objects.drive_hardlink("d\\alias", "d\\second"));
        assert_eq!(
            objects.hardlinks.get("d\\second").map(String::as_str),
            Some("d\\orig")
        );

        // Deleting an alias only drops that name.
        assert!(objects.drive_remove("d\\second"));
        assert_eq!(
            objects.drive_file_bytes("d\\orig").as_deref(),
            Some(b"onetwothree".as_slice())
        );

        // Deleting the canonical name promotes a surviving alias, and the
        // file lives on under it.
        assert!(objects.drive_remove("d\\orig"));
        assert_eq!(objects.drive_file_len("d\\orig"), None);
        assert_eq!(
            objects.drive_file_bytes("d\\alias").as_deref(),
            Some(b"onetwothree".as_slice())
        );
        assert!(!objects.hardlinks.contains_key("d\\alias"));

        // A further write through the survivor keeps the file growing.
        objects.drive_write("d\\alias", 11, b"!");
        assert_eq!(
            objects.drive_file_bytes("d\\alias").as_deref(),
            Some(b"onetwothree!".as_slice())
        );
        // The last name dying ends the file.
        assert!(objects.drive_remove("d\\alias"));
        assert_eq!(objects.drive_file_len("d\\alias"), None);
    }

    /// Hard link naming rules: the target must be a file, the link name
    /// must be free, and chmod through either name marks the one file.
    #[test]
    fn hard_link_names_follow_the_one_file_rules() {
        let mut objects = ObjectState::default();
        objects.directories.insert("d".to_owned());
        assert!(objects.drive_create("d\\orig"));
        // A missing target cannot be linked, nor can a directory.
        assert!(!objects.drive_hardlink("d\\missing", "d\\link"));
        assert!(objects.drive_mkdir("d\\sub").is_ok());
        assert!(!objects.drive_hardlink("d\\sub", "d\\link"));
        // A taken name cannot become a link.
        assert!(objects.drive_create("d\\taken"));
        assert!(!objects.drive_hardlink("d\\orig", "d\\taken"));
        assert!(objects.drive_hardlink("d\\orig", "d\\alias"));
        // The alias name is taken now: nothing else may claim it.
        assert!(!objects.drive_hardlink("d\\taken", "d\\alias"));
        // chmod through the alias marks the one file behind both names.
        assert!(objects.drive_chmod("d\\alias", true));
        assert!(objects.drive_is_readonly("d\\orig"));
        assert_eq!(objects.drive_write("d\\orig", 0, b"x"), Some(false));
        assert_eq!(objects.drive_write("d\\alias", 0, b"x"), Some(false));
        // A read-only file keeps its names, exactly as Windows refuses the
        // deletion of the file rather than of one directory entry.
        assert!(!objects.drive_remove("d\\orig"));
        assert!(!objects.drive_remove("d\\alias"));
        assert!(objects.drive_chmod("d\\orig", false));
        assert!(!objects.drive_is_readonly("d\\alias"));
    }

    /// Symlinks resolve relatively to their own parent directory, anchor
    /// absolute targets at the volume root, and answer their missing target
    /// when dangling - while removal, renaming and cycles keep the shapes
    /// Windows reparse points keep.
    #[test]
    fn symlinks_resolve_survive_and_terminate() {
        let mut objects = ObjectState::default();
        objects.directories.insert("dir".to_owned());
        assert!(objects.drive_create("dir\\real.txt"));
        objects.drive_write("dir\\real.txt", 0, b"content");
        // A link beside its target resolves relatively to its own parent.
        assert!(objects.drive_symlink("real.txt", "dir\\link.txt"));
        assert_eq!(
            objects.drive_follow("dir\\link.txt", true).as_deref(),
            Some("dir\\real.txt")
        );
        // An absolute target anchors at the volume root.
        assert!(objects.drive_symlink("\\dir\\real.txt", "dir\\abs.txt"));
        assert_eq!(
            objects.drive_follow("dir\\abs.txt", true).as_deref(),
            Some("dir\\real.txt")
        );
        // A dangling link still answers its missing target.
        assert!(objects.drive_symlink("missing.txt", "dir\\dang.txt"));
        assert_eq!(
            objects.drive_follow("dir\\dang.txt", true).as_deref(),
            Some("dir\\missing.txt")
        );
        // Removing the link itself leaves the target untouched.
        assert!(objects.drive_remove("dir\\link.txt"));
        assert!(objects.files.contains_key("dir\\real.txt"));
        assert!(objects.symlinks.contains_key("dir\\dang.txt"));
        // Cycles terminate at the reparse limit rather than looping.
        assert!(objects.drive_symlink("b.txt", "dir\\a.txt"));
        assert!(objects.drive_symlink("a.txt", "dir\\b.txt"));
        assert_eq!(objects.drive_follow("dir\\a.txt", true), None);
        // Renaming the link carries its target text with the name.
        assert!(objects.drive_symlink("\\dir\\real.txt", "dir\\mv.txt"));
        objects.drive_rename("dir\\mv.txt", "dir\\moved.txt");
        assert_eq!(
            objects.symlinks.get("dir\\moved.txt").map(String::as_str),
            Some("\\dir\\real.txt")
        );
        // Dot segments inside the link text resolve lexically.
        assert!(objects.drive_symlink("sub\\..\\real.txt", "dir\\dots.txt"));
        assert_eq!(
            objects.drive_follow("dir\\dots.txt", true).as_deref(),
            Some("dir\\real.txt")
        );
        // A `..` climbing out of the link's parent resolves after the
        // join: the target text alone cannot express the climb.
        objects.directories.insert("dir\\sub".to_owned());
        assert!(objects.drive_symlink("..\\real.txt", "dir\\sub\\up.txt"));
        assert_eq!(
            objects.drive_follow("dir\\sub\\up.txt", true).as_deref(),
            Some("dir\\real.txt")
        );
    }

    /// Renaming a hard link moves only that name; renaming the canonical
    /// name carries the aliases along to the file's new home.
    #[test]
    fn hard_link_renames_move_names_not_files() {
        let mut objects = ObjectState::default();
        objects.directories.insert("d".to_owned());
        assert!(objects.drive_create("d\\orig"));
        objects.drive_write("d\\orig", 0, b"data");
        assert!(objects.drive_hardlink("d\\orig", "d\\alias"));
        // Moving the alias leaves the canonical name and content alone.
        objects.drive_rename("d\\alias", "d\\renamed");
        assert_eq!(
            objects.drive_file_bytes("d\\orig").as_deref(),
            Some(b"data".as_slice())
        );
        assert_eq!(
            objects.drive_file_bytes("d\\renamed").as_deref(),
            Some(b"data".as_slice())
        );
        assert_eq!(objects.drive_file_len("d\\alias"), None);
        // Moving the canonical name carries the alias along.
        objects.drive_rename("d\\orig", "d\\moved");
        assert_eq!(
            objects.drive_file_bytes("d\\renamed").as_deref(),
            Some(b"data".as_slice())
        );
        assert_eq!(
            objects.hardlinks.get("d\\renamed").map(String::as_str),
            Some("d\\moved")
        );
    }

    /// A drive-rooted path keeps its anchor through the kernel32 path
    /// readers exactly as it does on Windows: `c:\f` is absolute, so it
    /// reads as the rooted `\f` rather than the relative `f` - which would
    /// resolve against the working directory and stop resolving the moment
    /// the process leaves its start directory. busybox-w32 stats its own
    /// executable through this very path before every spawn, and the spawn
    /// broke after `cd` because the absolute answer of GetModuleFileName
    /// lost its anchor here (#1342).
    #[test]
    fn drive_rooted_paths_keep_their_anchor_through_the_readers() {
        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1000, "c:\\d\\f");
        assert_eq!(
            read_guest_path_a(&memory, 0x1000).expect("read"),
            Some("\\d\\f".to_owned())
        );
        narrow_at(&mut memory, 0x1100, "C:/d/f");
        assert_eq!(
            read_guest_path_a(&memory, 0x1100).expect("read"),
            Some("\\d\\f".to_owned())
        );
        // A relative name keeps no anchor, so the working directory still
        // reaches it.
        narrow_at(&mut memory, 0x1200, "d\\f");
        assert_eq!(
            read_guest_path_a(&memory, 0x1200).expect("read"),
            Some("d\\f".to_owned())
        );
        // An already-rooted name is unchanged, as is a drive-relative one.
        narrow_at(&mut memory, 0x1300, "\\d\\f");
        assert_eq!(
            read_guest_path_a(&memory, 0x1300).expect("read"),
            Some("\\d\\f".to_owned())
        );
        // The wide reader canonicalises the same way.
        let wide: Vec<u16> = "c:\\d\\f".encode_utf16().collect();
        for (index, unit) in wide.iter().enumerate() {
            memory
                .write_u16(0x1400 + index as u64 * 2, *unit)
                .expect("write");
        }
        memory
            .write_u16(0x1400 + wide.len() as u64 * 2, 0)
            .expect("terminator");
        assert_eq!(
            read_guest_path(&memory, 0x1400).expect("read"),
            Some("\\d\\f".to_owned())
        );
    }

    /// The trailing separator of the Windows path grammar: `dir/` names
    /// `dir`, as the shell's mkdir -p idiom depends on when it creates
    /// parents through the slashed form (#1270).
    #[test]
    fn drive_path_collapses_trailing_separators_to_the_directory_key() {
        assert_eq!(
            ObjectState::drive_path(b"u/").as_deref(),
            ObjectState::drive_path(b"u").as_deref()
        );
        assert_eq!(
            ObjectState::drive_path(b"a/b/").as_deref(),
            ObjectState::drive_path(b"a\\b").as_deref()
        );
        // A bare separator resolves to the root rather than vanishing into
        // an invalid key.
        assert_eq!(ObjectState::drive_path(b"/").as_deref(), Some(""));
    }

    /// mkdir of an existing directory is EEXIST, as the CRT contract busybox
    /// keys its -p continuation on (#1270).
    #[test]
    fn drive_mkdir_of_an_existing_directory_is_eexist() {
        let mut drive = ObjectState::default();
        drive.drive_mkdir("u").expect("first mkdir");
        assert_eq!(drive.drive_mkdir("u"), Err(super::super::crt_files::EEXIST));
    }

    /// The guest's `platform:/shaders/v2/...` lookup against a synthetic
    /// asset tree admitted beside the executable's drive: the scheme
    /// resolves to the root-relative admitted key through the CRT name
    /// reader, `CreateFile` and `GetFileAttributes` of both widths, in
    /// any case and with a trailing slash on the directory form; a
    /// wildcard search under the scheme enumerates the admitted file;
    /// and a missing file or directory faults with the ordinary
    /// not-found sentinel instead of the invalid-name refusal the colon
    /// used to earn.
    #[test]
    fn platform_scheme_opens_enumerates_and_reports_missing_asset_files() {
        use std::io::Write;
        let payload = b"synthetic-shader";
        let host_path = std::env::temp_dir().join(format!(
            "xenora-platform-assets-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = Cleanup(host_path.clone());
        std::fs::File::create(&host_path)
            .unwrap()
            .write_all(payload)
            .unwrap();

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state
            .provision_asset_stream(
                "Shaders\\V2\\Tex.PSO",
                std::fs::File::open(&host_path).unwrap(),
            )
            .unwrap();

        // The CRT entrance (fopen) resolves the scheme to the admitted
        // root-relative key, case folded like every drive name.
        assert_eq!(
            ObjectState::drive_path(b"platform:/shaders/v2/tex.pso").as_deref(),
            Some("shaders\\v2\\tex.pso")
        );
        {
            let objects = state.objects.lock().unwrap();
            assert_eq!(
                objects.drive_file_len("shaders\\v2\\tex.pso"),
                Some(payload.len() as u64)
            );
            assert_eq!(
                objects.drive_entry("shaders\\v2"),
                crate::services::files::DriveEntry::Directory
            );
        }

        let mut memory = mapped_memory();
        narrow_at(&mut memory, 0x1000, "platform:/shaders/v2/tex.pso");
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1000, true),
            Ok(0x80)
        );
        let wide: Vec<u16> = "PLATFORM:\\SHADERS\\V2\\TEX.PSO".encode_utf16().collect();
        for (index, unit) in wide.iter().enumerate() {
            memory
                .write_u16(0x1100 + index as u64 * 2, *unit)
                .expect("write");
        }
        memory
            .write_u16(0x1100 + wide.len() as u64 * 2, 0)
            .expect("term");
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1100, false),
            Ok(0x80)
        );
        // The directory form with its trailing slash is the directory.
        narrow_at(&mut memory, 0x1040, "platform:/shaders/v2/");
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1040, true),
            Ok(0x10)
        );

        // CreateFile (OPEN_EXISTING, read-only) opens the admitted file
        // through the scheme and reads its bytes back.
        let handle = create_file_typed(
            &state,
            0,
            &mut memory,
            0x1000,
            0x8000_0000,
            3,
            0,
            3,
            0,
            0,
            true,
        )
        .expect("open");
        assert_ne!(handle, u64::MAX);
        assert_eq!(
            read_write_file_typed(
                &state,
                0,
                &mut memory,
                handle,
                0x1500,
                payload.len() as u32,
                0x1520,
                0,
                false
            ),
            Ok(1)
        );
        let mut read_back = vec![0u8; payload.len()];
        memory
            .read_bytes(0x1500, &mut read_back)
            .expect("read back");
        assert_eq!(read_back.as_slice(), payload.as_slice());

        // Enumeration under the scheme lists the admitted file.
        narrow_at(&mut memory, 0x1180, "platform:/shaders/v2/*.pso");
        let search = find_first_file_typed(&state, 0, &mut memory, 0x1180, 0x1200, true)
            .expect("find first");
        assert_ne!(search, u64::MAX);
        let mut bytes = Vec::new();
        for index in 0..260u64 {
            let byte = memory.read_u8(0x1200 + 44 + index).expect("name");
            if byte == 0 {
                break;
            }
            bytes.push(byte);
        }
        assert_eq!(String::from_utf8(bytes).unwrap(), "tex.pso");

        // A fresh search sees new direct children, excluding both a sibling
        // with the same leading characters and a nested directory's files.
        for key in ["shaders/v20/a.pso", "shaders/v2/sub/b.pso", "shaders/v2/c.pso"] {
            state.provision_asset_stream(key, std::fs::File::open(&host_path).unwrap()).unwrap();
        }
        let next = find_first_file_typed(&state, 0, &mut memory, 0x1180, 0x1200, true)
            .expect("repeat search");
        assert_ne!(next, u64::MAX);
        assert_eq!(memory.read_u8(0x1200 + 44).unwrap(), b'c');
        assert_eq!(memory.read_u32(0x1200 + 32).unwrap(), payload.len() as u32);

        // Missing names fail as not-found, not invalid-name: the file
        // sentinel answers for a missing file, a missing directory and
        // an empty enumeration alike.
        narrow_at(&mut memory, 0x1000, "platform:/shaders/v2/missing.pso");
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1000, true),
            Ok(u32::MAX as u64)
        );
        assert_eq!(
            create_file_typed(
                &state,
                0,
                &mut memory,
                0x1000,
                0x8000_0000,
                3,
                0,
                3,
                0,
                0,
                true,
            ),
            Ok(u64::MAX)
        );
        narrow_at(&mut memory, 0x1000, "platform:/shaders/v9/tex.pso");
        assert_eq!(
            create_file_typed(
                &state,
                0,
                &mut memory,
                0x1000,
                0x8000_0000,
                3,
                0,
                3,
                0,
                0,
                true,
            ),
            Ok(u64::MAX)
        );
        narrow_at(&mut memory, 0x1180, "platform:/shaders/v9/*");
        assert_eq!(
            find_first_file_typed(&state, 0, &mut memory, 0x1180, 0x1200, true),
            Ok(u64::MAX)
        );
    }

    /// The post-latch shader-init sequence at the typed-handler level
    /// (the same functions the `CreateFileA`/`ReadFile`/`FindFirstFileA`/
    /// `FindNextFileA`/`GetFileAttributesA` registrations call): stat the
    /// `platform:/shaders/v2/` directory, enumerate `*.pso` under the
    /// scheme, then open and read each enumerated file back through the
    /// scheme. A synthetic-startup guest would need a compiled PE fixture
    /// outside this file, so the sequence runs through the typed calls.
    #[test]
    fn platform_scheme_post_latch_init_enumerates_opens_and_reads_pso_files() {
        let alpha: &[u8] = b"alpha-pso-bytes";
        let beta: &[u8] = b"beta!";
        let mut host_paths = Vec::new();
        struct Cleanup(Vec<std::path::PathBuf>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for path in &self.0 {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        for (index, (key, payload)) in [
            ("Shaders\\V2\\Alpha.PSO", alpha),
            ("shaders/v2/beta.pso", beta),
            // Admitted beside the .pso files, as a top-level `shaders`
            // payload is, but the `*.pso` enumeration must skip it.
            ("shaders\\v2\\readme.hlsl", b"hlsl-not-a-pso".as_slice()),
        ]
        .iter()
        .enumerate()
        {
            let host_path = std::env::temp_dir().join(format!(
                "xenora-platform-pso-{}-{}-{index}.bin",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::write(&host_path, payload).unwrap();
            host_paths.push(host_path.clone());
            state
                .provision_asset_stream(key, std::fs::File::open(&host_path).unwrap())
                .unwrap();
        }
        let _cleanup = Cleanup(host_paths);

        let mut memory = mapped_memory();
        // The directory, with and without its trailing slash.
        narrow_at(&mut memory, 0x1000, "platform:/shaders/v2/");
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1000, true),
            Ok(0x10) // FILE_ATTRIBUTE_DIRECTORY
        );
        narrow_at(&mut memory, 0x1020, "platform:/shaders/v2");
        assert_eq!(
            get_file_attributes_typed(&state, &mut memory, 0, 0x1020, true),
            Ok(0x10)
        );

        // Enumerate `*.pso`: sorted by name, the .hlsl beside them excluded,
        // and the search ends with the no-more-files failure return.
        let find_name = |memory: &GuestMemory| -> String {
            let mut bytes = Vec::new();
            for index in 0..260u64 {
                let byte = memory.read_u8(0x1100 + 44 + index).expect("name byte");
                if byte == 0 {
                    break;
                }
                bytes.push(byte);
            }
            String::from_utf8(bytes).unwrap()
        };
        narrow_at(&mut memory, 0x1040, "platform:/shaders/v2/*.pso");
        let search = find_first_file_typed(&state, 0, &mut memory, 0x1040, 0x1100, true)
            .expect("find first");
        assert_ne!(search, u64::MAX);
        let mut found = Vec::new();
        loop {
            assert_eq!(memory.read_u32(0x1100).expect("attributes"), 0x80);
            found.push((
                find_name(&memory),
                memory.read_u32(0x1100 + 32).expect("size low"),
            ));
            match super::find_next_file_typed(&state, 0, &mut memory, search, 0x1100, true) {
                Ok(1) => {}
                Ok(0) => break, // ERROR_NO_MORE_FILES
                other => panic!("unexpected FindNextFileA result: {other:?}"),
            }
        }
        assert_eq!(
            found,
            [
                ("alpha.pso".to_owned(), alpha.len() as u32),
                ("beta.pso".to_owned(), beta.len() as u32),
            ]
        );
        assert_eq!(super::find_close_typed(&state, 0, search), Ok(1));
        assert_eq!(super::find_close_typed(&state, 0, search), Ok(0));

        // Open and read each enumerated file through the scheme.
        for (name, payload) in [("alpha.pso", alpha), ("beta.pso", beta)] {
            narrow_at(
                &mut memory,
                0x1080,
                &format!("platform:/shaders/v2/{name}"),
            );
            assert_eq!(
                get_file_attributes_typed(&state, &mut memory, 0, 0x1080, true),
                Ok(0x80) // FILE_ATTRIBUTE_NORMAL
            );
            let handle = create_file_typed(
                &state,
                0,
                &mut memory,
                0x1080,
                0x8000_0000, // GENERIC_READ
                3,            // FILE_SHARE_READ | FILE_SHARE_WRITE
                0,
                3, // OPEN_EXISTING
                0,
                0,
                true,
            )
            .expect("CreateFileA");
            assert_ne!(handle, u64::MAX);
            assert_eq!(
                read_write_file_typed(
                    &state,
                    0,
                    &mut memory,
                    handle,
                    0x1300,
                    payload.len() as u32,
                    0x1330,
                    0,
                    false,
                ),
                Ok(1)
            );
            assert_eq!(
                memory.read_u32(0x1330).expect("bytes read"),
                payload.len() as u32
            );
            let mut read_back = vec![0u8; payload.len()];
            memory.read_bytes(0x1300, &mut read_back).expect("read back");
            assert_eq!(read_back.as_slice(), payload);
            // CloseHandle on a plain file handle is the object removal.
            assert!(
                state
                    .objects
                    .lock()
                    .unwrap()
                    .handles
                    .remove(&handle)
                    .is_some()
            );
        }
        assert_eq!(state.open_handle_count(), 0);
    }

    /// Microbenchmark of the symlink-free `drive_follow` fast path (and a
    /// correctness check that the fast path returns the path unchanged, no
    /// matter the follow matrix). Prints ns/iter under `--nocapture`; the
    /// timing itself is not asserted, so it never flakes the suite.
    #[test]
    fn drive_follow_without_symlinks_is_identity_and_is_measured() {
        let objects = ObjectState::default();
        let path = "data\\levels\\chapter3\\assets.rpf";
        for follow_final in [true, false] {
            assert_eq!(
                objects.drive_follow(path, follow_final).as_deref(),
                Some(path)
            );
        }
        let iterations = 2_000_000u32;
        let start = std::time::Instant::now();
        let mut total = 0usize;
        for _ in 0..iterations {
            total += std::hint::black_box(objects.drive_follow(std::hint::black_box(path), true))
                .unwrap()
                .len();
        }
        let elapsed = start.elapsed();
        eprintln!(
            "drive_follow: {iterations} iters in {elapsed:?} = {:.1} ns/iter (total {total})",
            elapsed.as_nanos() as f64 / iterations as f64
        );
    }
}
