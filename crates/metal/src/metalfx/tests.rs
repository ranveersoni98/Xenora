// SPDX-License-Identifier: GPL-3.0-or-later

//! Unit tests for the MetalFX present-path stages.

use std::cell::Cell;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use objc2::Message;
use objc2_metal::{MTLPixelFormat, MTLStorageMode, MTLTextureUsage};

use crate::presentation::{
    MAX_PRESENT_DIMENSION, PresentationPostProcessor, PresentationStageDesc,
};

use super::*;

fn stage(source: (usize, usize), target: (usize, usize)) -> PresentationStageDesc {
    PresentationStageDesc {
        source_extent: source,
        target_extent: target,
        viewport: (0, 0, target.0, target.1),
        filter: crate::presentation::UpscaleFilter::Bilinear,
        sequence: 1,
        temporal_jitter: [0.0, 0.0],
        delta_time_ns: 0,
    }
}

#[test]
fn metalfx_mode_parse_values() {
    assert_eq!(MetalFxMode::parse("off").unwrap(), MetalFxMode::Off);
    assert_eq!(MetalFxMode::parse("").unwrap(), MetalFxMode::Off);
    assert_eq!(MetalFxMode::parse("  ").unwrap(), MetalFxMode::Off);
    assert_eq!(
        MetalFxMode::parse("temporal").unwrap(),
        MetalFxMode::Temporal
    );
    assert_eq!(
        MetalFxMode::parse("interpolation").unwrap(),
        MetalFxMode::Interpolation
    );
    assert_eq!(MetalFxMode::parse("spatial").unwrap(), MetalFxMode::Spatial);
    assert!(MetalFxMode::parse("on").is_err());
    assert_eq!(MetalFxMode::Spatial.name(), "spatial");
    assert!(MetalFxMode::Spatial.is_spatial());
    assert!(!MetalFxMode::Spatial.is_temporal());
    assert_eq!(MetalFxMode::Temporal.name(), "temporal");
    assert_eq!(MetalFxMode::Interpolation.name(), "interpolation");
    assert_eq!(MetalFxMode::default(), MetalFxMode::Off);
}

#[test]
fn metalfx_mode_from_env_value() {
    assert_eq!(mode_from_env_value(None).unwrap(), MetalFxMode::Off);
    assert_eq!(mode_from_env_value(Some("")).unwrap(), MetalFxMode::Off);
    assert_eq!(
        mode_from_env_value(Some("spatial")).unwrap(),
        MetalFxMode::Spatial
    );
    assert_eq!(
        mode_from_env_value(Some("temporal")).unwrap(),
        MetalFxMode::Temporal
    );
    assert!(mode_from_env_value(Some("banana")).is_err());
}

#[test]
fn metalfx_spatial_config_rejects_downscales_and_bad_extents() {
    let upscale = MetalFxSpatialConfig::new((1280, 720), (1920, 1080));
    assert_eq!(metalfx_spatial_config_rejection(&upscale), None);
    // Equal extents refuse (`not-an-upscale`), matching the Swift
    // stage: a same-size scaler pass is wasted work next to the
    // conventional quad.
    let same = MetalFxSpatialConfig::new((1280, 720), (1280, 720));
    assert_eq!(
        metalfx_spatial_config_rejection(&same),
        Some("not-an-upscale")
    );
    // One axis equal, the other enlarged also engages.
    let mixed = MetalFxSpatialConfig::new((1280, 720), (1280, 1080));
    assert_eq!(metalfx_spatial_config_rejection(&mixed), None);
    let downscale = MetalFxSpatialConfig::new((1920, 1080), (1280, 720));
    assert_eq!(
        metalfx_spatial_config_rejection(&downscale),
        Some("not-an-upscale")
    );
    let zero = MetalFxSpatialConfig::new((0, 720), (1920, 1080));
    assert_eq!(
        metalfx_spatial_config_rejection(&zero),
        Some("invalid-extent")
    );
    let huge = MetalFxSpatialConfig::new((1280, 720), (MAX_PRESENT_DIMENSION + 1, 1080));
    assert_eq!(
        metalfx_spatial_config_rejection(&huge),
        Some("invalid-extent")
    );
    assert_eq!(upscale.input_format, MTLPixelFormat::RGBA8Unorm);
    assert_eq!(upscale.output_format, MTLPixelFormat::RGBA8Unorm);
}

#[test]
fn metalfx_spatial_picture_in_buffer_geometry_validates_content_rect() {
    // larp-amd #622 geometry: a 2560x1440 picture inside a
    // 3840x2160 presented buffer, upscaled to the 3840x2160
    // destination, is a real upscale (judged content -> output),
    // even though output equals the buffer extent.
    let in_buffer =
        MetalFxSpatialConfig::new_with_input_content((3840, 2160), (2560, 1440), (3840, 2160));
    assert_eq!(metalfx_spatial_config_rejection(&in_buffer), None);
    // The validated content for the matching presented texture
    // is the picture rect, not the whole buffer.
    assert_eq!(
        metalfx_spatial_input_content(&in_buffer, (3840, 2160)),
        Some((2560, 1440))
    );
    // A presented texture that is not the descriptor buffer
    // extent (stale-size scaler) never validates.
    assert_eq!(
        metalfx_spatial_input_content(&in_buffer, (2560, 1440)),
        None
    );
    assert_eq!(
        metalfx_spatial_input_content(&in_buffer, (1920, 1080)),
        None
    );
    // Picture larger than its buffer, empty picture, and
    // picture == output all refuse with stable reasons.
    let too_big =
        MetalFxSpatialConfig::new_with_input_content((2560, 1440), (3840, 2160), (3840, 2160));
    assert_eq!(
        metalfx_spatial_config_rejection(&too_big),
        Some("input-content-out-of-range")
    );
    assert_eq!(metalfx_spatial_input_content(&too_big, (2560, 1440)), None);
    let empty = MetalFxSpatialConfig::new_with_input_content((3840, 2160), (0, 1440), (3840, 2160));
    assert_eq!(
        metalfx_spatial_config_rejection(&empty),
        Some("input-content-out-of-range")
    );
    let same_size_picture =
        MetalFxSpatialConfig::new_with_input_content((3840, 2160), (2560, 1440), (2560, 1440));
    assert_eq!(
        metalfx_spatial_config_rejection(&same_size_picture),
        Some("not-an-upscale")
    );
    // `new` defaults the content to the whole input texture, so
    // every existing caller keeps its previous geometry.
    let whole = MetalFxSpatialConfig::new((1280, 720), (1920, 1080));
    assert_eq!(whole.input_content_width, 1280);
    assert_eq!(whole.input_content_height, 720);
    assert_eq!(
        metalfx_spatial_input_content(&whole, (1280, 720)),
        Some((1280, 720))
    );
}

#[test]
fn metalfx_spatial_supported_input_formats_are_the_8bit_present_formats() {
    assert!(spatial_supported_input_format(MTLPixelFormat::RGBA8Unorm));
    assert!(spatial_supported_input_format(MTLPixelFormat::BGRA8Unorm));
    assert!(!spatial_supported_input_format(
        MTLPixelFormat::RGBA8Unorm_sRGB
    ));
    assert!(!spatial_supported_input_format(
        MTLPixelFormat::BGRA8Unorm_sRGB
    ));
    assert!(!spatial_supported_input_format(MTLPixelFormat::RGBA16Float));
}

#[test]
fn metalfx_spatial_same_shape_ignores_advisory_input_format() {
    let rgba = MetalFxSpatialConfig::new((1920, 1080), (2560, 1440));
    let bgra = MetalFxSpatialConfig {
        input_format: MTLPixelFormat::BGRA8Unorm,
        ..rgba
    };
    // Same extents/output: the live (adapted) scaler is reused even
    // though the presenter keeps requesting its RGBA8 guess.
    assert!(same_scaler_shape(bgra, rgba));
    assert!(same_scaler_shape(rgba, bgra));
    // A picture-rect change on the same buffer/output is a real
    // reconfiguration: `encode` feeds the stored config's content
    // rect to the scaler, so reusing the live scaler would scale
    // the stale region.
    let picture_in_buffer =
        MetalFxSpatialConfig::new_with_input_content((1920, 1080), (1280, 720), (2560, 1440));
    assert!(!same_scaler_shape(picture_in_buffer, rgba));
    assert!(!same_scaler_shape(rgba, picture_in_buffer));
    // Any extent or output-format change is a real reconfiguration.
    let other_out = MetalFxSpatialConfig::new((1920, 1080), (1920, 1080));
    assert!(!same_scaler_shape(rgba, other_out));
    let other_out_format = MetalFxSpatialConfig {
        output_format: MTLPixelFormat::BGRA8Unorm,
        ..rgba
    };
    assert!(!same_scaler_shape(rgba, other_out_format));
}

#[test]
fn metalfx_spatial_post_processor_reports_mode_and_name() {
    let processor = MetalFxPostProcessor::new(MetalFxMode::Spatial);
    assert_eq!(processor.name(), "metalfx-spatial");
    assert_eq!(processor.metalfx_mode(), MetalFxMode::Spatial);
    // The presenter-facing factory mirrors the OS gate.
    assert_eq!(
        post_processor_for_mode(MetalFxMode::Spatial).is_some(),
        spatial_scaler_os_supported()
    );
}

#[test]
fn metalfx_os_gate_is_macos_13() {
    assert!(!os_supports_metalfx_temporal(12));
    assert!(os_supports_metalfx_temporal(13));
    assert!(os_supports_metalfx_temporal(26));
    // The runtime query must agree with itself on this host.
    assert_eq!(
        temporal_scaler_os_supported(),
        os_supports_metalfx_temporal(macos_major_version())
    );
}

#[test]
fn metalfx_post_processor_validates_and_counts() {
    let mut processor = MetalFxPostProcessor::new(MetalFxMode::Temporal);
    assert_eq!(processor.name(), "metalfx-temporal");
    processor
        .prepare(&stage((1280, 720), (1920, 1080)))
        .unwrap();
    processor
        .prepare(&stage((1280, 720), (1920, 1080)))
        .unwrap();
    assert_eq!(processor.frames_seen(), 2);
    assert!(processor.prepare(&stage((0, 720), (1920, 1080))).is_err());
    assert!(
        processor
            .prepare(&stage((1280, 720), (MAX_PRESENT_DIMENSION + 1, 1080)))
            .is_err()
    );
    assert_eq!(processor.frames_seen(), 2);
}

#[test]
fn metalfx_post_processor_rejects_viewport_outside_target() {
    let mut processor = MetalFxPostProcessor::new(MetalFxMode::Spatial);
    // The test helper's viewport is the full target: valid.
    processor
        .prepare(&stage((1280, 720), (1920, 1080)))
        .unwrap();
    assert_eq!(processor.frames_seen(), 1);
    // Zero-size, overflowing and out-of-target viewports refuse
    // before counting a frame.
    for viewport in [
        (0, 0, 0, 1080),
        (0, 0, 1920, 0),
        (100, 0, 1920, 1080),
        (0, 100, 1920, 1080),
        (usize::MAX, 0, 2, 1080),
    ] {
        let mut bad = stage((1280, 720), (1920, 1080));
        bad.viewport = viewport;
        assert!(
            processor.prepare(&bad).is_err(),
            "viewport {viewport:?} must refuse"
        );
    }
    assert_eq!(processor.frames_seen(), 1);
}

#[test]
fn metalfx_spatial_fallback_detail_is_built_only_when_it_is_logged() {
    // A persistent fallback cause re-enters `log_fallback_once` every
    // presented frame (e.g. equal extents, or a source format the
    // scaler cannot take). The detail closure must run only for the
    // one frame whose message is actually printed, so repeated
    // fallbacks do not allocate a String per frame.
    let mut stage = MetalFxSpatialStage::new();
    let builds = Cell::new(0u32);
    for _ in 0..4 {
        stage.log_fallback_once("repeat", || {
            builds.set(builds.get() + 1);
            "detail".to_owned()
        });
    }
    assert_eq!(
        builds.get(),
        1,
        "only the first fallback for a reason may build its detail"
    );
    assert!(stage.logged_reasons.contains("repeat"));
    // A distinct reason is logged (and built) exactly once more.
    for _ in 0..2 {
        stage.log_fallback_once("other", || {
            builds.set(builds.get() + 1);
            "other".to_owned()
        });
    }
    assert_eq!(builds.get(), 2);
    assert!(stage.logged_reasons.contains("other"));
}

#[test]
fn metalfx_spatial_ensure_config_change_clears_format_adaptation_block() {
    // No GPU on this host: nothing to verify (same early-return
    // shape as the presenter tests in `presentation.rs`).
    let Ok(gpu) = crate::compute::NativeCompute::new() else {
        return;
    };
    let mut stage = MetalFxSpatialStage::new();
    stage.unsupported_adapted_format = Some(MTLPixelFormat::BGRA8Unorm);
    stage.adaptation_logged = true;
    // A configuration change (here: first use of a new extent)
    // must clear the previous configuration's format block, so a
    // later encode retries adaptation instead of permanently
    // falling back. The clear happens whether scaler creation
    // succeeds or fails, so only the cleared state is asserted.
    let _ = stage.ensure(
        gpu.device(),
        MetalFxSpatialConfig::new((1280, 720), (1920, 1080)),
    );
    assert_eq!(stage.unsupported_adapted_format, None);
    assert!(!stage.adaptation_logged);
}

#[test]
fn metalfx_route_matrix_off_temporal_equal_downscale_and_live_resize() {
    let down = ((1920, 1080), (1280, 720));
    let up = ((1280, 720), (1920, 1080));
    let same = ((1280, 720), (1280, 720));
    // `off` never engages any stage, even for a downscale.
    assert_eq!(
        metalfx_route(MetalFxMode::Off, down.0, down.1, true, false),
        MetalFxRoute::Conventional
    );
    assert_eq!(
        metalfx_route(MetalFxMode::Off, up.0, up.1, false, false),
        MetalFxRoute::Conventional
    );
    // Temporal/interpolation never take this spatial/Lanczos route.
    assert_eq!(
        metalfx_route(MetalFxMode::Temporal, down.0, down.1, true, false),
        MetalFxRoute::Conventional
    );
    assert_eq!(
        metalfx_route(MetalFxMode::Interpolation, down.0, down.1, false, false),
        MetalFxRoute::Conventional
    );
    // Spatial: downscale on either axis routes to Lanczos.
    assert_eq!(
        metalfx_route(MetalFxMode::Spatial, down.0, down.1, true, false),
        MetalFxRoute::Lanczos
    );
    assert_eq!(
        metalfx_route(MetalFxMode::Spatial, (1920, 720), (1280, 1080), true, false),
        MetalFxRoute::Lanczos
    );
    assert_eq!(
        metalfx_route(MetalFxMode::Spatial, (1280, 1080), (1920, 720), true, false),
        MetalFxRoute::Lanczos
    );
    // Spatial: strict upscale uses spatial when supported, Lanczos
    // when spatial is unavailable; equal extents stay conventional.
    assert_eq!(
        metalfx_route(MetalFxMode::Spatial, up.0, up.1, true, false),
        MetalFxRoute::Spatial
    );
    assert_eq!(
        metalfx_route(MetalFxMode::Spatial, up.0, up.1, false, false),
        MetalFxRoute::Lanczos
    );
    assert_eq!(
        metalfx_route(MetalFxMode::Spatial, same.0, same.1, true, false),
        MetalFxRoute::Conventional
    );
    assert_eq!(
        metalfx_route(MetalFxMode::Spatial, same.0, same.1, false, false),
        MetalFxRoute::Conventional
    );
    // One axis enlarged, the other equal is still a strict upscale.
    assert_eq!(
        metalfx_route(MetalFxMode::Spatial, (1280, 720), (1280, 1080), true, false),
        MetalFxRoute::Spatial
    );
    // Live resize suppresses every MetalFX stage.
    assert_eq!(
        metalfx_route(MetalFxMode::Spatial, up.0, up.1, true, true),
        MetalFxRoute::Conventional
    );
    assert_eq!(
        metalfx_route(MetalFxMode::Spatial, down.0, down.1, true, true),
        MetalFxRoute::Conventional
    );
    // Invalid extents stay conventional on every path.
    assert_eq!(
        metalfx_route(MetalFxMode::Spatial, (0, 720), (1920, 1080), true, false),
        MetalFxRoute::Conventional
    );
    assert_eq!(
        metalfx_route(
            MetalFxMode::Spatial,
            (1280, 720),
            (MAX_PRESENT_DIMENSION + 1, 1080),
            false,
            false
        ),
        MetalFxRoute::Conventional
    );
}

#[test]
fn metalfx_lanczos_config_rejects_equal_and_invalid_but_not_downscale() {
    let downscale = MetalFxLanczosConfig::new((1920, 1080), (1280, 720));
    assert_eq!(metalfx_lanczos_config_rejection(&downscale), None);
    // Upscale passes too: Lanczos is the fallback when spatial is
    // unavailable.
    let upscale = MetalFxLanczosConfig::new((1280, 720), (1920, 1080));
    assert_eq!(metalfx_lanczos_config_rejection(&upscale), None);
    let same = MetalFxLanczosConfig::new((1280, 720), (1280, 720));
    assert_eq!(
        metalfx_lanczos_config_rejection(&same),
        Some("equal-extent")
    );
    let zero = MetalFxLanczosConfig::new((1920, 0), (1280, 720));
    assert_eq!(
        metalfx_lanczos_config_rejection(&zero),
        Some("invalid-extent")
    );
    let huge = MetalFxLanczosConfig::new((1920, 1080), (1280, MAX_PRESENT_DIMENSION + 1));
    assert_eq!(
        metalfx_lanczos_config_rejection(&huge),
        Some("invalid-extent")
    );
    // The Lanczos input-format gate is the spatial stage's 8-bit set.
    assert!(spatial_supported_input_format(downscale.input_format));
    assert!(spatial_supported_input_format(MTLPixelFormat::BGRA8Unorm));
    assert!(!spatial_supported_input_format(
        MTLPixelFormat::RGBA8Unorm_sRGB
    ));
    assert!(!spatial_supported_input_format(MTLPixelFormat::RGBA16Float));
}

#[test]
fn lanczos_intermediate_reuse_requires_exact_private_shader_shape() {
    let usage = MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite;
    assert!(lanczos_intermediate_reusable(
        1280,
        720,
        MTLPixelFormat::RGBA8Unorm,
        MTLStorageMode::Private,
        usage,
        1280,
        720,
        MTLPixelFormat::RGBA8Unorm,
    ));
    // Wrong extent, format, storage or missing write/read usage refuse.
    assert!(!lanczos_intermediate_reusable(
        1920,
        720,
        MTLPixelFormat::RGBA8Unorm,
        MTLStorageMode::Private,
        usage,
        1280,
        720,
        MTLPixelFormat::RGBA8Unorm,
    ));
    assert!(!lanczos_intermediate_reusable(
        1280,
        720,
        MTLPixelFormat::BGRA8Unorm,
        MTLStorageMode::Private,
        usage,
        1280,
        720,
        MTLPixelFormat::RGBA8Unorm,
    ));
    assert!(!lanczos_intermediate_reusable(
        1280,
        720,
        MTLPixelFormat::RGBA8Unorm,
        MTLStorageMode::Shared,
        usage,
        1280,
        720,
        MTLPixelFormat::RGBA8Unorm,
    ));
    assert!(!lanczos_intermediate_reusable(
        1280,
        720,
        MTLPixelFormat::RGBA8Unorm,
        MTLStorageMode::Private,
        MTLTextureUsage::ShaderRead,
        1280,
        720,
        MTLPixelFormat::RGBA8Unorm,
    ));
}

#[test]
fn metalfx_lanczos_stage_counters_count_fallbacks_without_encoding() {
    let mut stage = MetalFxLanczosStage::new();
    assert_eq!(stage.kernel_creations(), 0);
    assert_eq!(stage.encoded_frames(), 0);
    assert_eq!(stage.fallback_frames(), 0);
    // A failed configuration counts one fallback frame and drops
    // any live intermediate, without creating a kernel.
    stage.config = Some(MetalFxLanczosConfig::new((1920, 1080), (1280, 720)));
    stage.fail(
        MetalFxLanczosConfig::new((0, 1080), (1280, 720)),
        "invalid-extent",
        "test failure".into(),
    );
    assert_eq!(stage.config(), None);
    assert_eq!(stage.fallback_frames(), 1);
    assert_eq!(stage.encoded_frames(), 0);
    assert_eq!(stage.kernel_creations(), 0);
    // The spatial stage's creation counter starts at zero and only
    // `ensure` advances it (no GPU needed to observe the baseline).
    let spatial = MetalFxSpatialStage::new();
    assert_eq!(spatial.scaler_creations(), 0);
    assert_eq!(spatial.config(), None);
}

#[test]
fn metalfx_thread_qos_parse_mirrors_metalx_switch_semantics() {
    use std::ffi::OsStr;
    // Unset/empty defaults to user-interactive (MetalX
    // VICTORY_METAL_THREAD_QOS behaviour).
    assert_eq!(
        MetalFxThreadQos::parse(None),
        Ok(Some(MetalFxThreadQos::UserInteractive))
    );
    assert_eq!(
        MetalFxThreadQos::parse(Some(OsStr::new(""))),
        Ok(Some(MetalFxThreadQos::UserInteractive))
    );
    // Explicit opt-outs ask for nothing.
    for off in ["0", "off", "default"] {
        assert_eq!(
            MetalFxThreadQos::parse(Some(OsStr::new(off))),
            Ok(None),
            "{off:?}"
        );
    }
    assert_eq!(
        MetalFxThreadQos::parse(Some(OsStr::new("user-interactive"))),
        Ok(Some(MetalFxThreadQos::UserInteractive))
    );
    assert_eq!(
        MetalFxThreadQos::parse(Some(OsStr::new("user-initiated"))),
        Ok(Some(MetalFxThreadQos::UserInitiated))
    );
    assert_eq!(
        MetalFxThreadQos::parse(Some(OsStr::new("utility"))),
        Ok(Some(MetalFxThreadQos::Utility))
    );
    // Unknown values are rejected, never silently mapped.
    assert_eq!(
        MetalFxThreadQos::parse(Some(OsStr::new("1"))),
        Err("1".to_owned())
    );
    assert_eq!(
        MetalFxThreadQos::parse(Some(OsStr::new("background"))),
        Err("background".to_owned())
    );
    // Raw qos_class_t values and stable names.
    assert_eq!(MetalFxThreadQos::UserInteractive.raw(), 0x21);
    assert_eq!(MetalFxThreadQos::UserInitiated.raw(), 0x19);
    assert_eq!(MetalFxThreadQos::Utility.raw(), 0x11);
    assert_eq!(MetalFxThreadQos::UserInteractive.name(), "user-interactive");
    assert_eq!(MetalFxThreadQos::UserInitiated.name(), "user-initiated");
    assert_eq!(MetalFxThreadQos::Utility.name(), "utility");
    // The env-value shim goes through the same parser.
    assert_eq!(
        metalfx_thread_qos_from_env_value(Some(OsStr::new("utility"))),
        Ok(Some(MetalFxThreadQos::Utility))
    );
    assert_eq!(METALFX_QOS_ENV_VAR, "XENORA_METALFX_QOS");
}

#[test]
fn metalfx_post_processor_for_mode_off_and_interpolation() {
    assert!(post_processor_for_mode(MetalFxMode::Off).is_none());
    assert!(post_processor_for_mode(MetalFxMode::Interpolation).is_none());
}

#[test]
fn prewarm_key_encode_parse_roundtrip_and_exact_match_only() {
    let config =
        MetalFxSpatialConfig::new_with_input_content((3840, 2160), (2560, 1440), (3840, 2160));
    let key = MetalFxPrewarmKey::for_spatial(config);
    let text = key.encode();
    // Numeric MTLPixelFormat values are the persisted form.
    assert!(text.contains(&format!(
        "formats={},{}",
        config.input_format.0, config.output_format.0
    )));
    assert!(text.contains("flags=0x1"));
    assert_eq!(MetalFxPrewarmKey::parse(&key.encode()), Some(key));
    assert!(key.matches_persisted(Some(&text)));
    assert!(key.matches_persisted(Some(&format!("  {text}\n"))));
    assert!(!key.matches_persisted(None));
    assert!(!key.matches_persisted(Some("")));
    // Every field participates: changing any one breaks the match.
    let variants = [
        MetalFxPrewarmKey {
            mode: MetalFxMode::Temporal,
            ..key
        },
        MetalFxPrewarmKey {
            input_width: 1920,
            ..key
        },
        MetalFxPrewarmKey {
            input_content_width: 3840,
            ..key
        },
        MetalFxPrewarmKey {
            output_height: 1080,
            ..key
        },
        MetalFxPrewarmKey {
            input_format: MTLPixelFormat::BGRA8Unorm,
            ..key
        },
        MetalFxPrewarmKey {
            output_format: MTLPixelFormat::BGRA8Unorm,
            ..key
        },
        MetalFxPrewarmKey {
            flags: METALFX_PREWARM_FLAG_PERCEPTUAL | 0x2,
            ..key
        },
    ];
    for variant in variants {
        assert_ne!(MetalFxPrewarmKey::parse(&variant.encode()), Some(key));
        assert!(!key.matches_persisted(Some(&variant.encode())));
    }
    // Malformed or foreign persisted text never parses as a match.
    for garbage in [
        "xenora-metalfx-prewarm-v1 mode=spatial in=1280x720",
        "xenora-metalfx-prewarm-v2 mode=spatial in=1x1 content=1x1 out=2x2 formats=70,70 flags=0x1",
        "xenora-metalfx-prewarm-v1 mode=spatial in=1x1 content=1x1 out=2x2 formats=70 flags=0x1",
        "xenora-metalfx-prewarm-v1 mode=banana in=1x1 content=1x1 out=2x2 formats=70,70 flags=0x1",
        "xenora-metalfx-prewarm-v1 mode=spatial in=1x1 content=1x1 out=2x2 formats=70,70 flags=zz",
        "xenora-metalfx-prewarm-v1 mode=spatial in=1x1 content=1x1 out=2x2 formats=70,70 flags=0x1 extra=1",
        "spatial 1280x720 1920x1080",
    ] {
        assert_eq!(MetalFxPrewarmKey::parse(garbage), None, "{garbage:?}");
        assert!(!key.matches_persisted(Some(garbage)));
    }
}

#[test]
fn prewarm_key_file_roundtrip_and_absent_is_no_match() {
    let dir = std::env::temp_dir().join(format!(
        "xenora-metalfx-prewarm-test-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let path = dir
        .join("metal-binary-archives")
        .join(METALFX_PREWARM_KEY_FILE);
    assert_eq!(
        load_prewarm_key_from(&path),
        None,
        "absent file reads as no key"
    );
    let key = MetalFxPrewarmKey::for_spatial(MetalFxSpatialConfig::new((1280, 720), (1920, 1080)));
    store_prewarm_key_to(&path, &key.encode()).expect("store prewarm key");
    assert_eq!(
        load_prewarm_key_from(&path).as_deref(),
        Some(key.encode().as_str())
    );
    // The atomic temp sibling does not linger after rename.
    assert!(!path.with_extension("tmp").exists());
    let names: Vec<String> = std::fs::read_dir(dir.join("metal-binary-archives"))
        .expect("archive dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        names.iter().all(|name| !name.contains(".tmp-")),
        "unique temporary siblings cleaned up: {names:?}"
    );
    // Corrupt content reads as no key, never a partial match.
    std::fs::write(&path, "not a key").expect("corrupt key file");
    assert_eq!(load_prewarm_key_from(&path), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prewarm_cache_dir_mirrors_binary_archive_conventions() {
    let home = Path::new("/Users/example");
    // Default: shared macOS cache root, beside the binary archives.
    assert_eq!(
        metalfx_prewarm_dir_from(Some(home), None),
        Some(home.join("Library/Caches/local.xenora.Xenora/metal-binary-archives"))
    );
    // Absolute archive override wins.
    let override_dir = Path::new("/tmp/xenora-archives");
    assert_eq!(
        metalfx_prewarm_dir_from(Some(home), Some(override_dir)),
        Some(override_dir.to_path_buf())
    );
    // Relative override is refused (mirrors the archive session),
    // and a relative or missing HOME yields no directory.
    assert_eq!(
        metalfx_prewarm_dir_from(Some(home), Some(Path::new("rel"))),
        None
    );
    assert_eq!(
        metalfx_prewarm_dir_from(Some(Path::new("relative-home")), None),
        None
    );
    assert_eq!(metalfx_prewarm_dir_from(None, None), None);
    assert_eq!(METALFX_PREWARM_KEY_FILE, "metalfx-prewarm.key");
    assert_eq!(METALFX_PREWARM_ENV_VAR, "XENORA_METALFX_PREWARM");
}

#[test]
fn prewarm_decision_waits_only_on_exact_persisted_match() {
    use PrewarmDecision::*;
    use PrewarmSlotKind::*;
    // Disabled prewarm is always the synchronous path.
    for slot in [None, Some(Pending), Some(Ready), Some(Failed)] {
        assert_eq!(prewarm_decision(slot, true, false), Synchronous);
        assert_eq!(prewarm_decision(slot, false, false), Synchronous);
    }
    // No slot: kick (regardless of persisted state; the caller
    // re-decides on the fresh Pending slot).
    assert_eq!(prewarm_decision(None, true, true), Kick);
    assert_eq!(prewarm_decision(None, false, true), Kick);
    // Ready adopts; failed fails — persisted state irrelevant.
    assert_eq!(prewarm_decision(Some(Ready), true, true), Adopt);
    assert_eq!(prewarm_decision(Some(Ready), false, true), Adopt);
    assert_eq!(prewarm_decision(Some(Failed), true, true), FailSlot);
    assert_eq!(prewarm_decision(Some(Failed), false, true), FailSlot);
    // Pending: bounded wait ONLY on an exact persisted match.
    assert_eq!(prewarm_decision(Some(Pending), true, true), WaitExactMatch);
    assert_eq!(
        prewarm_decision(Some(Pending), false, true),
        FallbackWhilePending
    );
    // Consumed by another stage: never wait, fall back.
    assert_eq!(
        prewarm_decision(Some(Consumed), true, true),
        FallbackWhilePending
    );
    assert_eq!(
        prewarm_decision(Some(Consumed), false, true),
        FallbackWhilePending
    );
    // Opt-out parsing: only exactly "0" disables.
    assert!(metalfx_prewarm_enabled_from(None));
    assert!(metalfx_prewarm_enabled_from(Some("")));
    assert!(metalfx_prewarm_enabled_from(Some("1")));
    assert!(!metalfx_prewarm_enabled_from(Some("0")));
    assert!(!metalfx_prewarm_enabled_from(Some(" 0 ")));
}

#[test]
fn prewarm_slot_publishes_once_and_consumes_once() {
    // No GPU needed: slots never touch Metal until a payload is
    // published, and the failed/kind transitions are pure state.
    let slot = PrewarmSlot::new();
    assert_eq!(slot.kind(), PrewarmSlotKind::Pending);
    assert!(slot.take_ready().is_none());
    slot.publish_failed("test failure".into());
    assert_eq!(slot.kind(), PrewarmSlotKind::Failed);
    assert_eq!(slot.failed_detail().as_deref(), Some("test failure"));
    assert!(slot.take_ready().is_none());
}

#[test]
fn spatial_output_usage_and_shape_guards() {
    // The intermediate is sampled by the quad (shader-read) and
    // written by the scaler (shader-write), whatever the scaler
    // reports as its own output usage.
    let usage = spatial_output_texture_usage(MTLTextureUsage::ShaderRead);
    assert!(usage.contains(MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite));
    let config = MetalFxSpatialConfig::new((1280, 720), (1920, 1080));
    assert!(spatial_output_matches(
        &config,
        1920,
        1080,
        MTLPixelFormat::RGBA8Unorm,
        MTLStorageMode::Private,
    ));
    // Wrong extent, format or storage refuses: `encode` falls back
    // to sampling the source instead of a stale intermediate.
    assert!(!spatial_output_matches(
        &config,
        1280,
        1080,
        MTLPixelFormat::RGBA8Unorm,
        MTLStorageMode::Private,
    ));
    assert!(!spatial_output_matches(
        &config,
        1920,
        1080,
        MTLPixelFormat::BGRA8Unorm,
        MTLStorageMode::Private,
    ));
    assert!(!spatial_output_matches(
        &config,
        1920,
        1080,
        MTLPixelFormat::RGBA8Unorm,
        MTLStorageMode::Shared,
    ));
}

#[test]
fn adaptation_decision_never_waits_and_sync_is_opt_out_only() {
    use AdaptationDecision::*;
    use PrewarmSlotKind::*;
    // Opt-out: every slot state is the synchronous build.
    for slot in [
        None,
        Some(Pending),
        Some(Ready),
        Some(Failed),
        Some(Consumed),
    ] {
        assert_eq!(adaptation_decision(slot, false), Synchronous, "{slot:?}");
    }
    // Default: adopt-ready, fail-failed, and pending in every other
    // state — there is no wait arm, on any persisted-key state.
    assert_eq!(adaptation_decision(Some(Ready), true), Adopt);
    assert_eq!(adaptation_decision(Some(Failed), true), FallbackFailed);
    for slot in [None, Some(Pending), Some(Consumed)] {
        assert_eq!(adaptation_decision(slot, true), FallbackPending, "{slot:?}");
    }
}

#[test]
fn prewarm_failed_slot_eviction_lets_later_stage_retry() {
    // No GPU needed: slots are pure state until a payload publishes.
    // A unique fake device identity keeps this test's registry key
    // away from the parallel GPU tests.
    let device_ptr = 0xF17A_11usize;
    let key = MetalFxPrewarmKey::for_spatial(MetalFxSpatialConfig::new((640, 360), (960, 540)));
    let (slot, inserted) = prewarm_slot_for(device_ptr, key);
    assert!(inserted);
    let (same, inserted) = prewarm_slot_for(device_ptr, key);
    assert!(!inserted && Arc::ptr_eq(&slot, &same));
    slot.publish_failed("transient".into());
    // Sticky until the observing stage evicts it.
    let (sticky, inserted) = prewarm_slot_for(device_ptr, key);
    assert!(!inserted && Arc::ptr_eq(&slot, &sticky));
    // Evicting with a different slot must not remove this one.
    evict_prewarm_slot(device_ptr, key, &Arc::new(PrewarmSlot::new()));
    let (still, inserted) = prewarm_slot_for(device_ptr, key);
    assert!(!inserted && Arc::ptr_eq(&slot, &still));
    evict_prewarm_slot(device_ptr, key, &slot);
    let (fresh, inserted) = prewarm_slot_for(device_ptr, key);
    assert!(inserted && !Arc::ptr_eq(&slot, &fresh));
    assert_eq!(fresh.kind(), PrewarmSlotKind::Pending);
}

#[test]
fn prewarm_slot_wait_ready_loops_to_publish_or_timeout() {
    let slot = Arc::new(PrewarmSlot::new());
    // Pending + short timeout: returns pending (no hang).
    slot.wait_ready(Duration::from_millis(20));
    assert_eq!(slot.kind(), PrewarmSlotKind::Pending);
    // A late publish still lands inside a generous wait.
    let publisher = Arc::clone(&slot);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        publisher.publish_failed("late failure".into());
    });
    slot.wait_ready(Duration::from_secs(2));
    handle.join().expect("publisher thread");
    assert_eq!(slot.kind(), PrewarmSlotKind::Failed);
    assert_eq!(slot.failed_detail().as_deref(), Some("late failure"));
}

#[test]
fn metalfx_route_with_content_judges_picture_not_buffer() {
    // larp-amd geometry: 2560x1440 picture in a 3840x2160 buffer,
    // destination 3840x2160. Buffer==output reads conventional to
    // the buffer-only route, but picture->output is a real upscale.
    assert_eq!(
        metalfx_route(
            MetalFxMode::Spatial,
            (3840, 2160),
            (3840, 2160),
            true,
            false
        ),
        MetalFxRoute::Conventional
    );
    assert_eq!(
        metalfx_route_with_content(
            MetalFxMode::Spatial,
            (3840, 2160),
            (2560, 1440),
            (3840, 2160),
            true,
            false
        ),
        MetalFxRoute::Spatial
    );
    // Picture == output stays conventional even in a larger buffer.
    assert_eq!(
        metalfx_route_with_content(
            MetalFxMode::Spatial,
            (3840, 2160),
            (1920, 1080),
            (1920, 1080),
            true,
            false
        ),
        MetalFxRoute::Conventional
    );
    // Destination smaller than the picture routes Lanczos;
    // unsupported spatial does too. Off/live-resize never engage.
    assert_eq!(
        metalfx_route_with_content(
            MetalFxMode::Spatial,
            (3840, 2160),
            (2560, 1440),
            (1920, 1080),
            true,
            false
        ),
        MetalFxRoute::Lanczos
    );
    assert_eq!(
        metalfx_route_with_content(
            MetalFxMode::Spatial,
            (3840, 2160),
            (2560, 1440),
            (3840, 2160),
            false,
            false
        ),
        MetalFxRoute::Lanczos
    );
    assert_eq!(
        metalfx_route_with_content(
            MetalFxMode::Off,
            (3840, 2160),
            (2560, 1440),
            (3840, 2160),
            true,
            false
        ),
        MetalFxRoute::Conventional
    );
    assert_eq!(
        metalfx_route_with_content(
            MetalFxMode::Spatial,
            (3840, 2160),
            (2560, 1440),
            (3840, 2160),
            true,
            true
        ),
        MetalFxRoute::Conventional
    );
    // Malformed geometry (picture outside buffer, zero picture)
    // stays conventional, never a scaler encode.
    assert_eq!(
        metalfx_route_with_content(
            MetalFxMode::Spatial,
            (1280, 720),
            (1920, 1080),
            (2560, 1440),
            true,
            false
        ),
        MetalFxRoute::Conventional
    );
    assert_eq!(
        metalfx_route_with_content(
            MetalFxMode::Spatial,
            (1280, 720),
            (0, 720),
            (2560, 1440),
            true,
            false
        ),
        MetalFxRoute::Conventional
    );
}

#[test]
fn metalfx_spatial_bgra_adaptation_adopts_async_on_later_attempt() {
    // Real-GPU test on hosts that have one; early-returns without
    // one, mirroring `metalfx_spatial_ensure_config_change_*`. It
    // drives the adaptation state machine directly (no command
    // buffer): the first attempts kick/pend on the worker, a later
    // attempt adopts the BGRA scaler for the same extents.
    let Ok(gpu) = crate::compute::NativeCompute::new() else {
        return;
    };
    let device = gpu.device();
    let rgba = MetalFxSpatialConfig::new((640, 360), (960, 540));
    let mut stage = MetalFxSpatialStage::new();
    let mut adopted_rgba = false;
    for _ in 0..200 {
        if stage.ensure(device, rgba).is_some() {
            adopted_rgba = true;
            break;
        }
        if stage.failed_config.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !adopted_rgba {
        // Spatial unsupported/creation-failed on this host: `ensure`
        // has recorded the failure; there is nothing to adapt. This
        // return is not GPU verification of the adaptation path.
        assert!(stage.failed_config.is_some());
        return;
    }
    assert_eq!(stage.config(), Some(rgba));
    let creations_before = stage.scaler_creations();
    let adapted = MetalFxSpatialConfig {
        input_format: MTLPixelFormat::BGRA8Unorm,
        ..rgba
    };
    let mut adopted_bgra = false;
    for _ in 0..200 {
        match stage.try_adapt_scaler(Message::retain(device), adapted) {
            AdaptationAttempt::Adopted => {
                adopted_bgra = true;
                break;
            }
            AdaptationAttempt::Failed(detail) => {
                panic!("BGRA adaptation failed on this GPU: {detail}")
            }
            AdaptationAttempt::Pending => {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    assert!(adopted_bgra, "adapted BGRA scaler never published");
    assert_eq!(stage.config(), Some(adapted));
    assert_eq!(stage.scaler_creations(), creations_before + 1);
}
