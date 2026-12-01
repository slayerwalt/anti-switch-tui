use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState,
        Wrap,
    },
    Frame,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::model::{AccountSummary, DesktopMode, KeyringMode, Target, MAX_RT_IMPORT_BYTES};

use super::quota_view;

use super::app::{
    format_time, App, Dialog, Focus, InputKind, NoticeKind, Page, TextInput, ACCOUNT_KEYS,
};

struct Palette {
    background: Color,
    foreground: Color,
    accent: Color,
    dim: Color,
    error: Color,
    success: Color,
}

impl Palette {
    fn new() -> Self {
        if std::env::var_os("NO_COLOR").is_some() {
            return Self {
                background: Color::Reset,
                foreground: Color::Reset,
                accent: Color::Reset,
                dim: Color::Reset,
                error: Color::Reset,
                success: Color::Reset,
            };
        }
        Self {
            background: Color::Rgb(40, 42, 54),
            foreground: Color::Rgb(248, 248, 242),
            accent: Color::Rgb(139, 233, 253),
            dim: Color::Rgb(98, 114, 164),
            error: Color::Rgb(255, 85, 85),
            success: Color::Rgb(80, 250, 123),
        }
    }
    fn normal(&self) -> Style {
        Style::default().fg(self.foreground).bg(self.background)
    }
    fn selected(&self) -> Style {
        if self.accent == Color::Reset {
            self.normal().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
                .fg(self.background)
                .bg(self.accent)
                .add_modifier(Modifier::BOLD)
        }
    }
}

pub(super) fn draw(frame: &mut Frame<'_>, app: &App, tick: usize) {
    let palette = Palette::new();
    let area = frame.area();
    frame.render_widget(Block::default().style(palette.normal()), area);
    if !usable_size(area) {
        frame.render_widget(
            Paragraph::new("anti-switch\n请将终端扩大至至少 30×9\nq 退出")
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(2),
            Constraint::Length(2),
            Constraint::Length(1),
        ])
        .split(area);
    header(frame, app, root[0], &palette);
    if root[1].width >= 70 {
        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(16), Constraint::Min(0)])
            .split(root[1]);
        nav(frame, app, body[0], &palette);
        content(frame, app, body[1], &palette);
    } else if app.focus == Focus::Nav {
        nav(frame, app, root[1], &palette);
    } else {
        content(frame, app, root[1], &palette);
    }
    status(frame, app, root[2], &palette, tick);
    let footer = if app.focus == Focus::Nav {
        "↑↓ 选择  Enter 打开  Tab 返回  ? 帮助  q 退出"
    } else {
        "Tab 菜单  [ ] 目标  / 过滤  ! 结果  ? 帮助  q 退出"
    };
    frame.render_widget(
        Paragraph::new(footer).style(Style::default().fg(palette.dim)),
        root[3],
    );
    if let Some(dialog) = &app.dialog {
        overlay(frame, dialog, area, &palette);
    }
}

pub(super) fn usable_size(area: Rect) -> bool {
    area.width >= 30 && area.height >= 9
}

fn header(frame: &mut Frame<'_>, app: &App, area: Rect, palette: &Palette) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.dim));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut line = vec![Span::styled(
        " anti-switch ",
        Style::default().add_modifier(Modifier::BOLD),
    )];
    if inner.width >= 50 {
        line.push(Span::raw(" 目标 "));
        for target in [Target::Cli, Target::Desktop, Target::Both] {
            let style = if target == app.target {
                palette.selected()
            } else {
                Style::default().fg(palette.dim)
            };
            line.push(Span::styled(format!(" {} ", target.label()), style));
            line.push(Span::raw(" "));
        }
    } else {
        line.push(Span::styled(
            format!("· {}", app.target.label()),
            Style::default().fg(palette.accent),
        ));
    }
    if app.offline {
        line.push(Span::styled(" 离线", Style::default().fg(palette.accent)));
    }
    frame.render_widget(Paragraph::new(Line::from(line)), inner);
}

fn nav(frame: &mut Frame<'_>, app: &App, area: Rect, palette: &Palette) {
    let color = if app.focus == Focus::Nav {
        palette.accent
    } else {
        palette.dim
    };
    let items = ["账号", "备份", "设置", "诊断", "退出"]
        .into_iter()
        .map(ListItem::new)
        .collect::<Vec<_>>();
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" 菜单 ")
                .border_style(Style::default().fg(color)),
        )
        .highlight_style(palette.selected())
        .highlight_symbol("› ");
    let mut state = ListState::default();
    state.select(Some(app.nav_index));
    frame.render_stateful_widget(list, area, &mut state);
}

fn content(frame: &mut Frame<'_>, app: &App, area: Rect, palette: &Palette) {
    let title = match app.page {
        Page::Accounts => format!(" 账号 · {} ", app.accounts.len()),
        Page::Backups => " 切换备份 ".into(),
        Page::Settings => " 设置 ".into(),
        Page::Diagnostics => " 环境诊断 ".into(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(Style::default().fg(if app.focus == Focus::Content {
            palette.accent
        } else {
            palette.dim
        }));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    match app.page {
        Page::Accounts => accounts(frame, app, inner, palette),
        Page::Backups => backups(frame, app, inner, palette),
        Page::Settings => settings(frame, app, inner, palette),
        Page::Diagnostics => diagnostics(frame, app, inner, palette),
    }
}

fn key_bar(frame: &mut Frame<'_>, items: &[(&str, &str)], area: Rect, palette: &Palette) {
    let mut spans = Vec::new();
    let mut used = 0;
    for (key, label) in items {
        let item = format!(" {key} {label} ");
        let width = item.width();
        if used + width > area.width as usize {
            if used + 7 <= area.width as usize {
                spans.push(Span::styled(" ? 更多", Style::default().fg(palette.dim)));
            }
            break;
        }
        spans.push(Span::styled(item, Style::default().fg(palette.accent)));
        used += width;
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn accounts(frame: &mut Frame<'_>, app: &App, area: Rect, palette: &Palette) {
    let filtering = app.filtering || !app.filter.value.is_empty();
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(if filtering { 3 } else { 0 }),
            Constraint::Min(0),
        ])
        .split(area);
    let keys = ACCOUNT_KEYS
        .iter()
        .map(|(_, key, label, _)| (*key, *label))
        .collect::<Vec<_>>();
    key_bar(frame, &keys, sections[0], palette);
    if filtering {
        let block = Block::default()
            .borders(Borders::ALL)
            .title(" 过滤 ")
            .border_style(Style::default().fg(if app.filtering {
                palette.accent
            } else {
                palette.dim
            }));
        let input_area = block.inner(sections[1]);
        frame.render_widget(block, sections[1]);
        render_input(frame, &app.filter, input_area, app.filtering);
    }
    let body = sections[2];
    if !app.loaded {
        frame.render_widget(
            Paragraph::new("\n 正在读取账号列表…").style(Style::default().fg(palette.dim)),
            body,
        );
        return;
    }
    if app.accounts_error.is_some() {
        frame.render_widget(
            Paragraph::new("\n 账号库无法读取\n\n 按 ! 查看错误详情；修复后按 r 重试。")
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(palette.error)),
            body,
        );
        return;
    }
    let visible = app.visible_accounts();
    if visible.is_empty() {
        let empty = if app.accounts.is_empty() {
            "\n 还没有保存的账号\n\n 按 i 粘贴 RT 导入，或在官方客户端登录后按 a 保存。\n 导入后可查看 Gemini 4 额度，按 Enter 查看可用模型。"
        } else {
            "\n 没有匹配的账号\n\n 按 / 修改过滤条件，或按 Esc 清除。"
        };
        frame.render_widget(
            Paragraph::new(empty)
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(palette.dim)),
            body,
        );
        return;
    }
    account_list(frame, app, &visible, body, palette);
}

fn account_email(account: &AccountSummary) -> String {
    if account.email.is_empty() {
        "未记录邮箱".into()
    } else {
        safe(&account.email)
    }
}

fn account_list(
    frame: &mut Frame<'_>,
    app: &App,
    accounts: &[&AccountSummary],
    area: Rect,
    palette: &Palette,
) {
    let heading = Style::default()
        .fg(palette.dim)
        .add_modifier(Modifier::BOLD);
    let mut state = TableState::default();
    if area.width < 52 || area.height < 3 {
        let rows = accounts
            .iter()
            .map(|account| Row::new([account_email(account), current_flags(app, &account.name)]));
        let mut table = Table::new(rows, [Constraint::Min(10), Constraint::Length(4)])
            .highlight_symbol("› ")
            .row_highlight_style(palette.selected());
        if area.height > 1 {
            table = table.header(Row::new(["邮箱", "C/D"]).style(heading));
        }
        state.select(Some(app.selected));
        frame.render_stateful_widget(table, area, &mut state);
        return;
    }

    // Reserve two cells each for the selection marker and the gap between columns.
    let available = area.width - 4;
    let info_width = (available / 3).clamp(24, 44);
    let quota_width = available - info_width;
    let height = usize::from(area.height - 1);
    // Each card has at least four identity/status lines unless the viewport is shorter.
    // Only build quota graphics for accounts near the selection that could fit on screen.
    let window = height.div_ceil(height.min(4));
    let first = app.selected.saturating_sub(window - 1);
    let rows = accounts
        .iter()
        .skip(first)
        .take(2 * window - 1)
        .map(|account| {
            let info = account_info(app, account, usize::from(info_width), height, palette);
            let quotas = quota_lines(account, usize::from(quota_width), height, palette);
            let row_height = info.len().max(quotas.len()).min(height);
            Row::new([Cell::from(info), Cell::from(quotas)])
                .height(row_height as u16)
                .bottom_margin(u16::from(row_height < height))
        });
    let selected = if palette.background == Color::Reset {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().bg(Color::Rgb(52, 55, 70))
    };
    let table = Table::new(
        rows,
        [
            Constraint::Length(info_width),
            Constraint::Length(quota_width),
        ],
    )
    .header(Row::new(["邮箱", "Gemini 4 剩余额度"]).style(heading))
    .highlight_symbol("› ")
    .row_highlight_style(selected)
    .column_spacing(2);
    state.select(Some(app.selected - first));
    frame.render_stateful_widget(table, area, &mut state);
}

fn account_info(
    app: &App,
    account: &AccountSummary,
    width: usize,
    height: usize,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let marker = |target| match app.marker(&account.name, target) {
        "" => "—",
        value => value,
    };
    let email_style = Style::default()
        .fg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let mut lines = vec![
        Line::styled(fit(&account_email(account), width), email_style),
        Line::raw(format!(
            "CLI {}  客户端 {}",
            marker(Target::Cli),
            marker(Target::Desktop)
        )),
    ];
    let query = format!("上次查询 {}", quota_label(account));
    let checked = account
        .check
        .as_ref()
        .map(|check| format_time(check.checked_at));
    let dim = Style::default().fg(palette.dim);
    match checked {
        Some(time) if query.width() + 2 + time.width() <= width => {
            lines.push(Line::from(vec![
                Span::raw(query),
                Span::styled(format!("  {time}"), dim),
            ]));
        }
        Some(time) if height >= 5 => {
            lines.push(Line::raw(query));
            lines.push(Line::styled(time, dim));
        }
        _ => lines.push(Line::raw(query)),
    }
    lines.push(Line::raw(format!("上次实测 {}", probe_label(account))));
    lines
}

fn current_flags(app: &App, name: &str) -> String {
    let flag = |target, letter| match app.marker(name, target) {
        "当前" => format!("{letter}"),
        "冲突" => format!("{letter}!"),
        "未知" => format!("{letter}?"),
        _ => String::new(),
    };
    format!("{}{}", flag(Target::Cli, 'C'), flag(Target::Desktop, 'D'))
}

fn quota_lines(
    account: &AccountSummary,
    width: usize,
    height: usize,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let muted = Style::default().fg(palette.dim);
    let Some(check) = &account.check else {
        return vec![Line::styled("尚未查询 · 按 u 刷新", muted)];
    };
    let models = quota_view::models(check);
    let total = models.len();
    if total == 0 {
        let message = if check.quota_label() == "查询失败" {
            "上次查询失败"
        } else if check.models.is_empty() {
            "上游未返回模型额度"
        } else {
            "未发现 Gemini 4 模型"
        };
        return vec![Line::styled(message, muted)];
    }

    let columns = if width >= 70 { 2 } else { 1 };
    let capacity = columns * (height / 2).min(3);
    let shown = models.take(capacity).collect::<Vec<_>>();
    let mut lines = Vec::new();
    for pair in shown.chunks(columns) {
        let tile = if let [left, right] = pair {
            let left_width = (width - 2) / 2;
            let [mut title, mut track] = quota_tile(left, left_width, palette);
            let [right_title, right_track] = quota_tile(right, width - 2 - left_width, palette);
            title.push_span("  ");
            title.spans.extend(right_title.spans);
            track.push_span("  ");
            track.spans.extend(right_track.spans);
            [title, track]
        } else {
            quota_tile(&pair[0], width, palette)
        };
        lines.extend(tile);
    }
    if lines.len() < height {
        if total > shown.len() {
            lines.push(Line::styled(
                format!("另有 {} 款", total - shown.len()),
                muted,
            ));
        } else if shown.iter().any(quota_view::DisplayGroup::has_differences) {
            lines.push(Line::styled("条取最低 · ? 部分未知", muted));
        }
    }
    lines
}

fn quota_tile(
    model: &quota_view::DisplayGroup,
    width: usize,
    palette: &Palette,
) -> [Line<'static>; 2] {
    let value = model.preview_value();
    let available = width.saturating_sub(value.width());
    let reset = [model.reset(false), model.reset(true)]
        .into_iter()
        .map(|time| format!("重置 {time}  "))
        .find(|time| time.width() + model.short.width() < available)
        .unwrap_or_default();
    let name = fit(&model.short, available.saturating_sub(reset.width() + 1));
    let gap = available.saturating_sub(name.width() + reset.width());
    let muted = Style::default().fg(palette.dim);
    let known = Style::default().fg(palette.success);
    let title = Line::from(vec![
        Span::styled(name, Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(gap)),
        Span::styled(reset, muted),
        Span::styled(
            value,
            if model.minimum.is_some() {
                known
            } else {
                muted
            },
        ),
    ]);
    let track = match model.minimum {
        Some(fraction) => {
            let filled = (fraction * width as f64).floor() as usize;
            Line::from(vec![
                Span::styled("━".repeat(filled), known),
                Span::styled("┄".repeat(width - filled), muted),
            ])
        }
        None => {
            let left = (width - 1) / 2;
            Line::styled(
                format!("{}?{}", "┄".repeat(left), "┄".repeat(width - left - 1)),
                muted,
            )
        }
    };
    [title, track]
}

fn quota_label(account: &AccountSummary) -> &str {
    account
        .check
        .as_ref()
        .map_or("未查询", |check| check.quota_label())
}

fn probe_label(account: &AccountSummary) -> &str {
    account
        .check
        .as_ref()
        .and_then(|check| check.probe.as_ref())
        .map_or("未检测", |probe| probe.status.label())
}

fn backups(frame: &mut Frame<'_>, app: &App, area: Rect, palette: &Palette) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    key_bar(frame, &[("Enter", "恢复"), ("r", "刷新")], rows[0], palette);
    if app.backups.is_empty() {
        frame.render_widget(
            Paragraph::new("\n 暂无切换备份。执行切换时会自动保存恢复材料。")
                .wrap(Wrap { trim: false }),
            rows[1],
        );
        return;
    }
    let wide = area.width >= 70;
    let table_rows = app.backups.iter().map(|backup| {
        let mut cells = vec![
            Cell::from(safe(&backup.id)),
            Cell::from(safe(&backup.status)),
        ];
        if wide {
            cells.push(Cell::from(format_time(backup.created_at)));
        }
        Row::new(cells)
    });
    let (headers, widths) = if wide {
        (
            vec!["备份", "状态", "时间"],
            vec![
                Constraint::Min(18),
                Constraint::Length(14),
                Constraint::Length(18),
            ],
        )
    } else {
        (
            vec!["备份", "状态"],
            vec![Constraint::Min(12), Constraint::Length(12)],
        )
    };
    let table = Table::new(table_rows, widths)
        .header(Row::new(headers).style(Style::default().fg(palette.dim)))
        .row_highlight_style(palette.selected())
        .highlight_symbol("› ")
        .column_spacing(1);
    let mut state = TableState::default();
    state.select(Some(app.backup_selected));
    frame.render_stateful_widget(table, rows[1], &mut state);
}

fn settings(frame: &mut Frame<'_>, app: &App, area: Rect, palette: &Palette) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    key_bar(
        frame,
        &[("p", "请求代理"), ("o", "离线模式")],
        rows[0],
        palette,
    );
    let keyring = match app.config.keyring {
        KeyringMode::Auto => "自动",
        KeyringMode::Required => "必须可用",
        KeyringMode::Off => "关闭（仅文件）",
    };
    let desktop = match app.config.desktop_mode {
        DesktopMode::Auto => "自动探测",
        DesktopMode::Sqlite => "SQLite 客户端",
        DesktopMode::Native => "原生凭据",
    };
    let proxy = match &app.proxy {
        Some(Ok(proxy)) => proxy.to_string(),
        Some(Err(_)) => "读取失败，按 p 重新设置".into(),
        None => "正在读取…".into(),
    };
    let lines = vec![
        Line::raw(format!("请求代理：{proxy}")),
        Line::raw(format!(
            "离线模式：{}",
            if app.offline { "开启" } else { "关闭" }
        )),
        Line::raw(format!("钥匙环：{keyring}")),
        Line::raw(format!("客户端模式：{desktop}")),
        Line::raw(format!(
            "账号目录：{}",
            safe(&app.config.data_dir.display().to_string())
        )),
        Line::raw(format!(
            "原生凭据：{}",
            safe(&app.config.gemini_dir.display().to_string())
        )),
        Line::raw(format!(
            "配置目录：{}",
            safe(&app.config.config_dir.display().to_string())
        )),
        Line::raw(format!(
            "指定数据库：{}",
            app.config
                .db_path
                .as_ref()
                .map(|path| safe(&path.display().to_string()))
                .unwrap_or_else(|| "自动探测".into())
        )),
    ];
    let content = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((app.settings_scroll, 0));
    frame.render_widget(content, rows[1]);
}

fn diagnostics(frame: &mut Frame<'_>, app: &App, area: Rect, palette: &Palette) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    key_bar(frame, &[("r", "重新诊断")], rows[0], palette);
    let mut lines = Vec::new();
    if app.checks.is_empty() {
        lines.push(Line::raw("尚未取得诊断结果，按 r 重新诊断。"));
    }
    for check in &app.checks {
        lines.push(Line::styled(
            format!("{} {}", if check.ok { "✓" } else { "!" }, safe(&check.name)),
            Style::default().fg(if check.ok {
                palette.success
            } else {
                palette.error
            }),
        ));
        lines.push(Line::raw(format!("  {}", safe(&check.detail))));
    }
    if let Some(error) = &app.current_error {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            safe(error),
            Style::default().fg(palette.error),
        ));
    }
    let content = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((app.diagnostics_scroll, 0));
    frame.render_widget(content, rows[1]);
}

fn status(frame: &mut Frame<'_>, app: &App, area: Rect, palette: &Palette, tick: usize) {
    let (color, text) = if app.quit_after_operation {
        (
            palette.accent,
            "正在完成写入与校验，收尾后退出…".to_string(),
        )
    } else if let Some(busy) = &app.busy {
        (
            palette.accent,
            format!("{} {}…", ["·", "•", "●", "•"][tick % 4], busy.label),
        )
    } else {
        let color = match app.notice.kind {
            NoticeKind::Info => palette.dim,
            NoticeKind::Success => palette.success,
            NoticeKind::Error => palette.error,
        };
        let text = safe(&app.notice.text);
        let first = text.lines().next().unwrap_or_default();
        (
            color,
            if text.lines().count() > 1 {
                format!("{first}  [! 查看详情]")
            } else {
                first.to_string()
            },
        )
    };
    frame.render_widget(
        Paragraph::new(text)
            .style(Style::default().fg(color))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn overlay(frame: &mut Frame<'_>, dialog: &Dialog, area: Rect, palette: &Palette) {
    let (title, desired_height) = match dialog {
        Dialog::Input { kind, .. } => (
            kind.title().to_string(),
            if matches!(
                kind,
                InputKind::ImportRt | InputKind::Proxy | InputKind::Probe { .. }
            ) {
                12
            } else {
                10
            },
        ),
        Dialog::Confirm { title, .. } => (title.clone(), 10),
        Dialog::Info { title, .. } => (title.clone(), 24),
    };
    let window = centered(82, desired_height, area);
    frame.render_widget(Clear, window);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {} ", safe(&title)))
        .border_style(Style::default().fg(palette.accent))
        .style(palette.normal());
    let inner = block.inner(window);
    frame.render_widget(block, window);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    match dialog {
        Dialog::Input {
            kind,
            input,
            replace,
        } => {
            let parts = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Length(3),
                    Constraint::Min(0),
                    Constraint::Length(1),
                ])
                .split(inner);
            frame.render_widget(Paragraph::new(kind.label()), parts[0]);
            let input_block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(palette.dim));
            let input_area = input_block.inner(parts[1]);
            frame.render_widget(input_block, parts[1]);
            render_input(frame, input, input_area, true);
            if let Some(error) = input.error {
                frame.render_widget(
                    Paragraph::new(format!("{error}\nCtrl+U 清空后重试，或 Esc 取消。"))
                        .wrap(Wrap { trim: false })
                        .style(Style::default().fg(palette.error)),
                    parts[2],
                );
            } else if matches!(kind, InputKind::Proxy) {
                frame.render_widget(
                    Paragraph::new("例如 http://127.0.0.1:7890\n支持 HTTP、HTTPS、SOCKS5 和 SOCKS5H。\nCtrl+U 清空，保存后跟随环境代理。")
                        .wrap(Wrap { trim: false })
                        .style(Style::default().fg(palette.dim)),
                    parts[2],
                );
            } else if matches!(kind, InputKind::ImportRt) {
                frame.render_widget(
                    Paragraph::new(format!(
                        "空格/换行分隔；重复账号自动更新。\n已输入 {} 字节（最多 {} KiB）。\n验证需要联网；输入不会回显。",
                        input.value.len(), MAX_RT_IMPORT_BYTES / 1024
                    ))
                    .wrap(Wrap { trim: false })
                    .style(Style::default().fg(palette.dim)),
                    parts[2],
                );
            } else if let InputKind::Probe { name } = kind {
                frame.render_widget(
                    Paragraph::new(format!("账号：{}\n提交后会发送一次最小真实模型请求，可能消耗额度。\n模型 ID 可编辑；Esc 取消不会发送请求。", safe(name)))
                        .wrap(Wrap { trim: false })
                        .style(Style::default().fg(palette.dim)),
                    parts[2],
                );
            } else if kind.may_replace() {
                frame.render_widget(
                    Paragraph::new(format!(
                        "F2 覆盖同名账号：[{}]",
                        if *replace { "开启" } else { "关闭" }
                    ))
                    .style(Style::default().fg(palette.dim)),
                    parts[2],
                );
            }
            frame.render_widget(
                Paragraph::new(if matches!(kind, InputKind::Probe { .. }) {
                    "Enter 发送一次请求  Esc 取消"
                } else if matches!(kind, InputKind::Proxy) {
                    "Enter 保存  Esc 取消"
                } else {
                    "Enter 提交  Esc 取消"
                })
                .style(Style::default().fg(palette.accent)),
                parts[3],
            );
        }
        Dialog::Confirm { body, .. } => {
            let parts = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(0), Constraint::Length(1)])
                .split(inner);
            frame.render_widget(
                Paragraph::new(safe(body)).wrap(Wrap { trim: false }),
                parts[0],
            );
            frame.render_widget(
                Paragraph::new("Enter / y 确认  Esc / n 取消")
                    .style(Style::default().fg(palette.accent)),
                parts[1],
            );
        }
        Dialog::Info { body, scroll, .. } => {
            let parts = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(0), Constraint::Length(1)])
                .split(inner);
            let lines = detail_lines(body, parts[0].width);
            let top = (*scroll).min(lines.len().saturating_sub(usize::from(parts[0].height)));
            let visible = lines
                .into_iter()
                .skip(top)
                .take(usize::from(parts[0].height))
                .map(Line::raw)
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(visible), parts[0]);
            frame.render_widget(
                Paragraph::new("↑↓ 滚动  Enter / Esc 返回")
                    .style(Style::default().fg(palette.accent)),
                parts[1],
            );
        }
    }
}

// Detail snapshots can contain a complete model directory. Preserve every
// sanitized line and scroll the rendered rows, rather than truncating the
// result or estimating Unicode wrapping before Paragraph wraps it again.
fn detail_lines(value: &str, width: u16) -> Vec<String> {
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for character in value
        .chars()
        .filter(|character| !character.is_control() || *character == '\n')
    {
        if character == '\n' {
            lines.push(std::mem::take(&mut line));
            used = 0;
            continue;
        }
        let size = character.width().unwrap_or(0);
        if used > 0 && used + size > width {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        line.push(character);
        used += size;
    }
    lines.push(line);
    lines
}

fn render_input(frame: &mut Frame<'_>, input: &TextInput, area: Rect, cursor: bool) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (value, offset) = visible_input(input, area.width as usize);
    frame.render_widget(Paragraph::new(value), area);
    if cursor {
        frame.set_cursor_position((area.x + offset as u16, area.y));
    }
}

fn visible_input(input: &TextInput, width: usize) -> (String, usize) {
    if width == 0 {
        return (String::new(), 0);
    }
    if input.masked() {
        let preceding = input.value[..input.cursor].chars().count();
        let following = input.value[input.cursor..].chars().count();
        let cursor = preceding.min(width - 1);
        let count = cursor + following.min(width - cursor);
        return ("*".repeat(count), cursor);
    }
    let mut start = input.cursor;
    let mut cursor_width = 0;
    for (offset, character) in input.value[..input.cursor].char_indices().rev() {
        let size = character.width().unwrap_or(0);
        if cursor_width + size >= width {
            break;
        }
        cursor_width += size;
        start = offset;
    }
    let mut result = String::new();
    let mut used = 0;
    for character in input.value[start..].chars() {
        let size = character.width().unwrap_or(0);
        if used + size > width {
            break;
        }
        result.push(character);
        used += size;
    }
    (result, cursor_width.min(width - 1))
}

fn centered(width: u16, height: u16, area: Rect) -> Rect {
    let width = width
        .min(area.width.saturating_sub(2).max(1))
        .min(area.width);
    let height = height
        .min(area.height.saturating_sub(2).max(1))
        .min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

fn fit(value: &str, width: usize) -> String {
    if value.width() <= width {
        return value.into();
    }
    if width == 0 {
        return String::new();
    }
    let mut result = String::new();
    let mut used = 0;
    for character in value.chars() {
        let size = character.width().unwrap_or(0);
        if used + size > width.saturating_sub(1) {
            break;
        }
        result.push(character);
        used += size;
    }
    result.push('…');
    result
}

pub(super) fn safe(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control() || *character == '\n')
        .take(16_384)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_input_viewport_keeps_cursor_inside_the_field() {
        let mut input = TextInput::from("项目中文名称账号".into());
        for width in [1, 2, 3, 7, 20] {
            let (text, cursor) = visible_input(&input, width);
            assert!(text.width() <= width);
            assert!(cursor < width);
        }
        input.cursor = "项目".len();
        let (_, cursor) = visible_input(&input, 6);
        assert_eq!(cursor, 4);
    }

    #[test]
    fn terminal_control_sequences_cannot_escape_into_rendered_text() {
        assert_eq!(safe("name\x1b[31m\x00\r\nnext"), "name[31m\nnext");
    }

    #[test]
    fn complete_detail_wrapping_preserves_chinese_and_removes_terminal_controls() {
        let original = "中文模型额度：未知。\n".repeat(2000) + "目录末尾\x1b[31m";
        let lines = detail_lines(&original, 17);
        assert!(lines.iter().all(|line| line.width() <= 17));
        let joined = lines.join("");
        assert!(joined.ends_with("目录末尾[31m"));
        assert!(!joined.contains('\x1b'));
        assert_eq!(joined.matches("中文模型额度：未知。").count(), 2000);
    }

    #[test]
    fn quota_preview_counts_depth_groups_and_keeps_other_models_hidden() {
        use crate::quota::{AccountCheck, ModelQuota};
        let models = [
            ("gemini-4-carbon-high", "Gemini 4 Carbon (High)", 0.42),
            ("gemini-4-carbon-low", "Gemini 4 Carbon (Low)", 0.42),
            ("gemini-4-carbon", "Gemini 4 Carbon", 0.42),
            ("gemini-4-argon", "Gemini 4 Argon", 0.57),
            ("gemini-4-hydrogen", "Gemini 4 氢模型", 0.68),
            ("gemini-4-helium", "Gemini 4 氦模型", 0.79),
            ("claude-fixture", "Claude fixture", 0.73),
        ]
        .into_iter()
        .map(|(id, display_name, value)| ModelQuota {
            id: id.into(),
            display_name: display_name.into(),
            remaining_fraction: Some(value),
            ..Default::default()
        })
        .collect();
        let account = AccountSummary {
            name: "合成账号".into(),
            email: "fixture@example.test".into(),
            saved_at: 0,
            expires_at: 0,
            check: Some(AccountCheck {
                models,
                ..Default::default()
            }),
        };
        for width in [24, 56, 70, 100] {
            let lines = quota_lines(&account, width, 8, &Palette::new());
            let screen = lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(screen.matches("Carbon").count(), 1, "{screen}");
            assert_eq!(screen.matches("42.0%").count(), 1, "{screen}");
            assert!(screen.contains("Argon") && screen.contains("氢模型"));
            assert!(!screen.contains("(High)") && !screen.contains("(Low)"));
            assert!(!screen.contains("Claude") && !screen.contains("73.0%"));
            assert!(lines.iter().all(|line| line.width() <= width), "{screen}");
            let tile_width = if width >= 70 { (width - 2) / 2 } else { width };
            let filled = tile_width * 42 / 100;
            let track = format!("{}{}", "━".repeat(filled), "┄".repeat(tile_width - filled));
            assert!(lines[1].to_string().starts_with(&track));
            if width >= 70 {
                assert!(lines[0].to_string().contains("Argon") && screen.contains("氦模型"));
            } else {
                assert!(screen.contains("另有 1 款"), "{screen}");
            }
        }
    }
}
