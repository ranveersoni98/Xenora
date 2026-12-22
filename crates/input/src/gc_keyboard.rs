// SPDX-License-Identifier: GPL-3.0-or-later

//! Evaluation of Apple's `GCKeyboard` as a keyboard source for Xenora.
//!
//! Verdict: **not adopted.** `GCKeyboard` adds nothing over AppKit `NSEvent`
//! for this project's keyboard path, and it loses information the current path
//! keeps. The evidence:
//!
//! - Xenora's bindings are physical macOS virtual key codes. They are
//!   layout- and modifier-independent by design
//!   (`crates/input/src/keyboard.rs:8-12`, `crates/input/src/lib.rs:53-56`).
//!   `NSEvent.keyCode` supplies exactly those codes, and the app already
//!   consumes them, ignoring key repeats
//!   (`app/Sources/Xenora/MetalGuestSurface.swift:612-638`).
//! - `GCKeyboard` is a single coalesced object for every connected keyboard
//!   (`GCKeyboard.h:26`, `GCKeyboard.h:37`). It reports key state by polling
//!   (`GCKeyboardInput.h:17`, "designed primarily for input polling"). Its
//!   only change callback carries a `GCKeyCode` and a pressed flag
//!   (`GCKeyboardInput.h:30`): no key repeat, no modifier flags, no
//!   characters and no text input. AppKit is still the recommended path for
//!   text (`GCKeyboardInput.h:17`).
//! - `GCKeyCode` is a `CFIndex`-based typed enum whose members are exported
//!   constants (`GCKeyCodes.h:21-23`). Apple documents the key *names*, not
//!   their numeric values, so a host-agnostic Rust crate cannot turn them
//!   into a stable compile-time table. Any mapping would have to read the
//!   values from GameController at runtime.
//! - The project deliberately delivers key events from the focused game view
//!   only, with no global monitoring
//!   (`docs/coordination/input-campaign.md:48`). A coalesced system-wide
//!   keyboard source is the opposite of that policy, and running it beside
//!   `NSEvent` would deliver the same key twice.
//! - Modifier keys are ordinary `GCKeyCode` members
//!   (`GCKeyCodes.h:171-178`), so there is no separate modifier model to
//!   translate. `NSEvent` exposes `modifierFlags` and `flagsChanged` events,
//!   which the existing key-code table already represents as plain bindings
//!   (`crates/input/src/keyboard.rs:76-89`).
//!
//! The one genuine difference is portability: `GCKeyboard` also exists on
//! iOS and tvOS (`GCKeyboard.h:28-29`). Xenora targets macOS on Apple
//! Silicon, so that difference does not apply here.
//!
//! # Plan if this is ever revisited
//!
//! 1. Read the actual `GCKeyCode` values from a running GameController
//!    process and record them as host evidence, never as constants guessed
//!    from the header order.
//! 2. Map each code to the macOS virtual key code already used by
//!    `crates/input/src/keyboard.rs`, and map the modifier members to their
//!    left/right virtual key codes.
//! 3. Feed the result through the existing [`KeyboardTranslator`]
//!    (`crates/input/src/keyboard.rs:462`) so the guest sees the same pad
//!    snapshot from either source.
//!
//! No test is added because no code was adopted. A test that only checked a
//! speculative table would prove nothing about `GCKeyboard`.
//!
//! [`KeyboardTranslator`]: crate::keyboard::KeyboardTranslator
