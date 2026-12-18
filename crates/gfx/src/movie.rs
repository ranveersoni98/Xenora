// SPDX-License-Identifier: GPL-3.0-or-later

//! The `GFX` container around a SWF tag stream: its header, tag walker,
//! class table, sprites, shape definitions and shape replacement.
//!
//! Reads an uncompressed movie only. It does not interpret scripts, fonts,
//! bitmaps or placement matrices, and every read is bounds-checked: a tag
//! that runs past its range, a table that is cut short or a placement too
//! short for its fields is refused, never guessed.

use std::collections::HashMap;
use std::ops::Range;

use crate::shape::ShapeBody;

/// Tag codes of the SWF tag stream.
pub(crate) const END: u16 = 0;
pub(crate) const SHOW_FRAME: u16 = 1;
pub(crate) const PLACE_OBJECT: u16 = 4;
pub(crate) const REMOVE_OBJECT: u16 = 5;
pub(crate) const DEFINE_BUTTON: u16 = 7;
pub(crate) const PLACE_OBJECT_2: u16 = 26;
pub(crate) const REMOVE_OBJECT_2: u16 = 28;
pub(crate) const DEFINE_SHAPE_3: u16 = 32;
pub(crate) const DEFINE_BUTTON_2: u16 = 34;
pub(crate) const DEFINE_SPRITE: u16 = 39;
pub(crate) const PLACE_OBJECT_3: u16 = 70;
pub(crate) const SYMBOL_CLASS: u16 = 76;

/// A tag header's length field when the real length follows as a `u32`.
pub(crate) const LONG_TAG: u16 = 0x3F;
/// `PlaceObject2` flags: the placement changes the character at its depth,
/// and it names a character.
const PLACE_MOVES: u8 = 1;
const PLACE_NAMES_CHARACTER: u8 = 2;
/// A `PlaceObject2` flag: the placed character is a mask over deeper ones.
const PLACE_CLIPS: u8 = 0x40;

/// The bytes of a movie's header: `GFX`, a version and the movie's length.
pub const HEADER_BYTES: usize = 8;

/// What one placement tag does at its depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// A character placed at a free depth.
    Place(u16),
    /// A character placed at a free depth as a mask over deeper ones.
    Mask(u16),
    /// The character at the depth replaced by this one.
    Replace(u16),
    /// The character at the depth moved or recoloured.
    Modify,
    /// The character at the depth removed.
    Remove,
    /// A placement this module does not read (`PlaceObject3`).
    Unread,
}

/// A depth of a timeline: deeper characters are drawn first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Depth(pub u16);

/// One placement tag of a timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    /// The frame it is in, counted from 0.
    pub frame: u16,
    pub depth: Depth,
    pub change: Change,
}

/// A sprite and its own timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sprite {
    pub id: u16,
    pub placements: Vec<Placement>,
}

/// One tag of a tag stream: its code, where its header starts and its body.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Tag {
    code: u16,
    start: usize,
    body: Range<usize>,
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// The tags in `range` of `bytes`, up to and including the first end tag.
/// `None` when `range` is out of bounds (including `range.start > range.end`),
/// a tag runs past the range, or no end tag appears in the range.
fn tags(bytes: &[u8], range: Range<usize>) -> Option<Vec<Tag>> {
    if range.start > range.end || range.end > bytes.len() {
        return None;
    }
    let mut found = Vec::new();
    let mut at = range.start;
    let mut ended = false;
    while at < range.end {
        let head = u16_at(bytes, at)?;
        let code = head >> 6;
        let (body, len) = match head & LONG_TAG {
            LONG_TAG => (
                at.checked_add(6)?,
                usize::try_from(u32_at(bytes, at.checked_add(2)?)?).ok()?,
            ),
            short => (at.checked_add(2)?, usize::from(short)),
        };
        let end = body.checked_add(len).filter(|&end| end <= range.end)?;
        found.push(Tag {
            code,
            start: at,
            body: body..end,
        });
        if code == END {
            if body != end {
                return None;
            }
            ended = true;
            break;
        }
        at = end;
    }
    ended.then_some(found)
}

/// The placements among `tags` of `bytes`, frame by frame. `None` when a
/// placement's body is too short for its fields.
fn placements(bytes: &[u8], tags: &[Tag]) -> Option<Vec<Placement>> {
    let mut found = Vec::new();
    let mut frame = 0u16;
    for tag in tags {
        let body = bytes.get(tag.body.clone())?;
        let (depth, change) = match tag.code {
            SHOW_FRAME => {
                frame = frame.saturating_add(1);
                continue;
            }
            // A character, then a depth.
            PLACE_OBJECT => (u16_at(body, 2)?, Change::Place(u16_at(body, 0)?)),
            // Flags, a depth, then the character when the flags name one.
            PLACE_OBJECT_2 => {
                let flags = *body.first()?;
                let moves = flags & PLACE_MOVES != 0;
                let change = match (moves, flags & PLACE_NAMES_CHARACTER != 0) {
                    (false, true) if flags & PLACE_CLIPS != 0 => Change::Mask(u16_at(body, 3)?),
                    (false, true) => Change::Place(u16_at(body, 3)?),
                    (true, true) => Change::Replace(u16_at(body, 3)?),
                    (_, false) => Change::Modify,
                };
                (u16_at(body, 1)?, change)
            }
            // Two bytes of flags, then a depth.
            PLACE_OBJECT_3 => (u16_at(body, 2)?, Change::Unread),
            // A character, then a depth; or the depth alone.
            REMOVE_OBJECT => (u16_at(body, 2)?, Change::Remove),
            REMOVE_OBJECT_2 => (u16_at(body, 0)?, Change::Remove),
            _ => continue,
        };
        found.push(Placement {
            frame,
            depth: Depth(depth),
            change,
        });
    }
    Some(found)
}

/// Whether `header` starts an uncompressed movie `len` bytes long.
pub fn names_movie(header: &[u8; HEADER_BYTES], len: usize) -> bool {
    let [b'G', b'F', b'X', _, length @ ..] = *header else {
        return false;
    };
    usize::try_from(u32::from_le_bytes(length)).is_ok_and(|length| length == len)
}

/// An uncompressed movie with its top-level tags listed.
pub struct Movie<'a> {
    bytes: &'a [u8],
    /// Where the first tag starts, after the header.
    first: usize,
    tags: Vec<Tag>,
    /// How many `DefineShape3` tags define each shape id.
    shape_counts: HashMap<u16, usize>,
}

impl<'a> Movie<'a> {
    /// Lists the tags of `bytes`. `None` when they are not an uncompressed
    /// movie, the length in the header is not theirs, or a tag runs past
    /// the end.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        if !names_movie(bytes.first_chunk()?, bytes.len()) {
            return None;
        }
        // The frame rectangle: a 5-bit field width, then four fields; the
        // frame rate and the frame count follow it.
        let field_bits = usize::from(bytes.get(HEADER_BYTES)? >> 3);
        let first = HEADER_BYTES + (5 + 4 * field_bits).div_ceil(8) + 4;
        let tags = tags(bytes, first..bytes.len())?;
        let mut shape_counts = HashMap::new();
        let shapes = tags.iter().filter(|tag| tag.code == DEFINE_SHAPE_3);
        for id in shapes.filter_map(|tag| u16_at(bytes.get(tag.body.clone())?, 0)) {
            *shape_counts.entry(id).or_insert(0) += 1;
        }
        Some(Self {
            bytes,
            first,
            tags,
            shape_counts,
        })
    }

    fn bodies(&self, code: u16) -> impl Iterator<Item = &'a [u8]> {
        let bytes = self.bytes;
        self.tags
            .iter()
            .filter(move |tag| tag.code == code)
            .filter_map(move |tag| bytes.get(tag.body.clone()))
    }

    /// How many `DefineShape3` tags define each shape id.
    pub fn shape_counts(&self) -> &HashMap<u16, usize> {
        &self.shape_counts
    }

    /// The class name the movie gives each character it exports, without
    /// its NUL: a count, then a character id and a name each. `None` when a
    /// table is cut short.
    pub fn classes(&self) -> Option<Vec<(u16, &'a [u8])>> {
        let mut found = Vec::new();
        for body in self.bodies(SYMBOL_CLASS) {
            found.extend(name_table(body)?);
        }
        Some(found)
    }

    /// Whether the movie defines buttons, whose records place characters
    /// this module does not read.
    pub fn defines_buttons(&self) -> bool {
        self.tags
            .iter()
            .any(|tag| matches!(tag.code, DEFINE_BUTTON | DEFINE_BUTTON_2))
    }

    /// The placements of the movie's own timeline. `None` when one is too
    /// short for its fields.
    pub fn timeline(&self) -> Option<Vec<Placement>> {
        placements(self.bytes, &self.tags)
    }

    /// The movie's sprites: an id, a frame count, then tags of their own.
    /// `None` when a sprite's tags run past its body or a placement is too
    /// short.
    pub fn sprites(&self) -> Option<Vec<Sprite>> {
        self.bodies(DEFINE_SPRITE)
            .map(|body| {
                let own = tags(body, 4..body.len())?;
                Some(Sprite {
                    id: u16_at(body, 0)?,
                    placements: placements(body, &own)?,
                })
            })
            .collect()
    }

    /// A copy of the movie in which each body replaces the shape it names,
    /// and every other byte is as it was. `None` when two bodies name one
    /// shape, or a body names no `DefineShape3` or more than one.
    pub fn replace_shapes(&self, bodies: &[ShapeBody]) -> Option<Vec<u8>> {
        let counts = &self.shape_counts;
        let mut by_id = HashMap::with_capacity(bodies.len());
        for body in bodies {
            if counts.get(&body.id()) != Some(&1) || by_id.insert(body.id(), body).is_some() {
                return None;
            }
        }
        let mut out = Vec::with_capacity(self.bytes.len());
        out.extend(self.bytes.get(..self.first)?);
        for tag in &self.tags {
            let id = (tag.code == DEFINE_SHAPE_3)
                .then(|| u16_at(self.bytes.get(tag.body.clone())?, 0))
                .flatten();
            match id.and_then(|id| by_id.get(&id)) {
                Some(body) => out.extend(tag_bytes(DEFINE_SHAPE_3, body.bytes())?),
                None => out.extend(self.bytes.get(tag.start..tag.body.end)?),
            }
        }
        // Bytes after the end tag are kept as they were.
        if let Some(end) = self.tags.last() {
            out.extend(self.bytes.get(end.body.end..)?);
        }
        let len = u32::try_from(out.len()).ok()?.to_le_bytes();
        out.get_mut(4..8)?.copy_from_slice(&len);
        Some(out)
    }
}

/// A table of a count, then a character id and a NUL-ended name each, as
/// `SymbolClass`, `ExportAssets` and (after their URL) the imports hold
/// them; the names without their NUL. `None` when the table is cut short.
fn name_table(body: &[u8]) -> Option<Vec<(u16, &[u8])>> {
    let mut found = Vec::new();
    let mut rest = body.get(2..)?;
    for _ in 0..u16_at(body, 0)? {
        let id = u16_at(rest, 0)?;
        let named = rest.get(2..)?;
        let end = named.iter().position(|&byte| byte == 0)?;
        found.push((id, named.get(..end)?));
        rest = named.get(end + 1..)?;
    }
    Some(found)
}

/// A whole tag: its header, long when the body needs it, then `body`.
fn tag_bytes(code: u16, body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len() + 6);
    if body.len() < usize::from(LONG_TAG) {
        out.extend(((code << 6) | u16::try_from(body.len()).ok()?).to_le_bytes());
    } else {
        out.extend(((code << 6) | LONG_TAG).to_le_bytes());
        out.extend(u32::try_from(body.len()).ok()?.to_le_bytes());
    }
    out.extend(body);
    Some(out)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        Change, DEFINE_SHAPE_3, DEFINE_SPRITE, Depth, END, Movie, PLACE_OBJECT, PLACE_OBJECT_2,
        PLACE_OBJECT_3, Placement, REMOVE_OBJECT_2, SHOW_FRAME, SYMBOL_CLASS, Tag, names_movie,
        tags,
    };
    use crate::shape::ShapeBody;

    /// `DoABC`, which this slice walks over without reading.
    const DO_ABC: u16 = 82;

    fn tag(code: u16, body: &[u8]) -> Vec<u8> {
        let mut bytes = ((code << 6) | u16::try_from(body.len()).unwrap())
            .to_le_bytes()
            .to_vec();
        bytes.extend(body);
        bytes
    }

    fn long_tag(code: u16, body: &[u8]) -> Vec<u8> {
        let mut bytes = ((code << 6) | 0x3F).to_le_bytes().to_vec();
        bytes.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
        bytes.extend(body);
        bytes
    }

    /// A movie: the magic, a version, the length, a frame rectangle of
    /// 11-bit fields (7 bytes), a rate and a frame count, then the tags.
    fn movie(tags: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = b"GFX\x0b\0\0\0\0".to_vec();
        bytes.extend([11 << 3, 0, 0, 0, 0, 0, 0]);
        bytes.extend([0, 30, 1, 0]);
        bytes.extend(tags.concat());
        let len = u32::try_from(bytes.len()).unwrap().to_le_bytes();
        bytes[4..8].copy_from_slice(&len);
        bytes
    }

    /// A hand-built shape body: its id and two bytes of picture.
    fn body(id: u16, bytes: &[u8]) -> ShapeBody {
        ShapeBody::new(id, bytes.to_vec())
    }

    #[test]
    fn tags_with_short_and_long_headers_are_listed_up_to_the_end_tag() {
        let movie = movie(&[
            tag(DEFINE_SPRITE, &[1, 2, 3, 4]),
            long_tag(DEFINE_SHAPE_3, &[4, 5]),
            tag(END, &[]),
            tag(DEFINE_SPRITE, &[9]),
        ]);

        let parsed = Movie::parse(&movie).unwrap();

        // The first tag starts after 8 header bytes, 7 of the rectangle and 4
        // of the rate and the frame count.
        assert_eq!(parsed.first, 19);
        assert_eq!(
            parsed.tags,
            [
                Tag {
                    code: DEFINE_SPRITE,
                    start: 19,
                    body: 21..25
                },
                Tag {
                    code: DEFINE_SHAPE_3,
                    start: 25,
                    body: 31..33
                },
                Tag {
                    code: END,
                    start: 33,
                    body: 35..35
                },
            ]
        );
    }

    #[test]
    fn a_tag_past_its_range_is_refused() {
        let bytes = tag(DEFINE_SPRITE, &[1, 2, 3]);

        assert_eq!(tags(&bytes, 0..4), None);
        assert_eq!(tags(&bytes, 0..1), None);
        let huge = [0xFF, 0x09, 0xFF, 0xFF, 0xFF, 0xFF];
        assert_eq!(tags(&huge, 0..huge.len()), None);
    }

    #[test]
    fn malformed_end_tags_are_refused() {
        let missing_end = movie(&[tag(DEFINE_SPRITE, &[1, 2, 3, 4])]);
        let end_with_body = movie(&[tag(END, &[0])]);

        assert!(Movie::parse(&missing_end).is_none());
        assert!(Movie::parse(&end_with_body).is_none());
    }

    #[test]
    fn bytes_that_are_no_movie_are_not_parsed() {
        let good = movie(&[tag(END, &[])]);
        let mut compressed = good.clone();
        compressed[..3].copy_from_slice(b"CFX");
        let mut wrong_length = good.clone();
        wrong_length[4] += 1;

        assert!(Movie::parse(&good).is_some());
        assert!(Movie::parse(&compressed).is_none());
        assert!(Movie::parse(&wrong_length).is_none());
        assert!(Movie::parse(b"GFX").is_none());
        assert!(Movie::parse(&[]).is_none());
    }

    #[test]
    fn truncated_movie_and_sprite_headers_are_refused() {
        // 9 bytes: valid magic and header length (9), field_bits = 0 => first tag at 13 > 9.
        let truncated_movie = b"GFX\x0b\x09\x00\x00\x00\x00";
        assert!(Movie::parse(truncated_movie).is_none());

        // DefineSprite with only the 2-byte id and no 2-byte frame count.
        let truncated_sprite = movie(&[tag(DEFINE_SPRITE, &[1, 0]), tag(END, &[])]);
        assert!(Movie::parse(&truncated_sprite).unwrap().sprites().is_none());
    }

    #[test]
    fn a_do_abc_tag_is_walked_over_without_disturbing_the_rest() {
        let table = [&[1, 0, 5, 0][..], b"a.B\0"].concat();
        let plain = movie(&[tag(SYMBOL_CLASS, &table), tag(END, &[])]);
        let with_abc = movie(&[
            tag(DO_ABC, &[0, 0, 0, 0, b'a', 0, 16, 0, 46, 0]),
            tag(SYMBOL_CLASS, &table),
            tag(END, &[]),
        ]);

        let plain = Movie::parse(&plain).unwrap();
        let with_abc = Movie::parse(&with_abc).unwrap();

        assert_eq!(with_abc.classes(), plain.classes());
        assert_eq!(with_abc.shape_counts(), plain.shape_counts());
        assert!(!with_abc.defines_buttons());
    }

    #[test]
    fn classes_are_read_name_by_name_and_a_cut_table_is_refused() {
        let table = [&[2, 0, 5, 0][..], b"first\0", &[6, 0], b"second\0"].concat();
        let more = [&[1, 0, 7, 0][..], b"third\0"].concat();
        let good = movie(&[
            tag(SYMBOL_CLASS, &table),
            tag(SYMBOL_CLASS, &more),
            tag(END, &[]),
        ]);
        let cut = movie(&[tag(SYMBOL_CLASS, &table[..table.len() - 1]), tag(END, &[])]);

        assert_eq!(
            Movie::parse(&good).unwrap().classes(),
            Some(vec![
                (5, &b"first"[..]),
                (6, &b"second"[..]),
                (7, &b"third"[..])
            ])
        );
        assert_eq!(Movie::parse(&cut).unwrap().classes(), None);
    }

    #[test]
    fn shape_definitions_are_counted_by_id() {
        let movie = movie(&[
            tag(DEFINE_SHAPE_3, &[7, 0]),
            tag(DEFINE_SHAPE_3, &[7, 0]),
            tag(DEFINE_SHAPE_3, &[8, 0]),
            tag(DEFINE_SHAPE_3, &[]),
            tag(END, &[]),
        ]);

        assert_eq!(
            Movie::parse(&movie).unwrap().shape_counts(),
            &HashMap::from([(7, 2), (8, 1)])
        );
    }

    #[test]
    fn a_movie_with_a_button_says_so() {
        let plain = movie(&[tag(END, &[])]);
        let with_button = movie(&[tag(34, &[1, 0, 0, 0, 0, 0]), tag(END, &[])]);

        assert!(!Movie::parse(&plain).unwrap().defines_buttons());
        assert!(Movie::parse(&with_button).unwrap().defines_buttons());
    }

    #[test]
    fn a_sprite_lists_what_each_placement_does_frame_by_frame() {
        let own = [
            // Places character 0x0102 at depth 1, with a matrix.
            tag(PLACE_OBJECT_2, &[0b110, 1, 0, 2, 1, 0]),
            // Replaces the character at depth 1 with 0x0003.
            tag(PLACE_OBJECT_2, &[0b011, 1, 0, 3, 0]),
            // Places character 9 at depth 2 as a mask.
            tag(PLACE_OBJECT_2, &[0x46, 2, 0, 9, 0]),
            tag(SHOW_FRAME, &[]),
            // Moves the character at depth 1.
            tag(PLACE_OBJECT_2, &[0b101, 1, 0, 0]),
            tag(REMOVE_OBJECT_2, &[1, 0]),
            tag(PLACE_OBJECT_3, &[0, 0, 4, 0]),
            tag(END, &[]),
        ]
        .concat();
        let sprite = [&[5, 0, 2, 0][..], &own].concat();
        let movie = movie(&[tag(DEFINE_SPRITE, &sprite), tag(END, &[])]);

        let sprites = Movie::parse(&movie).unwrap().sprites();

        let at = |frame, depth, change| Placement {
            frame,
            depth: Depth(depth),
            change,
        };
        assert_eq!(
            sprites,
            Some(vec![super::Sprite {
                id: 5,
                placements: vec![
                    at(0, 1, Change::Place(0x0102)),
                    at(0, 1, Change::Replace(3)),
                    at(0, 2, Change::Mask(9)),
                    at(1, 1, Change::Modify),
                    at(1, 1, Change::Remove),
                    at(1, 4, Change::Unread),
                ],
            }])
        );
    }

    #[test]
    fn a_placement_too_short_for_its_fields_is_refused() {
        // Names a character, but its body ends after the depth.
        let own = [tag(PLACE_OBJECT_2, &[0b10, 1, 0]), tag(END, &[])].concat();
        let sprite = [&[5, 0, 1, 0][..], &own].concat();
        let movie = movie(&[
            tag(DEFINE_SPRITE, &sprite),
            tag(PLACE_OBJECT_2, &[0b10, 1]),
            tag(END, &[]),
        ]);

        let parsed = Movie::parse(&movie).unwrap();

        assert_eq!(parsed.sprites(), None);
        assert_eq!(parsed.timeline(), None);
    }

    #[test]
    fn a_placement_reads_no_character_past_its_own_body() {
        // The placement's body ends before its character. The next tag's
        // header (DefineShape3, length 8) reads as shape 2056.
        let next = tag(DEFINE_SHAPE_3, &[0x08, 0x08, 0, 0, 0, 0, 0, 0]);
        for placement in [tag(PLACE_OBJECT, &[]), tag(PLACE_OBJECT_2, &[0b10, 1, 0])] {
            let own = [placement, next.clone(), tag(END, &[])].concat();
            let sprite = [&[5, 0, 1, 0][..], &own].concat();
            let bytes = movie(&[
                tag(DEFINE_SHAPE_3, &[0x08, 0x08, 0, 0, 0, 0, 0, 0]),
                tag(DEFINE_SPRITE, &sprite),
                tag(END, &[]),
            ]);
            let parsed = Movie::parse(&bytes).unwrap();

            assert_eq!(parsed.sprites(), None);
        }
    }

    #[test]
    fn replacing_a_shape_keeps_every_other_tag_and_fixes_the_length() {
        let sprite = tag(DEFINE_SPRITE, &[1, 0, 1, 0]);
        let kept = tag(DEFINE_SHAPE_3, &[8, 0, 0xAA]);
        let abc = tag(DO_ABC, &[0, 0, 0, 0, b'a', 0]);
        let original = movie(&[
            sprite.clone(),
            tag(DEFINE_SHAPE_3, &[7, 0, 0xAA]),
            abc.clone(),
            kept.clone(),
            tag(END, &[]),
        ]);
        let new = [7, 0, 1, 2, 3, 4, 5];

        let replaced = Movie::parse(&original)
            .unwrap()
            .replace_shapes(&[body(7, &new)])
            .unwrap();

        let expected = movie(&[sprite, tag(DEFINE_SHAPE_3, &new), abc, kept, tag(END, &[])]);
        assert_eq!(replaced, expected);
    }

    #[test]
    fn replacing_no_shape_returns_the_movie_unchanged() {
        let bytes = movie(&[
            tag(DEFINE_SHAPE_3, &[7, 0, 0xAA]),
            tag(END, &[]),
            vec![1, 2, 3],
        ]);

        assert_eq!(
            Movie::parse(&bytes).unwrap().replace_shapes(&[]),
            Some(bytes)
        );
    }

    #[test]
    fn a_body_that_names_no_shape_once_is_refused() {
        let twice = movie(&[
            tag(DEFINE_SHAPE_3, &[7, 0]),
            tag(DEFINE_SHAPE_3, &[7, 0]),
            tag(END, &[]),
        ]);
        let once = movie(&[tag(DEFINE_SHAPE_3, &[7, 0]), tag(END, &[])]);

        let twice = Movie::parse(&twice).unwrap();
        let once = Movie::parse(&once).unwrap();

        assert_eq!(twice.replace_shapes(&[body(7, &[7, 0])]), None);
        assert_eq!(once.replace_shapes(&[body(8, &[8, 0])]), None);
        assert_eq!(
            once.replace_shapes(&[body(7, &[7, 0, 1]), body(7, &[7, 0, 2])]),
            None
        );
    }

    #[test]
    fn a_header_names_a_movie_of_its_own_length() {
        let header = *b"GFX\x0b\x20\0\0\0";

        assert!(names_movie(&header, 32));
        assert!(!names_movie(&header, 31));
        assert!(!names_movie(b"CFX\x0b\x20\0\0\0", 32));
    }
}
