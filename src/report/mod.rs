//! JSON reports: written after every stress test and every benchmark into the
//! reports directory (by default `reports/` in the current working directory).
//!
//! Reports are pretty-printed JSON with every non-ASCII character escaped as
//! `\uXXXX`, so the files are pure ASCII: they parse identically in any JSON
//! parser and in Windows PowerShell 5.1 `Get-Content -Raw | ConvertFrom-Json`
//! regardless of the default console encoding.
//!
//! Units used in reports: durations are milliseconds (`*_ms`, floats unless
//! noted), memory sizes are bytes (`*_bytes`), HTTP latencies are microseconds
//! (`*_us`), CPU benchmark scores are million iterations per second and disk
//! benchmark scores are MiB per second.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use thiserror::Error;

use crate::bench::command::{CommandBenchResult, CommandOutcome};
use crate::bench::cpu::CpuBenchResult;
use crate::bench::disk::{CHUNK_SIZE, DiskBenchResult, DiskPhaseResult};
use crate::bench::{CPU_BENCH_ITERATIONS, DISK_BENCH_BYTES, TimeStats};
use crate::load::http::HttpParams;
use crate::load::{LatencyStats, LoadStats};
use crate::monitor::TreeSnapshot;
use crate::runner::{
    CommandBenchRequest, FinishReason, HardwareBenchResult, LoadSpec, StressRequest, TargetLoss,
};

pub const SCHEMA_VERSION: u32 = 1;

const TOOL_NAME: &str = "stressdeck";
const TOOL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How many numbered suffixes are tried when a report file name is taken.
const MAX_NAME_ATTEMPTS: u32 = 1000;

/// File names and other strings for messages.
const STRESS_PREFIX: &str = "stress";
const COMMAND_BENCH_PREFIX: &str = "command-bench";
const HARDWARE_BENCH_PREFIX: &str = "hardware-bench";

/// Result of saving a report, carried to the UI to show the file path or the
/// reason why the report was not written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportStatus {
    Written(PathBuf),
    Failed(String),
}

impl ReportStatus {
    /// Text shown in the TUI.
    pub fn label(&self) -> String {
        match self {
            Self::Written(path) => format!("Отчёт: {}", path.display()),
            Self::Failed(error) => format!("Отчёт не записан: {error}"),
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

impl From<Result<PathBuf, ReportError>> for ReportStatus {
    fn from(result: Result<PathBuf, ReportError>) -> Self {
        match result {
            Ok(path) => Self::Written(path),
            Err(error) => Self::Failed(error.to_string()),
        }
    }
}

#[derive(Debug, Error)]
pub enum ReportError {
    #[error("не удалось создать каталог отчётов {path}: {source}")]
    CreateDir {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("не удалось сериализовать отчёт: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("не удалось записать отчёт {path}: {source}")]
    Write {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("не удалось подобрать свободное имя файла отчёта в {path}")]
    NoFreeName { path: String },
}

// ---------------------------------------------------------------------------
// Time formatting (UTC without external date crates)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UtcDateTime {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
}

impl UtcDateTime {
    fn from_system_time(time: SystemTime) -> Self {
        let secs = time
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        let days = (secs / 86_400) as i64;
        let rem = secs % 86_400;
        let (year, month, day) = civil_from_days(days);
        Self {
            year,
            month,
            day,
            hour: (rem / 3_600) as u32,
            minute: ((rem % 3_600) / 60) as u32,
            second: (rem % 60) as u32,
        }
    }

    /// ISO-8601 UTC timestamp, e.g. `2026-12-26T15:30:45Z`.
    fn iso8601(self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// Compact timestamp for file names, e.g. `20261226-153045`.
    fn file_stamp(self) -> String {
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// Converts days since 1970-01-01 to `(year, month, day)` using Howard
/// Hinnant's `civil_from_days` algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

// ---------------------------------------------------------------------------
// JSON escaping and file writing
// ---------------------------------------------------------------------------

/// Escapes every non-ASCII character as `\uXXXX` (a surrogate pair above
/// U+FFFF). JSON syntax and numbers emitted by `serde_json` are ASCII, so
/// non-ASCII characters can only occur inside string literals; escaping the
/// whole document keeps the result valid JSON and pure ASCII.
fn escape_non_ascii(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for character in json.chars() {
        if character.is_ascii() {
            out.push(character);
        } else {
            let mut units = [0_u16; 2];
            for &unit in character.encode_utf16(&mut units).iter() {
                // Writing to a String cannot fail.
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, Serialize)]
struct ToolInfo {
    name: &'static str,
    version: &'static str,
}

#[derive(Serialize)]
struct ReportFile<'a, T: Serialize> {
    schema_version: u32,
    kind: &'static str,
    generated_at: String,
    tool: ToolInfo,
    #[serde(flatten)]
    report: &'a T,
}

/// Creates the reports directory, serializes the report and writes it to a
/// new file `{prefix}-{YYYYMMDD-HHMMSS}.json` (with `-1`, `-2`, ... appended
/// if that name is already taken). Returns the path of the written file.
fn write_report<T: Serialize>(
    dir: &Path,
    prefix: &str,
    kind: &'static str,
    report: &T,
    now: SystemTime,
) -> Result<PathBuf, ReportError> {
    let stamp = UtcDateTime::from_system_time(now);
    let envelope = ReportFile {
        schema_version: SCHEMA_VERSION,
        kind,
        generated_at: stamp.iso8601(),
        tool: ToolInfo {
            name: TOOL_NAME,
            version: TOOL_VERSION,
        },
        report,
    };
    let json = escape_non_ascii(&serde_json::to_string_pretty(&envelope)?);
    let content = format!("{json}\n");

    fs::create_dir_all(dir).map_err(|source| ReportError::CreateDir {
        path: dir.display().to_string(),
        source,
    })?;

    let file_stamp = stamp.file_stamp();
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let name = if attempt == 0 {
            format!("{prefix}-{file_stamp}.json")
        } else {
            format!("{prefix}-{file_stamp}-{attempt}.json")
        };
        let path = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(source) = file.write_all(content.as_bytes()) {
                    let _ = fs::remove_file(&path);
                    return Err(ReportError::Write {
                        path: path.display().to_string(),
                        source,
                    });
                }
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(ReportError::Write {
                    path: path.display().to_string(),
                    source,
                });
            }
        }
    }
    Err(ReportError::NoFreeName {
        path: dir.display().to_string(),
    })
}

fn duration_ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

// ---------------------------------------------------------------------------
// Shared report pieces
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HttpParameters {
    pub url: String,
    pub rps: f64,
    pub concurrency: usize,
    pub timeout_ms: f64,
}

impl From<&HttpParams> for HttpParameters {
    fn from(params: &HttpParams) -> Self {
        Self {
            url: params.url.clone(),
            rps: params.rps,
            concurrency: params.concurrency,
            timeout_ms: duration_ms(params.timeout),
        }
    }
}

/// Loads run alongside a command bench (`with_load` in its parameters).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoadParameters {
    pub cpu_percent: f32,
    pub ram_bytes: u64,
    pub http: Option<HttpParameters>,
}

impl From<&LoadSpec> for LoadParameters {
    fn from(spec: &LoadSpec) -> Self {
        Self {
            cpu_percent: spec.cpu_percent,
            ram_bytes: spec.ram_bytes,
            http: spec.http.as_ref().map(HttpParameters::from),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DurationStatsReport {
    pub min_ms: f64,
    pub mean_ms: f64,
    pub max_ms: f64,
    pub stddev_ms: f64,
}

impl From<TimeStats> for DurationStatsReport {
    fn from(stats: TimeStats) -> Self {
        Self {
            min_ms: duration_ms(stats.min),
            mean_ms: duration_ms(stats.mean),
            max_ms: duration_ms(stats.max),
            stddev_ms: duration_ms(stats.stddev),
        }
    }
}

// ---------------------------------------------------------------------------
// Stress test report (modes 1 and 2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TargetInfo {
    pub pid: u32,
    pub name: String,
    pub start_time: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StressParameters {
    pub target: TargetInfo,
    pub cpu_percent: f32,
    pub ram_bytes: u64,
    pub http: Option<HttpParameters>,
    pub duration_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TargetLossReport {
    pub elapsed_ms: f64,
    pub pid_reused: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TargetSample {
    pub elapsed_ms: f64,
    pub process_count: usize,
    pub cpu_percent: f32,
    pub memory_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusCount {
    pub status: u16,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LatencyReport {
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

impl From<LatencyStats> for LatencyReport {
    fn from(stats: LatencyStats) -> Self {
        Self {
            p50_us: stats.p50_us,
            p95_us: stats.p95_us,
            p99_us: stats.p99_us,
            max_us: stats.max_us,
        }
    }
}

/// Statistics of one load generator. `type` is `cpu`, `memory` or `http`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LoadReport {
    Cpu {
        worker_threads: usize,
        target_system_percent: f32,
        iterations: u64,
    },
    Memory {
        target_bytes: u64,
        allocated_bytes: u64,
        touches: u64,
    },
    Http {
        target_rps: f64,
        actual_rps: f64,
        succeeded: u64,
        errors: u64,
        missed: u64,
        timeouts: u64,
        connect_errors: u64,
        request_errors: u64,
        status_errors: u64,
        status_counts: Vec<StatusCount>,
        error_ratio: f64,
        latency_us: Option<LatencyReport>,
        probe_latency_ms: Option<f64>,
        probe_errors: u64,
        elapsed_ms: f64,
    },
}

impl From<&LoadStats> for LoadReport {
    fn from(stats: &LoadStats) -> Self {
        match stats {
            LoadStats::Cpu(cpu) => Self::Cpu {
                worker_threads: cpu.worker_threads,
                target_system_percent: cpu.target_system_percent,
                iterations: cpu.iterations,
            },
            LoadStats::Memory(memory) => Self::Memory {
                target_bytes: memory.target_bytes,
                allocated_bytes: memory.allocated_bytes,
                touches: memory.touches,
            },
            LoadStats::Http(http) => Self::Http {
                target_rps: http.target_rps,
                actual_rps: http.actual_rps,
                succeeded: http.succeeded,
                errors: http.errors,
                missed: http.missed,
                timeouts: http.timeouts,
                connect_errors: http.connect_errors,
                request_errors: http.request_errors,
                status_errors: http.status_errors,
                status_counts: http
                    .status_counts
                    .iter()
                    .map(|&(status, count)| StatusCount { status, count })
                    .collect(),
                error_ratio: http.error_ratio,
                latency_us: http.latency.map(LatencyReport::from),
                probe_latency_ms: http.probe_latency_ms,
                probe_errors: http.probe_errors,
                elapsed_ms: duration_ms(http.elapsed),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StressResult {
    /// `time_elapsed`, `target_lost` or `user_stopped`.
    pub reason: &'static str,
    pub elapsed_ms: f64,
    pub duration_ms: f64,
    pub target_loss: Option<TargetLossReport>,
    pub samples_count: usize,
    pub loads: Vec<LoadReport>,
    /// CPU and RAM of the target process tree over time.
    pub target_samples: Vec<TargetSample>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StressReport {
    pub parameters: StressParameters,
    pub result: StressResult,
}

impl StressReport {
    pub fn build(
        request: &StressRequest,
        reason: FinishReason,
        elapsed: Duration,
        target_loss: Option<TargetLoss>,
        loads: &[LoadStats],
        samples: &[(Duration, TreeSnapshot)],
    ) -> Self {
        let reason_code = match reason {
            FinishReason::TimeElapsed => "time_elapsed",
            FinishReason::TargetLost => "target_lost",
            FinishReason::UserStopped => "user_stopped",
        };
        Self {
            parameters: StressParameters {
                target: TargetInfo {
                    pid: request.target.pid,
                    name: request.target_name.clone(),
                    start_time: request.target.start_time,
                },
                cpu_percent: request.cpu_percent,
                ram_bytes: request.ram_bytes,
                http: request.http.as_ref().map(HttpParameters::from),
                duration_ms: duration_ms(request.duration),
            },
            result: StressResult {
                reason: reason_code,
                elapsed_ms: duration_ms(elapsed),
                duration_ms: duration_ms(request.duration),
                target_loss: target_loss.map(|loss| TargetLossReport {
                    elapsed_ms: duration_ms(loss.elapsed),
                    pid_reused: loss.pid_reused,
                }),
                samples_count: samples.len(),
                loads: loads.iter().map(LoadReport::from).collect(),
                target_samples: samples
                    .iter()
                    .map(|(elapsed, tree)| TargetSample {
                        elapsed_ms: duration_ms(*elapsed),
                        process_count: tree.process_count,
                        cpu_percent: tree.cpu_percent,
                        memory_bytes: tree.memory_bytes,
                    })
                    .collect(),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Command bench report (mode 3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommandBenchParameters {
    pub program: String,
    pub args: Vec<String>,
    pub runs: usize,
    pub timeout_ms: f64,
    pub with_load: Option<LoadParameters>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommandRunReport {
    pub index: usize,
    pub duration_ms: f64,
    /// `exited`, `timed_out`, `stopped` or `spawn_failed`.
    pub status: &'static str,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommandBenchResultReport {
    pub stopped: bool,
    pub runs_requested: usize,
    pub runs_completed: usize,
    pub stats: Option<DurationStatsReport>,
    pub runs: Vec<CommandRunReport>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommandBenchReport {
    pub parameters: CommandBenchParameters,
    pub result: CommandBenchResultReport,
}

impl CommandBenchReport {
    pub fn build(request: &CommandBenchRequest, result: &CommandBenchResult) -> Self {
        let runs = result
            .runs
            .iter()
            .map(|run| {
                let (status, exit_code, error) = match &run.outcome {
                    CommandOutcome::Exited { code } => ("exited", *code, None),
                    CommandOutcome::TimedOut => ("timed_out", None, None),
                    CommandOutcome::Stopped => ("stopped", None, None),
                    CommandOutcome::SpawnFailed(message) => {
                        ("spawn_failed", None, Some(message.clone()))
                    }
                };
                CommandRunReport {
                    index: run.index,
                    duration_ms: duration_ms(run.duration),
                    status,
                    exit_code,
                    error,
                }
            })
            .collect();
        Self {
            parameters: CommandBenchParameters {
                program: request.params.program.clone(),
                args: request.params.args.clone(),
                runs: request.params.runs,
                timeout_ms: duration_ms(request.params.timeout),
                with_load: request.with_load.as_ref().map(LoadParameters::from),
            },
            result: CommandBenchResultReport {
                stopped: result.stopped,
                runs_requested: result.runs_requested,
                runs_completed: result.runs_completed,
                stats: result.stats.map(DurationStatsReport::from),
                runs,
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Hardware bench report (mode 4)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HardwareBenchParameters {
    pub cpu_iterations: u64,
    pub cpu_threads: usize,
    pub disk_bytes: u64,
    pub disk_chunk_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CpuPhaseReport {
    pub iterations: u64,
    pub elapsed_ms: f64,
    /// Million iterations per second: `iterations / 1_000_000 / elapsed_secs`.
    pub score_million_iterations_per_sec: f64,
    pub stopped: bool,
}

impl From<&CpuBenchResult> for CpuPhaseReport {
    fn from(result: &CpuBenchResult) -> Self {
        Self {
            iterations: result.iterations,
            elapsed_ms: duration_ms(result.elapsed),
            score_million_iterations_per_sec: result.score,
            stopped: result.stopped,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiskPhaseReport {
    pub bytes: u64,
    pub elapsed_ms: f64,
    /// MiB per second: `bytes / (1024 * 1024) / elapsed_secs`.
    pub score_mib_per_sec: f64,
}

impl From<&DiskPhaseResult> for DiskPhaseReport {
    fn from(result: &DiskPhaseResult) -> Self {
        Self {
            bytes: result.bytes,
            elapsed_ms: duration_ms(result.elapsed),
            score_mib_per_sec: result.score,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiskBenchReport {
    pub stopped: bool,
    pub write: Option<DiskPhaseReport>,
    pub read: Option<DiskPhaseReport>,
    pub warnings: Vec<String>,
}

impl From<&DiskBenchResult> for DiskBenchReport {
    fn from(result: &DiskBenchResult) -> Self {
        Self {
            stopped: result.stopped,
            write: result.write.as_ref().map(DiskPhaseReport::from),
            read: result.read.as_ref().map(DiskPhaseReport::from),
            warnings: result.warnings.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HardwareBenchResultReport {
    pub stopped: bool,
    pub cpu_single: Option<CpuPhaseReport>,
    pub cpu_multi: Option<CpuPhaseReport>,
    pub disk: Option<DiskBenchReport>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HardwareBenchReport {
    pub parameters: HardwareBenchParameters,
    pub result: HardwareBenchResultReport,
}

impl HardwareBenchReport {
    pub fn build(result: &HardwareBenchResult, cpu_threads: usize) -> Self {
        Self {
            parameters: HardwareBenchParameters {
                cpu_iterations: CPU_BENCH_ITERATIONS,
                cpu_threads,
                disk_bytes: DISK_BENCH_BYTES,
                disk_chunk_bytes: CHUNK_SIZE,
            },
            result: HardwareBenchResultReport {
                stopped: result.stopped,
                cpu_single: result.cpu_single.as_ref().map(CpuPhaseReport::from),
                cpu_multi: result.cpu_multi.as_ref().map(CpuPhaseReport::from),
                disk: result.disk.as_ref().map(DiskBenchReport::from),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Public writers
// ---------------------------------------------------------------------------

pub fn write_stress_report(
    dir: &Path,
    report: &StressReport,
    now: SystemTime,
) -> Result<PathBuf, ReportError> {
    write_report(dir, STRESS_PREFIX, "stress", report, now)
}

pub fn write_command_bench_report(
    dir: &Path,
    report: &CommandBenchReport,
    now: SystemTime,
) -> Result<PathBuf, ReportError> {
    write_report(dir, COMMAND_BENCH_PREFIX, "command_bench", report, now)
}

pub fn write_hardware_bench_report(
    dir: &Path,
    report: &HardwareBenchReport,
    now: SystemTime,
) -> Result<PathBuf, ReportError> {
    write_report(dir, HARDWARE_BENCH_PREFIX, "hardware_bench", report, now)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    static TEST_DIR_COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Unique temporary directory per test, removed on drop.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let index = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "stressdeck-report-test-{name}-{}-{index}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn http_params() -> HttpParams {
        HttpParams {
            url: "http://127.0.0.1:8080/".to_string(),
            rps: 50.0,
            concurrency: 2,
            timeout: Duration::from_secs(2),
        }
    }

    fn read_json(path: &Path) -> serde_json::Value {
        let text = fs::read_to_string(path).expect("отчёт должен читаться как UTF-8/ASCII");
        serde_json::from_str(&text).expect("отчёт должен быть валидным JSON")
    }

    fn bytes_are_ascii(path: &Path) -> bool {
        fs::read(path)
            .map(|bytes| bytes.iter().all(u8::is_ascii))
            .unwrap_or(false)
    }

    #[test]
    fn utc_formatting_matches_known_timestamps() {
        let cases = [
            (0, "1970-01-01T00:00:00Z", "19700101-000000"),
            (946_684_800, "2000-01-01T00:00:00Z", "20000101-000000"),
            (1_709_164_800, "2024-02-29T00:00:00Z", "20240229-000000"),
            (1_798_299_045, "2026-12-26T15:30:45Z", "20261226-153045"),
        ];
        for (secs, iso, stamp) in cases {
            let date = UtcDateTime::from_system_time(UNIX_EPOCH + Duration::from_secs(secs));
            assert_eq!(date.iso8601(), iso);
            assert_eq!(date.file_stamp(), stamp);
        }
        let before_epoch = UtcDateTime::from_system_time(UNIX_EPOCH - Duration::from_secs(1));
        assert_eq!(before_epoch.iso8601(), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn escape_non_ascii_produces_valid_ascii_json() {
        let value = serde_json::json!({
            "name": "тест.exe",
            "emoji": "😀",
            "plain": "ascii",
        });
        let json = serde_json::to_string(&value).expect("JSON должен сериализоваться");
        let escaped = escape_non_ascii(&json);
        assert!(escaped.is_ascii(), "{escaped}");
        assert!(escaped.contains("\\u0442"), "{escaped}");
        let parsed: serde_json::Value =
            serde_json::from_str(&escaped).expect("экранированный JSON должен разбираться");
        assert_eq!(parsed, value);
    }

    #[test]
    fn stress_report_file_is_ascii_and_contains_all_sections() {
        let dir = TempDir::new("stress");
        let request = StressRequest {
            target: crate::monitor::ProcessKey {
                pid: 4242,
                start_time: 777,
            },
            target_name: "тест.exe".to_string(),
            cpu_percent: 50.0,
            ram_bytes: 256 * 1024 * 1024,
            http: Some(http_params()),
            duration: Duration::from_secs(10),
        };
        let loads = [
            LoadStats::Cpu(crate::load::CpuStats {
                running: true,
                worker_threads: 2,
                target_system_percent: 50.0,
                iterations: 123_456,
            }),
            LoadStats::Memory(crate::load::MemoryStats {
                running: true,
                allocated_bytes: 256 * 1024 * 1024,
                target_bytes: 256 * 1024 * 1024,
                touches: 9,
            }),
            LoadStats::Http(crate::load::HttpStats {
                running: true,
                target_rps: 50.0,
                actual_rps: 49.5,
                succeeded: 490,
                errors: 3,
                missed: 1,
                timeouts: 1,
                connect_errors: 0,
                request_errors: 0,
                status_errors: 2,
                status_counts: vec![(503, 2)],
                error_ratio: 0.008,
                latency: Some(LatencyStats {
                    p50_us: 1000,
                    p95_us: 2000,
                    p99_us: 3000,
                    max_us: 4000,
                }),
                probe_latency_ms: Some(1.2),
                probe_errors: 0,
                elapsed: Duration::from_secs(10),
            }),
        ];
        let samples = vec![
            (
                Duration::from_millis(500),
                TreeSnapshot {
                    process_count: 2,
                    cpu_percent: 12.5,
                    memory_bytes: 1024,
                },
            ),
            (
                Duration::from_millis(1000),
                TreeSnapshot {
                    process_count: 3,
                    cpu_percent: 25.0,
                    memory_bytes: 2048,
                },
            ),
        ];
        let report = StressReport::build(
            &request,
            FinishReason::TargetLost,
            Duration::from_millis(3500),
            Some(TargetLoss {
                elapsed: Duration::from_millis(3500),
                pid_reused: true,
            }),
            &loads,
            &samples,
        );
        let now = UNIX_EPOCH + Duration::from_secs(1_798_299_045);
        let path = write_stress_report(&dir.path, &report, now).expect("отчёт должен записаться");

        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("stress-20261226-153045.json")
        );
        assert_eq!(path.parent(), Some(dir.path.as_path()));
        assert!(bytes_are_ascii(&path), "отчёт должен быть чистым ASCII");

        let value = read_json(&path);
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["kind"], "stress");
        assert_eq!(value["generated_at"], "2026-12-26T15:30:45Z");
        assert_eq!(value["tool"]["name"], "stressdeck");
        assert_eq!(
            value["parameters"]["target"]["name"].as_str(),
            Some("тест.exe")
        );
        assert_eq!(value["parameters"]["target"]["pid"], 4242);
        assert_eq!(value["parameters"]["duration_ms"], 10_000.0);
        assert_eq!(value["parameters"]["http"]["rps"], 50.0);
        assert_eq!(value["parameters"]["http"]["timeout_ms"], 2_000.0);
        assert_eq!(value["result"]["reason"], "target_lost");
        assert_eq!(value["result"]["elapsed_ms"], 3_500.0);
        assert_eq!(
            value["result"]["target_loss"]["pid_reused"].as_bool(),
            Some(true)
        );
        assert_eq!(value["result"]["samples_count"], 2);
        assert_eq!(value["result"]["loads"].as_array().map(Vec::len), Some(3));
        assert_eq!(value["result"]["loads"][0]["type"], "cpu");
        assert_eq!(value["result"]["loads"][0]["worker_threads"], 2);
        assert_eq!(value["result"]["loads"][0]["iterations"], 123_456);
        assert_eq!(value["result"]["loads"][1]["type"], "memory");
        assert_eq!(
            value["result"]["loads"][1]["allocated_bytes"],
            256 * 1024 * 1024
        );
        assert_eq!(value["result"]["loads"][2]["type"], "http");
        assert_eq!(
            value["result"]["loads"][2]["status_counts"][0]["status"],
            503
        );
        assert_eq!(value["result"]["loads"][2]["latency_us"]["p99_us"], 3000);
        assert_eq!(
            value["result"]["target_samples"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(value["result"]["target_samples"][1]["elapsed_ms"], 1_000.0);
        assert_eq!(value["result"]["target_samples"][1]["process_count"], 3);
        assert_eq!(value["result"]["target_samples"][1]["memory_bytes"], 2048);
    }

    #[test]
    fn command_report_maps_outcomes_stats_and_loads() {
        let dir = TempDir::new("command");
        let request = CommandBenchRequest {
            params: crate::bench::command::CommandBenchParams {
                program: "cmd".to_string(),
                args: vec!["/C".to_string(), "exit 0".to_string()],
                runs: 4,
                timeout: Duration::from_secs(5),
            },
            with_load: Some(LoadSpec {
                cpu_percent: 50.0,
                ram_bytes: 128 * 1024 * 1024,
                http: Some(http_params()),
            }),
        };
        let durations = [
            Duration::from_millis(100),
            Duration::from_millis(120),
            Duration::from_millis(140),
            Duration::from_millis(160),
        ];
        let result = CommandBenchResult {
            program: "cmd".to_string(),
            runs_requested: 4,
            runs_completed: 3,
            stopped: true,
            stats: crate::bench::time_stats(&durations),
            runs: vec![
                crate::bench::command::CommandRunResult {
                    index: 0,
                    duration: durations[0],
                    outcome: CommandOutcome::Exited { code: Some(0) },
                },
                crate::bench::command::CommandRunResult {
                    index: 1,
                    duration: durations[1],
                    outcome: CommandOutcome::Exited { code: Some(2) },
                },
                crate::bench::command::CommandRunResult {
                    index: 2,
                    duration: durations[2],
                    outcome: CommandOutcome::TimedOut,
                },
                crate::bench::command::CommandRunResult {
                    index: 3,
                    duration: durations[3],
                    outcome: CommandOutcome::Stopped,
                },
            ],
        };
        let report = CommandBenchReport::build(&request, &result);
        let now = UNIX_EPOCH + Duration::from_secs(1_798_299_045);
        let path =
            write_command_bench_report(&dir.path, &report, now).expect("отчёт должен записаться");
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("command-bench-20261226-153045.json")
        );
        assert!(bytes_are_ascii(&path));

        let value = read_json(&path);
        assert_eq!(value["kind"], "command_bench");
        assert_eq!(value["parameters"]["program"], "cmd");
        assert_eq!(value["parameters"]["runs"], 4);
        assert_eq!(value["parameters"]["timeout_ms"], 5_000.0);
        assert_eq!(value["parameters"]["with_load"]["cpu_percent"], 50.0);
        assert_eq!(
            value["parameters"]["with_load"]["ram_bytes"],
            128 * 1024 * 1024
        );
        assert_eq!(
            value["parameters"]["with_load"]["http"]["url"],
            "http://127.0.0.1:8080/"
        );
        assert_eq!(value["result"]["stopped"].as_bool(), Some(true));
        assert_eq!(value["result"]["runs_requested"], 4);
        assert_eq!(value["result"]["runs_completed"], 3);
        assert_eq!(value["result"]["stats"]["min_ms"], 100.0);
        assert_eq!(value["result"]["stats"]["mean_ms"], 130.0);
        assert_eq!(value["result"]["stats"]["max_ms"], 160.0);
        let runs = value["result"]["runs"]
            .as_array()
            .expect("прогоны должны быть массивом");
        assert_eq!(runs.len(), 4);
        assert_eq!(runs[0]["status"], "exited");
        assert_eq!(runs[0]["exit_code"], 0);
        assert!(runs[0]["error"].is_null());
        assert_eq!(runs[1]["status"], "exited");
        assert_eq!(runs[1]["exit_code"], 2);
        assert_eq!(runs[2]["status"], "timed_out");
        assert!(runs[2]["exit_code"].is_null());
        assert_eq!(runs[3]["status"], "stopped");
        assert_eq!(runs[3]["duration_ms"], 160.0);
    }

    #[test]
    fn command_report_marks_spawn_failure_and_empty_stats() {
        let request = CommandBenchRequest {
            params: crate::bench::command::CommandBenchParams {
                program: "missing-program".to_string(),
                args: Vec::new(),
                runs: 1,
                timeout: Duration::from_secs(1),
            },
            with_load: None,
        };
        let result = CommandBenchResult {
            program: "missing-program".to_string(),
            runs_requested: 1,
            runs_completed: 1,
            stopped: false,
            stats: None,
            runs: vec![crate::bench::command::CommandRunResult {
                index: 0,
                duration: Duration::from_millis(2),
                outcome: CommandOutcome::SpawnFailed("не найдено".to_string()),
            }],
        };
        let report = CommandBenchReport::build(&request, &result);
        let value = serde_json::to_value(&report).expect("отчёт должен сериализоваться");
        assert!(value["parameters"]["with_load"].is_null());
        assert!(value["result"]["stats"].is_null());
        assert_eq!(value["result"]["runs"][0]["status"], "spawn_failed");
        assert_eq!(value["result"]["runs"][0]["error"], "не найдено");
    }

    #[test]
    fn hardware_report_maps_cpu_and_disk_scores() {
        let dir = TempDir::new("hardware");
        let result = HardwareBenchResult {
            cpu_single: Some(CpuBenchResult {
                elapsed: Duration::from_secs(2),
                iterations: CPU_BENCH_ITERATIONS,
                score: 50.0,
                stopped: false,
            }),
            cpu_multi: Some(CpuBenchResult {
                elapsed: Duration::from_millis(500),
                iterations: CPU_BENCH_ITERATIONS,
                score: 200.0,
                stopped: false,
            }),
            disk: Some(DiskBenchResult {
                write: Some(DiskPhaseResult {
                    elapsed: Duration::from_secs(1),
                    bytes: DISK_BENCH_BYTES,
                    score: 256.0,
                }),
                read: Some(DiskPhaseResult {
                    elapsed: Duration::from_millis(500),
                    bytes: DISK_BENCH_BYTES,
                    score: 512.0,
                }),
                stopped: false,
                warnings: vec!["тестовое предупреждение".to_string()],
            }),
            stopped: false,
        };
        let report = HardwareBenchReport::build(&result, 8);
        let now = UNIX_EPOCH + Duration::from_secs(1_798_299_045);
        let path =
            write_hardware_bench_report(&dir.path, &report, now).expect("отчёт должен записаться");
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("hardware-bench-20261226-153045.json")
        );
        assert!(bytes_are_ascii(&path));

        let value = read_json(&path);
        assert_eq!(value["kind"], "hardware_bench");
        assert_eq!(value["parameters"]["cpu_iterations"], CPU_BENCH_ITERATIONS);
        assert_eq!(value["parameters"]["cpu_threads"], 8);
        assert_eq!(value["parameters"]["disk_bytes"], DISK_BENCH_BYTES);
        assert_eq!(value["parameters"]["disk_chunk_bytes"], CHUNK_SIZE);
        assert_eq!(value["result"]["stopped"].as_bool(), Some(false));
        assert_eq!(
            value["result"]["cpu_single"]["score_million_iterations_per_sec"],
            50.0
        );
        assert_eq!(
            value["result"]["cpu_single"]["iterations"],
            CPU_BENCH_ITERATIONS
        );
        assert_eq!(value["result"]["cpu_single"]["elapsed_ms"], 2_000.0);
        assert_eq!(
            value["result"]["cpu_multi"]["score_million_iterations_per_sec"],
            200.0
        );
        assert_eq!(value["result"]["disk"]["write"]["score_mib_per_sec"], 256.0);
        assert_eq!(value["result"]["disk"]["read"]["score_mib_per_sec"], 512.0);
        assert_eq!(value["result"]["disk"]["read"]["bytes"], DISK_BENCH_BYTES);
        assert_eq!(value["result"]["disk"]["write"]["elapsed_ms"], 1_000.0);
        assert_eq!(
            value["result"]["disk"]["warnings"][0].as_str(),
            Some("тестовое предупреждение")
        );
    }

    #[test]
    fn stopped_hardware_report_keeps_partial_phases() {
        let result = HardwareBenchResult {
            cpu_single: Some(CpuBenchResult {
                elapsed: Duration::from_millis(10),
                iterations: 1_000_000,
                score: 0.0,
                stopped: true,
            }),
            cpu_multi: None,
            disk: None,
            stopped: true,
        };
        let report = HardwareBenchReport::build(&result, 4);
        let value = serde_json::to_value(&report).expect("отчёт должен сериализоваться");
        assert_eq!(value["result"]["stopped"].as_bool(), Some(true));
        assert_eq!(
            value["result"]["cpu_single"]["stopped"].as_bool(),
            Some(true)
        );
        assert_eq!(
            value["result"]["cpu_single"]["score_million_iterations_per_sec"],
            0.0
        );
        assert!(value["result"]["cpu_multi"].is_null());
        assert!(value["result"]["disk"].is_null());
    }

    #[test]
    fn repeated_writes_do_not_overwrite_and_get_numbered_suffixes() {
        let dir = TempDir::new("unique");
        let now = UNIX_EPOCH + Duration::from_secs(1_798_299_045);
        let request = CommandBenchRequest {
            params: crate::bench::command::CommandBenchParams {
                program: "cmd".to_string(),
                args: Vec::new(),
                runs: 1,
                timeout: Duration::from_secs(1),
            },
            with_load: None,
        };
        let result = CommandBenchResult {
            program: "cmd".to_string(),
            runs_requested: 1,
            runs_completed: 0,
            stopped: true,
            stats: None,
            runs: Vec::new(),
        };
        let report = CommandBenchReport::build(&request, &result);
        let first = write_command_bench_report(&dir.path, &report, now).expect("первый отчёт");
        let second = write_command_bench_report(&dir.path, &report, now).expect("второй отчёт");
        let third = write_command_bench_report(&dir.path, &report, now).expect("третий отчёт");

        assert_eq!(
            first.file_name().and_then(|name| name.to_str()),
            Some("command-bench-20261226-153045.json")
        );
        assert_eq!(
            second.file_name().and_then(|name| name.to_str()),
            Some("command-bench-20261226-153045-1.json")
        );
        assert_eq!(
            third.file_name().and_then(|name| name.to_str()),
            Some("command-bench-20261226-153045-2.json")
        );
        assert!(first.exists() && second.exists() && third.exists());
    }

    #[test]
    fn writer_reports_directory_creation_error() {
        let dir = TempDir::new("error");
        fs::create_dir_all(&dir.path).expect("каталог должен создаваться");
        let blocker = dir.path.join("not-a-directory");
        fs::write(&blocker, b"file").expect("файл должен записываться");

        let request = CommandBenchRequest {
            params: crate::bench::command::CommandBenchParams {
                program: "cmd".to_string(),
                args: Vec::new(),
                runs: 1,
                timeout: Duration::from_secs(1),
            },
            with_load: None,
        };
        let result = CommandBenchResult {
            program: "cmd".to_string(),
            runs_requested: 1,
            runs_completed: 0,
            stopped: false,
            stats: None,
            runs: Vec::new(),
        };
        let report = CommandBenchReport::build(&request, &result);
        let error = write_command_bench_report(&blocker, &report, UNIX_EPOCH)
            .expect_err("запись в файл вместо каталога должна давать ошибку");
        assert!(
            matches!(error, ReportError::CreateDir { .. }),
            "ожидалась ошибка создания каталога: {error:?}"
        );
        assert!(matches!(
            ReportStatus::from(write_command_bench_report(&blocker, &report, UNIX_EPOCH)),
            ReportStatus::Failed(message) if message.contains("каталог отчётов")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn powershell_parses_written_report_with_cyrillic() {
        let dir = TempDir::new("powershell");
        let request = StressRequest {
            target: crate::monitor::ProcessKey {
                pid: 1,
                start_time: 2,
            },
            target_name: "тест.exe".to_string(),
            cpu_percent: 0.0,
            ram_bytes: 0,
            http: None,
            duration: Duration::from_secs(1),
        };
        let report = StressReport::build(
            &request,
            FinishReason::UserStopped,
            Duration::from_millis(500),
            None,
            &[],
            &[],
        );
        let now = UNIX_EPOCH + Duration::from_secs(1_798_299_045);
        let path = write_stress_report(&dir.path, &report, now).expect("отчёт должен записаться");

        let script = format!(
            "$ErrorActionPreference = 'Stop'; \
             $value = Get-Content -Raw -LiteralPath '{}' | ConvertFrom-Json; \
             if ($value.kind -ne 'stress' -or $value.schema_version -ne 1 -or \
                 $value.result.reason -ne 'user_stopped' -or \
                 $value.parameters.target.pid -ne 1) {{ exit 2 }}",
            path.display().to_string().replace('\'', "''")
        );
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .expect("PowerShell должен запуститься");
        assert!(
            output.status.success(),
            "PowerShell не смог прочитать отчёт: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn report_status_labels_are_user_facing() {
        let written = ReportStatus::Written(PathBuf::from("reports/stress-1.json"));
        assert_eq!(written.label(), "Отчёт: reports/stress-1.json");
        assert!(!written.is_error());
        let failed = ReportStatus::Failed("нет места".to_string());
        assert_eq!(failed.label(), "Отчёт не записан: нет места");
        assert!(failed.is_error());
    }
}
