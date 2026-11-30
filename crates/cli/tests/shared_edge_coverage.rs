// SPDX-License-Identifier: GPL-3.0-or-later

//! Triangles that tile a square leave no hole in any draw order (#1777).
//!
//! Each draw is composed into the bound target through a CPU coverage mask.
//! When the mask and the backend disagree about who owns a pixel centre on a
//! shared edge, the triangle drawn second copies the clear colour over what
//! the first one wrote. Every tiling below puts pixel centres on its shared
//! edges, so a disagreement shows up as an uncovered pixel in some order.
//! The expectation (no uncovered pixel) holds under any consistent fill rule.

use std::sync::Arc;

use xenora_loader::graphics::{CommandListType, ResourceDesc, ResourceDimension, ResourceStates};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState};

const SIDE: usize = 16;
const VERTICES: u64 = 0x9_0000;
const CLEAR: [u8; 4] = [0, 0, 0, 255];

type Triangle = [[f32; 2]; 3];

const NW: [f32; 2] = [0.0, 0.0];
const NE: [f32; 2] = [16.0, 0.0];
const SE: [f32; 2] = [16.0, 16.0];
const SW: [f32; 2] = [0.0, 16.0];

fn fan(centre: [f32; 2]) -> Vec<Triangle> {
    vec![
        [NW, NE, centre],
        [NE, SE, centre],
        [SE, SW, centre],
        [SW, NW, centre],
    ]
}

/// Tilings of the 16 by 16 target whose shared edges cross pixel centres.
fn tilings() -> Vec<(&'static str, Vec<Triangle>)> {
    vec![
        ("anti-diagonal (#1777)", vec![[NW, NE, SW], [NE, SE, SW]]),
        ("diagonal", vec![[NW, NE, SE], [NW, SE, SW]]),
        (
            "vertical",
            vec![
                [NW, [8.5, 0.0], [8.5, 16.0]],
                [NW, [8.5, 16.0], SW],
                [[8.5, 0.0], NE, SE],
                [[8.5, 0.0], SE, [8.5, 16.0]],
            ],
        ),
        (
            "horizontal",
            vec![
                [NW, NE, [16.0, 8.5]],
                [NW, [16.0, 8.5], [0.0, 8.5]],
                [[0.0, 8.5], [16.0, 8.5], SE],
                [[0.0, 8.5], SE, SW],
            ],
        ),
        ("fan on a centre", fan([8.5, 8.5])),
        ("fan off a centre", fan([5.5, 10.5])),
        ("fan between centres", fan([8.0, 8.0])),
    ]
}

fn permutations(count: usize) -> Vec<Vec<usize>> {
    if count == 0 {
        return vec![Vec::new()];
    }
    let mut orders = Vec::new();
    for shorter in permutations(count - 1) {
        for slot in 0..=shorter.len() {
            let mut order = shorter.clone();
            order.insert(slot, count - 1);
            orders.push(order);
        }
    }
    orders
}

/// Draw `triangles` in order in one command list and return the pixels.
fn draw(state: &ServicesState, triangles: &[Triangle]) -> Vec<u8> {
    let bytes: Vec<u8> = triangles
        .iter()
        .flatten()
        .flat_map(|&[x, y]| [x / 8.0 - 1.0, 1.0 - y / 8.0, 0.5, 1.0])
        .flat_map(f32::to_le_bytes)
        .collect();
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(VERTICES, 0x1000, MemoryPermissions::READ_ONLY, &bytes)
        .unwrap();
    let mut graphics = state.graphics.lock().unwrap();
    let device = graphics.create_device().unwrap();
    let direct = CommandListType::Direct;
    let queue = graphics.create_command_queue(device, direct).unwrap();
    let allocator = graphics.create_command_allocator(device, direct).unwrap();
    let list = graphics
        .create_command_list(device, allocator, direct)
        .unwrap();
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
        .unwrap();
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
        .unwrap();
    graphics.cmd_set_viewport(list, SIDE, SIDE).unwrap();
    graphics
        .cmd_set_render_targets(list, Some(target), CLEAR)
        .unwrap();
    for index in 0..triangles.len() {
        graphics
            .cmd_set_vertex_buffer(list, buffer, index * 48, 16)
            .unwrap();
        graphics.cmd_draw_instanced(list, 3, 1, 0, 0).unwrap();
    }
    graphics.close_command_list(list).unwrap();
    let outcome = graphics.execute_command_list(queue, list, &memory).unwrap();
    assert_eq!(outcome.draw_count, triangles.len());
    outcome.pixels
}

fn check_every_order(state: &ServicesState, backend: &str) {
    for (name, tiling) in tilings() {
        for order in permutations(tiling.len()) {
            let triangles: Vec<Triangle> = order.iter().map(|&index| tiling[index]).collect();
            let pixels = draw(state, &triangles);
            assert_eq!(pixels.len(), SIDE * SIDE * 4);
            let holes: Vec<(usize, usize)> = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .enumerate()
                .filter(|(_, pixel)| **pixel == CLEAR)
                .map(|(index, _)| (index % SIDE, index / SIDE))
                .collect();
            assert!(
                holes.is_empty(),
                "{backend}, {name}, order {order:?}: {} uncovered, first {:?}",
                holes.len(),
                &holes[..holes.len().min(4)]
            );
        }
    }
}

#[test]
fn the_reference_backend_covers_every_tiling_in_every_order() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    check_every_order(&state, "reference");
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn native_metal_covers_every_tiling_in_every_order() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    xenora::hosted_graphics::install_metal(&state).unwrap();
    check_every_order(&state, "metal");
}
