use std::{
    io::{self, Stdout},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use anyhow::Context;
use crossterm::{
    cursor::{Hide, Show},
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
type Hook = Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

pub(super) struct PanicGuard {
    previous: Option<Hook>,
}

impl PanicGuard {
    pub fn install() -> Self {
        let previous: Hook = std::panic::take_hook().into();
        let restore = previous.clone();
        std::panic::set_hook(Box::new(move |information| {
            // Worker failures are caught and shown as a sanitized error. Their
            // panic payload must never be printed over a credential operation.
            if std::thread::current().name() == Some("anti-switch-ui-worker") {
                return;
            }
            let _ = restore_terminal();
            restore(information);
        }));
        Self {
            previous: Some(previous),
        }
    }
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            if let Some(previous) = self.previous.take() {
                std::panic::set_hook(Box::new(move |information| previous(information)));
            }
        }
    }
}

pub(super) struct Session {
    pub terminal: Terminal<CrosstermBackend<Stdout>>,
    active: bool,
}

impl Session {
    pub fn enter() -> anyhow::Result<Self> {
        enable_raw_mode().context("无法启用终端输入模式。")?;
        let initialize = || -> anyhow::Result<Terminal<CrosstermBackend<Stdout>>> {
            let mut output = io::stdout();
            execute!(output, EnterAlternateScreen, EnableBracketedPaste, Hide)
                .context("无法初始化终端界面。")?;
            Terminal::new(CrosstermBackend::new(output)).context("无法创建终端渲染器。")
        };
        match initialize() {
            Ok(terminal) => Ok(Self {
                terminal,
                active: true,
            }),
            Err(error) => {
                let _ = restore_terminal();
                Err(error)
            }
        }
    }

    pub fn restore(&mut self) -> anyhow::Result<()> {
        if self.active {
            self.active = false;
            restore_terminal()?;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn restore_terminal() -> anyhow::Result<()> {
    let raw = disable_raw_mode();
    let screen = execute!(
        io::stdout(),
        Show,
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
    raw.context("无法恢复终端输入模式。")?;
    screen.context("无法恢复终端显示。")?;
    Ok(())
}

pub(super) struct SignalGuard {
    previous: Vec<(i32, libc::sigaction)>,
}

extern "C" fn interrupted(_: i32) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

impl SignalGuard {
    pub fn install() -> anyhow::Result<Self> {
        INTERRUPTED.store(false, Ordering::Relaxed);
        let mut guard = Self {
            previous: Vec::new(),
        };
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // sigaction is a C POD structure; a zeroed mask and flags are valid
            // after sigemptyset, and the handler only sets a lock-free atomic.
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = interrupted as *const () as libc::sighandler_t;
            unsafe {
                libc::sigemptyset(&mut action.sa_mask);
            }
            if unsafe { libc::sigaction(signal, &action, &mut previous) } != 0 {
                return Err(io::Error::last_os_error()).context("无法安装终端退出处理器。");
            }
            guard.previous.push((signal, previous));
        }
        Ok(guard)
    }

    pub fn interrupted(&self) -> bool {
        INTERRUPTED.load(Ordering::Relaxed)
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        for (signal, action) in &self.previous {
            unsafe {
                libc::sigaction(*signal, action, std::ptr::null_mut());
            }
        }
    }
}
