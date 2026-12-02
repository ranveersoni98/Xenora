// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;

use xenora_media::{
    AvSynchronizer, LoopMode, MEDIA_UNITS_PER_SECOND, MediaError, SyncAction, SyncConfig,
    TimestampedFrame,
};

fn frame(id: u64, pts: u64, duration: u64) -> TimestampedFrame {
    TimestampedFrame {
        id,
        pts_units: pts,
        duration_units: duration,
    }
}

fn config() -> SyncConfig {
    SyncConfig {
        queue_capacity: 4,
        late_tolerance_units: 100_000,
        loop_mode: LoopMode::Once,
    }
}

#[test]
fn sample_clock_uses_exact_nonaccumulating_integer_conversion() {
    let sync = AvSynchronizer::once(44_100, 2 * MEDIA_UNITS_PER_SECOND).unwrap();
    sync.advance_audio_samples(1).unwrap();
    assert_eq!(sync.master_time_units().unwrap(), 226);
    sync.advance_audio_samples(440).unwrap();
    assert_eq!(sync.master_time_units().unwrap(), 100_000);
    sync.advance_audio_samples(44_100).unwrap();
    assert_eq!(sync.master_time_units().unwrap(), 10_100_000);
}

#[test]
fn future_frame_holds_then_presents_at_pts() {
    let sync = AvSynchronizer::new(48_000, 500_000, config()).unwrap();
    sync.push_frame(frame(7, 200_000, 100_000)).unwrap();
    assert_eq!(
        sync.evaluate().unwrap(),
        SyncAction::Hold {
            frame_id: 7,
            wait_units: 200_000
        }
    );
    sync.advance_audio_samples(960).unwrap(); // 20 ms = 200,000 units
    assert_eq!(
        sync.evaluate().unwrap(),
        SyncAction::Present {
            frame_id: 7,
            late_by_units: 0
        }
    );
}

#[test]
fn late_frames_present_inside_tolerance_and_drop_beyond_it() {
    let sync = AvSynchronizer::new(48_000, 1_000_000, config()).unwrap();
    sync.push_frame(frame(1, 0, 100_000)).unwrap();
    sync.advance_audio_samples(960).unwrap(); // 200,000 units: end plus tolerance boundary
    assert_eq!(
        sync.evaluate().unwrap(),
        SyncAction::Present {
            frame_id: 1,
            late_by_units: 200_000
        }
    );

    sync.push_frame(frame(2, 300_000, 100_000)).unwrap();
    sync.advance_audio_samples(1_921).unwrap(); // about 400,208 more units
    assert!(matches!(
        sync.evaluate().unwrap(),
        SyncAction::Drop { frame_id: 2, .. }
    ));
}

#[test]
fn clock_clamps_at_stream_duration_without_accumulating_past_it() {
    let sync = AvSynchronizer::once(48_000, 100_000).unwrap();
    sync.advance_audio_samples(480).unwrap();
    assert_eq!(sync.master_time_units().unwrap(), 100_000);
    sync.advance_audio_samples(48_000).unwrap();
    assert_eq!(sync.master_time_units().unwrap(), 100_000);
}

#[test]
fn queued_newer_frame_supersedes_stale_frame_within_late_tolerance() {
    let sync = AvSynchronizer::new(48_000, 1_000_000, config()).unwrap();
    sync.push_frame(frame(1, 0, 100_000)).unwrap();
    sync.push_frame(frame(2, 100_000, 100_000)).unwrap();
    sync.advance_audio_samples(528).unwrap(); // 110,000 units: first is stale, second is due
    assert_eq!(
        sync.evaluate().unwrap(),
        SyncAction::Drop {
            frame_id: 1,
            late_by_units: 110_000
        }
    );
    assert_eq!(
        sync.evaluate().unwrap(),
        SyncAction::Present {
            frame_id: 2,
            late_by_units: 10_000
        }
    );
}

#[test]
fn active_frame_holds_even_when_producer_input_is_starved() {
    let sync = AvSynchronizer::new(48_000, 500_000, config()).unwrap();
    sync.push_frame(frame(1, 0, 200_000)).unwrap();
    assert!(matches!(
        sync.evaluate().unwrap(),
        SyncAction::Present { frame_id: 1, .. }
    ));
    assert_eq!(
        sync.evaluate().unwrap(),
        SyncAction::Hold {
            frame_id: 1,
            wait_units: 200_000
        }
    );
    sync.advance_audio_samples(960).unwrap();
    assert_eq!(sync.evaluate().unwrap(), SyncAction::WaitingForFrame);
}

#[test]
fn malformed_frames_and_queue_bounds_are_rejected() {
    let sync = AvSynchronizer::new(48_000, 500_000, config()).unwrap();
    assert!(matches!(
        sync.push_frame(frame(1, 0, 0)),
        Err(MediaError::InvalidFrame(_))
    ));
    assert!(matches!(
        sync.push_frame(frame(1, 400_000, 100_001)),
        Err(MediaError::InvalidFrame(_))
    ));
    sync.push_frame(frame(1, 0, 100_000)).unwrap();
    assert!(matches!(
        sync.push_frame(frame(2, 50_000, 100_000)),
        Err(MediaError::InvalidFrame(_))
    ));
    for index in 1..4 {
        sync.push_frame(frame(index + 1, index * 100_000, 100_000))
            .unwrap();
    }
    assert_eq!(
        sync.push_frame(frame(9, 450_000, 50_000)),
        Err(MediaError::QueueFull)
    );
}

#[test]
fn eof_waits_for_presented_frame_duration() {
    let sync = AvSynchronizer::new(48_000, 500_000, config()).unwrap();
    sync.push_frame(frame(1, 0, 200_000)).unwrap();
    assert!(matches!(
        sync.evaluate().unwrap(),
        SyncAction::Present { frame_id: 1, .. }
    ));
    sync.finish_input().unwrap();
    assert_eq!(
        sync.evaluate().unwrap(),
        SyncAction::Hold {
            frame_id: 1,
            wait_units: 200_000
        }
    );
    sync.advance_audio_samples(960).unwrap();
    assert_eq!(sync.evaluate().unwrap(), SyncAction::EndOfStream);
}

#[test]
fn pause_resume_and_seek_have_explicit_clock_semantics() {
    let sync = AvSynchronizer::new(48_000, 1_000_000, config()).unwrap();
    sync.set_paused(true).unwrap();
    sync.advance_audio_samples(480).unwrap();
    assert_eq!(sync.master_time_units().unwrap(), 0);
    assert_eq!(sync.evaluate().unwrap(), SyncAction::Paused);
    sync.set_paused(false).unwrap();
    sync.advance_audio_samples(480).unwrap();
    assert_eq!(sync.master_time_units().unwrap(), 100_000);

    sync.push_frame(frame(1, 200_000, 100_000)).unwrap();
    sync.seek_units(500_000).unwrap();
    assert_eq!(sync.master_time_units().unwrap(), 500_000);
    assert_eq!(sync.evaluate().unwrap(), SyncAction::WaitingForFrame);
    assert_eq!(sync.seek_units(1_000_001), Err(MediaError::SeekOutOfRange));
}

#[test]
fn finite_loop_restarts_clock_then_exhausts() {
    let mut cfg = config();
    cfg.loop_mode = LoopMode::Count(1);
    let sync = AvSynchronizer::new(48_000, 200_000, cfg).unwrap();
    sync.push_frame(frame(1, 0, 100_000)).unwrap();
    assert!(matches!(
        sync.evaluate().unwrap(),
        SyncAction::Present { .. }
    ));
    sync.finish_input().unwrap();
    sync.advance_audio_samples(960).unwrap();
    assert_eq!(
        sync.evaluate().unwrap(),
        SyncAction::LoopRestarted { completed_loops: 1 }
    );
    assert_eq!(sync.master_time_units().unwrap(), 0);
    sync.finish_input().unwrap();
    assert_eq!(sync.evaluate().unwrap(), SyncAction::EndOfStream);
}

#[test]
fn zero_duration_stream_is_explicit_and_cannot_loop() {
    let empty = AvSynchronizer::once(48_000, 0).unwrap();
    empty.finish_input().unwrap();
    assert_eq!(empty.evaluate().unwrap(), SyncAction::EndOfStream);
    let mut cfg = config();
    cfg.loop_mode = LoopMode::Forever;
    assert_eq!(
        AvSynchronizer::new(48_000, 0, cfg).err().unwrap(),
        MediaError::ZeroDurationLoop
    );
}

#[test]
fn invalid_rates_durations_and_configurations_are_rejected() {
    assert!(matches!(
        AvSynchronizer::once(7_999, 100_000),
        Err(MediaError::InvalidConfig(_))
    ));
    assert!(matches!(
        AvSynchronizer::once(384_001, 100_000),
        Err(MediaError::InvalidConfig(_))
    ));
    assert!(matches!(
        AvSynchronizer::once(48_000, 24 * 60 * 60 * MEDIA_UNITS_PER_SECOND + 1),
        Err(MediaError::InvalidConfig(_))
    ));
    let mut cfg = config();
    cfg.queue_capacity = 0;
    assert!(matches!(
        AvSynchronizer::new(48_000, 100_000, cfg),
        Err(MediaError::InvalidConfig(_))
    ));
    cfg.queue_capacity = 33;
    assert!(matches!(
        AvSynchronizer::new(48_000, 100_000, cfg),
        Err(MediaError::InvalidConfig(_))
    ));
    cfg = config();
    cfg.late_tolerance_units = 10 * MEDIA_UNITS_PER_SECOND + 1;
    assert!(matches!(
        AvSynchronizer::new(48_000, 100_000, cfg),
        Err(MediaError::InvalidConfig(_))
    ));
    cfg = config();
    cfg.loop_mode = LoopMode::Count(0);
    assert!(matches!(
        AvSynchronizer::new(48_000, 100_000, cfg),
        Err(MediaError::InvalidConfig(_))
    ));
}

#[test]
fn close_expires_operations() {
    let sync = AvSynchronizer::once(48_000, 100_000).unwrap();
    sync.close();
    assert_eq!(sync.master_time_units().unwrap_err(), MediaError::Closed);
    assert_eq!(sync.evaluate().unwrap_err(), MediaError::Closed);
}

#[test]
fn concurrent_producer_and_clock_progress_without_deadlock() {
    let sync = Arc::new(AvSynchronizer::new(48_000, 2_000_000, config()).unwrap());
    let producer = {
        let sync = Arc::clone(&sync);
        std::thread::spawn(move || {
            for index in 0..20u64 {
                let item = frame(index, index * 100_000, 100_000);
                while sync.push_frame(item) == Err(MediaError::QueueFull) {
                    std::thread::yield_now();
                }
            }
            sync.finish_input().unwrap();
        })
    };
    let consumer = {
        let sync = Arc::clone(&sync);
        std::thread::spawn(move || {
            let mut terminal = false;
            for _ in 0..2_000 {
                sync.advance_audio_samples(160).unwrap();
                if sync.evaluate().unwrap() == SyncAction::EndOfStream {
                    terminal = true;
                    break;
                }
            }
            assert!(terminal);
        })
    };
    producer.join().unwrap();
    consumer.join().unwrap();
}

#[test]
fn ten_thousand_frame_decision_cycles_remain_bounded() {
    let sync = AvSynchronizer::new(48_000, 1_000_000_000, config()).unwrap();
    for index in 0..10_000u64 {
        sync.push_frame(frame(index, index * 100_000, 100_000))
            .unwrap();
        sync.advance_audio_samples(if index == 0 { 0 } else { 480 })
            .unwrap();
        assert_eq!(
            sync.evaluate().unwrap(),
            SyncAction::Present {
                frame_id: index,
                late_by_units: 0
            }
        );
    }
    sync.finish_input().unwrap();
    sync.advance_audio_samples(480).unwrap();
    assert_eq!(sync.evaluate().unwrap(), SyncAction::EndOfStream);
}
