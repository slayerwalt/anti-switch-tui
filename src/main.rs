use std::{
    io::{IsTerminal, Read},
    path::PathBuf,
};

use anti_switch_cli::{
    model::{AppConfig, DesktopMode, KeyringMode, SwitchOptions, SwitchReport, Target},
    service::Service,
    update,
};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "anti-switch",
    version,
    about = "Antigravity CLI 与桌面客户端的账号管理",
    long_about = "独立的 Antigravity 账号管理工具。无参数启动 TUI；子命令用于脚本。切换凭据前请先退出相关客户端。"
)]
struct Args {
    #[arg(
        long,
        global = true,
        env = "ANTI_SWITCH_DATA_DIR",
        help = "本工具账号库与备份目录"
    )]
    data_dir: Option<PathBuf>,
    #[arg(long, global = true, help = "Antigravity 原生凭据目录，默认 ~/.gemini")]
    gemini_dir: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        help = "客户端配置根目录，默认 XDG_CONFIG_HOME 或 ~/.config"
    )]
    config_dir: Option<PathBuf>,
    #[arg(long, global = true, help = "明确指定已存在的桌面 state.vscdb")]
    db_path: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        value_enum,
        default_value = "auto",
        help = "钥匙环模式：auto / required / off"
    )]
    keyring: KeyringMode,
    #[arg(
        long,
        global = true,
        value_enum,
        default_value = "auto",
        help = "桌面存储模式：auto / sqlite / native"
    )]
    desktop_mode: DesktopMode,
    #[arg(
        long,
        global = true,
        value_enum,
        default_value = "cli",
        help = "目标：cli / desktop / both"
    )]
    target: Target,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "打开终端交互界面")]
    Tui,
    #[command(about = "从 GitHub Release 检查并更新当前程序")]
    Update {
        #[arg(long, help = "只检查最新稳定版")]
        check: bool,
    },
    #[command(about = "列出已保存的账号，不显示 Token")]
    List {
        #[arg(long)]
        json: bool,
    },
    #[command(about = "从实际客户端凭据读取当前账号")]
    Current {
        #[arg(long)]
        json: bool,
    },
    #[command(about = "保存官方客户端当前已登录的账号")]
    Save {
        #[arg(
            value_name = "别名",
            help = "可选，省略时沿用已有别名，新账号默认使用邮箱"
        )]
        name: Option<String>,
        #[arg(long, help = "覆盖手动指定的同名账号")]
        replace: bool,
    },
    #[command(about = "从标准输入读取 RT，在线验证身份并查询额度")]
    Import {
        #[arg(long, required = true, help = "从管道或重定向读取 RT；支持单条或批量")]
        stdin: bool,
        #[arg(long, help = "为单个新账号指定别名；重复账号保留已有别名")]
        name: Option<String>,
        #[arg(long)]
        replace: bool,
        #[arg(long, help = "离线模式下拒绝 RT 在线导入，不发送验证请求")]
        offline: bool,
    },
    #[command(about = "查询账号额度并估算周总量，显式 --probe 才发送一次模型请求")]
    Check {
        #[arg(
            required_unless_present = "all",
            conflicts_with = "all",
            help = "已保存的账号别名"
        )]
        account: Option<String>,
        #[arg(
            long,
            conflicts_with = "probe",
            help = "逐个查询所有账号的额度，不发送模型请求"
        )]
        all: bool,
        #[arg(
            long,
            value_name = "MODEL",
            requires = "account",
            help = "额外向指定模型发送一次最小请求，可能消耗额度"
        )]
        probe: Option<String>,
        #[arg(long, help = "离线时明确拒绝联网；上次结果可通过 list --json 查看")]
        offline: bool,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "重命名本工具中保存的账号")]
    Rename { old: String, new: String },
    #[command(about = "删除本工具保存的账号，不退出官方客户端登录")]
    Remove { name: String },
    #[command(about = "切换目标客户端凭据，并备份、校验写入结果")]
    Switch {
        account: String,
        #[arg(long, help = "仅预览，不写文件、不刷新 Token、不访问钥匙环")]
        dry_run: bool,
        #[arg(long, help = "禁用网络；Token 需刷新时明确失败")]
        offline: bool,
        #[arg(long, help = "允许客户端运行中写入；已运行会话可能仍使用旧账号")]
        allow_running: bool,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "查看或恢复切换备份")]
    Backup {
        #[command(subcommand)]
        command: BackupCommand,
    },
    #[command(about = "检查 RT 导入配置、客户端路径、存储模式和钥匙环工具")]
    Doctor {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum BackupCommand {
    #[command(about = "列出本工具的切换备份")]
    List {
        #[arg(long)]
        json: bool,
    },
    #[command(about = "恢复客户端凭据，保留后来新增的本工具账号")]
    Restore {
        id: String,
        #[arg(long)]
        allow_running: bool,
        #[arg(long)]
        json: bool,
    },
}

fn absolute(path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

fn config(args: &Args) -> Result<AppConfig> {
    let home = dirs::home_dir().context("无法确定用户目录，请检查运行环境。")?;
    let data = args.data_dir.clone().unwrap_or_else(|| {
        dirs::data_local_dir()
            .unwrap_or_else(|| home.join(".local/share"))
            .join("anti-switch-cli")
    });
    Ok(AppConfig {
        data_dir: absolute(data)?,
        gemini_dir: absolute(
            args.gemini_dir
                .clone()
                .unwrap_or_else(|| home.join(".gemini")),
        )?,
        config_dir: absolute(
            args.config_dir
                .clone()
                .unwrap_or_else(|| dirs::config_dir().unwrap_or_else(|| home.join(".config"))),
        )?,
        db_path: args.db_path.clone().map(absolute).transpose()?,
        keyring: args.keyring,
        desktop_mode: args.desktop_mode,
    })
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn report(report: SwitchReport, json: bool) -> Result<()> {
    if json {
        return print_json(&report);
    }
    println!("{}", report.message);
    for path in report.changed_paths {
        println!("  {path}");
    }
    if let Some(id) = report.backup_id {
        println!("备份：{id}");
    }
    for warning in report.warnings {
        println!("提示：{warning}");
    }
    Ok(())
}

fn run() -> Result<()> {
    let args = Args::parse();
    let service = Service::new(config(&args)?);
    match args.command {
        Some(Command::Update { check }) => {
            println!("{}", update::run(check)?);
            Ok(())
        }
        None | Some(Command::Tui) => {
            anyhow::ensure!(
                std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
                "TUI 需要交互式终端；可使用 anti-switch list 或 anti-switch --help。"
            );
            anti_switch_cli::tui::run(service, args.target)
        }
        Some(Command::List { json }) => {
            let rows = service.list()?;
            if json {
                return print_json(&rows);
            }
            if rows.is_empty() {
                println!("尚未保存账号。在 TUI 按 i 粘贴 RT 导入，或通过标准输入运行 anti-switch import --stdin。");
            }
            for row in rows {
                println!(
                    "{}\t{}\t{}",
                    row.name,
                    row.email,
                    row.check
                        .as_ref()
                        .map(|check| check.summary())
                        .unwrap_or_else(|| "尚未查询额度；未实测".into())
                );
            }
            Ok(())
        }
        Some(Command::Current { json }) => {
            let rows = service.current(args.target)?;
            if json {
                return print_json(&rows);
            }
            if rows.is_empty() {
                println!("未检测到目标客户端的已登录凭据。");
            }
            for row in rows {
                println!(
                    "{}\t{}\t{}\t{}",
                    row.target.label(),
                    row.name.as_deref().unwrap_or("未保存"),
                    row.email,
                    row.source
                );
            }
            Ok(())
        }
        Some(Command::Save { name, replace }) => {
            println!(
                "{}",
                service.save_current(name.as_deref().unwrap_or_default(), args.target, replace)?
            );
            Ok(())
        }
        Some(Command::Import {
            stdin,
            name,
            replace,
            offline,
        }) => {
            anyhow::ensure!(stdin, "请使用 --stdin 输入 RT。");
            anyhow::ensure!(!std::io::stdin().is_terminal(),
                "RT 请在 TUI 中按 i 粘贴，或通过管道/重定向传入：anti-switch import --stdin < tokens.txt。");
            let mut input = String::new();
            std::io::stdin()
                .lock()
                .take(anti_switch_cli::model::MAX_RT_IMPORT_BYTES as u64 + 1)
                .read_to_string(&mut input)
                .map_err(|_| anyhow::anyhow!("无法读取 RT 标准输入，或输入不是有效 UTF-8。"))?;
            anyhow::ensure!(
                input.len() <= anti_switch_cli::model::MAX_RT_IMPORT_BYTES,
                "RT 输入超过 1 MiB 限制，未执行导入。"
            );
            let result = service.import_rt(&input, name.as_deref(), replace, offline)?;
            println!("{}", result.summary());
            anyhow::ensure!(
                result.failures.is_empty(),
                "部分 RT 导入失败；已成功的账号已保存，请查看上方结果。"
            );
            Ok(())
        }
        Some(Command::Check {
            account,
            all,
            probe,
            offline,
            json,
        }) => {
            anyhow::ensure!(
                !offline,
                "额度查询和模型测活需要联网；上次结果可通过 list --json 查看。"
            );
            if let Some(model) = probe.as_deref() {
                anti_switch_cli::quota::validate_probe_model(model)?;
            }
            let names = if all {
                service
                    .list()?
                    .into_iter()
                    .map(|item| item.name)
                    .collect::<Vec<_>>()
            } else {
                vec![account.context("请指定账号别名或 --all。")?]
            };
            let mut failed = false;
            let mut rows = Vec::new();
            if names.is_empty() && !json {
                println!("尚未保存账号。");
            }
            for name in names {
                match service.check_account(&name, probe.as_deref(), false) {
                    Ok(check) => {
                        failed |= check
                            .endpoints
                            .iter()
                            .any(|item| item.status != anti_switch_cli::quota::CheckStatus::Ok)
                            || (probe.is_some()
                                && check.probe.as_ref().is_none_or(|item| {
                                    item.status != anti_switch_cli::quota::CheckStatus::Ok
                                }));
                        if !json {
                            println!("{name}\n{}", check.detail());
                        }
                        rows.push(serde_json::json!({"name": name, "check": check}));
                    }
                    Err(error) => {
                        failed = true;
                        let message = format!("{error:#}");
                        if !json {
                            println!("{name}：{message}");
                        }
                        rows.push(serde_json::json!({"name": name, "error": message}));
                    }
                }
            }
            if json {
                print_json(&rows)?;
            }
            anyhow::ensure!(
                !failed,
                "部分检查未完成或请求未通过；请查看逐项状态。这不等同于整个账号不可用。"
            );
            Ok(())
        }
        Some(Command::Rename { old, new }) => {
            service.rename(&old, &new)?;
            println!("已重命名：{old} → {new}");
            Ok(())
        }
        Some(Command::Remove { name }) => {
            service.remove(&name)?;
            println!("已删除保存的账号：{name}");
            Ok(())
        }
        Some(Command::Switch {
            account,
            dry_run,
            offline,
            allow_running,
            json,
        }) => report(
            service.switch(
                &account,
                args.target,
                &SwitchOptions {
                    dry_run,
                    offline,
                    allow_running,
                },
            )?,
            json,
        ),
        Some(Command::Backup {
            command: BackupCommand::List { json },
        }) => {
            let rows = service.backups()?;
            if json {
                return print_json(&rows);
            }
            if rows.is_empty() {
                println!("暂无切换备份。");
            }
            for row in rows {
                println!("{}\t{}\t{}", row.id, row.target, row.status);
            }
            Ok(())
        }
        Some(Command::Backup {
            command:
                BackupCommand::Restore {
                    id,
                    allow_running,
                    json,
                },
        }) => report(service.restore(&id, allow_running)?, json),
        Some(Command::Doctor { json }) => {
            let checks = service.doctor();
            if json {
                return print_json(&checks);
            }
            for check in checks {
                println!(
                    "{} {}：{}",
                    if check.ok { "✓" } else { "!" },
                    check.name,
                    check.detail
                );
            }
            Ok(())
        }
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("错误：{error:#}");
        std::process::exit(1);
    }
}
