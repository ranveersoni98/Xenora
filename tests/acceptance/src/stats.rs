// SPDX-License-Identifier: GPL-3.0-or-later

//! Summary statistics for benchmark samples. Percentiles interpolate linearly
//! between the two nearest ranks. No sample is discarded.

/// Statistics of one metric's samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stats {
    pub n: usize,
    pub median: f64,
    pub p95: f64,
    pub p99: f64,
    pub min: f64,
    pub max: f64,
    pub q1: f64,
    pub q3: f64,
    /// Median absolute deviation from the median.
    pub mad: f64,
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    let position = fraction * (sorted.len() - 1) as f64;
    let (lower, upper) = (position.floor() as usize, position.ceil() as usize);
    sorted[lower] + (sorted[upper] - sorted[lower]) * (position - lower as f64)
}

impl Stats {
    /// `None` when there are no samples or one is not a finite number.
    pub fn of(samples: &[f64]) -> Option<Self> {
        if samples.is_empty() || samples.iter().any(|value| !value.is_finite()) {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let median = percentile(&sorted, 0.5);
        let mut deviations: Vec<f64> = sorted.iter().map(|v| (v - median).abs()).collect();
        deviations.sort_by(f64::total_cmp);
        Some(Self {
            n: sorted.len(),
            median,
            p95: percentile(&sorted, 0.95),
            p99: percentile(&sorted, 0.99),
            min: sorted[0],
            max: sorted[sorted.len() - 1],
            q1: percentile(&sorted, 0.25),
            q3: percentile(&sorted, 0.75),
            mad: percentile(&deviations, 0.5),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_match_hand_computed_values() {
        // Ranks 0..4: median at rank 2, quartiles at ranks 1 and 3, p95 at 3.8.
        let stats = Stats::of(&[50.0, 10.0, 40.0, 20.0, 30.0]).unwrap();
        assert_eq!(stats.n, 5);
        assert_eq!((stats.min, stats.q1, stats.median), (10.0, 20.0, 30.0));
        assert_eq!((stats.q3, stats.max), (40.0, 50.0));
        assert!((stats.p95 - 48.0).abs() < 1e-9);
        assert!((stats.p99 - 49.6).abs() < 1e-9);
        assert_eq!(stats.mad, 10.0);
        // An even count interpolates the median.
        assert_eq!(Stats::of(&[1.0, 2.0]).unwrap().median, 1.5);
    }

    #[test]
    fn empty_or_non_finite_samples_are_refused() {
        assert_eq!(Stats::of(&[]), None);
        assert_eq!(Stats::of(&[1.0, f64::NAN]), None);
        assert_eq!(Stats::of(&[f64::INFINITY]), None);
    }
}
