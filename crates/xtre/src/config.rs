// SPDX-License-Identifier: GPL-3.0-or-later

//! Host-supplied application configuration.
//!
//! The configuration is deliberately small and explicit. It carries bytes the
//! host already owns, guest addresses and bounded execution limits. It does not
//! search the host filesystem, infer a console package or accept unverified
//! metadata as an authentication result.

use std::collections::BTreeSet;
use std::fmt;

use xenora_loader::module_graph::MAX_PACKAGE_MODULES;
use xenora_loader::pe::{DEFAULT_MAPPED_IMAGE_BUDGET, ParsedPe};
use xenora_loader::startup::StartupLayout;

/// Largest single PE image accepted by the ordinary runner.
pub const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
/// Largest guest entry budget accepted by this orchestration layer.
pub const MAX_STEP_BUDGET: usize = 10_000_000;
/// Largest cooperative scheduler quantum accepted by this layer.
pub const MAX_QUANTUM: usize = 4096;
/// Largest raw standard input accepted at startup, matching the CLI limit.
pub const MAX_STANDARD_INPUT_BYTES: usize = 1 << 20;
/// Largest logical storage-scope name accepted by this layer.
pub const MAX_STORAGE_SCOPE: usize = 64;
/// Environment variable a guest reads to select its synthetic drive directory.
pub const STORAGE_SCOPE_ENV: &str = "XENORA_STORAGE_SCOPE";
/// Graphics backend a session asks the host to install before launch.
///
/// `None` leaves the standard software context untouched. `Reference` selects
/// the deterministic software rasterizer explicitly. `Metal` installs the
/// existing native Apple Silicon adapter and fails session creation if no
/// native device is available.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GraphicsBackend {
    #[default]
    None,
    Reference,
    Metal,
}

impl GraphicsBackend {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "none" => Some(Self::None),
            "reference" => Some(Self::Reference),
            "metal" => Some(Self::Metal),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Reference => "reference",
            Self::Metal => "metal",
        }
    }

    pub fn is_configured(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Guest address layout for one application session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestLayout {
    pub image_base: u64,
    pub stack_top: u64,
    pub tls_base: u64,
}

impl GuestLayout {
    /// Layout used by the original fixture suite.
    pub fn fixture() -> Self {
        Self {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        }
    }

    pub(crate) fn into_loader(self) -> StartupLayout {
        StartupLayout {
            image_base: self.image_base,
            stack_top: self.stack_top,
            tls_base: self.tls_base,
        }
    }
}

/// One caller-supplied companion PE image with a stable logical file name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleImage {
    pub file_name: String,
    pub bytes: Vec<u8>,
}

/// Host-provided arguments and standard input for a single guest launch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartupInputs {
    /// Literal arguments after the logical executable name in `argv[0]`.
    pub arguments: Vec<String>,
    /// Input bytes before the runtime translates CRLF pairs to LF.
    pub standard_input: Vec<u8>,
}

/// A validated description of one application to start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplicationConfig {
    pub name: String,
    pub image: Vec<u8>,
    pub modules: Vec<ModuleImage>,
    pub layout: GuestLayout,
    pub step_budget: usize,
    pub scheduler_quantum: Option<usize>,
    /// Opt in to the partial synthetic Gaming Runtime lifecycle. This is not a
    /// claim about authentic Xbox initialization.
    pub gaming_runtime: bool,
    /// Optional logical directory name for files this session owns on the
    /// synthetic drive. It is exposed to the guest through
    /// [`STORAGE_SCOPE_ENV`]; it is never converted to a host path.
    pub storage_scope: Option<String>,
    /// Graphics backend the host installs before the guest starts.
    pub graphics: GraphicsBackend,
    pub expected_exit_code: u32,
}

impl ApplicationConfig {
    /// One executable and no companion modules, with the fixture layout.
    pub fn single(
        name: impl Into<String>,
        image: impl Into<Vec<u8>>,
        expected_exit_code: u32,
    ) -> Self {
        Self {
            name: name.into(),
            image: image.into(),
            modules: Vec::new(),
            layout: GuestLayout::fixture(),
            step_budget: 2_000_000,
            scheduler_quantum: Some(64),
            gaming_runtime: false,
            storage_scope: None,
            graphics: GraphicsBackend::None,
            expected_exit_code,
        }
    }

    /// Select an isolated logical storage directory for this session.
    pub fn with_storage_scope(mut self, scope: impl Into<String>) -> Self {
        self.storage_scope = Some(scope.into());
        self
    }

    /// Select the graphics backend the host installs before launch.
    pub fn with_graphics_backend(mut self, backend: GraphicsBackend) -> Self {
        self.graphics = backend;
        self
    }

    /// Add one companion PE DLL with a stable logical file name.
    pub fn with_module(mut self, file_name: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        self.modules.push(ModuleImage {
            file_name: file_name.into(),
            bytes: bytes.into(),
        });
        self
    }

    /// Validate every field before a session is created.
    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_name("application", &self.name)?;
        if self.name.contains('/') || self.name.contains('\\') {
            return Err(ConfigError::new(
                "application",
                "the application name must be a logical file name, not a path",
            ));
        }
        if let Some(scope) = &self.storage_scope {
            validate_storage_scope(scope)?;
        }
        validate_image("image", &self.image, false)?;
        if self.modules.len() >= MAX_PACKAGE_MODULES {
            return Err(ConfigError::new(
                "modules",
                format!("at most {} images may be supplied", MAX_PACKAGE_MODULES - 1),
            ));
        }

        let mut names = BTreeSet::new();
        names.insert(self.name.to_ascii_lowercase());
        let mut total = self.image.len() as u64;
        for module in &self.modules {
            validate_name("module", &module.file_name)?;
            validate_image("module", &module.bytes, true)?;
            if !names.insert(module.file_name.to_ascii_lowercase()) {
                return Err(ConfigError::new(
                    "modules",
                    format!("duplicate image name {:?}", module.file_name),
                ));
            }
            total = total.saturating_add(module.bytes.len() as u64);
        }
        if total > DEFAULT_MAPPED_IMAGE_BUDGET {
            return Err(ConfigError::new(
                "modules",
                "the package exceeds the 256 MiB mapped-image budget",
            ));
        }

        self.validate_layout()?;

        if !(1..=MAX_STEP_BUDGET).contains(&self.step_budget) {
            return Err(ConfigError::new(
                "step_budget",
                format!("must be in 1..={MAX_STEP_BUDGET}"),
            ));
        }
        if let Some(quantum) = self.scheduler_quantum
            && !(1..=MAX_QUANTUM).contains(&quantum)
        {
            return Err(ConfigError::new(
                "scheduler_quantum",
                format!("must be in 1..={MAX_QUANTUM}"),
            ));
        }
        Ok(())
    }

    fn validate_layout(&self) -> Result<(), ConfigError> {
        let layout = self.layout;
        if layout.image_base == 0 || !layout.image_base.is_multiple_of(0x1_0000) {
            return Err(ConfigError::new(
                "layout.image_base",
                "must be a nonzero 64 KiB-aligned guest address",
            ));
        }
        if !layout.stack_top.is_multiple_of(16) {
            return Err(ConfigError::new(
                "layout.stack_top",
                "must be 16-byte aligned",
            ));
        }
        let startup = layout.into_loader();
        let executable = self.modules.is_empty().then_some(self.image.as_slice());
        let stack = startup
            .stack_range(executable)
            .map_err(|error| ConfigError::new("layout.stack_top", error.to_string()))?;
        if !layout.tls_base.is_multiple_of(8) {
            return Err(ConfigError::new(
                "layout.tls_base",
                "must be 8-byte aligned",
            ));
        }
        let tls_array = startup
            .tls_array_range()
            .ok_or_else(|| ConfigError::new("layout.tls_base", "the TLS array overflows"))?;
        let teb = startup.teb_range().ok_or_else(|| {
            ConfigError::new("layout.tls_base", "the thread environment block overflows")
        })?;
        let image_end = layout
            .image_base
            .checked_add(DEFAULT_MAPPED_IMAGE_BUDGET)
            .ok_or_else(|| ConfigError::new("layout.image_base", "the image arena overflows"))?;
        let ranges = [
            ("image arena", layout.image_base..image_end),
            ("stack", stack),
            ("TLS array", tls_array),
            ("TEB", teb),
        ];
        for (index, (name, range)) in ranges.iter().enumerate() {
            for (other_name, other_range) in &ranges[index + 1..] {
                if range.start < other_range.end && other_range.start < range.end {
                    return Err(ConfigError::new(
                        "layout",
                        format!("the {name} overlaps the {other_name}"),
                    ));
                }
            }
        }
        Ok(())
    }
}

fn validate_name(field: &'static str, name: &str) -> Result<(), ConfigError> {
    if name.is_empty() || name.len() > 128 || name.contains('\0') {
        return Err(ConfigError::new(
            field,
            "must be 1..=128 characters without a NUL byte",
        ));
    }
    Ok(())
}

fn validate_storage_scope(scope: &str) -> Result<(), ConfigError> {
    if scope.is_empty() || scope.len() > MAX_STORAGE_SCOPE {
        return Err(ConfigError::new(
            "storage_scope",
            format!("must be 1..={MAX_STORAGE_SCOPE} characters"),
        ));
    }
    if !scope
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(ConfigError::new(
            "storage_scope",
            "must contain only ASCII letters, digits, '-' or '_'",
        ));
    }
    Ok(())
}

fn validate_image(field: &'static str, bytes: &[u8], dll: bool) -> Result<(), ConfigError> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(ConfigError::new(
            field,
            format!("must be 1..={MAX_IMAGE_BYTES} bytes"),
        ));
    }
    let pe = ParsedPe::parse(bytes)
        .map_err(|error| ConfigError::new(field, format!("not a PE32+ image: {error}")))?;
    if pe.is_dll() != dll {
        return Err(ConfigError::new(
            field,
            if dll {
                "a companion module must be a PE DLL"
            } else {
                "the application image must be a PE executable, not a DLL"
            },
        ));
    }
    Ok(())
}

/// The first configuration error, with the field that caused it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub field: &'static str,
    pub message: String,
}

impl ConfigError {
    fn new(field: &'static str, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "config.{}: {}", self.field, self.message)
    }
}

impl std::error::Error for ConfigError {}
