//! Shared form state, validation and request building for TUI and GUI.
//!
//! The controller has no dependency on terminal or windowing libraries: it
//! only knows form fields, limits from [`crate::config`] and how to turn a
//! valid form into runner requests.

use crate::bench::command::{CommandBenchParams, MAX_COMMAND_LEN, parse_command_line};
use crate::config::{
    DEFAULT_BENCH_TIMEOUT_TEXT, DEFAULT_CONCURRENCY_TEXT, DEFAULT_DURATION_TEXT, DEFAULT_RAM_TEXT,
    DEFAULT_RPS_TEXT, DEFAULT_RUNS_TEXT, DEFAULT_TIMEOUT_TEXT, parse_bench_timeout,
    parse_concurrency, parse_cpu_percent, parse_duration, parse_ram_bytes, parse_rps, parse_runs,
    parse_timeout,
};
use crate::load::cpu::{default_cpu_percent, workers_for_percent};
use crate::load::http::{HttpParams, validate_url};
use crate::monitor::ProcessKey;
use crate::runner::{CommandBenchRequest, LoadSpec, StressRequest};

/// Maximum length of numeric form fields.
pub const MAX_FIELD_LEN: usize = 12;
/// Maximum length of the URL form field.
pub const MAX_URL_LEN: usize = 256;

/// Fields of the stress-test form, in navigation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamField {
    CpuPercent,
    RamGb,
    Url,
    Rps,
    Concurrency,
    TimeoutSecs,
    DurationSecs,
}

impl ParamField {
    pub fn next(self) -> Self {
        match self {
            Self::CpuPercent => Self::RamGb,
            Self::RamGb => Self::Url,
            Self::Url => Self::Rps,
            Self::Rps => Self::Concurrency,
            Self::Concurrency => Self::TimeoutSecs,
            Self::TimeoutSecs => Self::DurationSecs,
            Self::DurationSecs => Self::CpuPercent,
        }
    }

    pub fn previous(self) -> Self {
        match self {
            Self::CpuPercent => Self::DurationSecs,
            Self::RamGb => Self::CpuPercent,
            Self::Url => Self::RamGb,
            Self::Rps => Self::Url,
            Self::Concurrency => Self::Rps,
            Self::TimeoutSecs => Self::Concurrency,
            Self::DurationSecs => Self::TimeoutSecs,
        }
    }

    pub fn max_len(self) -> usize {
        match self {
            Self::Url => MAX_URL_LEN,
            _ => MAX_FIELD_LEN,
        }
    }

    /// Characters accepted by terminal-style text input for this field.
    pub fn accepts_char(self, character: char) -> bool {
        match self {
            Self::Url => !character.is_control() && !character.is_whitespace(),
            Self::CpuPercent | Self::RamGb | Self::Rps => {
                character.is_ascii_digit() || matches!(character, '.' | ',')
            }
            Self::Concurrency | Self::TimeoutSecs | Self::DurationSecs => {
                character.is_ascii_digit()
            }
        }
    }
}

/// Fields of the command bench form, in navigation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchField {
    Command,
    Runs,
    TimeoutSecs,
}

impl BenchField {
    pub fn next(self) -> Self {
        match self {
            Self::Command => Self::Runs,
            Self::Runs => Self::TimeoutSecs,
            Self::TimeoutSecs => Self::Command,
        }
    }

    pub fn previous(self) -> Self {
        match self {
            Self::Command => Self::TimeoutSecs,
            Self::Runs => Self::Command,
            Self::TimeoutSecs => Self::Runs,
        }
    }

    pub fn max_len(self) -> usize {
        match self {
            Self::Command => MAX_COMMAND_LEN,
            Self::Runs | Self::TimeoutSecs => MAX_FIELD_LEN,
        }
    }

    /// Characters accepted by terminal-style text input for this field.
    pub fn accepts_char(self, character: char) -> bool {
        match self {
            Self::Command => !character.is_control(),
            Self::Runs | Self::TimeoutSecs => character.is_ascii_digit(),
        }
    }
}

/// Text fields of the stress-test form.
#[derive(Debug, Clone, PartialEq)]
pub struct StressForm {
    pub cpu_field: String,
    pub ram_field: String,
    pub url_field: String,
    pub rps_field: String,
    pub concurrency_field: String,
    pub timeout_field: String,
    pub duration_field: String,
}

impl StressForm {
    pub fn new(cpu_count: usize) -> Self {
        let cpu_count = cpu_count.max(1);
        Self {
            cpu_field: format!("{:.1}", default_cpu_percent(cpu_count)),
            ram_field: DEFAULT_RAM_TEXT.to_string(),
            url_field: String::new(),
            rps_field: DEFAULT_RPS_TEXT.to_string(),
            concurrency_field: DEFAULT_CONCURRENCY_TEXT.to_string(),
            timeout_field: DEFAULT_TIMEOUT_TEXT.to_string(),
            duration_field: DEFAULT_DURATION_TEXT.to_string(),
        }
    }

    pub fn field(&self, field: ParamField) -> &str {
        match field {
            ParamField::CpuPercent => &self.cpu_field,
            ParamField::RamGb => &self.ram_field,
            ParamField::Url => &self.url_field,
            ParamField::Rps => &self.rps_field,
            ParamField::Concurrency => &self.concurrency_field,
            ParamField::TimeoutSecs => &self.timeout_field,
            ParamField::DurationSecs => &self.duration_field,
        }
    }

    pub fn field_mut(&mut self, field: ParamField) -> &mut String {
        match field {
            ParamField::CpuPercent => &mut self.cpu_field,
            ParamField::RamGb => &mut self.ram_field,
            ParamField::Url => &mut self.url_field,
            ParamField::Rps => &mut self.rps_field,
            ParamField::Concurrency => &mut self.concurrency_field,
            ParamField::TimeoutSecs => &mut self.timeout_field,
            ParamField::DurationSecs => &mut self.duration_field,
        }
    }

    /// Parses and validates the load part of the form (CPU, RAM, HTTP).
    pub fn load_spec(&self, cpu_count: usize) -> Result<LoadSpec, String> {
        let cpu_percent = parse_cpu_percent(&self.cpu_field)?;
        let ram_bytes = parse_ram_bytes(&self.ram_field)?;
        let url = self.url_field.trim().to_string();
        let http = if url.is_empty() {
            None
        } else {
            let rps = parse_rps(&self.rps_field)?;
            let concurrency = parse_concurrency(&self.concurrency_field)?;
            let timeout = parse_timeout(&self.timeout_field)?;
            if let Err(error) = validate_url(&url) {
                return Err(format!("URL отклонён: {error}"));
            }
            Some(HttpParams {
                url,
                rps,
                concurrency,
                timeout,
            })
        };
        if cpu_percent > 0.0 && workers_for_percent(cpu_count.max(1), cpu_percent) == 0 {
            return Err("Слишком малая нагрузка CPU: получится 0 потоков.".to_string());
        }
        Ok(LoadSpec {
            cpu_percent,
            ram_bytes,
            http,
        })
    }

    /// Builds a full stress-test request for the selected target process.
    pub fn stress_request(
        &self,
        cpu_count: usize,
        target: ProcessKey,
        target_name: String,
    ) -> Result<StressRequest, String> {
        let spec = self.load_spec(cpu_count)?;
        let duration = parse_duration(&self.duration_field)?;
        if spec.cpu_percent == 0.0 && spec.ram_bytes == 0 && spec.http.is_none() {
            return Err("Задайте нагрузку: CPU > 0, RAM > 0 или URL.".to_string());
        }
        Ok(StressRequest {
            target,
            target_name,
            cpu_percent: spec.cpu_percent,
            ram_bytes: spec.ram_bytes,
            http: spec.http,
            duration,
        })
    }
}

impl Default for StressForm {
    fn default() -> Self {
        Self::new(1)
    }
}

/// Text fields and options of the command bench form.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchForm {
    pub command_field: String,
    pub runs_field: String,
    pub timeout_field: String,
    pub with_load: bool,
}

impl BenchForm {
    pub fn new() -> Self {
        Self {
            command_field: String::new(),
            runs_field: DEFAULT_RUNS_TEXT.to_string(),
            timeout_field: DEFAULT_BENCH_TIMEOUT_TEXT.to_string(),
            with_load: false,
        }
    }

    pub fn field(&self, field: BenchField) -> &str {
        match field {
            BenchField::Command => &self.command_field,
            BenchField::Runs => &self.runs_field,
            BenchField::TimeoutSecs => &self.timeout_field,
        }
    }

    pub fn field_mut(&mut self, field: BenchField) -> &mut String {
        match field {
            BenchField::Command => &mut self.command_field,
            BenchField::Runs => &mut self.runs_field,
            BenchField::TimeoutSecs => &mut self.timeout_field,
        }
    }

    pub fn toggle_with_load(&mut self) {
        self.with_load = !self.with_load;
    }
}

impl Default for BenchForm {
    fn default() -> Self {
        Self::new()
    }
}

/// Form state shared by every UI.
#[derive(Debug, Clone, PartialEq)]
pub struct Controller {
    cpu_count: usize,
    pub stress: StressForm,
    pub bench: BenchForm,
}

impl Controller {
    pub fn new(cpu_count: usize) -> Self {
        let cpu_count = cpu_count.max(1);
        Self {
            cpu_count,
            stress: StressForm::new(cpu_count),
            bench: BenchForm::new(),
        }
    }

    pub fn cpu_count(&self) -> usize {
        self.cpu_count
    }

    /// Loads from the stress form, used by command bench with load enabled.
    pub fn load_spec(&self) -> Result<LoadSpec, String> {
        self.stress.load_spec(self.cpu_count)
    }

    pub fn stress_request(
        &self,
        target: ProcessKey,
        target_name: String,
    ) -> Result<StressRequest, String> {
        self.stress
            .stress_request(self.cpu_count, target, target_name)
    }

    pub fn command_bench_request(&self) -> Result<CommandBenchRequest, String> {
        let (program, args) =
            parse_command_line(&self.bench.command_field).map_err(|error| error.to_string())?;
        let runs = parse_runs(&self.bench.runs_field)?;
        let timeout = parse_bench_timeout(&self.bench.timeout_field)?;
        let with_load = if self.bench.with_load {
            let spec = self.load_spec()?;
            if spec.cpu_percent <= 0.0 && spec.ram_bytes == 0 && spec.http.is_none() {
                return Err("С нагрузкой: задайте CPU > 0, RAM > 0 или URL в форме p.".to_string());
            }
            Some(spec)
        } else {
            None
        };
        Ok(CommandBenchRequest {
            params: CommandBenchParams {
                program,
                args,
                runs,
                timeout,
            },
            with_load,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn target() -> (ProcessKey, String) {
        (
            ProcessKey {
                pid: 42,
                start_time: 1,
            },
            "app.exe".to_string(),
        )
    }

    #[test]
    fn new_controller_fills_defaults_and_clamps_cpu_count() {
        let controller = Controller::new(8);
        assert_eq!(controller.cpu_count(), 8);
        assert_eq!(controller.stress.cpu_field, "87.5");
        assert_eq!(controller.stress.ram_field, "0.25");
        assert!(controller.stress.url_field.is_empty());
        assert_eq!(controller.stress.rps_field, "10");
        assert_eq!(controller.stress.concurrency_field, "2");
        assert_eq!(controller.stress.timeout_field, "2");
        assert_eq!(controller.stress.duration_field, "10");
        assert!(controller.bench.command_field.is_empty());
        assert_eq!(controller.bench.runs_field, "5");
        assert_eq!(controller.bench.timeout_field, "10");
        assert!(!controller.bench.with_load);

        let single = Controller::new(0);
        assert_eq!(single.cpu_count(), 1);
        assert_eq!(single.stress.cpu_field, "0.0");
    }

    #[test]
    fn form_defaults_match_controller_defaults() {
        assert_eq!(StressForm::default(), StressForm::new(1));
        assert_eq!(BenchForm::default(), BenchForm::new());
    }

    #[test]
    fn field_accessors_cover_all_variants_and_cycles() {
        let mut form = StressForm::default();
        let fields = [
            ParamField::CpuPercent,
            ParamField::RamGb,
            ParamField::Url,
            ParamField::Rps,
            ParamField::Concurrency,
            ParamField::TimeoutSecs,
            ParamField::DurationSecs,
        ];
        let mut field = ParamField::CpuPercent;
        for expected in fields {
            assert_eq!(field, expected);
            *form.field_mut(field) = format!("{expected:?}");
            assert_eq!(form.field(field), format!("{expected:?}"));
            assert_eq!(field.next().previous(), field);
            field = field.next();
        }
        assert_eq!(field, ParamField::CpuPercent);

        let mut bench = BenchForm::default();
        let bench_fields = [
            BenchField::Command,
            BenchField::Runs,
            BenchField::TimeoutSecs,
        ];
        let mut field = BenchField::Command;
        for expected in bench_fields {
            assert_eq!(field, expected);
            *bench.field_mut(field) = format!("{expected:?}");
            assert_eq!(bench.field(field), format!("{expected:?}"));
            assert_eq!(field.next().previous(), field);
            field = field.next();
        }
        assert_eq!(field, BenchField::Command);
        bench.toggle_with_load();
        assert!(bench.with_load);
        bench.toggle_with_load();
        assert!(!bench.with_load);
    }

    #[test]
    fn field_input_rules_match_field_kinds() {
        assert_eq!(ParamField::Url.max_len(), MAX_URL_LEN);
        assert_eq!(ParamField::CpuPercent.max_len(), MAX_FIELD_LEN);
        assert!(ParamField::CpuPercent.accepts_char('.'));
        assert!(ParamField::CpuPercent.accepts_char(','));
        assert!(!ParamField::CpuPercent.accepts_char('x'));
        assert!(ParamField::Concurrency.accepts_char('5'));
        assert!(!ParamField::Concurrency.accepts_char('.'));
        assert!(ParamField::Url.accepts_char('/'));
        assert!(!ParamField::Url.accepts_char(' '));

        assert_eq!(BenchField::Command.max_len(), MAX_COMMAND_LEN);
        assert!(BenchField::Command.accepts_char(' '));
        assert!(!BenchField::Command.accepts_char('\n'));
        assert!(BenchField::Runs.accepts_char('7'));
        assert!(!BenchField::Runs.accepts_char('x'));
    }

    #[test]
    fn stress_request_builds_cpu_ram_and_duration() {
        let controller = Controller::new(8);
        let (target, name) = target();
        let request = controller
            .stress_request(target, name.clone())
            .expect("запрос должен собраться");
        assert_eq!(request.target, target);
        assert_eq!(request.target_name, name);
        assert_eq!(request.cpu_percent, 87.5);
        assert_eq!(request.ram_bytes, 256 * 1024 * 1024);
        assert_eq!(request.http, None);
        assert_eq!(request.duration, Duration::from_secs(10));
    }

    #[test]
    fn stress_request_builds_http_only_load() {
        let mut controller = Controller::new(8);
        controller.stress.cpu_field = "0".to_string();
        controller.stress.ram_field = "0".to_string();
        controller.stress.url_field = "http://127.0.0.1:8080/".to_string();
        controller.stress.rps_field = "50".to_string();
        controller.stress.concurrency_field = "2".to_string();
        controller.stress.timeout_field = "1".to_string();
        let (target, name) = target();

        let request = controller
            .stress_request(target, name)
            .expect("HTTP-запрос должен собраться");
        assert_eq!(request.cpu_percent, 0.0);
        assert_eq!(request.ram_bytes, 0);
        assert_eq!(
            request.http,
            Some(HttpParams {
                url: "http://127.0.0.1:8080/".to_string(),
                rps: 50.0,
                concurrency: 2,
                timeout: Duration::from_secs(1),
            })
        );
    }

    #[test]
    fn stress_request_rejects_non_loopback_url_and_invalid_http_fields() {
        let mut controller = Controller::new(8);
        controller.stress.cpu_field = "0".to_string();
        controller.stress.ram_field = "0".to_string();
        controller.stress.url_field = "http://192.168.1.10:8080/".to_string();
        let (target, name) = target();
        let error = controller
            .stress_request(target, name.clone())
            .expect_err("не-loopback URL должен отклоняться");
        assert!(
            error.contains("URL отклонён") && error.contains("loopback"),
            "{error}"
        );

        controller.stress.url_field = "http://127.0.0.1:8080/".to_string();
        controller.stress.rps_field = "0".to_string();
        let error = controller
            .stress_request(target, name.clone())
            .expect_err("RPS=0 должен отклоняться");
        assert!(error.contains("RPS"), "{error}");

        controller.stress.rps_field = "50".to_string();
        controller.stress.concurrency_field = "0".to_string();
        let error = controller
            .stress_request(target, name.clone())
            .expect_err("потоки=0 должны отклоняться");
        assert!(error.contains("Потоки"), "{error}");

        controller.stress.concurrency_field = "2".to_string();
        controller.stress.timeout_field = "0".to_string();
        let error = controller
            .stress_request(target, name)
            .expect_err("таймаут=0 должен отклоняться");
        assert!(error.contains("Таймаут"), "{error}");
    }

    #[test]
    fn stress_request_requires_a_load_and_a_worker() {
        let mut controller = Controller::new(8);
        controller.stress.cpu_field = "0".to_string();
        controller.stress.ram_field = "0".to_string();
        let (target, name) = target();
        let error = controller
            .stress_request(target, name.clone())
            .expect_err("без нагрузки запрос не нужен");
        assert!(error.contains("CPU > 0"), "{error}");

        controller.stress.cpu_field = "1".to_string();
        controller.stress.ram_field = "0.25".to_string();
        let error = controller
            .stress_request(target, name)
            .expect_err("1% на 8 ядрах не даёт потоков");
        assert!(error.contains("0 потоков"), "{error}");
    }

    #[test]
    fn stress_request_rejects_invalid_duration() {
        let mut controller = Controller::new(8);
        controller.stress.duration_field = "0".to_string();
        let (target, name) = target();
        let error = controller
            .stress_request(target, name)
            .expect_err("нулевое время должно отклоняться");
        assert!(error.contains("Время"), "{error}");
    }

    #[test]
    fn command_bench_request_builds_clean_and_loaded_requests() {
        let mut controller = Controller::new(8);
        controller.bench.command_field = "ping -n 1 127.0.0.1".to_string();
        controller.bench.runs_field = "3".to_string();
        controller.bench.timeout_field = "5".to_string();

        let request = controller
            .command_bench_request()
            .expect("command bench должен собраться");
        assert_eq!(request.params.program, "ping");
        assert_eq!(request.params.args, vec!["-n", "1", "127.0.0.1"]);
        assert_eq!(request.params.runs, 3);
        assert_eq!(request.params.timeout, Duration::from_secs(5));
        assert_eq!(request.with_load, None);

        controller.bench.toggle_with_load();
        controller.stress.cpu_field = "0".to_string();
        controller.stress.ram_field = "0.25".to_string();
        let request = controller
            .command_bench_request()
            .expect("запрос с нагрузкой должен собраться");
        assert_eq!(
            request.with_load,
            Some(LoadSpec {
                cpu_percent: 0.0,
                ram_bytes: 256 * 1024 * 1024,
                http: None,
            })
        );
    }

    #[test]
    fn command_bench_request_rejects_empty_command_runs_timeout_and_load() {
        let mut controller = Controller::new(8);
        let error = controller
            .command_bench_request()
            .expect_err("пустая команда должна отклоняться");
        assert!(error.contains("Команда"), "{error}");

        controller.bench.command_field = "echo hi".to_string();
        controller.bench.runs_field = "0".to_string();
        let error = controller
            .command_bench_request()
            .expect_err("нулевые прогоны должны отклоняться");
        assert!(error.contains("Прогоны"), "{error}");

        controller.bench.runs_field = "5".to_string();
        controller.bench.timeout_field = "0".to_string();
        let error = controller
            .command_bench_request()
            .expect_err("нулевой таймаут должен отклоняться");
        assert!(error.contains("Таймаут прогона"), "{error}");

        controller.bench.timeout_field = "10".to_string();
        controller.bench.toggle_with_load();
        controller.stress.cpu_field = "0".to_string();
        controller.stress.ram_field = "0".to_string();
        let error = controller
            .command_bench_request()
            .expect_err("пустой набор нагрузки должен отклоняться");
        assert!(error.contains("CPU > 0"), "{error}");
    }
}
