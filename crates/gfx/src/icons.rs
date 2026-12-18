// SPDX-License-Identifier: GPL-3.0-or-later

//! Recognition of the title's icon movie: the GFx movie whose class table
//! exports each gamepad icon as `platform_xbsx.input_icons.Main_Button_<n>`,
//! with each icon a sprite of shapes it alone draws.
//!
//! The gate fails closed. A movie is the icon movie only when its class
//! table names at least [`FEWEST_ICONS`] known icons including all four face
//! buttons, and at least that many of its sprites are still frames of two or
//! more shapes. A movie that looks like it but cannot be read (a button tag,
//! an unread placement, a cut table) is refused rather than half-read.

use std::collections::{HashMap, HashSet};

use crate::movie::{Change, Movie, Placement, Sprite};

/// The start of the class name of each icon of the title's icon movie; the
/// icon number follows it.
pub const ICON_CLASS: &[u8] = b"platform_xbsx.input_icons.Main_Button_";

/// A gamepad control an icon can picture.
///
/// This is the subset of pad controls the icon table names, kept here so
/// the format reader depends on no input crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PadControl {
    Up,
    Down,
    Left,
    Right,
    LeftStickUp,
    LeftStickLeft,
    LeftStickDown,
    LeftStickRight,
    LeftStick,
    RightStickUp,
    RightStickLeft,
    RightStickDown,
    RightStickRight,
    RightStick,
    A,
    B,
    X,
    Y,
    LeftShoulder,
    LeftTrigger,
    RightShoulder,
    RightTrigger,
    Menu,
    View,
}

/// The icon numbers and the gamepad controls each one pictures: the
/// numbers in the class names of the icon movie's sprites, matched to the
/// pictures the title's own icons show.
pub const ICONS: &[(u32, &[PadControl])] = {
    use PadControl as C;
    const LEFT: &[PadControl] = &[
        C::LeftStickUp,
        C::LeftStickLeft,
        C::LeftStickDown,
        C::LeftStickRight,
    ];
    const RIGHT: &[PadControl] = &[
        C::RightStickUp,
        C::RightStickLeft,
        C::RightStickDown,
        C::RightStickRight,
    ];
    const PAD: &[PadControl] = &[C::Up, C::Down, C::Left, C::Right];
    &[
        (4, &[C::Up]),
        (5, &[C::Down]),
        (6, &[C::Left]),
        (7, &[C::Right]),
        (8, PAD),
        (9, PAD),
        (10, &[C::Up, C::Down]),
        (11, &[C::Left, C::Right]),
        (12, &[C::LeftStickUp]),
        (13, &[C::LeftStickDown]),
        (14, &[C::LeftStickLeft]),
        (15, &[C::LeftStickRight]),
        (16, &[C::LeftStick]),
        (17, LEFT),
        (18, &[C::LeftStickUp, C::LeftStickDown]),
        (19, &[C::LeftStickLeft, C::LeftStickRight]),
        (20, LEFT),
        (21, &[C::RightStickUp]),
        (22, &[C::RightStickDown]),
        (23, &[C::RightStickLeft]),
        (24, &[C::RightStickRight]),
        (25, &[C::RightStick]),
        (26, RIGHT),
        (27, &[C::RightStickUp, C::RightStickDown]),
        (28, &[C::RightStickLeft, C::RightStickRight]),
        (29, RIGHT),
        (30, &[C::A]),
        (31, &[C::B]),
        (32, &[C::X]),
        (33, &[C::Y]),
        (34, &[C::LeftShoulder]),
        (35, &[C::LeftTrigger]),
        (36, &[C::RightShoulder]),
        (37, &[C::RightTrigger]),
        (38, &[C::Menu]),
        (39, &[C::View]),
        (58, LEFT),
        (59, RIGHT),
    ]
};

/// A movie with fewer icons than this is not the icon movie.
pub const FEWEST_ICONS: usize = 20;

/// Controls whose icons the icon movie has besides.
const FACE_BUTTONS: [PadControl; 4] = [PadControl::A, PadControl::B, PadControl::X, PadControl::Y];

/// The icon number a class name ends in, after its last `_`.
pub fn icon_number(name: &[u8]) -> Option<u32> {
    let digits = name.get(name.iter().rposition(|&byte| byte == b'_')? + 1..)?;
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// The class name of icon `number` in the title's icon movie.
pub fn icon_class(number: u32) -> Vec<u8> {
    let mut class = ICON_CLASS.to_vec();
    class.extend(number.to_string().bytes());
    class
}

/// The controls an icon number pictures.
pub fn controls(number: u32) -> Option<&'static [PadControl]> {
    ICONS
        .iter()
        .find(|(known, _)| *known == number)
        .map(|(_, controls)| *controls)
}

/// Why a movie was not read as the icon movie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It is not the icon movie.
    NotIconMovie,
    /// It is the icon movie, but it places something this module cannot read.
    Unreadable,
}

/// The icon movie, read: the movie, and each icon that may be drawn anew,
/// as its number and its shapes back to front. An icon is left out when a
/// shape of it is drawn elsewhere too, or is not one shape of the movie.
pub struct Icons<'a> {
    pub movie: Movie<'a>,
    pub icons: Vec<(u32, Vec<u16>)>,
}

/// Reads `movie` as the icon movie.
pub fn read_icons(movie: &[u8]) -> Result<Icons<'_>, Refusal> {
    let movie = Movie::parse(movie).ok_or(Refusal::NotIconMovie)?;
    // The class table first: it alone tells most movies apart. The first
    // class of each known number names that icon's sprite.
    let mut numbers = HashSet::new();
    let mut wanted: HashMap<u16, u32> = HashMap::new();
    for (sprite, name) in movie.classes().ok_or(Refusal::NotIconMovie)? {
        let Some(number) = name
            .strip_prefix(ICON_CLASS)
            .and_then(|_| icon_number(name))
            .filter(|&number| controls(number).is_some())
        else {
            continue;
        };
        if numbers.insert(number) {
            wanted.entry(sprite).or_insert(number);
        }
    }
    let has_icon = |button: PadControl| {
        ICONS.iter().any(|&(number, controls)| {
            controls.len() == 1 && controls[0] == button && numbers.contains(&number)
        })
    };
    if numbers.len() < FEWEST_ICONS || !FACE_BUTTONS.into_iter().all(has_icon) {
        return Err(Refusal::NotIconMovie);
    }
    if movie.defines_buttons() {
        return Err(Refusal::Unreadable);
    }
    let sprites = movie.sprites().ok_or(Refusal::Unreadable)?;
    let timeline = movie.timeline().ok_or(Refusal::Unreadable)?;
    let uses = uses(&sprites, &timeline).ok_or(Refusal::Unreadable)?;
    let mut icons: Vec<(u32, Vec<u16>)> = sprites
        .iter()
        .filter_map(|sprite| Some((wanted.remove(&sprite.id)?, still_shapes(sprite)?)))
        .collect();
    if icons.iter().filter(|(_, shapes)| shapes.len() >= 2).count() < FEWEST_ICONS {
        return Err(Refusal::NotIconMovie);
    }
    let definitions = movie.shape_counts();
    icons.retain(|(_, shapes)| {
        shapes
            .iter()
            .all(|shape| uses.get(shape) == Some(&1) && definitions.get(shape) == Some(&1))
    });
    Ok(Icons { movie, icons })
}

/// The shapes a sprite places, back to front, when it is one still frame of
/// placements; `None` when it changes over time or masks.
fn still_shapes(sprite: &Sprite) -> Option<Vec<u16>> {
    let mut placed: Vec<(crate::movie::Depth, u16)> = sprite
        .placements
        .iter()
        .map(|placement| match placement.change {
            Change::Place(character) if placement.frame == 0 => Some((placement.depth, character)),
            Change::Place(_)
            | Change::Mask(_)
            | Change::Replace(_)
            | Change::Modify
            | Change::Remove
            | Change::Unread => None,
        })
        .collect::<Option<_>>()?;
    placed.sort_unstable();
    if placed.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return None;
    }
    Some(placed.into_iter().map(|(_, shape)| shape).collect())
}

/// How many times each character is placed, anywhere in a movie. `None`
/// when a placement does not say what it places.
fn uses(sprites: &[Sprite], timeline: &[Placement]) -> Option<HashMap<u16, u32>> {
    let mut uses = HashMap::new();
    let placements = sprites
        .iter()
        .flat_map(|sprite| &sprite.placements)
        .chain(timeline);
    for placement in placements {
        match placement.change {
            Change::Place(character) | Change::Mask(character) | Change::Replace(character) => {
                *uses.entry(character).or_insert(0) += 1;
            }
            Change::Modify | Change::Remove => {}
            Change::Unread => return None,
        }
    }
    Some(uses)
}

#[cfg(test)]
mod tests {
    use super::{ICONS, Icons, PadControl, Refusal, controls, icon_class, icon_number, read_icons};

    const END: u16 = 0;
    const SHOW_FRAME: u16 = 1;
    const PLACE_OBJECT_2: u16 = 26;
    const DEFINE_SHAPE_3: u16 = 32;
    const DEFINE_BUTTON_2: u16 = 34;
    const DEFINE_SPRITE: u16 = 39;
    const PLACE_OBJECT_3: u16 = 70;
    const SYMBOL_CLASS: u16 = 76;
    /// `DoABC`, which this slice walks over without reading.
    const DO_ABC: u16 = 82;
    /// The first sprite id the fixtures give.
    const FIRST_SPRITE: u16 = 60_000;

    fn tag(code: u16, body: &[u8]) -> Vec<u8> {
        let mut bytes = ((code << 6) | 0x3F).to_le_bytes().to_vec();
        bytes.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
        bytes.extend(body);
        bytes
    }

    /// A placement of `shape` at `depth`, with a matrix.
    fn place(depth: u16, shape: u16) -> Vec<u8> {
        let mut body = vec![0b110];
        body.extend(depth.to_le_bytes());
        body.extend(shape.to_le_bytes());
        tag(PLACE_OBJECT_2, &body)
    }

    /// A placement of `shape` at `depth` as a mask over deeper ones.
    fn mask(depth: u16, shape: u16) -> Vec<u8> {
        let mut body = vec![0x46];
        body.extend(depth.to_le_bytes());
        body.extend(shape.to_le_bytes());
        tag(PLACE_OBJECT_2, &body)
    }

    /// The body a hand-built movie gives the shape `id`.
    fn picture(id: u16) -> Vec<u8> {
        [id.to_le_bytes(), [0xAB, 0xCD]].concat()
    }

    /// The parts of a movie, for a test to change before it is built.
    struct Parts {
        shapes: Vec<u16>,
        sprites: Vec<(u16, Vec<Vec<u8>>)>,
        classes: Vec<(u16, String)>,
        abc: Vec<u8>,
    }

    impl Parts {
        /// A movie of `shapes`, then sprites of their own tags, then a
        /// `DoABC` tag when `abc` is set, a class table and the end tag.
        fn movie(&self) -> Vec<u8> {
            let mut bytes = b"GFX\x0b\0\0\0\0\0\0\x1e\x01\0".to_vec();
            for &shape in &self.shapes {
                bytes.extend(tag(DEFINE_SHAPE_3, &picture(shape)));
            }
            for (id, own) in &self.sprites {
                let mut body = [id.to_le_bytes(), [0, 0]].concat();
                body.extend(own.concat());
                body.extend(tag(END, &[]));
                bytes.extend(tag(DEFINE_SPRITE, &body));
            }
            if !self.abc.is_empty() {
                bytes.extend(tag(DO_ABC, &self.abc));
            }
            let mut table = u16::try_from(self.classes.len())
                .unwrap()
                .to_le_bytes()
                .to_vec();
            for (id, name) in &self.classes {
                table.extend(id.to_le_bytes());
                table.extend(name.bytes());
                table.push(0);
            }
            bytes.extend(tag(SYMBOL_CLASS, &table));
            bytes.extend(tag(END, &[]));
            let len = u32::try_from(bytes.len()).unwrap().to_le_bytes();
            bytes[4..8].copy_from_slice(&len);
            bytes
        }
    }

    /// The parts of a movie of `icons`, each a sprite placing its shapes at
    /// depths 1, 2 and so on, with a class named for its number.
    fn parts(icons: &[(u32, Vec<u16>)]) -> Parts {
        let mut shapes: Vec<u16> = icons
            .iter()
            .flat_map(|(_, shapes)| shapes.clone())
            .collect();
        shapes.sort_unstable();
        shapes.dedup();
        let sprite = |index: usize| FIRST_SPRITE + u16::try_from(index).unwrap();
        let sprites = icons
            .iter()
            .enumerate()
            .map(|(index, (_, shapes))| {
                let placed = (1..).zip(shapes).map(|(depth, &shape)| place(depth, shape));
                (sprite(index), placed.collect())
            })
            .collect();
        let classes = icons
            .iter()
            .enumerate()
            .map(|(index, (number, _))| {
                (
                    sprite(index),
                    String::from_utf8(icon_class(*number)).unwrap(),
                )
            })
            .collect();
        Parts {
            shapes,
            sprites,
            classes,
            abc: Vec::new(),
        }
    }

    fn icon_movie(icons: &[(u32, Vec<u16>)]) -> Vec<u8> {
        parts(icons).movie()
    }

    /// Every known icon with three shapes of its own, placed back to front:
    /// 100 times its number, and the two after it.
    fn known_icons() -> Vec<(u32, Vec<u16>)> {
        ICONS
            .iter()
            .map(|&(number, _)| {
                let first = 100 * u16::try_from(number).unwrap();
                (number, vec![first, first + 1, first + 2])
            })
            .collect()
    }

    fn numbers(icons: &Icons) -> Vec<u32> {
        icons.icons.iter().map(|(number, _)| *number).collect()
    }

    #[test]
    fn every_known_icon_is_read() {
        let movie = icon_movie(&known_icons());
        let read = read_icons(&movie).unwrap();

        assert_eq!(ICONS.len(), 38);
        assert_eq!(read.icons, known_icons());
    }

    #[test]
    fn a_movie_with_few_known_icons_is_not_the_icon_movie() {
        // 19 known numbers, the face buttons among them.
        let mut icons = known_icons();
        icons.retain(|&(number, _)| number >= 21);
        icons.truncate(19);
        icons.push((3, vec![1, 2]));

        assert_eq!(
            read_icons(&icon_movie(&icons)).err(),
            Some(Refusal::NotIconMovie)
        );
    }

    #[test]
    fn a_movie_with_few_icons_of_two_shapes_is_not_the_icon_movie() {
        // Every number is known, but each icon is a single shape.
        let icons: Vec<(u32, Vec<u16>)> = known_icons()
            .into_iter()
            .map(|(number, shapes)| (number, shapes[..1].to_vec()))
            .collect();

        assert_eq!(
            read_icons(&icon_movie(&icons)).err(),
            Some(Refusal::NotIconMovie)
        );
    }

    #[test]
    fn a_movie_without_the_face_buttons_is_not_the_icon_movie() {
        let mut icons = known_icons();
        icons.retain(|&(number, _)| number != 33);

        assert_eq!(
            read_icons(&icon_movie(&icons)).err(),
            Some(Refusal::NotIconMovie)
        );
    }

    #[test]
    fn a_movie_with_a_button_is_refused_as_unreadable() {
        // A button's records name characters too.
        let button = tag(DEFINE_BUTTON_2, &[1, 0, 0, 0, 0, 0]);
        let mut bytes = icon_movie(&known_icons());
        bytes.splice(13..13, button);
        let len = u32::try_from(bytes.len()).unwrap().to_le_bytes();
        bytes[4..8].copy_from_slice(&len);

        assert_eq!(read_icons(&bytes).err(), Some(Refusal::Unreadable));
    }

    #[test]
    fn an_icon_that_shares_a_shape_with_any_sprite_is_left_out() {
        let mut parts = parts(&known_icons());
        // A sprite with no class draws icon 4's back shape too.
        parts.sprites.push((100, vec![place(1, 400)]));

        let movie = parts.movie();
        let read = read_icons(&movie).unwrap();

        assert_eq!(read.icons.len(), ICONS.len() - 1);
        assert!(!numbers(&read).contains(&4));
    }

    #[test]
    fn an_icon_placing_something_other_than_a_shape_is_left_out() {
        let mut parts = parts(&known_icons());
        // Icon 4's label is no shape of the movie.
        parts.shapes.retain(|&shape| shape != 401);

        let movie = parts.movie();
        let read = read_icons(&movie).unwrap();

        assert_eq!(read.icons.len(), ICONS.len() - 1);
        assert!(!numbers(&read).contains(&4));
    }

    #[test]
    fn an_icon_whose_shape_is_defined_twice_is_left_out() {
        let mut parts = parts(&known_icons());
        parts.shapes.push(400);

        let movie = parts.movie();
        let read = read_icons(&movie).unwrap();

        assert_eq!(read.icons.len(), ICONS.len() - 1);
        assert!(!numbers(&read).contains(&4));
    }

    #[test]
    fn an_icon_with_a_mask_is_left_out() {
        let mut parts = parts(&known_icons());
        parts.sprites[0].1[2] = mask(3, 402);

        let movie = parts.movie();
        let read = read_icons(&movie).unwrap();

        assert_eq!(read.icons.len(), ICONS.len() - 1);
        assert!(!numbers(&read).contains(&4));
    }

    #[test]
    fn an_icon_that_changes_over_frames_is_left_out() {
        let mut parts = parts(&known_icons());
        // Icon 4 places its last shape in a second frame.
        parts.sprites[0].1.insert(2, tag(SHOW_FRAME, &[]));

        let movie = parts.movie();
        let read = read_icons(&movie).unwrap();

        assert_eq!(read.icons.len(), ICONS.len() - 1);
        assert!(!numbers(&read).contains(&4));
    }

    #[test]
    fn a_placement_that_cannot_be_read_is_unreadable() {
        let mut parts = parts(&known_icons());
        parts
            .sprites
            .push((100, vec![tag(PLACE_OBJECT_3, &[0, 0, 1, 0])]));

        assert_eq!(read_icons(&parts.movie()).err(), Some(Refusal::Unreadable));
    }

    #[test]
    fn the_shapes_of_an_icon_are_ordered_by_depth() {
        let mut parts = parts(&known_icons());
        // Icon 4 places its shapes in id order, at depths 3, 2 and 1.
        parts.sprites[0].1 = (1..=3)
            .rev()
            .zip([400, 401, 402])
            .map(|(depth, shape)| place(depth, shape))
            .collect();

        let movie = parts.movie();
        let read = read_icons(&movie).unwrap();

        assert_eq!(read.icons[0], (4, vec![402, 401, 400]));
    }

    #[test]
    fn a_second_class_with_a_number_is_ignored() {
        let mut icons = known_icons();
        icons.push((30, vec![1, 2]));

        let movie = icon_movie(&icons);
        let read = read_icons(&movie).unwrap();

        assert_eq!(
            read.icons
                .iter()
                .filter(|(number, _)| *number == 30)
                .count(),
            1
        );
        assert_eq!(
            read.icons
                .iter()
                .find(|(number, _)| *number == 30)
                .unwrap()
                .1,
            vec![3000, 3001, 3002]
        );
    }

    #[test]
    fn a_class_outside_the_icon_pattern_is_ignored() {
        let mut parts = parts(&known_icons());
        let at = parts
            .classes
            .iter()
            .position(|(_, name)| name.ends_with("_4"))
            .unwrap();
        parts.classes[at].1 = "other.input_icons.Main_Button_4".to_owned();

        let movie = parts.movie();
        let read = read_icons(&movie).unwrap();

        assert!(!numbers(&read).contains(&4));
        assert_eq!(read.icons.len(), ICONS.len() - 1);
    }

    #[test]
    fn many_unrelated_classes_and_sprites_change_nothing() {
        let mut parts = parts(&known_icons());
        for id in 1..=1_000u16 {
            parts.classes.push((id, "extra_4".to_owned()));
            parts.sprites.push((id, Vec::new()));
        }

        let movie = parts.movie();
        let read = read_icons(&movie).unwrap();

        assert_eq!(read.icons, known_icons());
    }

    #[test]
    fn a_do_abc_tag_does_not_change_recognition() {
        let mut parts = parts(&known_icons());
        parts.abc = vec![0, 0, 0, 0, b'a', 0, 16, 0, 46, 0];

        let movie = parts.movie();
        let read = read_icons(&movie).unwrap();

        assert_eq!(read.icons, known_icons());
    }

    #[test]
    fn a_cut_class_table_is_not_the_icon_movie() {
        let mut bytes = b"GFX\x0b\0\0\0\0\0\0\x1e\x01\0".to_vec();
        // One entry, a sprite id and a name without its NUL.
        bytes.extend(tag(SYMBOL_CLASS, &[1, 0, 5, 0, b'x']));
        bytes.extend(tag(END, &[]));
        let len = u32::try_from(bytes.len()).unwrap().to_le_bytes();
        bytes[4..8].copy_from_slice(&len);

        assert_eq!(read_icons(&bytes).err(), Some(Refusal::NotIconMovie));
    }

    #[test]
    fn bytes_that_are_no_movie_are_not_icons() {
        assert_eq!(read_icons(b"GFX").err(), Some(Refusal::NotIconMovie));
        assert_eq!(read_icons(&[]).err(), Some(Refusal::NotIconMovie));
        let mut compressed = icon_movie(&known_icons());
        compressed[..3].copy_from_slice(b"CFX");
        assert_eq!(read_icons(&compressed).err(), Some(Refusal::NotIconMovie));
    }

    #[test]
    fn icon_numbers_come_after_the_last_underscore() {
        assert_eq!(icon_number(b"icon_12"), Some(12));
        assert_eq!(icon_number(b"a_b_7"), Some(7));
        assert_eq!(icon_number(b"Main_Button_004"), Some(4));
        assert_eq!(icon_number(b"7"), None);
        assert_eq!(icon_number(b"icon_"), None);
        assert_eq!(icon_number(b"icon_1a"), None);
        assert_eq!(icon_number(b""), None);
        assert_eq!(icon_number(b"icon_99999999999"), None);
    }

    #[test]
    fn an_icon_class_is_the_pattern_and_the_number() {
        assert_eq!(icon_class(30), b"platform_xbsx.input_icons.Main_Button_30");
    }

    #[test]
    fn the_table_names_the_face_buttons() {
        assert_eq!(controls(30), Some(&[PadControl::A][..]));
        assert_eq!(controls(31), Some(&[PadControl::B][..]));
        assert_eq!(controls(32), Some(&[PadControl::X][..]));
        assert_eq!(controls(33), Some(&[PadControl::Y][..]));
        assert_eq!(controls(3), None);
    }
}
