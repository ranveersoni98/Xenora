// SPDX-License-Identifier: GPL-3.0-or-later

//! Structured command-buffer failure reports from encoder execution status.
//!
//! When a command buffer was created with
//! `MTLCommandBufferErrorOption::EncoderExecutionStatus`, Metal puts an
//! `NSArray` of `MTLCommandBufferEncoderInfo` objects in the `userInfo` of the
//! error under `MTLCommandBufferEncoderInfoErrorKey`, in recorded encoder
//! order. Each entry carries the encoder's debug label, its execution state
//! and the debug signposts inserted into it, which is what identifies the
//! encoder that actually failed instead of only reporting the command
//! buffer's top-level error text.
//!
//! Apple documentation:
//! - <https://developer.apple.com/documentation/metal/mtlcommandbuffererroroption/encoderexecutionstatus>
//! - <https://developer.apple.com/documentation/metal/mtlcommandbufferencoderinfo>
//! - <https://developer.apple.com/documentation/metal/mtlcommandbufferencoderinfoerrorkey>
//!
//! The extraction needs a real command buffer and therefore a Metal device;
//! it cannot run in the CPU unit tests. Everything below that does not touch
//! Metal is pure and is tested with synthetic encoder-info data.

/// Execution state of one encoder after its command buffer ran, mirroring
/// `MTLCommandEncoderErrorState` from the Metal SDK.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderExecutionState {
    /// The state is unknown; the error information was likely not requested.
    Unknown,
    /// The encoder's commands completed.
    Completed,
    /// The encoder was affected by an error and did not execute in full.
    Affected,
    /// The encoder never started execution.
    Pending,
    /// The encoder's commands caused the error.
    Faulted,
}

impl EncoderExecutionState {
    /// Map the SDK's raw `NSInteger` value.
    pub const fn from_raw(raw: isize) -> Self {
        match raw {
            1 => Self::Completed,
            2 => Self::Affected,
            3 => Self::Pending,
            4 => Self::Faulted,
            _ => Self::Unknown,
        }
    }

    /// The SDK's raw `NSInteger` value.
    pub const fn raw(self) -> isize {
        match self {
            Self::Unknown => 0,
            Self::Completed => 1,
            Self::Affected => 2,
            Self::Pending => 3,
            Self::Faulted => 4,
        }
    }

    /// Short stable name for reports.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Completed => "completed",
            Self::Affected => "affected",
            Self::Pending => "not-started",
            Self::Faulted => "faulted",
        }
    }

    /// Human explanation, including what the state says about execution.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Unknown => "unknown (error information was not requested)",
            Self::Completed => "completed",
            Self::Affected => "affected: skipped or executed only in part",
            Self::Pending => "not started",
            Self::Faulted => "faulted: this encoder caused the error",
        }
    }

    /// Whether this state points at a failed encoder. `Affected` is a
    /// failure too: the encoder did not execute in full.
    pub const fn is_failure(self) -> bool {
        matches!(self, Self::Affected | Self::Faulted | Self::Pending)
    }

    /// Rank for choosing the most likely culprit: faulted first, then
    /// affected, then an encoder that never started. Lower is stronger.
    const fn severity(self) -> u8 {
        match self {
            Self::Faulted => 0,
            Self::Affected => 1,
            Self::Pending => 2,
            Self::Unknown => 3,
            Self::Completed => 4,
        }
    }
}

/// One encoder's status, copied out of `MTLCommandBufferEncoderInfo`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncoderStatus {
    /// Debug label of the encoder at submission time.
    pub label: String,
    /// Execution state after the command buffer ran.
    pub state: EncoderExecutionState,
    /// Debug signposts inserted into the encoder, in order.
    pub signposts: Vec<String>,
}

impl EncoderStatus {
    /// A status with no signposts.
    pub fn new(label: impl Into<String>, state: EncoderExecutionState) -> Self {
        Self {
            label: label.into(),
            state,
            signposts: Vec::new(),
        }
    }
}

/// A failed command buffer's structured failure information.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandBufferFailure {
    /// The command buffer error's localized description.
    pub description: String,
    /// Per-encoder status in recorded order, as far as extraction kept it.
    pub encoders: Vec<EncoderStatus>,
    /// How many encoder records Metal reported, even when `encoders` kept
    /// fewer because of the report limits.
    pub reported_encoders: usize,
}

impl CommandBufferFailure {
    /// The most likely failed encoder and its recorded index.
    ///
    /// Preference order is faulted, affected, not started; a completed or
    /// unknown encoder is never returned.
    pub fn failing_encoder(&self) -> Option<(usize, &EncoderStatus)> {
        let mut best: Option<(usize, &EncoderStatus)> = None;
        for (index, encoder) in self.encoders.iter().enumerate() {
            if !encoder.state.is_failure() {
                continue;
            }
            match best {
                Some((_, held)) if held.state.severity() <= encoder.state.severity() => {}
                _ => best = Some((index, encoder)),
            }
        }
        best
    }

    /// Bounded, human-readable report. The result never exceeds
    /// [`ReportLimits::max_total_bytes`] bytes.
    pub fn summary(&self, limits: &ReportLimits) -> String {
        let mut out = String::new();
        let mut budget = limits.max_total_bytes;
        append(&mut out, &mut budget, "command buffer failed: ");
        append_sanitized(&mut out, &mut budget, &self.description);
        append(
            &mut out,
            &mut budget,
            &format!(
                "\nencoders: {} reported, {} kept\n",
                self.reported_encoders,
                self.encoders.len().min(limits.max_encoders)
            ),
        );
        if let Some((index, encoder)) = self.failing_encoder() {
            append(&mut out, &mut budget, "failing encoder: ");
            append(
                &mut out,
                &mut budget,
                &format!("[{index}] state={}", encoder.state.name()),
            );
            if !encoder.label.is_empty() {
                append(&mut out, &mut budget, " label=");
                let label = truncate_char_boundary(&encoder.label, limits.max_label_bytes);
                append_quoted(&mut out, &mut budget, label);
            }
            append(&mut out, &mut budget, "\n");
        }
        for (shown, (index, encoder)) in self.encoders.iter().enumerate().enumerate() {
            if shown >= limits.max_encoders {
                let omitted = self.encoders.len() - shown;
                append(
                    &mut out,
                    &mut budget,
                    &format!("... {omitted} more encoders\n"),
                );
                break;
            }
            append(
                &mut out,
                &mut budget,
                &format!(
                    "[{index}] state={} signposts={} label=",
                    encoder.state.name(),
                    encoder.signposts.len()
                ),
            );
            let label = truncate_char_boundary(&encoder.label, limits.max_label_bytes);
            append_quoted(&mut out, &mut budget, label);
            append(&mut out, &mut budget, "\n");
            for signpost in encoder.signposts.iter().take(limits.max_signposts) {
                append(&mut out, &mut budget, "  - ");
                let signpost = truncate_char_boundary(signpost, limits.max_signpost_bytes);
                append_quoted(&mut out, &mut budget, signpost);
                append(&mut out, &mut budget, "\n");
            }
            let skipped = encoder.signposts.len().saturating_sub(limits.max_signposts);
            if skipped != 0 {
                append(
                    &mut out,
                    &mut budget,
                    &format!("  ... {skipped} more signposts\n"),
                );
            }
        }
        out
    }
}

/// Bounds for extraction and [`CommandBufferFailure::summary`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReportLimits {
    /// Maximum encoder records kept from one command buffer.
    pub max_encoders: usize,
    /// Maximum bytes kept per encoder label.
    pub max_label_bytes: usize,
    /// Maximum signposts kept per encoder.
    pub max_signposts: usize,
    /// Maximum bytes kept per signpost.
    pub max_signpost_bytes: usize,
    /// Maximum bytes of the formatted report.
    pub max_total_bytes: usize,
}

impl Default for ReportLimits {
    fn default() -> Self {
        Self {
            max_encoders: 64,
            max_label_bytes: 256,
            max_signposts: 16,
            max_signpost_bytes: 256,
            max_total_bytes: 8 * 1024,
        }
    }
}

/// Bounded failure text for a call site that already has the error
/// description: the structured report when Metal attached encoder
/// information, otherwise the bare description. Never exceeds
/// [`ReportLimits::max_total_bytes`].
pub fn failure_summary(
    failure: Option<&CommandBufferFailure>,
    description: &str,
    limits: &ReportLimits,
) -> String {
    match failure {
        Some(failure) => failure.summary(limits),
        None => {
            let mut out = String::new();
            let mut budget = limits.max_total_bytes;
            append(&mut out, &mut budget, "command buffer failed: ");
            append_sanitized(&mut out, &mut budget, description);
            out
        }
    }
}

/// Longest prefix of `text` at most `max` bytes that ends on a character
/// boundary.
fn truncate_char_boundary(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Replace control characters so a label or signpost cannot break the
/// line-oriented report.
fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Append at most `budget` bytes of `text`, marking a cut with `...`.
fn append(out: &mut String, budget: &mut usize, text: &str) {
    if *budget == 0 {
        return;
    }
    let text = truncate_char_boundary(text, *budget);
    out.push_str(text);
    *budget -= text.len();
}

/// Append sanitized text under the shared budget.
fn append_sanitized(out: &mut String, budget: &mut usize, text: &str) {
    append(out, budget, &sanitize(text));
}

/// Append a quoted, sanitized string under the shared budget.
fn append_quoted(out: &mut String, budget: &mut usize, text: &str) {
    append(out, budget, "\"");
    append_sanitized(out, budget, text);
    append(out, budget, "\"");
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod apple {
    use objc2::msg_send;
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2_foundation::{NSArray, NSString};
    use objc2_metal::{MTLCommandBuffer, MTLCommandBufferEncoderInfoErrorKey};

    use super::{
        CommandBufferFailure, EncoderExecutionState, EncoderStatus, ReportLimits,
        truncate_char_boundary,
    };

    fn bounded_string(text: &NSString, max_bytes: usize) -> String {
        let text = text.to_string();
        truncate_char_boundary(&text, max_bytes).to_string()
    }

    /// Extract the structured encoder execution status from a failed
    /// command buffer's error, if the buffer was created with
    /// `MTLCommandBufferErrorOption::EncoderExecutionStatus` and Metal
    /// attached encoder information.
    ///
    /// This reads the real `NSError.userInfo` dictionary through
    /// Objective-C messaging because the crate does not enable
    /// objc2-foundation's `NSDictionary` feature. It requires a Metal
    /// device in practice, so it is not exercised by the CPU unit tests.
    pub fn command_buffer_failure(
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        limits: &ReportLimits,
    ) -> Option<CommandBufferFailure> {
        let error = command.error()?;
        let description = error.localizedDescription().to_string();
        // SAFETY: `userInfo` is a valid NSError property returning an
        // NSDictionary (or nil); the key is the SDK's exported NSString.
        let user_info: *mut AnyObject = unsafe { msg_send![&error, userInfo] };
        if user_info.is_null() {
            return Some(CommandBufferFailure {
                description,
                encoders: Vec::new(),
                reported_encoders: 0,
            });
        }
        // SAFETY: `userInfo` is non-null NSDictionary; `objectForKey:` with
        // an NSString key is its documented lookup and returns nil when the
        // key is absent.
        let entries: *mut AnyObject =
            unsafe { msg_send![user_info, objectForKey: MTLCommandBufferEncoderInfoErrorKey] };
        if entries.is_null() {
            return Some(CommandBufferFailure {
                description,
                encoders: Vec::new(),
                reported_encoders: 0,
            });
        }
        // SAFETY: the key's value is documented as an NSArray of
        // MTLCommandBufferEncoderInfo objects.
        let entries: &NSArray<AnyObject> = unsafe { &*entries.cast() };
        let reported_encoders = entries.count();
        let mut encoders = Vec::with_capacity(reported_encoders.min(limits.max_encoders));
        for index in 0..reported_encoders.min(limits.max_encoders) {
            let entry = entries.objectAtIndex(index);
            // The array element conforms to MTLCommandBufferEncoderInfo, but
            // that protocol has no `ImplementedBy<AnyObject>` conversion in
            // the installed bindings, so its three documented getters are
            // messaged directly.
            // SAFETY: the element is an MTLCommandBufferEncoderInfo; `label`
            // returns an NSString, `errorState` an NSInteger and
            // `debugSignposts` an NSArray<NSString>.
            let (label, state, signposts): (*mut NSString, isize, *mut NSArray<NSString>) = unsafe {
                (
                    msg_send![&*entry, label],
                    msg_send![&*entry, errorState],
                    msg_send![&*entry, debugSignposts],
                )
            };
            if label.is_null() {
                continue;
            }
            let label = bounded_string(unsafe { &*label }, limits.max_label_bytes);
            let state = EncoderExecutionState::from_raw(state);
            let signposts = if signposts.is_null() {
                Vec::new()
            } else {
                let signposts = unsafe { &*signposts };
                (0..signposts.count().min(limits.max_signposts))
                    .map(|index| {
                        bounded_string(&signposts.objectAtIndex(index), limits.max_signpost_bytes)
                    })
                    .collect()
            };
            encoders.push(EncoderStatus {
                label,
                state,
                signposts,
            });
        }
        Some(CommandBufferFailure {
            description,
            encoders,
            reported_encoders,
        })
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub use apple::command_buffer_failure;

#[cfg(test)]
mod tests {
    use super::*;

    fn status(label: &str, state: EncoderExecutionState, signposts: &[&str]) -> EncoderStatus {
        EncoderStatus {
            label: label.to_string(),
            state,
            signposts: signposts.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    #[test]
    fn states_round_trip_the_sdk_raw_values() {
        for (raw, state) in [
            (0isize, EncoderExecutionState::Unknown),
            (1, EncoderExecutionState::Completed),
            (2, EncoderExecutionState::Affected),
            (3, EncoderExecutionState::Pending),
            (4, EncoderExecutionState::Faulted),
        ] {
            assert_eq!(EncoderExecutionState::from_raw(raw), state);
            assert_eq!(state.raw(), raw);
        }
        // Out-of-range values are unknown, never a made-up state.
        assert_eq!(
            EncoderExecutionState::from_raw(-1),
            EncoderExecutionState::Unknown
        );
        assert_eq!(
            EncoderExecutionState::from_raw(99),
            EncoderExecutionState::Unknown
        );
    }

    #[test]
    fn state_descriptions_distinguish_completed_skipped_and_not_started() {
        assert_eq!(EncoderExecutionState::Completed.description(), "completed");
        assert_eq!(EncoderExecutionState::Pending.description(), "not started");
        assert!(
            EncoderExecutionState::Affected
                .description()
                .contains("skipped")
        );
        assert!(
            EncoderExecutionState::Faulted
                .description()
                .contains("faulted")
        );
        assert!(!EncoderExecutionState::Completed.is_failure());
        assert!(!EncoderExecutionState::Unknown.is_failure());
        for state in [
            EncoderExecutionState::Affected,
            EncoderExecutionState::Pending,
            EncoderExecutionState::Faulted,
        ] {
            assert!(state.is_failure(), "{state:?}");
        }
    }

    #[test]
    fn failing_encoder_prefers_faulted_then_affected_then_pending() {
        let failure = CommandBufferFailure {
            description: "GPU fault".to_string(),
            encoders: vec![
                status("blit", EncoderExecutionState::Completed, &[]),
                status("pass-a", EncoderExecutionState::Pending, &[]),
                status("pass-b", EncoderExecutionState::Affected, &[]),
                status("pass-c", EncoderExecutionState::Faulted, &[]),
            ],
            reported_encoders: 4,
        };
        let (index, encoder) = failure.failing_encoder().expect("a failed encoder");
        assert_eq!(index, 3);
        assert_eq!(encoder.label, "pass-c");

        // Without a faulted encoder, affected wins over not started.
        let failure = CommandBufferFailure {
            encoders: vec![
                status("pass-a", EncoderExecutionState::Pending, &[]),
                status("pass-b", EncoderExecutionState::Affected, &[]),
            ],
            ..failure
        };
        let (index, encoder) = failure.failing_encoder().expect("a failed encoder");
        assert_eq!(index, 1);
        assert_eq!(encoder.label, "pass-b");

        // All completed: nothing is blamed.
        let clean = CommandBufferFailure {
            encoders: vec![status("pass", EncoderExecutionState::Completed, &[])],
            ..failure
        };
        assert!(clean.failing_encoder().is_none());
    }

    #[test]
    fn summary_names_the_failing_encoder_index_state_and_signposts() {
        let failure = CommandBufferFailure {
            description: "Execution failed".to_string(),
            encoders: vec![
                status("upload", EncoderExecutionState::Completed, &[]),
                status(
                    "xenora.draw",
                    EncoderExecutionState::Faulted,
                    &["before draw 3", "after bind"],
                ),
            ],
            reported_encoders: 2,
        };
        let report = failure.summary(&ReportLimits::default());
        assert!(report.contains("command buffer failed: Execution failed"));
        assert!(report.contains("encoders: 2 reported, 2 kept"));
        assert!(report.contains("failing encoder: [1] state=faulted label=\"xenora.draw\""));
        assert!(report.contains("[1] state=faulted signposts=2 label=\"xenora.draw\""));
        assert!(report.contains("  - \"before draw 3\""));
        assert!(report.contains("  - \"after bind\""));
    }

    #[test]
    fn summary_without_encoder_info_still_reports_the_error() {
        let failure = CommandBufferFailure {
            description: "Out of memory".to_string(),
            encoders: Vec::new(),
            reported_encoders: 0,
        };
        let report = failure.summary(&ReportLimits::default());
        assert!(report.contains("command buffer failed: Out of memory"));
        assert!(!report.contains("failing encoder"));
    }

    #[test]
    fn simulated_failure_produces_structured_report() {
        // The same shape `check_command_status` builds from a failed
        // command buffer: one completed encoder, then the faulted one.
        let failure = CommandBufferFailure {
            description: "Execution failed".to_string(),
            encoders: vec![
                status("upload", EncoderExecutionState::Completed, &[]),
                status("draw-pass", EncoderExecutionState::Faulted, &["draw 7"]),
            ],
            reported_encoders: 2,
        };
        let report = failure_summary(Some(&failure), "Execution failed", &ReportLimits::default());
        assert!(report.contains("command buffer failed: Execution failed"));
        assert!(report.contains("failing encoder: [1] state=faulted label=\"draw-pass\""));
        assert!(report.contains("  - \"draw 7\""));

        // Without encoder information the bare description is kept, still
        // bounded.
        let bare = failure_summary(None, "Device removed", &ReportLimits::default());
        assert_eq!(bare, "command buffer failed: Device removed");
        let tight = ReportLimits {
            max_total_bytes: 8,
            ..ReportLimits::default()
        };
        assert!(failure_summary(None, &"x".repeat(1_000), &tight).len() <= 8);
    }

    #[test]
    fn summary_is_bounded_by_the_total_budget() {
        let failure = CommandBufferFailure {
            description: "x".repeat(10_000),
            encoders: (0..100)
                .map(|i| {
                    status(
                        &format!("encoder-{i}-{}", "y".repeat(1_000)),
                        EncoderExecutionState::Faulted,
                        &[&"z".repeat(1_000), "short"],
                    )
                })
                .collect(),
            reported_encoders: 100,
        };
        for limit in [0, 1, 7, 64, 1_000, 8 * 1024] {
            let limits = ReportLimits {
                max_total_bytes: limit,
                ..ReportLimits::default()
            };
            let report = failure.summary(&limits);
            assert!(
                report.len() <= limit,
                "report of {} bytes exceeds limit {limit}",
                report.len()
            );
        }
    }

    #[test]
    fn summary_honours_per_field_limits() {
        let failure = CommandBufferFailure {
            description: "boom".to_string(),
            encoders: vec![status(
                &"label".repeat(100),
                EncoderExecutionState::Faulted,
                &["one", "two", "three"],
            )],
            reported_encoders: 1,
        };
        let limits = ReportLimits {
            max_label_bytes: 8,
            max_signposts: 2,
            max_signpost_bytes: 2,
            ..ReportLimits::default()
        };
        let report = failure.summary(&limits);
        assert!(report.contains("label=\"labellab\""), "{report}");
        assert!(report.contains("signposts=3"), "{report}");
        assert!(report.contains("  - \"on\""));
        assert!(report.contains("  - \"tw\""));
        assert!(!report.contains("three"));
        assert!(report.contains("... 1 more signposts"), "{report}");
    }

    #[test]
    fn truncation_never_splits_a_utf8_character() {
        let text = "aé€𝄞z";
        for max in 0..=text.len() {
            let cut = truncate_char_boundary(text, max);
            assert!(cut.len() <= max);
            assert!(text.starts_with(cut));
        }
        assert_eq!(truncate_char_boundary(text, 2), "a");
        assert_eq!(truncate_char_boundary(text, 3), "aé");
        assert_eq!(truncate_char_boundary(text, usize::MAX), text);
    }

    #[test]
    fn control_characters_are_flattened_in_the_report() {
        let failure = CommandBufferFailure {
            description: "line\nbreak".to_string(),
            encoders: vec![status("a\tb", EncoderExecutionState::Faulted, &["x\r\ny"])],
            reported_encoders: 1,
        };
        let report = failure.summary(&ReportLimits::default());
        assert!(!report.contains('\t'));
        assert!(!report.contains('\r'));
        // The report's own line breaks remain, the injected ones do not.
        assert!(report.contains("command buffer failed: line break"));
        assert!(report.contains("label=\"a b\""));
        assert!(report.contains("  - \"x  y\""));
    }
}
