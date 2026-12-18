// SPDX-License-Identifier: GPL-3.0-or-later

//! Scaleform GFx movies: the `GFX` container around a SWF tag stream.
//!
//! [`movie`] reads an uncompressed movie's tags, classes, sprites and shape
//! definitions, and builds a copy of a movie with some of its shapes
//! replaced. [`shape`] models vector outlines and writes `DefineShape3`
//! bodies filled with one solid colour. [`icons`] recognises the title's
//! icon movie: the sprites it exports as `platform_xbsx.input_icons.
//! Main_Button_<n>`, each a still frame of shapes of its own.
//!
//! The crate reads neither compressed (`CFX`) movies nor scripts, fonts,
//! bitmaps or placement matrices, and it never guesses: unreadable input is
//! refused rather than half-read.

pub mod icons;
pub mod movie;
pub mod shape;

pub use icons::{
    ICON_CLASS, ICONS, Icons, PadControl, Refusal, controls, icon_class, icon_number, read_icons,
};
pub use movie::{Change, Depth, Movie, Placement, Sprite};
pub use shape::{Contour, Edge, Point, ShapeBody, shape};
