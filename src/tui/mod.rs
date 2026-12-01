//! Keyboard-driven account management. All service I/O is delegated to a worker.

mod app;
mod quota_view;
mod render;
mod terminal;
mod worker;

#[cfg(test)]
mod tests;

use std::{
    io::{self, IsTerminal},
    sync::mpsc::TryRecvError,
    time::Duration,
};

use anyhow::{bail, Context};
use crossterm::event::{self, Event};

use crate::{model::Target, service::Service};
use app::App;
use worker::{Command, Worker};

pub fn run(service: Service, initial_target: Target) -> anyhow::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("交互界面需要终端；脚本或管道中请使用 list、current、switch 等子命令。");
    }
    let mut app = App::new(service.config().clone(), initial_target);
    let _panic = terminal::PanicGuard::install();
    let signals = terminal::SignalGuard::install()?;
    let mut session = terminal::Session::enter()?;
    let worker = Worker::new(service).context("无法启动界面工作线程。")?;
    submit(&mut app, &worker, Command::Load);
    let mut tick = 0usize;
    let mut terminal_error = None;
    loop {
        match worker.try_recv() {
            Ok(completion) => app.complete(completion),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                bail!("后台操作线程已退出；请检查备份与实际登录状态。")
            }
        }
        if signals.interrupted() {
            app.request_quit();
        }
        if app.quit {
            break;
        }
        // A hangup can make both drawing and input fail while a worker is
        // writing credentials. Keep the process alive until it reports the
        // transaction outcome instead of killing it through an early `?`.
        if terminal_error.is_some() {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let mut can_interact = false;
        if let Err(error) = session.terminal.draw(|frame| {
            can_interact = render::usable_size(frame.area());
            render::draw(frame, &app, tick);
        }) {
            terminal_error = Some(anyhow::Error::new(error).context("终端绘制失败。"));
            app.request_quit();
            continue;
        }
        tick = tick.wrapping_add(1);
        let available = match event::poll(Duration::from_millis(100)) {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                terminal_error = Some(anyhow::Error::new(error).context("无法读取终端事件。"));
                app.request_quit();
                continue;
            }
        };
        if available {
            let event = match event::read() {
                Ok(value) => value,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    terminal_error = Some(anyhow::Error::new(error).context("无法读取终端输入。"));
                    app.request_quit();
                    continue;
                }
            };
            match event {
                Event::Key(key) => {
                    if let Some(command) = handle_key(&mut app, key, can_interact) {
                        submit(&mut app, &worker, command);
                    }
                }
                Event::Paste(text) if can_interact => app.paste(&text),
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
    }
    finish_exit(app.exit_error, terminal_error, || session.restore())
}

/// Restore the terminal before handing an operation failure to the CLI. The
/// CLI then prints the complete error (including recovery information) and
/// returns a nonzero status, even when exit was requested before completion.
fn finish_exit(
    operation_error: Option<String>,
    terminal_error: Option<anyhow::Error>,
    restore: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let restored = restore();
    let mut errors = Vec::new();
    if let Some(error) = operation_error {
        errors.push(format!("退出前的后台操作失败：{error}"));
    }
    if let Some(error) = terminal_error {
        errors.push(format!("终端连接不可用；已等待当前写操作收尾：{error:#}"));
    }
    if let Err(error) = restored {
        errors.push(format!("终端恢复失败：{error:#}"));
    }
    if !errors.is_empty() {
        // Unlike a bounded screen preview, the CLI error must retain all
        // recovery details, even when multiple rollback steps failed.
        let message: String = errors
            .join("\n")
            .chars()
            .filter(|character| !character.is_control() || *character == '\n')
            .collect();
        bail!("{message}");
    }
    Ok(())
}

fn handle_key(app: &mut App, key: event::KeyEvent, can_interact: bool) -> Option<Command> {
    if can_interact {
        return app.on_key(key);
    }
    // When the form and its request/cost notice cannot be displayed, do not
    // submit a hidden action. The small-terminal screen only advertises exit.
    if key.kind != event::KeyEventKind::Release
        && (key.code == event::KeyCode::Char('q')
            || (key.code == event::KeyCode::Char('c')
                && key.modifiers.contains(event::KeyModifiers::CONTROL)))
    {
        app.request_quit();
    }
    None
}

fn submit(app: &mut App, worker: &Worker, command: Command) {
    app.start(&command);
    if let Err(error) = worker.send(command) {
        app.failed_to_submit(format!("{error:#}"));
    }
}
