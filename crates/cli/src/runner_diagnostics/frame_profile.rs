// SPDX-License-Identifier: GPL-3.0-or-later

//! Opt-in host and native command timings for the persistent PE session.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use xenora_loader::DbtMetrics;

#[derive(Clone, Copy, Default)]
struct MetalSnapshot {
    elapsed_ns: u128,
    draws: u64,
    gpu_ns: u128,
    gpu_timed_draws: u64,
}

/// Cumulative host time spent in successful native Metal draw/readback callbacks.
/// Host callbacks include synchronous backend work. GPU command times are
/// accumulated separately, with a count of draws supplying usable timestamps.
#[derive(Default)]
pub struct MetalRenderProfile {
    totals: Mutex<MetalSnapshot>,
}

impl MetalRenderProfile {
    pub(crate) fn record(
        &self,
        elapsed: Duration,
        gpu_elapsed: Option<Duration>,
    ) -> Result<(), String> {
        let mut totals = self
            .totals
            .lock()
            .map_err(|_| "the Metal profile is poisoned".to_owned())?;
        let elapsed_ns = totals
            .elapsed_ns
            .checked_add(elapsed.as_nanos())
            .ok_or("Metal profile duration overflow")?;
        let draws = totals
            .draws
            .checked_add(1)
            .ok_or("Metal profile draw count overflow")?;
        let gpu_ns = totals
            .gpu_ns
            .checked_add(gpu_elapsed.map_or(0, |elapsed| elapsed.as_nanos()))
            .ok_or("Metal GPU profile duration overflow")?;
        let gpu_timed_draws = totals
            .gpu_timed_draws
            .checked_add(u64::from(gpu_elapsed.is_some()))
            .ok_or("Metal GPU profile draw count overflow")?;
        *totals = MetalSnapshot {
            elapsed_ns,
            draws,
            gpu_ns,
            gpu_timed_draws,
        };
        Ok(())
    }

    fn snapshot(&self) -> Result<MetalSnapshot, String> {
        self.totals
            .lock()
            .map(|totals| *totals)
            .map_err(|_| "the Metal profile is poisoned".to_owned())
    }
}

/// Measures the period from host input receipt to each validated presentation.
/// Retains only a pending input and the previous presentation.
pub struct FrameProfiler {
    metal: Option<Arc<MetalRenderProfile>>,
    pending_input: Option<(Instant, Option<MetalSnapshot>)>,
    last_present: Option<(u64, Instant)>,
}

impl FrameProfiler {
    pub fn new(metal: Option<Arc<MetalRenderProfile>>) -> Self {
        Self {
            metal,
            pending_input: None,
            last_present: None,
        }
    }

    pub fn begin_input(&mut self, now: Instant) -> Result<(), String> {
        if self.pending_input.is_some() {
            return Err("frame profile already has a pending input".to_owned());
        }
        if let Some((_, previous)) = self.last_present {
            checked_duration(now, previous)?;
        }
        let metal = self
            .metal
            .as_ref()
            .map(|profile| profile.snapshot())
            .transpose()?;
        self.pending_input = Some((now, metal));
        Ok(())
    }

    pub fn present(&mut self, sequence: u64, now: Instant) -> Result<FrameTiming, String> {
        let (input, first_metal) = self
            .pending_input
            .ok_or("frame profile has no pending input")?;
        let expected = self
            .last_present
            .map_or(Some(1), |(previous, _)| previous.checked_add(1));
        if expected != Some(sequence) {
            return Err("frame profile presentation is out of sequence".to_owned());
        }
        let input_to_present_ns = checked_duration(now, input)?.as_nanos();
        let present_to_present_ns = self
            .last_present
            .map(|(_, previous)| {
                checked_duration(now, previous).map(|duration| duration.as_nanos())
            })
            .transpose()?;
        let (metal_render_readback_ns, metal_draws, metal_gpu_command_ns, metal_gpu_timed_draws) =
            match (&self.metal, first_metal) {
                (Some(profile), Some(first)) => {
                    let last = profile.snapshot()?;
                    let draws = last
                        .draws
                        .checked_sub(first.draws)
                        .ok_or("Metal profile draw count decreased")?;
                    let elapsed = last
                        .elapsed_ns
                        .checked_sub(first.elapsed_ns)
                        .ok_or("Metal profile duration decreased")?;
                    let gpu_elapsed = last
                        .gpu_ns
                        .checked_sub(first.gpu_ns)
                        .ok_or("Metal GPU profile duration decreased")?;
                    let gpu_draws = last
                        .gpu_timed_draws
                        .checked_sub(first.gpu_timed_draws)
                        .ok_or("Metal GPU profile draw count decreased")?;
                    if gpu_draws > draws {
                        return Err("Metal GPU profile draw count exceeds total draws".to_owned());
                    }
                    (
                        (draws != 0).then_some(elapsed),
                        draws,
                        (draws != 0 && gpu_draws == draws).then_some(gpu_elapsed),
                        gpu_draws,
                    )
                }
                _ => (None, 0, None, 0),
            };
        self.pending_input = None;
        self.last_present = Some((sequence, now));
        Ok(FrameTiming {
            sequence,
            input_to_present_ns,
            present_to_present_ns,
            metal_render_readback_ns,
            metal_draws,
            metal_gpu_command_ns,
            metal_gpu_timed_draws,
        })
    }
}

fn checked_duration(later: Instant, earlier: Instant) -> Result<Duration, String> {
    later
        .checked_duration_since(earlier)
        .ok_or_else(|| "frame profile clock moved backwards".to_owned())
}

pub struct FrameTiming {
    sequence: u64,
    input_to_present_ns: u128,
    present_to_present_ns: Option<u128>,
    metal_render_readback_ns: Option<u128>,
    metal_draws: u64,
    metal_gpu_command_ns: Option<u128>,
    metal_gpu_timed_draws: u64,
}

impl FrameTiming {
    pub fn report_line(&self) -> String {
        format!(
            "frame-profile sequence={} input_to_present_ns={} present_to_present_ns={} metal_render_readback_ns={} metal_draws={} metal_gpu_command_ns={} metal_gpu_timed_draws={}",
            self.sequence,
            self.input_to_present_ns,
            optional_number(self.present_to_present_ns),
            optional_number(self.metal_render_readback_ns),
            self.metal_draws,
            optional_number(self.metal_gpu_command_ns),
            self.metal_gpu_timed_draws,
        )
    }
}

fn optional_number(value: Option<u128>) -> String {
    value.map_or_else(|| "none".to_owned(), |value| value.to_string())
}

/// Entry scheduler steps and accumulated DBT counters, with worker-wall rates.
/// The DBT counters may also include initialization and shutdown phases.
pub fn session_profile_line(
    entry_guest_steps: usize,
    metrics: DbtMetrics,
    elapsed: Duration,
) -> String {
    let elapsed_ns = elapsed.as_nanos();
    let rate = |count: usize| (count as u128 * 1_000_000_000).checked_div(elapsed_ns);
    let hits = metrics.cache_hits as u128;
    let lookups = hits + metrics.cache_misses as u128;
    let hit_rate_ppm = (hits * 1_000_000).checked_div(lookups);
    format!(
        "session-profile elapsed_ns={elapsed_ns} entry_guest_steps={entry_guest_steps} entry_guest_steps_per_s={} dbt_instructions={} dbt_instructions_per_s={} dbt_cache_hits={} dbt_cache_misses={} dbt_cache_hit_rate_ppm={} dbt_dispatches={} service_calls={}",
        optional_number(rate(entry_guest_steps)),
        metrics.instructions_executed,
        optional_number(rate(metrics.instructions_executed)),
        metrics.cache_hits,
        metrics.cache_misses,
        optional_number(hit_rate_ppm),
        metrics.dbt_dispatches,
        metrics.service_calls,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_frames_distinguish_input_latency_from_cadence() {
        let start = Instant::now();
        let mut profile = FrameProfiler::new(None);
        profile.begin_input(start).unwrap();
        assert_eq!(
            profile
                .present(1, start + Duration::from_nanos(12))
                .unwrap()
                .report_line(),
            "frame-profile sequence=1 input_to_present_ns=12 present_to_present_ns=none metal_render_readback_ns=none metal_draws=0 metal_gpu_command_ns=none metal_gpu_timed_draws=0"
        );
        profile
            .begin_input(start + Duration::from_nanos(100))
            .unwrap();
        assert_eq!(
            profile
                .present(2, start + Duration::from_nanos(130))
                .unwrap()
                .report_line(),
            "frame-profile sequence=2 input_to_present_ns=30 present_to_present_ns=118 metal_render_readback_ns=none metal_draws=0 metal_gpu_command_ns=none metal_gpu_timed_draws=0"
        );
    }

    #[test]
    fn successful_metal_durations_are_scoped_to_each_input() {
        let start = Instant::now();
        let metal = Arc::new(MetalRenderProfile::default());
        let mut profile = FrameProfiler::new(Some(Arc::clone(&metal)));
        metal
            .record(Duration::from_nanos(99), Some(Duration::from_nanos(50)))
            .unwrap();
        profile.begin_input(start).unwrap();
        metal
            .record(Duration::from_nanos(7), Some(Duration::from_nanos(1)))
            .unwrap();
        metal
            .record(Duration::from_nanos(11), Some(Duration::from_nanos(5)))
            .unwrap();
        let frame = profile
            .present(1, start + Duration::from_nanos(50))
            .unwrap();
        assert_eq!(frame.metal_render_readback_ns, Some(18));
        assert_eq!(frame.metal_draws, 2);
        assert_eq!(frame.metal_gpu_command_ns, Some(6));
        assert_eq!(frame.metal_gpu_timed_draws, 2);
        metal
            .record(Duration::from_nanos(200), Some(Duration::from_nanos(150)))
            .unwrap();
        profile
            .begin_input(start + Duration::from_nanos(300))
            .unwrap();
        let frame = profile
            .present(2, start + Duration::from_nanos(500))
            .unwrap();
        assert_eq!(frame.metal_render_readback_ns, None);
        assert_eq!(frame.metal_draws, 0);
        assert_eq!(frame.metal_gpu_command_ns, None);
        assert_eq!(frame.metal_gpu_timed_draws, 0);
        profile
            .begin_input(start + Duration::from_nanos(510))
            .unwrap();
        metal.record(Duration::ZERO, None).unwrap();
        let frame = profile
            .present(3, start + Duration::from_nanos(520))
            .unwrap();
        assert_eq!(frame.metal_render_readback_ns, Some(0));
        assert_eq!(frame.metal_draws, 1);
        assert_eq!(frame.metal_gpu_command_ns, None);
        assert_eq!(frame.metal_gpu_timed_draws, 0);
        profile
            .begin_input(start + Duration::from_nanos(530))
            .unwrap();
        metal.record(Duration::from_nanos(9), None).unwrap();
        metal
            .record(Duration::from_nanos(12), Some(Duration::from_nanos(4)))
            .unwrap();
        let frame = profile
            .present(4, start + Duration::from_nanos(550))
            .unwrap();
        assert_eq!(frame.metal_render_readback_ns, Some(21));
        assert_eq!(frame.metal_draws, 2);
        assert_eq!(frame.metal_gpu_command_ns, None);
        assert_eq!(frame.metal_gpu_timed_draws, 1);
        profile
            .begin_input(start + Duration::from_nanos(560))
            .unwrap();
        metal
            .record(Duration::from_nanos(8), Some(Duration::from_nanos(3)))
            .unwrap();
        let frame = profile
            .present(5, start + Duration::from_nanos(570))
            .unwrap();
        assert_eq!(frame.metal_gpu_command_ns, Some(3));
        assert_eq!(frame.metal_gpu_timed_draws, 1);
    }

    #[test]
    fn invalid_order_and_backwards_clock_preserve_state() {
        let start = Instant::now();
        let later = start + Duration::from_nanos(5);
        let mut profile = FrameProfiler::new(None);
        assert!(profile.present(1, start).is_err());
        profile.begin_input(later).unwrap();
        assert!(profile.begin_input(later).is_err());
        assert!(profile.present(1, start).is_err());
        assert!(profile.present(2, later).is_err());
        assert!(profile.present(1, later).is_ok());
        assert!(profile.begin_input(start).is_err());
        assert!(profile.begin_input(later).is_ok());
        assert!(profile.present(2, later).is_ok());
    }

    #[test]
    fn session_rates_use_elapsed_nanoseconds_and_lookup_count() {
        let metrics = DbtMetrics {
            instructions_executed: 47,
            cache_hits: 2,
            cache_misses: 1,
            dbt_dispatches: 3,
            service_calls: 4,
            ..DbtMetrics::default()
        };
        assert_eq!(
            session_profile_line(50, metrics, Duration::from_millis(500)),
            "session-profile elapsed_ns=500000000 entry_guest_steps=50 entry_guest_steps_per_s=100 dbt_instructions=47 dbt_instructions_per_s=94 dbt_cache_hits=2 dbt_cache_misses=1 dbt_cache_hit_rate_ppm=666666 dbt_dispatches=3 service_calls=4"
        );
        assert_eq!(
            session_profile_line(0, DbtMetrics::default(), Duration::ZERO),
            "session-profile elapsed_ns=0 entry_guest_steps=0 entry_guest_steps_per_s=none dbt_instructions=0 dbt_instructions_per_s=none dbt_cache_hits=0 dbt_cache_misses=0 dbt_cache_hit_rate_ppm=none dbt_dispatches=0 service_calls=0"
        );
    }
}
