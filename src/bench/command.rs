//! Command bench (mode 3): runs an external command K times and reports
//! min/mean/max/stddev of the durations plus exit codes.
//!
//! The command is parsed into a program and arguments and executed directly
//! (no shell), so only processes started by stressdeck itself can be killed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{BenchError, TimeStats, time_stats};

/// Poll interval while waiting for a run: balances cancellation latency and
/// CPU cost of the waiting loop.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Maximum accepted length of the command line.
pub const MAX_COMMAND_LEN: usize = 256;

/// Parameters of a command bench run.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandBenchParams {
    pub program: String,
    pub args: Vec<String>,
    pub runs: usize,
    pub timeout: Duration,
}

/// Outcome of a single command execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    /// The process exited on its own; `code` is `None` on Unix when the
    /// process was terminated by a signal.
    Exited { code: Option<i32> },
    /// The process was killed by stressdeck after `timeout`.
    TimedOut,
    /// The process was killed by stressdeck because the user stopped the bench.
    Stopped,
    /// The process could not be started.
    SpawnFailed(String),
}

impl CommandOutcome {
    pub fn label(&self) -> String {
        match self {
            Self::Exited { code: Some(code) } => format!("код {code}"),
            Self::Exited { code: None } => "сигнал".to_string(),
            Self::TimedOut => "таймаут".to_string(),
            Self::Stopped => "остановлена".to_string(),
            Self::SpawnFailed(message) => format!("ошибка запуска: {message}"),
        }
    }
}

/// Result of a single run: how long it took and how it ended.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandRunResult {
    pub index: usize,
    pub duration: Duration,
    pub outcome: CommandOutcome,
}

/// Aggregate result of a command bench.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandBenchResult {
    pub program: String,
    pub runs_requested: usize,
    pub runs_completed: usize,
    /// `true` when the bench was interrupted by the user.
    pub stopped: bool,
    /// Per-run results in execution order.
    pub runs: Vec<CommandRunResult>,
    /// min/mean/max/stddev over all completed runs.
    pub stats: Option<TimeStats>,
}

/// Splits a command line into a program and arguments, honouring double
/// quotes. No shell features (pipes, redirection) are supported by design.
pub fn parse_command_line(text: &str) -> Result<(String, Vec<String>), BenchError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(BenchError::InvalidParameters(
            "Команда: введите программу и аргументы".to_string(),
        ));
    }
    if trimmed.len() > MAX_COMMAND_LEN {
        return Err(BenchError::InvalidParameters(format!(
            "Команда: не длиннее {MAX_COMMAND_LEN} символов"
        )));
    }

    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for character in trimmed.chars() {
        match character {
            '"' => in_quotes = !in_quotes,
            ' ' | '\t' if !in_quotes => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }

    let (Some(program), rest) = (parts.first(), &parts[1..]) else {
        return Err(BenchError::InvalidParameters(
            "Команда: не удалось выделить программу".to_string(),
        ));
    };
    Ok((program.clone(), rest.to_vec()))
}

/// Callback receiving each finished run, used for progress reporting.
pub type RunReporter<'a> = dyn Fn(&CommandRunResult) + Send + 'a;

/// Runs the command `params.runs` times, honouring `stop` and the per-run
/// timeout. `report` is called once per finished run.
/// Only children started here are ever killed.
pub fn run_command_bench(
    params: &CommandBenchParams,
    stop: &AtomicBool,
    report: &RunReporter<'_>,
) -> CommandBenchResult {
    let mut result = CommandBenchResult {
        program: params.program.clone(),
        runs_requested: params.runs,
        runs_completed: 0,
        stopped: false,
        runs: Vec::new(),
        stats: None,
    };

    for index in 0..params.runs {
        if stop.load(Ordering::Relaxed) {
            result.stopped = true;
            break;
        }
        let run = run_once(params, index, stop);
        report(&run);
        let stopped_run = run.outcome == CommandOutcome::Stopped;
        if stopped_run {
            result.stopped = true;
        }
        // A run killed by the user is listed but excluded from the statistics
        // and from the completed counter.
        result.runs.push(run);
        if !stopped_run {
            result.runs_completed += 1;
        }
    }

    if stop.load(Ordering::Relaxed) && result.runs_completed < params.runs {
        result.stopped = true;
    }

    let durations: Vec<Duration> = result
        .runs
        .iter()
        .filter(|run| run.outcome != CommandOutcome::Stopped)
        .map(|run| run.duration)
        .collect();
    result.stats = time_stats(&durations);
    result
}

fn run_once(params: &CommandBenchParams, index: usize, stop: &AtomicBool) -> CommandRunResult {
    let started = Instant::now();
    let mut command = std::process::Command::new(&params.program);
    command
        .args(&params.args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    let spawn = command.spawn();
    let mut child = match spawn {
        Ok(child) => child,
        Err(error) => {
            return CommandRunResult {
                index,
                duration: started.elapsed(),
                outcome: CommandOutcome::SpawnFailed(error.to_string()),
            };
        }
    };

    let deadline = started + params.timeout;
    let outcome = loop {
        if stop.load(Ordering::Relaxed) {
            // The child was started by this bench, so killing it is allowed.
            let _ = child.kill();
            let _ = child.wait();
            break CommandOutcome::Stopped;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                break CommandOutcome::Exited {
                    code: status.code(),
                };
            }
            Ok(None) => {}
            Err(error) => {
                break CommandOutcome::SpawnFailed(error.to_string());
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break CommandOutcome::TimedOut;
        }
        std::thread::sleep(WAIT_POLL_INTERVAL);
    };

    CommandRunResult {
        index,
        duration: started.elapsed(),
        outcome,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::channel;

    use super::*;

    fn params(runs: usize, timeout: Duration) -> CommandBenchParams {
        CommandBenchParams {
            program: "cmd".to_string(),
            args: vec!["/C".to_string(), "exit".to_string(), "0".to_string()],
            runs,
            timeout,
        }
    }

    #[cfg(unix)]
    fn short_command() -> CommandBenchParams {
        CommandBenchParams {
            program: "sh".to_string(),
            args: vec!["-c".to_string(), "exit 0".to_string()],
            runs: 5,
            timeout: Duration::from_secs(10),
        }
    }

    #[cfg(windows)]
    fn short_command() -> CommandBenchParams {
        CommandBenchParams {
            program: "cmd".to_string(),
            args: vec!["/C".to_string(), "exit 0".to_string()],
            runs: 5,
            timeout: Duration::from_secs(10),
        }
    }

    #[test]
    fn parse_command_line_splits_program_and_args() {
        let (program, args) =
            parse_command_line("ping -n 1 127.0.0.1").expect("простая команда должна разбираться");
        assert_eq!(program, "ping");
        assert_eq!(args, vec!["-n", "1", "127.0.0.1"]);

        let (program, args) =
            parse_command_line(" \"my app.exe\" -v ").expect("кавычки должны работать");
        assert_eq!(program, "my app.exe");
        assert_eq!(args, vec!["-v"]);
    }

    #[test]
    fn parse_command_line_rejects_empty_and_oversized() {
        assert!(parse_command_line("").is_err());
        assert!(parse_command_line("   ").is_err());
        let long = "x".repeat(MAX_COMMAND_LEN + 1);
        assert!(parse_command_line(&long).is_err());
    }

    #[test]
    fn five_runs_produce_stats_and_exit_codes() {
        let stop = AtomicBool::new(false);
        let (tx, rx) = channel();
        let report = move |run: &CommandRunResult| {
            let _ = tx.send(run.clone());
        };
        let result = run_command_bench(&short_command(), &stop, &report);

        assert_eq!(result.runs_completed, 5);
        assert_eq!(result.runs.len(), 5);
        assert!(!result.stopped);
        let stats = result.stats.expect("статистика должна считаться");
        assert!(stats.min >= Duration::ZERO);
        assert!(stats.min <= stats.mean);
        assert!(stats.mean <= stats.max);
        assert!(stats.stddev >= Duration::ZERO);
        for run in &result.runs {
            assert_eq!(run.outcome, CommandOutcome::Exited { code: Some(0) });
        }
        // Every finished run was reported exactly once, in order.
        let reported: Vec<CommandRunResult> = rx.try_iter().collect();
        assert_eq!(reported.len(), 5);
        for (index, run) in reported.iter().enumerate() {
            assert_eq!(run.index, index);
        }
    }

    #[test]
    fn timeout_kills_run_and_is_reported() {
        let mut slow = short_command();
        #[cfg(windows)]
        {
            slow.program = "cmd".to_string();
            slow.args = vec!["/C".to_string(), "ping -n 10 127.0.0.1".to_string()];
        }
        #[cfg(unix)]
        {
            slow.program = "sh".to_string();
            slow.args = vec!["-c".to_string(), "sleep 10".to_string()];
        }
        slow.runs = 1;
        slow.timeout = Duration::from_millis(300);

        let stop = AtomicBool::new(false);
        let report = |_run: &CommandRunResult| {};
        let started = Instant::now();
        let result = run_command_bench(&slow, &stop, &report);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(result.runs_completed, 1);
        assert_eq!(result.runs[0].outcome, CommandOutcome::TimedOut);
    }

    #[test]
    fn spawn_failure_is_reported_not_fatal() {
        let mut bad = params(1, Duration::from_secs(5));
        bad.program = "определённо-несуществующая-программа-12345".to_string();
        bad.args = Vec::new();
        let stop = AtomicBool::new(false);
        let report = |_run: &CommandRunResult| {};
        let result = run_command_bench(&bad, &stop, &report);
        assert_eq!(result.runs_completed, 1);
        assert!(matches!(
            result.runs[0].outcome,
            CommandOutcome::SpawnFailed(_)
        ));
        assert!(result.stats.is_some());
    }

    #[test]
    fn stop_flag_interrupts_between_runs() {
        let mut slow = short_command();
        #[cfg(windows)]
        {
            slow.args = vec!["/C".to_string(), "ping -n 2 127.0.0.1".to_string()];
        }
        #[cfg(unix)]
        {
            slow.args = vec!["-c".to_string(), "sleep 1".to_string()];
        }
        slow.runs = 100;
        slow.timeout = Duration::from_secs(10);

        let stop = Arc::new(AtomicBool::new(false));
        let report = |_run: &CommandRunResult| {};
        // Stop while the first long run is still in progress.
        let stop_thread = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            stop_thread.store(true, Ordering::Relaxed);
        });
        let result = run_command_bench(&slow, &stop, &report);
        handle.join().expect("поток остановки должен завершиться");
        assert!(result.stopped);
        assert!(result.runs_completed < 100);
        assert!(!result.runs.is_empty());
        assert!(
            result.runs.len() <= 2,
            "после остановки новые прогоны не запускаются"
        );
        assert!(
            result
                .runs
                .iter()
                .any(|run| run.outcome == CommandOutcome::Stopped)
        );
        // The killed run is excluded from the statistics.
        assert_eq!(
            result.runs_completed,
            result
                .runs
                .iter()
                .filter(|run| run.outcome != CommandOutcome::Stopped)
                .count()
        );
    }

    #[test]
    fn stopped_runs_are_excluded_from_stats() {
        let mut slow = short_command();
        #[cfg(windows)]
        {
            slow.args = vec!["/C".to_string(), "ping -n 2 127.0.0.1".to_string()];
        }
        #[cfg(unix)]
        {
            slow.args = vec!["-c".to_string(), "sleep 1".to_string()];
        }
        slow.runs = 10;
        let stop = Arc::new(AtomicBool::new(false));
        let report = |_run: &CommandRunResult| {};
        let stop_thread = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            stop_thread.store(true, Ordering::Relaxed);
        });
        let result = run_command_bench(&slow, &stop, &report);
        handle.join().expect("поток остановки должен завершиться");
        assert!(result.stopped);
        let non_stopped: Vec<Duration> = result
            .runs
            .iter()
            .filter(|run| run.outcome != CommandOutcome::Stopped)
            .map(|run| run.duration)
            .collect();
        match result.stats {
            Some(stats) => {
                assert!(!non_stopped.is_empty());
                assert_eq!(
                    stats.max,
                    non_stopped.iter().copied().max().unwrap_or_default()
                );
            }
            None => assert!(non_stopped.is_empty()),
        }
    }
}
