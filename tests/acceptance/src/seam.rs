// SPDX-License-Identifier: GPL-3.0-or-later

//! V5: two triangles that share an edge must cover their union.
//!
//! A 16 by 16 square is split along `x + y = 16`, a diagonal through sixteen
//! pixel centres, and both halves are drawn in one command list, in each
//! order. Every pixel of the square belongs to exactly one triangle under any
//! correct fill rule, so the expectation does not depend on which rule a
//! backend uses. The guest scene in [`crate::scene`] has no centre on an edge
//! and cannot see this.

use std::sync::Arc;

use xenora_loader::graphics::{
    CommandListType, GraphicsBackendId, ResourceDesc, ResourceDimension, ResourceStates,
};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState};

use crate::record::{Blocker, Failure, FailureClass, Record};

pub const SEAM_ISSUE: &str = "https://github.com/ranveersoni98/Xenora/issues/1777";
const SIDE: usize = 16;
const VERTICES: u64 = 0x9_0000;
const RED: [u8; 4] = [255, 0, 0, 255];
const CLEAR: [u8; 4] = [0, 0, 0, 255];

type Triangle = [[f32; 2]; 3];
/// Halves of the square, in pixel coordinates.
const UPPER: Triangle = [[0.0, 0.0], [16.0, 0.0], [0.0, 16.0]];
const LOWER: Triangle = [[16.0, 0.0], [16.0, 16.0], [0.0, 16.0]];

/// Draw `first` then `second` in one list and return the presented pixels.
fn draw(metal: bool, first: Triangle, second: Triangle) -> Result<Vec<u8>, String> {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    if metal {
        xenora::hosted_graphics::install_metal(&state).map_err(|error| error.to_string())?;
    }
    let bytes: Vec<u8> = first
        .iter()
        .chain(&second)
        .flat_map(|&[x, y]| [x / 8.0 - 1.0, 1.0 - y / 8.0, 0.5, 1.0])
        .flat_map(f32::to_le_bytes)
        .collect();
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(VERTICES, 0x1000, MemoryPermissions::READ_ONLY, &bytes)
        .map_err(|error| error.to_string())?;
    let mut graphics = state.graphics.lock().map_err(|_| "poisoned context")?;
    let failed = |error: xenora_loader::GraphicsError| error.to_string();
    let device = graphics.create_device().map_err(failed)?;
    let direct = CommandListType::Direct;
    let queue = graphics
        .create_command_queue(device, direct)
        .map_err(failed)?;
    let allocator = graphics
        .create_command_allocator(device, direct)
        .map_err(failed)?;
    let list = graphics
        .create_command_list(device, allocator, direct)
        .map_err(failed)?;
    let buffer = graphics
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: bytes.len() as u64,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(VERTICES),
        )
        .map_err(failed)?;
    let target = graphics
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Texture2D,
                width: SIDE as u64,
                height: SIDE as u32,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: true,
            },
            ResourceStates::RENDER_TARGET,
            None,
        )
        .map_err(failed)?;
    graphics
        .cmd_set_viewport(list, SIDE, SIDE)
        .map_err(failed)?;
    graphics
        .cmd_set_render_targets(list, Some(target), CLEAR)
        .map_err(failed)?;
    for offset in [0, 48] {
        graphics
            .cmd_set_vertex_buffer(list, buffer, offset, 16)
            .map_err(failed)?;
        graphics
            .cmd_draw_instanced(list, 3, 1, 0, 0)
            .map_err(failed)?;
    }
    graphics.close_command_list(list).map_err(failed)?;
    let outcome = graphics
        .execute_command_list(queue, list, &memory)
        .map_err(failed)?;
    let expected = if metal {
        GraphicsBackendId::MetalNative
    } else {
        GraphicsBackendId::SoftwareReference
    };
    if outcome.backend != expected || outcome.draw_count != 2 {
        return Err(format!(
            "{:?} with {} draws",
            outcome.backend, outcome.draw_count
        ));
    }
    Ok(outcome.pixels)
}

/// Pixels of the square that are not covered.
fn uncovered(pixels: &[u8]) -> usize {
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|&&pixel| pixel != RED)
        .count()
}

fn check(metal: bool, order: &str, first: Triangle, second: Triangle) -> Record {
    let backend = if metal { "metal" } else { "reference" };
    let mut record = Record {
        milestone: "V5",
        fixture: "tests/acceptance/src/seam.rs".into(),
        case: format!("shared-edge/{order}"),
        engine: "n/a".into(),
        runtime: format!("GraphicsContext, hosted {backend} backend, no guest"),
        gpu_backend: backend,
        expected: "all 256 pixels of the square covered".into(),
        actual: String::new(),
        cleanup: "context dropped with the case".into(),
        limitations: "Driven through the host graphics context, not a guest.",
        failure: None,
        blocker: None,
    };
    match draw(metal, first, second) {
        Ok(pixels) => {
            let holes = uncovered(&pixels);
            record.actual = format!("{holes} uncovered pixels");
            record.failure = (holes != 0 || pixels.len() != SIDE * SIDE * 4).then(|| {
                Failure::new(
                    FailureClass::WrongResult,
                    format!("{holes} uncovered pixels"),
                )
            });
        }
        Err(error) => record.failure = Some(Failure::new(FailureClass::Setup, error)),
    }
    // Native Metal leaves the diagonal uncovered when the half that does not
    // own it is drawn second.
    if metal && order == "lower-then-upper" {
        record.blocker = Some(Blocker {
            issue: SEAM_ISSUE,
            class: FailureClass::WrongResult,
            signature: "16 uncovered pixels",
        });
    }
    record
}

/// Both draw orders on one backend.
pub fn run(metal: bool) -> Vec<Record> {
    vec![
        check(metal, "upper-then-lower", UPPER, LOWER),
        check(metal, "lower-then-upper", LOWER, UPPER),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One half alone leaves the other half uncovered, so the count detects
    /// missing coverage.
    #[test]
    fn half_a_square_is_not_counted_as_covered() {
        let pixels = draw(false, UPPER, UPPER).expect("reference draw");
        assert!(uncovered(&pixels) > 100);
    }
}
