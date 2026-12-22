// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use xenora_save::{DEFAULT_QUOTA_BYTES, SaveError, SaveProvider};

const USAGE: &str = "\
usage: xenora saves list [--root PATH] [--session KEY]
       xenora saves inspect [--root PATH] [--session KEY] --container NAME
       xenora saves backup [--root PATH] [--session KEY] --container NAME --file PATH [--previous]
       xenora saves restore [--root PATH] [--session KEY] --container NAME --file PATH
       Supply --root PATH or set XENORA_SAVE_ROOT to an absolute path.";

enum Action {
    List,
    Inspect(String),
    Backup(String, PathBuf),
    BackupPrevious(String, PathBuf),
    Restore(String, PathBuf),
}

struct Options {
    action: Action,
    root: PathBuf,
    session: Option<String>,
}

impl Options {
    fn parse(
        command: &str,
        mut args: impl Iterator<Item = OsString>,
    ) -> Result<Self, &'static str> {
        let (mut root, mut session, mut container, mut file) = (None, None, None, None);
        let mut previous = false;
        while let Some(flag) = args.next() {
            let slot = match flag.to_str() {
                Some("--root") => &mut root,
                Some("--session") => &mut session,
                Some("--container") => &mut container,
                Some("--file") => &mut file,
                Some("--previous") => {
                    if previous {
                        return Err("duplicate save option");
                    }
                    previous = true;
                    continue;
                }
                _ => return Err("unrecognized save option"),
            };
            let value = args.next().ok_or("missing save option value")?;
            if value.is_empty() || value.as_encoded_bytes().starts_with(b"--") {
                return Err("missing save option value");
            }
            if slot.replace(value).is_some() {
                return Err("duplicate save option");
            }
        }

        let container = container
            .map(OsString::into_string)
            .transpose()
            .map_err(|_| "container name must be UTF-8")?;
        let action = match (command, container, file, previous) {
            ("list", None, None, false) => Action::List,
            ("inspect", Some(name), None, false) => Action::Inspect(name),
            ("backup", Some(name), Some(path), false) => Action::Backup(name, path.into()),
            ("backup", Some(name), Some(path), true) => Action::BackupPrevious(name, path.into()),
            ("restore", Some(name), Some(path), false) => Action::Restore(name, path.into()),
            _ => return Err("invalid options for save command"),
        };
        let root = match root {
            Some(path) => {
                // The usage text promises an absolute root. Without this
                // check a relative --root silently resolved against the
                // current directory, while the same value through
                // XENORA_SAVE_ROOT was rejected.
                let path = PathBuf::from(path);
                if !path.is_absolute() {
                    return Err("--root must be an absolute path");
                }
                path
            }
            None => {
                let path = std::env::var_os("XENORA_SAVE_ROOT")
                    .map(PathBuf::from)
                    .ok_or("no save root configured")?;
                if !path.is_absolute() {
                    return Err("XENORA_SAVE_ROOT must be an absolute path");
                }
                path
            }
        };
        let session = session
            .map(OsString::into_string)
            .transpose()
            .map_err(|_| "session key must be UTF-8")?;
        Ok(Self {
            action,
            root,
            session,
        })
    }

    fn execute(self) -> Result<(), SaveError> {
        let provider = match (self.session.as_deref(), &self.action) {
            (Some(session), Action::Restore(..)) => {
                SaveProvider::open_session(&self.root, session, DEFAULT_QUOTA_BYTES)?
            }
            (None, Action::Restore(..)) => SaveProvider::open(&self.root, DEFAULT_QUOTA_BYTES)?,
            (Some(session), _) => {
                SaveProvider::open_existing_session(&self.root, session, DEFAULT_QUOTA_BYTES)?
            }
            (None, _) => SaveProvider::open_existing(&self.root, DEFAULT_QUOTA_BYTES)?,
        };
        match self.action {
            Action::List => {
                if self.session.is_none() {
                    for session in SaveProvider::list_sessions(&self.root)? {
                        println!("session\t{session}");
                    }
                }
                for entry in provider.enumerate_containers()? {
                    println!(
                        "container\t{}\t{} bytes\t{} blobs",
                        entry.name, entry.total_size, entry.blob_count
                    );
                }
            }
            Action::Inspect(name) => {
                let container = provider.create_container(&name)?;
                let info = container.info()?;
                let blobs = container.enumerate_blobs()?;
                println!("Container: {}", info.name);
                println!("Display name: {:?}", info.display_name);
                println!("Generation: {}", info.generation);
                println!("Size: {} bytes", info.total_size);
                for blob in blobs {
                    println!("blob\t{:?}\t{} bytes", blob.name, blob.size);
                }
            }
            Action::Backup(name, path) => {
                provider.backup_container(&name, path)?;
                println!("Backed up {name}");
            }
            Action::BackupPrevious(name, path) => {
                provider.backup_previous_container(&name, path)?;
                println!("Backed up the previous snapshot of {name}");
            }
            Action::Restore(name, path) => {
                provider.restore_container(&name, path)?;
                println!("Restored {name}");
            }
        }
        Ok(())
    }
}

pub(super) fn command(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let subcommand = args.next();
    if subcommand.as_deref().is_some_and(|flag| flag == "--help") && args.next().is_none() {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let Some(subcommand) = subcommand.as_deref().and_then(std::ffi::OsStr::to_str) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let options = match Options::parse(subcommand, args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("saves: {error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match options.execute() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("saves: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, &'static str> {
        Options::parse("list", args.iter().map(OsString::from))
    }

    #[test]
    fn root_flag_must_be_absolute_like_the_environment_override() {
        assert_eq!(
            parse(&["--root", "relative-saves"]).err(),
            Some("--root must be an absolute path")
        );
        assert!(parse(&["--root", "/tmp/xenora-saves"]).is_ok());
    }
}
