//! Application settings and parsing of stress parameters.

use std::path::PathBuf;
use std::time::Duration;

use sysinfo::MINIMUM_CPU_UPDATE_INTERVAL;

/// How often the UI polls for input and redraws.
pub const TICK_RATE: Duration = Duration::from_millis(50);

/// How often process metrics are refreshed.
pub const REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// Default values of the mode 1 form.
pub const DEFAULT_RAM_TEXT: &str = "0.25";
pub const DEFAULT_DURATION_TEXT: &str = "10";

/// Default values of the mode 2 (HTTP) form.
pub const DEFAULT_RPS_TEXT: &str = "10";
pub const DEFAULT_CONCURRENCY_TEXT: &str = "2";
pub const DEFAULT_TIMEOUT_TEXT: &str = "2";

/// Default values of the command bench form.
pub const DEFAULT_RUNS_TEXT: &str = "5";
pub const DEFAULT_BENCH_TIMEOUT_TEXT: &str = "10";

/// Upper bound for a stress test duration: every load must be time-limited.
pub const MAX_DURATION_SECS: u64 = 3600;

/// Safety limits of the command bench parameters.
pub const MAX_RUNS: usize = 100;
pub const MAX_BENCH_TIMEOUT_SECS: u64 = 3600;

/// Safety limits of the HTTP load parameters.
pub const MAX_RPS: f64 = 1000.0;
pub const MAX_CONCURRENCY: usize = 256;
pub const MAX_TIMEOUT_SECS: u64 = 60;

/// Default directory for JSON reports, relative to the working directory.
pub const DEFAULT_REPORTS_DIR: &str = "reports";

const GIB_F64: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub tick_rate: Duration,
    pub refresh_interval: Duration,
    /// Directory for JSON reports; created when the first report is written.
    pub reports_dir: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            tick_rate: TICK_RATE,
            refresh_interval: REFRESH_INTERVAL.max(MINIMUM_CPU_UPDATE_INTERVAL),
            reports_dir: PathBuf::from(DEFAULT_REPORTS_DIR),
        }
    }
}

fn normalized_number(text: &str) -> String {
    text.trim().replace(',', ".")
}

/// Parses CPU load as percent of logical cores: finite value in `0..=100`.
pub fn parse_cpu_percent(text: &str) -> Result<f32, String> {
    let value: f32 = normalized_number(text)
        .parse()
        .map_err(|_| "CPU: введите число от 0 до 100".to_string())?;
    if !value.is_finite() || !(0.0..=100.0).contains(&value) {
        return Err("CPU: допустимо от 0 до 100%".to_string());
    }
    Ok(value)
}

/// Parses RAM amount in GiB (binary gigabytes, 1 ГБ = 1024 МиБ); 0 disables
/// the RAM load.
pub fn parse_ram_bytes(text: &str) -> Result<u64, String> {
    let gb: f64 = normalized_number(text)
        .parse()
        .map_err(|_| "RAM: введите число ГБ (0 — выкл.)".to_string())?;
    if !gb.is_finite() || gb < 0.0 {
        return Err("RAM: введите неотрицательное число ГБ".to_string());
    }
    let bytes = gb * GIB_F64;
    if bytes > u64::MAX as f64 {
        return Err("RAM: слишком большой объём".to_string());
    }
    let bytes = bytes.round() as u64;
    if gb > 0.0 && bytes == 0 {
        return Err("RAM: слишком малый объём".to_string());
    }
    Ok(bytes)
}

/// Parses test duration in whole seconds from `1` to [`MAX_DURATION_SECS`].
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let secs: u64 = text
        .trim()
        .parse()
        .map_err(|_| "Время: введите целое число секунд".to_string())?;
    if secs == 0 {
        return Err("Время: должно быть больше 0 с".to_string());
    }
    if secs > MAX_DURATION_SECS {
        return Err(format!("Время: не больше {MAX_DURATION_SECS} с"));
    }
    Ok(Duration::from_secs(secs))
}

/// Parses target RPS: finite value in `0..=MAX_RPS`, strictly positive.
pub fn parse_rps(text: &str) -> Result<f64, String> {
    let value: f64 = normalized_number(text)
        .parse()
        .map_err(|_| format!("RPS: введите число от 0 до {MAX_RPS}"))?;
    if !value.is_finite() || value <= 0.0 || value > MAX_RPS {
        return Err(format!("RPS: допустимо больше 0 и не больше {MAX_RPS}"));
    }
    Ok(value)
}

/// Parses HTTP concurrency: whole number in `1..=MAX_CONCURRENCY`.
pub fn parse_concurrency(text: &str) -> Result<usize, String> {
    let value: usize = text
        .trim()
        .parse()
        .map_err(|_| "Потоки: введите целое число".to_string())?;
    if value == 0 || value > MAX_CONCURRENCY {
        return Err(format!("Потоки: допустимо от 1 до {MAX_CONCURRENCY}"));
    }
    Ok(value)
}

/// Parses HTTP request timeout in whole seconds, `1..=MAX_TIMEOUT_SECS`.
pub fn parse_timeout(text: &str) -> Result<Duration, String> {
    let secs: u64 = text
        .trim()
        .parse()
        .map_err(|_| "Таймаут: введите целое число секунд".to_string())?;
    if secs == 0 {
        return Err("Таймаут: должен быть больше 0 с".to_string());
    }
    if secs > MAX_TIMEOUT_SECS {
        return Err(format!("Таймаут: не больше {MAX_TIMEOUT_SECS} с"));
    }
    Ok(Duration::from_secs(secs))
}

/// Parses the number of command bench runs, `1..=MAX_RUNS`.
pub fn parse_runs(text: &str) -> Result<usize, String> {
    let value: usize = text
        .trim()
        .parse()
        .map_err(|_| "Прогоны: введите целое число".to_string())?;
    if value == 0 || value > MAX_RUNS {
        return Err(format!("Прогоны: допустимо от 1 до {MAX_RUNS}"));
    }
    Ok(value)
}

/// Parses the per-run timeout of the command bench in whole seconds,
/// `1..=MAX_BENCH_TIMEOUT_SECS`.
pub fn parse_bench_timeout(text: &str) -> Result<Duration, String> {
    let secs: u64 = text
        .trim()
        .parse()
        .map_err(|_| "Таймаут прогона: введите целое число секунд".to_string())?;
    if secs == 0 {
        return Err("Таймаут прогона: должен быть больше 0 с".to_string());
    }
    if secs > MAX_BENCH_TIMEOUT_SECS {
        return Err(format!(
            "Таймаут прогона: не больше {MAX_BENCH_TIMEOUT_SECS} с"
        ));
    }
    Ok(Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_percent_parser_accepts_valid_numbers_and_rejects_out_of_range() {
        assert_eq!(parse_cpu_percent("87.5"), Ok(87.5));
        assert_eq!(parse_cpu_percent(" 50,5 "), Ok(50.5));
        assert_eq!(parse_cpu_percent("100"), Ok(100.0));
        assert_eq!(parse_cpu_percent("0"), Ok(0.0));
        assert!(parse_cpu_percent("-1").is_err());
        assert!(parse_cpu_percent("100.1").is_err());
        assert!(parse_cpu_percent("abc").is_err());
        assert!(parse_cpu_percent("NaN").is_err());
        assert!(parse_cpu_percent("inf").is_err());
    }

    #[test]
    fn ram_parser_converts_gib_to_bytes() {
        assert_eq!(parse_ram_bytes("0"), Ok(0));
        assert_eq!(parse_ram_bytes("0.25"), Ok(256 * 1024 * 1024));
        assert_eq!(parse_ram_bytes("0,25"), Ok(256 * 1024 * 1024));
        assert_eq!(parse_ram_bytes("1"), Ok(1024 * 1024 * 1024));
        assert!(parse_ram_bytes("-0.5").is_err());
        assert!(parse_ram_bytes("-1").is_err());
        assert!(parse_ram_bytes("1e30").is_err());
        assert!(parse_ram_bytes("NaN").is_err());
        assert!(parse_ram_bytes("abc").is_err());
    }

    #[test]
    fn duration_parser_enforces_limits() {
        assert_eq!(parse_duration("10"), Ok(Duration::from_secs(10)));
        assert_eq!(
            parse_duration("3600"),
            Ok(Duration::from_secs(MAX_DURATION_SECS))
        );
        assert!(parse_duration("0").is_err());
        assert!(parse_duration("3601").is_err());
        assert!(parse_duration("1.5").is_err());
        assert!(parse_duration("").is_err());
    }

    #[test]
    fn rps_parser_enforces_positive_finite_limit() {
        assert_eq!(parse_rps("50"), Ok(50.0));
        assert_eq!(parse_rps(" 2,5 "), Ok(2.5));
        assert_eq!(parse_rps("1000"), Ok(1000.0));
        assert!(parse_rps("0").is_err());
        assert!(parse_rps("-1").is_err());
        assert!(parse_rps("1000.1").is_err());
        assert!(parse_rps("NaN").is_err());
        assert!(parse_rps("inf").is_err());
        assert!(parse_rps("abc").is_err());
    }

    #[test]
    fn concurrency_parser_enforces_range() {
        assert_eq!(parse_concurrency("1"), Ok(1));
        assert_eq!(parse_concurrency(" 256 "), Ok(256));
        assert!(parse_concurrency("0").is_err());
        assert!(parse_concurrency("257").is_err());
        assert!(parse_concurrency("1.5").is_err());
        assert!(parse_concurrency("").is_err());
    }

    #[test]
    fn timeout_parser_enforces_range() {
        assert_eq!(parse_timeout("1"), Ok(Duration::from_secs(1)));
        assert_eq!(
            parse_timeout("60"),
            Ok(Duration::from_secs(MAX_TIMEOUT_SECS))
        );
        assert!(parse_timeout("0").is_err());
        assert!(parse_timeout("61").is_err());
        assert!(parse_timeout("1.5").is_err());
        assert!(parse_timeout("").is_err());
    }

    #[test]
    fn runs_parser_enforces_range() {
        assert_eq!(parse_runs("1"), Ok(1));
        assert_eq!(parse_runs(" 5 "), Ok(5));
        assert_eq!(parse_runs("100"), Ok(MAX_RUNS));
        assert!(parse_runs("0").is_err());
        assert!(parse_runs("101").is_err());
        assert!(parse_runs("1.5").is_err());
        assert!(parse_runs("").is_err());
    }

    #[test]
    fn bench_timeout_parser_enforces_range() {
        assert_eq!(parse_bench_timeout("1"), Ok(Duration::from_secs(1)));
        assert_eq!(
            parse_bench_timeout("3600"),
            Ok(Duration::from_secs(MAX_BENCH_TIMEOUT_SECS))
        );
        assert!(parse_bench_timeout("0").is_err());
        assert!(parse_bench_timeout("3601").is_err());
        assert!(parse_bench_timeout("1.5").is_err());
        assert!(parse_bench_timeout("").is_err());
    }
}
