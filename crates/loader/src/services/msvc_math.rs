// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 MSVCP140_2 math exports. The three-argument norm follows
//! the released C++17 `hypot` contract through Xenora's typed floating-point
//! ABI. The polynomial bindings take integer degree and order arguments
//! alongside their floating-point argument and return the result in XMM0.
//! Polynomial NaN inputs retain their bits. The finite recurrence uses f64
//! arithmetic, with one final narrowing for f32 exports. That narrowing can
//! overflow to infinity. The bindings do not report guest floating exceptions
//! or update errno.

use super::ServicesState;
use super::crt_math::{hypot3, hypot3f};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::runtime::{Call, Float32, Float64, Return, ServiceContext};
use std::sync::Arc;

mod polynomials;

use polynomials::Family;

const MODULE: &str = "msvcp140_2.dll";
const POLYNOMIALS: [(Family, usize, &str, &str); 5] = [
    (
        Family::Hermite,
        1,
        "__std_smf_hermite",
        "__std_smf_hermitef",
    ),
    (
        Family::Laguerre,
        1,
        "__std_smf_laguerre",
        "__std_smf_laguerref",
    ),
    (
        Family::AssocLaguerre,
        2,
        "__std_smf_assoc_laguerre",
        "__std_smf_assoc_laguerref",
    ),
    (
        Family::Legendre,
        1,
        "__std_smf_legendre",
        "__std_smf_legendref",
    ),
    (
        Family::AssocLegendre,
        2,
        "__std_smf_assoc_legendre",
        "__std_smf_assoc_legendref",
    ),
];

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "__std_smf_hypot3",
        ServiceStatus::Implemented,
        move |args, cpu, memory| {
            let call = Call::new(args, cpu, memory);
            let (x, y, z) = (call.f64(0)?, call.f64(1)?, call.f64(2)?);
            let mut context = ServiceContext {
                state: &s,
                memory,
                teb: cpu.gs_base,
            };
            let result = hypot3(&mut context, x, y, z)?;
            Ok(result.place(cpu))
        },
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "__std_smf_hypot3f",
        ServiceStatus::Implemented,
        move |args, cpu, memory| {
            let call = Call::new(args, cpu, memory);
            let (x, y, z) = (call.f32(0)?, call.f32(1)?, call.f32(2)?);
            let mut context = ServiceContext {
                state: &s,
                memory,
                teb: cpu.gs_base,
            };
            let result = hypot3f(&mut context, x, y, z)?;
            Ok(result.place(cpu))
        },
    );
    for (family, x_slot, wide, narrow) in POLYNOMIALS {
        registry.register_with_status(
            MODULE,
            wide,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let call = Call::new(args, cpu, memory);
                let argument = call.f64(x_slot)?;
                let x = f64::from_bits(argument.0);
                if x.is_nan() {
                    return Ok(argument.place(cpu));
                }
                let degree = call.u32(0)?;
                let order = if x_slot == 2 { call.u32(1)? } else { 0 };
                let result = family
                    .evaluate(degree, order, x)
                    .ok_or(ExitReason::IllegalInstruction(0xFE))?;
                Ok(Float64(result.to_bits()).place(cpu))
            },
        );
        registry.register_with_status(
            MODULE,
            narrow,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let call = Call::new(args, cpu, memory);
                let argument = call.f32(x_slot)?;
                let x = f32::from_bits(argument.0);
                if x.is_nan() {
                    return Ok(argument.place(cpu));
                }
                let degree = call.u32(0)?;
                let order = if x_slot == 2 { call.u32(1)? } else { 0 };
                let result = family
                    .evaluate(degree, order, f64::from(x))
                    .ok_or(ExitReason::IllegalInstruction(0xFE))?
                    as f32;
                Ok(Float32(result.to_bits()).place(cpu))
            },
        );
    }
}
