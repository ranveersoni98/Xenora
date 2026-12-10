// SPDX-License-Identifier: GPL-3.0-or-later

//! M3 production-binary multi-frame test: the independently authored
//! 120-frame guest (`fixtures/pe/phoenix-first-light-120.exe`) runs through
//! the shipped `xenora run` binary on the native Metal backend, and every
//! emitted `--pixels` frame is checked pixel-for-pixel.
//!
//! This complements the Tier-C loader test
//! (`crates/loader/tests/phoenix_first_light.rs`), which injects its own
//! fence/pipeline/presenter backends and so does not exercise production
//! dispatch. Here nothing is injected: the test spawns `CARGO_BIN_EXE_xenora`
//! and parses stdout `frame <seq> width=.. height=.. sha256=.. rgba=..`
//! lines (the protocol implemented in `crates/cli/src/runner.rs`).
//!
//! Exact-pixel oracle, derived from the guest source
//! (`fixtures/pe/phoenix-first-light-120.c`), not from captured output:
//! - `FRAME_COUNT = 120`, `TARGET_SIZE = 64`, `TEX_SIZE = 8` (lines 52-54);
//!   the swapchain and viewport/scissor are 64x64 (lines 260-268, 441-442).
//! - The guest draws one fullscreen triangle with texcoords (0,0), (2,0),
//!   (0,2) (lines 396-404). Under the repository's fullscreen convention
//!   (pixel centre `(x+0.5, y+0.5)` receives `uv = ((x+0.5)/N, (y+0.5)/N)`,
//!   see `crates/loader/tests/graphics_textures.rs` lines 80-83), point
//!   sampling the 8x8 texture maps output pixel `(px, py)` to texel
//!   `(px / 8, py / 8)`.
//! - Per frame `f` (0-based guest loop index, lines 449-457) texel `(x, y)`
//!   is `R = (3f + 24x) & 0xFF`, `G = (5f + 24y) & 0xFF`,
//!   `B = (255 - (2f & 0xFF)) & 0xFF`, `A = 255`.
//! - The sampler is MIN_MAG_MIP_POINT (filter 0) with clamp addressing
//!   (address mode 3; lines 413-419), and pixel-centre texcoords stay
//!   inside [0, 1] in any case.
//!
//! Presented frame `seq` (1-based) therefore has a fully determined 64x64
//! image, asserted exactly for all 120 frames below, together with
//! monotonic sequences, fixed dimensions, sha256 self-consistency
//! (recomputed from the emitted RGBA) and pairwise-distinct hashes. This is
//! synthetic-fixture evidence through the production binary only; it claims
//! no Windows or Xbox hardware agreement.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::{Command, Output};

use sha2::{Digest, Sha256};

const FRAME_COUNT: u64 = 120;
const WIDTH: usize = 64;
const HEIGHT: usize = 64;
const TEX_SIZE: usize = 8;
const FRAME_BYTES: usize = WIDTH * HEIGHT * 4;

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/phoenix-first-light-120.exe")
}

/// Mirror of the M1 `--pixels` helper in `phoenix_d3d12_dxgi_present.rs`:
/// experimental program run, Metal backend, startup report and trace on
/// stderr, Metal validation layers requested, bounded by a 30 s wall clock.
/// No `--max-steps` cap is passed (the wall clock bounds the run), matching
/// the task's invocation; the Tier-C test budgets this guest at 10M steps.
fn run_cli() -> Output {
    Command::new(env!("CARGO_BIN_EXE_xenora"))
        .args(["run", "--experimental", "--pe"])
        .arg(fixture_path())
        .args([
            "--graphics-backend",
            "metal",
            "--pixels",
            "--startup-report",
            "--trace",
            "--wall-seconds",
            "30",
        ])
        .env("MTL_DEBUG_LAYER", "1")
        .env("MTL_SHADER_VALIDATION", "1")
        .output()
        .expect("run phoenix-first-light-120.exe through xenora CLI")
}

/// Texel `(tx, ty)` written by the guest for 0-based loop index `frame`.
fn expected_texel(frame: u32, tx: u32, ty: u32) -> [u8; 4] {
    [
        ((frame * 3 + tx * 24) & 0xFF) as u8,
        ((frame * 5 + ty * 24) & 0xFF) as u8,
        ((255 - ((frame * 2) & 0xFF)) & 0xFF) as u8,
        255,
    ]
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn metal_phoenix_first_light_120_frames_match_derived_pixels_via_production_cli() {
    let output = run_cli();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr:\n{stderr}\nstdout bytes={}",
        output.stdout.len()
    );
    assert!(
        stderr.contains("trace graphics backend=metal frames=120 last_draws=1 width=64 height=64"),
        "{stderr}"
    );
    assert!(stderr.contains(r#""protocol":"complete""#), "{stderr}");
    assert!(stderr.contains(r#""guest_status":0"#), "{stderr}");

    let frame_lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.starts_with("frame "))
        .collect();
    assert_eq!(
        frame_lines.len(),
        FRAME_COUNT as usize,
        "stdout bytes={}",
        stdout.len()
    );

    let mut hashes: HashSet<String> = HashSet::new();
    for (line, sequence) in frame_lines.iter().zip(1..=FRAME_COUNT) {
        let rest = line.strip_prefix("frame ").expect("frame line prefix");
        let (sequence_text, rest) = rest.split_once(' ').expect("frame sequence field");
        assert_eq!(
            sequence_text.parse::<u64>().expect("frame sequence parses"),
            sequence,
            "{line}"
        );
        let rest = rest.strip_prefix("width=").expect("frame width field");
        let (width_text, rest) = rest.split_once(' ').expect("frame width value");
        assert_eq!(
            width_text.parse::<usize>().expect("frame width parses"),
            WIDTH,
            "{line}"
        );
        let rest = rest.strip_prefix("height=").expect("frame height field");
        let (height_text, rest) = rest.split_once(' ').expect("frame height value");
        assert_eq!(
            height_text.parse::<usize>().expect("frame height parses"),
            HEIGHT,
            "{line}"
        );
        let rest = rest.strip_prefix("sha256=").expect("frame sha256 field");
        let (emitted_hash, rest) = rest.split_once(' ').expect("frame sha256 value");
        let hex = rest.strip_prefix("rgba=").expect("frame rgba field");
        assert_eq!(hex.len(), FRAME_BYTES * 2, "{line}");
        let rgba: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|index| {
                u8::from_str_radix(&hex[index..index + 2], 16).expect("frame rgba is lowercase hex")
            })
            .collect();
        assert_eq!(rgba.len(), FRAME_BYTES, "{line}");

        // sha256 self-consistency: the emitted digest matches the RGBA bytes.
        let recomputed = format!("{:x}", Sha256::digest(&rgba));
        assert_eq!(recomputed, emitted_hash, "{line}");
        assert!(
            hashes.insert(emitted_hash.to_owned()),
            "duplicate hash {line}"
        );

        // Exact pixels: present sequence `s` shows guest loop index `s - 1`;
        // output pixel (px, py) samples texel (px / 8, py / 8).
        let frame = (sequence - 1) as u32;
        for py in 0..HEIGHT {
            for px in 0..WIDTH {
                let offset = (py * WIDTH + px) * 4;
                let expected =
                    expected_texel(frame, (px / TEX_SIZE) as u32, (py / TEX_SIZE) as u32);
                assert_eq!(
                    &rgba[offset..offset + 4],
                    &expected[..],
                    "frame {sequence} pixel ({px}, {py})"
                );
            }
        }
    }
    assert_eq!(hashes.len(), FRAME_COUNT as usize);
}
