// SPDX-License-Identifier: GPL-3.0-or-later

//! Expected pixels for the V5 scenes, from exact integer edge functions.
//!
//! Vertex positions are given in quarter pixels, so coverage of every pixel
//! centre is decided without floating point. A centre lying on an edge would
//! depend on a rasterisation tie rule, so it is rejected as a fixture defect
//! instead of being guessed. Nothing here calls Xenora's rasteriser.

/// Width and height of every V5 render target.
pub const SIZE: usize = 64;
/// Bytes of one tightly packed RGBA8 frame.
pub const FRAME_BYTES: usize = SIZE * SIZE * 4;

pub type Rgba = [u8; 4];
/// A triangle in quarter-pixel window coordinates, origin top left.
pub type Triangle = [(i64, i64); 3];

/// Triangles A and B of the guest scene (pixel coordinates times four).
pub const A: Triangle = [(17, 25), (233, 41), (49, 221)];
pub const B: Triangle = [(241, 237), (33, 209), (161, 17)];

/// Where a pixel centre lies relative to a triangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    Inside,
    Outside,
    /// On an edge, where the rasteriser's tie rule decides.
    Edge,
}

/// Coverage of the centre of pixel (`x`, `y`). A degenerate triangle covers
/// nothing.
pub fn coverage(triangle: &Triangle, x: usize, y: usize) -> Coverage {
    let (px, py) = (4 * x as i64 + 2, 4 * y as i64 + 2);
    let edge = |a: (i64, i64), b: (i64, i64), p: (i64, i64)| {
        (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0)
    };
    let [a, b, c] = *triangle;
    let area = edge(a, b, c).signum();
    if area == 0 {
        return Coverage::Outside;
    }
    // Signed so that positive means inside, whichever the winding.
    let sides = [(a, b), (b, c), (c, a)].map(|(from, to)| edge(from, to, (px, py)) * area);
    if sides.iter().any(|&side| side < 0) {
        Coverage::Outside
    } else if sides.contains(&0) {
        Coverage::Edge
    } else {
        Coverage::Inside
    }
}

/// Whether the centre of pixel (`x`, `y`) is inside `triangle`, for fixtures
/// built so that no centre lies on an edge.
pub fn covers(triangle: &Triangle, x: usize, y: usize) -> bool {
    match coverage(triangle, x, y) {
        Coverage::Inside => true,
        Coverage::Outside => false,
        Coverage::Edge => panic!("pixel ({x}, {y}) lies on a fixture edge"),
    }
}

/// A frame of `clear` where `shade` returns `None`.
pub fn paint(clear: Rgba, shade: impl Fn(usize, usize) -> Option<Rgba>) -> Vec<u8> {
    (0..SIZE * SIZE)
        .flat_map(|n| shade(n % SIZE, n / SIZE).unwrap_or(clear))
        .collect()
}

/// A flat triangle over a cleared target.
pub fn flat(triangle: &Triangle, color: Rgba, clear: Rgba) -> Vec<u8> {
    paint(clear, |x, y| covers(triangle, x, y).then_some(color))
}

/// The guest's 4 by 4 texture, as its source describes it.
pub fn guest_texel(x: usize, y: usize) -> Rgba {
    let (x, y) = (x as u8, y as u8);
    [x * 80, y * 80, 255 - x * 40 - y * 20, 255]
}

/// A textured triangle whose coordinate is the pixel position over 64. The
/// coordinate at a pixel centre is then `(x + 0.5) / 64`, which point sampling
/// of a 4-texel axis maps to texel `x / 16`, never within 1/32 of a texel
/// boundary.
pub fn textured(triangle: &Triangle, texel: impl Fn(usize, usize) -> Rgba, clear: Rgba) -> Vec<u8> {
    paint(clear, |x, y| {
        covers(triangle, x, y).then(|| texel(x / 16, y / 16))
    })
}

/// The first differing pixel, as text, or `None` when the frames match within
/// `tolerance` per channel.
pub fn difference(actual: &[u8], expected: &[u8], tolerance: u8) -> Option<String> {
    if actual.len() != expected.len() {
        return Some(format!(
            "frame has {} bytes, expected {}",
            actual.len(),
            expected.len()
        ));
    }
    let wrong: Vec<usize> = actual
        .iter()
        .zip(expected)
        .enumerate()
        .filter(|(_, (a, e))| a.abs_diff(**e) > tolerance)
        .map(|(n, _)| n / 4)
        .collect();
    let &first = wrong.first()?;
    let pixel = |bytes: &[u8]| bytes[first * 4..first * 4 + 4].to_vec();
    Some(format!(
        "pixel ({}, {}) is {:?}, expected {:?}; {} channels differ",
        first % SIZE,
        first / SIZE,
        pixel(actual),
        pixel(expected),
        wrong.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_is_independent_of_winding_and_matches_hand_checked_pixels() {
        // Right triangle with legs along the top and left of a 4 x 4 block;
        // the hypotenuse x + y = 4.25 px passes no pixel centre.
        let triangle: Triangle = [(-4, -4), (21, -4), (-4, 21)];
        let reversed: Triangle = [triangle[0], triangle[2], triangle[1]];
        for y in 0..4 {
            for x in 0..4 {
                let inside = x + y <= 3;
                assert_eq!(covers(&triangle, x, y), inside, "({x}, {y})");
                assert_eq!(covers(&reversed, x, y), inside, "({x}, {y})");
            }
        }
    }

    #[test]
    fn the_scene_triangles_have_no_tie_pixels_and_partly_overlap() {
        let (mut only_a, mut only_b, mut both) = (0, 0, 0);
        for y in 0..SIZE {
            for x in 0..SIZE {
                match (covers(&A, x, y), covers(&B, x, y)) {
                    (true, false) => only_a += 1,
                    (false, true) => only_b += 1,
                    (true, true) => both += 1,
                    (false, false) => {}
                }
            }
        }
        assert!(only_a > 100 && only_b > 100 && both > 100);
    }

    #[test]
    fn edge_centres_and_degenerate_triangles_are_reported_as_such() {
        // The hypotenuse x + y = 4 px passes through centres such as (0.5, 3.5).
        let triangle: Triangle = [(0, 0), (16, 0), (0, 16)];
        assert_eq!(coverage(&triangle, 0, 3), Coverage::Edge);
        assert_eq!(coverage(&triangle, 0, 0), Coverage::Inside);
        assert_eq!(coverage(&triangle, 3, 3), Coverage::Outside);
        let line: Triangle = [(0, 0), (8, 8), (16, 16)];
        assert_eq!(coverage(&line, 0, 0), Coverage::Outside);
    }

    #[test]
    fn a_single_wrong_channel_is_reported() {
        let frame = flat(&A, [255, 0, 0, 255], [1, 2, 3, 255]);
        assert_eq!(difference(&frame, &frame, 0), None);
        let mut changed = frame.clone();
        changed[4 * 5 + 1] = changed[4 * 5 + 1].wrapping_add(2);
        let detail = difference(&changed, &frame, 1).expect("a difference");
        assert!(detail.starts_with("pixel (5, 0)"), "{detail}");
        assert_eq!(difference(&changed, &frame, 2), None);
    }
}
