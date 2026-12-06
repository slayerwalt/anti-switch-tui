use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{backend::TestBackend, buffer::Buffer, style::Color, Terminal};
use unicode_width::UnicodeWidthStr;

use crate::model::{
    AccountSummary, AppConfig, BackupInfo, CurrentAccount, DesktopMode, KeyringMode, SwitchOptions,
    Target,
};

use super::{
    app::{App, Dialog, Focus, InputKind, Page, TextInput, ACCOUNT_KEYS},
    render,
    worker::{Command, Completion, Snapshot},
};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn config() -> AppConfig {
    // These paths are render-only fixtures and are never opened by App.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("temp/tui-fixture");
    AppConfig {
        data_dir: root.join("store"),
        gemini_dir: root.join("gemini"),
        config_dir: root.join("config"),
        db_path: None,
        keyring: KeyringMode::Off,
        desktop_mode: DesktopMode::Native,
    }
}

fn account(name: &str, email: &str) -> AccountSummary {
    AccountSummary {
        name: name.into(),
        email: email.into(),
        expires_at: 2_000_000_000,
        saved_at: 1_700_000_000,
        check: None,
    }
}

fn app() -> App {
    let mut app = App::new(config(), Target::Cli);
    app.loaded = true;
    app.accounts = vec![
        account("个人", "personal@example.test"),
        account("work", "work@example.test"),
    ];
    app.current = vec![CurrentAccount {
        source: "原生文件".into(),
        target: Target::Both,
        name: Some("个人".into()),
        email: "personal@example.test".into(),
    }];
    app
}

fn rendered(app: &App, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| render::draw(frame, app, 0)).unwrap();
    terminal.backend().buffer().clone()
}

fn buffer_text(buffer: &Buffer) -> String {
    let mut output = String::new();
    for y in 0..buffer.area.height {
        let mut x = 0;
        while x < buffer.area.width {
            let symbol = buffer[(x, y)].symbol();
            output.push_str(symbol);
            // Wide glyphs occupy the following cells; those continuation
            // cells are not actual spaces. Preserve all real padding cells.
            x += symbol.width().max(1).min(u16::MAX as usize) as u16;
        }
        output.push('\n');
    }
    output
}

fn text(app: &App, width: u16, height: u16) -> String {
    buffer_text(&rendered(app, width, height))
}

#[test]
fn normal_screen_has_targets_navigation_accounts_and_context_keys() {
    let screen = text(&app(), 120, 28);
    for visible in [
        "anti-switch",
        "CLI",
        "桌面客户端",
        "两者",
        "菜单",
        "备份",
        "设置",
        "诊断",
        "邮箱",
        "personal@example.test",
        "[CLI] [客户端]",
        "Enter",
        "切换",
        "帮助",
    ] {
        assert!(screen.contains(visible), "界面缺少：{visible}\n{screen}");
    }
    assert!(!screen.contains("设置 / 诊断"));
}

#[test]
fn login_badges_follow_each_target_and_keep_their_color_on_the_selected_row() {
    let mut app = app();
    app.current[0].target = Target::Cli;
    app.current.push(CurrentAccount {
        source: "模拟客户端".into(),
        target: Target::Desktop,
        name: Some("work".into()),
        email: "work@example.test".into(),
    });
    for (width, height) in [(180, 28), (40, 28), (70, 13)] {
        for selected in [0, 1] {
            app.selected = selected;
            app.target = if selected == 0 {
                Target::Desktop
            } else {
                Target::Cli
            };
            let buffer = rendered(&app, width, height);
            let screen = buffer_text(&buffer);
            let badge_bg = |email: &str, tag: &str| {
                let (y, row) = screen
                    .lines()
                    .enumerate()
                    .find(|(_, row)| row.contains(email))
                    .unwrap_or_else(|| panic!("未显示 {email}（{width}×{height}）\n{screen}"));
                assert_eq!(screen.matches(tag).count(), 1, "{screen}");
                let x = row[..row.find(tag).expect("标签应在对应邮箱旁")].width() as u16;
                let cell = &buffer[(x, y as u16)];
                if std::env::var_os("NO_COLOR").is_some() {
                    assert_eq!(cell.bg, Color::Reset);
                } else {
                    let email_x = row[..row.find(email).unwrap()].width() as u16;
                    assert_ne!(cell.bg, buffer[(email_x, y as u16)].bg);
                    assert_ne!(cell.bg, cell.fg);
                }
                cell.bg
            };
            let cli = badge_bg("personal@example.test", "[CLI]");
            let desktop = badge_bg("work@example.test", "[客户端]");
            if std::env::var_os("NO_COLOR").is_none() {
                assert_ne!(cli, desktop);
            }
        }
    }
}

#[test]
fn shared_login_shows_both_badges_and_conflicts_or_read_errors_do_not_claim_ownership() {
    let mut app = app();
    let screen = text(&app, 180, 28);
    assert!(screen.contains("personal@example.test [CLI] [客户端]"));
    let inactive = screen
        .lines()
        .find(|line| line.contains("work@example.test"))
        .unwrap();
    assert!(!inactive.contains("CLI") && !inactive.contains("客户端"));
    app.current.push(CurrentAccount {
        source: "模拟 CLI".into(),
        target: Target::Cli,
        name: Some("work".into()),
        email: "work@example.test".into(),
    });
    let conflict = text(&app, 180, 28);
    assert!(!conflict.contains("[CLI]"));
    assert_eq!(conflict.matches("CLI 冲突").count(), 2);
    assert_eq!(conflict.matches("[客户端]").count(), 1);
    app.current_error = Some("模拟读取失败".into());
    let unknown = text(&app, 180, 28);
    assert!(unknown.contains("登录状态未知"));
    assert!(!unknown.contains("[CLI]") && !unknown.contains("[客户端]"));
    app.current_error = None;
    app.current.clear();
    let no_login = text(&app, 180, 28);
    assert!(!no_login.contains("[CLI]") && !no_login.contains("[客户端]"));
    assert!(!no_login.contains("CLI —") && !no_login.contains("客户端 —"));
}

#[test]
fn narrow_and_tiny_terminals_never_panic() {
    for (width, height) in [(70, 20), (40, 14), (30, 9), (12, 6), (1, 1)] {
        let mut app = app();
        let mut check = account_quota_snapshot();
        for index in 0..12 {
            check.models.push(crate::quota::ModelQuota {
                id: format!("gemini-4-extra-{index}"),
                display_name: format!("Gemini 4 中文变体 {index}"),
                remaining_fraction: Some(0.1),
                ..Default::default()
            });
        }
        app.accounts[0].check = Some(check);
        for page in [
            Page::Accounts,
            Page::Backups,
            Page::Settings,
            Page::Diagnostics,
        ] {
            app.page = page;
            text(&app, width, height);
        }
        app.page = Page::Accounts;
        app.on_key(key(KeyCode::Char('?')));
        text(&app, width, height);
        app.dialog = Some(Dialog::Input {
            kind: InputKind::Save,
            input: TextInput::from("一个很长的中文工作账号别名".into()),
            replace: true,
        });
        text(&app, width, height);
    }
}

#[test]
fn narrow_terminal_still_opens_navigation_and_changes_page() {
    let mut app = app();
    app.checks = vec![crate::model::CheckItem {
        name: "隔离诊断检查".into(),
        detail: "合成诊断结果".into(),
        ok: true,
    }];
    for (page, label, title) in [
        (Page::Backups, "备份", "切换备份"),
        (Page::Settings, "设置", "设置"),
        (Page::Diagnostics, "诊断", "环境诊断"),
    ] {
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Down));
        let menu = text(&app, 40, 14);
        assert!(menu.contains("菜单"));
        assert!(menu.contains(label));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.page, page);
        assert_eq!(app.focus, Focus::Content);
        assert!(!app.quit);
        let screen = text(&app, 40, 14);
        assert!(screen.contains(title));
        if page == Page::Settings {
            assert!(screen.contains("离线模式"));
            assert!(!screen.contains("隔离诊断检查"));
            assert!(app.on_key(key(KeyCode::Char('r'))).is_none());
        } else if page == Page::Diagnostics {
            assert!(screen.contains("隔离诊断检查"));
            assert!(!screen.contains("离线模式"));
            assert!(matches!(
                app.on_key(key(KeyCode::Char('r'))),
                Some(Command::Load)
            ));
            app.on_key(key(KeyCode::Down));
            assert_eq!(app.diagnostics_scroll, 1);
            assert_eq!(app.settings_scroll, 0);
        }
    }
    app.on_key(key(KeyCode::Tab));
    app.on_key(key(KeyCode::Down));
    app.on_key(key(KeyCode::Down));
    app.on_key(key(KeyCode::Enter));
    assert!(app.quit);
}

#[test]
fn filtering_is_case_insensitive_and_does_not_trigger_shortcuts() {
    let mut app = app();
    app.on_key(key(KeyCode::Char('/')));
    app.paste("WORK@EXAMPLE");
    assert_eq!(app.visible_accounts().len(), 1);
    assert_eq!(app.selected_account().unwrap().name, "work");
    app.on_key(key(KeyCode::Char('q')));
    assert!(!app.quit);
    assert_eq!(app.filter.value, "WORK@EXAMPLEq");
    app.on_key(key(KeyCode::Esc));
    assert!(app.filter.value.is_empty());
    assert_eq!(app.visible_accounts().len(), 2);
}

#[test]
fn opening_the_model_list_without_a_snapshot_is_read_only() {
    let mut app = app();
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
    let Dialog::Info { body, .. } = app.dialog.as_ref().unwrap() else {
        panic!("没有打开详情");
    };
    assert!(body.contains("尚无模型目录缓存"));
    for forbidden in ["refresh_token", "access_token", "id_token"] {
        assert!(!body.contains(forbidden));
    }
}

#[test]
fn switching_uses_selected_account_and_target_without_touching_the_store() {
    let mut app = app();
    app.on_key(key(KeyCode::Down));
    app.on_key(key(KeyCode::Char(']')));
    let Some(Command::Switch {
        name,
        target,
        options,
    }) = app.on_key(key(KeyCode::Char('s')))
    else {
        panic!("未生成切换操作");
    };
    assert_eq!(name, "work");
    assert_eq!(target, Target::Desktop);
    assert!(!options.allow_running);
    assert!(!options.dry_run);
    assert_eq!(app.marker("个人", Target::Cli), "当前");
}

#[test]
fn busy_write_rejects_duplicate_submission_and_waits_before_exit() {
    let mut app = app();
    let command = app.on_key(key(KeyCode::Char('s'))).unwrap();
    app.start(&command);
    assert!(app.on_key(key(KeyCode::Char('s'))).is_none());
    app.on_key(key(KeyCode::Char(']')));
    assert_eq!(app.target, Target::Cli);
    app.on_key(key(KeyCode::Char('q')));
    assert!(!app.quit);
    assert!(app.quit_after_operation);
    app.complete(Completion {
        proxy: None,
        result: Ok("已完成".into()),
        snapshot: Some(Snapshot::default()),
    });
    assert!(app.quit);
    assert!(app.exit_error.is_none());
}

#[test]
fn quitting_during_a_failed_write_preserves_failure_and_recovery_information() {
    let mut app = app();
    let command = app.on_key(key(KeyCode::Char('s'))).unwrap();
    app.start(&command);
    app.on_key(key(KeyCode::Char('q')));
    assert!(!app.quit);
    let failure = "切换失败：数据库写入被拒绝\n回滚失败：原生凭据无法恢复\n备份：20261124-recovery";
    app.complete(Completion {
        proxy: None,
        result: Err(failure.into()),
        snapshot: Some(Snapshot::default()),
    });
    assert!(app.quit);
    assert!(app.busy.is_none());
    assert!(app.dialog.is_none());
    assert_eq!(app.exit_error.as_deref(), Some(failure));

    let restored = std::cell::Cell::new(false);
    let error = super::finish_exit(app.exit_error, None, || {
        restored.set(true);
        Ok(())
    })
    .unwrap_err();
    assert!(restored.get());
    let message = format!("{error:#}");
    assert!(message.contains("数据库写入被拒绝"));
    assert!(message.contains("回滚失败"));
    assert!(message.contains("20261124-recovery"));
}

#[test]
fn ctrl_c_during_a_failed_write_also_returns_the_failure_after_cleanup() {
    let mut app = app();
    app.start(&Command::Restore {
        id: "backup-one".into(),
    });
    app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(!app.quit);
    app.complete(Completion {
        proxy: None,
        result: Err("恢复失败；备份 backup-one 已保留".into()),
        snapshot: Some(Snapshot::default()),
    });
    assert!(app.quit);
    let error = super::finish_exit(app.exit_error, None, || Ok(())).unwrap_err();
    assert!(error
        .to_string()
        .contains("恢复失败；备份 backup-one 已保留"));
}

#[test]
fn successful_write_followed_by_exit_remains_successful_after_terminal_restore() {
    let mut app = app();
    app.start(&Command::Remove {
        name: "work".into(),
    });
    app.request_quit();
    app.complete(Completion {
        proxy: None,
        result: Ok("删除完成".into()),
        snapshot: Some(Snapshot::default()),
    });
    assert!(app.quit);
    assert!(app.exit_error.is_none());
    let restored = std::cell::Cell::new(false);
    super::finish_exit(app.exit_error, None, || {
        restored.set(true);
        Ok(())
    })
    .unwrap();
    assert!(restored.get());
}

#[test]
fn terminal_cleanup_errors_do_not_hide_transaction_or_rollback_errors() {
    let error = super::finish_exit(
        Some("事务失败；回滚失败；备份 backup-two".into()),
        Some(anyhow::anyhow!("终端连接已断开")),
        || Err(anyhow::anyhow!("无法恢复 raw mode")),
    )
    .unwrap_err();
    let message = error.to_string();
    for expected in [
        "事务失败",
        "回滚失败",
        "backup-two",
        "终端连接已断开",
        "无法恢复 raw mode",
    ] {
        assert!(message.contains(expected));
    }
}

#[test]
fn exit_errors_keep_recovery_details_after_a_long_rollback_report() {
    let failure = format!("{}\n恢复材料：backup-at-the-end", "写入失败；".repeat(5000));
    let error = super::finish_exit(Some(failure), None, || Ok(())).unwrap_err();
    assert!(error.to_string().ends_with("恢复材料：backup-at-the-end"));
}

#[test]
fn a_read_only_load_can_be_quit_immediately() {
    let mut app = app();
    app.start(&Command::Load);
    app.request_quit();
    assert!(app.quit);
    assert!(!app.quit_after_operation);
}

#[test]
fn preview_keeps_the_previous_snapshot_without_follow_up_reads() {
    let mut app = app();
    let command = app.on_key(key(KeyCode::Char('p'))).unwrap();
    assert!(!command.mutates());
    app.start(&command);
    app.complete(Completion {
        proxy: None,
        result: Ok("仅预览，没有写入。".into()),
        snapshot: None,
    });
    assert_eq!(app.accounts.len(), 2);
    assert_eq!(app.marker("个人", Target::Cli), "当前");
    assert!(matches!(app.dialog, Some(Dialog::Info { .. })));
}

#[test]
fn failed_read_clears_current_markers_instead_of_showing_stale_success() {
    let mut app = app();
    app.complete(Completion {
        proxy: None,
        result: Err("读取失败".into()),
        snapshot: Some(Snapshot {
            accounts: vec![account("个人", "personal@example.test")],
            current_error: Some("钥匙环不可访问".into()),
            ..Snapshot::default()
        }),
    });
    assert_eq!(app.marker("个人", Target::Cli), "未知");
    assert!(!text(&app, 100, 25).contains("✓"));
}

#[test]
fn an_unreadable_account_store_is_not_presented_as_an_empty_store() {
    let mut app = app();
    app.complete(Completion {
        proxy: None,
        result: Ok("读取完成".into()),
        snapshot: Some(Snapshot {
            accounts_error: Some("账号库读取失败：JSON 格式错误".into()),
            ..Snapshot::default()
        }),
    });
    assert!(matches!(app.dialog, Some(Dialog::Info { .. })));
    app.on_key(key(KeyCode::Esc));
    let screen = text(&app, 100, 25);
    assert!(screen.contains("账号库无法读取"));
    assert!(!screen.contains("还没有保存的账号"));
}

#[test]
fn disagreeing_credential_sources_are_marked_as_conflicting() {
    let mut app = app();
    app.current.push(CurrentAccount {
        source: "CLI 专属文件".into(),
        target: Target::Cli,
        name: Some("work".into()),
        email: "work@example.test".into(),
    });
    assert_eq!(app.marker("个人", Target::Cli), "冲突");
    assert_eq!(app.marker("work", Target::Cli), "冲突");
    assert_eq!(app.marker("个人", Target::Desktop), "当前");
}

#[test]
fn a_foreign_unmanaged_source_does_not_mark_a_saved_account_as_current() {
    let mut app = app();
    app.current[0].name = None;
    assert_eq!(app.marker("个人", Target::Cli), "");
}

#[test]
fn deleting_requires_confirmation_and_escape_cancels() {
    let mut app = app();
    assert!(app.on_key(key(KeyCode::Char('d'))).is_none());
    assert!(matches!(app.dialog, Some(Dialog::Confirm { .. })));
    assert!(app.on_key(key(KeyCode::Esc)).is_none());
    assert!(app.dialog.is_none());
    app.on_key(key(KeyCode::Char('d')));
    let Some(Command::Remove { name }) = app.on_key(key(KeyCode::Enter)) else {
        panic!("没有确认删除");
    };
    assert_eq!(name, "个人");
}

#[test]
fn saving_accepts_an_empty_alias_for_the_selected_desktop_and_rename_still_requires_one() {
    let mut app = app();
    app.on_key(key(KeyCode::Char(']')));
    app.on_key(key(KeyCode::Char('A')));
    let dialog = text(&app, 100, 25);
    assert!(dialog.contains("账号别名（可留空）"));
    app.on_key(key(KeyCode::F(2)));
    let Some(Command::Save {
        name,
        target,
        replace,
    }) = app.on_key(key(KeyCode::Enter))
    else {
        panic!("空别名应直接提交保存");
    };
    assert!(name.is_empty());
    assert_eq!(target, Target::Desktop);
    assert!(!replace);

    app.on_key(key(KeyCode::Char('e')));
    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
    assert!(text(&app, 100, 25).contains("请先填写账号别名"));
}

#[test]
fn saving_replacement_requires_explicit_toggle_and_confirmation() {
    let mut app = app();
    app.on_key(key(KeyCode::Char('a')));
    app.paste("个人");
    app.on_key(key(KeyCode::F(2)));
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
    assert!(matches!(app.dialog, Some(Dialog::Confirm { .. })));
    let Some(Command::Save {
        name,
        target,
        replace,
    }) = app.on_key(key(KeyCode::Enter))
    else {
        panic!("没有保存操作");
    };
    assert_eq!(name, "个人");
    assert_eq!(target, Target::Cli);
    assert!(replace);
}

#[test]
fn pasted_account_names_are_single_line_and_control_characters_are_removed() {
    let mut app = app();
    app.on_key(key(KeyCode::Char('a')));
    app.paste("工作账号\r\n\x1b");
    let Some(Command::Save {
        name,
        target,
        replace,
    }) = app.on_key(key(KeyCode::Enter))
    else {
        panic!("没有保存操作");
    };
    assert_eq!(name, "工作账号");
    assert_eq!(target, Target::Cli);
    assert!(!replace);
}

#[test]
fn removed_file_transfer_keys_have_no_action_or_input_dialog() {
    let mut app = app();
    for page in [
        Page::Accounts,
        Page::Backups,
        Page::Settings,
        Page::Diagnostics,
    ] {
        app.page = page;
        app.focus = Focus::Content;
        for code in ['I', 'x', 'X'] {
            assert!(app.on_key(key(KeyCode::Char(code))).is_none());
            assert!(app.dialog.is_none());
            assert!(app.busy.is_none());
            assert!(!app.quit);
        }
    }
}

#[test]
fn backup_restore_requires_confirmation() {
    let mut app = app();
    app.page = Page::Backups;
    app.backups = vec![BackupInfo {
        id: "20261124-test".into(),
        created_at: 1_700_000_000,
        status: "complete".into(),
        target: "cli".into(),
    }];
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
    let Some(Dialog::Confirm { body, .. }) = &app.dialog else {
        panic!("未显示备份恢复确认");
    };
    assert!(body.contains("仅恢复此备份涉及的客户端凭据"));
    assert!(body.contains("本工具账号库保持不变"));
    assert!(!body.contains("凭据和账号库"));
    let Some(Command::Restore { id }) = app.on_key(key(KeyCode::Enter)) else {
        panic!("没有恢复操作");
    };
    assert_eq!(id, "20261124-test");
}

#[test]
fn unicode_text_editing_keeps_valid_boundaries() {
    let mut input = TextInput::from("我的账号".into());
    input.key(key(KeyCode::Left));
    input.key(key(KeyCode::Backspace));
    assert_eq!(input.value, "我的号");
    input.insert("测试");
    assert_eq!(input.value, "我的测试号");
    input.key(key(KeyCode::Home));
    input.key(key(KeyCode::Delete));
    assert_eq!(input.value, "的测试号");
    assert!(input.value.is_char_boundary(input.cursor));
}

#[test]
fn release_events_do_not_duplicate_actions() {
    let mut app = app();
    let mut event = key(KeyCode::Char('s'));
    event.kind = KeyEventKind::Release;
    assert!(app.on_key(event).is_none());
}

#[test]
fn control_modified_keys_do_not_accidentally_switch_accounts() {
    let mut app = app();
    let event = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert!(app.on_key(event).is_none());
    assert!(app.busy.is_none());
}

#[test]
fn empty_list_navigation_and_actions_are_safe() {
    let mut app = app();
    app.accounts.clear();
    for code in [
        KeyCode::Down,
        KeyCode::Up,
        KeyCode::PageDown,
        KeyCode::Enter,
        KeyCode::Char('s'),
        KeyCode::Char('d'),
        KeyCode::Char('e'),
    ] {
        assert!(app.on_key(key(code)).is_none());
    }
    assert_eq!(app.selected, 0);
    assert!(text(&app, 100, 25).contains("还没有保存的账号"));
}

#[test]
fn each_visible_account_key_has_a_unique_binding() {
    for (index, entry) in ACCOUNT_KEYS.iter().enumerate() {
        assert!(!entry.1.is_empty());
        assert!(!entry.2.is_empty());
        assert!(!ACCOUNT_KEYS[..index].iter().any(|old| old.0 == entry.0));
    }
}

#[test]
fn switching_never_updates_current_markers_optimistically() {
    let mut app = app();
    app.selected = 1;
    let command = app.on_key(key(KeyCode::Char('s'))).unwrap();
    app.start(&command);
    assert_eq!(app.marker("个人", Target::Cli), "当前");
    assert_eq!(app.marker("work", Target::Cli), "");
}

#[test]
fn help_is_contextual_and_can_be_scrolled_in_a_small_window() {
    let mut app = app();
    app.on_key(key(KeyCode::Char('?')));
    app.on_key(key(KeyCode::PageDown));
    assert!(text(&app, 45, 14).contains("操作帮助"));
    app.on_key(key(KeyCode::Esc));
    assert!(app.dialog.is_none());
}

#[test]
fn offline_mode_is_passed_to_the_same_switch_command() {
    let mut app = app();
    app.page = Page::Settings;
    app.on_key(key(KeyCode::Char('o')));
    app.page = Page::Accounts;
    let Some(Command::Switch {
        options: SwitchOptions { offline, .. },
        ..
    }) = app.on_key(key(KeyCode::Char('s')))
    else {
        panic!("没有切换操作");
    };
    assert!(offline);
}

#[test]
fn proxy_editor_masks_credentials_and_preserves_the_setting_on_error_or_cancel() {
    use crate::network::RequestProxy;
    let mut app = app();
    app.page = Page::Settings;
    app.proxy = Some(Ok(RequestProxy::parse(
        "http://test-user:test-pass@localhost:8181",
    )
    .unwrap()));
    let clear = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
    let screen = text(&app, 100, 24);
    assert!(screen.contains("http://localhost:8181"));
    assert!(!screen.contains("test-user"));
    assert!(!screen.contains("test-pass"));

    app.on_key(key(KeyCode::Char('p')));
    for width in [40, 100] {
        let editor = text(&app, width, 18);
        assert!(editor.contains("***"));
        assert!(!editor.contains("test-user"));
        assert!(!editor.contains("test-pass"));
    }
    assert!(!format!("{:?}", app.dialog).contains("test-pass"));
    app.on_key(clear);
    app.paste("ftp://test-user:test-pass@localhost");
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
    assert!(app.notice.text.contains("代理协议"));
    assert!(!app.notice.text.contains("test-pass"));
    app.on_key(key(KeyCode::Esc));

    app.on_key(key(KeyCode::Char('p')));
    let cmd = app.on_key(key(KeyCode::Enter)).unwrap();
    assert!(!format!("{cmd:?}").contains("test-pass"));
    let Command::SetProxy(proxy) = cmd else {
        panic!("没有代理保存操作");
    };
    assert_eq!(
        proxy.address(),
        "http://test-user:test-pass@localhost:8181/"
    );

    app.on_key(key(KeyCode::Char('p')));
    app.on_key(clear);
    let Some(Command::SetProxy(proxy)) = app.on_key(key(KeyCode::Enter)) else {
        panic!("未提交清空后的代理设置");
    };
    assert!(proxy.address().is_empty());
}

#[test]
fn rt_import_masks_pasted_secrets_in_every_terminal_size() {
    let mut app = app();
    app.on_key(key(KeyCode::Char('i')));
    app.paste("1//MASKED_RT_CANARY_ONE\n1//MASKED_RT_CANARY_TWO");
    for (width, height) in [(120, 28), (70, 20), (40, 14), (30, 9)] {
        let screen = text(&app, width, height);
        assert!(!screen.contains("MASKED_RT_CANARY"));
        assert!(!screen.contains("1//"));
        if width >= 40 {
            assert!(screen.contains("***"));
        }
    }
    let Some(Dialog::Input {
        kind,
        input,
        replace,
    }) = &app.dialog
    else {
        panic!("RT 输入框未打开");
    };
    assert!(matches!(kind, InputKind::ImportRt));
    assert!(input.masked());
    assert!(!replace);
}

#[test]
fn rt_batch_paste_preserves_newline_and_tab_separators() {
    let mut app = app();
    app.on_key(key(KeyCode::Char('i')));
    app.paste("1//fixture-first\n1//fixture-second\t1//fixture-third\r\n");
    app.paste("1//fixture-fourth");
    let Some(Command::ImportRt { input, offline }) = app.on_key(key(KeyCode::Enter)) else {
        panic!("没有生成 RT 导入命令");
    };
    let parts = input.as_str().split_whitespace().collect::<Vec<_>>();
    assert_eq!(
        parts,
        [
            "1//fixture-first",
            "1//fixture-second",
            "1//fixture-third",
            "1//fixture-fourth"
        ]
    );
    assert!(!offline);
}

#[test]
fn rt_import_passes_the_offline_setting_and_ignores_save_replace_toggle() {
    let mut app = app();
    app.offline = true;
    app.on_key(key(KeyCode::Char('i')));
    app.paste("1//offline-fixture");
    app.on_key(key(KeyCode::F(2)));
    let Some(Command::ImportRt { input, offline }) = app.on_key(key(KeyCode::Enter)) else {
        panic!("RT 导入不应进入保存覆盖确认");
    };
    assert!(offline);
    assert_eq!(input.as_str(), "1//offline-fixture");
}

#[test]
fn rt_inputs_and_dialog_commands_are_debug_redacted() {
    let mut app = app();
    app.on_key(key(KeyCode::Char('i')));
    app.paste("1//DO_NOT_LOG_RT_CANARY");
    let debug = format!("{:?}", app.dialog);
    assert!(!debug.contains("DO_NOT_LOG_RT_CANARY"));
    assert!(debug.contains("已隐藏"));
    let command = app.on_key(key(KeyCode::Enter)).unwrap();
    assert!(!format!("{command:?}").contains("DO_NOT_LOG_RT_CANARY"));
    // Debug is defensive even for an ordinary input mistakenly holding a secret.
    let input = TextInput::from("1//DO_NOT_LOG_RT_CANARY".into());
    assert!(!format!("{input:?}").contains("DO_NOT_LOG_RT_CANARY"));
}

#[test]
fn rt_paste_accepts_at_least_sixty_four_kib_without_truncation() {
    let pasted = format!("1//{}", "a".repeat(64 * 1024 - 3));
    let mut app = app();
    app.on_key(key(KeyCode::Char('i')));
    app.paste(&pasted);
    let Some(Command::ImportRt { input, .. }) = app.on_key(key(KeyCode::Enter)) else {
        panic!("64 KiB 的 RT 输入应完整接受");
    };
    assert_eq!(input.as_str().len(), 64 * 1024);
    assert_eq!(input.as_str(), pasted);
}

#[test]
fn oversize_rt_paste_is_atomically_rejected_and_cannot_submit_a_partial_batch() {
    let mut app = app();
    app.on_key(key(KeyCode::Char('i')));
    app.paste("1//kept-fixture");
    app.paste(&"x".repeat(crate::model::MAX_RT_IMPORT_BYTES + 1));
    let Some(Dialog::Input { input, .. }) = &app.dialog else {
        panic!("RT 输入框丢失");
    };
    assert_eq!(input.value, "1//kept-fixture");
    assert!(input.error.is_some());
    assert!(app.notice.text.contains("上限"));
    assert!(!app.notice.text.contains("kept-fixture"));
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
    assert!(text(&app, 120, 28).contains("本次输入未接收"));
    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.paste("1//retry-fixture");
    let Some(Command::ImportRt { input, .. }) = app.on_key(key(KeyCode::Enter)) else {
        panic!("清空重试后应允许提交");
    };
    assert_eq!(input.as_str(), "1//retry-fixture");
}

#[test]
fn rt_paste_does_not_silently_join_tokens_around_invalid_control_characters() {
    let mut app = app();
    app.on_key(key(KeyCode::Char('i')));
    app.paste("1//first\0second");
    let Some(Dialog::Input { input, .. }) = &app.dialog else {
        panic!("RT 输入框丢失");
    };
    assert!(input.value.is_empty());
    assert!(input.error.is_some());
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
}

#[test]
fn rt_import_remains_visible_while_file_transfer_entries_are_absent() {
    let rt = ACCOUNT_KEYS
        .iter()
        .find(|entry| entry.0 == KeyCode::Char('i'))
        .unwrap();
    assert!(rt.2.contains("RT"));
    for removed in ['I', 'x', 'X'] {
        assert!(!ACCOUNT_KEYS
            .iter()
            .any(|entry| entry.0 == KeyCode::Char(removed)));
    }
    let mut app = app();
    let screen = text(&app, 160, 30);
    assert!(!screen.contains("文件导入"));
    assert!(!screen.contains("导出"));
    app.on_key(key(KeyCode::Char('?')));
    let Some(Dialog::Info { body, .. }) = &app.dialog else {
        panic!("没有帮助");
    };
    assert!(body.contains("i 粘贴单条或多个 Refresh Token"));
    assert!(body.contains("保存时 F2 开关覆盖同名账号"));
    assert!(body.contains("离线模式拒绝额度查询、模型测活和 RT 验证导入"));
    for removed in ["文件导入", "导出", "I 导入", "文件路径"] {
        assert!(!body.contains(removed));
    }
}

fn quota_snapshot() -> crate::quota::AccountCheck {
    use crate::quota::{
        AccountCheck, CheckStatus, EndpointResult, ModelQuota, QuotaBucket, QuotaGroup,
    };
    AccountCheck {
        checked_at: 2_000_000_000,
        tier: Some("测试档位".into()),
        project_id: Some("fixture-project".into()),
        models: vec![ModelQuota {
            id: "catalog-flash-enabled".into(),
            display_name: "目录快速模型".into(),
            remaining_fraction: None,
            reset_time: Some("2033-06-01T08:00:00Z".into()),
            ..Default::default()
        }],
        groups: vec![QuotaGroup {
            name: "每周分组".into(),
            buckets: vec![QuotaBucket {
                id: "bucket-fixture".into(),
                window: "weekly".into(),
                remaining_fraction: Some(0.25),
                reset_time: Some("2033-06-07T08:00:00Z".into()),
                ..Default::default()
            }],
        }],
        endpoints: vec![EndpointResult {
            operation: "fetchAvailableModels".into(),
            status: CheckStatus::Ok,
            detail: "查询完成".into(),
        }],
        ..Default::default()
    }
}

#[test]
fn quota_query_targets_the_selected_account_without_a_model_request() {
    let mut app = app();
    app.selected = 1;
    let Some(Command::Check {
        name,
        probe_model,
        offline,
    }) = app.on_key(key(KeyCode::Char('u')))
    else {
        panic!("u 未生成额度查询");
    };
    assert_eq!(name, "work");
    assert!(probe_model.is_none());
    assert!(!offline);
    assert!(app.dialog.is_none());
}

#[test]
fn weekly_dialog_reads_selected_cached_bucket_and_works_offline() {
    let mut app = app();
    app.offline = true;
    let mut check = quota_snapshot();
    check.groups[0].buckets[0].weekly_estimate = Some(crate::weekly::WeeklyEstimate {
        total_tokens: 52_500_000,
        remaining_tokens: 13_125_000,
        total_usd: Some(132.0),
        remaining_usd: Some(33.0),
        observed_requests: 3,
        observed_fraction: 0.06,
    });
    app.accounts[0].check = Some(check);
    assert!(app.on_key(key(KeyCode::Char('w'))).is_none());
    let Some(Dialog::Info { title, body, .. }) = &app.dialog else {
        panic!("未打开周额度");
    };
    assert!(title.contains("周额度"));
    for expected in [
        "25.0%",
        "整周 ≈ $132 / 52.5M Token",
        "剩余 ≈ $33 / 13.1M Token",
        "依据：3 次请求，用掉 6.0%",
    ] {
        assert!(body.contains(expected), "{body}");
    }
    assert!(!body.contains("美元") && !body.contains("可信度"));
    assert!(!body.contains("目录快速模型"));
}

#[test]
fn weekly_bars_match_the_dialog_when_model_catalog_reports_full_quota() {
    let mut app = app();
    app.accounts.truncate(1);
    app.accounts[0].check = Some(serde_json::from_value(serde_json::json!({
        "models": [
            {"id":"gemini-4-neon", "display_name":"Gemini 4 Neon", "remaining_fraction":1.0, "reset_time":"2026-12-02T09:56:00Z"},
            {"id":"gemini-4-carbon", "display_name":"Gemini 4 Carbon", "remaining_fraction":1.0, "reset_time":"2026-12-02T09:56:00Z"}
        ],
        "groups": [
            {"name":"Gemini Models", "buckets":[
                {"id":"gemini-5h", "window":"5h", "remaining_fraction":0.82},
                {"id":"gemini-weekly", "remaining_fraction":0.943, "reset_time":"2026-12-08T06:41:57Z"}
            ]},
            {"name":"Claude and GPT models", "buckets":[{"id":"3p-weekly","remaining_fraction":1.0}]}
        ]
    })).unwrap());
    let screen = text(&app, 210, 28);
    let lines: Vec<_> = screen.lines().collect();
    let top = lines
        .iter()
        .position(|line| line.contains("Gemini 5h"))
        .unwrap();
    let (five_hours, week) = lines[top].split_once("Gemini 周额度").unwrap();
    assert!(five_hours.contains("82.0%"));
    assert!(week.contains("94.3%") && week.contains("2026-12-08 06:41:57 UTC"));
    let (five_hours, week) = lines[top + 2].split_once("Claude & GPT 周额度").unwrap();
    assert!(five_hours.contains("Claude & GPT 5h") && five_hours.contains("未知"));
    assert!(week.contains("100.0%"));
    assert!(!screen.contains("Neon") && !screen.contains("Carbon"));
    assert!(!screen.contains("2026-12-02 09:56:00 UTC"));

    assert!(app.on_key(key(KeyCode::Char('w'))).is_none());
    let Some(Dialog::Info { body, .. }) = &app.dialog else {
        panic!("未打开周额度");
    };
    assert!(
        body.contains("Gemini Models [gemini-weekly]  剩余 94.3%  重置 2026-12-08 06:41:57 UTC")
    );
    assert!(body.contains("Claude and GPT models [3p-weekly]  剩余 100.0%  重置 未知"));
}

#[test]
fn compact_bars_work_without_models_or_estimates_and_keep_unknown_and_zero_distinct() {
    let mut app = app();
    app.accounts.truncate(1);
    let check: crate::quota::AccountCheck = serde_json::from_value(serde_json::json!({
        "groups":[{"name":"原始分组","buckets":[
            {"id":"gemini-5h","remaining_fraction":null},
            {"id":"gemini-weekly","remaining_fraction":0.0},
            {"id":"3p-5h","remaining_fraction":0.000001},
            {"id":"3p-weekly","remaining_fraction":0.35,"disabled":true},
            {"id":"gemini-argon-wtu-weekly","remaining_fraction":0.32}
        ]}]
    }))
    .unwrap();
    let detail = check.weekly_detail();
    app.accounts[0].check = Some(check);
    let screen = text(&app, 110, 28);
    for (label, value) in [
        ("Gemini 5h", "未知"),
        ("Gemini 周额度", "0.0%"),
        ("Claude & GPT 5h", "<0.1%"),
        ("Claude & GPT 周额度", "未知"),
    ] {
        let row = screen.lines().find(|l| l.contains(label)).unwrap();
        assert!(row.contains(value), "{row}");
    }
    assert!(!screen.contains("32.0%") && !screen.contains("35.0%"));
    assert!(detail.contains("[gemini-weekly]  剩余 0.0%"));
    assert!(detail.contains("[gemini-argon-wtu-weekly]  剩余 32.0%"));
}

#[test]
fn probe_uses_a_non_disabled_flash_catalog_entry_and_only_submits_on_enter() {
    let mut app = app();
    let mut check = quota_snapshot();
    check.models.insert(
        0,
        crate::quota::ModelQuota {
            id: "disabled-flash".into(),
            display_name: "禁用的快速模型".into(),
            disabled: true,
            ..Default::default()
        },
    );
    check.models.insert(
        0,
        crate::quota::ModelQuota {
            id: "catalog-pro".into(),
            display_name: "普通目录模型".into(),
            ..Default::default()
        },
    );
    app.accounts[0].check = Some(check);
    assert!(app.on_key(key(KeyCode::Char('v'))).is_none());
    let Some(Dialog::Input {
        kind: InputKind::Probe { name },
        input,
        replace,
    }) = &app.dialog
    else {
        panic!("v 没有打开模型输入框");
    };
    assert_eq!(name, "个人");
    assert_eq!(input.value, "catalog-flash-enabled");
    assert!(!replace);
    assert!(!input.masked());
    let screen = text(&app, 100, 24);
    assert!(screen.contains("可能消耗额度"));
    assert!(screen.contains("一次最小真实模型请求"));
    let Some(Command::Check {
        name,
        probe_model,
        offline,
    }) = app.on_key(key(KeyCode::Enter))
    else {
        panic!("Enter 没有明确提交模型测活");
    };
    assert_eq!(name, "个人");
    assert_eq!(probe_model.as_deref(), Some("catalog-flash-enabled"));
    assert!(!offline);
    assert!(app.dialog.is_none());
}

#[test]
fn probe_model_remains_editable_and_needs_no_second_confirmation() {
    let mut app = app();
    app.accounts[0].check = Some(quota_snapshot());
    app.on_key(key(KeyCode::Char('v')));
    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.paste("custom-catalog-model");
    app.on_key(key(KeyCode::F(2)));
    let Some(Command::Check { probe_model, .. }) = app.on_key(key(KeyCode::Enter)) else {
        panic!("测活不应要求第二次确认");
    };
    assert_eq!(probe_model.as_deref(), Some("custom-catalog-model"));
}

#[test]
fn probe_without_a_catalog_candidate_stays_empty_and_does_not_invent_a_model() {
    let mut app = app();
    let mut check = quota_snapshot();
    check.models[0].disabled = true;
    app.accounts[0].check = Some(check);
    assert!(app.on_key(key(KeyCode::Char('v'))).is_none());
    let Some(Dialog::Input { input, .. }) = &app.dialog else {
        panic!("缺少输入框");
    };
    assert!(input.value.is_empty());
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
    assert!(app.notice.text.contains("模型 ID"));
    assert!(app.dialog.is_some());
}

#[test]
fn cancelling_probe_or_opening_details_never_enqueues_a_model_request() {
    let mut app = app();
    app.accounts[0].check = Some(quota_snapshot());
    assert!(app.on_key(key(KeyCode::Char('v'))).is_none());
    assert!(app.on_key(key(KeyCode::Esc)).is_none());
    assert!(app.dialog.is_none());
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
    assert!(matches!(app.dialog, Some(Dialog::Info { .. })));
    assert!(app.busy.is_none());
}

#[test]
fn offline_quota_and_probe_actions_are_rejected_before_any_command_is_created() {
    let mut app = app();
    app.offline = true;
    for code in ['u', 'v'] {
        assert!(app.on_key(key(KeyCode::Char(code))).is_none());
        assert!(app.dialog.is_none());
        assert!(app.busy.is_none());
        assert!(app.notice.text.contains("离线模式"));
    }
}

#[test]
fn switching_to_offline_before_probe_submission_blocks_the_request() {
    let mut app = app();
    app.accounts[0].check = Some(quota_snapshot());
    app.on_key(key(KeyCode::Char('v')));
    app.offline = true;
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
    assert!(app.notice.text.contains("离线模式"));
    assert!(app.dialog.is_some());
}

#[test]
fn checking_accounts_is_mutating_and_cannot_be_submitted_twice_or_quit_mid_write() {
    let mut app = app();
    let command = app.on_key(key(KeyCode::Char('u'))).unwrap();
    assert!(command.mutates());
    app.start(&command);
    assert!(app.on_key(key(KeyCode::Char('u'))).is_none());
    assert!(app.on_key(key(KeyCode::Char('v'))).is_none());
    assert!(app.dialog.is_none());
    app.request_quit();
    assert!(!app.quit);
    assert!(app.quit_after_operation);
}

#[test]
fn refresh_is_still_only_a_local_snapshot_load() {
    let mut app = app();
    let command = app.on_key(key(KeyCode::Char('r'))).unwrap();
    assert!(matches!(command, Command::Load));
    assert!(!command.mutates());
}

#[test]
fn a_catalog_entry_without_a_quota_reading_keeps_its_name_in_the_model_list() {
    let mut app = app();
    app.accounts[0].check = Some(quota_snapshot());
    let screen = text(&app, 140, 28);
    assert!(screen.contains("上次查询"));
    assert!(screen.contains("上次实测"));
    assert!(screen.contains("未检测"));
    assert!(!screen.contains("100%"));
    app.on_key(key(KeyCode::Enter));
    let Some(Dialog::Info { body, .. }) = &app.dialog else {
        panic!("缺少详情");
    };
    assert_eq!(body, "目录快速模型");
}

#[test]
fn model_dialog_omits_quota_groups_account_metadata_and_probe_logs() {
    use crate::quota::{CheckStatus, ProbeResult};
    let mut app = app();
    let mut check = quota_snapshot();
    check.probe = Some(ProbeResult {
        checked_at: 1_700_000_000,
        model: "previous-model".into(),
        status: CheckStatus::Forbidden,
        detail: "测试账号无此模型权限".into(),
    });
    app.accounts[0].check = Some(check);
    app.on_key(key(KeyCode::Enter));
    let Some(Dialog::Info { body, .. }) = &app.dialog else {
        panic!("缺少详情");
    };
    assert_eq!(body.lines().collect::<Vec<_>>(), ["目录快速模型"]);
    for (width, height) in [(140, 28), (80, 20), (40, 14), (30, 9)] {
        text(&app, width, height);
    }
}

#[test]
fn long_detail_snapshots_are_fully_scrollable_without_the_old_preview_truncation() {
    let mut app = app();
    let mut body = "模型额度：未知；分组额度：25%；查询记录保留。\n".repeat(2000);
    body.push_str("完整目录末尾：FINAL-QUOTA-END");
    assert!(body.chars().count() > 16_384);
    app.dialog = Some(Dialog::Info {
        title: "账号详情".into(),
        body,
        scroll: usize::MAX,
    });
    let screen = text(&app, 100, 25);
    assert!(screen.contains("FINAL-QUOTA-END"));
    assert!(screen.contains("完整目录末尾"));
}

#[test]
fn quota_completion_shows_cached_results_without_leaking_a_previous_rt_input() {
    let mut app = app();
    app.on_key(key(KeyCode::Char('i')));
    app.paste("1//PREVIOUS_RT_SECRET_CANARY");
    app.on_key(key(KeyCode::Enter));
    let mut account = account("目录账号", "account@example.test");
    account.check = Some(quota_snapshot());
    app.complete(Completion {
        proxy: None,
        result: Ok("已保存账号与额度查询结果".into()),
        snapshot: Some(Snapshot {
            accounts: vec![account],
            ..Snapshot::default()
        }),
    });
    assert!(!text(&app, 140, 28).contains("PREVIOUS_RT_SECRET_CANARY"));
    app.on_key(key(KeyCode::Enter));
    assert!(!text(&app, 140, 28).contains("PREVIOUS_RT_SECRET_CANARY"));
    assert!(!format!("{:?}", app.dialog).contains("PREVIOUS_RT_SECRET_CANARY"));
}

#[test]
fn a_probe_cannot_be_submitted_while_its_form_and_cost_notice_are_hidden() {
    let mut app = app();
    app.accounts[0].check = Some(quota_snapshot());
    app.on_key(key(KeyCode::Char('v')));
    assert!(super::handle_key(&mut app, key(KeyCode::Enter), false).is_none());
    assert!(app.dialog.is_some());
    assert!(app.busy.is_none());
    assert!(matches!(
        super::handle_key(&mut app, key(KeyCode::Enter), true),
        Some(Command::Check {
            probe_model: Some(_),
            ..
        })
    ));
}

#[test]
fn a_tiny_terminal_only_accepts_exit_and_still_waits_for_a_mutating_check() {
    let mut app = app();
    assert!(super::handle_key(&mut app, key(KeyCode::Char('u')), false).is_none());
    assert!(super::handle_key(&mut app, key(KeyCode::Char('v')), false).is_none());
    assert!(app.dialog.is_none());
    let command = Command::Check {
        name: "个人".into(),
        probe_model: None,
        offline: false,
    };
    app.start(&command);
    assert!(super::handle_key(&mut app, key(KeyCode::Char('q')), false).is_none());
    assert!(app.quit_after_operation);
    assert!(!app.quit);
}

#[test]
fn model_list_redacts_cached_identifiers_and_disambiguates_sanitized_names() {
    let mut app = app();
    let mut check = quota_snapshot();
    check.models[0].id = "ya29.CACHED_MODEL_SECRET_CANARY".into();
    check.models[0].display_name = "相同\n名称".into();
    check.models.push(crate::quota::ModelQuota {
        id: "other-id".into(),
        display_name: "相同 名称".into(),
        ..Default::default()
    });
    app.accounts[0].check = Some(check);
    app.on_key(key(KeyCode::Enter));
    let Some(Dialog::Info { body, .. }) = &app.dialog else {
        panic!("缺少详情");
    };
    assert_eq!(body, "相同 名称 · [凭据已隐藏]\n相同 名称 · other-id");
    assert!(!body.contains("CACHED_MODEL_SECRET_CANARY"));
    assert!(!text(&app, 140, 28).contains("CACHED_MODEL_SECRET_CANARY"));
}

#[test]
fn invalid_model_identifiers_are_not_prefilled_or_submitted_as_commands() {
    let mut app = app();
    let mut check = quota_snapshot();
    check.models.insert(
        0,
        crate::quota::ModelQuota {
            id: "1//BAD_FLASH_SECRET_CANARY".into(),
            display_name: "flash".into(),
            ..Default::default()
        },
    );
    app.accounts[0].check = Some(check);
    app.on_key(key(KeyCode::Char('v')));
    let Some(Dialog::Input { input, .. }) = &app.dialog else {
        panic!("缺少输入框");
    };
    assert_eq!(input.value, "catalog-flash-enabled");
    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.paste("1//BAD_FLASH_SECRET_CANARY");
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
    assert!(app.notice.text.contains("模型 ID"));
    assert!(!app.notice.text.contains("BAD_FLASH_SECRET_CANARY"));
}

fn account_quota_snapshot() -> crate::quota::AccountCheck {
    let mut check = quota_snapshot();
    check.groups = serde_json::from_value(serde_json::json!([
        {"name":"Gemini Models","buckets":[
            {"id":"gemini-5h","remaining_fraction":0.84,"reset_time":"2033-06-01T08:00:00Z"},
            {"id":"gemini-weekly","remaining_fraction":0.25,"reset_time":"2033-06-07T08:00:00Z"}
        ]},
        {"name":"Claude and GPT models","buckets":[
            {"id":"3p-5h","remaining_fraction":0.33},
            {"id":"3p-weekly","remaining_fraction":0.66}
        ]}
    ]))
    .unwrap();
    check.models = vec![
        crate::quota::ModelQuota {
            id: "opaque-carbon".into(),
            display_name: "Gemini 4 Carbon".into(),
            remaining_fraction: Some(0.42),
            reset_time: Some("2033-06-01T08:00:00Z".into()),
            ..Default::default()
        },
        crate::quota::ModelQuota {
            id: "gemini-4-argon".into(),
            display_name: "Gemini4 Argon".into(),
            remaining_fraction: Some(0.57),
            reset_time: Some("2033-06-02T08:00:00Z".into()),
            ..Default::default()
        },
        crate::quota::ModelQuota {
            id: "claude-fixture".into(),
            display_name: "Claude fixture".into(),
            remaining_fraction: Some(0.73),
            ..Default::default()
        },
        crate::quota::ModelQuota {
            id: "gemini-3-fixture".into(),
            display_name: "Gemini 3 fixture".into(),
            remaining_fraction: Some(0.89),
            ..Default::default()
        },
        crate::quota::ModelQuota {
            id: "gemini-40-fixture".into(),
            display_name: "Gemini 40 fixture".into(),
            remaining_fraction: Some(0.99),
            ..Default::default()
        },
    ];
    check
}

#[test]
fn account_cards_show_quota_while_enter_lists_model_names_across_families() {
    let mut app = app();
    app.accounts[0].check = Some(account_quota_snapshot());
    let screen = text(&app, 140, 30);
    for expected in [
        "分组剩余额度",
        "Gemini 5h",
        "Gemini 周额度",
        "Claude & GPT 5h",
        "Claude & GPT 周额度",
        "84.0%",
        "25.0%",
        "33.0%",
        "66.0%",
        "可用模型",
    ] {
        assert!(screen.contains(expected), "默认额度页缺少 {expected}");
    }
    for hidden in [
        "Carbon",
        "Argon",
        "Claude fixture",
        "Gemini 3 fixture",
        "Gemini 40 fixture",
        "42.0%",
        "57.0%",
        "73.0%",
        "89.0%",
    ] {
        assert!(!screen.contains(hidden), "默认页不应展示 {hidden}");
    }
    assert!(app.on_key(key(KeyCode::Enter)).is_none());
    let Some(Dialog::Info { title, body, .. }) = &app.dialog else {
        panic!("没有可用模型列表");
    };
    assert_eq!(title, "可用模型（缓存）");
    assert_eq!(
        body.lines().collect::<Vec<_>>(),
        [
            "Gemini 4 Carbon",
            "Gemini4 Argon",
            "Claude fixture",
            "Gemini 3 fixture",
            "Gemini 40 fixture"
        ]
    );
    assert!(app.busy.is_none());
}

#[test]
fn missing_snapshot_failed_summary_and_model_only_cache_keep_four_unknown_bars() {
    use crate::quota::CheckStatus;
    let mut app = app();
    app.accounts.truncate(1);
    let mut check = account_quota_snapshot();
    check.groups.clear();
    let mut failed = check.clone();
    failed.endpoints[0].operation = "retrieveUserQuotaSummary".into();
    failed.endpoints[0].status = CheckStatus::NetworkError;
    for snapshot in [None, Some(check), Some(failed)] {
        app.accounts[0].check = snapshot;
        let screen = text(&app, 110, 28);
        for label in [
            "Gemini 5h",
            "Gemini 周额度",
            "Claude & GPT 5h",
            "Claude & GPT 周额度",
        ] {
            let line = screen.lines().find(|l| l.contains(label)).unwrap();
            assert!(line.contains('?') && line.contains("未知"));
        }
        assert!(!screen.contains("42.0%") && !screen.contains("Carbon"));
    }
}

#[test]
fn each_account_has_only_its_own_four_group_readings() {
    let mut app = app();
    app.accounts[0].check = Some(account_quota_snapshot());
    let mut second = account_quota_snapshot();
    for (bucket, fraction) in second
        .groups
        .iter_mut()
        .flat_map(|g| &mut g.buckets)
        .zip([0.81, 0.65, 0.13, 0.16])
    {
        bucket.remaining_fraction = Some(fraction);
    }
    app.accounts[1].check = Some(second);
    for width in [140, 110, 80, 74, 60] {
        let screen = text(&app, width, 28);
        let lines: Vec<_> = screen.lines().collect();
        for (email, values) in [
            (
                "personal@example.test",
                ["84.0%", "25.0%", "33.0%", "66.0%"],
            ),
            ("work@example.test", ["81.0%", "65.0%", "13.0%", "16.0%"]),
        ] {
            let first = lines.iter().position(|l| l.contains(email)).unwrap();
            let row = lines[first];
            assert!(
                row[..row.find("Gemini 5h").unwrap()].width()
                    >= row[..row.find(email).unwrap()].width() + email.width()
            );
            let card = lines[first..first + 4].join("\n");
            for value in values {
                assert!(card.contains(value), "{card}");
            }
            for label in [
                "Gemini 5h",
                "Gemini 周",
                "Claude & GPT 5h",
                "Claude & GPT 周",
            ] {
                assert_eq!(card.matches(label).count(), 1, "{card}");
            }
        }
        assert!(!screen.contains("Carbon") && !screen.contains("个人"));
    }
}

#[test]
fn narrow_cards_stack_all_four_bars_under_the_selected_email() {
    for width in [70, 40, 30] {
        let mut app = app();
        app.accounts[0].check = Some(account_quota_snapshot());
        app.accounts[1].email.clear();
        let screen = text(&app, width, 14);
        let lines: Vec<_> = screen.lines().collect();
        let first = lines.iter().position(|l| l.contains("› personal")).unwrap();
        assert!(lines[first].contains("[CLI] [客户端]"), "{screen}");
        if width == 30 {
            assert!(lines[first].contains('…'));
        } else {
            assert!(lines[first].contains("personal@example.test"));
        }
        for (n, label) in [
            "Gemini 5h",
            "Gemini 周",
            "Claude & GPT 5h",
            "Claude & GPT 周",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(lines[first + n + 1].contains(label), "{screen}");
        }
        assert!(!screen.contains("Carbon") && !screen.contains("42.0%"));
        app.on_key(key(KeyCode::Down));
        assert!(text(&app, width, 14).contains("未记录邮箱"));
    }
}

#[test]
fn scrolling_and_filtering_keep_the_selected_email_and_quota_together() {
    let mut app = app();
    app.accounts = (1..=9)
        .map(|n| {
            let mut account = account(&format!("别名{n}"), &format!("user{n}@example.test"));
            let mut check = account_quota_snapshot();
            check.models[0].display_name = format!("Gemini 4 型号{n}");
            check.models[0].remaining_fraction = Some(f64::from(n) / 10.0);
            check.groups[0].buckets[0].remaining_fraction = Some(f64::from(n) / 10.0);
            check.groups[0].buckets[1].remaining_fraction = Some(f64::from(n) / 20.0);
            account.check = Some(check);
            account
        })
        .collect();
    for _ in 0..8 {
        app.on_key(key(KeyCode::Down));
    }
    for height in [14, 20, 30] {
        let screen = text(&app, 110, height);
        let selected = screen
            .lines()
            .find(|line| line.contains("› user9@"))
            .unwrap();
        assert!(selected.contains("90.0%"), "{screen}");
        assert!(
            screen
                .lines()
                .any(|line| line.contains("Gemini 周额度") && line.contains("45.0%")),
            "{screen}"
        );
    }
    app.on_key(key(KeyCode::Char('/')));
    app.paste("别名2");
    app.on_key(key(KeyCode::Enter));
    let screen = text(&app, 110, 24);
    let selected = screen
        .lines()
        .find(|line| line.contains("› user2@"))
        .unwrap();
    assert!(selected.contains("20.0%") && !screen.contains("user9@"));
    assert!(screen
        .lines()
        .any(|line| line.contains("Gemini 周额度") && line.contains("10.0%")));
    app.on_key(key(KeyCode::Enter));
    let Some(Dialog::Info { body, .. }) = &app.dialog else {
        panic!("缺少所选账号详情");
    };
    assert!(body.lines().any(|name| name == "Gemini 4 型号2"));
    assert!(!body.contains("型号9") && !body.contains('%'));
}

#[test]
fn large_catalog_stays_in_the_scrollable_model_dialog_on_narrow_screens() {
    let mut app = app();
    let mut check = account_quota_snapshot();
    for index in 0..15 {
        check.models.push(crate::quota::ModelQuota {
            id: format!("gemini-4-more-{index}"),
            display_name: format!("Gemini 4 中文型号 {index}"),
            remaining_fraction: None,
            ..Default::default()
        });
    }
    app.accounts[0].check = Some(check);
    let normal = text(&app, 120, 28);
    assert!(!normal.contains("中文型号") && !normal.contains("另有"));
    assert!(normal.contains("Enter 可用模型"));
    let narrow = text(&app, 40, 14);
    assert!(narrow.contains("Enter 可用模型"));
    assert!(!narrow.contains("Gemini 4 模型额度"));
    app.on_key(key(KeyCode::Enter));
    let Some(Dialog::Info { body, .. }) = &app.dialog else {
        panic!("缺少可用模型列表");
    };
    assert!(body.lines().any(|line| line == "Gemini 4 中文型号 14"));
    for _ in 0..5 {
        app.on_key(key(KeyCode::PageDown));
    }
    assert!(text(&app, 40, 14).contains("Gemini 4 中文型号 14"));
    app.on_key(key(KeyCode::Esc));
    assert!(app.dialog.is_none());
}
