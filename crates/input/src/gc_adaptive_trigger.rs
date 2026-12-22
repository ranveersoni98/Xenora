// SPDX-License-Identifier: GPL-3.0-or-later

//! Adaptive trigger effects for DualSense controllers.
//!
//! The DualSense adaptive trigger applies a programmable resistance or
//! vibration while the trigger arm moves. Apple exposes it as
//! `GCDualSenseAdaptiveTrigger` on a `GCDualSenseGamepad`
//! (`GCDualSenseGamepad.h:35-36`), with four effect modes beside off
//! (`GCDualSenseAdaptiveTrigger.h:17-28`):
//!
//! - feedback: a constant resistance from a start position onward,
//! - weapon: a constant resistance between a start and an end position that
//!   drops to zero at the end, the "release" of a fired weapon,
//! - vibration: a strike against the trigger from a start position onward,
//! - slope feedback: a resistance linearly interpolated between a start and
//!   an end strength while the arm moves between a start and an end position.
//!
//! This module models those effects as plain data so the behaviour can be
//! computed and tested without a controller. [`TriggerEffect`] holds the
//! parameters, [`TriggerEffect::validate`] enforces the ranges the framework
//! documents, [`TriggerEffect::strength_at`] computes the modeled effect at an
//! arm position and [`GuestTrigger::effect`] maps a guest XInput trigger
//! reading and motor speed to an effect.
//!
//! # Platform layer
//!
//! The Objective-C trigger object never enters this module. The macOS app owns
//! it beside the gamepad reads in `crates/cli/src/controller_input.rs`, where
//! the extended gamepad and its two trigger inputs are read
//! (`crates/cli/src/controller_input.rs:2352-2365`). The planned wiring is:
//!
//! 1. Poll the slot's latest vibration command
//!    (`crates/loader/src/services/xinput.rs:501`,
//!    `crates/ffi/src/lib_parts/guest_abi.rs:233`) next to the trigger
//!    readings and build one [`GuestTrigger`] per side.
//! 2. Call [`GuestTrigger::effect`] and [`TriggerEffect::validate`].
//! 3. Match [`TriggerEffect::mode`] and send the matching selector to the
//!    trigger object: `setModeFeedbackWithStartPosition:resistiveStrength:`
//!    (`GCDualSenseAdaptiveTrigger.h:116`),
//!    `setModeWeaponWithStartPosition:endPosition:resistiveStrength:`
//!    (`GCDualSenseAdaptiveTrigger.h:134`),
//!    `setModeVibrationWithStartPosition:amplitude:frequency:`
//!    (`GCDualSenseAdaptiveTrigger.h:144`),
//!    `setModeSlopeFeedbackWithStartPosition:endPosition:startStrength:endStrength:`
//!    (`GCDualSenseAdaptiveTrigger.h:107`) or `setModeOff`
//!    (`GCDualSenseAdaptiveTrigger.h:157`).
//!
//! That wiring does not exist in this tree: no code here sends an effect to a
//! controller. The module is host-agnostic, uses no unsafe code and is covered
//! by unit tests only. The positional feedback and vibration setters
//! (`GCDualSenseAdaptiveTrigger.h:123` and `:152`) are not modeled.
//!
//! # Evidence
//!
//! The mode names, parameters and ranges come from the public macOS SDK
//! header documentation. No DualSense controller has been connected to the
//! machine that wrote this module, so no effect is hardware-tested and
//! [`TriggerEffect::strength_at`] is a reading of the documented behaviour,
//! not a measurement of the physical force.
//!
//! Apple documentation:
//! <https://developer.apple.com/documentation/gamecontroller/gcdualsenseadaptivetrigger>

use crate::ConfigError;

/// The number of discrete control positions of the adaptive trigger
/// (`GCDualSenseAdaptiveTrigger.h:12-15`).
pub const DISCRETE_POSITION_COUNT: usize = 10;

/// The vibration frequency used for a guest motor command.
///
/// XInput carries a motor speed and no frequency, so Xenora keeps the strike
/// rate at the maximum normalized frequency and lets the motor speed alone
/// control the amplitude. This is an explicit host approximation, not a
/// measurement of the controller.
pub const GUEST_VIBRATION_FREQUENCY: f64 = 1.0;

/// The mode of an adaptive trigger effect.
///
/// The variants mirror `GCDualSenseAdaptiveTriggerMode`
/// (`GCDualSenseAdaptiveTrigger.h:17-28`). The platform layer uses the mode to
/// choose which setter to call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TriggerMode {
    /// No effect.
    Off,
    /// Constant resistance from a start position onward.
    Feedback,
    /// Constant resistance between two positions, released at the end.
    Weapon,
    /// A strike against the trigger from a start position onward.
    Vibration,
    /// Resistance interpolated between two strengths over two positions.
    SlopeFeedback,
}

/// One adaptive trigger effect and its parameters.
///
/// Every position, strength, amplitude and frequency is a normalized value
/// from 0 to 1, as the framework documents. The fields are public so a caller
/// can build an effect from a guest command; [`TriggerEffect::validate`] must
/// accept it before it is sent to a controller.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TriggerEffect {
    /// The adaptive trigger is disabled.
    Off,
    /// A constant resistance from `start_position` onward.
    Feedback {
        /// The arm position where the resistance begins.
        start_position: f64,
        /// The resistance, 0 for none and 1 for the maximum.
        strength: f64,
    },
    /// A constant resistance between two positions, released at the end.
    Weapon {
        /// The arm position where the resistance begins.
        start_position: f64,
        /// The arm position where the resistance is released. Above the
        /// start position.
        end_position: f64,
        /// The resistance, 0 for none and 1 for the maximum.
        strength: f64,
    },
    /// A vibration from `start_position` onward.
    Vibration {
        /// The arm position where the vibration begins.
        start_position: f64,
        /// The strike amplitude, 0 for none and 1 for the maximum.
        amplitude: f64,
        /// The strike frequency, 0 for the minimum and 1 for the maximum.
        frequency: f64,
    },
    /// A resistance interpolated between two strengths over two positions.
    SlopeFeedback {
        /// The arm position where the effect begins.
        start_position: f64,
        /// The arm position where the effect ends. Above the start position.
        end_position: f64,
        /// The resistance at the start position.
        start_strength: f64,
        /// The resistance at the end position.
        end_strength: f64,
    },
}

impl TriggerEffect {
    /// The mode of the effect.
    pub fn mode(self) -> TriggerMode {
        match self {
            TriggerEffect::Off => TriggerMode::Off,
            TriggerEffect::Feedback { .. } => TriggerMode::Feedback,
            TriggerEffect::Weapon { .. } => TriggerMode::Weapon,
            TriggerEffect::Vibration { .. } => TriggerMode::Vibration,
            TriggerEffect::SlopeFeedback { .. } => TriggerMode::SlopeFeedback,
        }
    }

    /// Checks every parameter against the documented range.
    ///
    /// A parameter must be a finite number from 0 to 1, and a weapon or slope
    /// feedback effect must have its end position strictly above its start
    /// position. Off is always valid.
    pub fn validate(&self) -> Result<(), ConfigError> {
        match *self {
            TriggerEffect::Off => Ok(()),
            TriggerEffect::Feedback {
                start_position,
                strength,
            } => {
                check_unit(start_position, "the start position")?;
                check_unit(strength, "the resistance")
            }
            TriggerEffect::Weapon {
                start_position,
                end_position,
                strength,
            } => {
                check_unit(start_position, "the start position")?;
                check_unit(end_position, "the end position")?;
                check_unit(strength, "the resistance")?;
                check_range(start_position, end_position)
            }
            TriggerEffect::Vibration {
                start_position,
                amplitude,
                frequency,
            } => {
                check_unit(start_position, "the start position")?;
                check_unit(amplitude, "the amplitude")?;
                check_unit(frequency, "the frequency")
            }
            TriggerEffect::SlopeFeedback {
                start_position,
                end_position,
                start_strength,
                end_strength,
            } => {
                check_unit(start_position, "the start position")?;
                check_unit(end_position, "the end position")?;
                check_unit(start_strength, "the start strength")?;
                check_unit(end_strength, "the end strength")?;
                check_range(start_position, end_position)
            }
        }
    }

    /// The modeled effect strength at an arm position.
    ///
    /// The arm position runs from 0, fully released, to 1, fully pressed. The
    /// result is 0 outside the effect and otherwise the documented strength:
    ///
    /// - feedback applies its constant resistance beyond the start position,
    /// - weapon applies its resistance beyond the start position and releases
    ///   it at the end position,
    /// - vibration applies its amplitude beyond the start position,
    /// - slope feedback interpolates from the start strength to the end
    ///   strength between the two positions and is 0 at or beyond the end.
    ///
    /// "Beyond" is strict, as the header describes the effect beginning once
    /// the trigger is depressed past the position. A non-finite position
    /// reads as 0. This is the documented behaviour as a number, not a
    /// measurement of the physical force.
    pub fn strength_at(self, position: f64) -> f64 {
        if !position.is_finite() {
            return 0.0;
        }
        match self {
            TriggerEffect::Off => 0.0,
            TriggerEffect::Feedback {
                start_position,
                strength,
            } => {
                if position > start_position {
                    strength
                } else {
                    0.0
                }
            }
            TriggerEffect::Weapon {
                start_position,
                end_position,
                strength,
            } => {
                if position > start_position && position < end_position {
                    strength
                } else {
                    0.0
                }
            }
            TriggerEffect::Vibration {
                start_position,
                amplitude,
                ..
            } => {
                if position > start_position {
                    amplitude
                } else {
                    0.0
                }
            }
            TriggerEffect::SlopeFeedback {
                start_position,
                end_position,
                start_strength,
                end_strength,
            } => {
                if position <= start_position || position >= end_position {
                    0.0
                } else {
                    let t = (position - start_position) / (end_position - start_position);
                    start_strength + (end_strength - start_strength) * t
                }
            }
        }
    }
}

/// The guest output that feeds one adaptive trigger.
///
/// `position` is the public XInput trigger reading and `motor` is the public
/// XInput motor speed for the same side. The two come from different places:
/// the trigger reading from the host input snapshot and the motor speed from
/// the latest `XInputSetState` command.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GuestTrigger {
    /// The public XInput trigger reading, 0 to 255.
    pub position: u8,
    /// The public XInput motor speed, 0 to 65535.
    pub motor: u16,
}

impl GuestTrigger {
    /// Maps the guest output to an adaptive trigger effect.
    ///
    /// A stopped motor turns the effect off. Otherwise the effect is a
    /// vibration that starts at the current trigger position, with the motor
    /// speed as its amplitude and [`GUEST_VIBRATION_FREQUENCY`] as its
    /// frequency. The guest vibration command carries no trigger-specific
    /// data, so this is a host approximation, not an emulation of the XInput
    /// motor characters or of a game's intended trigger effect.
    pub fn effect(self) -> TriggerEffect {
        if self.motor == 0 {
            return TriggerEffect::Off;
        }
        TriggerEffect::Vibration {
            start_position: f64::from(self.position) / 255.0,
            amplitude: f64::from(self.motor) / f64::from(u16::MAX),
            frequency: GUEST_VIBRATION_FREQUENCY,
        }
    }
}

/// The effects for the two triggers of one controller.
///
/// The left trigger takes the left motor and the right trigger the right
/// motor, the same sides XInput names for its two motors.
pub fn guest_effects(left: GuestTrigger, right: GuestTrigger) -> [TriggerEffect; 2] {
    [left.effect(), right.effect()]
}

fn check_unit(value: f64, label: &str) -> Result<(), ConfigError> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(ConfigError::new(format!(
            "{label} must be a number from 0 up to 1"
        )));
    }
    Ok(())
}

fn check_range(start: f64, end: f64) -> Result<(), ConfigError> {
    if end <= start {
        return Err(ConfigError::new(
            "the end position must be above the start position",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_names_each_effect() {
        assert_eq!(TriggerEffect::Off.mode(), TriggerMode::Off);
        let effects = [
            TriggerEffect::Feedback {
                start_position: 0.0,
                strength: 0.5,
            },
            TriggerEffect::Weapon {
                start_position: 0.0,
                end_position: 0.5,
                strength: 0.5,
            },
            TriggerEffect::Vibration {
                start_position: 0.0,
                amplitude: 0.5,
                frequency: 0.5,
            },
            TriggerEffect::SlopeFeedback {
                start_position: 0.0,
                end_position: 0.5,
                start_strength: 0.0,
                end_strength: 0.5,
            },
        ];
        let modes = [
            TriggerMode::Feedback,
            TriggerMode::Weapon,
            TriggerMode::Vibration,
            TriggerMode::SlopeFeedback,
        ];
        for (effect, mode) in effects.into_iter().zip(modes) {
            assert_eq!(effect.mode(), mode);
        }
    }

    #[test]
    fn validate_accepts_documented_ranges() {
        let effects = [
            TriggerEffect::Off,
            TriggerEffect::Feedback {
                start_position: 0.0,
                strength: 1.0,
            },
            TriggerEffect::Weapon {
                start_position: 0.25,
                end_position: 0.75,
                strength: 0.5,
            },
            TriggerEffect::Vibration {
                start_position: 1.0,
                amplitude: 0.0,
                frequency: 1.0,
            },
            TriggerEffect::SlopeFeedback {
                start_position: 0.0,
                end_position: 1.0,
                start_strength: 1.0,
                end_strength: 0.0,
            },
        ];
        for effect in effects {
            assert_eq!(effect.validate(), Ok(()), "{effect:?}");
        }
    }

    #[test]
    fn validate_rejects_out_of_range_and_inverted() {
        let bad = [
            TriggerEffect::Feedback {
                start_position: -0.1,
                strength: 0.5,
            },
            TriggerEffect::Feedback {
                start_position: 0.5,
                strength: 1.1,
            },
            TriggerEffect::Weapon {
                start_position: 0.5,
                end_position: 0.5,
                strength: 0.5,
            },
            TriggerEffect::Weapon {
                start_position: 0.75,
                end_position: 0.25,
                strength: 0.5,
            },
            TriggerEffect::Vibration {
                start_position: 0.0,
                amplitude: f64::NAN,
                frequency: 0.5,
            },
            TriggerEffect::Vibration {
                start_position: 0.0,
                amplitude: 0.5,
                frequency: f64::INFINITY,
            },
            TriggerEffect::SlopeFeedback {
                start_position: 0.5,
                end_position: 0.25,
                start_strength: 0.0,
                end_strength: 0.5,
            },
            TriggerEffect::SlopeFeedback {
                start_position: 0.0,
                end_position: 1.0,
                start_strength: -1.0,
                end_strength: 0.5,
            },
        ];
        for effect in bad {
            assert!(effect.validate().is_err(), "{effect:?}");
        }
    }

    #[test]
    fn feedback_applies_only_beyond_start() {
        let effect = TriggerEffect::Feedback {
            start_position: 0.25,
            strength: 0.8,
        };
        assert_eq!(effect.strength_at(0.0), 0.0);
        assert_eq!(effect.strength_at(0.25), 0.0);
        assert_eq!(effect.strength_at(0.5), 0.8);
        assert_eq!(effect.strength_at(1.0), 0.8);
    }

    #[test]
    fn weapon_releases_at_end() {
        let effect = TriggerEffect::Weapon {
            start_position: 0.2,
            end_position: 0.8,
            strength: 0.6,
        };
        assert_eq!(effect.strength_at(0.2), 0.0);
        assert_eq!(effect.strength_at(0.5), 0.6);
        assert_eq!(effect.strength_at(0.8), 0.0);
    }

    #[test]
    fn slope_feedback_interpolates_between_strengths() {
        let effect = TriggerEffect::SlopeFeedback {
            start_position: 0.25,
            end_position: 0.75,
            start_strength: 0.2,
            end_strength: 0.6,
        };
        assert_eq!(effect.strength_at(0.25), 0.0);
        assert!((effect.strength_at(0.5) - 0.4).abs() < 1e-12);
        assert_eq!(effect.strength_at(0.75), 0.0);
        assert_eq!(effect.strength_at(1.0), 0.0);
    }

    #[test]
    fn vibration_uses_amplitude_beyond_start() {
        let effect = TriggerEffect::Vibration {
            start_position: 0.5,
            amplitude: 0.9,
            frequency: 0.3,
        };
        assert_eq!(effect.strength_at(0.5), 0.0);
        assert_eq!(effect.strength_at(0.6), 0.9);
    }

    #[test]
    fn non_finite_position_reads_as_zero() {
        let effect = TriggerEffect::Feedback {
            start_position: 0.0,
            strength: 1.0,
        };
        assert_eq!(effect.strength_at(f64::NAN), 0.0);
        assert_eq!(effect.strength_at(f64::NEG_INFINITY), 0.0);
    }

    #[test]
    fn stopped_motor_turns_the_effect_off() {
        assert_eq!(
            GuestTrigger {
                position: 200,
                motor: 0,
            }
            .effect(),
            TriggerEffect::Off
        );
    }

    #[test]
    fn guest_output_maps_to_a_vibration() {
        let effect = GuestTrigger {
            position: 0,
            motor: u16::MAX,
        }
        .effect();
        assert_eq!(
            effect,
            TriggerEffect::Vibration {
                start_position: 0.0,
                amplitude: 1.0,
                frequency: GUEST_VIBRATION_FREQUENCY,
            }
        );
        assert_eq!(effect.validate(), Ok(()));

        let half = GuestTrigger {
            position: 255,
            motor: u16::MAX / 2,
        }
        .effect();
        let TriggerEffect::Vibration {
            start_position,
            amplitude,
            ..
        } = half
        else {
            panic!("expected a vibration");
        };
        assert_eq!(start_position, 1.0);
        assert!((amplitude - 0.5).abs() < 1e-4);
    }

    #[test]
    fn each_trigger_takes_its_own_motor() {
        let left = GuestTrigger {
            position: 0,
            motor: 100,
        };
        let right = GuestTrigger {
            position: 0,
            motor: 0,
        };
        let [left_effect, right_effect] = guest_effects(left, right);
        assert!(matches!(left_effect, TriggerEffect::Vibration { .. }));
        assert_eq!(right_effect, TriggerEffect::Off);
    }
}
