// SPDX-License-Identifier: GPL-3.0-or-later

//! Explicit Win32 environment variables for an isolated PE launch.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::process::Command;

use xenora_loader::services::ServicesState;

const MAX_ENTRIES: usize = 256;
const MAX_FIELD_UNITS: usize = 32_767;
const MAX_BLOCK_UNITS: usize = 512 * 1024;

/// The repeatable `--env NAME=VALUE` options used by the PE workers.
#[derive(Default)]
pub struct EnvironmentOptions {
    variables: Vec<(String, String)>,
}

impl EnvironmentOptions {
    /// Read a UTF-8 assignment, keeping everything after the first equals sign.
    pub fn push(&mut self, value: Option<OsString>) -> Result<(), &'static str> {
        if self.variables.len() == MAX_ENTRIES {
            return Err("too many supplied environment entries");
        }
        let assignment = value
            .and_then(|value| value.into_string().ok())
            .ok_or("--env needs a UTF-8 NAME=VALUE assignment")?;
        let (name, value) = assignment
            .split_once('=')
            .ok_or("--env needs a UTF-8 NAME=VALUE assignment")?;
        self.variables.push((name.to_owned(), value.to_owned()));
        Ok(())
    }

    /// Validate the complete environment before starting the worker.
    pub fn validate(&self) -> Result<(), &'static str> {
        validate(std::iter::empty(), self.entries(), None)
    }

    pub fn is_empty(&self) -> bool {
        self.variables.is_empty()
    }

    /// Pass only the explicitly selected entries to the worker process.
    pub fn forward(&self, command: &mut Command) {
        for (name, value) in &self.variables {
            command.arg("--env").arg(format!("{name}={value}"));
        }
    }

    /// Install the selected entries in the worker's guest state.
    pub fn install(&self, state: &ServicesState) -> Result<(), &'static str> {
        install(state, self.entries(), None)
    }

    fn entries(&self) -> impl ExactSizeIterator<Item = (&str, &str)> + Clone {
        self.variables
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }
}

/// Add a host-supplied batch to the guest. A typed launch setting can reserve
/// its name so that environment options cannot overwrite that setting.
pub fn install_startup_environment(
    state: &ServicesState,
    variables: &[(&str, &str)],
    reserved_name: Option<&str>,
) -> Result<(), &'static str> {
    install(state, variables.iter().copied(), reserved_name)
}

fn install<'a>(
    state: &ServicesState,
    variables: impl ExactSizeIterator<Item = (&'a str, &'a str)> + Clone,
    reserved_name: Option<&str>,
) -> Result<(), &'static str> {
    if variables.len() == 0 {
        return Ok(());
    }
    validate(
        state.environment_block_entries(),
        variables.clone(),
        reserved_name,
    )?;
    for (name, value) in variables {
        state.set_environment_variable(name, Some(value));
    }
    Ok(())
}

fn validate<'a>(
    existing: impl IntoIterator<Item = (String, String)>,
    variables: impl ExactSizeIterator<Item = (&'a str, &'a str)>,
    reserved_name: Option<&str>,
) -> Result<(), &'static str> {
    if variables.len() > MAX_ENTRIES {
        return Err("too many supplied environment entries");
    }
    let mut lengths: BTreeMap<_, _> = existing
        .into_iter()
        .map(|(name, value)| {
            let units = name.encode_utf16().count() + value.encode_utf16().count() + 2;
            (name.to_ascii_lowercase(), units)
        })
        .collect();
    for (name, value) in variables {
        let name_units = name.encode_utf16().take(MAX_FIELD_UNITS + 1).count();
        let value_units = value.encode_utf16().take(MAX_FIELD_UNITS + 1).count();
        if name_units > MAX_FIELD_UNITS || value_units > MAX_FIELD_UNITS {
            return Err("environment name or value exceeds 32,767 UTF-16 units");
        }
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            return Err("invalid environment name or value");
        }
        if reserved_name.is_some_and(|reserved| name.eq_ignore_ascii_case(reserved)) {
            return Err("environment name is reserved by the launch configuration");
        }
        lengths.insert(name.to_ascii_lowercase(), name_units + value_units + 2);
    }
    if lengths.len() > MAX_ENTRIES {
        return Err("too many environment entries after applying the batch");
    }
    // Each entry includes its '=' and NUL. The block ends with another NUL.
    if lengths.values().sum::<usize>() + 1 > MAX_BLOCK_UNITS {
        return Err("environment block exceeds the 1 MiB limit");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use xenora_loader::services::MockClock;

    use super::*;

    #[test]
    fn the_first_equals_separates_name_from_value() {
        let mut options = EnvironmentOptions::default();
        options.push(Some("config=alpha=β=".into())).unwrap();
        options.validate().unwrap();

        let mut command = Command::new("worker");
        options.forward(&mut command);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--env", "config=alpha=β="]
        );

        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        options.install(&state).unwrap();
        assert_eq!(
            state.environment_variable_value("CONFIG").as_deref(),
            Some("alpha=β=")
        );
    }
}
