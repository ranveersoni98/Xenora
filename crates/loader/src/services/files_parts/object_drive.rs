/// The drive as the C runtime's file streams (`crt_files.rs`) use it. They read
/// and write the same files as the handle services above. A stream is not a
/// handle: it takes no part in sharing, and a file it has open can be deleted
/// or moved, after which its operations fail.
impl super::ObjectState {
    fn drive_install_startup_files(
        &mut self,
        files: Vec<(String, Vec<u8>)>,
    ) -> Result<(), &'static str> {
        if files.len() > MAX_FILES.saturating_sub(self.files.len()) {
            return Err("startup files exceed the drive file limit");
        }

        let mut submitted_bytes = MAX_BYTES;
        let mut free_bytes = MAX_BYTES.saturating_sub(self.drive_used_bytes());
        let mut staged = BTreeMap::new();
        for (path, bytes) in files {
            if path.is_empty()
                || path.encode_utf16().take(260).count() >= 260
                || path.contains('\0')
            {
                return Err("invalid startup file path");
            }
            let folded = path.replace('/', "\\").to_lowercase();
            // Any drive letter names the one synthetic volume (`g:\...`
            // included), not only `c:\`.
            let relative = match folded.as_bytes() {
                [letter, b':', ..] if letter.is_ascii_alphabetic() => &folded[2..],
                _ => &folded,
            };
            if relative.contains(':') {
                return Err("invalid startup file drive");
            }
            let key = resolve_bare_path_from("", &folded).ok_or("invalid startup file path")?;
            match self.drive_entry(&key) {
                DriveEntry::Missing { parent: true } => {}
                DriveEntry::Missing { parent: false } => {
                    return Err("startup file parent is absent");
                }
                _ => return Err("startup file path already exists"),
            }
            if self.drive_follow(&key, false).as_deref() != Some(key.as_str()) {
                return Err("startup file parent crosses a symbolic link");
            }
            if staged.contains_key(&key) {
                return Err("duplicate startup file path");
            }
            submitted_bytes = submitted_bytes
                .checked_sub(bytes.len())
                .ok_or("startup files exceed the submitted byte limit")?;

            let mut storage = SparsePageStorage::default();
            free_bytes = free_bytes
                .checked_sub(storage_write_growth(&storage, 0, &bytes))
                .ok_or("startup files exceed the drive byte limit")?;
            storage
                .write_at(0, &bytes)
                .map_err(|_| "could not allocate startup file bytes")?;
            staged.insert(key, storage);
        }

        let now = self.stamp_now();
        for (key, storage) in staged {
            self.file_times.insert(key.clone(), [now; 3]);
            self.files.insert(key, Arc::new(Mutex::new(storage)));
        }
        Ok(())
    }

    /// A narrow file name as the drive stores it: UTF-8 of the process code
    /// page, either slash, case-folded, with any drive letter (`g:\...`
    /// included, as the kernel32 entrances already accept). `None` for a
    /// name the drive rejects. Folding is the Unicode lowercase, the drive's
    /// documented approximation of the case-insensitive comparison NTFS
    /// applies across the whole range rather than the ASCII letters alone.
    pub(super) fn drive_path(name: &[u8]) -> Option<String> {
        let path = String::from_utf8_lossy(name)
            .replace('/', "\\")
            .to_lowercase();
        // A device scheme (`platform:`, `xg:`) anchors at the package
        // root exactly as the kernel32 readers map it
        // (`platform:/shaders/v2/x` names `shaders\v2\x`,
        // `xg:/xbs_splash.png` names `xbs_splash.png`), so a CRT `fopen`
        // through the scheme finds the same admitted assets; any other
        // drive letter keeps the prefix stripping this entrance has
        // always applied.
        let scheme_owned;
        let path = if scheme_rest(&path).is_some() {
            scheme_owned = scheme_rooted(&path);
            scheme_owned.as_str()
        } else {
            match path.as_bytes() {
                [letter, b':', ..] if letter.is_ascii_alphabetic() => &path[2..],
                _ => &path,
            }
        };
        // The empty string is no path at all, while a path of dot components
        // - or the root anchor itself - resolves to the root, which is valid.
        if path.is_empty() {
            return None;
        }
        let path = resolve_dots(strip_root_anchor(path));
        // A trailing separator is the directory marker of the Windows path
        // grammar: `dir\` names `dir`, as mkdir -p and a hundred shell
        // idioms depend on. The empty components it leaves are not part of
        // the key. The file edge - a trailing separator on a file stays
        // acceptable here where Windows refuses it - is documented rather
        // than modeled, as no caller depends on the refusal.
        let path = path.trim_end_matches('\\').to_owned();
        valid_key(&path).then_some(path)
    }

    pub(super) fn drive_entry(&self, path: &str) -> DriveEntry {
        if self.symlinks.contains_key(path) {
            return DriveEntry::Link;
        }
        if self.files.contains_key(path) || self.hardlinks.contains_key(path) {
            DriveEntry::File
        } else if path.is_empty() || self.directories.contains(path) {
            // The empty key is the root, which always exists.
            DriveEntry::Directory
        } else {
            let parent = parent(path);
            DriveEntry::Missing {
                parent: parent.is_empty() || self.directories.contains(parent),
            }
        }
    }

    /// Create a directory, as `_mkdir` does: the parent has to exist, the
    /// name has to be free, and the drive holds at most its many. The errno
    /// is the caller's mapping of the false.
    pub(super) fn drive_mkdir(&mut self, path: &str) -> Result<(), u32> {
        let parent = parent(path);
        if !parent.is_empty() && !self.directories.contains(parent) {
            return Err(ENOENT);
        }
        if self.directories.contains(path)
            || self.files.contains_key(path)
            || self.hardlinks.contains_key(path)
            || self.symlinks.contains_key(path)
        {
            return Err(EEXIST);
        }
        if self.directories.len() >= MAX_DIRECTORIES {
            return Err(ENOSPC);
        }
        self.directories.insert(path.to_owned());
        Ok(())
    }

    /// Remove an empty directory, as `_rmdir` does: nothing it holds may
    /// remain, file or directory.
    pub(super) fn drive_rmdir(&mut self, path: &str) -> Result<(), u32> {
        if !self.directories.contains(path) {
            return Err(ENOENT);
        }
        if self.directories.iter().any(|key| parent(key) == path)
            || self.files.keys().any(|key| parent(key) == path)
            || self.hardlinks.keys().any(|key| parent(key) == path)
            || self.symlinks.keys().any(|key| parent(key) == path)
        {
            return Err(EEXIST);
        }
        self.directories.remove(path);
        Ok(())
    }

    /// The time a mutation stamps, as Windows FILETIME: the machine's clock
    /// inside it, the fixed Unix epoch in a bare drive that has none.
    fn stamp_now(&self) -> u64 {
        self.clock
            .as_ref()
            .map_or(EPOCH_FILETIME3[0], |clock| clock.now_filetime())
    }

    /// The write time of a file moves to now, as Windows moves it on every
    /// write and truncation: creation and access stay as they were, a file
    /// with no entry yet is born at the same time.
    fn touch_write_time(&mut self, canonical: &str) {
        let now = self.stamp_now();
        let times = self
            .file_times
            .entry(canonical.to_owned())
            .or_insert([now; 3]);
        times[2] = now;
    }

    /// Create an empty file. False when the drive already holds as many files
    /// as it can.
    pub(super) fn drive_create(&mut self, path: &str) -> bool {
        if self.cxiii_streams.contains_key(path) || self.files.len() >= MAX_FILES {
            return false;
        }
        self.files.insert(
            path.to_owned(),
            Arc::new(Mutex::new(SparsePageStorage::default())),
        );
        let now = self.stamp_now();
        self.file_times.insert(path.to_owned(), [now; 3]);
        true
    }

    pub(super) fn drive_file_arc(&self, path: &str) -> Option<Arc<Mutex<SparsePageStorage>>> {
        let followed = self
            .drive_follow(path, true)
            .unwrap_or_else(|| path.to_owned());
        let canonical = self
            .hardlinks
            .get(&followed)
            .map_or(followed.as_str(), String::as_str);
        // Section mapping (and the cabinet caller) are not stream-aware:
        // refuse rather than expose metadata-only sparse pages as zeros.
        // The CRT byte reads go through `drive_read_into` instead.
        if self.cxiii_streams.contains_key(canonical) {
            return None;
        }
        self.files.get(canonical).cloned()
    }

    pub(super) fn drive_file_len(&self, path: &str) -> Option<u64> {
        let followed = self
            .drive_follow(path, true)
            .unwrap_or_else(|| path.to_owned());
        let canonical = self
            .hardlinks
            .get(&followed)
            .map_or(followed.as_str(), String::as_str);
        self.files
            .get(canonical)
            .map(|data| data.lock().expect("synthetic file").len())
    }

    pub(super) fn drive_file_bytes(&self, path: &str) -> Option<Vec<u8>> {
        self.drive_file_arc(path).and_then(|data| {
            data.lock()
                .expect("synthetic file")
                .to_vec_bounded(MAX_BYTES)
        })
    }

    /// Stream-aware positional read for the CRT byte paths: the symmetric
    /// of kernel32 `ReadFile`, which reads a streamed file through
    /// `cxiii_read_exact` on the admitted host descriptor rather than the
    /// metadata-only sparse pages. `drive_file_arc` keeps refusing streamed
    /// files because the cabinet and section-mapping callers would expose
    /// those pages as zeros; this read instead fills `output` from the
    /// host stream when one is admitted and from the sparse pages
    /// otherwise. The count placed is the bytes available from
    /// `position`, capped by `output`; `None` when the drive holds no
    /// such file or the host read fails.
    pub(super) fn drive_read_into(
        &self,
        path: &str,
        position: u64,
        output: &mut [u8],
    ) -> Option<usize> {
        let followed = self
            .drive_follow(path, true)
            .unwrap_or_else(|| path.to_owned());
        let canonical = self
            .hardlinks
            .get(&followed)
            .map_or(followed.as_str(), String::as_str);
        let storage = self.files.get(canonical)?;
        let storage = storage.lock().expect("synthetic file");
        let available = usize::try_from(storage.len().saturating_sub(position))
            .unwrap_or(usize::MAX)
            .min(output.len());
        if available == 0 {
            return Some(0);
        }
        cxiii_read_exact(
            self.cxiii_streams.get(canonical),
            &storage,
            position,
            &mut output[..available],
        )
        .ok()?;
        Some(available)
    }

    /// Up to `capacity` raw bytes from `position` (see `drive_read_into`):
    /// the window a CRT loop then applies its text translation to.
    pub(super) fn drive_read_window(
        &self,
        path: &str,
        position: u64,
        capacity: usize,
    ) -> Option<Vec<u8>> {
        let mut raw = vec![0; capacity];
        let read = self.drive_read_into(path, position, &mut raw)?;
        raw.truncate(read);
        Some(raw)
    }

    /// Bytes from `position` to the end, under the same total-length
    /// bound `drive_file_bytes` applies, but stream-aware so a formatted
    /// read (`fscanf`) over an admitted host stream sees its bytes
    /// instead of failing. A position past the end reads empty.
    pub(super) fn drive_file_bytes_from(&self, path: &str, position: u64) -> Option<Vec<u8>> {
        let len = self.drive_file_len(path)?;
        if len > MAX_BYTES as u64 {
            return None;
        }
        let start = position.min(len);
        let mut bytes = vec![0; usize::try_from(len - start).ok()?];
        self.drive_read_into(path, start, &mut bytes)?;
        Some(bytes)
    }

    pub(super) fn drive_used_bytes(&self) -> usize {
        files_used_bytes(&self.files)
    }

    /// Install `bytes` as the whole content of a drive file, replacing any
    /// previous content (including a longer previous file, which has no
    /// truncation operation). Harness-oriented helper for fixtures.
    pub(super) fn install_drive_file(&mut self, path: &str, bytes: &[u8]) {
        let key = path.replace('/', "\\").to_ascii_lowercase();
        let storage = self
            .files
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(SparsePageStorage::default())))
            .clone();
        let mut data = storage.lock().expect("synthetic file");
        let mut replacement = SparsePageStorage::default();
        let _ = replacement.write_at(0, bytes);
        *data = replacement;
    }

    pub(super) fn drive_is_readonly(&self, path: &str) -> bool {
        let canonical = self.hardlinks.get(path).map_or(path, String::as_str);
        self.readonly.contains(canonical) || self.cxiii_streams.contains_key(canonical)
    }

    /// `_wchmod`: set or clear the read-only mark of a file the drive holds.
    /// Directories accept the mark exactly as `SetFileAttributes` accepts it
    /// on Windows: nothing here enforces it against directory operations,
    /// and a path names a file or a directory but never both, so the one
    /// mark set serves the two without confusion.
    pub(super) fn drive_chmod(&mut self, path: &str, readonly: bool) -> bool {
        let canonical = self.hardlinks.get(path).map_or(path, String::as_str);
        if self.cxiii_streams.contains_key(canonical)
            || (!self.files.contains_key(canonical) && !self.directories.contains(path))
        {
            return false;
        }
        if readonly {
            self.readonly.insert(canonical.to_owned());
        } else {
            self.readonly.remove(canonical);
        }
        true
    }

    /// Create a directory. False when the parent is missing, the name is
    /// taken or the drive holds all the directories it can.
    pub(super) fn drive_create_dir(&mut self, path: &str) -> bool {
        let parent = parent(path);
        if self.directories.len() >= MAX_DIRECTORIES
            || (!parent.is_empty() && !self.directories.contains(parent))
            || self.directories.contains(path)
            || self.files.contains_key(path)
            || self.hardlinks.contains_key(path)
            || self.symlinks.contains_key(path)
        {
            return false;
        }
        self.directories.insert(path.to_owned());
        true
    }

    /// Delete a file. False when it does not exist. Streams that have it
    /// open keep their path, so their operations fail afterwards. Deleting
    /// one hard link of several only drops that name, exactly as the file
    /// on Windows dies with its last name: when the canonical name goes
    /// while aliases survive, one of them takes over the content.
    pub(super) fn drive_remove(&mut self, path: &str) -> bool {
        // Deleting a symlink deletes the link, exactly as unlink on Windows
        // removes the reparse point rather than anything it names.
        if self.symlinks.remove(path).is_some() {
            return true;
        }
        if self.drive_is_readonly(path) {
            return false;
        }
        let followed = self
            .drive_follow(path, false)
            .unwrap_or_else(|| path.to_owned());
        let path = followed.as_str();
        if self.hardlinks.remove(path).is_some() {
            return true;
        }
        let Some(data) = self.files.remove(path) else {
            return false;
        };
        self.file_times.remove(path);
        // The first surviving alias in order becomes the canonical name,
        // deterministic so every observer agrees which one.
        if let Some(heir) = self
            .hardlinks
            .iter()
            .filter(|(_, canonical)| canonical.as_str() == path)
            .map(|(alias, _)| alias.clone())
            .min()
        {
            self.hardlinks.remove(&heir);
            self.files.insert(heir.clone(), data);
            if let Some(times) = self.file_times.remove(path) {
                self.file_times.insert(heir.clone(), times);
            }
            if self.readonly.remove(path) {
                self.readonly.insert(heir.clone());
            }
            if let Some(locks) = self.locks.remove(path) {
                self.locks.insert(heir.clone(), locks);
            }
            for canonical in self.hardlinks.values_mut() {
                if canonical == path {
                    *canonical = heir.clone();
                }
            }
        }
        true
    }

    /// Give a file a new name. The caller has checked that `from` is a file
    /// and that `to` names nothing yet in an existing directory. Renaming
    /// one hard link moves only that name; renaming the canonical name
    /// carries the aliases along, as they name the file rather than the
    /// directory entry.
    pub(super) fn drive_rename(&mut self, from: &str, to: &str) {
        if self.cxiii_streams.contains_key(to) {
            return;
        }
        // Renaming a symlink renames the link - the target text travels
        // unchanged, exactly as the reparse point of Windows moves rather
        // than anything it names.
        if let Some(target) = self.symlinks.remove(from) {
            self.symlinks.insert(to.to_owned(), target);
            return;
        }
        if let Some(canonical) = self.hardlinks.remove(from) {
            self.hardlinks.insert(to.to_owned(), canonical);
            return;
        }
        if let Some(stream) = self.cxiii_streams.remove(from) {
            self.cxiii_streams.insert(to.to_owned(), stream);
        }
        if let Some(data) = self.files.remove(from) {
            self.files.insert(to.to_owned(), data);
        }
        if let Some(times) = self.file_times.remove(from) {
            self.file_times.insert(to.to_owned(), times);
        }
        if self.readonly.remove(from) {
            self.readonly.insert(to.to_owned());
        }
        if let Some(locks) = self.locks.remove(from) {
            self.locks.insert(to.to_owned(), locks);
        }
        for canonical in self.hardlinks.values_mut() {
            if canonical == from {
                *canonical = to.to_owned();
            }
        }
    }

    /// Empty a file. False when it does not exist.
    pub(super) fn drive_truncate(&mut self, path: &str) -> bool {
        if self.drive_is_readonly(path) {
            return false;
        }
        let followed = self
            .drive_follow(path, true)
            .unwrap_or_else(|| path.to_owned());
        let canonical = self
            .hardlinks
            .get(&followed)
            .map_or(followed.as_str(), String::as_str);
        if self.cxiii_streams.contains_key(canonical) {
            return false;
        }
        if let Some(file) = self.files.get(canonical) {
            file.lock().expect("synthetic file").clear();
            let canonical = canonical.to_owned();
            self.touch_write_time(&canonical);
            return true;
        }
        false
    }

    /// Write `bytes` at `position`, growing the file as needed. `None` when
    /// the file does not exist; `Some(false)`, with nothing written, when the
    /// write would pass the drive's size bound.
    pub(super) fn drive_write(&mut self, path: &str, position: u64, bytes: &[u8]) -> Option<bool> {
        if self.drive_is_readonly(path) {
            return Some(false);
        }
        let followed = self
            .drive_follow(path, true)
            .unwrap_or_else(|| path.to_owned());
        let used = self.drive_used_bytes();
        let canonical = self
            .hardlinks
            .get(&followed)
            .map_or(followed.as_str(), String::as_str);
        if self.cxiii_streams.contains_key(canonical) {
            return Some(false);
        }
        let data = self.files.get(canonical)?;
        let Some(end) = position
            .checked_add(bytes.len() as u64)
            .filter(|end| *end <= MAX_LOGICAL_FILE_SIZE)
        else {
            return Some(false);
        };
        let _ = end;
        {
            let mut file_data = data.lock().expect("synthetic file");
            let growth = storage_write_growth(&file_data, position, bytes);
            if growth > MAX_BYTES.saturating_sub(used) {
                return Some(false);
            }
            if file_data.write_at(position, bytes).is_err() {
                return Some(false);
            }
        }
        let canonical = canonical.to_owned();
        self.touch_write_time(&canonical);
        // Write-through host persistence for the opt-in guest-drive
        // subtree (see `persist_guest_file_from_env` in files.rs): the
        // CRT write path lands here, so a stream close that flushes
        // through `drive_write` persists without needing a close hook.
        persist_guest_file_from_env_traced(self, &canonical);
        Some(true)
    }

    /// `CreateSymbolicLink`: point the new name `link` at the target text
    /// exactly as written. The target needs not exist - a link to a
    /// missing target is as meaningful as it is on Windows, readable and
    /// failing only when followed. False when the link name is taken.
    pub(super) fn drive_symlink(&mut self, target: &str, link: &str) -> bool {
        if self.files.contains_key(link)
            || self.directories.contains(link)
            || self.hardlinks.contains_key(link)
            || self.symlinks.contains_key(link)
        {
            return false;
        }
        self.symlinks.insert(link.to_owned(), target.to_owned());
        true
    }

    /// The target text of a symlink, exactly as written at creation.
    pub(super) fn drive_readlink(&self, link: &str) -> Option<&str> {
        self.symlinks.get(link).map(String::as_str)
    }

    /// Resolve `path` through the symlinks of the drive, component by
    /// component exactly as Windows does: a link in any position
    /// substitutes its target - absolute targets anchoring at the volume
    /// root, relative ones inside the link's own parent directory - and
    /// the scan continues over the substituted text, since the target may
    /// itself pass through links. `follow_final` is the follow matrix:
    /// content operations resolve a link at the final component too, while
    /// the operations on the name itself - unlink, rename - resolve only
    /// the components before it. `None` when the chain cycles past the
    /// reparse recursion limit Windows enforces.
    pub(super) fn drive_follow(&self, path: &str, follow_final: bool) -> Option<String> {
        // With no symlink on the drive nothing can substitute: the loop
        // below would split the path, rebuild its prefixes and probe an
        // empty map only to return the path unchanged. This is the common
        // shape on the read/write path (every CRT transfer resolves its
        // path here), so answer it without the per-component work.
        if self.symlinks.is_empty() {
            return Some(path.to_owned());
        }
        let mut resolved = path.to_owned();
        // Each iteration performs at most one substitution; forty of them
        // cap the cyclic chains, standing in for the reparse recursion
        // limit whose exact count no guest observes.
        for _ in 0..40 {
            let parts: Vec<&str> = resolved.split('\\').collect();
            let mut prefix = String::new();
            let mut substitution = None;
            for (index, part) in parts.iter().enumerate() {
                if index != 0 {
                    prefix.push('\\');
                }
                prefix.push_str(part);
                let final_component = index + 1 == parts.len();
                if final_component && !follow_final {
                    break;
                }
                let Some(target) = self.symlinks.get(&prefix) else {
                    continue;
                };
                // The target resolves its dots lexically after the join,
                // anchored at the volume root when it starts with a
                // separator and inside the link's parent otherwise - never
                // the working directory, exactly as the stored reparse text
                // of Windows resolves beside the link rather than beside
                // the caller. The join comes first because a target of
                // `../sibling` climbs the link's parent, which the isolated
                // target text cannot express.
                let normalized = target.replace('/', "\\").to_lowercase();
                let parent_text = parent(&prefix);
                let mut base = if normalized.starts_with('\\') {
                    strip_root_anchor(&normalized).to_owned()
                } else if parent_text.is_empty() {
                    normalized
                } else {
                    format!("{parent_text}\\{normalized}")
                };
                for rest in &parts[index + 1..] {
                    if !base.is_empty() {
                        base.push('\\');
                    }
                    base.push_str(rest);
                }
                substitution = Some(resolve_dots(&base));
                break;
            }
            match substitution {
                Some(next) => resolved = next,
                None => return Some(resolved),
            }
        }
        None
    }

    /// `CreateHardLink`: give the file at `target` the additional name
    /// `link`. False when the target is no file the drive holds or the
    /// link name is taken, the cases the caller maps to its errors. The
    /// new name is an alias for the canonical one; linking a link links
    /// the file, exactly as the directory entries of Windows name the
    /// file rather than each other.
    pub(super) fn drive_hardlink(&mut self, target: &str, link: &str) -> bool {
        let canonical = self.hardlinks.get(target).map_or(target, String::as_str);
        if !self.files.contains_key(canonical) {
            return false;
        }
        if self.files.contains_key(link)
            || self.directories.contains(link)
            || self.hardlinks.contains_key(link)
            || self.symlinks.contains_key(link)
        {
            return false;
        }
        self.hardlinks.insert(link.to_owned(), canonical.to_owned());
        true
    }
}
