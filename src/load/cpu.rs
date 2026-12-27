//! CPU load generator built on a dedicated `rayon` thread pool.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rayon::{ThreadPool, ThreadPoolBuilder};

use super::{CpuStats, LoadError, LoadGenerator, LoadStats};

const ITERATIONS_PER_CHECK: u64 = 1024;

/// Default load: every logical core except one, so the system stays usable.
/// On a single-core machine the default is 0% (no load).
pub fn default_cpu_percent(cpu_count: usize) -> f32 {
    if cpu_count <= 1 {
        0.0
    } else {
        (cpu_count - 1) as f32 * 100.0 / cpu_count as f32
    }
}

/// Number of busy worker threads for `percent` of logical cores.
/// Any value below 100% leaves at least one core free; 100% is the only way
/// to load all cores.
pub fn workers_for_percent(cpu_count: usize, percent: f32) -> usize {
    if cpu_count == 0 || !percent.is_finite() || percent <= 0.0 {
        return 0;
    }
    if percent >= 100.0 {
        return cpu_count;
    }
    let raw = (cpu_count as f64 * f64::from(percent) / 100.0 + 1e-6).floor() as usize;
    raw.min(cpu_count - 1)
}

pub struct CpuLoad {
    cpu_count: usize,
    target_system_percent: f32,
    worker_threads: usize,
    pool: Option<ThreadPool>,
    stop: Arc<AtomicBool>,
    iterations: Arc<AtomicU64>,
}

impl CpuLoad {
    pub fn new(cpu_count: usize, target_system_percent: f32) -> Self {
        let worker_threads = workers_for_percent(cpu_count, target_system_percent);
        Self {
            cpu_count,
            target_system_percent,
            worker_threads,
            pool: None,
            stop: Arc::new(AtomicBool::new(false)),
            iterations: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl LoadGenerator for CpuLoad {
    fn start(&mut self) -> Result<(), LoadError> {
        if !self.target_system_percent.is_finite()
            || !(0.0..=100.0).contains(&self.target_system_percent)
        {
            return Err(LoadError::InvalidParameters(
                "CPU: процент должен быть от 0 до 100".to_string(),
            ));
        }
        if self.pool.is_some() {
            return Err(LoadError::AlreadyRunning);
        }
        if self.cpu_count == 0 || self.worker_threads == 0 {
            return Err(LoadError::InvalidParameters(
                "CPU: выбрано 0 потоков — увеличьте процент нагрузки".to_string(),
            ));
        }

        self.stop = Arc::new(AtomicBool::new(false));
        self.iterations = Arc::new(AtomicU64::new(0));

        let pool = ThreadPoolBuilder::new()
            .num_threads(self.worker_threads)
            .thread_name(|index| format!("stressdeck-cpu-{index}"))
            .build()?;

        for _ in 0..self.worker_threads {
            let stop = Arc::clone(&self.stop);
            let iterations = Arc::clone(&self.iterations);
            pool.spawn(move || busy_loop(&stop, &iterations));
        }

        self.pool = Some(pool);
        Ok(())
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(pool) = self.pool.take() {
            // Dropping the pool terminates and joins its workers; the busy
            // loops observe `stop` and exit within ITERATIONS_PER_CHECK steps.
            drop(pool);
        }
    }

    fn stats(&self) -> LoadStats {
        LoadStats::Cpu(CpuStats {
            running: self.pool.is_some() && !self.stop.load(Ordering::Relaxed),
            worker_threads: self.worker_threads,
            target_system_percent: self.target_system_percent,
            iterations: self.iterations.load(Ordering::Relaxed),
        })
    }
}

impl Drop for CpuLoad {
    fn drop(&mut self) {
        <Self as LoadGenerator>::stop(self);
    }
}

fn busy_loop(stop: &AtomicBool, iterations: &AtomicU64) {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    while !stop.load(Ordering::Relaxed) {
        for _ in 0..ITERATIONS_PER_CHECK {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state ^= state >> 33;
            state = std::hint::black_box(state);
        }
        iterations.fetch_add(ITERATIONS_PER_CHECK, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_percent_leaves_one_core_free() {
        assert_eq!(default_cpu_percent(4), 75.0);
        assert_eq!(default_cpu_percent(8), 87.5);
        assert_eq!(workers_for_percent(4, default_cpu_percent(4)), 3);
        assert_eq!(workers_for_percent(8, default_cpu_percent(8)), 7);
        assert_eq!(default_cpu_percent(1), 0.0);
        assert_eq!(workers_for_percent(1, default_cpu_percent(1)), 0);
    }

    #[test]
    fn full_load_requires_explicit_hundred_percent() {
        assert_eq!(workers_for_percent(8, 100.0), 8);
        assert_eq!(workers_for_percent(8, 99.0), 7);
        assert_eq!(workers_for_percent(8, 50.0), 4);
        assert_eq!(workers_for_percent(8, 0.0), 0);
        assert_eq!(workers_for_percent(8, -5.0), 0);
        assert_eq!(workers_for_percent(8, f32::NAN), 0);
    }

    #[test]
    fn cpu_load_starts_and_stops() {
        let mut load = CpuLoad::new(2, 50.0);
        let before = load.stats();
        assert!(matches!(
            before,
            LoadStats::Cpu(CpuStats {
                running: false,
                worker_threads: 1,
                ..
            })
        ));

        assert!(load.start().is_ok());
        std::thread::sleep(std::time::Duration::from_millis(30));
        let running = load.stats();
        match running {
            LoadStats::Cpu(stats) => {
                assert!(stats.running);
                assert_eq!(stats.worker_threads, 1);
                assert!(stats.iterations > 0);
            }
            LoadStats::Http(_) => panic!("ожидалась статистика CPU"),
            LoadStats::Memory(_) => panic!("ожидалась статистика CPU"),
        }

        load.stop();
        let after = load.stats();
        match after {
            LoadStats::Cpu(stats) => {
                assert!(!stats.running);
                assert_eq!(stats.worker_threads, 1);
            }
            LoadStats::Http(_) => panic!("ожидалась статистика CPU"),
            LoadStats::Memory(_) => panic!("ожидалась статистика CPU"),
        }
    }

    #[test]
    fn cpu_load_rejects_zero_workers_and_double_start() {
        let mut empty = CpuLoad::new(8, 0.0);
        assert!(matches!(
            empty.start(),
            Err(LoadError::InvalidParameters(_))
        ));

        let mut load = CpuLoad::new(2, 50.0);
        assert!(load.start().is_ok());
        assert!(matches!(load.start(), Err(LoadError::AlreadyRunning)));
        load.stop();
    }
}
