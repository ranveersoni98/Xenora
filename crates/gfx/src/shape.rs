// SPDX-License-Identifier: GPL-3.0-or-later

//! Vector shapes of a GFx movie: outlines in twips, and the `DefineShape3`
//! writer that fills them with one solid colour.
//!
//! Coordinates are twips (a twentieth of a pixel) with y down, as the SWF
//! format stores them. Every edge carries the same fill style, so a shape
//! made here is one colour; even-odd outlines (holes running the other way
//! to their outer contour) are how the format cuts holes in it.

/// A position in twips (a twentieth of a pixel), y down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

/// One edge of a contour, from where the previous one ended, in points of
/// some kind `P` (twips for a shape).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge<P = Point> {
    Line(P),
    /// A quadratic curve.
    Curve {
        control: P,
        to: P,
    },
}

impl<P: Copy> Edge<P> {
    /// The edge's control and end; a line's control is its end.
    pub fn points(self) -> [P; 2] {
        match self {
            Self::Line(to) => [to, to],
            Self::Curve { control, to } => [control, to],
        }
    }

    /// The same edge with every point moved by `place`.
    pub fn map<Q>(self, place: impl Fn(P) -> Q) -> Edge<Q> {
        match self {
            Self::Line(to) => Edge::Line(place(to)),
            Self::Curve { control, to } => Edge::Curve {
                control: place(control),
                to: place(to),
            },
        }
    }
}

/// One closed outline, in points of some kind `P` (twips for a shape).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contour<P = Point> {
    pub start: P,
    pub edges: Vec<Edge<P>>,
}

impl<P: Copy> Contour<P> {
    /// Its start, then each edge's control and end.
    pub fn points(&self) -> impl Iterator<Item = P> + '_ {
        std::iter::once(self.start).chain(self.edges.iter().flat_map(|edge| edge.points()))
    }

    /// The same outline with every point moved by `place`.
    pub fn map<Q>(&self, place: impl Fn(P) -> Q) -> Contour<Q> {
        Contour {
            start: place(self.start),
            edges: self.edges.iter().map(|edge| edge.map(&place)).collect(),
        }
    }

    /// Whether its last edge ends where it starts. An outline without an
    /// edge is not closed.
    fn closed(&self) -> bool
    where
        P: PartialEq,
    {
        self.edges
            .last()
            .is_some_and(|edge| edge.points()[1] == self.start)
    }
}

/// The body of a `DefineShape3` tag, made by [`shape`]. It carries the id of
/// the shape it defines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShapeBody {
    id: u16,
    bytes: Vec<u8>,
}

impl ShapeBody {
    /// The id the body defines.
    pub fn id(&self) -> u16 {
        self.id
    }

    /// The tag body: the id, the bounds, the styles and the records.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(crate) fn new(id: u16, bytes: Vec<u8>) -> Self {
        Self { id, bytes }
    }
}

/// Bits written most significant first.
struct Bits {
    bytes: Vec<u8>,
    /// Bits still free in the last byte.
    free: u32,
}

impl Bits {
    fn put(&mut self, value: u32, count: u32) {
        for bit in (0..count).rev() {
            if self.free == 0 {
                self.bytes.push(0);
                self.free = 8;
            }
            self.free -= 1;
            if let Some(last) = self.bytes.last_mut() {
                *last |= u8::from((value >> bit) & 1 == 1) << self.free;
            }
        }
    }

    fn signed(&mut self, value: i32, count: u32) {
        self.put(value.cast_unsigned(), count);
    }
}

/// The bits a signed field needs to hold every value: one for zero, and the
/// sign of a negative value counted in.
fn field_bits(values: &[i32]) -> u32 {
    values
        .iter()
        .map(|&value| 33 - (value ^ (value >> 31)).leading_zeros())
        .max()
        .unwrap_or(1)
}

fn delta(from: Point, to: Point) -> Option<[i32; 2]> {
    Some([to.x.checked_sub(from.x)?, to.y.checked_sub(from.y)?])
}

/// A `DefineShape3` body: `contours` filled with one solid colour, holes
/// running the other way to the outer contours. Every edge carries the
/// colour as fill style 0. `None` when a contour does not end where it
/// starts, or a coordinate does not fit the record's fields.
pub fn shape(id: u16, rgba: [u8; 4], contours: &[Contour]) -> Option<ShapeBody> {
    if !contours.iter().all(Contour::closed) {
        return None;
    }
    let points = || contours.iter().flat_map(Contour::points);
    let bounds = [
        points().map(|p| p.x).min().unwrap_or(0),
        points().map(|p| p.x).max().unwrap_or(0),
        points().map(|p| p.y).min().unwrap_or(0),
        points().map(|p| p.y).max().unwrap_or(0),
    ];
    let mut bits = Bits {
        bytes: id.to_le_bytes().to_vec(),
        free: 0,
    };
    let count = field_bits(&bounds);
    if count > WIDEST_FIELD_BITS {
        return None;
    }
    bits.put(count, 5);
    for value in bounds {
        bits.signed(value, count);
    }
    // Byte-aligned from here: one solid fill style, no line styles, then
    // one fill-index bit and no line-index bits.
    bits.free = 0;
    bits.bytes.extend([1, 0]);
    bits.bytes.extend(rgba);
    bits.bytes.extend([0, 0x10]);
    for (index, contour) in contours.iter().enumerate() {
        let first = index == 0;
        bits.put(0, 1);
        bits.put(
            if first {
                FILL_STYLE_0 | MOVE_TO
            } else {
                MOVE_TO
            },
            5,
        );
        let count = field_bits(&[contour.start.x, contour.start.y]);
        bits.put(count, 5);
        bits.signed(contour.start.x, count);
        bits.signed(contour.start.y, count);
        if first {
            bits.put(1, 1);
        }
        let mut at = contour.start;
        for edge in &contour.edges {
            let (line, curve);
            let (straight, deltas, to): (bool, &[i32], Point) = match *edge {
                Edge::Line(to) => {
                    line = delta(at, to)?;
                    if line == [0, 0] {
                        continue;
                    }
                    (true, &line, to)
                }
                Edge::Curve { control, to } => {
                    let ([cx, cy], [x, y]) = (delta(at, control)?, delta(control, to)?);
                    curve = [cx, cy, x, y];
                    (false, &curve, to)
                }
            };
            let count = field_bits(deltas).max(2);
            if count > WIDEST_EDGE_BITS {
                return None;
            }
            // An edge record: straight or curved, the deltas' width less
            // two, and for a straight edge its general form (both deltas).
            bits.put(if straight { 0b11 } else { 0b10 }, 2);
            bits.put(count - 2, 4);
            if straight {
                bits.put(1, 1);
            }
            for &value in deltas {
                bits.signed(value, count);
            }
            at = to;
        }
    }
    // The end record: a non-edge record with no flags.
    bits.put(0, 6);
    Some(ShapeBody::new(id, bits.bytes))
}

/// Style change flags of a shape record.
const MOVE_TO: u32 = 0b00001;
const FILL_STYLE_0: u32 = 0b00010;
/// The widest signed field a shape's bounds or a move can have, bits.
const WIDEST_FIELD_BITS: u32 = 31;
/// The widest signed delta an edge can have, bits (a 4-bit count plus 2).
const WIDEST_EDGE_BITS: u32 = 17;

#[cfg(test)]
mod tests {
    use super::{Contour, Edge, Point, shape};

    fn point(x: i32, y: i32) -> Point {
        Point { x, y }
    }

    fn lines(start: Point, to: &[Point]) -> Contour {
        Contour {
            start,
            edges: to.iter().map(|&to| Edge::Line(to)).collect(),
        }
    }

    /// The flags of each style change record of a written shape, decoded
    /// apart from the writer: after the id, the bounds (`bounds_bytes` of
    /// them) and 8 bytes of styles, records of one fill bit and no line
    /// bits.
    fn record_flags(body: &[u8], bounds_bytes: usize) -> Vec<u32> {
        let mut at = (2 + bounds_bytes + 8) * 8;
        let mut take = |count: usize| {
            let mut value = 0;
            for _ in 0..count {
                value = (value << 1) | u32::from(body[at / 8] >> (7 - at % 8) & 1);
                at += 1;
            }
            value
        };
        let mut found = Vec::new();
        loop {
            if take(1) == 0 {
                let flags = take(5);
                if flags == 0 {
                    return found;
                }
                found.push(flags);
                if flags & 1 != 0 {
                    let width = take(5) as usize;
                    take(2 * width);
                }
                take(usize::from(flags & 2 != 0) + usize::from(flags & 4 != 0));
            } else if take(1) == 1 {
                let width = take(4) as usize + 2;
                let both = take(1) == 1;
                take(if both { 2 * width } else { 1 + width });
            } else {
                let width = take(4) as usize + 2;
                take(4 * width);
            }
        }
    }

    #[test]
    fn a_clockwise_triangle_is_filled_with_style_zero() {
        let triangle = lines(point(0, 0), &[point(20, 0), point(0, 20), point(0, 0)]);

        let body = shape(7, [0xFF; 4], &[triangle]).unwrap();

        assert_eq!(body.id(), 7);
        assert_eq!(
            body.bytes(),
            [
                0x07, 0x00, // the id
                0x30, 0x0A, 0x00, 0xA0, // bounds 0..20 by 0..20 in 6-bit fields
                0x01, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x00,
                0x10, // one solid fill, one fill bit
                0x0C, 0x27, 0x4A, 0x80, 0x69, 0xB1, 0x4D, 0x20, 0x58,
                0x00, // move, three lines, end
            ]
        );
    }

    #[test]
    fn a_curve_is_written_as_a_control_and_an_anchor_delta() {
        let leaf = Contour {
            start: point(10, 10),
            edges: vec![
                Edge::Curve {
                    control: point(30, 10),
                    to: point(30, 30),
                },
                Edge::Line(point(10, 10)),
            ],
        };

        let body = shape(1, [0, 0, 0, 0xFF], &[leaf]).unwrap();

        assert_eq!(
            body.bytes(),
            [
                0x01, 0x00, // the id
                0x31, 0x4F, 0x14, 0xF0, // bounds 10..30 by 10..30 in 6-bit fields
                0x01, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00,
                0x10, // one solid fill, one fill bit
                0x0C, 0xAA, 0x56, 0x45, 0x00, 0x01, 0x4D, 0x36, 0x58,
                0x00, // move, a curve, a line, end
            ]
        );
    }

    #[test]
    fn only_the_first_contour_sets_the_fill_and_every_contour_moves() {
        let triangle = lines(point(0, 0), &[point(0, 20), point(20, 0), point(0, 0)]);
        let outer = lines(
            point(0, 0),
            &[point(0, 40), point(40, 40), point(40, 0), point(0, 0)],
        );
        let hole = lines(
            point(10, 10),
            &[point(30, 10), point(30, 30), point(10, 30), point(10, 10)],
        );

        let triangle = shape(1, [0; 4], &[triangle]).unwrap();
        let ring = shape(2, [0; 4], &[hole, outer]).unwrap();

        // Bounds of 6-bit fields take 4 bytes, of 7-bit fields 5.
        assert_eq!(record_flags(triangle.bytes(), 4), [0b00011]);
        assert_eq!(record_flags(ring.bytes(), 5), [0b00011, 0b00001]);
    }

    #[test]
    fn a_shape_without_contours_is_empty() {
        let body = shape(0x0102, [0, 0, 0, 0xFF], &[]).unwrap();

        assert_eq!(
            body.bytes(),
            [
                0x02, 0x01, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00, 0x10, 0x00
            ]
        );
    }

    #[test]
    fn an_edge_too_long_for_its_record_is_refused() {
        let long = lines(point(0, 0), &[point(1 << 16, 0), point(0, 0)]);
        let far = lines(
            point(i32::MAX, 0),
            &[point(i32::MIN, 0), point(i32::MAX, 0)],
        );

        assert_eq!(shape(1, [0; 4], &[long]), None);
        assert_eq!(shape(1, [0; 4], &[far]), None);
    }

    #[test]
    fn a_contour_that_does_not_end_where_it_starts_is_refused() {
        let open = lines(point(0, 0), &[point(20, 0), point(0, 20)]);
        let empty = lines(point(0, 0), &[]);

        assert_eq!(shape(1, [0; 4], &[open]), None);
        assert_eq!(shape(1, [0; 4], &[empty]), None);
    }

    /// The four bounds fields of a written shape, decoded apart from the
    /// writer: a 5-bit field width, then x min, x max, y min and y max.
    fn bounds(body: &[u8]) -> [i32; 4] {
        let body = &body[2..];
        let width = usize::from(body[0] >> 3);
        let mut at = 5;
        let mut values = [0i32; 4];
        for value in &mut values {
            let mut bits = 0u32;
            for _ in 0..width {
                let bit = (body[at / 8] >> (7 - at % 8)) & 1;
                bits = (bits << 1) | u32::from(bit);
                at += 1;
            }
            let unused = 32 - width.max(1) as u32;
            *value = (bits << unused).cast_signed() >> unused;
        }
        values
    }

    #[test]
    fn a_negative_bound_is_written_in_its_signed_field() {
        let square = lines(
            point(-10, -10),
            &[
                point(-10, 10),
                point(10, 10),
                point(10, -10),
                point(-10, -10),
            ],
        );

        let body = shape(3, [0; 4], &[square]).unwrap();

        assert_eq!(bounds(body.bytes()), [-10, 10, -10, 10]);
    }

    #[test]
    fn an_outline_moves_into_other_points() {
        let contour = lines(point(1, 2), &[point(3, 4), point(1, 2)]);

        let moved = contour.map(|p| [f64::from(p.x) / 2.0, f64::from(p.y)]);

        assert_eq!(moved.start, [0.5, 2.0]);
        assert_eq!(
            moved.edges,
            [Edge::Line([1.5, 4.0]), Edge::Line([0.5, 2.0])]
        );
        assert_eq!(
            moved.points().collect::<Vec<_>>(),
            [[0.5, 2.0], [1.5, 4.0], [1.5, 4.0], [0.5, 2.0], [0.5, 2.0]]
        );
    }
}
