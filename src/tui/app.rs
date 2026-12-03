use std::fmt;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::model::{
    AccountSummary, AppConfig, BackupInfo, CheckItem, CurrentAccount, SecretText, SwitchOptions,
    Target, MAX_RT_IMPORT_BYTES,
};
use crate::network::{RequestProxy, MAX_PROXY_BYTES};

use super::worker::{Command, Completion};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Page {
    Accounts,
    Backups,
    Settings,
    Diagnostics,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Focus {
    Nav,
    Content,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoticeKind {
    Info,
    Success,
    Error,
}

pub(super) struct Notice {
    pub kind: NoticeKind,
    pub text: String,
}
pub(super) struct Busy {
    pub label: &'static str,
    pub mutating: bool,
}

#[derive(Clone, Debug)]
pub(super) enum InputKind {
    Save,
    ImportRt,
    Proxy,
    Probe { name: String },
    Rename { old: String },
}

impl InputKind {
    pub fn title(&self) -> &'static str {
        match self {
            Self::Save => "保存当前登录账号",
            Self::ImportRt => "粘贴 Refresh Token 导入",
            Self::Proxy => "设置请求代理",
            Self::Probe { .. } => "手动模型测活",
            Self::Rename { .. } => "重命名账号",
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Self::Save => "账号别名（可留空）",
            Self::Rename { .. } => "账号别名",
            Self::ImportRt => "Refresh Token（支持单条或批量粘贴）",
            Self::Proxy => "代理地址（输入已遮罩）",
            Self::Probe { .. } => "真实请求可能消耗额度：模型 ID",
        }
    }
    pub fn may_replace(&self) -> bool {
        matches!(self, Self::Save)
    }
    fn command(
        &self,
        input: &str,
        target: Target,
        offline: bool,
        replace: bool,
    ) -> Result<Command, &'static str> {
        let value = input.trim();
        match self {
            Self::Proxy => RequestProxy::parse(value).map(Command::SetProxy),
            Self::Probe { .. } if offline => Err("离线模式无法进行模型测活；请先关闭离线模式。"),
            Self::Probe { name } => {
                crate::quota::validate_probe_model(value)
                    .map_err(|_| "模型 ID 无效，请填写目录中的明确模型名称。")?;
                Ok(Command::Check {
                    name: name.clone(),
                    probe_model: Some(value.into()),
                    offline,
                })
            }
            Self::ImportRt if value.is_empty() => Err("请粘贴至少一个 Refresh Token。"),
            Self::ImportRt => Ok(Command::ImportRt {
                input: SecretText::new(value.into()),
                offline,
            }),
            Self::Rename { .. } if value.is_empty() => Err("请先填写账号别名。"),
            Self::Save => Ok(Command::Save {
                name: value.into(),
                target,
                replace: replace && !value.is_empty(),
            }),
            Self::Rename { old } => Ok(Command::Rename {
                old: old.clone(),
                new: value.into(),
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum InputMode {
    #[default]
    Plain,
    RefreshTokens,
    Proxy,
}

#[derive(Clone, Default)]
pub(super) struct TextInput {
    pub value: String,
    pub cursor: usize,
    mode: InputMode,
    pub error: Option<&'static str>,
}

impl fmt::Debug for TextInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TextInput")
            .field("value", &"[已隐藏]")
            .field("bytes", &self.value.len())
            .field("cursor", &self.cursor)
            .field("mode", &self.mode)
            .field("error", &self.error)
            .finish()
    }
}

impl TextInput {
    pub fn from(value: String) -> Self {
        Self {
            cursor: value.len(),
            value,
            ..Self::default()
        }
    }

    pub fn masked(&self) -> bool {
        self.mode != InputMode::Plain
    }

    pub fn insert(&mut self, text: &str) {
        let limit = match self.mode {
            InputMode::RefreshTokens => MAX_RT_IMPORT_BYTES,
            InputMode::Proxy => MAX_PROXY_BYTES,
            InputMode::Plain => 4096,
        };
        // Reject the whole paste before modifying existing input. Never turn a
        // truncated batch into an apparently successful subset of the import.
        if text.len() > limit.saturating_sub(self.value.len()) {
            self.error = Some(if self.mode == InputMode::RefreshTokens {
                "RT 输入超过大小上限，本次输入未接收；请分批导入。"
            } else {
                "输入超过 4 KiB 上限，本次输入未接收。"
            });
            return;
        }
        let mut cleaned = String::with_capacity(text.len());
        for character in text.chars() {
            if self.mode == InputMode::RefreshTokens && character.is_whitespace() {
                // Deleting separators would join two otherwise valid RTs.
                cleaned.push(' ');
            } else if character.is_control() {
                if self.masked() {
                    self.error = Some("输入含不支持的控制字符，本次输入未接收。");
                    return;
                }
            } else {
                cleaned.push(character);
            }
        }
        self.value.insert_str(self.cursor, &cleaned);
        self.cursor += cleaned.len();
        self.error = None;
    }

    pub fn key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('a') => self.cursor = 0,
                KeyCode::Char('e') => self.cursor = self.value.len(),
                KeyCode::Char('u') => {
                    self.value.clear();
                    self.cursor = 0;
                    self.error = None;
                }
                _ => return false,
            }
            return true;
        }
        match key.code {
            KeyCode::Left => {
                self.cursor = self.value[..self.cursor]
                    .char_indices()
                    .next_back()
                    .map_or(0, |(i, _)| i)
            }
            KeyCode::Right => {
                if let Some(c) = self.value[self.cursor..].chars().next() {
                    self.cursor += c.len_utf8();
                }
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.value.len(),
            KeyCode::Backspace => {
                let previous = self.value[..self.cursor]
                    .char_indices()
                    .next_back()
                    .map_or(0, |(i, _)| i);
                self.value.drain(previous..self.cursor);
                self.cursor = previous;
                self.error = None;
            }
            KeyCode::Delete => {
                if let Some(c) = self.value[self.cursor..].chars().next() {
                    self.value.drain(self.cursor..self.cursor + c.len_utf8());
                }
                self.error = None;
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) => {
                self.insert(&c.to_string())
            }
            _ => return false,
        }
        true
    }
}

#[derive(Clone, Debug)]
pub(super) enum Dialog {
    Input {
        kind: InputKind,
        input: TextInput,
        replace: bool,
    },
    Confirm {
        title: String,
        body: String,
        command: Command,
    },
    Info {
        title: String,
        body: String,
        scroll: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Intent {
    AvailableModels,
    WeeklyQuota,
    Switch,
    QueryQuota,
    Probe,
    Preview,
    Save,
    ImportRt,
    Rename,
    Remove,
    Refresh,
}

pub(super) const ACCOUNT_KEYS: &[(KeyCode, &str, &str, Intent)] = &[
    (KeyCode::Enter, "Enter", "可用模型", Intent::AvailableModels),
    (KeyCode::Char('s'), "s", "切换", Intent::Switch),
    (KeyCode::Char('u'), "u", "刷新额度", Intent::QueryQuota),
    (KeyCode::Char('w'), "w", "周额度", Intent::WeeklyQuota),
    (KeyCode::Char('v'), "v", "测活", Intent::Probe),
    (KeyCode::Char('p'), "p", "预览", Intent::Preview),
    (KeyCode::Char('a'), "a", "保存当前登录", Intent::Save),
    (KeyCode::Char('i'), "i", "RT导入", Intent::ImportRt),
    (KeyCode::Char('e'), "e", "别名", Intent::Rename),
    (KeyCode::Char('d'), "d", "删除", Intent::Remove),
    (KeyCode::Char('r'), "r", "刷新", Intent::Refresh),
];

pub(super) struct App {
    pub config: AppConfig,
    pub target: Target,
    pub page: Page,
    pub focus: Focus,
    pub nav_index: usize,
    pub selected: usize,
    pub backup_selected: usize,
    pub settings_scroll: u16,
    pub diagnostics_scroll: u16,
    pub accounts: Vec<AccountSummary>,
    pub accounts_error: Option<String>,
    pub current: Vec<CurrentAccount>,
    pub current_error: Option<String>,
    pub backups: Vec<BackupInfo>,
    pub checks: Vec<CheckItem>,
    pub filter: TextInput,
    pub filtering: bool,
    pub dialog: Option<Dialog>,
    pub busy: Option<Busy>,
    pub notice: Notice,
    pub offline: bool,
    pub proxy: Option<Result<RequestProxy, String>>,
    pub loaded: bool,
    pub quit: bool,
    pub quit_after_operation: bool,
    pub exit_error: Option<String>,
}

impl App {
    pub fn new(config: AppConfig, target: Target) -> Self {
        Self {
            config,
            target,
            page: Page::Accounts,
            focus: Focus::Content,
            nav_index: 0,
            selected: 0,
            backup_selected: 0,
            settings_scroll: 0,
            diagnostics_scroll: 0,
            accounts: Vec::new(),
            accounts_error: None,
            current: Vec::new(),
            current_error: None,
            backups: Vec::new(),
            checks: Vec::new(),
            filter: TextInput::default(),
            filtering: false,
            dialog: None,
            busy: None,
            notice: Notice {
                kind: NoticeKind::Info,
                text: "正在读取本地账号…".into(),
            },
            offline: false,
            proxy: None,
            loaded: false,
            quit: false,
            quit_after_operation: false,
            exit_error: None,
        }
    }

    pub fn visible_accounts(&self) -> Vec<&AccountSummary> {
        let query = self.filter.value.trim().to_lowercase();
        self.accounts
            .iter()
            .filter(|account| {
                query.is_empty()
                    || account.name.to_lowercase().contains(&query)
                    || account.email.to_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn selected_account(&self) -> Option<&AccountSummary> {
        self.visible_accounts().get(self.selected).copied()
    }

    pub fn marker(&self, name: &str, target: Target) -> &'static str {
        if !self.loaded || self.current_error.is_some() {
            return "未知";
        }
        let sources = self
            .current
            .iter()
            .filter(|source| match target {
                Target::Cli => source.target.includes_cli(),
                Target::Desktop => source.target.includes_desktop(),
                Target::Both => true,
            })
            .collect::<Vec<_>>();
        if sources.is_empty() {
            return "—";
        }
        if sources
            .iter()
            .all(|source| source.name.as_deref() == Some(name))
        {
            return "当前";
        }
        if sources
            .iter()
            .any(|source| source.name.as_deref() == Some(name))
        {
            return "冲突";
        }
        ""
    }

    pub fn start(&mut self, command: &Command) {
        self.busy = Some(Busy {
            label: command.label(),
            mutating: command.mutates(),
        });
        self.notice = Notice {
            kind: NoticeKind::Info,
            text: format!("{}…", command.label()),
        };
    }

    pub fn complete(&mut self, completion: Completion) {
        let preview = self
            .busy
            .as_ref()
            .is_some_and(|busy| busy.label == "检查切换计划");
        let mut warnings = Vec::new();
        let proxy_only = completion.proxy.is_some() && completion.snapshot.is_none();
        if let Some(snapshot) = completion.snapshot {
            let selected_name = self.selected_account().map(|account| account.name.clone());
            self.accounts = snapshot.accounts;
            self.accounts_error = snapshot.accounts_error;
            self.current = snapshot.current;
            self.current_error = snapshot.current_error;
            self.backups = snapshot.backups;
            self.checks = snapshot.checks;
            warnings = snapshot.warnings;
            self.loaded = true;
            if let Some(name) = selected_name {
                self.selected = self
                    .visible_accounts()
                    .iter()
                    .position(|account| account.name == name)
                    .unwrap_or(0);
            }
            self.clamp_selection();
        }
        if let Some(proxy) = completion.proxy {
            if let Err(error) = &proxy {
                warnings.push(format!("请求代理：{error}"));
            }
            self.proxy = Some(proxy);
        }
        self.busy = None;
        let (mut kind, mut text) = match completion.result {
            Ok(message) => (NoticeKind::Success, message),
            Err(error) => (NoticeKind::Error, error),
        };
        if !proxy_only {
            if let Some(error) = &self.accounts_error {
                kind = NoticeKind::Error;
                text = format!("{error}\n{text}");
            }
            if let Some(error) = &self.current_error {
                warnings.push(error.clone());
            }
        }
        if kind == NoticeKind::Success && !warnings.is_empty() {
            kind = NoticeKind::Info;
        }
        for warning in warnings {
            text.push_str(&format!("\n{warning}"));
        }
        if (preview || kind == NoticeKind::Error) && !self.quit_after_operation {
            self.dialog = Some(Dialog::Info {
                title: if kind == NoticeKind::Error {
                    "操作失败"
                } else {
                    "切换预览"
                }
                .into(),
                body: text.clone(),
                scroll: 0,
            });
        }
        self.notice = Notice { kind, text };
        if self.quit_after_operation {
            if kind == NoticeKind::Error {
                self.exit_error = Some(self.notice.text.clone());
            }
            self.quit = true;
        }
    }

    pub fn failed_to_submit(&mut self, message: String) {
        self.busy = None;
        self.notice = Notice {
            kind: NoticeKind::Error,
            text: message,
        };
    }

    pub fn request_quit(&mut self) {
        if self.busy.as_ref().is_some_and(|busy| busy.mutating) {
            self.quit_after_operation = true;
            self.notice = Notice {
                kind: NoticeKind::Info,
                text: "正在完成写入与校验，收尾后退出。".into(),
            };
        } else {
            self.quit = true;
        }
    }

    pub fn paste(&mut self, value: &str) {
        let error = if let Some(Dialog::Input { input, .. }) = &mut self.dialog {
            input.insert(value);
            input.error
        } else if self.filtering {
            self.filter.insert(value);
            self.selected = 0;
            self.filter.error
        } else {
            None
        };
        if let Some(error) = error {
            self.notice = Notice {
                kind: NoticeKind::Error,
                text: error.into(),
            };
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Option<Command> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.request_quit();
            return None;
        }
        if self.dialog.is_some() {
            return self.dialog_key(key);
        }
        if self.filtering {
            match key.code {
                KeyCode::Esc => {
                    self.filter = TextInput::default();
                    self.filtering = false;
                    self.selected = 0;
                }
                KeyCode::Enter => self.filtering = false,
                _ => {
                    self.filter.key(key);
                    self.selected = 0;
                }
            }
            return None;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        match key.code {
            KeyCode::Char('q') => {
                self.request_quit();
                return None;
            }
            KeyCode::Char('?') => {
                self.show_help();
                return None;
            }
            KeyCode::Char('!') => {
                self.dialog = Some(Dialog::Info {
                    title: "最近操作结果".into(),
                    body: self.notice.text.clone(),
                    scroll: 0,
                });
                return None;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = if self.focus == Focus::Nav {
                    Focus::Content
                } else {
                    Focus::Nav
                };
                return None;
            }
            KeyCode::Left => {
                self.focus = Focus::Nav;
                return None;
            }
            KeyCode::Right => {
                self.focus = Focus::Content;
                return None;
            }
            KeyCode::Char('[') if self.busy.is_none() => {
                self.target = self.target.previous();
                return None;
            }
            KeyCode::Char(']') if self.busy.is_none() => {
                self.target = self.target.next();
                return None;
            }
            KeyCode::Esc => {
                if !self.filter.value.is_empty() {
                    self.filter = TextInput::default();
                    self.selected = 0;
                } else {
                    self.focus = Focus::Nav;
                }
                return None;
            }
            _ => {}
        }
        if self.focus == Focus::Nav {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.nav_index = self.nav_index.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::Char('j') => self.nav_index = (self.nav_index + 1).min(4),
                KeyCode::Enter => {
                    if self.nav_index == 4 {
                        self.request_quit();
                    } else {
                        self.page = match self.nav_index {
                            1 => Page::Backups,
                            2 => Page::Settings,
                            3 => Page::Diagnostics,
                            _ => Page::Accounts,
                        };
                        self.focus = Focus::Content;
                    }
                }
                _ => {}
            }
            return None;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                return None;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                return None;
            }
            KeyCode::PageUp => {
                self.move_selection(-10);
                return None;
            }
            KeyCode::PageDown => {
                self.move_selection(10);
                return None;
            }
            _ => {}
        }
        if self.page == Page::Accounts && key.code == KeyCode::Char('/') {
            self.filtering = true;
            return None;
        }
        if self.page == Page::Accounts && key.code == KeyCode::Enter {
            self.show_available_models();
            return None;
        }
        if self.busy.is_some() {
            return None;
        }
        match self.page {
            Page::Accounts if key.code == KeyCode::Char('A') => self.account_intent(Intent::Save),
            Page::Accounts => ACCOUNT_KEYS
                .iter()
                .find(|entry| entry.0 == key.code)
                .and_then(|entry| self.account_intent(entry.3)),
            Page::Backups => match key.code {
                KeyCode::Enter | KeyCode::Char('s') => {
                    if let Some(backup) = self.backups.get(self.backup_selected) {
                        self.dialog = Some(Dialog::Confirm {
                            title: "恢复登录备份".into(),
                            body: format!("备份：{}\n仅恢复此备份涉及的客户端凭据；本工具账号库保持不变。\n请先退出相关客户端。", backup.id),
                            command: Command::Restore { id: backup.id.clone() },
                        });
                    }
                    None
                }
                KeyCode::Char('r') => Some(Command::Load),
                _ => None,
            },
            Page::Settings => match key.code {
                KeyCode::Char('p') => {
                    let address = self
                        .proxy
                        .as_ref()
                        .and_then(|proxy| proxy.as_ref().ok())
                        .map_or("", RequestProxy::address);
                    self.input(InputKind::Proxy, address.to_owned());
                    None
                }
                KeyCode::Char('o') => {
                    self.offline = !self.offline;
                    None
                }
                _ => None,
            },
            Page::Diagnostics => match key.code {
                KeyCode::Char('r') => Some(Command::Load),
                _ => None,
            },
        }
    }

    fn account_intent(&mut self, intent: Intent) -> Option<Command> {
        let selected = self.selected_account().cloned();
        match intent {
            Intent::AvailableModels => self.show_available_models(),
            Intent::WeeklyQuota => {
                if let Some(account) = selected {
                    self.dialog = Some(Dialog::Info {
                        title: "周额度估算（缓存）".into(),
                        body: account
                            .check
                            .as_ref()
                            .map(|check| {
                                format!(
                                    "{}  最近查询 {}\n\n{}",
                                    account.name,
                                    format_time(check.checked_at),
                                    check.weekly_detail()
                                )
                            })
                            .unwrap_or_else(|| "尚无额度快照，请返回并按 u 刷新。".into()),
                        scroll: 0,
                    });
                }
            }
            Intent::Refresh => return Some(Command::Load),
            Intent::QueryQuota | Intent::Probe => {
                if self.offline {
                    self.notice = Notice {
                        kind: NoticeKind::Error,
                        text: "离线模式无法查询额度或进行模型测活；请到设置页关闭离线模式。".into(),
                    };
                    return None;
                }
                if let Some(account) = selected {
                    if intent == Intent::QueryQuota {
                        return Some(Command::Check {
                            name: account.name,
                            probe_model: None,
                            offline: self.offline,
                        });
                    }
                    let model = account
                        .check
                        .as_ref()
                        .and_then(|check| {
                            check.models.iter().find(|model| {
                                !model.disabled
                                    && crate::quota::validate_probe_model(&model.id).is_ok()
                                    && (model.id.to_lowercase().contains("flash")
                                        || model.display_name.to_lowercase().contains("flash"))
                            })
                        })
                        .map(|model| model.id.clone())
                        .unwrap_or_default();
                    self.input(InputKind::Probe { name: account.name }, model);
                }
            }
            Intent::Save => self.input(InputKind::Save, String::new()),
            Intent::ImportRt => self.input(InputKind::ImportRt, String::new()),
            Intent::Rename => {
                if let Some(account) = selected {
                    self.input(
                        InputKind::Rename {
                            old: account.name.clone(),
                        },
                        account.name,
                    );
                }
            }
            Intent::Remove => {
                if let Some(account) = selected {
                    self.dialog = Some(Dialog::Confirm {
                        title: "删除保存的账号".into(),
                        body: format!(
                            "账号：{}\n仅删除本工具保存的副本，不注销客户端。",
                            account.name
                        ),
                        command: Command::Remove { name: account.name },
                    });
                }
            }
            Intent::Switch | Intent::Preview => {
                if let Some(account) = selected {
                    return Some(Command::Switch {
                        name: account.name,
                        target: self.target,
                        options: SwitchOptions {
                            dry_run: intent == Intent::Preview,
                            offline: self.offline,
                            allow_running: false,
                        },
                    });
                }
            }
        }
        None
    }

    fn input(&mut self, kind: InputKind, value: String) {
        let mut input = TextInput::from(value);
        input.mode = match kind {
            InputKind::ImportRt => InputMode::RefreshTokens,
            InputKind::Proxy => InputMode::Proxy,
            _ => InputMode::Plain,
        };
        self.dialog = Some(Dialog::Input {
            kind,
            input,
            replace: false,
        });
    }

    fn dialog_key(&mut self, key: KeyEvent) -> Option<Command> {
        let dialog = self.dialog.take()?;
        match dialog {
            Dialog::Info {
                title,
                body,
                mut scroll,
            } => {
                match key.code {
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => return None,
                    KeyCode::Down | KeyCode::Char('j') => scroll = scroll.saturating_add(1),
                    KeyCode::Up | KeyCode::Char('k') => scroll = scroll.saturating_sub(1),
                    KeyCode::PageDown => scroll = scroll.saturating_add(8),
                    KeyCode::PageUp => scroll = scroll.saturating_sub(8),
                    _ => {}
                }
                self.dialog = Some(Dialog::Info {
                    title,
                    body,
                    scroll,
                });
            }
            Dialog::Confirm {
                title,
                body,
                command,
            } => {
                if matches!(key.code, KeyCode::Enter | KeyCode::Char('y')) {
                    if self.busy.is_none() {
                        return Some(command);
                    }
                } else if !matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q')
                ) {
                    self.dialog = Some(Dialog::Confirm {
                        title,
                        body,
                        command,
                    });
                }
            }
            Dialog::Input {
                kind,
                mut input,
                mut replace,
            } => {
                match key.code {
                    KeyCode::Esc => return None,
                    KeyCode::F(2) if kind.may_replace() => replace = !replace,
                    KeyCode::Enter => {
                        let command = match input.error {
                            Some(error) => Err(error),
                            None => kind.command(&input.value, self.target, self.offline, replace),
                        };
                        match command {
                            Ok(command @ Command::Save { replace: true, .. }) => {
                                self.dialog = Some(Dialog::Confirm {
                                    title: "覆盖已有账号".into(),
                                    body: "将覆盖本工具中名称相同的已保存账号凭据。".into(),
                                    command,
                                });
                                return None;
                            }
                            Ok(command) => return Some(command),
                            Err(error) => {
                                input.error = Some(error);
                                self.notice = Notice {
                                    kind: NoticeKind::Error,
                                    text: error.into(),
                                };
                            }
                        }
                    }
                    _ => {
                        input.key(key);
                    }
                }
                self.dialog = Some(Dialog::Input {
                    kind,
                    input,
                    replace,
                });
            }
        }
        None
    }

    fn show_available_models(&mut self) {
        if let Some(account) = self.selected_account() {
            self.dialog = Some(Dialog::Info {
                title: "可用模型（缓存）".into(),
                body: super::quota_view::available_model_list(account.check.as_ref()),
                scroll: 0,
            });
        }
    }

    fn show_help(&mut self) {
        let actions = ACCOUNT_KEYS
            .iter()
            .map(|entry| format!("{}  {}", entry.1, entry.2))
            .collect::<Vec<_>>()
            .join("\n");
        let body = format!("导航\nTab / ← →  切换菜单与内容焦点\n↑ ↓ / j k  选择项目\n[ ]  切换目标：CLI / 桌面客户端 / 两者\n/  按别名或邮箱过滤；Enter 保留过滤，Esc 清除\n!  查看最近一次操作的完整结果\nq / Ctrl+C  退出；正在写入时会先完成收尾\n\n账号操作\n{actions}\n\n额度与测活\nGemini 和 Claude & GPT 各有 5 小时和周额度，共四条进度条\nClaude 与 GPT 共享额度，缺少读数时显示未知\nEnter 可用模型列出缓存目录中已启用且未明确耗尽的模型，缺少额度读数的条目仍可列出\nu 刷新选中账号的额度，同时采样本机会话用量\nw 查看缓存的周剩余比例、整周及剩余 Token 与参考金额\nv 打开模型 ID 输入框；Enter 才发送一次最小真实请求，可能消耗额度\n默认模型只取缓存目录中未禁用的 flash 项，可自行修改\n没有候选时输入框为空，可先按 u 查询目录\n元数据查询成功不代表模型可用；缺失额度保持未知\nr 只刷新本地缓存，不主动查询网络\n\nRT 导入\ni 粘贴单条或多个 Refresh Token，空格/换行分隔\n输入遮罩显示；最多 1 MiB，超限整次拒绝\n验证及导入后的额度查询需要联网；不会自动做模型测活\n重复 RT 或邮箱会更新原账号并保留别名\n\n输入弹层\nEnter 提交，Esc 取消；保存时 F2 开关覆盖同名账号\n支持方向键、Home/End、Ctrl+U 和终端粘贴\n\n备份页\nEnter / s 恢复所选备份；r 刷新\n\n设置页\np 编辑请求代理，Ctrl+U 清空后按 Enter 恢复环境代理\no 切换离线模式\n离线模式拒绝额度查询、模型测活和 RT 验证导入，也在 Token 需要刷新时拒绝切换\n\n诊断页\nr 重新诊断环境；↑ ↓ / PageUp / PageDown 滚动检查结果\n\n登录与切换\n已在官方客户端登录时，用 [ ] 选择目标，按 a 后直接回车保存。需要自定义别名时先输入再回车\n切换前请退出相关客户端；程序不会自动杀进程\nCLI 和桌面端可能共用原生凭据，目标不保证登录隔离\n邮箱旁的 [CLI] 和 [客户端] 标签标明各端实际使用的账号。凭据来源不一致时显示“冲突”");
        self.dialog = Some(Dialog::Info {
            title: "操作帮助".into(),
            body,
            scroll: 0,
        });
    }

    fn move_selection(&mut self, delta: i32) {
        let move_index = |current: usize, length: usize| -> usize {
            current
                .saturating_add_signed(delta as isize)
                .min(length.saturating_sub(1))
        };
        match self.page {
            Page::Accounts => {
                self.selected = move_index(self.selected, self.visible_accounts().len())
            }
            Page::Backups => {
                self.backup_selected = move_index(self.backup_selected, self.backups.len())
            }
            Page::Settings => {
                self.settings_scroll = self
                    .settings_scroll
                    .saturating_add_signed(delta.clamp(i16::MIN as i32, i16::MAX as i32) as i16)
            }
            Page::Diagnostics => {
                self.diagnostics_scroll = self
                    .diagnostics_scroll
                    .saturating_add_signed(delta.clamp(i16::MIN as i32, i16::MAX as i32) as i16)
            }
        }
    }

    fn clamp_selection(&mut self) {
        self.selected = self
            .selected
            .min(self.visible_accounts().len().saturating_sub(1));
        self.backup_selected = self
            .backup_selected
            .min(self.backups.len().saturating_sub(1));
    }
}

pub(super) fn format_time(timestamp: i64) -> String {
    if timestamp <= 0 {
        return "未知".into();
    }
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|value| {
            value
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "未知".into())
}
