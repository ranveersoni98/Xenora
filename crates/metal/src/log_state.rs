// SPDX-License-Identifier: GPL-3.0-or-later

//! Shader logging and GPU diagnostics through `MTLLogState`.
//!
//! `MTLLogState` is the container that collects log messages emitted by Metal
//! shaders. A log state is created from an `MTLLogStateDescriptor`, attached to
//! a command queue (`MTLCommandQueue.logState`) or a command buffer
//! (`MTLCommandBufferDescriptor.logState`, a command buffer's own state wins
//! over its queue's), and read back after GPU execution
//! (`MTLCommandBuffer.logs`, an `MTLLogContainer` of `MTLFunctionLog` entries).
//! Messages cost something to produce even when nobody prints them, so shader
//! logging must also be enabled at compile time with
//! `MTLCompileOptions.enableLogging`.
//!
//! Sources for the facts encoded below:
//!
//! - <https://developer.apple.com/documentation/metal/mtllogstate>
//! - `MTLLogState.h`, `MTLFunctionLog.h`, `MTLCommandBuffer.h`,
//!   `MTLCommandQueue.h`, `MTLLibrary.h` and `MTLDevice.h` in the macOS SDK.
//!
//! SDK facts (macOS 15.0 / iOS 18.0 and later):
//!
//! - `MTLLogLevel` is `Undefined = 0`, `Debug = 1`, `Info = 2`,
//!   `Notice = 3`, `Error = 4`, `Fault = 5`.
//! - `MTLLogStateDescriptor.level` is the *minimum* level printed; messages
//!   with a lower level are dropped on the GPU side.
//! - `MTLLogStateDescriptor.bufferSize` has a documented minimum of 1 KiB.
//! - `MTLLogStateErrorInvalidSize` and `MTLLogStateErrorInvalid` are the two
//!   documented creation errors.
//! - The log handler block receives `(subSystem, category, logLevel, message)`;
//!   only `message` is non-nullable.
//! - `MTLFunctionLog` exposes `type` (only `Validation = 0` is defined),
//!   `encoderLabel`, `function` and `debugLocation`, all but `type` nullable.
//!   `MTLFunctionLogDebugLocation` exposes `functionName`, `URL`, `line` and
//!   `column`.
//!
//! # Adoption plan
//!
//! Nothing here touches Metal yet: the pure parts below (level mapping,
//! descriptor validation, and decoding of handler and function-log records)
//! are the pieces that can be tested on the CPU. Wiring them into the backend
//! needs these API calls:
//!
//! 1. `MTLDevice.newLogStateWithDescriptor:error:` with an
//!    `MTLLogStateDescriptor` whose `level` and `bufferSize` come from
//!    [`LogStateDescriptor`], then `MTLLogState.addLogHandler:` (or the
//!    default handler) to receive [`LogMessage`] records.
//! 2. `MTLCompileOptions.enableLogging = YES` in
//!    `crates/metal/src/compute_parts/helpers.rs:146` (`compile_options`),
//!    gated by a runtime opt-in so shipping builds keep the overhead off.
//! 3. `MTLCommandQueue.logState` on the native compute queue created at
//!    `crates/metal/src/compute.rs:808-810`, and, for per-submission control,
//!    `MTLCommandBufferDescriptor.logState` on the synchronous command buffer
//!    at `crates/metal/src/compute.rs:1049-1053`.
//! 4. After completion, iterate `MTLCommandBuffer.logs` and decode each
//!    `MTLFunctionLog` through [`FunctionLogRecord::decode`].
//!
//! Integration file:line references are to the tree as of this writing and
//! may move. Risks: logging has a measurable GPU cost even with the buffer
//! enabled and no messages printed; the per-message handler block runs on
//! Metal's own thread and must not touch guest state without synchronization;
//! `bufferSize` is fixed at creation, so a small buffer can drop messages; the
//! descriptor's `level` filters on the GPU side and cannot recover messages
//! dropped there; and `MTLLogStateErrorInvalid` has no documented cause, so
//! creation failures must be reported verbatim rather than guessed at.

use std::fmt;

/// Severity of a shader log message, mirroring `MTLLogLevel`.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum LogLevel {
    /// No level was set; as a minimum it admits every message.
    Undefined,
    /// Diagnostic information.
    Debug,
    /// Additional information.
    Info,
    /// Notifications.
    Notice,
    /// Errors.
    Error,
    /// Fault information.
    Fault,
}

impl LogLevel {
    /// Every level, in SDK order.
    pub const ALL: [Self; 6] = [
        Self::Undefined,
        Self::Debug,
        Self::Info,
        Self::Notice,
        Self::Error,
        Self::Fault,
    ];

    /// Map the SDK's raw `NSInteger` value, or `None` when it is not a
    /// `MTLLogLevel` this crate knows.
    pub const fn from_raw(raw: isize) -> Option<Self> {
        match raw {
            0 => Some(Self::Undefined),
            1 => Some(Self::Debug),
            2 => Some(Self::Info),
            3 => Some(Self::Notice),
            4 => Some(Self::Error),
            5 => Some(Self::Fault),
            _ => None,
        }
    }

    /// The SDK's raw `NSInteger` value.
    pub const fn raw(self) -> isize {
        match self {
            Self::Undefined => 0,
            Self::Debug => 1,
            Self::Info => 2,
            Self::Notice => 3,
            Self::Error => 4,
            Self::Fault => 5,
        }
    }

    /// Lower-case name used in configuration and reports.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Undefined => "undefined",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Notice => "notice",
            Self::Error => "error",
            Self::Fault => "fault",
        }
    }

    /// Parse a level name, case-insensitively.
    ///
    /// Only the six SDK names are accepted; aliases such as `warn` or `trace`
    /// do not exist in `MTLLogLevel` and are not invented here.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|level| level.name().eq_ignore_ascii_case(text))
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Minimum buffer size the SDK documents for `MTLLogStateDescriptor.bufferSize`.
pub const MIN_LOG_BUFFER_SIZE: usize = 1024;

/// Why a [`LogStateDescriptor`] cannot be handed to
/// `MTLDevice.newLogStateWithDescriptor:error:`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogStateError {
    /// `bufferSize` is below the SDK's documented 1 KiB minimum.
    BelowMinimum {
        /// The requested size.
        requested: usize,
        /// The documented minimum.
        minimum: usize,
    },
    /// `bufferSize` does not fit the descriptor's signed `NSInteger`.
    ExceedsInteger {
        /// The requested size.
        requested: usize,
        /// The largest representable size.
        maximum: usize,
    },
}

impl LogStateError {
    /// The `MTLLogStateError` code Metal reports for this problem.
    ///
    /// Both size problems map to `MTLLogStateErrorInvalidSize`; the SDK does
    /// not document when `MTLLogStateErrorInvalid` is raised.
    pub const fn sdk_code(self) -> usize {
        match self {
            Self::BelowMinimum { .. } | Self::ExceedsInteger { .. } => 1,
        }
    }
}

impl fmt::Display for LogStateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BelowMinimum { requested, minimum } => write!(
                formatter,
                "log buffer of {requested} bytes is below the {minimum}-byte minimum"
            ),
            Self::ExceedsInteger { requested, maximum } => write!(
                formatter,
                "log buffer of {requested} bytes exceeds NSInteger's {maximum}"
            ),
        }
    }
}

/// A validated `MTLLogStateDescriptor`: the minimum level printed and the size
/// of the GPU-side buffer that holds the messages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogStateDescriptor {
    /// Minimum level admitted; lower-level messages are dropped on the GPU.
    pub level: LogLevel,
    /// GPU-side log buffer size in bytes.
    pub buffer_size: usize,
}

impl LogStateDescriptor {
    /// A descriptor with the documented minimum buffer.
    pub const fn with_minimum_buffer(level: LogLevel) -> Self {
        Self {
            level,
            buffer_size: MIN_LOG_BUFFER_SIZE,
        }
    }

    /// Check the values against what the SDK documents.
    pub const fn validate(self) -> Result<(), LogStateError> {
        if self.buffer_size < MIN_LOG_BUFFER_SIZE {
            return Err(LogStateError::BelowMinimum {
                requested: self.buffer_size,
                minimum: MIN_LOG_BUFFER_SIZE,
            });
        }
        if self.buffer_size > isize::MAX as usize {
            return Err(LogStateError::ExceedsInteger {
                requested: self.buffer_size,
                maximum: isize::MAX as usize,
            });
        }
        Ok(())
    }

    /// Whether a message at `level` survives the GPU-side filter.
    ///
    /// The descriptor's level is a minimum, so a message is admitted when its
    /// level is greater than or equal to it. `Undefined` (zero) admits
    /// everything, which is what the raw comparison implies.
    pub const fn admits(self, level: LogLevel) -> bool {
        level.raw() >= self.level.raw()
    }
}

/// One message delivered to the `MTLLogState.addLogHandler:` block.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogMessage {
    /// Subsystem of the message, when the shader or Metal supplied one.
    pub subsystem: Option<String>,
    /// Category of the message, when one was supplied.
    pub category: Option<String>,
    /// Severity of the message.
    pub level: LogLevel,
    /// The message text; the only non-nullable part of the handler input.
    pub message: String,
}

/// A raw log level outside the six values `MTLLogLevel` defines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnknownLogLevel(pub isize);

impl LogMessage {
    /// Decode the handler block's arguments.
    ///
    /// `subsystem` and `category` are nullable in the SDK and are passed as
    /// options; an out-of-range level is reported instead of being folded into
    /// a neighbouring severity.
    pub fn decode(
        subsystem: Option<&str>,
        category: Option<&str>,
        level: isize,
        message: &str,
    ) -> Result<Self, UnknownLogLevel> {
        let level = LogLevel::from_raw(level).ok_or(UnknownLogLevel(level))?;
        Ok(Self {
            subsystem: subsystem.map(str::to_owned),
            category: category.map(str::to_owned),
            level,
            message: message.to_owned(),
        })
    }

    /// Render the message as `subsystem/category [level] text`, omitting the
    /// parts the SDK left null.
    pub fn render(&self) -> String {
        let mut prefix = String::new();
        match (&self.subsystem, &self.category) {
            (Some(subsystem), Some(category)) => {
                prefix.push_str(subsystem);
                prefix.push('/');
                prefix.push_str(category);
            }
            (Some(subsystem), None) => prefix.push_str(subsystem),
            (None, Some(category)) => prefix.push_str(category),
            (None, None) => {}
        }
        if !prefix.is_empty() {
            prefix.push(' ');
        }
        format!("{prefix}[{}] {}", self.level, self.message)
    }
}

/// The `MTLFunctionLogType` of a function log entry.
///
/// The SDK currently defines only `Validation`; any other raw value is kept
/// rather than guessed at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FunctionLogType {
    /// A validation message.
    Validation,
    /// A raw value this crate does not know.
    Unknown(usize),
}

impl FunctionLogType {
    /// Map the SDK's raw `NSUInteger` value.
    pub const fn from_raw(raw: usize) -> Self {
        match raw {
            0 => Self::Validation,
            other => Self::Unknown(other),
        }
    }

    /// The SDK's raw `NSUInteger` value.
    pub const fn raw(self) -> usize {
        match self {
            Self::Validation => 0,
            Self::Unknown(other) => other,
        }
    }
}

/// Source position from `MTLFunctionLogDebugLocation`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DebugLocation {
    /// The faulting function, when Metal named one.
    pub function_name: Option<String>,
    /// Source file location, when one is available.
    pub url: Option<String>,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column within the line.
    pub column: usize,
}

/// The fields of an `MTLFunctionLog` as they arrive from Metal, before decoding.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RawFunctionLog {
    /// Raw `MTLFunctionLogType`.
    pub log_type: usize,
    /// Label of the encoder that produced the log.
    pub encoder_label: Option<String>,
    /// Name of the `MTLFunction`, when one is attached.
    pub function_name: Option<String>,
    /// Source position, when one is attached.
    pub debug_location: Option<DebugLocation>,
}

/// A decoded `MTLFunctionLog` entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionLogRecord {
    /// The log type, with unknown raw values preserved.
    pub log_type: FunctionLogType,
    /// Label of the encoder that produced the log.
    pub encoder_label: Option<String>,
    /// Name of the `MTLFunction`, when one is attached.
    pub function_name: Option<String>,
    /// Source position, when one is attached.
    pub debug_location: Option<DebugLocation>,
}

impl FunctionLogRecord {
    /// Decode one `MTLFunctionLog`.
    pub fn decode(raw: RawFunctionLog) -> Self {
        Self {
            log_type: FunctionLogType::from_raw(raw.log_type),
            encoder_label: raw.encoder_label,
            function_name: raw.function_name,
            debug_location: raw.debug_location,
        }
    }

    /// Best available name for the origin of the message: the encoder label,
    /// then the function, then `"unknown"`.
    pub fn origin(&self) -> &str {
        self.encoder_label
            .as_deref()
            .or(self.function_name.as_deref())
            .or_else(|| self.debug_location.as_ref()?.function_name.as_deref())
            .unwrap_or("unknown")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_round_trip_the_sdk_raw_values() {
        for (raw, level) in [
            (0isize, LogLevel::Undefined),
            (1, LogLevel::Debug),
            (2, LogLevel::Info),
            (3, LogLevel::Notice),
            (4, LogLevel::Error),
            (5, LogLevel::Fault),
        ] {
            assert_eq!(LogLevel::from_raw(raw), Some(level));
            assert_eq!(level.raw(), raw);
        }
        // Out-of-range values are unknown, never a made-up severity.
        assert_eq!(LogLevel::from_raw(-1), None);
        assert_eq!(LogLevel::from_raw(6), None);
    }

    #[test]
    fn level_names_parse_case_insensitively_and_reject_invented_aliases() {
        assert_eq!(LogLevel::parse("ERROR"), Some(LogLevel::Error));
        assert_eq!(LogLevel::parse("Debug"), Some(LogLevel::Debug));
        assert_eq!(LogLevel::parse("fault"), Some(LogLevel::Fault));
        assert_eq!(LogLevel::parse("warn"), None);
        assert_eq!(LogLevel::parse(""), None);
        for level in LogLevel::ALL {
            assert_eq!(LogLevel::parse(level.name()), Some(level));
        }
    }

    #[test]
    fn descriptor_requires_the_documented_minimum_buffer() {
        let under = LogStateDescriptor {
            level: LogLevel::Error,
            buffer_size: MIN_LOG_BUFFER_SIZE - 1,
        };
        assert_eq!(
            under.validate(),
            Err(LogStateError::BelowMinimum {
                requested: MIN_LOG_BUFFER_SIZE - 1,
                minimum: MIN_LOG_BUFFER_SIZE,
            })
        );
        assert_eq!(under.validate().unwrap_err().sdk_code(), 1);
        assert!(under.validate().unwrap_err().to_string().contains("1024"));

        let exact = LogStateDescriptor::with_minimum_buffer(LogLevel::Error);
        assert_eq!(exact.validate(), Ok(()));

        let too_large = LogStateDescriptor {
            level: LogLevel::Error,
            buffer_size: isize::MAX as usize + 1,
        };
        assert!(matches!(
            too_large.validate(),
            Err(LogStateError::ExceedsInteger { .. })
        ));
    }

    #[test]
    fn descriptor_admits_levels_at_or_above_its_minimum() {
        let descriptor = LogStateDescriptor::with_minimum_buffer(LogLevel::Notice);
        assert!(!descriptor.admits(LogLevel::Debug));
        assert!(!descriptor.admits(LogLevel::Info));
        assert!(descriptor.admits(LogLevel::Notice));
        assert!(descriptor.admits(LogLevel::Error));
        assert!(descriptor.admits(LogLevel::Fault));

        // The default (undefined) filter admits everything.
        let all = LogStateDescriptor::with_minimum_buffer(LogLevel::Undefined);
        for level in LogLevel::ALL {
            assert!(all.admits(level), "{level:?}");
        }
    }

    #[test]
    fn handler_message_decodes_nullable_fields_and_rejects_unknown_levels() {
        let message =
            LogMessage::decode(Some("com.apple.Metal"), None, 4, "invalid binding").unwrap();
        assert_eq!(message.level, LogLevel::Error);
        assert_eq!(message.subsystem.as_deref(), Some("com.apple.Metal"));
        assert_eq!(message.category, None);
        assert_eq!(message.render(), "com.apple.Metal [error] invalid binding");

        let bare = LogMessage::decode(None, None, 1, "hello").unwrap();
        assert_eq!(bare.render(), "[debug] hello");

        assert_eq!(
            LogMessage::decode(None, None, 42, "future"),
            Err(UnknownLogLevel(42))
        );
    }

    #[test]
    fn function_log_decode_preserves_optionals_and_unknown_types() {
        let record = FunctionLogRecord::decode(RawFunctionLog {
            log_type: 0,
            encoder_label: Some("compute-pass".to_string()),
            function_name: Some("xenora_vertex".to_string()),
            debug_location: Some(DebugLocation {
                function_name: Some("xenora_vertex".to_string()),
                url: Some("file:///shaders/xenora.msl".to_string()),
                line: 42,
                column: 7,
            }),
        });
        assert_eq!(record.log_type, FunctionLogType::Validation);
        assert_eq!(record.origin(), "compute-pass");
        let location = record.debug_location.as_ref().unwrap();
        assert_eq!(location.line, 42);
        assert_eq!(location.column, 7);

        // Missing optional fields decode to None, and an unknown type keeps
        // its raw value.
        let sparse = FunctionLogRecord::decode(RawFunctionLog {
            log_type: 9,
            ..RawFunctionLog::default()
        });
        assert_eq!(sparse.log_type, FunctionLogType::Unknown(9));
        assert_eq!(sparse.log_type.raw(), 9);
        assert_eq!(sparse.origin(), "unknown");
        assert!(sparse.encoder_label.is_none());
        assert!(sparse.debug_location.is_none());
    }

    #[test]
    fn function_log_origin_falls_back_from_encoder_to_function_to_location() {
        let mut record = FunctionLogRecord::decode(RawFunctionLog {
            log_type: 0,
            encoder_label: None,
            function_name: Some("kernel_a".to_string()),
            debug_location: None,
        });
        assert_eq!(record.origin(), "kernel_a");

        record.function_name = None;
        record.debug_location = Some(DebugLocation {
            function_name: Some("kernel_b".to_string()),
            ..DebugLocation::default()
        });
        assert_eq!(record.origin(), "kernel_b");
    }
}
