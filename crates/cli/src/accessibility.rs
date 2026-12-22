// SPDX-License-Identifier: GPL-3.0-or-later

//! Accessibility announcements for Xenora's terminal output and game window.
//!
//! # Verdict
//!
//! A terminal CLI and a `CAMetalLayer` game window can support a useful part of
//! Apple's accessibility stack, but not all of it.
//!
//! Realistic:
//! - VoiceOver already reads terminal output. Xenora can improve that by
//!   emitting short, complete sentences with spoken punctuation instead of
//!   dense machine records.
//! - Boot milestones (image admission, mapping, entry, first frame) can be
//!   posted as announcements, with failures raised to a higher priority.
//! - System Reduce Motion and Increase Contrast can be respected: cadence
//!   chatter is suppressed under Reduce Motion, while Increase Contrast is a
//!   rendering concern for the window title and HUD rather than for speech.
//!
//! Not realistic:
//! - Exposing guest framebuffer contents as a navigable accessibility tree.
//!   A Metal-backed view is one image-like element; VoiceOver cannot inspect
//!   individual guest draws, and Xenora does not claim it can.
//! - Per-instruction or per-frame announcements. They are noise and are rate
//!   limited by [`AnnouncementLimiter`].
//!
//! # Native posting
//!
//! On `aarch64-apple-darwin`, [`post_announcement`] builds the
//! VoiceOver-friendly text and posts `NSAccessibilityAnnouncementRequestedNotification`
//! through `NSAccessibilityPostNotificationWithUserInfo`, with
//! `NSAccessibilityAnnouncementKey` and `NSAccessibilityPriorityKey`. It never
//! panics or blocks: it returns [`PostOutcome::NoWindow`] without touching
//! AppKit when there is no window, [`PostOutcome::Unavailable`] off the main
//! thread or on another platform, and [`PostOutcome::Suppressed`] when policy
//! says there is no listener. [`system_preferences`] reads VoiceOver, Reduce
//! Motion and Increase Contrast from `NSWorkspace`.
//!
//! The call site in the window loop is not wired in this change because
//! `crates/cli/src/present_window.rs` is owned by another concurrent change.
//! The required change there is a call after `present_window.rs:2524`
//! (`window.makeKeyAndOrderFront(None)`):
//!
//! ```text
//! let preferences = xenora::accessibility::system_preferences();
//! xenora::accessibility::post_announcement(
//!     &xenora::accessibility::Announcement::new(
//!         xenora::accessibility::AnnouncementCategory::Boot,
//!         xenora::accessibility::AnnouncementPriority::Medium,
//!         "Xenora window ready",
//!     ),
//!     Some(&window),
//!     preferences,
//! );
//! ```
//!
//! Integration points:
//! - `crates/cli/src/present_window.rs:2518` sets the window's content view;
//!   that view would carry an accessibility label and role.
//! - `crates/cli/src/present_window.rs:2524` orders the window front; boot
//!   announcements would start after it.
//! - `crates/cli/src/runner.rs:1277` and `:1278` print the session and startup
//!   reports; those are the natural boot-milestone sources.
//! - `crates/cli/src/runner.rs:1404` prints the wall-deadline message and
//!   `:2580` the guest exit status; both map to high-priority announcements.
//! - `crates/cli/src/present.rs:28` prints usage errors; they map to
//!   [`AnnouncementCategory::Error`].
//!
//! Referenced documentation:
//! - <https://developer.apple.com/documentation/accessibility>
//! - <https://developer.apple.com/documentation/appkit/nsaccessibility>
//! - <https://developer.apple.com/documentation/appkit/nsaccessibilitypostnotificationwithuserinfo>
//!
//! The Apple documentation pages are JavaScript-rendered and returned no text
//! when fetched from this environment. The AX constants and function used here
//! come from the `objc2-app-kit` 0.3.2 bindings, which are generated from the
//! macOS SDK headers; the live pages should still be consulted when changing
//! the announcement policy.

use std::collections::VecDeque;
use std::time::Duration;

/// How urgently VoiceOver should speak an announcement.
///
/// The order mirrors Apple's priority levels: low announcements wait, medium
/// announcements speak at a natural break, and high announcements interrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AnnouncementPriority {
    Low,
    Medium,
    High,
}

/// What an announcement is about.
///
/// Categories let a caller filter noise (for example frame cadence under
/// Reduce Motion) without parsing the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnnouncementCategory {
    /// A startup milestone such as mapping, relocation or entry.
    Boot,
    /// A general state change.
    Status,
    /// Something degraded but still running.
    Warning,
    /// Something failed.
    Error,
    /// Presentation or frame cadence.
    Graphics,
}

impl AnnouncementCategory {
    /// A short lower-case label suitable for speech.
    pub fn label(self) -> &'static str {
        match self {
            Self::Boot => "boot",
            Self::Status => "status",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Graphics => "graphics",
        }
    }
}

/// One accessibility announcement: a category, a priority and source text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Announcement {
    category: AnnouncementCategory,
    priority: AnnouncementPriority,
    text: String,
}

impl Announcement {
    /// Build an announcement from terminal or diagnostic text.
    pub fn new(
        category: AnnouncementCategory,
        priority: AnnouncementPriority,
        text: impl Into<String>,
    ) -> Self {
        Self {
            category,
            priority,
            text: text.into(),
        }
    }

    pub fn category(&self) -> AnnouncementCategory {
        self.category
    }

    pub fn priority(&self) -> AnnouncementPriority {
        self.priority
    }

    /// The original, unformatted text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// VoiceOver-friendly plain text: terminal escapes and control characters
    /// removed, whitespace collapsed, symbols spoken as words, and a terminal
    /// sentence mark added when one is missing.
    pub fn plain_text(&self) -> String {
        voiceover_text(&self.text)
    }

    /// The announcement as it should be spoken, with a category prefix for
    /// warnings and errors.
    pub fn spoken_text(&self) -> String {
        let text = self.plain_text();
        match self.category {
            AnnouncementCategory::Warning | AnnouncementCategory::Error => {
                format!("{}: {text}", self.category.label())
            }
            _ => text,
        }
    }

    /// Whether this announcement is worth speaking under `preferences`.
    ///
    /// Without VoiceOver there is no listener. Reduce Motion suppresses frame
    /// cadence chatter, but never suppresses boot, warning or error messages.
    /// Increase Contrast changes drawing, not whether speech is useful, so it
    /// is deliberately not consulted here; the presentation layer reads it
    /// from [`AccessibilityPreferences::increase_contrast`].
    pub fn should_speak(&self, preferences: AccessibilityPreferences) -> bool {
        preferences.voice_over_running
            && !(preferences.reduce_motion && self.category == AnnouncementCategory::Graphics)
    }
}

/// Host accessibility settings that affect announcements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessibilityPreferences {
    /// VoiceOver is running and will hear posted announcements.
    pub voice_over_running: bool,
    /// The system Reduce Motion setting is on.
    pub reduce_motion: bool,
    /// The system Increase Contrast setting is on.
    pub increase_contrast: bool,
}

impl Default for AccessibilityPreferences {
    /// Conservative defaults: no listener is assumed until
    /// [`system_preferences`] detects one.
    fn default() -> Self {
        Self {
            voice_over_running: false,
            reduce_motion: false,
            increase_contrast: false,
        }
    }
}

/// The result of offering an announcement to [`AnnouncementLimiter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// The announcement should be posted.
    Announced,
    /// The same text was announced recently; skip it.
    Duplicate,
    /// Too many announcements in the window; try again after `retry_after`.
    Throttled { retry_after: Duration },
}

/// A deterministic, time-injected rate limiter for announcements.
///
/// Time is a logical [`Duration`] supplied by the caller, so tests never
/// sleep. High-priority announcements always pass; they still consume a slot
/// so a burst of errors also quiets routine chatter.
#[derive(Debug)]
pub struct AnnouncementLimiter {
    capacity: usize,
    window: Duration,
    admitted: VecDeque<Duration>,
    last: Option<(String, Duration)>,
}

impl AnnouncementLimiter {
    /// Allow at most `capacity` announcements in any `window`.
    ///
    /// A capacity of zero is treated as one so the limiter can never deadlock.
    pub fn new(capacity: usize, window: Duration) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            window,
            admitted: VecDeque::with_capacity(capacity),
            last: None,
        }
    }

    /// Decide whether `announcement` may be posted at logical time `now`.
    ///
    /// Duplicate detection compares the original text, not the formatted
    /// text, so it does not allocate on the hot path.
    pub fn admit(&mut self, announcement: &Announcement, now: Duration) -> Admission {
        if let Some(horizon) = now.checked_sub(self.window) {
            while self.admitted.front().is_some_and(|at| *at <= horizon) {
                self.admitted.pop_front();
            }
        }
        if let Some((text, at)) = &self.last {
            if text == &announcement.text && now.saturating_sub(*at) < self.window {
                return Admission::Duplicate;
            }
        }
        if announcement.priority != AnnouncementPriority::High
            && self.admitted.len() >= self.capacity
        {
            let oldest = self.admitted.front().copied().unwrap_or(now);
            return Admission::Throttled {
                retry_after: oldest.saturating_add(self.window).saturating_sub(now),
            };
        }
        self.admitted.push_back(now);
        self.last = Some((announcement.text.clone(), now));
        Admission::Announced
    }
}

/// The result of trying to post an announcement to AppKit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostOutcome {
    /// AppKit accepted the announcement request.
    Posted,
    /// There was no visible window to attach the announcement to.
    NoWindow,
    /// Policy suppressed the announcement.
    Suppressed,
    /// The platform, thread or API cannot post announcements.
    Unavailable,
}

/// A host window that announcements can be attached to.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub type WindowHandle = objc2_app_kit::NSWindow;

/// A host window that announcements can be attached to.
///
/// This platform has no AppKit window, so `Option<&WindowHandle>` can only be
/// `None` here.
#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
#[derive(Debug)]
pub enum WindowHandle {}

/// Read the system's VoiceOver, Reduce Motion and Increase Contrast settings.
///
/// Off the main thread, or on a platform without AppKit, returns
/// [`AccessibilityPreferences::default`] instead of touching AppKit.
pub fn system_preferences() -> AccessibilityPreferences {
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        platform::system_preferences()
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    {
        AccessibilityPreferences::default()
    }
}

/// Post `announcement` to AppKit when policy allows and `window` is visible.
///
/// The announcement text is produced by [`Announcement::spoken_text`]. This
/// function never panics and never blocks: it returns without calling AppKit
/// when there is no window, when the caller is not on the main thread, or when
/// policy suppresses the announcement.
pub fn post_announcement(
    announcement: &Announcement,
    window: Option<&WindowHandle>,
    preferences: AccessibilityPreferences,
) -> PostOutcome {
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        platform::post(announcement, window, preferences)
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    {
        let _ = (announcement, window, preferences);
        PostOutcome::Unavailable
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod platform {
    use super::{AccessibilityPreferences, Announcement, AnnouncementPriority, PostOutcome};
    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{
        NSAccessibilityAnnouncementKey, NSAccessibilityAnnouncementRequestedNotification,
        NSAccessibilityPostNotificationWithUserInfo, NSAccessibilityPriorityKey,
        NSAccessibilityPriorityLevel, NSWindow, NSWorkspace,
    };
    use objc2_foundation::{NSDictionary, NSNumber, NSString};

    /// Apple's priority level for one of our announcement priorities.
    pub(super) fn priority_level(priority: AnnouncementPriority) -> NSAccessibilityPriorityLevel {
        match priority {
            AnnouncementPriority::Low => NSAccessibilityPriorityLevel::Low,
            AnnouncementPriority::Medium => NSAccessibilityPriorityLevel::Medium,
            AnnouncementPriority::High => NSAccessibilityPriorityLevel::High,
        }
    }

    /// Build the `userInfo` dictionary AppKit expects for an announcement.
    pub(super) fn user_info(
        announcement: &Announcement,
    ) -> Retained<NSDictionary<NSString, AnyObject>> {
        let text = NSString::from_str(&announcement.spoken_text());
        let priority = NSNumber::new_isize(priority_level(announcement.priority()).0);
        // SAFETY: these are SDK-provided constant NSString keys, never
        // mutated or freed.
        let keys = unsafe { [NSAccessibilityAnnouncementKey, NSAccessibilityPriorityKey] };
        NSDictionary::from_slices(&keys, &[&*text, &*priority])
    }

    pub(super) fn post(
        announcement: &Announcement,
        window: Option<&NSWindow>,
        preferences: AccessibilityPreferences,
    ) -> PostOutcome {
        if !announcement.should_speak(preferences) {
            return PostOutcome::Suppressed;
        }
        let Some(window) = window else {
            return PostOutcome::NoWindow;
        };
        // AppKit window and accessibility calls are main-thread only. The
        // marker check is cheap and keeps us from touching AppKit off-main.
        if MainThreadMarker::new().is_none() {
            return PostOutcome::Unavailable;
        }
        if !window.isVisible() {
            return PostOutcome::NoWindow;
        }
        let info = user_info(announcement);
        // SAFETY: AppKit is on the main thread, `window` is a live NSWindow and
        // `info` contains only the documented announcement and priority keys.
        unsafe {
            NSAccessibilityPostNotificationWithUserInfo(
                window,
                NSAccessibilityAnnouncementRequestedNotification,
                Some(&info),
            );
        }
        PostOutcome::Posted
    }

    pub(super) fn system_preferences() -> AccessibilityPreferences {
        if MainThreadMarker::new().is_none() {
            return AccessibilityPreferences::default();
        }
        let workspace = NSWorkspace::sharedWorkspace();
        AccessibilityPreferences {
            voice_over_running: workspace.isVoiceOverEnabled(),
            reduce_motion: workspace.accessibilityDisplayShouldReduceMotion(),
            increase_contrast: workspace.accessibilityDisplayShouldIncreaseContrast(),
        }
    }
}

/// Remove ANSI CSI/OSC sequences and other terminal escapes.
fn strip_terminal_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                // CSI ends at the first byte in the final-byte range.
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                // OSC ends at BEL or at ESC followed by backslash.
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {
                // Other escapes are two characters; drop the second.
                chars.next();
            }
        }
    }
    out
}

/// Normalise control characters, whitespace and typographic quotes.
fn normalize_terminal_text(input: &str) -> String {
    let stripped = strip_terminal_sequences(input);
    let mut out = String::with_capacity(stripped.len());
    let mut pending_space = false;
    for c in stripped.chars() {
        let c = match c {
            '\n' | '\r' | '\t' => ' ',
            '\u{7}' => continue,
            '“' | '”' => '"',
            '‘' | '’' => '\'',
            '–' | '—' => '-',
            c if c.is_control() => continue,
            c => c,
        };
        if c == ' ' {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push(c);
    }
    out
}

/// Multi-character operators, longest first, spoken as words.
const PHRASES: [(&str, &str); 6] = [
    (">=", " greater than or equal to "),
    ("<=", " less than or equal to "),
    ("!=", " not equal to "),
    ("==", " equals "),
    ("->", " to "),
    ("=>", " to "),
];

/// Collapse whitespace, tighten punctuation and finish the sentence.
fn finish_spoken_text(input: &str) -> String {
    let text = input.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut cleaned = String::with_capacity(text.len() + 1);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ' ' && matches!(chars.peek(), Some('.' | ',' | ':' | ';' | '!' | '?')) {
            continue;
        }
        cleaned.push(c);
    }
    if let Some(last) = cleaned.chars().last() {
        if !matches!(last, '.' | '!' | '?' | ':') {
            cleaned.push('.');
        }
    }
    cleaned
}

/// Convert terminal-oriented text into something VoiceOver reads clearly.
fn voiceover_text(input: &str) -> String {
    let normalized = normalize_terminal_text(input);
    let mut out = String::with_capacity(normalized.len() + 8);
    let mut rest = normalized.as_str();
    'scan: while let Some(c) = rest.chars().next() {
        for (from, to) in PHRASES {
            if let Some(tail) = rest.strip_prefix(from) {
                out.push_str(to);
                rest = tail;
                continue 'scan;
            }
        }
        match c {
            '=' => out.push_str(" equals "),
            '&' => out.push_str(" and "),
            '%' => out.push_str(" percent"),
            '#' => out.push_str(" number "),
            '~' => out.push_str(" approximately "),
            '_' | '|' | '*' => out.push(' '),
            '→' => out.push_str(" to "),
            '…' => out.push_str("..."),
            other => out.push(other),
        }
        rest = &rest[c.len_utf8()..];
    }
    finish_spoken_text(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announcement(
        category: AnnouncementCategory,
        priority: AnnouncementPriority,
        text: &str,
    ) -> Announcement {
        Announcement::new(category, priority, text)
    }

    #[test]
    fn announcement_model_formats_and_limits() {
        // Formatting: symbols become words, underscores become spaces and a
        // missing full stop is added.
        let warning = announcement(
            AnnouncementCategory::Warning,
            AnnouncementPriority::Medium,
            "imports: bind >= 3 & tls_ok = false",
        );
        assert_eq!(
            warning.plain_text(),
            "imports: bind greater than or equal to 3 and tls ok equals false."
        );
        assert_eq!(
            warning.spoken_text(),
            "warning: imports: bind greater than or equal to 3 and tls ok equals false."
        );

        // Terminal colour escapes are removed before speech.
        let colored = announcement(
            AnnouncementCategory::Status,
            AnnouncementPriority::Low,
            "\u{1b}[31merror\u{1b}[0m: 50%",
        );
        assert_eq!(colored.plain_text(), "error: 50 percent.");

        // Rate limiting is driven by logical time, never by sleeping.
        let mut limiter = AnnouncementLimiter::new(2, Duration::from_secs(1));
        let mapped = announcement(
            AnnouncementCategory::Boot,
            AnnouncementPriority::Medium,
            "mapped",
        );
        let entry = announcement(
            AnnouncementCategory::Boot,
            AnnouncementPriority::Medium,
            "entry",
        );
        let first_frame = announcement(
            AnnouncementCategory::Boot,
            AnnouncementPriority::Medium,
            "first frame",
        );
        assert_eq!(limiter.admit(&mapped, Duration::ZERO), Admission::Announced);
        assert_eq!(
            limiter.admit(&mapped, Duration::from_millis(100)),
            Admission::Duplicate
        );
        assert_eq!(
            limiter.admit(&entry, Duration::from_millis(200)),
            Admission::Announced
        );
        assert_eq!(
            limiter.admit(&first_frame, Duration::from_millis(300)),
            Admission::Throttled {
                retry_after: Duration::from_millis(700)
            }
        );
        assert_eq!(
            limiter.admit(&first_frame, Duration::from_millis(1_000)),
            Admission::Announced
        );

        // A high-priority error bypasses the limit but takes a slot.
        let deadline = announcement(
            AnnouncementCategory::Error,
            AnnouncementPriority::High,
            "worker deadline",
        );
        assert_eq!(
            limiter.admit(&deadline, Duration::from_millis(1_100)),
            Admission::Announced
        );
        let late = announcement(
            AnnouncementCategory::Status,
            AnnouncementPriority::Low,
            "late status",
        );
        assert_eq!(
            limiter.admit(&late, Duration::from_millis(1_200)),
            Admission::Throttled {
                retry_after: Duration::from_millis(800)
            }
        );

        // Reduce Motion silences frame chatter, and no VoiceOver means no
        // listener. Boot and error announcements are never suppressed by
        // Reduce Motion, and Increase Contrast does not affect speech.
        let listening = AccessibilityPreferences {
            voice_over_running: true,
            ..AccessibilityPreferences::default()
        };
        let frames = announcement(
            AnnouncementCategory::Graphics,
            AnnouncementPriority::Low,
            "60 fps",
        );
        assert!(frames.should_speak(listening));
        assert!(!frames.should_speak(AccessibilityPreferences {
            reduce_motion: true,
            ..listening
        }));
        assert!(!frames.should_speak(AccessibilityPreferences::default()));
        assert!(warning.should_speak(AccessibilityPreferences {
            reduce_motion: true,
            ..listening
        }));
        assert!(warning.should_speak(AccessibilityPreferences {
            increase_contrast: true,
            ..listening
        }));
    }

    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn posting_without_a_window_is_a_noop() {
        use objc2_app_kit::NSAccessibilityPriorityLevel;

        let announcement = announcement(
            AnnouncementCategory::Boot,
            AnnouncementPriority::Medium,
            "window ready",
        );
        let listening = AccessibilityPreferences {
            voice_over_running: true,
            ..AccessibilityPreferences::default()
        };
        // The None path returns before any AppKit call, so this is safe in a
        // test process that has no window server connection.
        assert_eq!(
            post_announcement(&announcement, None, listening),
            PostOutcome::NoWindow
        );
        assert_eq!(
            post_announcement(&announcement, None, AccessibilityPreferences::default()),
            PostOutcome::Suppressed
        );
        assert_eq!(
            platform::priority_level(AnnouncementPriority::Low),
            NSAccessibilityPriorityLevel::Low
        );
    }

    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn message_construction_uses_spoken_text_and_priority() {
        use objc2::rc::Retained;
        use objc2_app_kit::{
            NSAccessibilityAnnouncementKey, NSAccessibilityPriorityKey,
            NSAccessibilityPriorityLevel,
        };
        use objc2_foundation::{NSNumber, NSString};

        let announcement = announcement(
            AnnouncementCategory::Error,
            AnnouncementPriority::High,
            "worker deadline: 0x1f >= limit",
        );
        let info = platform::user_info(&announcement);
        assert_eq!(info.count(), 2);

        // SAFETY: SDK-provided constant keys; reading them does not mutate.
        let (announcement_key, priority_key) =
            unsafe { (NSAccessibilityAnnouncementKey, NSAccessibilityPriorityKey) };
        let text = info
            .objectForKey(announcement_key)
            .expect("announcement text is present");
        let text: Retained<NSString> = unsafe { Retained::cast_unchecked(text) };
        assert_eq!(text.to_string(), announcement.spoken_text());

        let priority = info
            .objectForKey(priority_key)
            .expect("announcement priority is present");
        let priority: Retained<NSNumber> = unsafe { Retained::cast_unchecked(priority) };
        assert_eq!(
            priority.as_isize(),
            NSAccessibilityPriorityLevel::High.0,
            "high priority maps to Apple's high level"
        );
    }
}
