//! Rendering of the process monitor and mode 1 stress test TUI.

use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};

use crate::ui::app::{App, BenchOutcomeView, InputMode, Screen};
use stressdeck::bench::command::{CommandBenchResult, CommandOutcome};
use stressdeck::bench::cpu::CpuBenchResult;
use stressdeck::bench::disk::DiskPhaseResult;
use stressdeck::bench::{CPU_BENCH_ITERATIONS, DISK_BENCH_BYTES};
use stressdeck::config::{
    MAX_BENCH_TIMEOUT_SECS, MAX_CONCURRENCY, MAX_DURATION_SECS, MAX_RUNS, MAX_TIMEOUT_SECS,
    parse_concurrency, parse_cpu_percent, parse_ram_bytes, parse_rps, parse_timeout,
};
use stressdeck::controller::{BenchField, ParamField};
use stressdeck::load::cpu::workers_for_percent;
use stressdeck::load::{HttpStats, LoadStats};
use stressdeck::monitor::{OwnUsage, ProcessInfo, ProcessMonitor};
use stressdeck::report::ReportStatus;
use stressdeck::runner::BenchOutcome;

pub fn render(
    frame: &mut Frame,
    app: &mut App,
    visible: &[&ProcessInfo],
    monitor: &ProcessMonitor,
) {
    let area = frame.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(2)])
        .split(area);

    if app.screen == Screen::Bench {
        render_bench_screen(frame, app, rows[0]);
    } else {
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(rows[0]);

        render_process_list(frame, app, visible, columns[0]);
        render_right_pane(frame, app, monitor, columns[1]);
    }
    render_footer(frame, app, rows[1]);
}

fn render_process_list(frame: &mut Frame, app: &mut App, visible: &[&ProcessInfo], area: Rect) {
    let block = Block::default().borders(Borders::ALL).title(" Процессы ");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    render_search_line(frame, app, parts[0]);
    render_table_header(frame, parts[1]);

    if visible.is_empty() {
        let empty = Paragraph::new("Ничего не найдено")
            .style(Style::default().fg(Color::DarkGray))
            .wrap(Wrap { trim: true });
        frame.render_widget(empty, parts[2]);
        return;
    }

    let selected_key = app.selected;
    let items: Vec<ListItem> = visible
        .iter()
        .map(|info| {
            let marker = if selected_key == Some(info.key) {
                "*"
            } else {
                " "
            };
            let text = format!(
                "{marker} {:>7} {:>7} {:>10}  {}",
                info.key.pid,
                format_cpu(info.cpu_percent),
                format_memory(info.memory_bytes),
                info.name
            );
            ListItem::new(Line::from(text))
        })
        .collect();

    let list = List::new(items).highlight_symbol("> ").highlight_style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(list, parts[2], &mut app.list_state);
}

fn render_search_line(frame: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![
        Span::styled("Поиск: ", Style::default().fg(Color::Cyan)),
        Span::raw(app.query.as_str()),
    ];
    match app.input_mode {
        InputMode::Search => {
            spans.push(Span::styled("█", Style::default().fg(Color::Yellow)));
        }
        InputMode::Normal if app.query.is_empty() => {
            spans.push(Span::styled(
                "(/ — имя или PID)",
                Style::default().fg(Color::DarkGray),
            ));
        }
        InputMode::Normal | InputMode::Params => {}
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_table_header(frame: &mut Frame, area: Rect) {
    let header = format!("  {:>7} {:>7} {:>10}  {}", "PID", "CPU", "RAM", "Имя");
    let line = Line::from(Span::styled(
        header,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ));
    frame.render_widget(Paragraph::new(line), area);
}

fn render_right_pane(frame: &mut Frame, app: &App, monitor: &ProcessMonitor, area: Rect) {
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(14),
            Constraint::Min(5),
            Constraint::Length(4),
        ])
        .split(area);

    render_mode_panel(frame, app, parts[0]);
    render_selected_process(frame, app, monitor, parts[1]);
    render_own_usage(frame, monitor.own_usage(), parts[2]);
}

fn render_mode_panel(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Режим 1: Stress + App Watch ");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line<'static>> = Vec::new();

    if let Some(run) = &app.run {
        lines.push(Line::from(Span::styled(
            format!(
                "Идёт тест: {} / {} с (осталось {} с), цель {} (PID {})",
                format_secs(run.elapsed),
                format_secs(run.duration),
                format_secs(run.remaining),
                run.target_name,
                run.target_pid
            ),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
    } else if let Some(outcome) = &app.outcome {
        let color = if outcome.is_error {
            Color::Red
        } else {
            Color::Green
        };
        lines.push(Line::from(Span::styled(
            outcome.text.clone(),
            Style::default().fg(color),
        )));
        if let Some(report) = &outcome.report {
            lines.push(report_line(report));
        }
    } else {
        lines.push(Line::from(
            "Ожидание: выберите процесс, задайте параметры (p) и нажмите s.",
        ));
    }

    if let Some(bench) = &app.bench {
        lines.push(Line::from(Span::styled(
            format!(
                "Идёт {}: {} (b — экран бенчмарков, Esc — остановить)",
                bench.kind.label(),
                bench.stage.label()
            ),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
    }

    if let Some(status) = &app.status {
        lines.push(Line::from(Span::styled(
            status.clone(),
            Style::default().fg(Color::Yellow),
        )));
    }

    let editing = app.input_mode == InputMode::Params && app.run.is_none();
    if app.run.is_none() {
        lines.extend(param_lines(app, editing));
    }

    if let Some(run) = &app.run {
        lines.extend(load_summary_lines(&run.loads).into_iter().map(Line::from));

        if let Some(lost) = &run.target_lost {
            let reason = if lost.pid_reused {
                "PID переиспользован"
            } else {
                "процесс завершился"
            };
            lines.push(Line::from(Span::styled(
                format!(
                    "Цель потеряна через {} с ({reason})",
                    format_secs(lost.elapsed)
                ),
                Style::default().fg(Color::Red),
            )));
        }

        match run.target {
            Some(tree) => lines.push(Line::from(format!(
                "Дерево цели: процессов {}, CPU {}, RAM {}",
                tree.process_count,
                format_cpu(tree.cpu_percent),
                format_memory(tree.memory_bytes)
            ))),
            None => lines.push(Line::from(Span::styled(
                "Дерево цели: ожидание первой выборки...",
                Style::default().fg(Color::DarkGray),
            ))),
        }
    }

    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    frame.render_widget(paragraph, inner);
}

fn param_lines(app: &App, editing: bool) -> Vec<Line<'static>> {
    let form = &app.controller.stress;
    let cpu_field = form.field(ParamField::CpuPercent);
    let ram_field = form.field(ParamField::RamGb);
    let url_field = form.field(ParamField::Url);
    let rps_field = form.field(ParamField::Rps);
    let concurrency_field = form.field(ParamField::Concurrency);
    let timeout_field = form.field(ParamField::TimeoutSecs);
    let duration_field = form.field(ParamField::DurationSecs);

    let cpu_hint = match parse_cpu_percent(cpu_field) {
        Ok(percent) if percent > 0.0 => format!(
            "{} потоков (0 — выкл.)",
            workers_for_percent(app.controller.cpu_count(), percent)
        ),
        Ok(_) => "выкл.".to_string(),
        Err(_) => "—".to_string(),
    };
    let ram_hint = match parse_ram_bytes(ram_field) {
        Ok(0) => "выкл.".to_string(),
        Ok(bytes) => format_memory(bytes),
        Err(_) => "—".to_string(),
    };
    let url_hint = if url_field.trim().is_empty() {
        "выкл. (пусто)".to_string()
    } else {
        "только http:// loopback".to_string()
    };
    let rps_hint = match parse_rps(rps_field) {
        Ok(value) => format!("цель {value:.1} RPS"),
        Err(_) => "—".to_string(),
    };
    let concurrency_hint = match parse_concurrency(concurrency_field) {
        Ok(value) => format!("{value}, до {MAX_CONCURRENCY}"),
        Err(_) => "—".to_string(),
    };
    let timeout_hint = match parse_timeout(timeout_field) {
        Ok(timeout) => format!("{} с, до {MAX_TIMEOUT_SECS} с", timeout.as_secs()),
        Err(_) => "—".to_string(),
    };
    let duration_hint = format!("1..={MAX_DURATION_SECS} с");

    vec![
        param_line(
            "CPU, % ядер: ",
            cpu_field,
            editing && app.param_field == ParamField::CpuPercent,
            editing,
            &cpu_hint,
        ),
        param_line(
            "RAM, ГБ: ",
            ram_field,
            editing && app.param_field == ParamField::RamGb,
            editing,
            &ram_hint,
        ),
        param_line(
            "URL: ",
            url_field,
            editing && app.param_field == ParamField::Url,
            editing,
            &url_hint,
        ),
        param_line(
            "RPS: ",
            rps_field,
            editing && app.param_field == ParamField::Rps,
            editing,
            &rps_hint,
        ),
        param_line(
            "Потоки: ",
            concurrency_field,
            editing && app.param_field == ParamField::Concurrency,
            editing,
            &concurrency_hint,
        ),
        param_line(
            "Таймаут, с: ",
            timeout_field,
            editing && app.param_field == ParamField::TimeoutSecs,
            editing,
            &timeout_hint,
        ),
        param_line(
            "Время, с: ",
            duration_field,
            editing && app.param_field == ParamField::DurationSecs,
            editing,
            &duration_hint,
        ),
    ]
}

fn param_line(
    label: &'static str,
    value: &str,
    focused: bool,
    editable: bool,
    hint: &str,
) -> Line<'static> {
    let label_style = if editable {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let value_style = if focused {
        Style::default()
            .bg(Color::Yellow)
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD)
    } else if editable {
        Style::default().fg(Color::White)
    } else {
        Style::default().fg(Color::Gray)
    };
    let shown = if focused {
        format!("[{value}█]")
    } else {
        format!("[{value}]")
    };
    Line::from(vec![
        Span::styled(label, label_style),
        Span::styled(shown, value_style),
        Span::styled(format!("  {hint}"), Style::default().fg(Color::DarkGray)),
    ])
}

fn load_summary_lines(loads: &[LoadStats]) -> Vec<String> {
    if loads.is_empty() {
        return vec!["Нагрузка: нет данных.".to_string()];
    }
    let mut lines = Vec::new();
    for stats in loads {
        match stats {
            LoadStats::Cpu(cpu) => lines.push(format!(
                "CPU ({}): {} потоков, цель {:.1}%, итераций {}",
                if cpu.running {
                    "работает"
                } else {
                    "остановлена"
                },
                cpu.worker_threads,
                cpu.target_system_percent,
                cpu.iterations
            )),
            LoadStats::Memory(memory) => lines.push(format!(
                "RAM ({}): {} / {}, обращений: {}",
                if memory.running {
                    "работает"
                } else {
                    "остановлена"
                },
                format_memory(memory.allocated_bytes),
                format_memory(memory.target_bytes),
                memory.touches
            )),
            LoadStats::Http(http) => lines.extend(http_summary_lines(http)),
        }
    }
    lines
}

fn http_summary_lines(http: &HttpStats) -> Vec<String> {
    let state = if http.running {
        "работает"
    } else {
        "остановлена"
    };
    let mut lines = vec![format!(
        "HTTP ({state}): RPS цель {:.1} / факт {:.1}, ошибки {} ({:.1}%), пропущено {}",
        http.target_rps,
        http.actual_rps,
        http.errors,
        http.error_ratio * 100.0,
        http.missed
    )];
    match &http.latency {
        Some(latency) => lines.push(format!(
            "  задержка: p50 {}, p95 {}, p99 {}, max {}",
            format_latency_us(latency.p50_us),
            format_latency_us(latency.p95_us),
            format_latency_us(latency.p99_us),
            format_latency_us(latency.max_us)
        )),
        None => lines.push("  задержка: нет успешных ответов".to_string()),
    }
    let mut errors_line = format!(
        "  ошибки: таймауты {}, соединение {}, запрос {}, статус {}",
        http.timeouts, http.connect_errors, http.request_errors, http.status_errors
    );
    if !http.status_counts.is_empty() {
        let codes: Vec<String> = http
            .status_counts
            .iter()
            .map(|(code, count)| format!("{code}:{count}"))
            .collect();
        errors_line.push_str(&format!(" [{}]", codes.join(", ")));
    }
    lines.push(errors_line);
    let probe = match http.probe_latency_ms {
        Some(ms) => format!("  probe: {ms:.1} мс (ошибок {})", http.probe_errors),
        None if http.probe_errors > 0 => {
            format!("  probe: ошибка (всего ошибок {})", http.probe_errors)
        }
        None => "  probe: ожидание".to_string(),
    };
    lines.push(probe);
    lines
}

fn render_selected_process(frame: &mut Frame, app: &App, monitor: &ProcessMonitor, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Выбранный процесс ");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines = match app.selected {
        None => vec![
            Line::from("Процесс не выбран."),
            Line::from("Выберите его в списке и нажмите Enter."),
        ],
        Some(key) => match monitor.resolve(&key) {
            Some(info) => process_detail_lines(info),
            None => {
                let message = if monitor.pid_is_reused(&key) {
                    "PID переиспользован другим процессом."
                } else {
                    "Процесс завершён или недоступен."
                };
                vec![
                    Line::from(Span::styled(message, Style::default().fg(Color::Red))),
                    Line::from(format!("PID {} (start_time {})", key.pid, key.start_time)),
                ]
            }
        },
    };

    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    frame.render_widget(paragraph, inner);
}

fn process_detail_lines(info: &ProcessInfo) -> Vec<Line<'static>> {
    let label = Style::default().fg(Color::Cyan);
    let parent = info
        .parent
        .map_or_else(|| "—".to_string(), |pid| pid.to_string());
    vec![
        Line::from(vec![
            Span::styled("Имя: ", label),
            Span::raw(info.name.clone()),
        ]),
        Line::from(vec![
            Span::styled("PID: ", label),
            Span::raw(info.key.pid.to_string()),
        ]),
        Line::from(vec![Span::styled("Родитель: ", label), Span::raw(parent)]),
        Line::from(vec![
            Span::styled("CPU (доля системы): ", label),
            Span::raw(format_cpu(info.cpu_percent)),
        ]),
        Line::from(vec![
            Span::styled("RAM: ", label),
            Span::raw(format_memory(info.memory_bytes)),
        ]),
        Line::from(vec![
            Span::styled("Запущен (unix): ", label),
            Span::raw(info.key.start_time.to_string()),
        ]),
    ]
}

fn render_own_usage(frame: &mut Frame, usage: OwnUsage, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Сама утилита ");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let label = Style::default().fg(Color::Cyan);
    let lines = vec![
        Line::from(vec![
            Span::styled("CPU (доля системы): ", label),
            Span::raw(format_cpu(usage.cpu_percent)),
        ]),
        Line::from(vec![
            Span::styled("RAM: ", label),
            Span::raw(format_memory(usage.memory_bytes)),
        ]),
    ];
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_bench_screen(frame: &mut Frame, app: &App, area: Rect) {
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(area);
    render_bench_form(frame, app, columns[0]);
    render_bench_result(frame, app, columns[1]);
}

fn render_bench_form(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Бенчмарки: команда и железо ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let editing = app.input_mode == InputMode::Params;
    let bench = &app.controller.bench;
    let command_field = bench.field(BenchField::Command);
    let runs_field = bench.field(BenchField::Runs);
    let timeout_field = bench.field(BenchField::TimeoutSecs);
    let command_hint = if command_field.trim().is_empty() {
        "программа и аргументы, напр. ping -n 1 127.0.0.1".to_string()
    } else {
        "запуск напрямую, без shell".to_string()
    };
    let runs_hint = format!("1..={MAX_RUNS}");
    let timeout_hint = format!("на прогон, 1..={MAX_BENCH_TIMEOUT_SECS} с");
    let mut lines = vec![
        param_line(
            "Команда: ",
            command_field,
            editing && app.bench_field == BenchField::Command,
            editing,
            &command_hint,
        ),
        param_line(
            "Прогонов K: ",
            runs_field,
            editing && app.bench_field == BenchField::Runs,
            editing,
            &runs_hint,
        ),
        param_line(
            "Таймаут, с: ",
            timeout_field,
            editing && app.bench_field == BenchField::TimeoutSecs,
            editing,
            &timeout_hint,
        ),
    ];

    let toggle = if bench.with_load {
        "вкл"
    } else {
        "выкл"
    };
    lines.push(Line::from(vec![
        Span::styled(
            "Нагрузка с командой (w): ",
            Style::default().fg(Color::Cyan),
        ),
        Span::styled(
            format!("[{toggle}]"),
            if bench.with_load {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            },
        ),
    ]));
    let stress = &app.controller.stress;
    let url_field = stress.field(ParamField::Url);
    let url_shown = if url_field.trim().is_empty() {
        "пусто"
    } else {
        url_field
    };
    lines.push(Line::from(Span::styled(
        format!(
            "  из формы p: CPU [{}] %, RAM [{}] ГБ, URL [{}]",
            stress.field(ParamField::CpuPercent),
            stress.field(ParamField::RamGb),
            url_shown
        ),
        Style::default().fg(Color::DarkGray),
    )));

    lines.push(Line::from(""));
    lines.push(Line::from(
        "s — command bench: команда K раз; для каждого прогона время и код выхода",
    ));
    lines.push(Line::from(format!(
        "h — hardware bench: CPU {} млн итераций (1 поток и все ядра); диск {} МиБ запись/чтение без кэша ОС",
        CPU_BENCH_ITERATIONS / 1_000_000,
        DISK_BENCH_BYTES / (1024 * 1024)
    )));
    lines.push(Line::from(Span::styled(
        "p/Tab — изменить поля формы",
        Style::default().fg(Color::DarkGray),
    )));

    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    frame.render_widget(paragraph, inner);
}

fn render_bench_result(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Ход и результат ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(bench) = &app.bench {
        lines.push(Line::from(Span::styled(
            format!("Идёт {}: {}", bench.kind.label(), bench.stage.label()),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
    }
    if let Some(status) = &app.status {
        lines.push(Line::from(Span::styled(
            status.clone(),
            Style::default().fg(Color::Yellow),
        )));
    }
    if let Some(view) = &app.bench_outcome {
        lines.extend(bench_outcome_lines(view));
    } else if app.bench.is_none() && app.status.is_none() {
        lines.push(Line::from(
            "Выберите s (command bench) или h (hardware bench).",
        ));
    }

    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: true });
    frame.render_widget(paragraph, inner);
}

fn report_line(report: &ReportStatus) -> Line<'static> {
    Line::from(Span::styled(
        report.label(),
        Style::default().fg(if report.is_error() {
            Color::Red
        } else {
            Color::Green
        }),
    ))
}

fn bench_outcome_lines(view: &BenchOutcomeView) -> Vec<Line<'static>> {
    let mut lines = match &view.outcome {
        BenchOutcome::Command(result) => command_outcome_lines(view.kind.label(), result),
        BenchOutcome::Hardware(result) => {
            let mut lines = Vec::new();
            let stopped = if result.stopped {
                " (остановлено пользователем)"
            } else {
                ""
            };
            lines.push(Line::from(Span::styled(
                format!("{}:{stopped}", view.kind.label()),
                Style::default()
                    .fg(if result.stopped {
                        Color::Yellow
                    } else {
                        Color::Green
                    })
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(cpu_result_line(
                "CPU, 1 поток",
                result.cpu_single.as_ref(),
            )));
            lines.push(Line::from(cpu_result_line(
                "CPU, все ядра",
                result.cpu_multi.as_ref(),
            )));
            match &result.disk {
                Some(disk) => {
                    lines.push(Line::from(disk_phase_line("Диск, запись", disk.write)));
                    lines.push(Line::from(disk_phase_line("Диск, чтение", disk.read)));
                    for warning in &disk.warnings {
                        lines.push(Line::from(Span::styled(
                            format!("  предупреждение: {warning}"),
                            Style::default().fg(Color::Yellow),
                        )));
                    }
                }
                None => lines.push(Line::from("Диск: — (не выполнялось)")),
            }
            lines
        }
    };
    if let Some(report) = &view.report {
        lines.push(report_line(report));
    }
    lines
}

fn command_outcome_lines(kind_label: &str, result: &CommandBenchResult) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let stopped = if result.stopped {
        " (остановлено пользователем)"
    } else {
        ""
    };
    lines.push(Line::from(Span::styled(
        format!(
            "{kind_label}: {} — прогонов {} из {}{stopped}",
            result.program, result.runs_completed, result.runs_requested
        ),
        Style::default()
            .fg(if result.stopped {
                Color::Yellow
            } else {
                Color::Green
            })
            .add_modifier(Modifier::BOLD),
    )));
    match result.stats {
        Some(stats) => {
            lines.push(Line::from(format!(
                "  min {} | mean {} | max {} | stddev {}",
                format_duration(stats.min),
                format_duration(stats.mean),
                format_duration(stats.max),
                format_duration(stats.stddev)
            )));
            let spread = if stats.min > Duration::ZERO {
                format!("{:.2}x", stats.max.as_secs_f64() / stats.min.as_secs_f64())
            } else {
                "—".to_string()
            };
            lines.push(Line::from(format!("  разброс max/min: {spread}")));
        }
        None => lines.push(Line::from("  статистика: нет завершённых прогонов")),
    }
    if !result.runs.is_empty() {
        lines.push(Line::from("  Прогоны:"));
    }
    for run in &result.runs {
        let style = match &run.outcome {
            CommandOutcome::Exited { code: Some(0) } => Style::default().fg(Color::Green),
            CommandOutcome::Exited { code: Some(_) } | CommandOutcome::Exited { code: None } => {
                Style::default().fg(Color::Yellow)
            }
            CommandOutcome::TimedOut | CommandOutcome::Stopped => {
                Style::default().fg(Color::Yellow)
            }
            CommandOutcome::SpawnFailed(_) => Style::default().fg(Color::Red),
        };
        lines.push(Line::from(vec![
            Span::raw(format!(
                "    #{:<3} {:>10}  ",
                run.index + 1,
                format_duration(run.duration)
            )),
            Span::styled(run.outcome.label(), style),
        ]));
    }
    lines
}

fn cpu_result_line(label: &str, result: Option<&CpuBenchResult>) -> String {
    match result {
        Some(result) => format!(
            "{label}: {:.1} млн итераций/с ({:.1} млн итераций за {}){}",
            result.score,
            result.iterations as f64 / 1_000_000.0,
            format_duration(result.elapsed),
            if result.stopped {
                " — прервано"
            } else {
                ""
            }
        ),
        None => format!("{label}: — (пропущено)"),
    }
}

fn disk_phase_line(label: &str, phase: Option<DiskPhaseResult>) -> String {
    match phase {
        Some(phase) => format!(
            "{label}: {:.1} МиБ/с ({:.1} МиБ за {})",
            phase.score,
            phase.bytes as f64 / (1024.0 * 1024.0),
            format_duration(phase.elapsed)
        ),
        None => format!("{label}: — (пропущено)"),
    }
}

fn format_duration(duration: Duration) -> String {
    if duration < Duration::from_millis(1) {
        format!("{} мкс", duration.as_micros())
    } else if duration < Duration::from_secs(1) {
        format!("{:.1} мс", duration.as_secs_f64() * 1000.0)
    } else {
        format!("{:.2} с", duration.as_secs_f64())
    }
}

fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    let line = Line::from(Span::styled(
        format!(" {}", footer_hint(app)),
        Style::default().fg(Color::DarkGray),
    ));
    frame.render_widget(Paragraph::new(line).wrap(Wrap { trim: true }), area);
}

fn footer_hint(app: &App) -> &'static str {
    match app.input_mode {
        InputMode::Search => {
            "Ввод — поиск по имени или PID | ↑/↓ — выбор | Enter — выбрать | Esc — выйти из поиска (во время теста — остановить) | Ctrl+C — выход"
        }
        InputMode::Params => {
            "Tab/↑/↓ — поле | ввод — значение | Backspace — удалить | Ctrl+U — очистить поле | Enter/Esc — готово"
        }
        InputMode::Normal if app.screen == Screen::Bench => {
            if app.bench.is_some() {
                "Бенчмарк идёт: Esc — остановить | b — монитор | Ctrl+C — выход"
            } else {
                "s — command bench | h — hardware bench | w — нагрузка с командой | p/Tab — поля | b — монитор | q — выход | Ctrl+C — выход"
            }
        }
        InputMode::Normal if app.run.is_some() => {
            "↑/↓ — список | Enter — выбрать | / — поиск | Esc — остановить тест | q — выход | Ctrl+C — выход"
        }
        InputMode::Normal => {
            "↑/↓ — выбор | Enter — выбрать | / — поиск | p/Tab — параметры | s — старт | b — бенчмарки | Esc — очистить/снять выбор | q — выход | Ctrl+C — выход"
        }
    }
}

fn format_secs(duration: Duration) -> String {
    format!("{:.1}", duration.as_secs_f32())
}

pub fn format_latency_us(micros: u64) -> String {
    if micros >= 1_000_000 {
        format!("{:.2} с", micros as f64 / 1_000_000.0)
    } else if micros >= 1_000 {
        format!("{:.2} мс", micros as f64 / 1_000.0)
    } else {
        format!("{micros} мкс")
    }
}

pub fn format_cpu(percent: f32) -> String {
    format!("{percent:.1}%")
}

pub fn format_memory(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;

    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} ГБ", value / GIB)
    } else if value >= MIB {
        format!("{:.1} МБ", value / MIB)
    } else if value >= KIB {
        format!("{:.1} КБ", value / KIB)
    } else {
        format!("{bytes} Б")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stressdeck::load::{CpuStats, MemoryStats};

    #[test]
    fn format_memory_uses_binary_units() {
        assert_eq!(format_memory(0), "0 Б");
        assert_eq!(format_memory(512), "512 Б");
        assert_eq!(format_memory(1024), "1.0 КБ");
        assert_eq!(format_memory(1536), "1.5 КБ");
        assert_eq!(format_memory(256 * 1024 * 1024), "256.0 МБ");
        assert_eq!(format_memory(3 * 1024 * 1024 * 1024), "3.00 ГБ");
    }

    #[test]
    fn format_cpu_has_one_decimal() {
        assert_eq!(format_cpu(0.0), "0.0%");
        assert_eq!(format_cpu(12.345), "12.3%");
        assert_eq!(format_cpu(100.0), "100.0%");
    }

    #[test]
    fn process_detail_lines_contain_metrics() {
        let info = ProcessInfo {
            key: stressdeck::monitor::ProcessKey {
                pid: 42,
                start_time: 1_700_000_000,
            },
            parent: Some(7),
            name: "demo.exe".to_string(),
            cpu_percent: 12.5,
            memory_bytes: 256 * 1024 * 1024,
        };
        let lines = process_detail_lines(&info);
        let text: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert!(text.iter().any(|line| line.contains("demo.exe")));
        assert!(text.iter().any(|line| line.contains("42")));
        assert!(text.iter().any(|line| line.contains("7")));
        assert!(text.iter().any(|line| line.contains("12.5%")));
        assert!(text.iter().any(|line| line.contains("256.0 МБ")));
    }

    #[test]
    fn process_detail_lines_show_dash_without_parent() {
        let info = ProcessInfo {
            key: stressdeck::monitor::ProcessKey {
                pid: 1,
                start_time: 1,
            },
            parent: None,
            name: "root".to_string(),
            cpu_percent: 0.0,
            memory_bytes: 0,
        };
        let lines = process_detail_lines(&info);
        let text: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert!(text.iter().any(|line| line.contains('—')));
    }

    #[test]
    fn load_summary_lines_show_cpu_and_memory_stats() {
        let lines = load_summary_lines(&[
            LoadStats::Cpu(CpuStats {
                running: true,
                worker_threads: 7,
                target_system_percent: 87.5,
                iterations: 1024,
            }),
            LoadStats::Memory(MemoryStats {
                running: true,
                allocated_bytes: 256 * 1024 * 1024,
                target_bytes: 256 * 1024 * 1024,
                touches: 42,
            }),
        ]);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("7 потоков"));
        assert!(lines[0].contains("87.5%"));
        assert!(lines[0].contains("1024"));
        assert!(lines[1].contains("256.0 МБ"));
        assert!(lines[1].contains("42"));
    }

    #[test]
    fn load_summary_lines_show_http_metrics_and_error_types() {
        let http = HttpStats {
            running: true,
            target_rps: 50.0,
            actual_rps: 49.5,
            succeeded: 97,
            errors: 2,
            missed: 1,
            timeouts: 1,
            connect_errors: 0,
            request_errors: 0,
            status_errors: 1,
            status_counts: vec![(503, 1)],
            error_ratio: 0.03,
            latency: Some(stressdeck::load::LatencyStats {
                p50_us: 800,
                p95_us: 1_500,
                p99_us: 2_000,
                max_us: 3_000,
            }),
            probe_latency_ms: Some(1.25),
            probe_errors: 0,
            elapsed: Duration::from_secs(2),
        };
        let lines = load_summary_lines(&[LoadStats::Http(http)]);
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("цель 50.0 / факт 49.5"));
        assert!(lines[0].contains("ошибки 2 (3.0%)"));
        assert!(lines[0].contains("пропущено 1"));
        assert!(lines[1].contains("p50 800 мкс"));
        assert!(lines[1].contains("p95 1.50 мс"));
        assert!(lines[1].contains("p99 2.00 мс"));
        assert!(lines[1].contains("max 3.00 мс"));
        assert!(lines[2].contains("таймауты 1"));
        assert!(lines[2].contains("статус 1"));
        assert!(lines[2].contains("503:1"));
        assert!(lines[3].contains("probe: 1.2 мс"));
    }

    #[test]
    fn latency_formatter_uses_appropriate_units() {
        assert_eq!(format_latency_us(750), "750 мкс");
        assert_eq!(format_latency_us(1_250), "1.25 мс");
        assert_eq!(format_latency_us(1_500_000), "1.50 с");
    }

    #[test]
    fn running_http_load_renders_metrics_in_tui() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        use stressdeck::config::Config;
        use stressdeck::load::LatencyStats;
        use stressdeck::monitor::{ProcessMonitor, TreeSnapshot};
        use stressdeck::runner::{ProgressUpdate, RunnerEvent};

        let http = HttpStats {
            running: true,
            target_rps: 50.0,
            actual_rps: 49.5,
            succeeded: 97,
            errors: 2,
            missed: 1,
            timeouts: 1,
            connect_errors: 0,
            request_errors: 0,
            status_errors: 1,
            status_counts: vec![(503, 1)],
            error_ratio: 0.03,
            latency: Some(LatencyStats {
                p50_us: 800,
                p95_us: 1_500,
                p99_us: 2_000,
                max_us: 3_000,
            }),
            probe_latency_ms: Some(1.25),
            probe_errors: 0,
            elapsed: Duration::from_secs(2),
        };

        let mut app = App::new(4);
        app.apply_event(RunnerEvent::Started {
            target_pid: 4321,
            target_name: "test_server.exe".to_string(),
            duration: Duration::from_secs(10),
        });
        app.apply_event(RunnerEvent::Progress(ProgressUpdate {
            elapsed: Duration::from_secs(2),
            remaining: Duration::from_secs(8),
            loads: vec![LoadStats::Http(http)],
            target: Some(TreeSnapshot {
                process_count: 1,
                cpu_percent: 0.0,
                memory_bytes: 1024 * 1024,
            }),
            target_lost: None,
        }));

        let monitor = ProcessMonitor::new(Config::default().refresh_interval);
        let mut terminal =
            Terminal::new(TestBackend::new(120, 30)).expect("терминал должен создаться");
        terminal
            .draw(|frame| render(frame, &mut app, &[], &monitor))
            .expect("кадр должен отрисоваться");
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();

        for expected in [
            "RPS",
            "цель 50.0 / факт 49.5",
            "p50",
            "p95",
            "p99",
            "max",
            "таймауты 1",
            "503:1",
            "probe: 1.2 мс",
        ] {
            assert!(text.contains(expected), "в TUI нет «{expected}»: {text}");
        }
    }

    fn bench_text(app: &mut App, width: u16, height: u16) -> String {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        use stressdeck::config::Config;
        use stressdeck::monitor::ProcessMonitor;

        let monitor = ProcessMonitor::new(Config::default().refresh_interval);
        let mut terminal =
            Terminal::new(TestBackend::new(width, height)).expect("терминал должен создаться");
        terminal
            .draw(|frame| render(frame, app, &[], &monitor))
            .expect("кадр должен отрисоваться");
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn format_duration_uses_appropriate_units() {
        assert_eq!(format_duration(Duration::from_micros(750)), "750 мкс");
        assert_eq!(format_duration(Duration::from_micros(12_340)), "12.3 мс");
        assert_eq!(format_duration(Duration::from_millis(1500)), "1.50 с");
    }

    #[test]
    fn bench_form_renders_benchmark_fields_and_toggle() {
        let mut app = App::new(8);
        app.screen = Screen::Bench;
        app.controller.bench.command_field = "ping -n 1 127.0.0.1".to_string();

        let text = bench_text(&mut app, 120, 30);
        for expected in [
            "Бенчмарки: команда и железо",
            "Команда:",
            "ping -n 1 127.0.0.1",
            "Прогонов K:",
            "Таймаут, с:",
            "Нагрузка с командой (w):",
            "[выкл]",
            "Ход и результат",
            "command bench",
            "hardware bench",
        ] {
            assert!(text.contains(expected), "в TUI нет «{expected}»: {text}");
        }

        app.controller.bench.with_load = true;
        let text = bench_text(&mut app, 120, 30);
        assert!(text.contains("[вкл]"), "{text}");
    }

    #[test]
    fn bench_command_outcome_renders_stats_and_exit_codes() {
        use stressdeck::bench::command::{CommandBenchResult, CommandOutcome, CommandRunResult};
        use stressdeck::bench::time_stats;
        use stressdeck::runner::{BenchKind, BenchOutcome};

        let durations: Vec<Duration> = [100, 120, 140, 160, 180]
            .into_iter()
            .map(Duration::from_millis)
            .collect();
        let runs: Vec<CommandRunResult> = durations
            .iter()
            .enumerate()
            .map(|(index, &duration)| CommandRunResult {
                index,
                duration,
                outcome: CommandOutcome::Exited {
                    code: Some(if index == 4 { 1 } else { 0 }),
                },
            })
            .collect();
        let result = CommandBenchResult {
            program: "ping".to_string(),
            runs_requested: 5,
            runs_completed: 5,
            stopped: false,
            stats: time_stats(&durations),
            runs,
        };

        let mut app = App::new(4);
        app.screen = Screen::Bench;
        app.bench_outcome = Some(BenchOutcomeView {
            kind: BenchKind::Command,
            outcome: BenchOutcome::Command(result),
            report: Some(ReportStatus::Written(std::path::PathBuf::from(
                "reports/command-bench-test.json",
            ))),
        });

        let text = bench_text(&mut app, 130, 34);
        for expected in [
            "Command bench: ping — прогонов 5 из 5",
            "Отчёт: reports/command-bench-test.json",
            "min 100.0 мс",
            "mean 140.0 мс",
            "max 180.0 мс",
            "stddev 28.3 мс",
            "#1",
            "#5",
            "код 0",
            "код 1",
        ] {
            assert!(text.contains(expected), "в TUI нет «{expected}»: {text}");
        }
    }

    #[test]
    fn bench_hardware_outcome_renders_cpu_and_disk_scores() {
        use stressdeck::bench::cpu::CpuBenchResult;
        use stressdeck::bench::disk::{DiskBenchResult, DiskPhaseResult};
        use stressdeck::runner::{BenchKind, BenchOutcome, HardwareBenchResult};

        let result = HardwareBenchResult {
            cpu_single: Some(CpuBenchResult {
                elapsed: Duration::from_secs(2),
                iterations: 100_000_000,
                score: 50.0,
                stopped: false,
            }),
            cpu_multi: Some(CpuBenchResult {
                elapsed: Duration::from_millis(500),
                iterations: 100_000_000,
                score: 200.0,
                stopped: false,
            }),
            disk: Some(DiskBenchResult {
                write: Some(DiskPhaseResult {
                    elapsed: Duration::from_secs(1),
                    bytes: 256 * 1024 * 1024,
                    score: 256.0,
                }),
                read: Some(DiskPhaseResult {
                    elapsed: Duration::from_millis(500),
                    bytes: 256 * 1024 * 1024,
                    score: 512.0,
                }),
                stopped: false,
                warnings: vec!["тестовое предупреждение".to_string()],
            }),
            stopped: false,
        };

        let mut app = App::new(4);
        app.screen = Screen::Bench;
        app.bench_outcome = Some(BenchOutcomeView {
            kind: BenchKind::Hardware,
            outcome: BenchOutcome::Hardware(result),
            report: None,
        });

        let text = bench_text(&mut app, 130, 34);
        for expected in [
            "Hardware bench",
            "CPU, 1 поток: 50.0 млн итераций/с (100.0 млн итераций за 2.00 с)",
            "CPU, все ядра: 200.0 млн итераций/с",
            "Диск, запись: 256.0 МиБ/с (256.0 МиБ за 1.00 с)",
            "Диск, чтение: 512.0 МиБ/с",
            "предупреждение: тестовое предупреждение",
        ] {
            assert!(text.contains(expected), "в TUI нет «{expected}»: {text}");
        }
    }

    #[test]
    fn monitor_screen_shows_running_benchmark_line() {
        use stressdeck::runner::{BenchKind, BenchProgress, RunnerEvent};

        let mut app = App::new(4);
        app.apply_event(RunnerEvent::BenchStarted(BenchKind::Hardware));
        app.apply_event(RunnerEvent::BenchProgress(BenchProgress {
            kind: BenchKind::Hardware,
            stage: stressdeck::runner::BenchStage::DiskWrite,
        }));
        let text = bench_text(&mut app, 130, 34);
        assert!(text.contains("Идёт Hardware bench: запись диска"), "{text}");
    }
}
