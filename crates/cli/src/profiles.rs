// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use xenora_profile::config::{Hardware, Layers, SWITCHES, fingerprint};
use xenora_profile::{GuestProfileStore, ProfileError};

const USAGE: &str = "\
usage: xenora profiles list [--root PATH]
       xenora profiles inspect KEY [--root PATH]
       xenora profiles create KEY [--root PATH] --display-name NAME [--locale TAG] [--region CODE]
       Supply --root PATH or set XENORA_PROFILE_ROOT to an absolute path.
       xenora profiles resolve [--chip m1..m5] [--ram-gib N] [--cooling active|fanless]
          [--profile FILE] [--settings FILE] [--workarounds FILE] [--set KEY=0|1]...
          [--strict] [--safe] [--manifest NEW_FILE]
       xenora profiles launch [resolve options] -- [xenora run options]
       resolve previews settings; launch applies them to a fresh run process.
       Supply hardware facts explicitly. Files use TOML booleans.
       --set overrides registered environment switches; --safe forces all off.";

fn resolve(mut args: impl Iterator<Item = OsString>, launch: bool) -> Result<(), String> {
    let mut hardware = Hardware::default();
    let mut layers = Layers::default();
    let mut seen = std::collections::BTreeSet::new();
    let mut overrides = Vec::new();
    let mut run_args = Vec::new();
    let mut manifest = None;
    let (mut profile, mut settings, mut workarounds) =
        (String::new(), String::new(), String::new());
    while let Some(flag) = args.next() {
        if launch && flag == "--" {
            run_args.extend(args.by_ref());
            break;
        }
        let flag = profile_text(flag)?;
        if flag != "--set" && !seen.insert(flag.clone()) {
            return Err(format!("duplicate option {flag}"));
        }
        let mut next = || {
            args.next()
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag.as_str() {
            "--strict" => layers.strict = true,
            "--safe" => layers.safe = true,
            "--manifest" => manifest = Some(PathBuf::from(next()?)),
            "--chip" => {
                hardware.generation = Some(
                    profile_text(next()?)?
                        .strip_prefix('m')
                        .and_then(|n| n.parse().ok())
                        .ok_or("expected m followed by generation")?,
                )
            }
            "--ram-gib" => {
                hardware.ram_gib = Some(
                    profile_text(next()?)?
                        .parse()
                        .map_err(|_| "invalid GiB count")?,
                )
            }
            "--cooling" => {
                hardware.fanless = Some(match profile_text(next()?)?.as_str() {
                    "fanless" => true,
                    "active" => false,
                    _ => return Err("expected fanless or active".into()),
                })
            }
            "--set" => overrides.push(profile_text(next()?)?),
            "--profile" | "--settings" | "--workarounds" => {
                let path = PathBuf::from(next()?);
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                match flag.as_str() {
                    "--profile" => profile = text,
                    "--settings" => settings = text,
                    _ => workarounds = text,
                }
            }
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    for &key in SWITCHES {
        if !overrides
            .iter()
            .any(|item| item.split_once('=').is_some_and(|(name, _)| name == key))
            && let Some(value) = std::env::var_os(key)
        {
            overrides.push(format!("{key}={}", profile_text(value)?));
        }
    }
    layers.hardware = hardware;
    layers.profile = &profile;
    layers.settings = &settings;
    layers.workarounds = &workarounds;
    layers.explicit = &overrides;
    let plan = layers.resolve()?;
    if launch && run_args.is_empty() {
        return Err("launch requires -- followed by xenora run options".into());
    }
    if let Some(path) = manifest {
        use std::io::Write;
        std::fs::File::create_new(&path)
            .and_then(|mut file| file.write_all(plan.manifest().as_bytes()))
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    for message in plan.diagnostics {
        eprintln!("xenora profiles: {message}");
    }
    let summary = format!(
        "hardware={:?} intent={} effective={}",
        plan.matched,
        fingerprint(&plan.intent),
        fingerprint(&plan.effective)
    );
    if launch {
        let binary = std::env::current_exe().map_err(|error| error.to_string())?;
        let mut child = std::process::Command::new(binary);
        child.arg("run").args(run_args);
        for (key, enabled) in plan.effective {
            child.env(key, if enabled { "1" } else { "0" });
        }
        eprintln!("xenora profiles: launching {summary}");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            return Err(child.exec().to_string());
        }
        #[cfg(not(unix))]
        return Err("profile launch requires Unix process replacement".into());
    }
    println!("preview {summary}");
    for (key, enabled) in plan.effective {
        println!("{key}={}", u8::from(enabled));
    }
    Ok(())
}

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
    let action = subcommand.as_deref().and_then(|value| value.to_str());
    if matches!(action, Some("resolve" | "launch")) {
        return match resolve(args, action == Some("launch")) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("xenora profiles: {error}\n{USAGE}");
                ExitCode::from(2)
            }
        };
    }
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
