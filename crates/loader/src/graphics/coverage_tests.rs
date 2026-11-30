// SPDX-License-Identifier: GPL-3.0-or-later

//! The draw-composition mask follows the top-left fill rule (#1777).
//!
//! Expected owners are derived by hand from the Direct3D 11.3 functional
//! specification's rasterisation rules: a pixel centre exactly on an edge is
//! covered only when that edge is a top edge (exactly horizontal, with the
//! rest of the triangle below it) or a left edge (not horizontal, with the
//! interior to its right). They do not come from the mask code.

use super::GraphicsContext;

const SIDE: usize = 16;

type Triangle = [[f32; 2]; 3];

/// Mask of `triangle`, given in pixel coordinates of a 16 by 16 target.
fn mask(triangle: Triangle) -> Vec<bool> {
    let clip = triangle.map(|[x, y]| [x / 8.0 - 1.0, 1.0 - y / 8.0, 0.5, 1.0]);
    GraphicsContext::triangle_coverage(&clip, (SIDE, SIDE)).unwrap()
}

/// Both windings of `triangle`.
fn windings(triangle: Triangle) -> [Triangle; 2] {
    let [a, b, c] = triangle;
    [[a, b, c], [a, c, b]]
}

fn covered(mask: &[bool], x: usize, y: usize) -> bool {
    mask[y * SIDE + x]
}

/// Assert that every pixel of the target is covered by exactly one triangle
/// of `tiling`, in every combination of windings.
fn assert_partition(name: &str, tiling: &[Triangle]) {
    for flips in 0..1u32 << tiling.len() {
        let masks: Vec<Vec<bool>> = tiling
            .iter()
            .enumerate()
            .map(|(index, &triangle)| mask(windings(triangle)[(flips >> index & 1) as usize]))
            .collect();
        for y in 0..SIDE {
            for x in 0..SIDE {
                let owners = masks.iter().filter(|mask| covered(mask, x, y)).count();
                assert_eq!(owners, 1, "{name}, windings {flips:#b}: pixel ({x}, {y})");
            }
        }
    }
}

// Shared vertical edge x = 8.5 through the centres of column 8.
const WEST: Triangle = [[0.0, 8.0], [8.5, 0.0], [8.5, 16.0]];
const EAST: Triangle = [[8.5, 0.0], [16.0, 8.0], [8.5, 16.0]];
// Shared horizontal edge y = 8.5 through the centres of row 8.
const NORTH: Triangle = [[0.0, 8.5], [8.0, 0.0], [16.0, 8.5]];
const SOUTH: Triangle = [[0.0, 8.5], [16.0, 8.5], [8.0, 16.0]];
// The #1777 square, split along x + y = 16.
const UPPER_LEFT: Triangle = [[0.0, 0.0], [16.0, 0.0], [0.0, 16.0]];
const LOWER_RIGHT: Triangle = [[16.0, 0.0], [16.0, 16.0], [0.0, 16.0]];
// The same square split along x = y.
const UPPER_RIGHT: Triangle = [[0.0, 0.0], [16.0, 0.0], [16.0, 16.0]];
const LOWER_LEFT: Triangle = [[0.0, 0.0], [16.0, 16.0], [0.0, 16.0]];

/// Four triangles meeting at `centre`, covering the whole target.
fn fan(centre: [f32; 2]) -> [Triangle; 4] {
    let [nw, ne, se, sw] = [[0.0, 0.0], [16.0, 0.0], [16.0, 16.0], [0.0, 16.0]];
    [
        [nw, ne, centre],
        [ne, se, centre],
        [se, sw, centre],
        [sw, nw, centre],
    ]
}

#[test]
fn a_vertical_shared_edge_belongs_to_the_triangle_on_its_right() {
    for (west, east) in windings(WEST).into_iter().zip(windings(EAST)) {
        let (west, east) = (mask(west), mask(east));
        for y in 0..SIDE {
            assert!(!covered(&west, 8, y), "west owns (8, {y})");
            assert!(covered(&east, 8, y), "east misses (8, {y})");
        }
    }
}

#[test]
fn a_horizontal_shared_edge_belongs_to_the_triangle_below_it() {
    for (north, south) in windings(NORTH).into_iter().zip(windings(SOUTH)) {
        let (north, south) = (mask(north), mask(south));
        for x in 0..SIDE {
            assert!(!covered(&north, x, 8), "north owns ({x}, 8)");
            assert!(covered(&south, x, 8), "south misses ({x}, 8)");
        }
    }
}

#[test]
fn a_diagonal_shared_edge_belongs_to_the_triangle_it_bounds_on_the_left() {
    // x + y = 16 is the left edge of the lower-right half (#1777).
    for (upper, lower) in windings(UPPER_LEFT).into_iter().zip(windings(LOWER_RIGHT)) {
        let (upper, lower) = (mask(upper), mask(lower));
        for y in 0..SIDE {
            let x = SIDE - 1 - y;
            assert!(!covered(&upper, x, y), "upper-left owns ({x}, {y})");
            assert!(covered(&lower, x, y), "lower-right misses ({x}, {y})");
        }
    }
    // x = y is the left edge of the upper-right half.
    for (upper, lower) in windings(UPPER_RIGHT).into_iter().zip(windings(LOWER_LEFT)) {
        let (upper, lower) = (mask(upper), mask(lower));
        for i in 0..SIDE {
            assert!(covered(&upper, i, i), "upper-right misses ({i}, {i})");
            assert!(!covered(&lower, i, i), "lower-left owns ({i}, {i})");
        }
    }
}

#[test]
fn a_vertex_on_a_pixel_centre_belongs_to_the_one_triangle_with_two_left_edges() {
    // Around (8.5, 8.5) only the east triangle has both edges at the centre
    // on its left side.
    let [north, east, south, west] = fan([8.5, 8.5]);
    for (triangle, owns) in [(north, false), (east, true), (south, false), (west, false)] {
        for winding in windings(triangle) {
            assert_eq!(covered(&mask(winding), 8, 8), owns, "{triangle:?}");
        }
    }
}

#[test]
fn shared_edges_give_every_pixel_exactly_one_owner() {
    assert_partition(
        "vertical-square",
        &[
            [[0.0, 0.0], [8.5, 0.0], [8.5, 16.0]],
            [[0.0, 0.0], [8.5, 16.0], [0.0, 16.0]],
            [[8.5, 0.0], [16.0, 0.0], [16.0, 16.0]],
            [[8.5, 0.0], [16.0, 16.0], [8.5, 16.0]],
        ],
    );
    assert_partition(
        "horizontal-square",
        &[
            [[0.0, 0.0], [16.0, 0.0], [16.0, 8.5]],
            [[0.0, 0.0], [16.0, 8.5], [0.0, 8.5]],
            [[0.0, 8.5], [16.0, 8.5], [16.0, 16.0]],
            [[0.0, 8.5], [16.0, 16.0], [0.0, 16.0]],
        ],
    );
    assert_partition("anti-diagonal", &[UPPER_LEFT, LOWER_RIGHT]);
    assert_partition("diagonal", &[UPPER_RIGHT, LOWER_LEFT]);
    assert_partition("fan on a centre", &fan([8.5, 8.5]));
    assert_partition("fan off a centre", &fan([5.5, 10.5]));
    assert_partition("fan between centres", &fan([8.0, 8.0]));
}
