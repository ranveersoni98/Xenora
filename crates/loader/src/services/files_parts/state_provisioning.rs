impl ServicesState {
    /// Admit a batch of owned file snapshots to the synthetic C: drive.
    ///
    /// Paths resolve from the drive root. Parents must already exist, and
    /// aliases of existing or repeated names are refused. A rejected batch
    /// leaves the drive unchanged.
    pub fn install_startup_files(&self, files: Vec<(String, Vec<u8>)>) -> Result<(), &'static str> {
        self.objects
            .lock()
            .expect("guest object state")
            .drive_install_startup_files(files)
    }

    /// Copy one explicitly supplied authored data snapshot to the synthetic
    /// drive root. No host path or package identity is attached to the bytes.
    /// Intended for original fixture programs; the caller owns admission.
    pub fn provision_fixture_data(&self, name: &str, bytes: &[u8]) -> Result<(), &'static str> {
        if name.is_empty() || name.len() > 128 || name.starts_with('.')
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || ![".txt", ".xml", ".json", ".config"].iter().any(|suffix| name.to_ascii_lowercase().ends_with(*suffix))
            || bytes.len() > 1024 * 1024
        {
            return Err("invalid fixture data name or size");
        }
        self.provision_root_data_snapshot(name, bytes)
    }

    /// PHOENIX CVI: explicit asset snapshot. Host bytes are copied into the
    /// guest's synthetic drive; no guest access to the host file is granted.
    /// This does not mount a directory or parse any archive format.
    // PHOENIX CXII: bounded multi-asset snapshots: retain the existing aggregate drive cap.
    pub fn provision_asset_snapshot(&self, name: &str, bytes: &[u8]) -> Result<(), &'static str> {
        if name.is_empty() || name.len() > 128 || name.starts_with('.')
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || !name.to_ascii_lowercase().ends_with(".rpf")
            || bytes.len() > 8 * 1024 * 1024
        {
            return Err("invalid binary asset snapshot name or size");
        }
        self.provision_root_data_snapshot(name, bytes)
    }

    /// PHOENIX_CXIII_STREAM: admit one already-opened read-only host archive.
    /// Only explicit flat basenames are admitted. The guest never chooses
    /// a host path. The sparse entry stores length only, not content.
    pub fn provision_asset_stream(&self, name: &str, file: std::fs::File) -> Result<(), &'static str> {
        if name.is_empty() || name.len() > 128 || name.starts_with('.')
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
            return Err("invalid stream archive basename");
        }
        let metadata = file.metadata().map_err(|_| "cannot inspect archive descriptor")?;
        if !metadata.is_file() || metadata.len() > MAX_LOGICAL_FILE_SIZE {
            return Err("invalid stream archive length or type");
        }
        let key = name.to_ascii_lowercase();
        let mut objects = self.objects.lock().expect("guest object state");
        if objects.cxiii_streams.len() >= 32 {
            return Err("too many stream archives");
        }
        if !matches!(objects.drive_entry(&key), DriveEntry::Missing { parent: true }) {
            return Err("stream archive name already exists");
        }
        if !objects.drive_create(&key) {
            return Err("stream archive file count exceeded");
        }
        objects.files.get(&key).expect("new metadata entry")
            .lock().expect("synthetic file").set_len(metadata.len());
        objects.readonly.insert(key.clone());
        objects.cxiii_streams.insert(key, file);
        Ok(())
    }

    fn provision_root_data_snapshot(&self, name: &str, bytes: &[u8]) -> Result<(), &'static str> {
        let key = name.to_ascii_lowercase();
        let mut objects = self.objects.lock().expect("guest object state");
        if !matches!(objects.drive_entry(&key), DriveEntry::Missing { parent: true }) {
            return Err("fixture data name already exists");
        }
        if !objects.drive_create(&key) {
            return Err("fixture data file count exceeded");
        }
        if objects.drive_write(&key, 0, bytes) != Some(true) {
            objects.drive_remove(&key);
            return Err("fixture data drive capacity exceeded");
        }
        Ok(())
    }
}
