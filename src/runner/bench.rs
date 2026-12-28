//! Benchmark worker threads: own the cancel flag and report progress and
//! results to the runner loop through a channel.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use super::{BenchKind, BenchOutcome, BenchStage, CommandBenchRequest, HardwareBenchResult};
use crate::bench::command::run_command_bench;
use crate::bench::cpu::{bench_multi, bench_single};
use crate::bench::disk::{DiskStage, run_disk_bench_with};
use crate::runner::stress::{build_loads, stop_loads};

/// What the runner needs to build the JSON report of a benchmark once it
/// finishes: the original request for a command bench, or the thread count
/// used as the multi-thread reference for a hardware bench.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BenchReportSource {
    Command(CommandBenchRequest),
    Hardware { cpu_threads: usize },
}

/// A benchmark tracked by the runner loop.
pub(crate) struct ActiveBench {
    pub kind: BenchKind,
    pub stop: Arc<AtomicBool>,
    pub handle: JoinHandle<()>,
    pub rx: Receiver<BenchMessage>,
    pub report: BenchReportSource,
}

/// Messages from the bench thread to the runner loop.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BenchMessage {
    Progress(BenchStage),
    Done(BenchOutcome),
    Failed(String),
}

/// A freshly started benchmark thread and its wiring, before the runner
/// starts tracking it.
struct SpawnedThread {
    stop: Arc<AtomicBool>,
    rx: Receiver<BenchMessage>,
    handle: JoinHandle<()>,
}

fn spawn_bench_thread(
    name: &str,
    body: impl FnOnce(&Sender<BenchMessage>, &Arc<AtomicBool>) + Send + 'static,
) -> Result<SpawnedThread, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = channel::<BenchMessage>();
    let worker_stop = Arc::clone(&stop);
    let worker_tx = tx.clone();
    let handle = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || body(&worker_tx, &worker_stop))
        .map_err(|error| format!("не удалось запустить поток бенчмарка: {error}"))?;
    // The worker keeps its own sender; drop ours so the channel closes when
    // the worker exits.
    drop(tx);
    Ok(SpawnedThread { stop, rx, handle })
}

/// Spawns the command bench (mode 3). When `with_load` is set, the same loads
/// as a stress run are started for the duration of the bench and stopped at
/// the end (or on cancel).
pub(crate) fn spawn_command_bench(
    request: CommandBenchRequest,
    cpu_count: usize,
) -> Result<ActiveBench, String> {
    let report = BenchReportSource::Command(request.clone());
    let SpawnedThread { stop, rx, handle } =
        spawn_bench_thread("stressdeck-bench-cmd", move |tx, stop| {
            let mut loads = match &request.with_load {
                Some(spec) => match build_loads(
                    spec.cpu_percent,
                    spec.ram_bytes,
                    spec.http.as_ref(),
                    cpu_count,
                ) {
                    Ok(loads) => loads,
                    Err(message) => {
                        let _ = tx.send(BenchMessage::Failed(message));
                        return;
                    }
                },
                None => Vec::new(),
            };

            let total = request.params.runs;
            let progress_tx = tx.clone();
            let result = run_command_bench(&request.params, stop, &|run| {
                let _ = progress_tx.send(BenchMessage::Progress(BenchStage::CommandRun {
                    completed: run.index + 1,
                    total,
                }));
            });

            stop_loads(&mut loads);
            let _ = tx.send(BenchMessage::Done(BenchOutcome::Command(result)));
        })?;
    Ok(ActiveBench {
        kind: BenchKind::Command,
        stop,
        handle,
        rx,
        report,
    })
}

/// Spawns the hardware bench (mode 4): CPU single-thread, CPU multi-thread,
/// then disk write and read. Skipped phases stay `None` after a cancel.
pub(crate) fn spawn_hardware_bench(cpu_count: usize) -> Result<ActiveBench, String> {
    let SpawnedThread { stop, rx, handle } =
        spawn_bench_thread("stressdeck-bench-hw", move |tx, stop| {
            let mut result = HardwareBenchResult {
                cpu_single: None,
                cpu_multi: None,
                disk: None,
                stopped: false,
            };

            let _ = tx.send(BenchMessage::Progress(BenchStage::CpuSingle));
            let single = bench_single(stop);
            result.stopped = single.stopped;
            result.cpu_single = Some(single);

            if !result.stopped {
                let _ = tx.send(BenchMessage::Progress(BenchStage::CpuMulti));
                match bench_multi(cpu_count, stop) {
                    Ok(multi) => {
                        result.stopped = multi.stopped;
                        result.cpu_multi = Some(multi);
                    }
                    Err(message) => {
                        let _ = tx.send(BenchMessage::Failed(message.to_string()));
                        return;
                    }
                }
            }

            if !result.stopped {
                let progress_tx = tx.clone();
                let report = |stage: DiskStage| {
                    let bench_stage = match stage {
                        DiskStage::Write => BenchStage::DiskWrite,
                        DiskStage::Read => BenchStage::DiskRead,
                    };
                    let _ = progress_tx.send(BenchMessage::Progress(bench_stage));
                };
                let disk = run_disk_bench_with(stop, &report);
                result.stopped = disk.stopped;
                result.disk = Some(disk);
            }

            let _ = tx.send(BenchMessage::Done(BenchOutcome::Hardware(result)));
        })?;
    Ok(ActiveBench {
        kind: BenchKind::Hardware,
        stop,
        handle,
        rx,
        report: BenchReportSource::Hardware {
            cpu_threads: cpu_count,
        },
    })
}

/// Stops the benchmark, joins its thread and returns the message channel
/// for draining together with the data needed for its report. The thread has
/// usually already exited when this is called.
pub(crate) fn shutdown_bench(bench: ActiveBench) -> (Receiver<BenchMessage>, BenchReportSource) {
    bench.stop.store(true, Ordering::Relaxed);
    let _ = bench.handle.join();
    (bench.rx, bench.report)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::bench::command::{CommandBenchParams, CommandOutcome};
    use crate::runner::{CommandBenchRequest, LoadSpec};

    fn short_params(runs: usize) -> CommandBenchParams {
        #[cfg(windows)]
        {
            CommandBenchParams {
                program: "cmd".to_string(),
                args: vec!["/C".to_string(), "exit 0".to_string()],
                runs,
                timeout: Duration::from_secs(10),
            }
        }
        #[cfg(not(windows))]
        {
            CommandBenchParams {
                program: "sh".to_string(),
                args: vec!["-c".to_string(), "exit 0".to_string()],
                runs,
                timeout: Duration::from_secs(10),
            }
        }
    }

    fn drain_until_done(
        rx: &Receiver<BenchMessage>,
        timeout: Duration,
    ) -> (Vec<BenchStage>, Option<BenchOutcome>, Option<String>) {
        let deadline = Instant::now() + timeout;
        let mut stages = Vec::new();
        let mut outcome = None;
        let mut failure = None;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
                Ok(BenchMessage::Progress(stage)) => stages.push(stage),
                Ok(BenchMessage::Done(result)) => {
                    outcome = Some(result);
                    break;
                }
                Ok(BenchMessage::Failed(message)) => {
                    failure = Some(message);
                    break;
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        (stages, outcome, failure)
    }

    #[test]
    fn command_bench_worker_reports_progress_and_five_runs() {
        let worker = spawn_command_bench(
            CommandBenchRequest {
                params: short_params(5),
                with_load: None,
            },
            2,
        )
        .expect("поток бенчмарка должен запуститься");
        let ActiveBench {
            stop, handle, rx, ..
        } = worker;

        let (stages, outcome, failure) = drain_until_done(&rx, Duration::from_secs(30));
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();

        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(stages.len(), 5, "должен прийти прогресс по каждому прогону");
        assert!(matches!(
            stages.last(),
            Some(BenchStage::CommandRun {
                completed: 5,
                total: 5
            })
        ));
        match outcome {
            Some(BenchOutcome::Command(result)) => {
                let stats = result.stats.expect("статистика должна считаться");
                assert_eq!(result.runs_requested, 5);
                assert_eq!(result.runs_completed, 5);
                assert!(!result.stopped);
                assert!(stats.min <= stats.mean && stats.mean <= stats.max);
                for run in &result.runs {
                    assert_eq!(run.outcome, CommandOutcome::Exited { code: Some(0) });
                }
            }
            other => panic!("ожидался результат Command, получено {other:?}"),
        }
    }

    #[test]
    #[ignore = "долгий: полный hardware bench (100 млн итераций CPU и 256 МиБ диска)"]
    fn hardware_bench_completes_full_workload_and_removes_temp_file() {
        use crate::bench::{CPU_BENCH_ITERATIONS, DISK_BENCH_BYTES};

        let cpu_count = std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1);
        let worker = spawn_hardware_bench(cpu_count).expect("поток бенчмарка должен запуститься");
        let ActiveBench {
            stop, handle, rx, ..
        } = worker;

        let (stages, outcome, failure) = drain_until_done(&rx, Duration::from_secs(120));
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();

        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(
            stages,
            vec![
                BenchStage::CpuSingle,
                BenchStage::CpuMulti,
                BenchStage::DiskWrite,
                BenchStage::DiskRead,
            ]
        );
        match outcome {
            Some(BenchOutcome::Hardware(result)) => {
                assert!(!result.stopped);
                let single = result.cpu_single.expect("CPU single должен быть");
                let multi = result.cpu_multi.expect("CPU multi должен быть");
                assert_eq!(single.iterations, CPU_BENCH_ITERATIONS);
                assert_eq!(multi.iterations, CPU_BENCH_ITERATIONS);
                assert!(single.score > 0.0);
                assert!(multi.score > 0.0);
                let disk = result.disk.expect("диск должен быть");
                assert!(!disk.stopped);
                assert!(
                    disk.warnings
                        .iter()
                        .all(|warning| warning.contains("O_DIRECT")),
                    "{:?}",
                    disk.warnings
                );
                let write = disk.write.expect("запись должна быть");
                let read = disk.read.expect("чтение должно быть");
                assert_eq!(write.bytes, DISK_BENCH_BYTES);
                assert_eq!(read.bytes, DISK_BENCH_BYTES);
                assert!(write.score > 0.0);
                assert!(read.score > 0.0);
            }
            other => panic!("ожидался результат Hardware, получено {other:?}"),
        }
        let temp = crate::bench::disk::default_disk_bench_path();
        assert!(
            !temp.exists(),
            "временный файл {} должен быть удалён",
            temp.display()
        );
    }

    #[test]
    fn command_bench_worker_reports_load_start_failure() {
        let worker = spawn_command_bench(
            CommandBenchRequest {
                params: short_params(1),
                with_load: Some(LoadSpec {
                    cpu_percent: 0.0,
                    ram_bytes: 0,
                    http: Some(crate::load::http::HttpParams {
                        url: "http://192.168.1.10:8080/".to_string(),
                        rps: 10.0,
                        concurrency: 1,
                        timeout: Duration::from_secs(1),
                    }),
                }),
            },
            2,
        )
        .expect("поток бенчмарка должен запуститься");
        let ActiveBench { handle, rx, .. } = worker;

        let (stages, outcome, failure) = drain_until_done(&rx, Duration::from_secs(10));
        let _ = handle.join();

        assert!(stages.is_empty());
        assert!(outcome.is_none());
        assert!(
            failure
                .as_deref()
                .is_some_and(|message| message.contains("loopback")),
            "ожидалась ошибка loopback, получено {failure:?}"
        );
    }
}
