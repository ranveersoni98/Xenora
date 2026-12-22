// SPDX-License-Identifier: GPL-3.0-or-later

//! Diagnostic log retrieval from Apple's unified logging store.
//!
//! This module owns the CPU-testable half of an OSLogStore integration: a
//! query builder (time range, process scope, subsystem/category/message
//! predicates), a bounded record model, and JSON export. The Objective-C
//! retrieval path is *not* compiled into this build, so
//! [`query_local_store`] reports a clean error instead of pretending to read
//! the system log.
//!
//! # Live-store plan
//!
//! The references below are to the macOS SDK headers under
//! `OSLog.framework/Versions/A/Headers` and to Xenora's own diagnostics.
//!
//! 1. Load `OSLog.framework` and resolve the `OSLogStore` class. Create a
//!    store with `+localStoreAndReturnError:` (`Store.h:71`) or, to restrict
//!    the store itself, `+storeWithScope:error:` (`Store.h:88`) with
//!    `OSLogStoreSystem` / `OSLogStoreCurrentProcessIdentifier`
//!    (`Store.h:27`-`28`). Both factories return `nil` and populate
//!    `NSError **` on failure, so the error must be surfaced, not swallowed.
//! 2. Convert [`TimeRange`] into `OSLogPosition` values with
//!    `-positionWithDate:` (`Store.h:177`) or
//!    `-positionWithTimeIntervalSinceEnd:` (`Store.h:191`). The latter is
//!    convenient for "last N seconds" queries; `Store.h:196` notes that
//!    negative intervals are invalid.
//! 3. Enumerate with
//!    `-entriesEnumeratorWithOptions:position:predicate:error:`
//!    (`Store.h:141`). Pass a `nil` predicate and filter in Rust with
//!    [`LogQuery::matches`] so the selection logic stays unit-testable; use
//!    `OSLogEnumeratorReverse` (`Enumerator.h:27`) for newest-first output.
//!    `-entriesEnumeratorAndReturnError:` (`Store.h:159`) is the default
//!    forward variant.
//! 4. For every entry, read `composedMessage` (`Entry.h:87`), `date`
//!    (`Entry.h:96`), `processIdentifier` (`Entry.h:146`),
//!    `threadIdentifier` (`Entry.h:164`), and - for entries that conform to
//!    `OSLogEntryWithPayload` - `category` (`Entry.h:186`) and `subsystem`
//!    (`Entry.h:213`). Check `respondsToSelector:` before sending the
//!    process/payload selectors because `OSLogEntry` has several subclasses.
//! 5. Feed the records through [`LogExport::collect`] for bounding and then
//!    [`LogExport::to_json`] for export. Xenora's diagnostics that such a
//!    query would select are `Report::json`
//!    (`crates/cli/src/runner_diagnostics.rs:429`) and the watchdog
//!    heartbeat (`crates/loader/src/title_watchdog.rs:121`).

use std::fmt::Write as _;

/// Version of the JSON document produced by [`LogExport::to_json`].
pub const SCHEMA_VERSION: u8 = 1;
/// Default cap on exported records.
pub const DEFAULT_MAX_RECORDS: usize = 4096;
/// Default cap, in bytes, on each exported string field.
pub const DEFAULT_MAX_FIELD_BYTES: usize = 1024;

/// A half-open time window in milliseconds since the Unix epoch.
///
/// The start is inclusive and the end is exclusive, matching the ordering of
/// log entries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimeRange {
    start_unix_ms: Option<i64>,
    end_unix_ms: Option<i64>,
}

impl TimeRange {
    /// No lower or upper bound.
    pub const UNBOUNDED: Self = Self {
        start_unix_ms: None,
        end_unix_ms: None,
    };

    /// A range that starts at `unix_ms` and has no upper bound.
    #[must_use]
    pub fn starting_at(unix_ms: i64) -> Self {
        Self {
            start_unix_ms: Some(unix_ms),
            end_unix_ms: None,
        }
    }

    /// A range with no lower bound that ends before `unix_ms`.
    #[must_use]
    pub fn ending_before(unix_ms: i64) -> Self {
        Self {
            start_unix_ms: None,
            end_unix_ms: Some(unix_ms),
        }
    }

    /// A range covering `[start_unix_ms, end_unix_ms)`.
    #[must_use]
    pub fn between(start_unix_ms: i64, end_unix_ms: i64) -> Self {
        Self {
            start_unix_ms: Some(start_unix_ms),
            end_unix_ms: Some(end_unix_ms),
        }
    }

    /// The inclusive lower bound, if any.
    #[must_use]
    pub fn start(self) -> Option<i64> {
        self.start_unix_ms
    }

    /// The exclusive upper bound, if any.
    #[must_use]
    pub fn end(self) -> Option<i64> {
        self.end_unix_ms
    }

    /// The same range with a different lower bound.
    #[must_use]
    pub fn with_start(self, unix_ms: i64) -> Self {
        Self {
            start_unix_ms: Some(unix_ms),
            ..self
        }
    }

    /// The same range with a different upper bound.
    #[must_use]
    pub fn with_end(self, unix_ms: i64) -> Self {
        Self {
            end_unix_ms: Some(unix_ms),
            ..self
        }
    }

    /// Whether `unix_ms` falls in `[start, end)`.
    #[must_use]
    pub fn contains(self, unix_ms: i64) -> bool {
        self.start_unix_ms.is_none_or(|start| unix_ms >= start)
            && self.end_unix_ms.is_none_or(|end| unix_ms < end)
    }

    /// Whether the bounds are ordered (`start <= end`).
    #[must_use]
    pub fn is_valid(self) -> bool {
        match (self.start_unix_ms, self.end_unix_ms) {
            (Some(start), Some(end)) => start <= end,
            _ => true,
        }
    }
}

/// Which processes a query accepts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ProcessScope {
    /// Every process in the store.
    #[default]
    System,
    /// Only the process that is running the query.
    CurrentProcess,
    /// Only the process with this pid.
    ProcessId(i32),
    /// Only the process with this exact name.
    ProcessName(String),
}

impl ProcessScope {
    fn matches(&self, record: &LogRecord) -> bool {
        match self {
            Self::System => true,
            Self::CurrentProcess => {
                u32::try_from(record.process_id).is_ok_and(|pid| pid == std::process::id())
            }
            Self::ProcessId(pid) => record.process_id == *pid,
            Self::ProcessName(name) => record.process == *name,
        }
    }
}

/// One field predicate applied to every candidate record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldPredicate {
    /// Exact match on the `os_log` subsystem.
    Subsystem(String),
    /// Exact match on the `os_log` category.
    Category(String),
    /// Substring match on the composed message.
    MessageContains(String),
}

impl FieldPredicate {
    fn matches(&self, record: &LogRecord) -> bool {
        match self {
            Self::Subsystem(value) => record.subsystem == *value,
            Self::Category(value) => record.category == *value,
            Self::MessageContains(value) => record.message.contains(value.as_str()),
        }
    }
}

/// Why a query cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryError {
    /// The time range ends before it starts.
    InvertedTimeRange,
}

impl QueryError {
    /// A short human-readable description.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvertedTimeRange => "the time range ends before it starts",
        }
    }
}

/// A bounded, filterable request for unified-log records.
///
/// Build one with the chained setters; the default query accepts every record
/// in the system scope.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogQuery {
    range: TimeRange,
    scope: ProcessScope,
    predicates: Vec<FieldPredicate>,
}

impl LogQuery {
    /// An unbounded system-scope query.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the time range.
    #[must_use]
    pub fn time_range(mut self, range: TimeRange) -> Self {
        self.range = range;
        self
    }

    /// Set the inclusive lower time bound, keeping any upper bound.
    #[must_use]
    pub fn since_unix_ms(mut self, unix_ms: i64) -> Self {
        self.range = self.range.with_start(unix_ms);
        self
    }

    /// Set the exclusive upper time bound, keeping any lower bound.
    #[must_use]
    pub fn until_unix_ms(mut self, unix_ms: i64) -> Self {
        self.range = self.range.with_end(unix_ms);
        self
    }

    /// Replace the process scope.
    #[must_use]
    pub fn scope(mut self, scope: ProcessScope) -> Self {
        self.scope = scope;
        self
    }

    /// Require an exact subsystem.
    #[must_use]
    pub fn subsystem(self, subsystem: impl Into<String>) -> Self {
        self.predicate(FieldPredicate::Subsystem(subsystem.into()))
    }

    /// Require an exact category.
    #[must_use]
    pub fn category(self, category: impl Into<String>) -> Self {
        self.predicate(FieldPredicate::Category(category.into()))
    }

    /// Require a substring in the composed message.
    #[must_use]
    pub fn message_contains(self, needle: impl Into<String>) -> Self {
        self.predicate(FieldPredicate::MessageContains(needle.into()))
    }

    fn predicate(mut self, predicate: FieldPredicate) -> Self {
        self.predicates.push(predicate);
        self
    }

    /// The current time range.
    #[must_use]
    pub fn range(&self) -> TimeRange {
        self.range
    }

    /// The current process scope.
    #[must_use]
    pub fn process_scope(&self) -> &ProcessScope {
        &self.scope
    }

    /// The current field predicates.
    #[must_use]
    pub fn predicates(&self) -> &[FieldPredicate] {
        &self.predicates
    }

    /// Reject a query whose time range is inverted.
    pub fn validate(&self) -> Result<(), QueryError> {
        if self.range.is_valid() {
            Ok(())
        } else {
            Err(QueryError::InvertedTimeRange)
        }
    }

    /// Whether `record` satisfies the time range, process scope, and every
    /// field predicate.
    #[must_use]
    pub fn matches(&self, record: &LogRecord) -> bool {
        self.range.contains(record.timestamp_unix_ms)
            && self.scope.matches(record)
            && self
                .predicates
                .iter()
                .all(|predicate| predicate.matches(record))
    }
}

/// One unified-log entry, already reduced to host-owned strings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogRecord {
    /// Entry timestamp in milliseconds since the Unix epoch.
    pub timestamp_unix_ms: i64,
    /// Name of the process that emitted the entry.
    pub process: String,
    /// Process identifier.
    pub process_id: i32,
    /// Name of the binary image that emitted the entry.
    pub sender: String,
    /// Thread identifier.
    pub thread_id: u64,
    /// `os_log` subsystem.
    pub subsystem: String,
    /// `os_log` category.
    pub category: String,
    /// Fully composed message.
    pub message: String,
    /// Whether [`Self::message`] was shortened by [`RecordLimits`].
    pub message_truncated: bool,
}

impl LogRecord {
    fn bounded(mut self, max_field_bytes: usize) -> Self {
        truncate_field(&mut self.process, max_field_bytes);
        truncate_field(&mut self.sender, max_field_bytes);
        truncate_field(&mut self.subsystem, max_field_bytes);
        truncate_field(&mut self.category, max_field_bytes);
        self.message_truncated |= truncate_field(&mut self.message, max_field_bytes);
        self
    }

    fn write_json(&self, out: &mut String) {
        out.push_str("{\"timestamp_unix_ms\":");
        let _ = write!(out, "{}", self.timestamp_unix_ms);
        out.push_str(",\"process\":");
        json_string(out, &self.process);
        let _ = write!(out, ",\"process_id\":{}", self.process_id);
        out.push_str(",\"sender\":");
        json_string(out, &self.sender);
        let _ = write!(out, ",\"thread_id\":{}", self.thread_id);
        out.push_str(",\"subsystem\":");
        json_string(out, &self.subsystem);
        out.push_str(",\"category\":");
        json_string(out, &self.category);
        out.push_str(",\"message\":");
        json_string(out, &self.message);
        let _ = write!(out, ",\"message_truncated\":{}}}", self.message_truncated);
    }
}

/// Caps applied while collecting records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordLimits {
    /// Maximum number of records kept.
    pub max_records: usize,
    /// Maximum bytes kept from each string field.
    pub max_field_bytes: usize,
}

impl RecordLimits {
    /// Explicit limits.
    #[must_use]
    pub const fn new(max_records: usize, max_field_bytes: usize) -> Self {
        Self {
            max_records,
            max_field_bytes,
        }
    }
}

impl Default for RecordLimits {
    fn default() -> Self {
        Self {
            max_records: DEFAULT_MAX_RECORDS,
            max_field_bytes: DEFAULT_MAX_FIELD_BYTES,
        }
    }
}

/// A bounded set of matching records plus a count of matches that did not fit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogExport {
    /// Kept records, in input order.
    pub records: Vec<LogRecord>,
    /// Matching records dropped because [`RecordLimits::max_records`] was hit.
    pub dropped: u64,
}

impl LogExport {
    /// Filter and bound `records`.
    ///
    /// A matching record is kept until the record cap is reached; later
    /// matches increment [`Self::dropped`] instead of growing the export.
    pub fn collect(
        query: &LogQuery,
        limits: RecordLimits,
        records: impl IntoIterator<Item = LogRecord>,
    ) -> Result<Self, QueryError> {
        query.validate()?;
        let mut export = Self::default();
        for record in records {
            if !query.matches(&record) {
                continue;
            }
            if export.records.len() >= limits.max_records {
                export.dropped = export.dropped.saturating_add(1);
                continue;
            }
            export.records.push(record.bounded(limits.max_field_bytes));
        }
        Ok(export)
    }

    /// Format the export as a single-line JSON document.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut json = String::new();
        let _ = write!(
            json,
            "{{\"schema_version\":{SCHEMA_VERSION},\"dropped\":{},\"records\":[",
            self.dropped
        );
        for (index, record) in self.records.iter().enumerate() {
            if index != 0 {
                json.push(',');
            }
            record.write_json(&mut json);
        }
        json.push_str("]}");
        json
    }
}

/// Shorten `value` to at most `max_bytes` without splitting a UTF-8 character.
///
/// Returns whether anything was removed.
fn truncate_field(value: &mut String, max_bytes: usize) -> bool {
    if value.len() <= max_bytes {
        return false;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    true
}

/// Append `value` as a JSON string literal.
fn json_string(out: &mut String, value: &str) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", control as u32);
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

/// Whether the OSLog framework is usable in this process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsLogStoreAvailability {
    /// `OSLogStore` was resolved from the loaded framework.
    Available,
    /// This build does not target native Apple Silicon macOS.
    UnsupportedPlatform,
    /// The OSLog framework or its `OSLogStore` class could not be loaded.
    FrameworkMissing,
}

impl OsLogStoreAvailability {
    /// A short human-readable description.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available => "OSLogStore is available",
            Self::UnsupportedPlatform => "OSLogStore requires a native Apple Silicon macOS build",
            Self::FrameworkMissing => "the OSLog framework could not be loaded",
        }
    }
}

/// Why a live query returned no records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsLogStoreError {
    /// The platform cannot provide an OSLogStore.
    Unavailable(OsLogStoreAvailability),
    /// The query itself is invalid.
    Query(QueryError),
    /// OSLogStore is present but this build has no retrieval backend.
    BackendNotWired,
}

impl std::fmt::Display for OsLogStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(availability) => {
                write!(formatter, "OSLogStore is unavailable: {}", availability.as_str())
            }
            Self::Query(error) => write!(formatter, "invalid log query: {}", error.as_str()),
            Self::BackendNotWired => formatter.write_str(
                "OSLogStore retrieval is not compiled into this build; see the os_log_store module plan",
            ),
        }
    }
}

impl std::error::Error for OsLogStoreError {}

/// Report whether the live OSLogStore backend can be used.
#[must_use]
pub fn os_log_store_availability() -> OsLogStoreAvailability {
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        if os_log_framework_loaded() {
            OsLogStoreAvailability::Available
        } else {
            OsLogStoreAvailability::FrameworkMissing
        }
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    {
        OsLogStoreAvailability::UnsupportedPlatform
    }
}

/// Retrieve records from the local unified log store.
///
/// The Objective-C retrieval path is not compiled into this build (see the
/// module documentation), so a valid query on a platform with OSLogStore
/// returns [`OsLogStoreError::BackendNotWired`]. When the framework is absent
/// the error is [`OsLogStoreError::Unavailable`].
pub fn query_local_store(query: &LogQuery) -> Result<Vec<LogRecord>, OsLogStoreError> {
    query.validate().map_err(OsLogStoreError::Query)?;
    match os_log_store_availability() {
        OsLogStoreAvailability::Available => Err(OsLogStoreError::BackendNotWired),
        unavailable => Err(OsLogStoreError::Unavailable(unavailable)),
    }
}

/// Load `OSLog.framework` once and report whether `OSLogStore` resolves.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn os_log_framework_loaded() -> bool {
    use std::ffi::{c_char, c_int, c_void};
    use std::sync::OnceLock;

    const RTLD_LAZY: c_int = 0x1;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn objc_getClass(name: *const c_char) -> *mut c_void;
    }

    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| {
        // OSLog.framework ships with macOS; the path is stable. The handle is
        // intentionally never closed: unloading an Objective-C framework after
        // its classes have been resolved would leave dangling class objects.
        // SAFETY: the path is a static NUL-terminated string and `dlopen` is
        // safe to call concurrently.
        let handle = unsafe {
            dlopen(
                c"/System/Library/Frameworks/OSLog.framework/OSLog".as_ptr(),
                RTLD_LAZY,
            )
        };
        if handle.is_null() {
            return false;
        }
        // SAFETY: the framework is loaded above, and the name is a static
        // NUL-terminated string. The returned class is owned by the runtime.
        let class = unsafe { objc_getClass(c"OSLogStore".as_ptr()) };
        !class.is_null()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        timestamp_unix_ms: i64,
        process_id: i32,
        subsystem: &str,
        category: &str,
        message: &str,
    ) -> LogRecord {
        LogRecord {
            timestamp_unix_ms,
            process: "xenora".to_owned(),
            process_id,
            sender: "xenora".to_owned(),
            thread_id: 7,
            subsystem: subsystem.to_owned(),
            category: category.to_owned(),
            message: message.to_owned(),
            message_truncated: false,
        }
    }

    #[test]
    fn query_bounds_records_and_json_export_are_exact() {
        let query = LogQuery::new()
            .time_range(TimeRange::between(1_000, 2_000))
            .scope(ProcessScope::ProcessId(42))
            .subsystem("dev.xenora.runtime")
            .category("graphics")
            .message_contains("draw");
        assert_eq!(query.range(), TimeRange::between(1_000, 2_000));
        assert_eq!(query.process_scope(), &ProcessScope::ProcessId(42));
        assert_eq!(query.predicates().len(), 3);

        let records = vec![
            record(999, 42, "dev.xenora.runtime", "graphics", "draw before"),
            record(1_000, 42, "dev.xenora.runtime", "graphics", "draw at start"),
            record(1_500, 7, "dev.xenora.runtime", "graphics", "draw wrong pid"),
            record(1_500, 42, "other", "graphics", "draw wrong subsystem"),
            record(
                1_500,
                42,
                "dev.xenora.runtime",
                "audio",
                "draw wrong category",
            ),
            record(1_500, 42, "dev.xenora.runtime", "graphics", "present"),
            record(
                1_250,
                42,
                "dev.xenora.runtime",
                "graphics",
                &format!("draw {}", "😀".repeat(300)),
            ),
            record(
                1_750,
                42,
                "dev.xenora.runtime",
                "graphics",
                "draw over limit",
            ),
            record(2_000, 42, "dev.xenora.runtime", "graphics", "draw at end"),
        ];

        let export = LogExport::collect(&query, RecordLimits::new(2, 32), records).unwrap();
        assert_eq!(export.records.len(), 2);
        assert_eq!(export.dropped, 1);
        assert_eq!(export.records[0].message, "draw at start");
        assert!(export.records[1].message_truncated);
        assert_eq!(
            export.records[1].message,
            format!("draw {}", "😀".repeat(6))
        );
        assert_eq!(
            export.to_json(),
            concat!(
                "{\"schema_version\":1,\"dropped\":1,\"records\":[",
                "{\"timestamp_unix_ms\":1000,\"process\":\"xenora\",\"process_id\":42,",
                "\"sender\":\"xenora\",\"thread_id\":7,\"subsystem\":\"dev.xenora.runtime\",",
                "\"category\":\"graphics\",\"message\":\"draw at start\",",
                "\"message_truncated\":false},",
                "{\"timestamp_unix_ms\":1250,\"process\":\"xenora\",\"process_id\":42,",
                "\"sender\":\"xenora\",\"thread_id\":7,\"subsystem\":\"dev.xenora.runtime\",",
                "\"category\":\"graphics\",\"message\":\"draw 😀😀😀😀😀😀\",",
                "\"message_truncated\":true}",
                "]}"
            )
        );

        let self_pid = i32::try_from(std::process::id()).unwrap();
        assert!(
            LogQuery::new()
                .scope(ProcessScope::CurrentProcess)
                .matches(&record(0, self_pid, "", "", ""))
        );
        assert!(
            !LogQuery::new()
                .scope(ProcessScope::CurrentProcess)
                .matches(&record(0, self_pid.wrapping_add(1), "", "", ""))
        );
        assert!(
            LogQuery::new()
                .scope(ProcessScope::ProcessName("xenora".to_owned()))
                .matches(&record(0, 0, "", "", ""))
        );

        let mut escaped = String::new();
        json_string(&mut escaped, "a\"b\\c\n\u{1b}");
        assert_eq!(escaped, r#""a\"b\\c\n\u001b""#);

        assert_eq!(
            LogExport::collect(
                &LogQuery::new().time_range(TimeRange::between(2_000, 1_000)),
                RecordLimits::default(),
                std::iter::empty(),
            )
            .unwrap_err(),
            QueryError::InvertedTimeRange
        );
    }
}
