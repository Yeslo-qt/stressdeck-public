//! Benchmarks: command bench (mode 3) and hardware bench (mode 4).
//!
//! Every benchmark runs a fixed amount of work so its score is comparable
//! between runs:
//! - CPU: 100 million mixed integer/float iterations, single-threaded and
//!   multi-threaded (all logical cores). Score = million iterations per second.
//! - Disk: sequential write and read of 256 MiB without the OS cache.
//!   Score = MiB per second.
//! - Command bench: K runs of an external command; the reported statistics
//!   are min/mean/max/stddev of the run durations plus exit codes.

pub mod command;
pub mod cpu;
pub mod disk;

use std::time::Duration;

use thiserror::Error;

/// Mixed integer/float iterations performed by the CPU benchmark.
pub const CPU_BENCH_ITERATIONS: u64 = 100_000_000;

/// Bytes written and read by the disk benchmark.
pub const DISK_BENCH_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum BenchError {
    #[error("некорректные параметры бенчмарка: {0}")]
    InvalidParameters(String),
    #[error("не удалось создать пул потоков: {0}")]
    ThreadPool(#[from] rayon::ThreadPoolBuildError),
}

/// min/mean/max/stddev of a set of durations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeStats {
    pub min: Duration,
    pub mean: Duration,
    pub max: Duration,
    pub stddev: Duration,
}

/// Computes [`TimeStats`] over `durations`; `None` when the slice is empty.
/// The standard deviation is the population standard deviation.
pub fn time_stats(durations: &[Duration]) -> Option<TimeStats> {
    let (min, max) = durations.iter().fold((None, None), |(min, max), value| {
        (
            match min {
                None => Some(*value),
                Some(current) => Some(current.min(*value)),
            },
            match max {
                None => Some(*value),
                Some(current) => Some(current.max(*value)),
            },
        )
    });
    let (Some(min), Some(max)) = (min, max) else {
        return None;
    };
    let total: Duration = durations.iter().sum();
    let count = durations.len() as f64;
    let mean_secs = total.as_secs_f64() / count;
    let variance: f64 = durations
        .iter()
        .map(|duration| {
            let diff = duration.as_secs_f64() - mean_secs;
            diff * diff
        })
        .sum::<f64>()
        / count;
    Some(TimeStats {
        min,
        mean: Duration::from_secs_f64(mean_secs),
        max,
        stddev: Duration::from_secs_f64(variance.sqrt()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_stats_empty_is_none() {
        assert!(time_stats(&[]).is_none());
    }

    #[test]
    fn time_stats_matches_manual_computation() {
        let durations = [
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(300),
            Duration::from_millis(400),
            Duration::from_millis(500),
        ];
        let stats = time_stats(&durations).expect("статистика должна считаться");
        assert_eq!(stats.min, Duration::from_millis(100));
        assert_eq!(stats.max, Duration::from_millis(500));
        assert_eq!(stats.mean, Duration::from_millis(300));
        // Population stddev of {100..500} step 100 is sqrt(20000) ≈ 141.4 ms.
        let expected = Duration::from_secs_f64(20_000_f64.sqrt() / 1000.0);
        assert!(
            (stats.stddev.as_secs_f64() - expected.as_secs_f64()).abs() < 1e-9,
            "stddev = {:?}, ожидалось около {:?}",
            stats.stddev,
            expected
        );
    }

    #[test]
    fn time_stats_single_run_has_zero_stddev() {
        let durations = [Duration::from_millis(250)];
        let stats = time_stats(&durations).expect("статистика должна считаться");
        assert_eq!(stats.min, Duration::from_millis(250));
        assert_eq!(stats.mean, Duration::from_millis(250));
        assert_eq!(stats.max, Duration::from_millis(250));
        assert_eq!(stats.stddev, Duration::ZERO);
    }
}
