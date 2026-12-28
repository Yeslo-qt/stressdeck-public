//! TUI state, key handling and runner event application.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::ListState;
use stressdeck::controller::{BenchField, Controller, ParamField};
use stressdeck::load::LoadStats;
use stressdeck::monitor::{ProcessInfo, ProcessKey, TreeSnapshot};
use stressdeck::report::ReportStatus;
use stressdeck::runner::{
    BenchKind, BenchOutcome, BenchStage, CommandBenchRequest, FinishReason, ProgressUpdate,
    RunSummary, RunnerEvent, StressRequest, TargetLoss,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    Search,
    Params,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Monitor,
    Bench,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UiAction {
    Start(StressRequest),
    StartCommandBench(CommandBenchRequest),
    StartHardwareBench,
    Stop,
    Shutdown,
}

/// Live state of a running benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BenchView {
    pub kind: BenchKind,
    pub stage: BenchStage,
}

/// Last finished benchmark result shown on the bench screen.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchOutcomeView {
    pub kind: BenchKind,
    pub outcome: BenchOutcome,
    /// Where the JSON report was written, or why it was not.
    pub report: Option<ReportStatus>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunState {
    pub target_pid: u32,
    pub target_name: String,
    pub duration: Duration,
    pub elapsed: Duration,
    pub remaining: Duration,
    pub loads: Vec<LoadStats>,
    pub target: Option<TreeSnapshot>,
    pub target_lost: Option<TargetLoss>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunOutcome {
    pub text: String,
    pub is_error: bool,
    /// Where the JSON report was written, or why it was not.
    pub report: Option<ReportStatus>,
}

pub struct App {
    pub controller: Controller,
    pub query: String,
    pub input_mode: InputMode,
    pub screen: Screen,
    pub list_state: ListState,
    pub selected: Option<ProcessKey>,
    pub selected_name: Option<String>,
    pub should_quit: bool,
    pub param_field: ParamField,
    pub bench_field: BenchField,
    pub status: Option<String>,
    pub run: Option<RunState>,
    pub outcome: Option<RunOutcome>,
    pub bench: Option<BenchView>,
    pub bench_outcome: Option<BenchOutcomeView>,
}

impl App {
    pub fn new(cpu_count: usize) -> Self {
        let mut list_state = ListState::default();
        list_state.select(Some(0));
        Self {
            controller: Controller::new(cpu_count),
            query: String::new(),
            input_mode: InputMode::Normal,
            screen: Screen::Monitor,
            list_state,
            selected: None,
            selected_name: None,
            should_quit: false,
            param_field: ParamField::CpuPercent,
            bench_field: BenchField::Command,
            status: None,
            run: None,
            outcome: None,
            bench: None,
            bench_outcome: None,
        }
    }

    /// Handles a single key press. `visible` is the list currently shown.
    pub fn on_key(&mut self, key: KeyEvent, visible: &[&ProcessInfo]) -> Option<UiAction> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return Some(UiAction::Shutdown);
        }
        match self.input_mode {
            InputMode::Search => self.on_search_key(key, visible),
            InputMode::Normal | InputMode::Params => match self.screen {
                Screen::Monitor => match self.input_mode {
                    InputMode::Normal => self.on_normal_key(key, visible),
                    InputMode::Search => self.on_search_key(key, visible),
                    InputMode::Params => self.on_params_key(key),
                },
                Screen::Bench => match self.input_mode {
                    InputMode::Normal => self.on_bench_normal_key(key),
                    InputMode::Search => self.on_search_key(key, visible),
                    InputMode::Params => self.on_bench_params_key(key),
                },
            },
        }
    }

    fn on_normal_key(&mut self, key: KeyEvent, visible: &[&ProcessInfo]) -> Option<UiAction> {
        match key.code {
            KeyCode::Char('q') => {
                self.should_quit = true;
                Some(UiAction::Shutdown)
            }
            KeyCode::Char('b') => {
                self.screen = Screen::Bench;
                self.status = None;
                None
            }
            KeyCode::Char('/') => {
                self.input_mode = InputMode::Search;
                self.status = None;
                None
            }
            KeyCode::Char('p') | KeyCode::Tab => {
                if self.run.is_some() {
                    self.set_status(
                        "Идёт тест: дождитесь окончания или нажмите Esc для остановки.",
                    );
                } else {
                    self.input_mode = InputMode::Params;
                    self.status = None;
                }
                None
            }
            KeyCode::Char('s') => {
                if self.run.is_some() {
                    self.set_status("Тест уже идёт: Esc — остановить.");
                    None
                } else if self.bench.is_some() {
                    self.set_status("Идёт бенчмарк: Esc — остановить, b — экран бенчмарков.");
                    None
                } else {
                    self.build_request()
                }
            }
            KeyCode::Up => {
                self.move_selection(-1, visible.len());
                None
            }
            KeyCode::Down => {
                self.move_selection(1, visible.len());
                None
            }
            KeyCode::Enter => {
                self.select_highlighted(visible);
                None
            }
            KeyCode::Esc => {
                if self.run.is_some() {
                    self.set_status("Остановка теста...");
                    Some(UiAction::Stop)
                } else if self.bench.is_some() {
                    self.set_status("Остановка бенчмарка...");
                    Some(UiAction::Stop)
                } else {
                    if self.query.is_empty() {
                        self.selected = None;
                        self.selected_name = None;
                    } else {
                        self.query.clear();
                        self.highlight_first();
                    }
                    None
                }
            }
            _ => None,
        }
    }

    fn on_bench_normal_key(&mut self, key: KeyEvent) -> Option<UiAction> {
        match key.code {
            KeyCode::Char('q') => {
                self.should_quit = true;
                Some(UiAction::Shutdown)
            }
            KeyCode::Char('b') => {
                self.screen = Screen::Monitor;
                self.status = None;
                None
            }
            KeyCode::Char('p') | KeyCode::Tab => {
                if self.bench.is_some() {
                    self.set_status("Бенчмарк идёт: Esc — остановить.");
                } else {
                    self.input_mode = InputMode::Params;
                    self.status = None;
                }
                None
            }
            KeyCode::Char('s') => self.start_command_bench(),
            KeyCode::Char('h') => self.start_hardware_bench(),
            KeyCode::Char('w') => {
                self.controller.bench.toggle_with_load();
                None
            }
            KeyCode::Esc => {
                if self.bench.is_some() {
                    self.set_status("Остановка бенчмарка...");
                    Some(UiAction::Stop)
                } else {
                    self.screen = Screen::Monitor;
                    None
                }
            }
            _ => None,
        }
    }

    fn on_bench_params_key(&mut self, key: KeyEvent) -> Option<UiAction> {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Tab | KeyCode::Down => {
                self.bench_field = self.bench_field.next();
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.bench_field = self.bench_field.previous();
            }
            KeyCode::Backspace => {
                self.controller.bench.field_mut(self.bench_field).pop();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.controller.bench.field_mut(self.bench_field).clear();
            }
            KeyCode::Char(character)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && self.bench_field.accepts_char(character) =>
            {
                let max_len = self.bench_field.max_len();
                let field = self.controller.bench.field_mut(self.bench_field);
                if field.len() < max_len {
                    field.push(character);
                }
            }
            _ => {}
        }
        None
    }

    fn start_command_bench(&mut self) -> Option<UiAction> {
        if self.bench.is_some() {
            self.set_status("Бенчмарк уже идёт: Esc — остановить.");
            return None;
        }
        if self.run.is_some() {
            self.set_status("Идёт тест нагрузок: остановите его (Esc) перед бенчмарком.");
            return None;
        }
        let request = match self.controller.command_bench_request() {
            Ok(request) => request,
            Err(message) => {
                self.set_status(message);
                return None;
            }
        };
        self.status = Some("Запуск бенчмарка команды...".to_string());
        self.bench_outcome = None;
        Some(UiAction::StartCommandBench(request))
    }

    fn start_hardware_bench(&mut self) -> Option<UiAction> {
        if self.bench.is_some() {
            self.set_status("Бенчмарк уже идёт: Esc — остановить.");
            return None;
        }
        if self.run.is_some() {
            self.set_status("Идёт тест нагрузок: остановите его (Esc) перед бенчмарком.");
            return None;
        }
        self.status = Some("Запуск hardware bench...".to_string());
        self.bench_outcome = None;
        Some(UiAction::StartHardwareBench)
    }

    fn on_search_key(&mut self, key: KeyEvent, visible: &[&ProcessInfo]) -> Option<UiAction> {
        match key.code {
            KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
                if self.run.is_some() {
                    self.set_status("Остановка теста...");
                    Some(UiAction::Stop)
                } else {
                    None
                }
            }
            KeyCode::Enter => {
                self.select_highlighted(visible);
                self.input_mode = InputMode::Normal;
                None
            }
            KeyCode::Up => {
                self.move_selection(-1, visible.len());
                None
            }
            KeyCode::Down => {
                self.move_selection(1, visible.len());
                None
            }
            KeyCode::Backspace => {
                if self.query.pop().is_some() {
                    self.highlight_first();
                }
                None
            }
            KeyCode::Char(character)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.query.push(character);
                self.highlight_first();
                None
            }
            _ => None,
        }
    }

    fn on_params_key(&mut self, key: KeyEvent) -> Option<UiAction> {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Tab | KeyCode::Down => {
                self.param_field = self.param_field.next();
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.param_field = self.param_field.previous();
            }
            KeyCode::Backspace => {
                self.controller.stress.field_mut(self.param_field).pop();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.controller.stress.field_mut(self.param_field).clear();
            }
            KeyCode::Char(character)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && self.param_field.accepts_char(character) =>
            {
                let max_len = self.param_field.max_len();
                let field = self.controller.stress.field_mut(self.param_field);
                if field.len() < max_len {
                    field.push(character);
                }
            }
            _ => {}
        }
        None
    }

    fn build_request(&mut self) -> Option<UiAction> {
        let Some(target) = self.selected else {
            self.set_status("Сначала выберите процесс в списке (Enter).");
            return None;
        };
        let Some(target_name) = self.selected_name.clone() else {
            self.set_status("Не удалось определить имя выбранного процесса.");
            return None;
        };
        let request = match self.controller.stress_request(target, target_name) {
            Ok(request) => request,
            Err(message) => {
                self.set_status(message);
                return None;
            }
        };
        self.status = Some("Запуск нагрузки...".to_string());
        self.outcome = None;
        Some(UiAction::Start(request))
    }

    fn set_status(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
    }

    /// Applies an event from the runner thread.
    pub fn apply_event(&mut self, event: RunnerEvent) {
        match event {
            RunnerEvent::Started {
                target_pid,
                target_name,
                duration,
            } => {
                self.run = Some(RunState {
                    target_pid,
                    target_name,
                    duration,
                    elapsed: Duration::ZERO,
                    remaining: duration,
                    loads: Vec::new(),
                    target: None,
                    target_lost: None,
                });
                self.outcome = None;
                self.status = None;
            }
            RunnerEvent::Progress(update) => {
                self.apply_progress(update);
            }
            RunnerEvent::Finished(summary) => {
                self.run = None;
                self.status = None;
                self.outcome = Some(run_outcome(&summary));
            }
            RunnerEvent::StartFailed(message) => {
                self.run = None;
                self.status = None;
                self.outcome = Some(RunOutcome {
                    text: format!("Не удалось запустить тест: {message}"),
                    is_error: true,
                    report: None,
                });
            }
            RunnerEvent::BenchStarted(kind) => {
                self.bench = Some(BenchView {
                    kind,
                    stage: BenchStage::CommandRun {
                        completed: 0,
                        total: 0,
                    },
                });
                self.bench_outcome = None;
                self.status = None;
            }
            RunnerEvent::BenchProgress(progress) => {
                self.bench = Some(BenchView {
                    kind: progress.kind,
                    stage: progress.stage,
                });
            }
            RunnerEvent::BenchFinished { outcome, report } => {
                let kind = match &outcome {
                    BenchOutcome::Command(_) => BenchKind::Command,
                    BenchOutcome::Hardware(_) => BenchKind::Hardware,
                };
                self.bench = None;
                self.status = None;
                self.bench_outcome = Some(BenchOutcomeView {
                    kind,
                    outcome,
                    report: Some(report),
                });
            }
            RunnerEvent::BenchStartFailed(message) => {
                self.bench = None;
                self.status = Some(format!("Не удалось запустить бенчмарк: {message}"));
            }
        }
    }

    fn apply_progress(&mut self, update: ProgressUpdate) {
        if let Some(run) = self.run.as_mut() {
            run.elapsed = update.elapsed;
            run.remaining = update.remaining;
            run.loads = update.loads;
            run.target = update.target;
            run.target_lost = update.target_lost;
        }
    }

    /// Called by the main loop if the runner thread is unexpectedly gone.
    pub fn mark_runner_lost(&mut self, message: impl Into<String>) {
        self.run = None;
        self.status = None;
        self.should_quit = true;
        self.outcome = Some(RunOutcome {
            text: message.into(),
            is_error: true,
            report: None,
        });
    }

    /// Keeps the highlighted row inside the current (possibly shrunken) list.
    pub fn sync_selection(&mut self, len: usize) {
        if len == 0 {
            self.list_state.select(None);
            return;
        }
        let current = self.list_state.selected().unwrap_or(0).min(len - 1);
        self.list_state.select(Some(current));
    }

    fn highlight_first(&mut self) {
        self.list_state.select(Some(0));
    }

    fn move_selection(&mut self, delta: isize, len: usize) {
        if len == 0 {
            return;
        }
        let current = self.list_state.selected().unwrap_or(0) as isize;
        let last = len as isize - 1;
        let next = (current + delta).clamp(0, last) as usize;
        self.list_state.select(Some(next));
    }

    fn select_highlighted(&mut self, visible: &[&ProcessInfo]) {
        if let Some(index) = self.list_state.selected()
            && let Some(info) = visible.get(index)
        {
            self.selected = Some(info.key);
            self.selected_name = Some(info.name.clone());
            self.status = None;
        }
    }
}

fn run_outcome(summary: &RunSummary) -> RunOutcome {
    let text = match summary.target_loss {
        Some(loss) => format!(
            "Тест «{}» (PID {}) прерван: цель исчезла через {:.1} с{}; выборок дерева: {}",
            summary.target_name,
            summary.target_pid,
            loss.elapsed.as_secs_f32(),
            if loss.pid_reused {
                " (PID переиспользован)"
            } else {
                ""
            },
            summary.samples
        ),
        None => format!(
            "Тест «{}» (PID {}) завершён: {}; прошло {:.1} из {:.1} с; выборок дерева: {}",
            summary.target_name,
            summary.target_pid,
            summary.reason.label(),
            summary.elapsed.as_secs_f32(),
            summary.duration.as_secs_f32(),
            summary.samples
        ),
    };
    RunOutcome {
        text,
        is_error: summary.reason == FinishReason::TargetLost,
        report: Some(summary.report.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stressdeck::load::http::HttpParams;
    use stressdeck::runner::LoadSpec;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn press_ctrl(character: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL)
    }

    fn process(pid: u32) -> ProcessInfo {
        ProcessInfo {
            key: ProcessKey { pid, start_time: 1 },
            parent: None,
            name: format!("proc{pid}"),
            cpu_percent: 0.0,
            memory_bytes: 0,
        }
    }

    #[test]
    fn q_quits_from_normal_mode() {
        let mut app = App::new(8);
        let action = app.on_key(press(KeyCode::Char('q')), &[]);
        assert!(matches!(action, Some(UiAction::Shutdown)));
        assert!(app.should_quit);
    }

    #[test]
    fn ctrl_c_quits_in_any_mode() {
        let mut app = App::new(8);
        app.on_key(press(KeyCode::Char('/')), &[]);
        assert_eq!(app.input_mode, InputMode::Search);
        let action = app.on_key(press_ctrl('c'), &[]);
        assert!(matches!(action, Some(UiAction::Shutdown)));
        assert!(app.should_quit);
    }

    #[test]
    fn slash_enters_search_and_q_types_text() {
        let mut app = App::new(8);
        app.on_key(press(KeyCode::Char('/')), &[]);
        app.on_key(press(KeyCode::Char('q')), &[]);
        assert_eq!(app.input_mode, InputMode::Search);
        assert_eq!(app.query, "q");
        assert!(!app.should_quit);
    }

    #[test]
    fn enter_in_search_selects_highlighted_and_returns_to_normal() {
        let mut app = App::new(8);
        let items = [process(1), process(2)];
        let visible: Vec<&ProcessInfo> = items.iter().collect();
        app.on_key(press(KeyCode::Char('/')), &visible);
        app.on_key(press(KeyCode::Down), &visible);
        app.on_key(press(KeyCode::Enter), &visible);
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(
            app.selected,
            Some(ProcessKey {
                pid: 2,
                start_time: 1
            })
        );
        assert_eq!(app.selected_name.as_deref(), Some("proc2"));
    }

    #[test]
    fn navigation_is_clamped_to_list_bounds() {
        let mut app = App::new(8);
        let items = [process(1), process(2)];
        let visible: Vec<&ProcessInfo> = items.iter().collect();
        app.on_key(press(KeyCode::Up), &visible);
        assert_eq!(app.list_state.selected(), Some(0));
        for _ in 0..10 {
            app.on_key(press(KeyCode::Down), &visible);
        }
        assert_eq!(app.list_state.selected(), Some(1));
    }

    #[test]
    fn esc_clears_query_then_deselects() {
        let mut app = App::new(8);
        let items = [process(1)];
        let visible: Vec<&ProcessInfo> = items.iter().collect();
        app.on_key(press(KeyCode::Enter), &visible);
        assert!(app.selected.is_some());
        app.on_key(press(KeyCode::Char('/')), &visible);
        app.on_key(press(KeyCode::Char('p')), &visible);
        app.on_key(press(KeyCode::Esc), &visible);
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(app.query, "p");
        app.on_key(press(KeyCode::Esc), &visible);
        assert!(app.query.is_empty());
        assert!(app.selected.is_some());
        app.on_key(press(KeyCode::Esc), &visible);
        assert!(app.selected.is_none());
        assert!(app.selected_name.is_none());
    }

    #[test]
    fn sync_selection_handles_empty_and_shrunken_lists() {
        let mut app = App::new(8);
        app.sync_selection(0);
        assert_eq!(app.list_state.selected(), None);
        app.list_state.select(Some(5));
        app.sync_selection(2);
        assert_eq!(app.list_state.selected(), Some(1));
    }

    #[test]
    fn params_mode_edits_fields_and_cycles_through_all_fields() {
        let mut app = App::new(8);
        app.on_key(press(KeyCode::Char('p')), &[]);
        assert_eq!(app.input_mode, InputMode::Params);
        assert_eq!(app.param_field, ParamField::CpuPercent);

        app.on_key(press_ctrl('u'), &[]);
        assert!(app.controller.stress.cpu_field.is_empty());
        app.on_key(press(KeyCode::Char('5')), &[]);
        app.on_key(press(KeyCode::Char('0')), &[]);
        app.on_key(press(KeyCode::Char('x')), &[]);
        assert_eq!(app.controller.stress.cpu_field, "50");

        app.on_key(press(KeyCode::Tab), &[]);
        assert_eq!(app.param_field, ParamField::RamGb);

        app.on_key(press(KeyCode::Tab), &[]);
        assert_eq!(app.param_field, ParamField::Url);
        app.on_key(press(KeyCode::Char('h')), &[]);
        app.on_key(press(KeyCode::Char('t')), &[]);
        app.on_key(press(KeyCode::Char('t')), &[]);
        app.on_key(press(KeyCode::Char('p')), &[]);
        app.on_key(press(KeyCode::Char(':')), &[]);
        app.on_key(press(KeyCode::Char('/')), &[]);
        app.on_key(press(KeyCode::Char('/')), &[]);
        app.on_key(press(KeyCode::Char('1')), &[]);
        app.on_key(press(KeyCode::Char(' ')), &[]);
        assert_eq!(app.controller.stress.url_field, "http://1");
        assert_eq!(app.param_field, ParamField::Url);

        app.on_key(press(KeyCode::Tab), &[]);
        assert_eq!(app.param_field, ParamField::Rps);
        app.on_key(press(KeyCode::Tab), &[]);
        assert_eq!(app.param_field, ParamField::Concurrency);
        app.on_key(press(KeyCode::Tab), &[]);
        assert_eq!(app.param_field, ParamField::TimeoutSecs);
        app.on_key(press(KeyCode::Tab), &[]);
        assert_eq!(app.param_field, ParamField::DurationSecs);

        app.on_key(press(KeyCode::Backspace), &[]);
        assert_eq!(app.controller.stress.duration_field, "1");
        app.on_key(press(KeyCode::BackTab), &[]);
        assert_eq!(app.param_field, ParamField::TimeoutSecs);
        app.on_key(press(KeyCode::BackTab), &[]);
        assert_eq!(app.param_field, ParamField::Concurrency);

        app.on_key(press(KeyCode::Esc), &[]);
        assert_eq!(app.input_mode, InputMode::Normal);
    }

    #[test]
    fn s_builds_start_request_from_selected_process_and_form() {
        let mut app = App::new(8);
        let items = [process(1), process(2)];
        let visible: Vec<&ProcessInfo> = items.iter().collect();
        app.on_key(press(KeyCode::Down), &visible);
        app.on_key(press(KeyCode::Enter), &visible);

        let action = app.on_key(press(KeyCode::Char('s')), &visible);
        match action {
            Some(UiAction::Start(request)) => {
                assert_eq!(
                    request.target,
                    ProcessKey {
                        pid: 2,
                        start_time: 1
                    }
                );
                assert_eq!(request.target_name, "proc2");
                assert_eq!(request.cpu_percent, 87.5);
                assert_eq!(request.ram_bytes, 256 * 1024 * 1024);
                assert_eq!(request.http, None);
                assert_eq!(request.duration, Duration::from_secs(10));
            }
            other => panic!("ожидался Start, получено {other:?}"),
        }
    }

    #[test]
    fn s_builds_http_request_without_cpu_and_ram_loads() {
        let mut app = App::new(8);
        let items = [process(1)];
        let visible: Vec<&ProcessInfo> = items.iter().collect();
        app.on_key(press(KeyCode::Enter), &visible);
        app.controller.stress.cpu_field = "0".to_string();
        app.controller.stress.ram_field = "0".to_string();
        app.controller.stress.url_field = "http://127.0.0.1:8080/".to_string();
        app.controller.stress.rps_field = "50".to_string();
        app.controller.stress.concurrency_field = "2".to_string();
        app.controller.stress.timeout_field = "1".to_string();

        let action = app.on_key(press(KeyCode::Char('s')), &visible);
        match action {
            Some(UiAction::Start(request)) => {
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
                assert_eq!(request.duration, Duration::from_secs(10));
            }
            other => panic!("ожидался Start, получено {other:?}"),
        }
    }

    #[test]
    fn s_rejects_non_loopback_url_before_start() {
        let mut app = App::new(8);
        let items = [process(1)];
        let visible: Vec<&ProcessInfo> = items.iter().collect();
        app.on_key(press(KeyCode::Enter), &visible);
        app.controller.stress.cpu_field = "0".to_string();
        app.controller.stress.ram_field = "0".to_string();
        app.controller.stress.url_field = "http://192.168.1.10:8080/".to_string();

        assert!(app.on_key(press(KeyCode::Char('s')), &visible).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("URL отклонён") && text.contains("loopback"))
        );
    }

    #[test]
    fn s_rejects_invalid_http_fields() {
        let mut app = App::new(8);
        let items = [process(1)];
        let visible: Vec<&ProcessInfo> = items.iter().collect();
        app.on_key(press(KeyCode::Enter), &visible);
        app.controller.stress.cpu_field = "0".to_string();
        app.controller.stress.ram_field = "0".to_string();
        app.controller.stress.url_field = "http://127.0.0.1:8080/".to_string();

        app.controller.stress.rps_field = "0".to_string();
        assert!(app.on_key(press(KeyCode::Char('s')), &visible).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("RPS"))
        );

        app.controller.stress.rps_field = "50".to_string();
        app.controller.stress.concurrency_field = "0".to_string();
        assert!(app.on_key(press(KeyCode::Char('s')), &visible).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("Потоки"))
        );

        app.controller.stress.concurrency_field = "2".to_string();
        app.controller.stress.timeout_field = "0".to_string();
        assert!(app.on_key(press(KeyCode::Char('s')), &visible).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("Таймаут"))
        );
    }

    #[test]
    fn start_is_rejected_without_target_or_load() {
        let mut app = App::new(8);
        let items = [process(1)];
        let visible: Vec<&ProcessInfo> = items.iter().collect();

        assert!(app.on_key(press(KeyCode::Char('s')), &visible).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("выберите процесс"))
        );

        app.on_key(press(KeyCode::Enter), &visible);
        app.controller.stress.cpu_field = "0".to_string();
        app.controller.stress.ram_field = "0".to_string();
        assert!(app.on_key(press(KeyCode::Char('s')), &visible).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("CPU > 0"))
        );

        app.controller.stress.cpu_field = "1".to_string();
        app.controller.stress.ram_field = "0.25".to_string();
        assert!(app.on_key(press(KeyCode::Char('s')), &visible).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("0 потоков"))
        );
    }

    #[test]
    fn esc_stops_running_test() {
        let mut app = App::new(8);
        app.apply_event(RunnerEvent::Started {
            target_pid: 42,
            target_name: "app.exe".to_string(),
            duration: Duration::from_secs(10),
        });
        assert!(app.run.is_some());

        let action = app.on_key(press(KeyCode::Esc), &[]);
        assert!(matches!(action, Some(UiAction::Stop)));
        assert!(app.run.is_some());
    }

    #[test]
    fn runner_events_update_progress_and_outcome() {
        let mut app = App::new(8);
        app.apply_event(RunnerEvent::Started {
            target_pid: 42,
            target_name: "app.exe".to_string(),
            duration: Duration::from_secs(10),
        });
        app.apply_event(RunnerEvent::Progress(ProgressUpdate {
            elapsed: Duration::from_secs(2),
            remaining: Duration::from_secs(8),
            loads: Vec::new(),
            target: Some(TreeSnapshot {
                process_count: 3,
                cpu_percent: 25.0,
                memory_bytes: 1024,
            }),
            target_lost: None,
        }));
        let run = app.run.as_ref();
        assert!(run.is_some());
        if let Some(run) = run {
            assert_eq!(run.elapsed, Duration::from_secs(2));
            assert_eq!(run.target.map(|tree| tree.process_count), Some(3));
        }

        app.apply_event(RunnerEvent::Finished(RunSummary {
            reason: FinishReason::TargetLost,
            elapsed: Duration::from_millis(3500),
            duration: Duration::from_secs(10),
            target_pid: 42,
            target_name: "app.exe".to_string(),
            target_loss: Some(TargetLoss {
                elapsed: Duration::from_millis(3500),
                pid_reused: false,
            }),
            samples: 7,
            report: stressdeck::report::ReportStatus::Written(std::path::PathBuf::from(
                "reports/stress-1.json",
            )),
        }));
        assert!(app.run.is_none());
        let outcome = app.outcome.as_ref();
        assert!(outcome.is_some_and(|outcome| outcome.is_error));
        assert!(outcome.is_some_and(|outcome| outcome.text.contains("исчезла через 3.5 с")));
        assert_eq!(
            outcome
                .and_then(|outcome| outcome.report.as_ref())
                .map(|report| report.label()),
            Some("Отчёт: reports/stress-1.json".to_string())
        );

        app.apply_event(RunnerEvent::StartFailed("нет памяти".to_string()));
        assert!(app.outcome.as_ref().is_some_and(|outcome| outcome.is_error));
        assert!(
            app.outcome
                .as_ref()
                .is_some_and(|outcome| outcome.text.contains("нет памяти"))
        );
    }

    fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            app.on_key(press(KeyCode::Char(character)), &[]);
        }
    }

    #[test]
    fn b_opens_bench_screen_and_p_edits_its_fields() {
        let mut app = App::new(8);
        app.on_key(press(KeyCode::Char('b')), &[]);
        assert_eq!(app.screen, Screen::Bench);

        app.on_key(press(KeyCode::Char('p')), &[]);
        assert_eq!(app.input_mode, InputMode::Params);
        assert_eq!(app.bench_field, BenchField::Command);
        type_text(&mut app, "ping -n 1 127.0.0.1");
        assert_eq!(app.controller.bench.command_field, "ping -n 1 127.0.0.1");

        app.on_key(press(KeyCode::Tab), &[]);
        assert_eq!(app.bench_field, BenchField::Runs);
        app.on_key(press_ctrl('u'), &[]);
        type_text(&mut app, "7x");
        assert_eq!(app.controller.bench.runs_field, "7");

        app.on_key(press(KeyCode::Tab), &[]);
        assert_eq!(app.bench_field, BenchField::TimeoutSecs);
        app.on_key(press(KeyCode::Backspace), &[]);
        type_text(&mut app, "3");
        assert_eq!(app.controller.bench.timeout_field, "13");

        app.on_key(press(KeyCode::Esc), &[]);
        assert_eq!(app.input_mode, InputMode::Normal);

        app.on_key(press(KeyCode::Char('b')), &[]);
        assert_eq!(app.screen, Screen::Monitor);
    }

    #[test]
    fn bench_s_starts_command_bench_with_optional_load() {
        let mut app = App::new(8);
        app.on_key(press(KeyCode::Char('b')), &[]);

        assert!(app.on_key(press(KeyCode::Char('s')), &[]).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("Команда"))
        );

        app.controller.bench.command_field = "ping -n 1 127.0.0.1".to_string();
        app.controller.bench.runs_field = "3".to_string();
        app.controller.bench.timeout_field = "5".to_string();
        let action = app.on_key(press(KeyCode::Char('s')), &[]);
        match action {
            Some(UiAction::StartCommandBench(request)) => {
                assert_eq!(request.params.program, "ping");
                assert_eq!(request.params.args, vec!["-n", "1", "127.0.0.1"]);
                assert_eq!(request.params.runs, 3);
                assert_eq!(request.params.timeout, Duration::from_secs(5));
                assert_eq!(request.with_load, None);
            }
            other => panic!("ожидался StartCommandBench, получено {other:?}"),
        }

        // With the load toggle on, the stress form loads are attached.
        app.on_key(press(KeyCode::Char('w')), &[]);
        assert!(app.controller.bench.with_load);
        app.controller.stress.cpu_field = "0".to_string();
        app.controller.stress.ram_field = "0.25".to_string();
        match app.on_key(press(KeyCode::Char('s')), &[]) {
            Some(UiAction::StartCommandBench(request)) => {
                assert_eq!(
                    request.with_load,
                    Some(LoadSpec {
                        cpu_percent: 0.0,
                        ram_bytes: 256 * 1024 * 1024,
                        http: None,
                    })
                );
            }
            other => panic!("ожидался StartCommandBench с нагрузкой, получено {other:?}"),
        }

        // Toggle off again rejects an empty load set only when it is on.
        app.controller.stress.cpu_field = "0".to_string();
        app.controller.stress.ram_field = "0".to_string();
        assert!(app.on_key(press(KeyCode::Char('s')), &[]).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("CPU > 0"))
        );
    }

    #[test]
    fn bench_rejects_invalid_runs_and_timeout() {
        let mut app = App::new(8);
        app.on_key(press(KeyCode::Char('b')), &[]);
        app.controller.bench.command_field = "echo hi".to_string();

        app.controller.bench.runs_field = "0".to_string();
        assert!(app.on_key(press(KeyCode::Char('s')), &[]).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("Прогоны"))
        );
        app.controller.bench.runs_field = "5".to_string();

        app.controller.bench.timeout_field = "0".to_string();
        assert!(app.on_key(press(KeyCode::Char('s')), &[]).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("Таймаут прогона"))
        );
        app.controller.bench.timeout_field = "10".to_string();

        assert!(matches!(
            app.on_key(press(KeyCode::Char('s')), &[]),
            Some(UiAction::StartCommandBench(_))
        ));
    }

    #[test]
    fn h_starts_hardware_bench() {
        let mut app = App::new(8);
        app.on_key(press(KeyCode::Char('b')), &[]);
        let action = app.on_key(press(KeyCode::Char('h')), &[]);
        assert!(matches!(action, Some(UiAction::StartHardwareBench)));
    }

    #[test]
    fn esc_stops_running_bench_on_both_screens() {
        let mut app = App::new(8);
        app.on_key(press(KeyCode::Char('b')), &[]);
        app.apply_event(RunnerEvent::BenchStarted(BenchKind::Hardware));
        assert!(app.bench.is_some());

        let action = app.on_key(press(KeyCode::Esc), &[]);
        assert!(matches!(action, Some(UiAction::Stop)));

        // On the monitor screen Esc also stops the benchmark.
        app.on_key(press(KeyCode::Char('b')), &[]);
        assert_eq!(app.screen, Screen::Monitor);
        let action = app.on_key(press(KeyCode::Esc), &[]);
        assert!(matches!(action, Some(UiAction::Stop)));
    }

    #[test]
    fn bench_cannot_start_while_a_stress_test_runs() {
        let mut app = App::new(8);
        app.apply_event(RunnerEvent::Started {
            target_pid: 42,
            target_name: "app.exe".to_string(),
            duration: Duration::from_secs(10),
        });
        app.on_key(press(KeyCode::Char('b')), &[]);
        app.controller.bench.command_field = "echo hi".to_string();
        assert!(app.on_key(press(KeyCode::Char('s')), &[]).is_none());
        assert!(app.on_key(press(KeyCode::Char('h')), &[]).is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("Идёт тест"))
        );
    }

    #[test]
    fn bench_events_update_progress_and_outcome() {
        let mut app = App::new(8);
        app.apply_event(RunnerEvent::BenchStarted(BenchKind::Command));
        assert_eq!(
            app.bench.as_ref().map(|bench| bench.kind),
            Some(BenchKind::Command)
        );
        app.apply_event(RunnerEvent::BenchProgress(
            stressdeck::runner::BenchProgress {
                kind: BenchKind::Command,
                stage: BenchStage::CommandRun {
                    completed: 2,
                    total: 5,
                },
            },
        ));
        assert_eq!(
            app.bench.as_ref().map(|bench| bench.stage),
            Some(BenchStage::CommandRun {
                completed: 2,
                total: 5
            })
        );

        app.apply_event(RunnerEvent::BenchFinished {
            outcome: BenchOutcome::Hardware(stressdeck::runner::HardwareBenchResult {
                cpu_single: None,
                cpu_multi: None,
                disk: None,
                stopped: true,
            }),
            report: stressdeck::report::ReportStatus::Written(std::path::PathBuf::from(
                "reports/hardware-bench-1.json",
            )),
        });
        assert!(app.bench.is_none());
        let outcome = app
            .bench_outcome
            .as_ref()
            .expect("результат бенчмарка должен сохраниться");
        assert_eq!(outcome.kind, BenchKind::Hardware);
        assert!(matches!(
            outcome.outcome,
            BenchOutcome::Hardware(ref result) if result.stopped
        ));
        assert_eq!(
            outcome.report.as_ref().map(|report| report.label()),
            Some("Отчёт: reports/hardware-bench-1.json".to_string())
        );

        app.apply_event(RunnerEvent::BenchStartFailed("нет места".to_string()));
        assert!(app.bench.is_none());
        assert!(
            app.status
                .as_deref()
                .is_some_and(|text| text.contains("нет места"))
        );
    }
}
