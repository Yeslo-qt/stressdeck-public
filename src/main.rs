mod bench;
mod config;
mod load;
mod monitor;
mod report;
mod runner;
mod ui;

use std::sync::mpsc::{self, TryRecvError};

use anyhow::Result;
use crossterm::event::{self, Event, KeyEventKind};

use crate::config::Config;
use crate::monitor::ProcessMonitor;
use crate::runner::{RunnerCommand, RunnerEvent};
use crate::ui::app::{App, UiAction};
use crate::ui::render;
use crate::ui::terminal::{TerminalSession, install_panic_hook};

fn main() -> Result<()> {
    let config = Config::default();
    install_panic_hook();

    let mut monitor = ProcessMonitor::new(config.refresh_interval);
    let cpu_count = monitor.cpu_count();

    let (command_tx, command_rx) = mpsc::channel::<RunnerCommand>();
    let (event_tx, event_rx) = mpsc::channel::<RunnerEvent>();

    let mut app = App::new(cpu_count);
    let mut session = TerminalSession::enter()?;
    let runner_handle = runner::spawn(config.clone(), cpu_count, command_rx, event_tx)?;

    let result = run(
        &mut session,
        &mut monitor,
        &mut app,
        &command_tx,
        &event_rx,
        &config,
    );

    let _ = command_tx.send(RunnerCommand::Shutdown);
    drop(command_tx);
    drop(event_rx);
    let runner_result = runner_handle.join();
    drop(session);

    result?;
    if runner_result.is_err() {
        anyhow::bail!("поток runner завершился аварийно");
    }
    Ok(())
}

fn run(
    session: &mut TerminalSession,
    monitor: &mut ProcessMonitor,
    app: &mut App,
    command_tx: &mpsc::Sender<RunnerCommand>,
    event_rx: &mpsc::Receiver<RunnerEvent>,
    config: &Config,
) -> Result<()> {
    loop {
        monitor.refresh_if_due();

        loop {
            match event_rx.try_recv() {
                Ok(event) => app.apply_event(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    app.mark_runner_lost("Поток runner неожиданно завершился.");
                    break;
                }
            }
        }
        if app.should_quit {
            break;
        }

        let visible = monitor.filtered(&app.query);
        app.sync_selection(visible.len());

        session
            .terminal_mut()
            .draw(|frame| render::render(frame, app, &visible, monitor))?;

        if app.should_quit {
            break;
        }

        if event::poll(config.tick_rate)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if let Some(action) = app.on_key(key, &visible) {
                        let should_exit = matches!(action, UiAction::Shutdown);
                        let command = match action {
                            UiAction::Start(request) => RunnerCommand::Start(request),
                            UiAction::StartCommandBench(request) => {
                                RunnerCommand::StartCommandBench(request)
                            }
                            UiAction::StartHardwareBench => RunnerCommand::StartHardwareBench,
                            UiAction::Stop => RunnerCommand::Stop,
                            UiAction::Shutdown => RunnerCommand::Shutdown,
                        };
                        if command_tx.send(command).is_err() {
                            app.mark_runner_lost("Не удалось передать команду потоку runner.");
                            break;
                        }
                        if should_exit {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}
