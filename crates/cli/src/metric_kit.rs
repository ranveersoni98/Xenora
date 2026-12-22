// SPDX-License-Identifier: GPL-3.0-or-later

//! MetricKit payload ingestion for Xenora's host diagnostics.
//!
//! MetricKit (<https://developer.apple.com/documentation/metrickit>) aggregates
//! performance metrics and diagnostics and hands them to a registered
//! `MXMetricManagerSubscriber` asynchronously, on a background queue, at most
//! about once per day and only while the process is running (`MXMetricManager.h`,
//! `MXMetricPayload.h` and `MXDiagnosticPayload.h`). A short-lived command-line
//! run therefore usually receives nothing, which makes the delivery API a poor
//! fit for a one-shot CLI. This module separates the useful, machine-independent
//! part from the part that needs a long-lived Apple-host process:
//!
//! - [`parse_summary`] turns a captured payload's JSON representation
//!   (`MXMetricPayload.JSONRepresentation`, `MXDiagnosticPayload.JSONRepresentation`
//!   or `dictionaryRepresentation`) into a bounded [`Summary`].
//! - [`Summary::to_json`] exports that summary as stable JSON.
//! - [`SUBSCRIBER_PLAN`] records how a long-running process registers a
//!   subscriber and drains past payloads, without requiring MetricKit here.
//!
//! Values are looked up tolerantly by the property names in the SDK headers
//! (`MXMetricPayload.h`, `MXDiagnosticPayload.h`, `MXCrashDiagnostic.h`,
//! `MXHangDiagnostic.h`, `MXCPUMetric.h`, `MXGPUMetric.h`, `MXMemoryMetric.h`)
//! at the top level or nested inside a metadata object; unknown keys are
//! ignored. Call-stack frames are recognized by their documented
//! `binaryName`/`offsetInBinary` fields at any depth, independent of the tree
//! wrappers around them. Input size, strings, collections and JSON depth are all
//! bounded so an oversized or hostile payload cannot exhaust memory.
//!
//! Measurement units are matched case-insensitively. Unknown units produce no
//! value rather than a guessed scale, and a bare number is read as the base
//! unit (seconds or bytes).
//!
//! This module has no MetricKit dependency: it never links the framework and is
//! tested on synthetic payload JSON on any host. Real payload capture and
//! subscriber delivery remain macOS-only work for a long-running process.

use std::fmt::{self, Write as _};

/// Largest accepted payload document.
pub const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
/// Most diagnostics summarized per category.
pub const MAX_DIAGNOSTICS: usize = 32;
/// Most call-stack frames retained per diagnostic.
pub const MAX_FRAMES: usize = 64;
/// Longest retained string, in bytes.
pub const MAX_STRING_BYTES: usize = 256;
/// Deepest JSON nesting accepted.
pub const MAX_JSON_DEPTH: usize = 64;
/// Total JSON values accepted in one payload.
pub const MAX_JSON_NODES: usize = 200_000;
/// Objects visited while looking up one field.
const MAX_LOOKUP_DEPTH: usize = 8;
/// Objects visited while walking one call-stack tree.
const MAX_FRAME_SCAN: usize = 16_384;

/// Which MetricKit payload families a document contained.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PayloadKind {
    /// Neither a metric nor a diagnostic payload.
    #[default]
    Unknown,
    /// A metric payload (`MXMetricPayload`).
    Metric,
    /// A diagnostic payload (`MXDiagnosticPayload`).
    Diagnostic,
    /// Both families in one document.
    Mixed,
}

impl PayloadKind {
    /// Stable lower-case name used by the JSON export.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Metric => "metric",
            Self::Diagnostic => "diagnostic",
            Self::Mixed => "mixed",
        }
    }
}

/// One crash diagnostic, bounded and reduced to scalar fields.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Crash {
    /// Mach exception type (`MXCrashDiagnostic.exceptionType`).
    pub exception_type: Option<u64>,
    /// Processor-specific exception code.
    pub exception_code: Option<u64>,
    /// Signal that terminated the process.
    pub signal: Option<u64>,
    /// System termination reason string.
    pub termination_reason: Option<String>,
    /// Root-most call-stack frame, rendered as `binary+0xoffset`.
    pub top_frame: Option<String>,
    /// Frames observed, including ones beyond [`MAX_FRAMES`].
    pub frame_count: usize,
    /// Whether frames were dropped by the [`MAX_FRAMES`] bound.
    pub frames_truncated: bool,
}

/// One hang diagnostic, bounded and reduced to scalar fields.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hang {
    /// Hang duration in seconds (`MXHangDiagnostic.hangDuration`).
    pub duration_seconds: Option<f64>,
    /// Root-most call-stack frame, rendered as `binary+0xoffset`.
    pub top_frame: Option<String>,
    /// Frames observed, including ones beyond [`MAX_FRAMES`].
    pub frame_count: usize,
    /// Whether frames were dropped by the [`MAX_FRAMES`] bound.
    pub frames_truncated: bool,
}

/// A bounded digest of one MetricKit payload.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    /// Payload families found in the document.
    pub kind: PayloadKind,
    /// Start of the aggregation window (`timeStampBegin`).
    pub window_begin: Option<String>,
    /// End of the aggregation window (`timeStampEnd`).
    pub window_end: Option<String>,
    /// Latest application version (`latestApplicationVersion`).
    pub app_version: Option<String>,
    /// Cumulative CPU time in seconds.
    pub cpu_seconds: Option<f64>,
    /// Cumulative GPU time in seconds.
    pub gpu_seconds: Option<f64>,
    /// Peak memory in bytes.
    pub peak_memory_bytes: Option<u64>,
    /// Average suspended memory in bytes.
    pub average_suspended_memory_bytes: Option<u64>,
    /// Retained crash diagnostics, at most [`MAX_DIAGNOSTICS`].
    pub crashes: Vec<Crash>,
    /// Retained hang diagnostics, at most [`MAX_DIAGNOSTICS`].
    pub hangs: Vec<Hang>,
    /// CPU-exception diagnostics observed.
    pub cpu_exceptions: usize,
    /// Disk-write-exception diagnostics observed.
    pub disk_write_exceptions: usize,
    /// Whether any collection or frame list was cut by a bound.
    pub truncated: bool,
}

impl Summary {
    /// Export the summary as stable, single-line JSON.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\"schema\":1");
        field(&mut out, "kind");
        push_json_str(&mut out, self.kind.as_str());

        out.push_str(",\"window\":{");
        out.push_str("\"begin\":");
        push_opt_str(&mut out, self.window_begin.as_deref());
        out.push_str(",\"end\":");
        push_opt_str(&mut out, self.window_end.as_deref());
        out.push('}');

        field(&mut out, "app_version");
        push_opt_str(&mut out, self.app_version.as_deref());
        field(&mut out, "cpu_seconds");
        push_opt_f64(&mut out, self.cpu_seconds);
        field(&mut out, "gpu_seconds");
        push_opt_f64(&mut out, self.gpu_seconds);
        field(&mut out, "peak_memory_bytes");
        push_opt_u64(&mut out, self.peak_memory_bytes);
        field(&mut out, "average_suspended_memory_bytes");
        push_opt_u64(&mut out, self.average_suspended_memory_bytes);

        out.push_str(",\"crashes\":[");
        for (index, crash) in self.crashes.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push('{');
            out.push_str("\"exception_type\":");
            push_opt_u64(&mut out, crash.exception_type);
            out.push_str(",\"exception_code\":");
            push_opt_u64(&mut out, crash.exception_code);
            out.push_str(",\"signal\":");
            push_opt_u64(&mut out, crash.signal);
            out.push_str(",\"termination_reason\":");
            push_opt_str(&mut out, crash.termination_reason.as_deref());
            out.push_str(",\"top_frame\":");
            push_opt_str(&mut out, crash.top_frame.as_deref());
            out.push_str(",\"frame_count\":");
            let _ = write!(out, "{}", crash.frame_count);
            out.push_str(",\"frames_truncated\":");
            out.push_str(if crash.frames_truncated {
                "true"
            } else {
                "false"
            });
            out.push('}');
        }
        out.push(']');

        out.push_str(",\"hangs\":[");
        for (index, hang) in self.hangs.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push('{');
            out.push_str("\"duration_seconds\":");
            push_opt_f64(&mut out, hang.duration_seconds);
            out.push_str(",\"top_frame\":");
            push_opt_str(&mut out, hang.top_frame.as_deref());
            out.push_str(",\"frame_count\":");
            let _ = write!(out, "{}", hang.frame_count);
            out.push_str(",\"frames_truncated\":");
            out.push_str(if hang.frames_truncated {
                "true"
            } else {
                "false"
            });
            out.push('}');
        }
        out.push(']');

        field(&mut out, "cpu_exceptions");
        let _ = write!(out, "{}", self.cpu_exceptions);
        field(&mut out, "disk_write_exceptions");
        let _ = write!(out, "{}", self.disk_write_exceptions);
        field(&mut out, "truncated");
        out.push_str(if self.truncated { "true" } else { "false" });
        out.push('}');
        out
    }
}

/// Parse a payload and return its exported summary JSON.
pub fn ingest(payload_json: &str) -> Result<String, ParseError> {
    parse_summary(payload_json).map(|summary| summary.to_json())
}

/// Registration plan for a long-running process, taken from the SDK headers.
#[derive(Clone, Copy, Debug)]
pub struct SubscriberPlan {
    /// Manager singleton (`MXMetricManager.h`).
    pub manager: &'static str,
    /// Protocol a subscriber conforms to.
    pub protocol: &'static str,
    /// Registration selector.
    pub register: &'static str,
    /// Removal selector.
    pub unregister: &'static str,
    /// How payloads arrive.
    pub delivery: &'static str,
    /// Properties used to drain payloads received before registration.
    pub backfill: &'static [&'static str],
    /// Operational notes that follow from the headers.
    pub notes: &'static [&'static str],
}

/// How to register a MetricKit subscriber when the process lives long enough.
pub const SUBSCRIBER_PLAN: SubscriberPlan = SubscriberPlan {
    manager: "MXMetricManager.sharedManager",
    protocol: "MXMetricManagerSubscriber",
    register: "addSubscriber:",
    unregister: "removeSubscriber:",
    delivery: "didReceiveMetricPayloads: and didReceiveDiagnosticPayloads:, invoked on a background queue",
    backfill: &["pastPayloads", "pastDiagnosticPayloads"],
    notes: &[
        "Keep the subscriber object alive for the whole registration; delivery stops when no subscriber is registered.",
        "Expect payloads at most about once per day, aggregated over a 24 hour window, while the process is running.",
        "Parse each payload with parse_summary and persist the bounded summary rather than the raw payload.",
        "On macOS the diagnostic callbacks require macOS 12 or later; on iOS they require iOS 14 or later.",
    ],
};

/// Failure while reading a payload document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// The document exceeds [`MAX_PAYLOAD_BYTES`].
    TooLarge {
        /// Observed document length.
        len: usize,
    },
    /// The document is not well-formed JSON.
    Malformed {
        /// Byte offset where parsing stopped.
        offset: usize,
    },
    /// Nesting exceeds [`MAX_JSON_DEPTH`].
    DepthExceeded,
    /// The document exceeds [`MAX_JSON_NODES`] values.
    NodeBudgetExceeded,
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { len } => {
                write!(
                    formatter,
                    "payload is {len} bytes, limit is {MAX_PAYLOAD_BYTES}"
                )
            }
            Self::Malformed { offset } => write!(formatter, "malformed JSON at byte {offset}"),
            Self::DepthExceeded => write!(formatter, "JSON nesting exceeds {MAX_JSON_DEPTH}"),
            Self::NodeBudgetExceeded => {
                write!(formatter, "JSON value count exceeds {MAX_JSON_NODES}")
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// Parse a MetricKit payload's JSON representation into a bounded summary.
pub fn parse_summary(payload_json: &str) -> Result<Summary, ParseError> {
    if payload_json.len() > MAX_PAYLOAD_BYTES {
        return Err(ParseError::TooLarge {
            len: payload_json.len(),
        });
    }
    let root = Parser::new(payload_json.as_bytes()).parse()?;
    Ok(summarize(&root))
}

#[derive(Clone, Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Object(entries) => entries
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(value) => Some(*value),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        let value = self.as_f64()?;
        if value.is_finite() && value >= 0.0 && value <= u64::MAX as f64 {
            Some(value as u64)
        } else {
            None
        }
    }

    fn as_array(&self) -> Option<&[Json]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    nodes: usize,
}

impl<'a> Parser<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            nodes: 0,
        }
    }

    fn parse(mut self) -> Result<Json, ParseError> {
        self.skip_ws();
        let value = self.value(0)?;
        self.skip_ws();
        if self.pos == self.bytes.len() {
            Ok(value)
        } else {
            Err(self.error())
        }
    }

    fn error(&self) -> ParseError {
        ParseError::Malformed { offset: self.pos }
    }

    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn bump_node(&mut self) -> Result<(), ParseError> {
        self.nodes += 1;
        if self.nodes > MAX_JSON_NODES {
            Err(ParseError::NodeBudgetExceeded)
        } else {
            Ok(())
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, ParseError> {
        if depth > MAX_JSON_DEPTH {
            return Err(ParseError::DepthExceeded);
        }
        self.bump_node()?;
        match self.bytes.get(self.pos).copied() {
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => Ok(Json::String(self.string()?)),
            Some(b't') => {
                self.literal(b"true")?;
                Ok(Json::Bool(true))
            }
            Some(b'f') => {
                self.literal(b"false")?;
                Ok(Json::Bool(false))
            }
            Some(b'n') => {
                self.literal(b"null")?;
                Ok(Json::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(self.error()),
        }
    }

    fn literal(&mut self, literal: &[u8]) -> Result<(), ParseError> {
        if self.bytes[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err(self.error())
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, ParseError> {
        self.pos += 1;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(Json::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b'"') {
                return Err(self.error());
            }
            let key = self.string()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err(self.error());
            }
            self.pos += 1;
            self.skip_ws();
            let value = self.value(depth + 1)?;
            entries.push((key, value));
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Object(entries));
                }
                _ => return Err(self.error()),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, ParseError> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Ok(Json::Array(items));
        }
        loop {
            self.skip_ws();
            let value = self.value(depth + 1)?;
            items.push(value);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err(self.error()),
            }
        }
    }

    fn number(&mut self) -> Result<Json, ParseError> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if start == self.pos {
            return Err(self.error());
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| self.error())?;
        let value: f64 = text.parse().map_err(|_| self.error())?;
        if !value.is_finite() {
            return Err(self.error());
        }
        Ok(Json::Number(value))
    }

    fn string(&mut self) -> Result<String, ParseError> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            let byte = *self.bytes.get(self.pos).ok_or_else(|| self.error())?;
            match byte {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let escape = *self.bytes.get(self.pos).ok_or_else(|| self.error())?;
                    self.pos += 1;
                    let character = match escape {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => self.unicode_escape()?,
                        _ => return Err(self.error()),
                    };
                    push_bounded(&mut out, character);
                }
                0x00..=0x1f => return Err(self.error()),
                _ => {
                    let len = utf8_len(byte);
                    let end = self.pos + len;
                    let slice = self.bytes.get(self.pos..end).ok_or_else(|| self.error())?;
                    let text = std::str::from_utf8(slice).map_err(|_| self.error())?;
                    let character = text.chars().next().ok_or_else(|| self.error())?;
                    push_bounded(&mut out, character);
                    self.pos = end;
                }
            }
        }
    }

    fn unicode_escape(&mut self) -> Result<char, ParseError> {
        let high = self.hex4()?;
        let code = if (0xd800..0xdc00).contains(&high) {
            if self.bytes.get(self.pos) == Some(&b'\\')
                && self.bytes.get(self.pos + 1) == Some(&b'u')
            {
                self.pos += 2;
                let low = self.hex4()?;
                if (0xdc00..0xe000).contains(&low) {
                    0x1_0000 + ((high - 0xd800) << 10) + (low - 0xdc00)
                } else {
                    0xfffd
                }
            } else {
                0xfffd
            }
        } else if (0xdc00..0xe000).contains(&high) {
            0xfffd
        } else {
            high
        };
        Ok(char::from_u32(code).unwrap_or('\u{fffd}'))
    }

    fn hex4(&mut self) -> Result<u32, ParseError> {
        let mut value = 0u32;
        for _ in 0..4 {
            let byte = *self.bytes.get(self.pos).ok_or_else(|| self.error())?;
            let digit = char::from(byte).to_digit(16).ok_or_else(|| self.error())?;
            value = (value << 4) | digit;
            self.pos += 1;
        }
        Ok(value)
    }
}

fn utf8_len(byte: u8) -> usize {
    match byte {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

fn push_bounded(out: &mut String, character: char) {
    if out.len() + character.len_utf8() <= MAX_STRING_BYTES {
        out.push(character);
    }
}

fn summarize(root: &Json) -> Summary {
    let mut summary = Summary::default();

    let has_metrics = root.get("cpuMetrics").is_some()
        || root.get("gpuMetrics").is_some()
        || root.get("memoryMetrics").is_some();
    let has_diagnostics = [
        "crashDiagnostics",
        "hangDiagnostics",
        "cpuExceptionDiagnostics",
        "diskWriteExceptionDiagnostics",
    ]
    .iter()
    .any(|key| root.get(key).is_some());
    summary.kind = match (has_metrics, has_diagnostics) {
        (true, true) => PayloadKind::Mixed,
        (true, false) => PayloadKind::Metric,
        (false, true) => PayloadKind::Diagnostic,
        (false, false) => PayloadKind::Unknown,
    };

    summary.window_begin = find(root, "timeStampBegin", 0)
        .and_then(Json::as_str)
        .map(str::to_owned);
    summary.window_end = find(root, "timeStampEnd", 0)
        .and_then(Json::as_str)
        .map(str::to_owned);
    summary.app_version = root
        .get("latestApplicationVersion")
        .and_then(Json::as_str)
        .map(str::to_owned);

    summary.cpu_seconds = measurement(find(root, "cumulativeCPUTime", 0), UnitFamily::Duration);
    summary.gpu_seconds = measurement(find(root, "cumulativeGPUTime", 0), UnitFamily::Duration);
    summary.peak_memory_bytes =
        measurement(find(root, "peakMemoryUsage", 0), UnitFamily::Information).and_then(bytes);
    summary.average_suspended_memory_bytes = average_measurement(
        find(root, "averageSuspendedMemory", 0),
        UnitFamily::Information,
    )
    .and_then(bytes);

    if let Some(items) = root.get("crashDiagnostics").and_then(Json::as_array) {
        summary.truncated |= items.len() > MAX_DIAGNOSTICS;
        for item in items.iter().take(MAX_DIAGNOSTICS) {
            summary.crashes.push(crash(item));
        }
    }
    if let Some(items) = root.get("hangDiagnostics").and_then(Json::as_array) {
        summary.truncated |= items.len() > MAX_DIAGNOSTICS;
        for item in items.iter().take(MAX_DIAGNOSTICS) {
            summary.hangs.push(hang(item));
        }
    }
    if let Some(items) = root.get("cpuExceptionDiagnostics").and_then(Json::as_array) {
        summary.cpu_exceptions = items.len();
    }
    if let Some(items) = root
        .get("diskWriteExceptionDiagnostics")
        .and_then(Json::as_array)
    {
        summary.disk_write_exceptions = items.len();
    }

    summary
}

fn crash(node: &Json) -> Crash {
    let (top_frame, frame_count, frames_truncated) = match node.get("callStackTree") {
        Some(tree) => {
            let walk = FrameWalk::walk(tree);
            (
                walk.frames.first().map(Frame::render),
                walk.total,
                walk.truncated(),
            )
        }
        None => (None, 0, false),
    };
    Crash {
        exception_type: find(node, "exceptionType", 0).and_then(Json::as_u64),
        exception_code: find(node, "exceptionCode", 0).and_then(Json::as_u64),
        signal: find(node, "signal", 0).and_then(Json::as_u64),
        termination_reason: find(node, "terminationReason", 0)
            .and_then(Json::as_str)
            .map(str::to_owned),
        top_frame,
        frame_count,
        frames_truncated,
    }
}

fn hang(node: &Json) -> Hang {
    let (top_frame, frame_count, frames_truncated) = match node.get("callStackTree") {
        Some(tree) => {
            let walk = FrameWalk::walk(tree);
            (
                walk.frames.first().map(Frame::render),
                walk.total,
                walk.truncated(),
            )
        }
        None => (None, 0, false),
    };
    Hang {
        duration_seconds: measurement(find(node, "hangDuration", 0), UnitFamily::Duration),
        top_frame,
        frame_count,
        frames_truncated,
    }
}

/// Depth-first lookup of the first object entry named `key`.
fn find<'a>(node: &'a Json, key: &str, depth: usize) -> Option<&'a Json> {
    if depth > MAX_LOOKUP_DEPTH {
        return None;
    }
    match node {
        Json::Object(entries) => {
            if let Some((_, value)) = entries.iter().find(|(name, _)| name == key) {
                return Some(value);
            }
            entries
                .iter()
                .find_map(|(_, value)| find(value, key, depth + 1))
        }
        Json::Array(items) => items.iter().find_map(|item| find(item, key, depth + 1)),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum UnitFamily {
    Duration,
    Information,
}

fn measurement(node: Option<&Json>, family: UnitFamily) -> Option<f64> {
    let node = node?;
    let (value, unit) = match node {
        Json::Number(value) => (*value, ""),
        _ => (
            node.get("value")?.as_f64()?,
            node.get("unit").and_then(Json::as_str).unwrap_or(""),
        ),
    };
    let unit = unit.to_ascii_lowercase();
    let scale = match family {
        UnitFamily::Duration => duration_scale(&unit),
        UnitFamily::Information => information_scale(&unit),
    }?;
    let scaled = value * scale;
    if scaled.is_finite() {
        Some(scaled)
    } else {
        None
    }
}

fn average_measurement(node: Option<&Json>, family: UnitFamily) -> Option<f64> {
    let node = node?;
    let measurement_node = node.get("averageMeasurement").unwrap_or(node);
    measurement(Some(measurement_node), family)
}

fn duration_scale(unit: &str) -> Option<f64> {
    match unit {
        "" | "s" | "sec" | "secs" | "second" | "seconds" => Some(1.0),
        "ms" | "msec" | "millisecond" | "milliseconds" => Some(1e-3),
        "us" | "µs" | "microsecond" | "microseconds" => Some(1e-6),
        "ns" | "nanosecond" | "nanoseconds" => Some(1e-9),
        "min" | "minute" | "minutes" => Some(60.0),
        "h" | "hr" | "hour" | "hours" => Some(3600.0),
        _ => None,
    }
}

fn information_scale(unit: &str) -> Option<f64> {
    match unit {
        "" | "b" | "byte" | "bytes" => Some(1.0),
        "kb" => Some(1_000.0),
        "mb" => Some(1_000_000.0),
        "gb" => Some(1_000_000_000.0),
        "kib" => Some(1024.0),
        "mib" => Some(1_048_576.0),
        "gib" => Some(1_073_741_824.0),
        _ => None,
    }
}

fn bytes(value: f64) -> Option<u64> {
    if value.is_finite() && value >= 0.0 && value <= u64::MAX as f64 {
        Some(value.round() as u64)
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Frame {
    binary: String,
    offset: Option<u64>,
}

impl Frame {
    fn render(&self) -> String {
        match self.offset {
            Some(offset) => format!("{}+0x{offset:x}", self.binary),
            None => self.binary.clone(),
        }
    }
}

#[derive(Default)]
struct FrameWalk {
    frames: Vec<Frame>,
    total: usize,
    visited: usize,
    stopped: bool,
}

impl FrameWalk {
    fn walk(node: &Json) -> Self {
        let mut walk = Self::default();
        walk.visit(node);
        walk
    }

    fn truncated(&self) -> bool {
        self.total > self.frames.len() || self.stopped
    }

    fn visit(&mut self, node: &Json) {
        if self.visited >= MAX_FRAME_SCAN {
            self.stopped = true;
            return;
        }
        self.visited += 1;
        match node {
            Json::Object(entries) => {
                if let Some(binary) = entries
                    .iter()
                    .find(|(name, _)| name == "binaryName")
                    .and_then(|(_, value)| value.as_str())
                {
                    self.total += 1;
                    if self.frames.len() < MAX_FRAMES {
                        let offset = entries
                            .iter()
                            .find(|(name, _)| name == "offsetInBinary")
                            .and_then(|(_, value)| value.as_u64());
                        self.frames.push(Frame {
                            binary: binary.to_owned(),
                            offset,
                        });
                    }
                }
                for (_, value) in entries {
                    self.visit(value);
                }
            }
            Json::Array(items) => {
                for item in items {
                    self.visit(item);
                }
            }
            _ => {}
        }
    }
}

fn field(out: &mut String, key: &str) {
    out.push(',');
    push_json_str(out, key);
    out.push(':');
}

fn push_opt_str(out: &mut String, value: Option<&str>) {
    match value {
        Some(value) => push_json_str(out, value),
        None => out.push_str("null"),
    }
}

fn push_opt_f64(out: &mut String, value: Option<f64>) {
    match value {
        Some(value) => {
            let _ = write!(out, "{value}");
        }
        None => out.push_str("null"),
    }
}

fn push_opt_u64(out: &mut String, value: Option<u64>) {
    match value {
        Some(value) => {
            let _ = write!(out, "{value}");
        }
        None => out.push_str("null"),
    }
}

fn push_json_str(out: &mut String, value: &str) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if (character as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", character as u32);
            }
            character => out.push(character),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic payloads: they use the SDK property names but are not captured
    // from a real device, so this exercises the tolerant parser and bounds only.
    #[test]
    fn parses_synthetic_metric_and_diagnostic_payloads() {
        let metric = r#"{
            "latestApplicationVersion": "1.2.3",
            "timeStampBegin": "2026-12-01T00:00:00Z",
            "timeStampEnd": "2026-12-02T00:00:00Z",
            "cpuMetrics": {"cumulativeCPUTime": {"unit": "sec", "value": 12.5}},
            "gpuMetrics": {"cumulativeGPUTime": {"unit": "ms", "value": 250}},
            "memoryMetrics": {
                "peakMemoryUsage": {"unit": "bytes", "value": 1048576},
                "averageSuspendedMemory": {
                    "averageMeasurement": {"unit": "KiB", "value": 512},
                    "sampleCount": 4
                }
            }
        }"#;
        let summary = parse_summary(metric).expect("metric payload parses");
        assert_eq!(summary.kind, PayloadKind::Metric);
        assert_eq!(summary.app_version.as_deref(), Some("1.2.3"));
        assert_eq!(summary.cpu_seconds, Some(12.5));
        assert_eq!(summary.gpu_seconds, Some(0.25));
        assert_eq!(summary.peak_memory_bytes, Some(1_048_576));
        assert_eq!(summary.average_suspended_memory_bytes, Some(524_288));

        let diagnostic = r#"{
            "timeStampBegin": "2026-12-01T00:00:00Z",
            "timeStampEnd": "2026-12-02T00:00:00Z",
            "crashDiagnostics": [{
                "diagnosticMetaData": {
                    "exceptionType": 1,
                    "exceptionCode": 2,
                    "signal": 11,
                    "terminationReason": "Namespace SIGNAL, Code 11"
                },
                "callStackTree": {
                    "callStackPerThread": true,
                    "callStacks": [{
                        "threadAttributed": true,
                        "callStackRootFrames": [{
                            "binaryName": "Xenora",
                            "offsetInBinary": 4096,
                            "subFrames": [{
                                "binaryName": "libsystem_kernel.dylib",
                                "offsetInBinary": 16
                            }]
                        }]
                    }]
                }
            }],
            "hangDiagnostics": [{
                "hangDuration": {"unit": "sec", "value": 3.5},
                "callStackTree": {
                    "callStacks": [{
                        "callStackRootFrames": [{
                            "binaryName": "Xenora",
                            "offsetInBinary": 8192
                        }]
                    }]
                }
            }],
            "cpuExceptionDiagnostics": [{"totalCPUTime": {"unit": "sec", "value": 9}}],
            "diskWriteExceptionDiagnostics": []
        }"#;
        let summary = parse_summary(diagnostic).expect("diagnostic payload parses");
        assert_eq!(summary.kind, PayloadKind::Diagnostic);
        assert_eq!(summary.crashes.len(), 1);
        let crash = &summary.crashes[0];
        assert_eq!(crash.exception_type, Some(1));
        assert_eq!(crash.exception_code, Some(2));
        assert_eq!(crash.signal, Some(11));
        assert_eq!(crash.top_frame.as_deref(), Some("Xenora+0x1000"));
        assert_eq!(crash.frame_count, 2);
        assert!(!crash.frames_truncated);
        assert_eq!(summary.hangs.len(), 1);
        assert_eq!(summary.hangs[0].duration_seconds, Some(3.5));
        assert_eq!(summary.hangs[0].top_frame.as_deref(), Some("Xenora+0x2000"));
        assert_eq!(summary.cpu_exceptions, 1);
        assert_eq!(summary.disk_write_exceptions, 0);

        let exported = summary.to_json();
        assert!(exported.starts_with("{\"schema\":1,\"kind\":\"diagnostic\""));
        assert!(exported.contains("\"top_frame\":\"Xenora+0x1000\""));
        assert!(exported.contains("\"duration_seconds\":3.5"));

        assert_eq!(
            parse_summary("{}").expect("empty object parses").kind,
            PayloadKind::Unknown
        );
        assert!(matches!(
            parse_summary("{\"cpuMetrics\":"),
            Err(ParseError::Malformed { .. })
        ));
        let deep = format!(
            "{}{}",
            "[".repeat(MAX_JSON_DEPTH + 2),
            "]".repeat(MAX_JSON_DEPTH + 2)
        );
        assert_eq!(parse_summary(&deep), Err(ParseError::DepthExceeded));
    }
}
