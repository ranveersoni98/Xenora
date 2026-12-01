// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_audio::{
    AudioError, AudioRing, OfflineAudioSink, interpolate_cubic, interpolate_linear,
};

#[test]
fn bounded_queue_wraps_without_reordering_stereo_frames() {
    let (mut producer, mut consumer) = AudioRing::new(4).unwrap().split();
    assert_eq!(producer.free_frames(), 4);
    assert_eq!(
        producer.push_interleaved(&[1.0, -1.0, 2.0, -2.0, 3.0, -3.0, 4.0, -4.0, 5.0, -5.0]),
        Ok(4)
    );
    assert_eq!(producer.free_frames(), 0);
    let mut first = [0.0; 4];
    assert_eq!(consumer.render_interleaved(&mut first), Ok(2));
    assert_eq!(first, [1.0, -1.0, 2.0, -2.0]);

    assert_eq!(producer.push_interleaved(&[5.0, -5.0, 6.0, -6.0]), Ok(2));
    let mut last = [9.0; 12];
    assert_eq!(consumer.render_interleaved(&mut last), Ok(4));
    assert_eq!(
        last,
        [
            3.0, -3.0, 4.0, -4.0, 5.0, -5.0, 6.0, -6.0, 0.0, 0.0, 0.0, 0.0
        ]
    );
    assert_eq!(producer.queued_frames(), 0);
    let counters = producer.diagnostics();
    assert_eq!(counters.submitted_frames, 6);
    assert_eq!(counters.rendered_frames, 6);
    assert_eq!(counters.underrun_frames, 2);
    assert_eq!(counters.rejected_frames, 1);
}

#[test]
fn invalid_inputs_leave_the_ring_and_destination_unchanged() {
    for capacity in [0, 3, 131_072, usize::MAX] {
        assert!(matches!(
            AudioRing::new(capacity),
            Err(AudioError::InvalidCapacity)
        ));
    }
    let (mut producer, mut consumer) = AudioRing::new(1).unwrap().split();
    assert_eq!(
        producer.push_interleaved(&[1.0]),
        Err(AudioError::IncompleteFrame)
    );
    assert_eq!(
        producer.push_interleaved(&[1.0, f32::NAN]),
        Err(AudioError::NonFiniteSample)
    );
    assert_eq!(producer.queued_frames(), 0);
    assert_eq!(producer.push_interleaved(&[1.0, -1.0]), Ok(1));
    let mut invalid = [99.0; 3];
    assert_eq!(
        consumer.render_interleaved(&mut invalid),
        Err(AudioError::IncompleteFrame)
    );
    assert_eq!(invalid, [99.0; 3]);
    assert_eq!(producer.queued_frames(), 1);
}

#[test]
fn producer_and_consumer_exchange_frames_across_threads() {
    use std::thread;
    use std::time::{Duration, Instant};

    let (mut producer, mut consumer) = AudioRing::new(32).unwrap().split();
    let deadline = Instant::now() + Duration::from_secs(10);
    let writer = thread::spawn(move || {
        for index in 0..10_000 {
            let frame = [index as f32, -(index as f32)];
            while producer.free_frames() == 0 {
                assert!(Instant::now() < deadline, "producer stalled");
                thread::yield_now();
            }
            assert_eq!(producer.push_interleaved(&frame), Ok(1));
        }
        producer
    });
    let mut output = [0.0; 2];
    for index in 0..10_000 {
        while consumer.render_interleaved(&mut output).unwrap() == 0 {
            assert!(Instant::now() < deadline, "consumer stalled");
            thread::yield_now();
        }
        assert_eq!(output, [index as f32, -(index as f32)]);
    }
    let producer = writer.join().unwrap();
    assert_eq!(producer.queued_frames(), 0);
    assert_eq!(producer.diagnostics().rendered_frames, 10_000);
}

#[test]
fn headless_sink_and_interpolation_have_exact_known_outputs() {
    let mut sink = OfflineAudioSink::new();
    assert_eq!(sink.push_interleaved(&[0.25, -0.25, 0.5, -0.5]), Ok(2));
    let mut output = [0.0; 6];
    assert_eq!(sink.render_interleaved(&mut output), Ok(2));
    assert_eq!(output, [0.25, -0.25, 0.5, -0.5, 0.0, 0.0]);
    assert_eq!(sink.diagnostics().underrun_frames, 1);
    assert_eq!(interpolate_linear(0.0, 1.0, 0.25), 0.25);
    assert_eq!(interpolate_cubic(0.0, 1.0, 2.0, 3.0, 0.25), 1.25);
    assert_eq!(interpolate_cubic(0.0, 1.0, 1.0, 0.0, 0.5), 1.0);
}

// This verifies that a real OS audio callback drains the queue. A silent
// waveform avoids emitting audible sound. An unavailable device fails the
// explicitly requested test, rather than counting as verified output.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "requires a real macOS audio output device; run explicitly"]
fn native_default_output_pulls_queued_silence_and_counts_underruns() {
    use std::thread;
    use std::time::{Duration, Instant};
    use xenora_audio::AudioOutput;

    let mut output = AudioOutput::try_open().expect("open the actual default output unit");
    output.stop().unwrap();
    assert_eq!(output.push_interleaved(&[0.0; 2048]), Ok(1024));
    assert_eq!(output.queued_frames(), 1024);
    output.start().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while output.diagnostics().rendered_frames != 1024 || output.diagnostics().underrun_frames == 0
    {
        assert!(
            Instant::now() < deadline,
            "real callback did not drain frames: {:?}",
            output.diagnostics()
        );
        thread::sleep(Duration::from_millis(10));
    }
    output.stop().unwrap();
    assert_eq!(output.queued_frames(), 0);
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "requires a real macOS audio output device; run explicitly"]
fn native_finish_drains_a_paused_queue_and_disposes_the_owner() {
    use std::thread;
    use std::time::{Duration, Instant};
    use xenora_audio::AudioOutput;

    let mut output = AudioOutput::try_open_paused().expect("open actual default output unit");
    assert_eq!(output.push_interleaved(&[0.0; 2048]), Ok(1024));
    output.finish().unwrap();
    assert_eq!(
        output.push_interleaved(&[0.0; 2]),
        Err(AudioError::DriverStopped)
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    while !output.is_finished() {
        assert!(Instant::now() < deadline, "device owner failed to finish");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(output.queued_frames(), 0);
    assert_eq!(output.diagnostics().rendered_frames, 1024);
    output.close().unwrap();
}

#[test]
fn interpolation_handles_extreme_finite_samples_and_bounds_cubic_overshoot() {
    let limit = f32::MAX;
    assert_eq!(interpolate_linear(-limit, limit, 0.5), 0.0);
    assert_eq!(interpolate_linear(limit, limit, 0.5), limit);
    assert_eq!(interpolate_linear(1.0, 2.0, -1.0), 1.0);
    assert_eq!(interpolate_cubic(-limit, limit, limit, -limit, 0.5), limit);
    assert_eq!(interpolate_cubic(limit, -limit, -limit, limit, 0.5), -limit);
    assert_eq!(interpolate_cubic(-limit, limit, 0.5, -limit, 2.0), 0.5);
    assert_eq!(interpolate_cubic(limit, 0.5, -0.5, -limit, -1.0), 0.5);
    assert!(interpolate_linear(f32::NAN, 1.0, 0.5).is_nan());
    assert!(interpolate_cubic(0.0, 0.0, 1.0, 1.0, f32::INFINITY).is_nan());
}
