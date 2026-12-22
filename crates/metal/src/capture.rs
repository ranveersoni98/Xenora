// SPDX-License-Identifier: GPL-3.0-or-later

//! Opt-in programmatic Metal frame capture through `MTLCaptureManager`.
//!
//! Metal's capture manager records the command buffers created and committed
//! while a capture session is active. This module wraps the documented
//! descriptor-based flow:
//!
//! 1. Query `supportsDestination` for the requested destination.
//! 2. Build an `MTLCaptureDescriptor` with a capture object (device, command
//!    queue or capture scope), a destination and, for a GPU trace document,
//!    an output URL.
//! 3. `startCaptureWithDescriptor:error:` before the workload and
//!    `stopCapture` after it.
//!
//! Apple's documentation:
//! <https://developer.apple.com/documentation/metal/mtlcapturemanager>,
//! <https://developer.apple.com/documentation/metal/mtlcapturedescriptor>,
//! <https://developer.apple.com/documentation/metal/mtlcapturedestination> and
//! <https://developer.apple.com/documentation/metal/mtlcapturescope>.
//!
//! ## Opt-in switch
//!
//! Capture is off unless `XENORA_METAL_CAPTURE=1`. `XENORA_METAL_CAPTURE_DIR`
//! overrides the output directory (default
//! [`DEFAULT_CAPTURE_DIR`], `artifacts/metal-capture`, which is git-ignored).
//!
//! ## Limitation
//!
//! A real capture needs a Metal GPU and the Metal developer tools. The pure
//! helpers (switch parsing, path construction, descriptor validation and the
//! unsupported-destination error) are unit-tested here with an injected
//! capability value; actually starting a capture is not exercised by the
//! default test suite because it requires GPU execution.

use std::cell::Cell;
use std::fmt;
use std::path::{Path, PathBuf};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSString, NSURL};
use objc2_metal::{
    MTLCaptureDescriptor, MTLCaptureDestination, MTLCaptureManager, MTLCaptureScope,
    MTLCommandQueue, MTLDevice,
};

/// Environment switch that opts into capture. Only `1` enables it.
pub const CAPTURE_ENV_VAR: &str = "XENORA_METAL_CAPTURE";

/// Environment override for the capture output directory.
pub const CAPTURE_DIR_ENV_VAR: &str = "XENORA_METAL_CAPTURE_DIR";

/// Default output directory, relative to the process working directory.
/// `artifacts/` is git-ignored.
pub const DEFAULT_CAPTURE_DIR: &str = "artifacts/metal-capture";

/// Extension of a GPU trace document written by Metal.
pub const CAPTURE_FILE_EXTENSION: &str = "gputrace";

/// Longest label kept in a capture file name.
const MAX_CAPTURE_LABEL_CHARS: usize = 64;

/// File-name stem used when a label sanitizes to nothing.
const FALLBACK_CAPTURE_LABEL: &str = "capture";

/// A capture request could not be prepared or started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
    /// `XENORA_METAL_CAPTURE` held something other than `0` or `1`.
    InvalidSwitch { value: String },
    /// `supportsDestination` rejected the requested destination.
    UnsupportedDestination { destination: MTLCaptureDestination },
    /// A GPU trace document destination was requested without an output URL.
    MissingOutputUrl,
    /// The output directory could not be created.
    OutputDirectory { path: PathBuf, message: String },
    /// `MTLCaptureManager` already has a capture running.
    AlreadyCapturing,
    /// `startCaptureWithDescriptor:error:` returned an error.
    StartFailed { message: String },
}

/// Human-readable destination name for diagnostics.
fn destination_name(destination: MTLCaptureDestination) -> &'static str {
    if destination == MTLCaptureDestination::GPUTraceDocument {
        "GPU trace document"
    } else if destination == MTLCaptureDestination::DeveloperTools {
        "Developer Tools"
    } else {
        "unknown destination"
    }
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSwitch { value } => write!(
                f,
                "{CAPTURE_ENV_VAR} must be 0 or 1 (got {value:?}); Metal capture stays off"
            ),
            Self::UnsupportedDestination { destination } => write!(
                f,
                "Metal capture destination {} is not supported on this system; capture skipped",
                destination_name(*destination)
            ),
            Self::MissingOutputUrl => write!(
                f,
                "Metal capture to a GPU trace document needs an output URL"
            ),
            Self::OutputDirectory { path, message } => write!(
                f,
                "could not create Metal capture directory {}: {message}",
                path.display()
            ),
            Self::AlreadyCapturing => write!(f, "a Metal capture is already in progress"),
            Self::StartFailed { message } => {
                write!(f, "Metal capture failed to start: {message}")
            }
        }
    }
}

impl std::error::Error for CaptureError {}

/// Parse the opt-in switch. Unset or empty means off; only `1` turns it on.
/// `0` is an explicit off. Anything else is an error so a typo never silently
/// enables a heavyweight capture.
pub fn capture_switch_from(raw: Option<&str>) -> Result<bool, CaptureError> {
    match raw.map(str::trim) {
        None | Some("") | Some("0") => Ok(false),
        Some("1") => Ok(true),
        Some(other) => Err(CaptureError::InvalidSwitch {
            value: other.to_string(),
        }),
    }
}

/// Filesystem-safe label for a capture file: ASCII alphanumerics, `-` and `_`
/// are kept, every other run collapses to a single `-`, leading/trailing `-`
/// is trimmed, the result is capped at [`MAX_CAPTURE_LABEL_CHARS`] characters,
/// and an empty result becomes [`FALLBACK_CAPTURE_LABEL`].
pub fn sanitize_capture_label(label: &str) -> String {
    let mut slug = String::new();
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            slug.push(ch);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(MAX_CAPTURE_LABEL_CHARS);
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        FALLBACK_CAPTURE_LABEL.to_string()
    } else {
        slug
    }
}

/// Output path for one capture: `<dir>/<sanitized label>.gputrace`, with
/// [`DEFAULT_CAPTURE_DIR`] when no directory is supplied.
pub fn capture_output_path(dir: Option<&Path>, label: &str) -> PathBuf {
    let dir = dir.unwrap_or_else(|| Path::new(DEFAULT_CAPTURE_DIR));
    dir.join(format!(
        "{}.{}",
        sanitize_capture_label(label),
        CAPTURE_FILE_EXTENSION
    ))
}

/// Injected capability query: `true` when `destination` is supported.
///
/// The real caller passes `MTLCaptureManager::supportsDestination`; tests pass
/// a fake closure so the unsupported path is exercised without a GPU.
pub fn capture_supported_by(
    supports: impl Fn(MTLCaptureDestination) -> bool,
    destination: MTLCaptureDestination,
) -> bool {
    supports(destination)
}

/// Validate a capture descriptor's essential fields before it is submitted.
///
/// `destination_supported` is the value returned by `supportsDestination`
/// (or an injected fake). A GPU trace document destination additionally
/// requires a non-empty output path; Developer Tools does not.
pub fn validate_capture_request(
    destination: MTLCaptureDestination,
    destination_supported: bool,
    output_path: Option<&Path>,
) -> Result<(), CaptureError> {
    if !destination_supported {
        return Err(CaptureError::UnsupportedDestination { destination });
    }
    if destination == MTLCaptureDestination::GPUTraceDocument
        && output_path.is_none_or(|path| path.as_os_str().is_empty())
    {
        return Err(CaptureError::MissingOutputUrl);
    }
    Ok(())
}

/// Owner of one programmatic capture session. `Drop` stops an active capture.
pub struct MetalCapture {
    manager: Retained<MTLCaptureManager>,
    destination: MTLCaptureDestination,
    output_path: Option<PathBuf>,
    capturing: Cell<bool>,
}

impl MetalCapture {
    /// Build a capture session from the environment, or `None` when the
    /// opt-in switch is off. Creates the output directory when capturing.
    pub fn from_env(label: &str) -> Result<Option<Self>, CaptureError> {
        let enabled = capture_switch_from(std::env::var(CAPTURE_ENV_VAR).ok().as_deref())?;
        if !enabled {
            return Ok(None);
        }
        let dir = std::env::var_os(CAPTURE_DIR_ENV_VAR).map(PathBuf::from);
        let output_path = capture_output_path(dir.as_deref(), label);
        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| CaptureError::OutputDirectory {
                path: parent.to_path_buf(),
                message: error.to_string(),
            })?;
        }
        Ok(Some(Self::new(
            MTLCaptureDestination::GPUTraceDocument,
            Some(output_path),
        )))
    }

    /// Create a session for one destination and optional output path.
    pub fn new(destination: MTLCaptureDestination, output_path: Option<PathBuf>) -> Self {
        // SAFETY: sharedCaptureManager returns the process-wide manager; this
        // thread only queries capability and starts/stops captures on it.
        let manager = unsafe { MTLCaptureManager::sharedCaptureManager() };
        Self {
            manager,
            destination,
            output_path,
            capturing: Cell::new(false),
        }
    }

    /// Destination this session writes to.
    pub fn destination(&self) -> MTLCaptureDestination {
        self.destination
    }

    /// Output path, when the destination needs one.
    pub fn output_path(&self) -> Option<&Path> {
        self.output_path.as_deref()
    }

    /// Whether the system supports this session's destination.
    pub fn supports_destination(&self) -> bool {
        self.manager.supportsDestination(self.destination)
    }

    /// Start capturing commands from one command queue.
    pub fn start_on_queue(
        &self,
        queue: &ProtocolObject<dyn MTLCommandQueue>,
    ) -> Result<(), CaptureError> {
        let descriptor = MTLCaptureDescriptor::new();
        descriptor.set_capture_command_queue(queue);
        self.start(&descriptor)
    }

    /// Start capturing every command queue of one device.
    pub fn start_on_device(
        &self,
        device: &ProtocolObject<dyn MTLDevice>,
    ) -> Result<(), CaptureError> {
        let descriptor = MTLCaptureDescriptor::new();
        descriptor.set_capture_device(device);
        self.start(&descriptor)
    }

    /// Start capturing between the next `beginScope` and `endScope` of a scope.
    pub fn start_with_scope(
        &self,
        scope: &ProtocolObject<dyn MTLCaptureScope>,
    ) -> Result<(), CaptureError> {
        let descriptor = MTLCaptureDescriptor::new();
        descriptor.set_capture_scope(scope);
        self.start(&descriptor)
    }

    fn start(&self, descriptor: &MTLCaptureDescriptor) -> Result<(), CaptureError> {
        if self.capturing.get() {
            return Err(CaptureError::AlreadyCapturing);
        }
        validate_capture_request(
            self.destination,
            self.supports_destination(),
            self.output_path.as_deref(),
        )?;
        descriptor.setDestination(self.destination);
        if let Some(path) = &self.output_path {
            let path = NSString::from_str(&path.to_string_lossy());
            let url = NSURL::fileURLWithPath(&path);
            descriptor.setOutputURL(Some(&url));
        }
        self.manager
            .startCaptureWithDescriptor_error(descriptor)
            .map_err(|error| CaptureError::StartFailed {
                message: error.localizedDescription().to_string(),
            })?;
        self.capturing.set(true);
        Ok(())
    }

    /// Stop the active capture, if any. Idempotent.
    pub fn stop(&self) {
        if self.capturing.replace(false) {
            self.manager.stopCapture();
        }
    }

    /// Whether this session has started and not yet stopped.
    pub fn is_capturing(&self) -> bool {
        self.capturing.get()
    }
}

impl Drop for MetalCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Bracket a workload with a capture scope: `beginScope` on creation,
/// `endScope` plus `stopCapture` on [`end`](Self::end) or drop.
pub struct CaptureScope {
    capture: MetalCapture,
    scope: Retained<ProtocolObject<dyn MTLCaptureScope>>,
    ended: Cell<bool>,
}

impl CaptureScope {
    /// Begin a scope that records commands submitted to `queue`.
    pub fn begin_on_queue(
        queue: &ProtocolObject<dyn MTLCommandQueue>,
    ) -> Result<Option<Self>, CaptureError> {
        Self::begin("xenora-metal-queue", |capture| {
            capture.manager.newCaptureScopeWithCommandQueue(queue)
        })
    }

    /// Begin a scope that records commands submitted to `device`.
    pub fn begin_on_device(
        device: &ProtocolObject<dyn MTLDevice>,
    ) -> Result<Option<Self>, CaptureError> {
        Self::begin("xenora-metal-device", |capture| {
            capture.manager.newCaptureScopeWithDevice(device)
        })
    }

    fn begin(
        label: &str,
        make_scope: impl FnOnce(&MetalCapture) -> Retained<ProtocolObject<dyn MTLCaptureScope>>,
    ) -> Result<Option<Self>, CaptureError> {
        let Some(capture) = MetalCapture::from_env(label)? else {
            return Ok(None);
        };
        let scope = make_scope(&capture);
        scope.setLabel(Some(&NSString::from_str(label)));
        capture.start_with_scope(&scope)?;
        scope.beginScope();
        Ok(Some(Self {
            capture,
            scope,
            ended: Cell::new(false),
        }))
    }

    /// Whether this scope has already been ended.
    pub fn is_ended(&self) -> bool {
        self.ended.get()
    }

    /// End the scope and stop the capture. Idempotent.
    pub fn end(&self) {
        if !self.ended.replace(true) {
            self.scope.endScope();
            self.capture.stop();
        }
    }
}

impl Drop for CaptureScope {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_is_off_by_default_and_only_one_enables_it() {
        assert_eq!(capture_switch_from(None), Ok(false));
        assert_eq!(capture_switch_from(Some("")), Ok(false));
        assert_eq!(capture_switch_from(Some("0")), Ok(false));
        assert_eq!(capture_switch_from(Some(" 1 ")), Ok(true));
    }

    #[test]
    fn invalid_switch_is_an_error_naming_the_variable() {
        let error = capture_switch_from(Some("yes")).expect_err("must reject");
        assert_eq!(
            error,
            CaptureError::InvalidSwitch {
                value: "yes".to_string()
            }
        );
        let message = error.to_string();
        assert!(message.contains(CAPTURE_ENV_VAR), "{message}");
        assert!(message.contains("\"yes\""), "{message}");
    }

    #[test]
    fn output_path_defaults_to_the_ignored_artifacts_directory() {
        assert_eq!(
            capture_output_path(None, "frame"),
            PathBuf::from(DEFAULT_CAPTURE_DIR).join("frame.gputrace")
        );
        assert_eq!(
            capture_output_path(Some(Path::new("/tmp/captures")), "frame"),
            PathBuf::from("/tmp/captures/frame.gputrace")
        );
    }

    #[test]
    fn output_path_sanitizes_the_label() {
        assert_eq!(
            capture_output_path(None, "Frame 1: Main/Pass"),
            PathBuf::from(DEFAULT_CAPTURE_DIR).join("Frame-1-Main-Pass.gputrace")
        );
        assert_eq!(
            capture_output_path(None, "  "),
            PathBuf::from(DEFAULT_CAPTURE_DIR).join("capture.gputrace")
        );
        assert_eq!(sanitize_capture_label("ok_name-1"), "ok_name-1");
    }

    #[test]
    fn long_labels_are_capped() {
        let label = "a".repeat(MAX_CAPTURE_LABEL_CHARS + 10);
        let slug = sanitize_capture_label(&label);
        assert_eq!(slug.chars().count(), MAX_CAPTURE_LABEL_CHARS);
    }

    #[test]
    fn gpu_trace_document_requires_an_output_path() {
        let destination = MTLCaptureDestination::GPUTraceDocument;
        let path = Path::new("artifacts/metal-capture/run.gputrace");
        assert_eq!(
            validate_capture_request(destination, true, Some(path)),
            Ok(())
        );
        assert_eq!(
            validate_capture_request(destination, true, None),
            Err(CaptureError::MissingOutputUrl)
        );
        assert_eq!(
            validate_capture_request(destination, true, Some(Path::new(""))),
            Err(CaptureError::MissingOutputUrl)
        );
    }

    #[test]
    fn developer_tools_destination_needs_no_output_path() {
        assert_eq!(
            validate_capture_request(MTLCaptureDestination::DeveloperTools, true, None),
            Ok(())
        );
    }

    #[test]
    fn unsupported_destination_fails_cleanly_with_an_injected_capability() {
        let destination = MTLCaptureDestination::GPUTraceDocument;
        let supported = capture_supported_by(|_| false, destination);
        assert!(!supported);
        let error = validate_capture_request(
            destination,
            supported,
            Some(Path::new("artifacts/metal-capture/run.gputrace")),
        )
        .expect_err("unsupported destination must fail");
        assert_eq!(error, CaptureError::UnsupportedDestination { destination });
        let message = error.to_string();
        assert!(message.contains("GPU trace document"), "{message}");
        assert!(message.contains("not supported"), "{message}");
    }

    #[test]
    fn injected_capability_can_select_a_destination() {
        let supports_trace = |destination| destination == MTLCaptureDestination::GPUTraceDocument;
        assert!(capture_supported_by(
            supports_trace,
            MTLCaptureDestination::GPUTraceDocument
        ));
        assert!(!capture_supported_by(
            supports_trace,
            MTLCaptureDestination::DeveloperTools
        ));
    }
}
