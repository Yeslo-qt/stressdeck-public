//! CPU benchmark (part of mode 4): a fixed amount of mixed integer/float work,
//! run single-threaded and then on all logical cores of a dedicated pool.
//!
//! Score = million iterations per second. The total iteration count is the
//! same for both phases, so the scores are directly comparable.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rayon::{ThreadPool, ThreadPoolBuilder};

use super::BenchError;
use crate::bench::CPU_BENCH_ITERATIONS;

/// Iterations between cancellation checks.
const CHUNK: u64 = 1_000_000;

/// Result of one CPU benchmark phase.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuBenchResult {
    pub elapsed: Duration,
    pub iterations: u64,
    /// Million iterations per second.
    pub score: f64,
    /// `true` when the phase was interrupted by the user.
    pub stopped: bool,
}

/// One chunk of mixed integer/float work: hashing plus a floating-point mix.
/// The result flows through `black_box` so the optimizer cannot remove it.
fn work_chunk(state: u64, float: f64) -> (u64, f64) {
    let mut state = state;
    let mut float = float;
    for _ in 0..CHUNK {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        float = (float + state as f64 * 0.5).sqrt();
    }
    (state, float)
}

/// Runs `total` iterations in the current thread, reporting progress into
/// `progress` and checking `stop` between chunks. `total` must be a multiple
/// of [`CHUNK`].
fn run_sequential(total: u64, stop: &AtomicBool, progress: &AtomicU64) -> (u64, bool) {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut float = 1.0_f64;
    let mut completed = 0_u64;
    while completed < total {
        if stop.load(Ordering::Relaxed) {
            return (completed, true);
        }
        (state, float) = work_chunk(state, float);
        completed += CHUNK;
        progress.store(completed, Ordering::Relaxed);
    }
    std::hint::black_box((state, float));
    (completed, false)
}

/// Splits `total` iterations across `threads` workers of `pool`.
/// Workers pull whole chunks from a shared counter, so the total amount of
/// work is exactly `total` regardless of the thread count and the pool stays
/// load-balanced. The cancel flag and the progress counter are shared
/// through `Arc`. `total` must be a multiple of [`CHUNK`].
fn run_parallel(
    pool: &ThreadPool,
    threads: usize,
    total: u64,
    stop: &Arc<AtomicBool>,
    progress: &Arc<AtomicU64>,
) -> (u64, bool) {
    let next_chunk = Arc::new(AtomicU64::new(0));
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    for _ in 0..threads {
        let stop = Arc::clone(stop);
        let progress = Arc::clone(progress);
        let next_chunk = Arc::clone(&next_chunk);
        let tx = tx.clone();
        pool.spawn(move || {
            let mut state = 0x9E37_79B9_7F4A_7C15_u64;
            let mut float = 1.0_f64;
            loop {
                if stop.load(Ordering::Relaxed) {
                    let _ = tx.send(true);
                    return;
                }
                let chunk_index = next_chunk.fetch_add(1, Ordering::Relaxed);
                if chunk_index >= total / CHUNK {
                    std::hint::black_box((state, float));
                    let _ = tx.send(false);
                    return;
                }
                (state, float) = work_chunk(state, float);
                progress.fetch_add(CHUNK, Ordering::Relaxed);
            }
        });
    }
    drop(tx);
    let mut interrupted = false;
    for _ in 0..threads {
        match rx.recv() {
            Ok(true) | Err(_) => interrupted = true,
            Ok(false) => {}
        }
    }
    (total, interrupted)
}

/// Score in million iterations per second; 0 for empty or zero-time runs.
fn score(iterations: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return 0.0;
    }
    iterations as f64 / 1_000_000.0 / secs
}

/// Runs the single-threaded phase with the standard fixed workload.
pub fn bench_single(stop: &AtomicBool) -> CpuBenchResult {
    bench_single_with(CPU_BENCH_ITERATIONS, stop)
}

/// Runs the single-threaded phase over `total` iterations (a multiple of
/// [`CHUNK`]).
fn bench_single_with(total: u64, stop: &AtomicBool) -> CpuBenchResult {
    let progress = AtomicU64::new(0);
    let started = Instant::now();
    let (iterations, interrupted) = run_sequential(total, stop, &progress);
    let elapsed = started.elapsed();
    CpuBenchResult {
        elapsed,
        iterations,
        score: if interrupted {
            0.0
        } else {
            score(iterations, elapsed)
        },
        stopped: interrupted,
    }
}

/// Runs the multi-threaded phase on a dedicated pool with `threads` workers
/// and the standard fixed workload. The cancel flag is shared, so a stop is
/// observed by all workers.
pub fn bench_multi(threads: usize, stop: &Arc<AtomicBool>) -> Result<CpuBenchResult, BenchError> {
    bench_multi_with(CPU_BENCH_ITERATIONS, threads, stop)
}

/// Runs the multi-threaded phase over `total` iterations (a multiple of
/// [`CHUNK`]).
fn bench_multi_with(
    total: u64,
    threads: usize,
    stop: &Arc<AtomicBool>,
) -> Result<CpuBenchResult, BenchError> {
    let threads = threads.max(1);
    let pool = ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|index| format!("stressdeck-bench-cpu-{index}"))
        .build()?;
    let progress = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let (iterations, interrupted) = run_parallel(&pool, threads, total, stop, &progress);
    let elapsed = started.elapsed();
    Ok(CpuBenchResult {
        elapsed,
        iterations,
        score: if interrupted {
            0.0
        } else {
            score(iterations, elapsed)
        },
        stopped: interrupted,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use super::*;

    /// Small workload for tests: 2 million iterations (two chunks).
    const TEST_ITERATIONS: u64 = 2 * CHUNK;

    #[test]
    fn single_thread_completes_full_work_and_scores() {
        let stop = AtomicBool::new(false);
        let result = bench_single_with(TEST_ITERATIONS, &stop);
        assert!(!result.stopped);
        assert_eq!(result.iterations, TEST_ITERATIONS);
        assert!(result.elapsed > Duration::ZERO);
        assert!(result.score > 0.0);
    }

    #[test]
    fn multi_thread_completes_full_work_and_scores() {
        let stop = Arc::new(AtomicBool::new(false));
        let result = bench_multi_with(TEST_ITERATIONS, 4, &stop).expect("пул должен создаваться");
        assert!(!result.stopped);
        assert_eq!(result.iterations, TEST_ITERATIONS);
        assert!(result.score > 0.0);
    }

    #[test]
    fn stop_flag_interrupts_sequential_bench() {
        let stop = AtomicBool::new(true);
        let result = bench_single_with(TEST_ITERATIONS, &stop);
        assert!(result.stopped);
        assert!(result.iterations < TEST_ITERATIONS);
        assert_eq!(result.score, 0.0);
    }

    #[test]
    fn stop_flag_interrupts_multi_thread_bench() {
        let stop = Arc::new(AtomicBool::new(true));
        let result = bench_multi_with(TEST_ITERATIONS, 2, &stop).expect("пул должен создаваться");
        assert!(result.stopped);
        assert_eq!(result.iterations, TEST_ITERATIONS);
    }

    #[test]
    fn standard_workload_is_a_multiple_of_chunk() {
        assert!(CPU_BENCH_ITERATIONS.is_multiple_of(CHUNK));
    }

    #[test]
    fn score_formula_is_million_iterations_per_second() {
        assert_eq!(score(100_000_000, Duration::from_secs(2)), 50.0);
        assert_eq!(score(0, Duration::from_secs(1)), 0.0);
        assert_eq!(score(100, Duration::ZERO), 0.0);
    }

    #[test]
    fn parallel_progress_is_reported_until_done() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .expect("пул должен создаваться");
        let stop = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        let (iterations, interrupted) = run_parallel(&pool, 2, TEST_ITERATIONS, &stop, &progress);
        assert_eq!(iterations, TEST_ITERATIONS);
        assert!(!interrupted);
        assert_eq!(progress.load(Ordering::Relaxed), TEST_ITERATIONS);
    }
}
