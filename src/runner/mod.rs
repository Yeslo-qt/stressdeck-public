//! Background test runner: owns load generators, the time limit, the target
//! sampler and the benchmarks. The UI talks to it only through channels.

pub mod bench;
pub mod stress;

use std::io;
use std::sync::mpsc::{Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::bench::command::{CommandBenchParams, CommandBenchResult};
use crate::bench::cpu::CpuBenchResult;
use crate::bench::disk::DiskBenchResult;
use crate::config::Config;
use crate::load::LoadStats;
use crate::load::http::HttpParams;
use crate::monitor::{ProcessKey, TreeSnapshot};
use crate::report::ReportStatus;

#[derive(Debug, Clone, PartialEq)]
pub struct StressRequest {
    pub target: ProcessKey,
    pub target_name: String,
    /// Percent of logical cores to load (0 disables CPU load).
    pub cpu_percent: f32,
    /// RAM to allocate in bytes (0 disables RAM load).
    pub ram_bytes: u64,
    /// HTTP load parameters (mode 2); `None` disables the HTTP load.
    pub http: Option<HttpParams>,
    /// Common time limit of the run.
    pub duration: Duration,
}

/// Load configuration without a target process: used by the command bench to
/// run the same loads as a stress test alongside the measured command.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadSpec {
    /// Percent of logical cores to load (0 disables CPU load).
    pub cpu_percent: f32,
    /// RAM to allocate in bytes (0 disables RAM load).
    pub ram_bytes: u64,
    /// HTTP load parameters; `None` disables the HTTP load.
    pub http: Option<HttpParams>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RunnerCommand {
    Start(StressRequest),
    StartCommandBench(CommandBenchRequest),
    StartHardwareBench,
    Stop,
    Shutdown,
}

/// Request for the command bench (mode 3).
#[derive(Debug, Clone, PartialEq)]
pub struct CommandBenchRequest {
    pub params: CommandBenchParams,
    /// Loads to run alongside the command bench; `None` for a clean bench.
    pub with_load: Option<LoadSpec>,
}

/// Which benchmark is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchKind {
    Command,
    Hardware,
}

impl BenchKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Command => "Command bench",
            Self::Hardware => "Hardware bench",
        }
    }
}

/// Current stage of a running benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchStage {
    /// `completed` runs finished out of `total`.
    CommandRun {
        completed: usize,
        total: usize,
    },
    CpuSingle,
    CpuMulti,
    DiskWrite,
    DiskRead,
}

impl BenchStage {
    pub fn label(self) -> String {
        match self {
            Self::CommandRun { completed, total } => format!("прогон {completed} из {total}"),
            Self::CpuSingle => "CPU single-thread".to_string(),
            Self::CpuMulti => "CPU multi-thread".to_string(),
            Self::DiskWrite => "запись диска".to_string(),
            Self::DiskRead => "чтение диска".to_string(),
        }
    }
}

/// Live progress of a running benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BenchProgress {
    pub kind: BenchKind,
    pub stage: BenchStage,
}

/// Result of the hardware benchmark (mode 4).
#[derive(Debug, Clone, PartialEq)]
pub struct HardwareBenchResult {
    pub cpu_single: Option<CpuBenchResult>,
    pub cpu_multi: Option<CpuBenchResult>,
    pub disk: Option<DiskBenchResult>,
    /// `true` when the bench was interrupted by the user.
    pub stopped: bool,
}

/// Final result of a benchmark.
#[derive(Debug, Clone, PartialEq)]
pub enum BenchOutcome {
    Command(CommandBenchResult),
    Hardware(HardwareBenchResult),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishReason {
    TimeElapsed,
    TargetLost,
    UserStopped,
}

impl FinishReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::TimeElapsed => "время вышло",
            Self::TargetLost => "цель завершилась",
            Self::UserStopped => "остановлено пользователем",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetLoss {
    pub elapsed: Duration,
    pub pid_reused: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProgressUpdate {
    pub elapsed: Duration,
    pub remaining: Duration,
    pub loads: Vec<LoadStats>,
    pub target: Option<TreeSnapshot>,
    pub target_lost: Option<TargetLoss>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    pub reason: FinishReason,
    pub elapsed: Duration,
    pub duration: Duration,
    pub target_pid: u32,
    pub target_name: String,
    pub target_loss: Option<TargetLoss>,
    pub samples: usize,
    /// Where the JSON report was written, or why it was not.
    pub report: ReportStatus,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RunnerEvent {
    Started {
        target_pid: u32,
        target_name: String,
        duration: Duration,
    },
    Progress(ProgressUpdate),
    Finished(RunSummary),
    StartFailed(String),
    BenchStarted(BenchKind),
    BenchProgress(BenchProgress),
    BenchFinished {
        outcome: BenchOutcome,
        report: ReportStatus,
    },
    BenchStartFailed(String),
}

/// Spawns the runner thread. It exits on [`RunnerCommand::Shutdown`] or when
/// the command channel is closed, stopping any active load first.
pub fn spawn(
    config: Config,
    cpu_count: usize,
    commands: Receiver<RunnerCommand>,
    events: Sender<RunnerEvent>,
) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("stressdeck-runner".to_string())
        .spawn(move || stress::run_loop(config, cpu_count, &commands, &events))
}
