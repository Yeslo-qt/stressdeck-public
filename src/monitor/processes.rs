//! Sampling of process CPU and RAM usage via `sysinfo`.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use sysinfo::{
    MINIMUM_CPU_UPDATE_INTERVAL, Pid, ProcessStatus, ProcessesToUpdate, System, ThreadKind,
};

/// Identifies a process across refreshes: PID alone is not enough because
/// Windows reuses PIDs, so `start_time` is checked as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessKey {
    pub pid: u32,
    pub start_time: u64,
}

/// Snapshot of a single process.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessInfo {
    pub key: ProcessKey,
    pub parent: Option<u32>,
    pub name: String,
    /// CPU usage normalized to the whole system: 0..=100.
    pub cpu_percent: f32,
    pub memory_bytes: u64,
}

impl ProcessInfo {
    fn matches(&self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return true;
        }
        if self.name.to_lowercase().contains(&query) {
            return true;
        }
        self.key.pid.to_string().starts_with(&query)
    }
}

struct ProcessSample {
    info: ProcessInfo,
    status: ProcessStatus,
    thread_kind: Option<ThreadKind>,
}

/// On Linux `sysinfo` lists threads as separate processes with their own
/// PIDs, and keeps zombies until the parent reaps them. Neither is a live
/// process for the monitor: threads would inflate process counts and multiply
/// memory, while a zombie target must count as finished.
fn is_tracked_process(status: ProcessStatus, thread_kind: Option<ThreadKind>) -> bool {
    thread_kind.is_none() && !matches!(status, ProcessStatus::Zombie | ProcessStatus::Dead)
}

fn tracked_processes(
    samples: impl IntoIterator<Item = ProcessSample>,
) -> HashMap<u32, ProcessInfo> {
    let mut processes = HashMap::new();
    for sample in samples {
        if is_tracked_process(sample.status, sample.thread_kind) {
            processes.insert(sample.info.key.pid, sample.info);
        }
    }
    processes
}

/// CPU and RAM used by stressdeck itself, shown separately from the target.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OwnUsage {
    pub cpu_percent: f32,
    pub memory_bytes: u64,
}

/// Aggregated CPU and RAM of a process tree (the target and all descendants).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TreeSnapshot {
    pub process_count: usize,
    /// Sum of normalized process CPU usage, 0..=100 of the whole system.
    pub cpu_percent: f32,
    pub memory_bytes: u64,
}

pub struct ProcessMonitor {
    system: System,
    cpu_count: usize,
    own_pid: Pid,
    refresh_interval: Duration,
    last_refresh: Option<Instant>,
    processes: HashMap<u32, ProcessInfo>,
    own_usage: OwnUsage,
}

impl ProcessMonitor {
    pub fn new(refresh_interval: Duration) -> Self {
        let system = System::new_all();
        let cpu_count = system.cpus().len().max(1);
        let own_pid = Pid::from_u32(std::process::id());
        let refresh_interval = refresh_interval.max(MINIMUM_CPU_UPDATE_INTERVAL);
        let mut monitor = Self {
            system,
            cpu_count,
            own_pid,
            refresh_interval,
            last_refresh: Some(Instant::now()),
            processes: HashMap::new(),
            own_usage: OwnUsage::default(),
        };
        monitor.rebuild_snapshot();
        monitor
    }

    /// Refreshes the snapshot if at least `refresh_interval` has passed since
    /// the previous refresh. Returns `true` when a refresh happened.
    pub fn refresh_if_due(&mut self) -> bool {
        let now = Instant::now();
        if self
            .last_refresh
            .is_some_and(|last| now.duration_since(last) < self.refresh_interval)
        {
            return false;
        }
        self.last_refresh = Some(now);
        self.system.refresh_processes(ProcessesToUpdate::All, true);
        self.rebuild_snapshot();
        true
    }

    fn rebuild_snapshot(&mut self) {
        let cpu_count = self.cpu_count as f32;
        let samples = self
            .system
            .processes()
            .iter()
            .map(|(pid, process)| ProcessSample {
                info: ProcessInfo {
                    key: ProcessKey {
                        pid: pid.as_u32(),
                        start_time: process.start_time(),
                    },
                    parent: process.parent().map(Pid::as_u32),
                    name: process.name().to_string_lossy().into_owned(),
                    cpu_percent: (process.cpu_usage() / cpu_count).clamp(0.0, 100.0),
                    memory_bytes: process.memory(),
                },
                status: process.status(),
                thread_kind: process.thread_kind(),
            });
        let processes = tracked_processes(samples);

        self.own_usage = processes
            .get(&self.own_pid.as_u32())
            .map(|info| OwnUsage {
                cpu_percent: info.cpu_percent,
                memory_bytes: info.memory_bytes,
            })
            .unwrap_or_default();
        self.processes = processes;
    }

    /// Processes matching `query` (case-insensitive name substring or PID
    /// prefix), sorted by name and PID.
    pub fn filtered(&self, query: &str) -> Vec<&ProcessInfo> {
        let mut result: Vec<&ProcessInfo> = self
            .processes
            .values()
            .filter(|info| info.matches(query))
            .collect();
        result.sort_by_cached_key(|info| (info.name.to_lowercase(), info.key.pid));
        result
    }

    /// Resolves a selection only if the PID still belongs to the same process
    /// (same `start_time`).
    pub fn resolve(&self, key: &ProcessKey) -> Option<&ProcessInfo> {
        self.processes
            .get(&key.pid)
            .filter(|info| info.key.start_time == key.start_time)
    }

    /// `true` when the PID currently exists but belongs to another process.
    pub fn pid_is_reused(&self, key: &ProcessKey) -> bool {
        self.processes
            .get(&key.pid)
            .is_some_and(|info| info.key.start_time != key.start_time)
    }

    pub fn own_usage(&self) -> OwnUsage {
        self.own_usage
    }

    pub fn cpu_count(&self) -> usize {
        self.cpu_count
    }

    /// Aggregates CPU and RAM over the target process and all its descendants.
    /// Returns `None` when the target is gone or its PID was reused
    /// (`start_time` mismatch).
    pub fn tree_snapshot(&self, root: &ProcessKey) -> Option<TreeSnapshot> {
        let root_info = self.resolve(root)?;

        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for info in self.processes.values() {
            if let Some(parent) = info.parent {
                children.entry(parent).or_default().push(info.key.pid);
            }
        }

        let mut visited = HashSet::new();
        let mut stack = vec![root_info.key.pid];
        let mut process_count = 0_usize;
        let mut cpu_percent = 0.0_f32;
        let mut memory_bytes = 0_u64;

        while let Some(pid) = stack.pop() {
            if !visited.insert(pid) {
                continue;
            }
            let Some(info) = self.processes.get(&pid) else {
                continue;
            };
            process_count += 1;
            cpu_percent += info.cpu_percent;
            memory_bytes = memory_bytes.saturating_add(info.memory_bytes);
            if let Some(kids) = children.get(&pid) {
                stack.extend(kids.iter().copied());
            }
        }

        Some(TreeSnapshot {
            process_count,
            cpu_percent: cpu_percent.clamp(0.0, 100.0),
            memory_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(pid: u32, name: &str, start_time: u64) -> ProcessInfo {
        info_with(pid, None, name, start_time, 0.0, 0)
    }

    fn info_with(
        pid: u32,
        parent: Option<u32>,
        name: &str,
        start_time: u64,
        cpu_percent: f32,
        memory_bytes: u64,
    ) -> ProcessInfo {
        ProcessInfo {
            key: ProcessKey { pid, start_time },
            parent,
            name: name.to_string(),
            cpu_percent,
            memory_bytes,
        }
    }

    fn monitor_with(processes: HashMap<u32, ProcessInfo>) -> ProcessMonitor {
        ProcessMonitor {
            system: System::new(),
            cpu_count: 1,
            own_pid: Pid::from_u32(1),
            refresh_interval: MINIMUM_CPU_UPDATE_INTERVAL,
            last_refresh: None,
            processes,
            own_usage: OwnUsage::default(),
        }
    }

    #[test]
    fn empty_query_matches_everything() {
        let process = info(10, "chrome.exe", 1);
        assert!(process.matches(""));
        assert!(process.matches("   "));
    }

    #[test]
    fn name_match_is_case_insensitive() {
        let process = info(10, "Chrome.exe", 1);
        assert!(process.matches("chrome"));
        assert!(process.matches("CHROME.EXE"));
        assert!(!process.matches("firefox"));
    }

    #[test]
    fn cyrillic_name_matches_case_insensitively() {
        let process = info(10, "Блокнот.exe", 1);
        assert!(process.matches("БЛОКНОТ"));
        assert!(process.matches("блокнот"));
    }

    #[test]
    fn query_is_trimmed() {
        let process = info(10, "chrome.exe", 1);
        assert!(process.matches("  chrome  "));
    }

    #[test]
    fn pid_matches_by_prefix() {
        let process = info(1234, "svchost.exe", 1);
        assert!(process.matches("12"));
        assert!(process.matches("1234"));
        assert!(!process.matches("234"));
        assert!(!process.matches("999"));
    }

    #[test]
    fn filtered_sorts_by_name_then_pid() {
        let processes = HashMap::from([
            (20, info(20, "beta.exe", 1)),
            (11, info(11, "Alpha.exe", 1)),
            (12, info(12, "alpha.exe", 1)),
        ]);
        let mut result: Vec<&ProcessInfo> = processes.values().collect();
        result.sort_by_cached_key(|info| (info.name.to_lowercase(), info.key.pid));
        let pids: Vec<u32> = result.iter().map(|info| info.key.pid).collect();
        assert_eq!(pids, vec![11, 12, 20]);
    }

    #[test]
    fn same_pid_with_different_start_time_is_not_resolved() {
        let processes = HashMap::from([(42, info(42, "app.exe", 500))]);
        let monitor = monitor_with(processes);
        let stale = ProcessKey {
            pid: 42,
            start_time: 400,
        };
        let actual = ProcessKey {
            pid: 42,
            start_time: 500,
        };
        assert!(monitor.resolve(&stale).is_none());
        assert!(monitor.pid_is_reused(&stale));
        assert!(monitor.resolve(&actual).is_some());
        assert!(!monitor.pid_is_reused(&actual));
        assert!(monitor.tree_snapshot(&stale).is_none());
    }

    #[test]
    fn tree_snapshot_aggregates_target_and_descendants() {
        let processes = HashMap::from([
            (1, info_with(1, None, "root.exe", 10, 5.0, 100)),
            (2, info_with(2, Some(1), "child-a.exe", 11, 10.0, 200)),
            (3, info_with(3, Some(1), "child-b.exe", 12, 2.0, 300)),
            (4, info_with(4, Some(2), "grandchild.exe", 13, 3.0, 400)),
            (5, info_with(5, None, "other.exe", 14, 50.0, 500)),
        ]);
        let monitor = monitor_with(processes);

        let root = ProcessKey {
            pid: 1,
            start_time: 10,
        };
        let Some(tree) = monitor.tree_snapshot(&root) else {
            panic!("дерево цели должно найдено");
        };
        assert_eq!(tree.process_count, 4);
        assert!((tree.cpu_percent - 20.0).abs() < 1e-4);
        assert_eq!(tree.memory_bytes, 1000);

        let leaf = ProcessKey {
            pid: 4,
            start_time: 13,
        };
        assert_eq!(
            monitor.tree_snapshot(&leaf),
            Some(TreeSnapshot {
                process_count: 1,
                cpu_percent: 3.0,
                memory_bytes: 400,
            })
        );
        assert!(
            monitor
                .tree_snapshot(&ProcessKey {
                    pid: 999,
                    start_time: 1,
                })
                .is_none()
        );
    }

    #[test]
    fn threads_are_not_counted_and_do_not_multiply_memory() {
        let mut samples = vec![ProcessSample {
            info: info_with(1, None, "target", 10, 25.0, 10_000),
            status: ProcessStatus::Run,
            thread_kind: None,
        }];
        for index in 0..8_u32 {
            samples.push(ProcessSample {
                info: info_with(
                    100 + index,
                    Some(1),
                    "target",
                    20 + u64::from(index),
                    250.0,
                    10_000,
                ),
                status: ProcessStatus::Run,
                thread_kind: Some(ThreadKind::Userland),
            });
        }
        let monitor = monitor_with(tracked_processes(samples));
        let root = ProcessKey {
            pid: 1,
            start_time: 10,
        };

        let Some(tree) = monitor.tree_snapshot(&root) else {
            panic!("дерево цели должно найтись");
        };
        assert_eq!(tree.process_count, 1);
        assert_eq!(tree.memory_bytes, 10_000);
        assert!((tree.cpu_percent - 25.0).abs() < 1e-4);
        assert_eq!(monitor.filtered("").len(), 1);
    }

    #[test]
    fn zombie_and_dead_processes_are_not_tracked() {
        for status in [ProcessStatus::Zombie, ProcessStatus::Dead] {
            let samples = vec![
                ProcessSample {
                    info: info_with(1, None, "target", 10, 5.0, 100),
                    status,
                    thread_kind: None,
                },
                ProcessSample {
                    info: info_with(2, None, "live", 11, 5.0, 200),
                    status: ProcessStatus::Sleep,
                    thread_kind: None,
                },
            ];
            let monitor = monitor_with(tracked_processes(samples));
            assert!(
                monitor
                    .tree_snapshot(&ProcessKey {
                        pid: 1,
                        start_time: 10,
                    })
                    .is_none()
            );
            assert!(
                monitor
                    .tree_snapshot(&ProcessKey {
                        pid: 2,
                        start_time: 11,
                    })
                    .is_some()
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_threads_are_not_listed_as_processes() {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(9));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
            }));
        }

        let monitor = ProcessMonitor::new(Duration::from_millis(200));
        let own_pid = std::process::id();
        let own_entries = monitor
            .filtered("")
            .into_iter()
            .filter(|info| info.key.pid == own_pid)
            .count();

        barrier.wait();
        for handle in handles {
            let _ = handle.join();
        }
        assert_eq!(
            own_entries, 1,
            "потоки не должны попадать в список процессов"
        );
    }
}
