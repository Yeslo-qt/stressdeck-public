//! Runner loop for mode 1 (System Stress + App Watch).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use sysinfo::System;

use super::{
    FinishReason, ProgressUpdate, RunSummary, RunnerCommand, RunnerEvent, StressRequest, TargetLoss,
};
use crate::config::Config;
use crate::load::cpu::CpuLoad;
use crate::load::http::{HttpLoad, HttpParams};
use crate::load::memory::{MemoryBudget, MemoryLoad};
use crate::load::{LoadError, LoadGenerator, LoadStats};
use crate::monitor::{ProcessKey, ProcessMonitor, TreeSnapshot};
use crate::report::{
    CommandBenchReport, HardwareBenchReport, ReportStatus, StressReport,
    write_command_bench_report, write_hardware_bench_report, write_stress_report,
};

const RUNNER_POLL_INTERVAL: Duration = Duration::from_millis(50);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const SAMPLER_POLL_INTERVAL: Duration = Duration::from_millis(50);

struct SamplerMessage {
    elapsed: Duration,
    tree: Option<TreeSnapshot>,
    pid_reused: bool,
}

struct ActiveRun {
    request: StressRequest,
    started_at: Instant,
    loads: Vec<Box<dyn LoadGenerator>>,
    sampler_stop: Arc<AtomicBool>,
    sampler_handle: Option<JoinHandle<()>>,
    sampler_rx: Receiver<SamplerMessage>,
    target: Option<TreeSnapshot>,
    target_lost: Option<TargetLoss>,
    /// Time series recorded for future reporting: (elapsed, tree snapshot).
    history: Vec<(Duration, TreeSnapshot)>,
    last_progress: Instant,
}

pub fn run_loop(
    config: Config,
    cpu_count: usize,
    commands: &Receiver<RunnerCommand>,
    events: &Sender<RunnerEvent>,
) {
    let mut active: Option<ActiveRun> = None;
    let mut bench: Option<super::bench::ActiveBench> = None;
    // Failure message of the current bench, recorded when its thread could
    // not produce a result (e.g. loads failed to start).
    let mut bench_failure: Option<String> = None;
    // Final outcome of the current bench, kept until its thread is joined.
    let mut bench_done: Option<super::BenchOutcome> = None;

    loop {
        // Commands are always polled with a short timeout so both the stress
        // run and the benchmark keep progressing.
        match commands.recv_timeout(RUNNER_POLL_INTERVAL) {
            Ok(RunnerCommand::Start(request)) => {
                if bench.is_some() {
                    let _ = events.send(RunnerEvent::StartFailed(
                        "идёт бенчмарк: дождитесь окончания или нажмите Esc.".to_string(),
                    ));
                } else if active.is_none() {
                    active = start_run(&config, cpu_count, request, events);
                }
                // A second Start while a test is running is ignored; the UI
                // does not allow it, and the active test keeps its own limit.
            }
            Ok(RunnerCommand::StartCommandBench(request)) => {
                if active.is_some() || bench.is_some() {
                    let _ = events.send(RunnerEvent::BenchStartFailed(
                        "сначала остановите текущий тест или бенчмарк (Esc).".to_string(),
                    ));
                } else {
                    match super::bench::spawn_command_bench(request, cpu_count) {
                        Ok(worker) => {
                            bench = Some(worker);
                            bench_failure = None;
                            bench_done = None;
                            let _ =
                                events.send(RunnerEvent::BenchStarted(super::BenchKind::Command));
                        }
                        Err(message) => {
                            let _ = events.send(RunnerEvent::BenchStartFailed(message));
                        }
                    }
                }
            }
            Ok(RunnerCommand::StartHardwareBench) => {
                if active.is_some() || bench.is_some() {
                    let _ = events.send(RunnerEvent::BenchStartFailed(
                        "сначала остановите текущий тест или бенчмарк (Esc).".to_string(),
                    ));
                } else {
                    match super::bench::spawn_hardware_bench(cpu_count) {
                        Ok(worker) => {
                            bench = Some(worker);
                            bench_failure = None;
                            bench_done = None;
                            let _ =
                                events.send(RunnerEvent::BenchStarted(super::BenchKind::Hardware));
                        }
                        Err(message) => {
                            let _ = events.send(RunnerEvent::BenchStartFailed(message));
                        }
                    }
                }
            }
            Ok(RunnerCommand::Stop) => {
                if active.is_some() {
                    finish_run(&mut active, FinishReason::UserStopped, &config, events);
                }
                if let Some(worker) = bench.as_ref() {
                    // The worker observes the flag and finishes; the loop
                    // joins it once its Done message arrives.
                    worker.stop.store(true, Ordering::Relaxed);
                }
            }
            Ok(RunnerCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                finish_run(&mut active, FinishReason::UserStopped, &config, events);
                if let Some(worker) = bench.take() {
                    let _ = super::bench::shutdown_bench(worker);
                }
                break;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }

        // Stress run maintenance.
        let finished = match active.as_mut() {
            None => None,
            Some(run) => {
                while let Ok(message) = run.sampler_rx.try_recv() {
                    match message.tree {
                        Some(tree) => {
                            run.history.push((message.elapsed, tree));
                            run.target = Some(tree);
                        }
                        None => {
                            if run.target_lost.is_none() {
                                run.target_lost = Some(TargetLoss {
                                    elapsed: message.elapsed,
                                    pid_reused: message.pid_reused,
                                });
                            }
                        }
                    }
                }

                if run.target_lost.is_some() {
                    Some(FinishReason::TargetLost)
                } else if run.started_at.elapsed() >= run.request.duration {
                    Some(FinishReason::TimeElapsed)
                } else {
                    None
                }
            }
        };

        if let Some(reason) = finished {
            finish_run(&mut active, reason, &config, events);
        } else if let Some(run) = active.as_mut()
            && run.last_progress.elapsed() >= PROGRESS_INTERVAL
        {
            run.last_progress = Instant::now();
            let elapsed = run.started_at.elapsed();
            let remaining = run.request.duration.saturating_sub(elapsed);
            let loads: Vec<LoadStats> = run
                .loads
                .iter()
                .map(|generator| generator.stats())
                .collect();
            let _ = events.send(RunnerEvent::Progress(ProgressUpdate {
                elapsed,
                remaining,
                loads,
                target: run.target,
                target_lost: run.target_lost,
            }));
        }

        // Benchmark maintenance.
        if let Some(worker) = bench.take_if(|worker| worker.handle.is_finished()) {
            // The thread has exited; joining is instant. Draining the channel
            // afterwards yields every message it sent, including the final
            // Done/Failed.
            let kind = worker.kind;
            let (rx, report_source) = super::bench::shutdown_bench(worker);
            while let Ok(message) = rx.try_recv() {
                match message {
                    super::bench::BenchMessage::Progress(stage) => {
                        let _ = events.send(RunnerEvent::BenchProgress(super::BenchProgress {
                            kind,
                            stage,
                        }));
                    }
                    super::bench::BenchMessage::Done(result) => bench_done = Some(result),
                    super::bench::BenchMessage::Failed(message) => {
                        bench_failure = Some(message);
                    }
                }
            }
            match bench_done.take() {
                Some(result) => {
                    let report = write_bench_report(&config, &report_source, &result);
                    let _ = events.send(RunnerEvent::BenchFinished {
                        outcome: result,
                        report,
                    });
                }
                None => {
                    let message = bench_failure
                        .take()
                        .unwrap_or_else(|| "поток бенчмарка завершился без результата".to_string());
                    let _ = events.send(RunnerEvent::BenchStartFailed(message));
                }
            }
        } else if let Some(worker) = bench.as_ref() {
            let kind = worker.kind;
            while let Ok(message) = worker.rx.try_recv() {
                match message {
                    super::bench::BenchMessage::Progress(stage) => {
                        let _ = events.send(RunnerEvent::BenchProgress(super::BenchProgress {
                            kind,
                            stage,
                        }));
                    }
                    super::bench::BenchMessage::Done(result) => bench_done = Some(result),
                    super::bench::BenchMessage::Failed(message) => {
                        bench_failure = Some(message);
                    }
                }
            }
        }
    }
}

fn start_run(
    config: &Config,
    cpu_count: usize,
    request: StressRequest,
    events: &Sender<RunnerEvent>,
) -> Option<ActiveRun> {
    let mut loads = match build_loads(
        request.cpu_percent,
        request.ram_bytes,
        request.http.as_ref(),
        cpu_count,
    ) {
        Ok(loads) => loads,
        Err(message) => {
            let _ = events.send(RunnerEvent::StartFailed(message));
            return None;
        }
    };

    let started_at = Instant::now();
    let (sampler_tx, sampler_rx) = mpsc::channel();
    let sampler_stop = Arc::new(AtomicBool::new(false));
    let sampler_handle = match spawn_sampler(
        request.target,
        config.refresh_interval,
        started_at,
        Arc::clone(&sampler_stop),
        sampler_tx,
    ) {
        Ok(handle) => handle,
        Err(error) => {
            stop_loads(&mut loads);
            let _ = events.send(RunnerEvent::StartFailed(format!(
                "не удалось запустить сэмплер: {error}"
            )));
            return None;
        }
    };

    let _ = events.send(RunnerEvent::Started {
        target_pid: request.target.pid,
        target_name: request.target_name.clone(),
        duration: request.duration,
    });

    Some(ActiveRun {
        request,
        started_at,
        loads,
        sampler_stop,
        sampler_handle: Some(sampler_handle),
        sampler_rx,
        target: None,
        target_lost: None,
        history: Vec::new(),
        last_progress: started_at
            .checked_sub(PROGRESS_INTERVAL)
            .unwrap_or(started_at),
    })
}

pub(super) fn build_loads(
    cpu_percent: f32,
    ram_bytes: u64,
    http: Option<&HttpParams>,
    cpu_count: usize,
) -> Result<Vec<Box<dyn LoadGenerator>>, String> {
    // Validate the HTTP URL (resolution, loopback only) and build its client
    // before any other load is started, so a bad URL never reaches the network.
    let http_load = match http {
        Some(params) => Some(HttpLoad::new(params.clone()).map_err(|error| error.to_string())?),
        None => None,
    };

    let mut loads: Vec<Box<dyn LoadGenerator>> = Vec::new();

    if ram_bytes > 0 {
        let mut memory = MemoryLoad::new(ram_bytes, current_memory_budget());
        if let Err(error) = memory.start() {
            return Err(error.to_string());
        }
        loads.push(Box::new(memory));
    }

    if cpu_percent > 0.0 {
        let mut cpu = CpuLoad::new(cpu_count, cpu_percent);
        if let Err(error) = cpu.start() {
            stop_loads(&mut loads);
            return Err(match error {
                LoadError::InvalidParameters(message) => message,
                other => other.to_string(),
            });
        }
        loads.push(Box::new(cpu));
    }

    if let Some(mut http) = http_load {
        if let Err(error) = http.start() {
            stop_loads(&mut loads);
            return Err(error.to_string());
        }
        loads.push(Box::new(http));
    }

    if loads.is_empty() {
        return Err("не задана ни одна нагрузка: укажите CPU > 0, RAM > 0 или URL".to_string());
    }
    Ok(loads)
}

fn current_memory_budget() -> MemoryBudget {
    let mut system = System::new();
    system.refresh_memory();
    MemoryBudget::from_snapshot(system.total_memory(), system.available_memory())
}

pub(super) fn stop_loads(loads: &mut [Box<dyn LoadGenerator>]) {
    for generator in loads {
        generator.stop();
    }
}

fn spawn_sampler(
    target: ProcessKey,
    interval: Duration,
    started_at: Instant,
    stop: Arc<AtomicBool>,
    tx: Sender<SamplerMessage>,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("stressdeck-sampler".to_string())
        .spawn(move || {
            let mut monitor = ProcessMonitor::new(interval);
            let mut first = true;
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if first || monitor.refresh_if_due() {
                    first = false;
                    let elapsed = started_at.elapsed();
                    let tree = monitor.tree_snapshot(&target);
                    let lost = tree.is_none();
                    let pid_reused = lost && monitor.pid_is_reused(&target);
                    let message = SamplerMessage {
                        elapsed,
                        tree,
                        pid_reused,
                    };
                    if tx.send(message).is_err() || lost {
                        break;
                    }
                }
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(SAMPLER_POLL_INTERVAL);
            }
        })
}

fn finish_run(
    active: &mut Option<ActiveRun>,
    reason: FinishReason,
    config: &Config,
    events: &Sender<RunnerEvent>,
) {
    let Some(mut run) = active.take() else {
        return;
    };

    // Capture generator statistics before stopping: stopping releases the
    // RAM load, whose stats report zero allocated bytes afterwards.
    let load_stats: Vec<LoadStats> = run
        .loads
        .iter()
        .map(|generator| generator.stats())
        .collect();

    // Stop generators first so RAM is released as soon as possible.
    stop_loads(&mut run.loads);

    run.sampler_stop.store(true, Ordering::Relaxed);
    if let Some(handle) = run.sampler_handle.take() {
        let _ = handle.join();
    }

    let elapsed = match reason {
        FinishReason::TimeElapsed => run.request.duration,
        FinishReason::TargetLost => run
            .target_lost
            .map_or_else(|| run.started_at.elapsed(), |loss| loss.elapsed),
        FinishReason::UserStopped => run.started_at.elapsed().min(run.request.duration),
    };

    let report = StressReport::build(
        &run.request,
        reason,
        elapsed,
        run.target_lost,
        &load_stats,
        &run.history,
    );
    let report = ReportStatus::from(write_stress_report(
        &config.reports_dir,
        &report,
        SystemTime::now(),
    ));

    let summary = RunSummary {
        reason,
        elapsed,
        duration: run.request.duration,
        target_pid: run.request.target.pid,
        target_name: run.request.target_name.clone(),
        target_loss: run.target_lost,
        samples: run.history.len(),
        report,
    };
    let _ = events.send(RunnerEvent::Finished(summary));
}

/// Writes the JSON report of a finished benchmark into the configured
/// reports directory and returns where it was saved (or why it failed).
fn write_bench_report(
    config: &Config,
    source: &super::bench::BenchReportSource,
    outcome: &super::BenchOutcome,
) -> ReportStatus {
    let now = SystemTime::now();
    let result = match (source, outcome) {
        (
            super::bench::BenchReportSource::Command(request),
            super::BenchOutcome::Command(result),
        ) => {
            let report = CommandBenchReport::build(request, result);
            write_command_bench_report(&config.reports_dir, &report, now)
        }
        (
            super::bench::BenchReportSource::Hardware { cpu_threads },
            super::BenchOutcome::Hardware(result),
        ) => {
            let report = HardwareBenchReport::build(result, *cpu_threads);
            write_hardware_bench_report(&config.reports_dir, &report, now)
        }
        _ => {
            return ReportStatus::Failed(
                "тип бенчмарка не совпал с полученным результатом".to_string(),
            );
        }
    };
    ReportStatus::from(result)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::AtomicU32;

    use super::super::{BenchKind, BenchOutcome, BenchProgress, BenchStage, CommandBenchRequest};
    use super::*;

    /// Config whose reports go to a per-test temporary directory removed on
    /// drop, so tests never write into the project's `reports/` directory.
    struct TestConfig {
        config: Config,
        dir: PathBuf,
    }

    impl TestConfig {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let index = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "stressdeck-runner-test-{name}-{}-{index}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let config = Config {
                reports_dir: dir.clone(),
                ..Config::default()
            };
            Self { config, dir }
        }
    }

    impl Drop for TestConfig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Unwraps a written report and parses its JSON.
    fn report_json(status: &ReportStatus) -> (PathBuf, serde_json::Value) {
        let ReportStatus::Written(path) = status else {
            panic!("отчёт должен быть записан, получено {status:?}");
        };
        let text = std::fs::read_to_string(path).expect("отчёт должен читаться");
        let value: serde_json::Value =
            serde_json::from_str(&text).expect("отчёт должен быть валидным JSON");
        (path.clone(), value)
    }

    /// Key of this test process in the process monitor.
    fn self_target() -> ProcessKey {
        let monitor = ProcessMonitor::new(Duration::from_millis(200));
        monitor
            .filtered("")
            .into_iter()
            .find(|info| info.key.pid == std::process::id())
            .map(|info| info.key)
            .expect("собственный процесс должен быть в списке процессов")
    }

    fn spawn_short_lived_child() -> std::io::Result<Child> {
        #[cfg(windows)]
        {
            Command::new("cmd")
                .args(["/C", "ping", "-n", "3", "127.0.0.1"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        }
        #[cfg(not(windows))]
        {
            Command::new("sh")
                .args(["-c", "sleep 1.5"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        }
    }

    fn start_ok_server() -> (String, Arc<AtomicBool>, JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener =
            TcpListener::bind("127.0.0.1:0").expect("тестовый сервер должен открыть порт");
        let addr = listener
            .local_addr()
            .expect("адрес тестового сервера должен быть доступен");
        listener
            .set_nonblocking(true)
            .expect("nonblocking должен включиться");
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                        let mut buffer = [0_u8; 512];
                        let _ = stream.read(&mut buffer);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}/"), stop, handle)
    }

    #[test]
    fn combined_cpu_ram_and_http_loads_run_together() {
        let (url, stop, handle) = start_ok_server();
        let request = StressRequest {
            target: ProcessKey {
                pid: std::process::id(),
                start_time: 1,
            },
            target_name: "self".to_string(),
            cpu_percent: 50.0,
            ram_bytes: 16 * 1024 * 1024,
            http: Some(crate::load::http::HttpParams {
                url,
                rps: 50.0,
                concurrency: 2,
                timeout: Duration::from_secs(1),
            }),
            duration: Duration::from_secs(1),
        };
        let mut loads = match build_loads(
            request.cpu_percent,
            request.ram_bytes,
            request.http.as_ref(),
            4,
        ) {
            Ok(loads) => loads,
            Err(message) => {
                stop.store(true, Ordering::Relaxed);
                let _ = handle.join();
                panic!("не удалось запустить нагрузки: {message}");
            }
        };
        std::thread::sleep(Duration::from_millis(600));
        let stats: Vec<LoadStats> = loads.iter().map(|load| load.stats()).collect();
        stop_loads(&mut loads);
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();

        assert!(stats.iter().any(|stats| matches!(
            stats,
            LoadStats::Cpu(cpu) if cpu.running && cpu.worker_threads == 2
        )));
        assert!(stats.iter().any(|stats| matches!(
            stats,
            LoadStats::Memory(memory)
                if memory.running && memory.allocated_bytes == 16 * 1024 * 1024
        )));
        let http = stats.iter().find_map(|stats| match stats {
            LoadStats::Http(http) => Some(http),
            _ => None,
        });
        let Some(http) = http else {
            panic!("ожидалась статистика HTTP");
        };
        assert!(http.running);
        assert!(http.succeeded > 0, "HTTP-запросы должны были пройти");
        assert!(http.latency.is_some());
    }

    #[test]
    fn http_load_rejects_non_loopback_url_before_starting_other_loads() {
        let request = StressRequest {
            target: ProcessKey {
                pid: 1,
                start_time: 1,
            },
            target_name: "test".to_string(),
            cpu_percent: 50.0,
            ram_bytes: 0,
            http: Some(crate::load::http::HttpParams {
                url: "http://192.168.1.10:8080/".to_string(),
                rps: 10.0,
                concurrency: 1,
                timeout: Duration::from_secs(1),
            }),
            duration: Duration::from_secs(1),
        };
        match build_loads(
            request.cpu_percent,
            request.ram_bytes,
            request.http.as_ref(),
            2,
        ) {
            Err(message) => assert!(message.contains("loopback"), "{message}"),
            Ok(_) => panic!("не-loopback URL должен отклоняться"),
        }
    }

    #[test]
    fn sampler_records_target_disappearance_with_time() {
        let Ok(mut child) = spawn_short_lived_child() else {
            panic!("не удалось запустить дочерний процесс");
        };
        let pid = child.id();

        let monitor = ProcessMonitor::new(Duration::from_millis(200));
        let target = monitor
            .filtered("")
            .into_iter()
            .find(|info| info.key.pid == pid)
            .map(|info| info.key);
        let Some(target) = target else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("дочерний процесс не найден в списке");
        };

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let started_at = Instant::now();
        let handle = match spawn_sampler(
            target,
            Duration::from_millis(200),
            started_at,
            Arc::clone(&stop),
            tx,
        ) {
            Ok(handle) => handle,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("не удалось запустить сэмплер");
            }
        };

        let mut loss = None;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(message) => {
                    if message.tree.is_none() {
                        loss = Some(message);
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        let _ = child.wait();

        let Some(loss) = loss else {
            panic!("исчезновение цели не зафиксировано");
        };
        assert!(!loss.pid_reused);
        assert!(loss.elapsed > Duration::ZERO);
        assert!(loss.elapsed <= Duration::from_secs(8));
    }

    fn bench_request(
        runs: usize,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> RunnerCommand {
        RunnerCommand::StartCommandBench(CommandBenchRequest {
            params: crate::bench::command::CommandBenchParams {
                program: program.to_string(),
                args: args.iter().map(|arg| (*arg).to_string()).collect(),
                runs,
                timeout,
            },
            with_load: None,
        })
    }

    /// Collects runner events until `BenchFinished`, returning the events seen
    /// before it (including `BenchStarted`/`BenchProgress`), the outcome and
    /// the report status.
    fn wait_for_bench_finished(
        events: &Receiver<RunnerEvent>,
        timeout: Duration,
    ) -> (Vec<RunnerEvent>, BenchOutcome, ReportStatus) {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("бенчмарк не завершился за {timeout:?}; события: {seen:?}");
            }
            match events.recv_timeout(remaining.min(Duration::from_millis(200))) {
                Ok(RunnerEvent::BenchFinished { outcome, report }) => {
                    return (seen, outcome, report);
                }
                Ok(event) => seen.push(event),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("канал событий закрылся до завершения бенчмарка: {seen:?}");
                }
            }
        }
    }

    #[test]
    fn run_loop_runs_command_bench_to_completion() {
        let reports = TestConfig::new("command-complete");
        let config = reports.config.clone();
        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            run_loop(config, 2, &command_rx, &event_tx);
        });

        #[cfg(windows)]
        let request = bench_request(2, "cmd", &["/C", "exit", "0"], Duration::from_secs(10));
        #[cfg(not(windows))]
        let request = bench_request(2, "sh", &["-c", "exit 0"], Duration::from_secs(10));
        command_tx
            .send(request)
            .expect("команда старта должна отправиться");

        let (seen, outcome, report) = wait_for_bench_finished(&event_rx, Duration::from_secs(15));
        let _ = command_tx.send(RunnerCommand::Shutdown);
        handle.join().expect("поток runner не должен паниковать");

        let (path, value) = report_json(&report);
        assert_eq!(path.parent(), Some(reports.dir.as_path()));
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["kind"], "command_bench");
        assert_eq!(value["parameters"]["runs"], 2);
        assert_eq!(value["result"]["runs_completed"], 2);
        assert_eq!(value["result"]["stopped"].as_bool(), Some(false));
        assert_eq!(value["result"]["runs"].as_array().map(Vec::len), Some(2));

        assert!(seen.contains(&RunnerEvent::BenchStarted(BenchKind::Command)));
        assert!(seen.iter().any(|event| matches!(
            event,
            RunnerEvent::BenchProgress(progress)
                if *progress
                    == BenchProgress {
                        kind: BenchKind::Command,
                        stage: BenchStage::CommandRun {
                            completed: 2,
                            total: 2,
                        },
                    }
        )));
        match outcome {
            BenchOutcome::Command(result) => {
                assert_eq!(result.runs_requested, 2);
                assert_eq!(result.runs_completed, 2);
                assert!(!result.stopped);
                let stats = result.stats.expect("статистика должна считаться");
                assert!(stats.min <= stats.mean && stats.mean <= stats.max);
                for run in &result.runs {
                    assert_eq!(
                        run.outcome,
                        crate::bench::command::CommandOutcome::Exited { code: Some(0) }
                    );
                }
            }
            other => panic!("ожидался результат Command, получено {other:?}"),
        }
    }

    #[test]
    fn run_loop_stop_cancels_hardware_bench_before_disk() {
        let reports = TestConfig::new("hardware-stop");
        let config = reports.config.clone();
        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            run_loop(config, 2, &command_rx, &event_tx);
        });

        command_tx
            .send(RunnerCommand::StartHardwareBench)
            .expect("команда старта должна отправиться");

        let mut started = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !started && Instant::now() < deadline {
            if let Ok(RunnerEvent::BenchStarted(BenchKind::Hardware)) =
                event_rx.recv_timeout(Duration::from_millis(200))
            {
                started = true;
            }
        }
        assert!(started, "hardware bench должен был начаться");
        command_tx
            .send(RunnerCommand::Stop)
            .expect("команда остановки должна отправиться");

        let (seen, outcome, report) = wait_for_bench_finished(&event_rx, Duration::from_secs(30));
        let _ = command_tx.send(RunnerCommand::Shutdown);
        handle.join().expect("поток runner не должен паниковать");

        let (path, value) = report_json(&report);
        assert_eq!(path.parent(), Some(reports.dir.as_path()));
        assert_eq!(value["kind"], "hardware_bench");
        assert_eq!(value["parameters"]["cpu_threads"], 2);
        assert_eq!(value["result"]["stopped"].as_bool(), Some(true));
        assert!(!value["result"]["cpu_single"].is_null());
        assert!(value["result"]["disk"].is_null());

        assert!(seen.iter().any(|event| matches!(
            event,
            RunnerEvent::BenchProgress(progress)
                if progress.kind == BenchKind::Hardware
                    && progress.stage == BenchStage::CpuSingle
        )));
        match outcome {
            BenchOutcome::Hardware(result) => {
                assert!(result.stopped);
                let single = result.cpu_single.expect("CPU single должен быть записан");
                assert!(single.iterations < crate::bench::CPU_BENCH_ITERATIONS);
                if let Some(multi) = result.cpu_multi {
                    assert!(multi.stopped);
                } else {
                    assert!(single.stopped);
                    assert_eq!(single.score, 0.0);
                }
                assert!(
                    result.disk.is_none(),
                    "после остановки дисковый этап не должен запускаться"
                );
            }
            other => panic!("ожидался результат Hardware, получено {other:?}"),
        }
        let temp =
            std::env::temp_dir().join(format!("stressdeck-disk-bench-{}.tmp", std::process::id()));
        assert!(!temp.exists(), "временный файл не должен оставаться");
    }

    #[test]
    fn run_loop_stop_cancels_running_command_bench() {
        let reports = TestConfig::new("command-stop");
        let config = reports.config.clone();
        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            run_loop(config, 2, &command_rx, &event_tx);
        });

        #[cfg(windows)]
        let request = bench_request(
            10,
            "cmd",
            &["/C", "ping -n 2 127.0.0.1"],
            Duration::from_secs(10),
        );
        #[cfg(not(windows))]
        let request = bench_request(10, "sh", &["-c", "sleep 1"], Duration::from_secs(10));
        command_tx
            .send(request)
            .expect("команда старта должна отправиться");

        // Wait until the first run has finished and the second (also long) run
        // is in progress, then stop the bench while that run is executing.
        let mut first_run_done = false;
        let deadline = Instant::now() + Duration::from_secs(15);
        while !first_run_done && Instant::now() < deadline {
            match event_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(RunnerEvent::BenchProgress(BenchProgress {
                    kind: BenchKind::Command,
                    stage:
                        BenchStage::CommandRun {
                            completed: 1,
                            total: 10,
                        },
                })) => {
                    first_run_done = true;
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(first_run_done, "первый прогон должен был завершиться");
        command_tx
            .send(RunnerCommand::Stop)
            .expect("команда остановки должна отправиться");

        let (_, outcome, report) = wait_for_bench_finished(&event_rx, Duration::from_secs(10));
        let _ = command_tx.send(RunnerCommand::Shutdown);
        handle.join().expect("поток runner не должен паниковать");

        let (path, value) = report_json(&report);
        assert_eq!(path.parent(), Some(reports.dir.as_path()));
        assert_eq!(value["kind"], "command_bench");
        assert_eq!(value["result"]["stopped"].as_bool(), Some(true));
        assert_eq!(value["result"]["runs_requested"], 10);
        assert_eq!(value["result"]["runs_completed"], 1);
        let runs = value["result"]["runs"]
            .as_array()
            .expect("прогоны должны быть массивом");
        assert_eq!(runs.len(), 2, "первый прогон и прерванный второй");
        assert_eq!(runs[1]["status"], "stopped");

        match outcome {
            BenchOutcome::Command(result) => {
                assert!(result.stopped);
                assert_eq!(result.runs_requested, 10);
                assert_eq!(result.runs_completed, 1);
                assert_eq!(result.runs.len(), 2, "первый прогон и прерванный второй");
                assert_eq!(
                    result.runs[0].outcome,
                    crate::bench::command::CommandOutcome::Exited { code: Some(0) }
                );
                assert_eq!(
                    result.runs[1].outcome,
                    crate::bench::command::CommandOutcome::Stopped
                );
                let stats = result
                    .stats
                    .expect("первый прогон должен попасть в статистику");
                assert_eq!(stats.min, result.runs[0].duration);
                assert_eq!(stats.max, result.runs[0].duration);
            }
            other => panic!("ожидался результат Command, получено {other:?}"),
        }
    }

    fn wait_for_run_finished(events: &Receiver<RunnerEvent>, timeout: Duration) -> RunSummary {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("тест не завершился за {timeout:?}");
            }
            match events.recv_timeout(remaining.min(Duration::from_millis(200))) {
                Ok(RunnerEvent::Finished(summary)) => return summary,
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("канал событий закрылся до завершения теста");
                }
            }
        }
    }

    #[test]
    fn run_loop_writes_stress_report_when_time_elapses() {
        let reports = TestConfig::new("stress-elapsed");
        let config = reports.config.clone();
        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            run_loop(config, 2, &command_rx, &event_tx);
        });

        command_tx
            .send(RunnerCommand::Start(StressRequest {
                target: self_target(),
                target_name: "self".to_string(),
                cpu_percent: 50.0,
                ram_bytes: 0,
                http: None,
                duration: Duration::from_millis(300),
            }))
            .expect("команда старта должна отправиться");

        let summary = wait_for_run_finished(&event_rx, Duration::from_secs(10));
        let _ = command_tx.send(RunnerCommand::Shutdown);
        handle.join().expect("поток runner не должен паниковать");

        assert_eq!(summary.reason, FinishReason::TimeElapsed);
        assert_eq!(summary.duration, Duration::from_millis(300));
        let (path, value) = report_json(&summary.report);
        assert_eq!(path.parent(), Some(reports.dir.as_path()));
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["kind"], "stress");
        assert_eq!(value["parameters"]["target"]["pid"], std::process::id());
        assert_eq!(value["parameters"]["duration_ms"], 300.0);
        assert_eq!(value["parameters"]["cpu_percent"], 50.0);
        assert_eq!(value["result"]["reason"], "time_elapsed");
        assert_eq!(value["result"]["duration_ms"], 300.0);
        assert_eq!(value["result"]["samples_count"], summary.samples);
        let loads = value["result"]["loads"]
            .as_array()
            .expect("нагрузки должны быть массивом");
        assert_eq!(loads.len(), 1);
        assert_eq!(loads[0]["type"], "cpu");
        assert_eq!(loads[0]["worker_threads"], 1);
        assert!(
            value["result"]["target_samples"]
                .as_array()
                .is_some_and(|samples| !samples.is_empty()),
            "должна быть хотя бы одна выборка дерева цели"
        );
    }

    #[test]
    fn run_loop_stop_writes_stress_report() {
        let reports = TestConfig::new("stress-stopped");
        let config = reports.config.clone();
        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            run_loop(config, 2, &command_rx, &event_tx);
        });

        command_tx
            .send(RunnerCommand::Start(StressRequest {
                target: self_target(),
                target_name: "self".to_string(),
                cpu_percent: 50.0,
                ram_bytes: 0,
                http: None,
                duration: Duration::from_secs(10),
            }))
            .expect("команда старта должна отправиться");

        let mut started = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !started && Instant::now() < deadline {
            if let Ok(RunnerEvent::Started { .. }) =
                event_rx.recv_timeout(Duration::from_millis(200))
            {
                started = true;
            }
        }
        assert!(started, "тест должен был начаться");
        command_tx
            .send(RunnerCommand::Stop)
            .expect("команда остановки должна отправиться");

        let summary = wait_for_run_finished(&event_rx, Duration::from_secs(10));
        let _ = command_tx.send(RunnerCommand::Shutdown);
        handle.join().expect("поток runner не должен паниковать");

        assert_eq!(summary.reason, FinishReason::UserStopped);
        assert!(summary.elapsed < Duration::from_secs(5));
        let (path, value) = report_json(&summary.report);
        assert_eq!(path.parent(), Some(reports.dir.as_path()));
        assert_eq!(value["kind"], "stress");
        assert_eq!(value["result"]["reason"], "user_stopped");
        assert_eq!(value["parameters"]["duration_ms"], 10_000.0);
        let loads = value["result"]["loads"]
            .as_array()
            .expect("нагрузки должны быть массивом");
        assert_eq!(loads.len(), 1);
        assert_eq!(loads[0]["type"], "cpu");
        assert_eq!(loads[0]["worker_threads"], 1);
    }
}
