// SPDX-License-Identifier: GPL-3.0-or-later

//! Controller light colors for `GCDeviceLight`.
//!
//! Apple's GameController framework exposes the colored light of a controller
//! as a nullable `GCDeviceLight` on `GCController`, and the light's color as a
//! `GCColor` with three floating-point components. This module is the
//! host-independent half of that support: a validated RGB value in the
//! framework's normalized units, conversions to and from 8-bit RGB, and a
//! policy that turns a guest's indicator and rumble state into the color a
//! controller light should show. The actual write to the framework stays in
//! the macOS platform layer.
//!
//! # Evidence
//!
//! The API shape comes from the public macOS SDK headers `GCDeviceLight.h`,
//! `GCColor.h` and `GCController.h`, and from Apple's published documentation
//! for [`GCDeviceLight`](https://developer.apple.com/documentation/gamecontroller/gcdevicelight).
//! `GCController.light` is a nullable, readonly `GCDeviceLight *`;
//! `GCDeviceLight.color` is a copyable `GCColor *`; and `GCColor` carries
//! three `float` components documented as "the normalized value ... ranging
//! from 0 to 1". That is documentation evidence, not hardware evidence: no
//! controller with a light has been connected to the machine that wrote this
//! module, so nothing here claims that a real pad displays these colors.
//!
//! # Platform boundary
//!
//! This module never talks to the framework. Driving a real light belongs to
//! the macOS platform layer, which already reaches `GCController` through
//! `objc2` in `crates/cli/src/controller_input.rs` (`use objc2::msg_send` at
//! line 2226, `AnyClass::get(c"GCController")` at line 2298). The planned
//! wiring is:
//!
//! 1. Read `[GCController light]` once per controller. It may return nil
//!    (`GCController.h`, the `light` property), so a controller without a
//!    light simply never receives a color.
//! 2. Compute the color with [`LightPolicy::color_for`] from the guest's
//!    accepted vibration command (`xinput_vibration` in
//!    `crates/loader/src/services/xinput.rs:501`) and the slot's player
//!    indicator.
//! 3. Build a `GCColor` with `initWithRed:green:blue:` from
//!    [`LightColor::to_gc_components`], and set `[light setColor:...]`.
//! 4. Set the color only when it changed, so the ~125 Hz poll loop does not
//!    cross the Objective-C bridge for an unchanged light.

use crate::ConfigError;

/// One RGB color for a controller light.
///
/// Each component is normalized: 0 is off and 1 is full intensity, the units
/// `GCColor` documents. The default value is black, which is an off light.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LightColor {
    /// The normalized red component.
    pub red: f32,
    /// The normalized green component.
    pub green: f32,
    /// The normalized blue component.
    pub blue: f32,
}

impl LightColor {
    /// The off light.
    pub const OFF: LightColor = LightColor {
        red: 0.0,
        green: 0.0,
        blue: 0.0,
    };

    /// White, the brightest color every light can show.
    pub const WHITE: LightColor = LightColor {
        red: 1.0,
        green: 1.0,
        blue: 1.0,
    };

    /// The fault color: red.
    pub const RED: LightColor = LightColor {
        red: 1.0,
        green: 0.0,
        blue: 0.0,
    };

    /// The default color of the four player slots: blue, green, red and amber.
    pub const PLAYER_COLORS: [LightColor; 4] = [
        LightColor {
            red: 0.0,
            green: 0.4,
            blue: 1.0,
        },
        LightColor {
            red: 0.0,
            green: 1.0,
            blue: 0.4,
        },
        LightColor {
            red: 1.0,
            green: 0.2,
            blue: 0.2,
        },
        LightColor {
            red: 1.0,
            green: 0.8,
            blue: 0.0,
        },
    ];

    /// A color from three normalized components, unchecked.
    ///
    /// The components are stored as given; call [`LightColor::validate`]
    /// before handing them to the framework.
    pub const fn new(red: f32, green: f32, blue: f32) -> LightColor {
        LightColor { red, green, blue }
    }

    /// The color from 8-bit components, `[red, green, blue]`.
    pub fn from_rgb8(rgb: [u8; 3]) -> LightColor {
        LightColor {
            red: f32::from(rgb[0]) / 255.0,
            green: f32::from(rgb[1]) / 255.0,
            blue: f32::from(rgb[2]) / 255.0,
        }
    }

    /// The 8-bit components, `[red, green, blue]`.
    ///
    /// Each component is clamped to 0 to 1 first and rounded to the nearest
    /// 8-bit value, so an unchecked color never wraps around: a component
    /// that is not a number reads as 0.
    pub fn to_rgb8(self) -> [u8; 3] {
        let color = self.clamped();
        [
            unit_to_u8(color.red),
            unit_to_u8(color.green),
            unit_to_u8(color.blue),
        ]
    }

    /// The components as the three floats to hand to `GCColor`.
    ///
    /// The components are clamped to the documented 0 to 1 range and a
    /// non-finite component reads as 0.
    pub fn to_gc_components(self) -> [f32; 3] {
        let color = self.clamped();
        [color.red, color.green, color.blue]
    }

    /// The color with every component clamped to 0 to 1.
    ///
    /// A non-finite component becomes 0.
    pub fn clamped(self) -> LightColor {
        LightColor {
            red: clamp_unit(self.red),
            green: clamp_unit(self.green),
            blue: clamp_unit(self.blue),
        }
    }

    /// The color with every component multiplied by `factor`.
    pub fn scale(self, factor: f32) -> LightColor {
        LightColor {
            red: self.red * factor,
            green: self.green * factor,
            blue: self.blue * factor,
        }
    }

    /// True when every component is a finite number from 0 to 1.
    pub fn is_valid(&self) -> bool {
        is_unit(self.red) && is_unit(self.green) && is_unit(self.blue)
    }

    /// Checks that the color is one the framework can show.
    ///
    /// The error says which rule was broken.
    pub fn validate(&self) -> Result<(), ConfigError> {
        for (name, value) in [
            ("red", self.red),
            ("green", self.green),
            ("blue", self.blue),
        ] {
            if !is_unit(value) {
                return Err(ConfigError::new(format!(
                    "the light's {name} component must be a number from 0 up to 1"
                )));
            }
        }
        Ok(())
    }
}

/// What the guest asked a controller's indicator to show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Indicator {
    /// No light.
    #[default]
    Off,
    /// The controller is assigned to a player slot, 0 to 3.
    ///
    /// Higher values wrap around via the low two bits, matching the four
    /// XInput slots Xenora publishes.
    Player(u8),
    /// The guest flagged the controller as faulty.
    Fault,
}

/// The guest state one light color is computed from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuestLightState {
    /// What the indicator should show.
    pub indicator: Indicator,
    /// The low-frequency rumble motor, 0 to 65535, as XInput reports it.
    pub left_motor: u16,
    /// The high-frequency rumble motor, 0 to 65535.
    pub right_motor: u16,
}

impl GuestLightState {
    /// The stronger of the two motors, from 0 up to 1.
    ///
    /// A light has one brightness, so the two motors collapse to their
    /// maximum rather than being averaged: a light must react when either
    /// motor runs.
    pub fn rumble_level(&self) -> f32 {
        f32::from(self.left_motor.max(self.right_motor)) / f32::from(u16::MAX)
    }
}

/// How guest state becomes a light color.
///
/// The policy is a host choice, not a framework rule: Xbox-style controllers
/// use the light to show the player slot, and a rumble flash makes the
/// assignment visible during play. The default policy shows the slot's color
/// at a dim floor when idle and rises to the full color as either rumble
/// motor runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LightPolicy {
    /// Master brightness, from 0 to 1. Zero always means an off light.
    pub brightness: f32,
    /// True when rumble modulates the brightness.
    pub show_rumble: bool,
    /// The color of the four player slots.
    pub player_colors: [LightColor; 4],
}

/// The fraction of full brightness a light keeps when idle.
pub const RUMBLE_FLOOR: f32 = 0.25;

impl Default for LightPolicy {
    fn default() -> Self {
        LightPolicy {
            brightness: 1.0,
            show_rumble: true,
            player_colors: LightColor::PLAYER_COLORS,
        }
    }
}

impl LightPolicy {
    /// The color for one guest state.
    ///
    /// An off indicator is an off light whatever the motors say. A fault is
    /// red. A player slot takes its color from [`LightPolicy::player_colors`],
    /// indexed by the low two bits of the slot. With rumble shown, the
    /// brightness is [`RUMBLE_FLOOR`] at rest and rises linearly to full at
    /// the stronger motor's maximum; the hue never changes. The result is
    /// finally scaled by [`LightPolicy::brightness`] and clamped.
    pub fn color_for(&self, state: &GuestLightState) -> LightColor {
        let base = match state.indicator {
            Indicator::Off => return LightColor::OFF,
            Indicator::Fault => LightColor::RED,
            Indicator::Player(slot) => self.player_colors[usize::from(slot & 3)],
        };
        let level = if self.show_rumble {
            RUMBLE_FLOOR + (1.0 - RUMBLE_FLOOR) * state.rumble_level()
        } else {
            1.0
        };
        base.scale(level * clamp_unit(self.brightness)).clamped()
    }

    /// Checks that the policy is one a caller can use.
    ///
    /// The error says which rule was broken.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !is_unit(self.brightness) {
            return Err(ConfigError::new(
                "the light brightness must be a number from 0 up to 1",
            ));
        }
        for color in &self.player_colors {
            color.validate()?;
        }
        Ok(())
    }
}

fn is_unit(value: f32) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

fn clamp_unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn unit_to_u8(value: f32) -> u8 {
    (clamp_unit(value) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-6,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn rgb8_conversion_round_trips_every_component() {
        for value in 0..=u8::MAX {
            let rgb = [value, u8::MAX - value, value / 2];
            let color = LightColor::from_rgb8(rgb);
            assert!(color.is_valid());
            assert_eq!(color.to_rgb8(), rgb, "rgb8 {rgb:?}");
        }
    }

    #[test]
    fn validation_rejects_out_of_range_and_non_finite_components() {
        assert!(LightColor::new(0.0, 0.5, 1.0).validate().is_ok());
        for color in [
            LightColor::new(1.01, 0.0, 0.0),
            LightColor::new(0.0, -0.01, 0.0),
            LightColor::new(0.0, 0.0, f32::NAN),
            LightColor::new(f32::INFINITY, 0.0, 0.0),
        ] {
            assert!(color.validate().is_err(), "{color:?}");
            assert!(!color.is_valid(), "{color:?}");
        }
    }

    #[test]
    fn unchecked_colors_clamp_at_the_host_boundary() {
        let color = LightColor::new(2.0, -1.0, f32::NAN);
        assert_eq!(color.to_rgb8(), [255, 0, 0]);
        assert_eq!(color.to_gc_components(), [1.0, 0.0, 0.0]);
    }

    #[test]
    fn off_indicator_is_an_off_light_whatever_the_motors_say() {
        let policy = LightPolicy::default();
        let state = GuestLightState {
            indicator: Indicator::Off,
            left_motor: u16::MAX,
            right_motor: u16::MAX,
        };
        assert_eq!(policy.color_for(&state), LightColor::OFF);
    }

    #[test]
    fn player_slots_use_their_color_and_wrap_at_four() {
        let policy = LightPolicy::default();
        for slot in 0..8u8 {
            let state = GuestLightState {
                indicator: Indicator::Player(slot),
                ..GuestLightState::default()
            };
            let expected = LightColor::PLAYER_COLORS[usize::from(slot % 4)];
            assert_eq!(policy.color_for(&state), expected.scale(RUMBLE_FLOOR));
        }
    }

    #[test]
    fn fault_is_red() {
        let policy = LightPolicy::default();
        let state = GuestLightState {
            indicator: Indicator::Fault,
            ..GuestLightState::default()
        };
        assert_eq!(
            policy.color_for(&state),
            LightColor::RED.scale(RUMBLE_FLOOR)
        );
    }

    #[test]
    fn rumble_raises_brightness_without_changing_hue() {
        let policy = LightPolicy::default();
        let idle = GuestLightState {
            indicator: Indicator::Player(0),
            ..GuestLightState::default()
        };
        let half = GuestLightState {
            left_motor: u16::MAX / 2,
            ..idle
        };
        let full = GuestLightState {
            left_motor: u16::MAX,
            right_motor: u16::MAX,
            ..idle
        };
        assert_close(idle.rumble_level(), 0.0);
        assert_close(full.rumble_level(), 1.0);
        let idle_color = policy.color_for(&idle);
        let half_color = policy.color_for(&half);
        let full_color = policy.color_for(&full);
        assert_close(half_color.red, (idle_color.red + full_color.red) / 2.0);
        assert_eq!(full_color, LightColor::PLAYER_COLORS[0]);
        // The hue is the base color's ratio at every level.
        for color in [idle_color, half_color, full_color] {
            assert_close(color.blue / color.green, 1.0 / 0.4);
        }
    }

    #[test]
    fn disabling_rumble_keeps_the_full_player_color() {
        let policy = LightPolicy {
            show_rumble: false,
            ..LightPolicy::default()
        };
        let state = GuestLightState {
            indicator: Indicator::Player(1),
            left_motor: u16::MAX,
            right_motor: u16::MAX,
        };
        assert_eq!(policy.color_for(&state), LightColor::PLAYER_COLORS[1]);
    }

    #[test]
    fn brightness_scales_and_zero_turns_the_light_off() {
        let state = GuestLightState {
            indicator: Indicator::Player(2),
            ..GuestLightState::default()
        };
        let half = LightPolicy {
            brightness: 0.5,
            ..LightPolicy::default()
        };
        let off = LightPolicy {
            brightness: 0.0,
            ..LightPolicy::default()
        };
        let full = LightPolicy::default().color_for(&state);
        let half_color = half.color_for(&state);
        assert_close(half_color.red, full.red / 2.0);
        assert_eq!(off.color_for(&state), LightColor::OFF);
    }

    #[test]
    fn policy_validation_checks_brightness_and_slot_colors() {
        assert!(LightPolicy::default().validate().is_ok());
        let bad_brightness = LightPolicy {
            brightness: 1.5,
            ..LightPolicy::default()
        };
        assert!(bad_brightness.validate().is_err());
        let mut bad_color = LightPolicy::default();
        bad_color.player_colors[3] = LightColor::new(0.0, 0.0, -0.5);
        assert!(bad_color.validate().is_err());
    }
}
