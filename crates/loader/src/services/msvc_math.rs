// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 MSVCP140_2 math exports. The three-argument norm follows
//! the released C++17 `hypot` contract through Xenora's typed floating-point
//! ABI: arguments arrive in XMM0 through XMM2 and the result leaves in XMM0.

use super::ServicesState;
use super::crt_math::{hypot3, hypot3f};
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::runtime::{Call, Return, ServiceContext};
use std::sync::Arc;

const MODULE: &str = "msvcp140_2.dll";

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
}
