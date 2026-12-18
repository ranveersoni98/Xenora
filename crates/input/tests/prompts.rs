// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance tests for prompt selection: which device's labels a title draws.
//!
//! The pad readings are virtual: they stand in for what GameController would
//! report. No physical controller was connected when they were written.

use xenora_input::PadState;
use xenora_input::buttons;
use xenora_input::controller::Family;
use xenora_input::prompts::{
    Look, PadSample, PromptFeed, PromptStyle, Tracker, current_look, look_for_family, publish_look,
};

fn pad(family: Family, state: PadState) -> Option<PadSample> {
    Some(PadSample { family, state })
}

fn rest() -> PadState {
    PadState::default()
}

#[test]
fn each_pad_family_asks_for_its_own_labels() {
    assert_eq!(look_for_family(Family::XboxSeries), Look::Xbox);
    assert_eq!(look_for_family(Family::XboxOne), Look::Xbox);
    assert_eq!(look_for_family(Family::XboxElite), Look::Xbox);
    assert_eq!(look_for_family(Family::DualShock4), Look::PlayStation);
    assert_eq!(look_for_family(Family::DualSense), Look::PlayStation);
    assert_eq!(look_for_family(Family::SwitchPro), Look::Nintendo);
    // The generic and micro pads report the Xbox positional layout.
    assert_eq!(look_for_family(Family::GenericExtended), Look::Xbox);
    assert_eq!(look_for_family(Family::Micro), Look::Xbox);
}

#[test]
fn wire_values_round_trip_and_unknown_values_are_refused() {
    for (value, look) in Look::ALL.into_iter().enumerate() {
        assert_eq!(look.wire(), value as u8);
        assert_eq!(Look::from_wire(value as u8), Some(look));
    }
    assert_eq!(Look::from_wire(5), None);
    assert_eq!(Look::from_wire(u8::MAX), None);
    assert_eq!(Look::default(), Look::Xbox);
}

#[test]
fn deliberate_pad_input_wins_over_a_held_key_and_resting_drift() {
    let mut tracker = Tracker::default();
    let mut pads = [None; 4];
    pads[0] = pad(Family::DualSense, rest());
    assert_eq!(
        tracker.update(&pads, &[], 0, false),
        Look::PlayStation,
        "the first connected pad sets the look"
    );
    // A scripted key is filtered out by the caller: no physical key arrives.
    assert_eq!(tracker.update(&pads, &[], 0, false), Look::PlayStation);
    // A physical key switches to key caps.
    assert_eq!(
        tracker.update(&pads, &[b'F' as u16], 0, false),
        Look::KeyCaps
    );
    // Holding the key and a resting stick's small drift change nothing.
    pads[0] = pad(
        Family::DualSense,
        PadState {
            left_x: 3932, // about 0.12 of full deflection
            ..rest()
        },
    );
    assert_eq!(
        tracker.update(&pads, &[b'F' as u16], 0, false),
        Look::KeyCaps
    );
    // A real button press is deliberate input again.
    pads[0] = pad(
        Family::DualSense,
        PadState {
            buttons: buttons::A,
            ..rest()
        },
    );
    assert_eq!(
        tracker.update(&pads, &[b'F' as u16], 0, false),
        Look::PlayStation
    );
}

#[test]
fn held_buttons_and_held_mouse_buttons_do_not_retrigger() {
    let mut tracker = Tracker::default();
    let mut pads = [None; 4];
    let pressed = PadState {
        buttons: buttons::A,
        ..rest()
    };
    pads[0] = pad(Family::XboxOne, pressed);
    assert_eq!(tracker.update(&pads, &[], 0, false), Look::Xbox);
    // The same held button is not a new edge.
    assert_eq!(tracker.update(&pads, &[], 0, false), Look::Xbox);
    // Mouse motion switches to key caps, once.
    assert_eq!(tracker.update(&pads, &[], 0, true), Look::KeyCaps);
    assert_eq!(tracker.update(&pads, &[], 0, false), Look::KeyCaps);
    // A mouse button press is keyboard activity too...
    assert_eq!(tracker.update(&pads, &[], 1, false), Look::KeyCaps);
    // ...but holding it does not retrigger, so a new pad edge takes over.
    pads[0] = pad(
        Family::XboxOne,
        PadState {
            buttons: buttons::A | buttons::B,
            ..rest()
        },
    );
    assert_eq!(tracker.update(&pads, &[], 1, false), Look::Xbox);
    assert_eq!(tracker.update(&pads, &[], 1, false), Look::Xbox);
    // A newly pressed mouse button is a new edge again.
    assert_eq!(tracker.update(&pads, &[], 1 | 2, false), Look::KeyCaps);
}

#[test]
fn hotplug_keeps_the_last_family_and_falls_back_to_xbox() {
    let mut tracker = Tracker::default();
    let mut pads = [None; 4];
    assert_eq!(tracker.update(&pads, &[], 0, false), Look::Xbox);
    pads[0] = pad(Family::SwitchPro, rest());
    assert_eq!(tracker.update(&pads, &[], 0, false), Look::Nintendo);
    // The keyboard takes over...
    assert_eq!(tracker.update(&pads, &[0x0D], 0, false), Look::KeyCaps);
    // ...and a pad connecting while the keyboard is last does not steal it.
    pads[1] = pad(Family::DualSense, rest());
    assert_eq!(tracker.update(&pads, &[0x0D], 0, false), Look::KeyCaps);
    // A deliberate press on that pad does.
    pads[1] = pad(
        Family::DualSense,
        PadState {
            buttons: buttons::A,
            ..rest()
        },
    );
    assert_eq!(tracker.update(&pads, &[0x0D], 0, false), Look::PlayStation);
    // With every pad gone the automatic look returns to Xbox.
    pads = [None; 4];
    assert_eq!(tracker.update(&pads, &[0x0D], 0, false), Look::Xbox);
}

#[test]
fn a_menu_turns_key_caps_into_menu_keys_only() {
    let mut tracker = Tracker::default();
    let mut pads = [None; 4];
    pads[0] = pad(Family::XboxSeries, rest());
    tracker.update(&pads, &[], 0, false);
    assert_eq!(tracker.update(&pads, &[0x31], 0, false), Look::KeyCaps);
    assert_eq!(tracker.look(true), Look::MenuKeys);
    assert_eq!(tracker.look(false), Look::KeyCaps);
    // A pad look is never rewritten by the menu flag.
    pads[0] = pad(
        Family::XboxSeries,
        PadState {
            buttons: buttons::A,
            ..rest()
        },
    );
    assert_eq!(tracker.update(&pads, &[0x31], 0, false), Look::Xbox);
    assert_eq!(tracker.look(true), Look::Xbox);
}

#[test]
fn configured_styles_parse_and_override() {
    assert_eq!(PromptStyle::parse("auto"), Ok(PromptStyle::Auto));
    assert_eq!(PromptStyle::parse(" KEYS "), Ok(PromptStyle::Keys));
    assert_eq!(PromptStyle::parse("ps"), Ok(PromptStyle::PlayStation));
    assert_eq!(PromptStyle::parse("nintendo"), Ok(PromptStyle::Nintendo));
    assert_eq!(PromptStyle::parse("xbox"), Ok(PromptStyle::Xbox));
    assert_eq!(PromptStyle::parse(""), Ok(PromptStyle::Auto));
    assert!(PromptStyle::parse("sega").is_err());
    assert_eq!(PromptStyle::from_env_value(None), PromptStyle::Auto);
    assert_eq!(
        PromptStyle::from_env_value(Some("sega")),
        PromptStyle::Auto,
        "a typo keeps the automatic behaviour"
    );
    assert_eq!(
        PromptStyle::from_env_value(Some("nintendo")),
        PromptStyle::Nintendo
    );

    assert_eq!(
        PromptStyle::Auto.resolve(Look::KeyCaps, true),
        Look::MenuKeys
    );
    assert_eq!(
        PromptStyle::Auto.resolve(Look::KeyCaps, false),
        Look::KeyCaps
    );
    assert_eq!(
        PromptStyle::Auto.resolve(Look::PlayStation, true),
        Look::PlayStation
    );
    assert_eq!(PromptStyle::Keys.resolve(Look::Xbox, true), Look::MenuKeys);
    assert_eq!(PromptStyle::Keys.resolve(Look::Xbox, false), Look::KeyCaps);
    assert_eq!(
        PromptStyle::PlayStation.resolve(Look::KeyCaps, true),
        Look::PlayStation
    );
    assert_eq!(
        PromptStyle::Nintendo.resolve(Look::Xbox, false),
        Look::Nintendo
    );
    assert_eq!(PromptStyle::Xbox.resolve(Look::Nintendo, false), Look::Xbox);
}

#[test]
fn the_feed_publishes_every_change_exactly_once() {
    let before = current_look();
    publish_look(Look::Xbox);
    let mut feed = PromptFeed::new();
    assert_eq!(feed.refresh(), None, "nothing happened yet");
    feed.pad(0, Family::DualSense, rest());
    assert_eq!(feed.refresh(), Some(Look::PlayStation));
    assert_eq!(current_look(), Look::PlayStation);
    assert_eq!(feed.refresh(), None, "an unchanged poll is not a change");
    feed.key_down(0x31);
    assert_eq!(feed.refresh(), Some(Look::KeyCaps));
    feed.key_up(0x31);
    assert_eq!(feed.refresh(), None);
    feed.set_menu(true);
    feed.key_down(0x31);
    assert_eq!(feed.refresh(), Some(Look::MenuKeys));
    feed.set_menu(false);
    feed.key_up(0x31);
    assert_eq!(feed.refresh(), Some(Look::KeyCaps));
    feed.mouse_motion();
    assert_eq!(feed.refresh(), None, "already on key caps");
    feed.pad(
        0,
        Family::DualSense,
        PadState {
            buttons: buttons::A,
            ..rest()
        },
    );
    assert_eq!(feed.refresh(), Some(Look::PlayStation));
    assert_eq!(feed.look(), Look::PlayStation);
    publish_look(before);
}
