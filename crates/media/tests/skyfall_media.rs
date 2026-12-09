// SPDX-License-Identifier: GPL-3.0-or-later
//! SKYFALL V73 media boundary tests. Expected clock positions are computed
//! with test-local rational arithmetic, not by calling the implementation.

use xenora_media::{
    AvSynchronizer, LoopMode, MEDIA_UNITS_PER_SECOND as UNITS, SyncAction, SyncConfig,
    TimestampedFrame,
};

/// Independent oracle: floor(samples * units_per_second / sample_rate).
fn oracle_units(samples: u128, sample_rate: u32) -> u64 {
    (samples * u128::from(UNITS) / u128::from(sample_rate)) as u64
}

fn frame(id: u64, pts: u64, duration: u64) -> TimestampedFrame {
    TimestampedFrame {
        id,
        pts_units: pts,
        duration_units: duration,
    }
}

#[test]
fn odd_sample_rate_clock_matches_independent_rational_oracle() {
    let rate = 44_100;
    let duration = 3_600 * UNITS;
    let sync = AvSynchronizer::once(rate, duration).unwrap();
    let mut total: u128 = 0;
    for chunk in [1u64, 443, 43_656, 1, 12_345, 441_000, 7] {
        sync.advance_audio_samples(chunk).unwrap();
        total += u128::from(chunk);
        assert_eq!(sync.master_time_units().unwrap(), oracle_units(total, rate));
    }
    // After a seek, elapsed time is measured from the seek base; the sample
    // counter restarts there, so rounding starts over at the base.
    sync.seek_units(1_234_567).unwrap();
    assert_eq!(sync.master_time_units().unwrap(), 1_234_567);
    sync.advance_audio_samples(1_000).unwrap();
    assert_eq!(
        sync.master_time_units().unwrap(),
        1_234_567 + oracle_units(1_000, rate)
    );
}

#[test]
fn chunked_and_single_advances_agree_after_long_runs() {
    let rate = 44_100;
    let duration = 3_600 * UNITS;
    let chunked = AvSynchronizer::once(rate, duration).unwrap();
    for _ in 0..1_000 {
        chunked.advance_audio_samples(441).unwrap();
    }
    let single = AvSynchronizer::once(rate, duration).unwrap();
    single.advance_audio_samples(441_000).unwrap();
    assert_eq!(oracle_units(441_000, rate), 10 * UNITS);
    assert_eq!(chunked.master_time_units().unwrap(), 10 * UNITS);
    assert_eq!(single.master_time_units().unwrap(), 10 * UNITS);
}

#[test]
fn lateness_tolerance_boundary_is_exact() {
    let tolerance = UNITS / 50; // 20 ms, the default config value
    let end = 1_000_000u64;
    let boundary_time = end + tolerance;
    // At 48 kHz one media unit is 1/208.33 samples; boundary_time is exactly
    // reachable: 1_200_000 units * 48_000 / 10_000_000 = 5_760 samples.
    let boundary_samples = boundary_time * 48_000 / UNITS;
    assert_eq!(
        oracle_units(u128::from(boundary_samples), 48_000),
        boundary_time
    );

    let at_boundary = AvSynchronizer::once(48_000, 3_600 * UNITS).unwrap();
    at_boundary.push_frame(frame(1, 0, end)).unwrap();
    at_boundary.advance_audio_samples(boundary_samples).unwrap();
    assert_eq!(
        at_boundary.evaluate().unwrap(),
        SyncAction::Present {
            frame_id: 1,
            late_by_units: boundary_time,
        }
    );

    let past_boundary = AvSynchronizer::once(48_000, 3_600 * UNITS).unwrap();
    past_boundary.push_frame(frame(2, 0, end)).unwrap();
    past_boundary
        .advance_audio_samples(boundary_samples + 1)
        .unwrap();
    assert_eq!(
        past_boundary.master_time_units().unwrap(),
        oracle_units(u128::from(boundary_samples + 1), 48_000)
    );
    assert_eq!(
        past_boundary.evaluate().unwrap(),
        SyncAction::Drop {
            frame_id: 2,
            late_by_units: oracle_units(u128::from(boundary_samples + 1), 48_000),
        }
    );
}

#[test]
fn seek_while_paused_discards_queue_and_resume_starts_at_seek_point() {
    let sync = AvSynchronizer::once(48_000, 3_600 * UNITS).unwrap();
    sync.push_frame(frame(1, 0, UNITS / 25)).unwrap();
    sync.set_paused(true).unwrap();
    sync.seek_units(500_000).unwrap();
    assert_eq!(sync.evaluate().unwrap(), SyncAction::Paused);
    // Advances while paused are accepted as no-ops.
    sync.advance_audio_samples(48_000).unwrap();
    assert_eq!(sync.master_time_units().unwrap(), 500_000);
    // The pre-seek frame is gone; a frame at the seek point presents at once.
    sync.push_frame(frame(2, 500_000, UNITS / 25)).unwrap();
    sync.set_paused(false).unwrap();
    assert_eq!(
        sync.evaluate().unwrap(),
        SyncAction::Present {
            frame_id: 2,
            late_by_units: 0,
        }
    );
}

#[test]
fn seek_after_loop_exhaustion_restores_the_loop_budget() {
    // IRONHEART V1: resolves the SKYFALL V73 open question. A seek abandons
    // the current pass, so replaying after a seek must loop again rather
    // than reporting end-of-stream from the exhausted previous pass.
    let config = SyncConfig {
        loop_mode: LoopMode::Count(1),
        ..SyncConfig::default()
    };
    let sync = AvSynchronizer::new(48_000, UNITS, config).unwrap();
    for pass in 0..2 {
        sync.push_frame(frame(1, 0, UNITS)).unwrap();
        sync.finish_input().unwrap();
        sync.advance_audio_samples(48_000).unwrap();
        assert!(matches!(
            sync.evaluate().unwrap(),
            SyncAction::Present { frame_id: 1, .. }
        ));
        let after = sync.evaluate().unwrap();
        if pass == 0 {
            assert_eq!(after, SyncAction::LoopRestarted { completed_loops: 1 });
        } else {
            assert_eq!(after, SyncAction::EndOfStream);
        }
    }
    // The finite loop budget is now exhausted. Seeking to the start begins
    // a new playback pass with a fresh budget.
    sync.seek_units(0).unwrap();
    sync.push_frame(frame(1, 0, UNITS)).unwrap();
    sync.finish_input().unwrap();
    sync.advance_audio_samples(48_000).unwrap();
    assert!(matches!(
        sync.evaluate().unwrap(),
        SyncAction::Present { frame_id: 1, .. }
    ));
    assert_eq!(
        sync.evaluate().unwrap(),
        SyncAction::LoopRestarted { completed_loops: 1 }
    );
}

#[test]
fn frame_ending_exactly_at_stream_duration_is_accepted_and_last_unit_is_not() {
    let duration = 10 * UNITS;
    let sync = AvSynchronizer::once(48_000, duration).unwrap();
    sync.push_frame(frame(1, duration - 1_000, 1_000)).unwrap();
    assert_eq!(
        sync.push_frame(frame(2, duration - 1_000, 1_001)),
        Err(xenora_media::MediaError::InvalidFrame(
            "frame extends beyond the stream duration"
        ))
    );
}
