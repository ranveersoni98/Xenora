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
    /// `name` is a host-selected relative key (`data\levels.rpf`,
    /// `movies\intro.bik`; a flat basename still works), with `/` folding
    /// to `\`. Missing parents are created as drive directories, bounded
    /// by the drive directory limit. The guest never chooses a host path.
    /// The sparse entry stores length only, not content, so the count is
    /// bounded by the drive file limit and each length by
    /// `MAX_LOGICAL_FILE_SIZE`, not by the copied-snapshot byte budgets.
    pub fn provision_asset_stream(&self, name: &str, file: std::fs::File) -> Result<(), &'static str> {
        let normalized = name.replace('/', "\\");
        let key = normalized.to_lowercase();
        // Only the exact dot components are traversal: `.` and `..` are
        // refused, while a dot-leading name such as `.intro.bik` stays
        // provisionable exactly as the guest drive accepts it
        // (`valid_component`) and as the reference runtime's verbatim
        // resolver keeps every component that is not exactly `.`/`..`.
        if key.is_empty() || key.encode_utf16().count() >= 260
            || key.split('\\').any(|component| {
                component.is_empty() || matches!(component, "." | "..")
                    || !valid_component(component)
            }) {
            return Err("invalid stream archive relative path");
        }
        let metadata = file.metadata().map_err(|_| "cannot inspect archive descriptor")?;
        if !metadata.is_file() || metadata.len() > MAX_LOGICAL_FILE_SIZE {
            return Err("invalid stream archive length or type");
        }
        let mut objects = self.objects.lock().expect("guest object state");
        if objects.cxiii_streams.len() >= MAX_FILES {
            return Err("too many stream archives");
        }
        let mut created = Vec::new();
        let components: Vec<&str> = key.split('\\').collect();
        let mut parent_failed = false;
        for depth in 1..components.len() {
            let prefix = components[..depth].join("\\");
            match objects.drive_entry(&prefix) {
                DriveEntry::Directory => {}
                DriveEntry::Missing { parent: true } if objects.drive_create_dir(&prefix) => {
                    created.push(prefix);
                }
                _ => {
                    parent_failed = true;
                    break;
                }
            }
        }
        let entry_free = matches!(objects.drive_entry(&key), DriveEntry::Missing { parent: true });
        let admitted = !parent_failed && entry_free && objects.drive_create(&key);
        if !admitted {
            for prefix in created.iter().rev() {
                let _ = objects.drive_rmdir(prefix);
            }
            return Err(if parent_failed {
                "stream archive parent is not a directory"
            } else if !entry_free {
                "stream archive name already exists"
            } else {
                // The name was free and every parent materialised, so the
                // only remaining refusal is the drive file limit (which
                // also covers pre-provisioned snapshots/config files the
                // stream count alone does not see).
                "stream archive drive file limit exceeded"
            });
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

#[cfg(test)]
mod asset_stream_provisioning_tests {
    use super::*;
    use crate::services::MockClock;
    use std::io::Write;

    #[test]
    fn asset_streams_keep_relative_keys_and_create_parent_directories() {
        let path = std::env::temp_dir().join(format!(
            "xenora-asset-stream-{}-{}.bin",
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
        let mut host = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let _cleanup = Cleanup(path.clone());
        host.write_all(b"authored-stream-bytes").unwrap();
        drop(host);

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let open = || std::fs::File::open(&path).unwrap();
        state.provision_asset_stream("Data\\Levels.rpf", open()).unwrap();
        state.provision_asset_stream("movies/intro.bik", open()).unwrap();
        state.provision_asset_stream("loose file.rpf", open()).unwrap();
        // Dot-leading components are ordinary names for the guest drive;
        // only the exact `.`/`..` components are traversal (below).
        state.provision_asset_stream(".hidden\\.intro.bik", open()).unwrap();
        assert!(state.provision_asset_stream("DATA/LEVELS.RPF", open()).is_err());
        assert!(state.provision_asset_stream("../bad.rpf", open()).is_err());
        assert!(state.provision_asset_stream("data\\..\\bad.rpf", open()).is_err());
        assert!(state.provision_asset_stream("\\abs.rpf", open()).is_err());
        assert!(state.provision_asset_stream("c:\\bad.rpf", open()).is_err());
        assert!(state.provision_asset_stream("data\\\\double.rpf", open()).is_err());
        assert!(state.provision_asset_stream("data\\levels.rpf\\child.rpf", open()).is_err());

        let objects = state.objects.lock().unwrap();
        assert_eq!(objects.drive_entry("data"), DriveEntry::Directory);
        assert_eq!(objects.drive_entry("movies"), DriveEntry::Directory);
        assert_eq!(objects.drive_entry(".hidden"), DriveEntry::Directory);
        assert_eq!(objects.drive_file_len("data\\levels.rpf"), Some(21));
        assert_eq!(objects.drive_file_len("movies\\intro.bik"), Some(21));
        assert_eq!(objects.drive_file_len("loose file.rpf"), Some(21));
        assert_eq!(objects.drive_file_len(".hidden\\.intro.bik"), Some(21));
        assert_eq!(objects.drive_used_bytes(), 0);
    }

    #[test]
    fn asset_stream_file_limit_is_reported_and_rolls_back_parents() {
        let path = std::env::temp_dir().join(format!(
            "xenora-asset-stream-cap-{}-{}.bin",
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
        std::fs::write(&path, b"x").unwrap();
        let _cleanup = Cleanup(path.clone());
        let open = || std::fs::File::open(&path).unwrap();

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        // 255 streams plus one snapshot fill the 256-file drive while the
        // stream-only count stays below its own cap, so the refusal comes
        // from the drive file limit rather than a taken name.
        for index in 0..MAX_FILES - 1 {
            state
                .provision_asset_stream(&format!("s{index}.rpf"), open())
                .unwrap();
        }
        state.provision_asset_snapshot("snap.rpf", b"x").unwrap();
        assert_eq!(
            state.provision_asset_stream("extra\\movie.bik", open()),
            Err("stream archive drive file limit exceeded")
        );
        assert_eq!(
            state.provision_asset_stream("S0.RPF", open()),
            Err("stream archive name already exists")
        );
        let objects = state.objects.lock().unwrap();
        // The failed admission created `extra` before hitting the limit;
        // the rollback must remove it again.
        assert_eq!(
            objects.drive_entry("extra"),
            DriveEntry::Missing { parent: true }
        );
    }
}
