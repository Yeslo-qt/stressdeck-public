//! Load generators: CPU, memory and HTTP.
//!
//! Every generator implements [`LoadGenerator`] and reports its state through
//! [`LoadStats`], so the runner and the UI do not depend on concrete types.

pub mod cpu;
pub mod http;
pub mod memory;

use std::collections::TryReserveError;
use std::time::Duration;

use rayon::ThreadPoolBuildError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LoadError {
    #[error(
        "недостаточно свободной памяти: запрошено {requested_mib} МиБ, доступно {available_mib} МиБ, нужно оставить свободными {required_free_mib} МиБ (максимум {max_request_mib} МиБ)"
    )]
    InsufficientMemory {
        requested_mib: u64,
        available_mib: u64,
        required_free_mib: u64,
        max_request_mib: u64,
    },
    #[error("не удалось выделить память: {0}")]
    Allocation(#[from] TryReserveError),
    #[error("не удалось создать пул потоков CPU: {0}")]
    ThreadPool(#[from] ThreadPoolBuildError),
    #[error("не удалось запустить поток: {0}")]
    Io(#[from] std::io::Error),
    #[error("некорректные параметры нагрузки: {0}")]
    InvalidParameters(String),
    #[error("некорректный URL: {0}")]
    InvalidUrl(String),
    #[error("HTTP разрешён только на loopback-адреса: {host} -> {address}")]
    NonLoopbackUrl { host: String, address: String },
    #[error("хост {host} не вернул ни одного адреса")]
    NoAddresses { host: String },
    #[error("не удалось разрешить хост {host}: {message}")]
    Resolve { host: String, message: String },
    #[error("URL со схемой {0}: поддерживается только http")]
    UnsupportedScheme(String),
    #[error("не удалось подготовить HTTP-клиент: {0}")]
    HttpClient(String),
    #[error("не удалось создать runtime HTTP: {0}")]
    HttpRuntime(String),
    #[error("не удалось создать гистограмму задержек: {0}")]
    Histogram(String),
    #[error("нагрузка уже запущена")]
    AlreadyRunning,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuStats {
    pub running: bool,
    pub worker_threads: usize,
    pub target_system_percent: f32,
    pub iterations: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemoryStats {
    pub running: bool,
    pub allocated_bytes: u64,
    pub target_bytes: u64,
    pub touches: u64,
}

/// Response latency percentiles over successful HTTP requests, in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LatencyStats {
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HttpStats {
    pub running: bool,
    pub target_rps: f64,
    /// Completed requests (successful and failed) per second of elapsed time.
    pub actual_rps: f64,
    pub succeeded: u64,
    /// Failed requests, excluding requests skipped by the scheduler.
    pub errors: u64,
    /// Schedule slots skipped because concurrency was saturated or the
    /// scheduler fell behind.
    pub missed: u64,
    pub timeouts: u64,
    pub connect_errors: u64,
    pub request_errors: u64,
    pub status_errors: u64,
    /// Non-2xx HTTP status counts: `(status code, count)` sorted by code.
    pub status_counts: Vec<(u16, u64)>,
    /// Share of errors and missed requests in all accounted schedule slots.
    pub error_ratio: f64,
    /// Latency from the planned send moment to the complete response.
    pub latency: Option<LatencyStats>,
    pub probe_latency_ms: Option<f64>,
    pub probe_errors: u64,
    pub elapsed: Duration,
}

impl HttpStats {
    /// Statistics of a generator that has not run yet.
    pub fn empty(target_rps: f64) -> Self {
        Self {
            running: false,
            target_rps,
            actual_rps: 0.0,
            succeeded: 0,
            errors: 0,
            missed: 0,
            timeouts: 0,
            connect_errors: 0,
            request_errors: 0,
            status_errors: 0,
            status_counts: Vec::new(),
            error_ratio: 0.0,
            latency: None,
            probe_latency_ms: None,
            probe_errors: 0,
            elapsed: Duration::ZERO,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LoadStats {
    Cpu(CpuStats),
    Memory(MemoryStats),
    Http(HttpStats),
}

pub trait LoadGenerator: Send {
    fn start(&mut self) -> Result<(), LoadError>;
    fn stop(&mut self);
    fn stats(&self) -> LoadStats;
}
