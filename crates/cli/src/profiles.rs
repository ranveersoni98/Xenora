// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use xenora_profile::{GuestProfileStore, ProfileError};

const USAGE: &str = "\
usage: xenora profiles list [--root PATH]
       xenora profiles inspect KEY [--root PATH]
       xenora profiles create KEY [--root PATH] --display-name NAME [--locale TAG] [--region CODE]
       Supply --root PATH or set XENORA_PROFILE_ROOT to an absolute path.";

enum Action {
    List,
    Inspect(String),
    Create {
        key: String,
        display_name: String,
        locale: Option<String>,
        region: Option<String>,
    },
}

struct Options {
    action: Action,
    root: PathBuf,
}

fn profile_text(value: OsString) -> Result<String, &'static str> {
    value
        .into_string()
        .map_err(|_| "profile values must be UTF-8")
}

impl Options {
    fn parse(
        command: &str,
        mut args: impl Iterator<Item = OsString>,
    ) -> Result<Self, &'static str> {
        let key = match command {
            "list" => None,
            "inspect" | "create" => {
                let key = args.next().ok_or("missing profile key")?;
                if key.is_empty() || key.as_encoded_bytes().starts_with(b"--") {
                    return Err("missing profile key");
                }
                Some(profile_text(key)?)
            }
            _ => return Err("unrecognized profile command"),
        };

        let (mut root, mut name, mut locale, mut region) = (None, None, None, None);
        while let Some(flag) = args.next() {
            let slot = match flag.to_str() {
                Some("--root") => &mut root,
                Some("--display-name") => &mut name,
                Some("--locale") => &mut locale,
                Some("--region") => &mut region,
                _ => return Err("unrecognized profile option"),
            };
            let value = args.next().ok_or("missing profile option value")?;
            if value.is_empty() || value.as_encoded_bytes().starts_with(b"--") {
                return Err("missing profile option value");
            }
            if slot.replace(value).is_some() {
                return Err("duplicate profile option");
            }
        }

        let action = match (command, key, name, locale, region) {
            ("list", None, None, None, None) => Action::List,
            ("inspect", Some(key), None, None, None) => Action::Inspect(key),
            ("create", Some(key), Some(name), locale, region) => Action::Create {
                key,
                display_name: profile_text(name)?,
                locale: locale.map(profile_text).transpose()?,
                region: region.map(profile_text).transpose()?,
            },
            _ => return Err("invalid options for profile command"),
        };
        let root = root
            .or_else(|| std::env::var_os("XENORA_PROFILE_ROOT"))
            .map(PathBuf::from)
            .ok_or("no profile root configured")?;
        if !root.is_absolute() {
            return Err("profile root must be an absolute path");
        }
        Ok(Self { action, root })
    }

    fn execute(self) -> Result<(), ProfileError> {
        match self.action {
            Action::List => {
                for key in GuestProfileStore::list_local_profiles(self.root)? {
                    println!("{key}");
                }
            }
            Action::Inspect(key) => {
                let store = GuestProfileStore::open_local(self.root, &key)?;
                let user = store.local_user_fixture(&key)?;
                println!("Profile: {}", user.fixture_key);
                println!("Display name: {:?}", user.classic_gamertag);
                println!("Locale: {}", user.locale);
                println!("Region: {}", user.region);
            }
            Action::Create {
                key,
                display_name,
                locale,
                region,
            } => {
                GuestProfileStore::create_local(
                    self.root,
                    &key,
                    &display_name,
                    locale.as_deref(),
                    region.as_deref(),
                )?;
                println!("Created profile {key}");
            }
        }
        Ok(())
    }
}

pub(super) fn command(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let subcommand = args.next();
    if subcommand.as_deref().and_then(|value| value.to_str()) == Some("--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let options = subcommand
        .as_deref()
        .and_then(|value| value.to_str())
        .ok_or("expected a profile command")
        .and_then(|command| Options::parse(command, args));
    let options = match options {
        Ok(options) => options,
        Err(message) => {
            eprintln!("xenora profiles: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match options.execute() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xenora profiles: {error}");
            ExitCode::FAILURE
        }
    }
}
