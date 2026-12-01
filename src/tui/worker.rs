use std::{sync::mpsc, thread};

use crate::{
    model::{
        AccountSummary, BackupInfo, CheckItem, CurrentAccount, RtImportReport, SecretText,
        SwitchOptions, Target,
    },
    network::RequestProxy,
    quota::{AccountCheck, CheckStatus},
    service::Service,
};

#[derive(Clone, Debug)]
pub(super) enum Command {
    Load,
    SetProxy(RequestProxy),
    Save {
        name: String,
        target: Target,
        replace: bool,
    },
    ImportRt {
        input: SecretText,
        offline: bool,
    },
    Rename {
        old: String,
        new: String,
    },
    Remove {
        name: String,
    },
    Switch {
        name: String,
        target: Target,
        options: SwitchOptions,
    },
    Restore {
        id: String,
    },
    Check {
        name: String,
        probe_model: Option<String>,
        offline: bool,
    },
}

impl Command {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Load => "读取账号与客户端凭据",
            Self::SetProxy(_) => "保存请求代理",
            Self::Save { .. } => "保存当前账号",
            Self::ImportRt { .. } => "验证并导入 RT 账号",
            Self::Rename { .. } => "修改账号别名",
            Self::Remove { .. } => "删除保存的账号",
            Self::Switch { options, .. } if options.dry_run => "检查切换计划",
            Self::Switch { .. } => "刷新凭据并切换账号",
            Self::Restore { .. } => "恢复备份",
            Self::Check {
                probe_model: Some(_),
                ..
            } => "发送一次最小模型请求并保存结果",
            Self::Check { .. } => "查询额度并保存结果",
        }
    }

    pub fn mutates(&self) -> bool {
        !matches!(
            self,
            Self::Load
                | Self::Switch {
                    options: SwitchOptions { dry_run: true, .. },
                    ..
                }
        )
    }
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub accounts: Vec<AccountSummary>,
    pub accounts_error: Option<String>,
    pub current: Vec<CurrentAccount>,
    pub backups: Vec<BackupInfo>,
    pub checks: Vec<CheckItem>,
    pub current_error: Option<String>,
    pub warnings: Vec<String>,
}

pub(super) struct Completion {
    pub result: Result<String, String>,
    pub snapshot: Option<Snapshot>,
    pub proxy: Option<Result<RequestProxy, String>>,
}

pub(super) struct Worker {
    sender: Option<mpsc::Sender<Command>>,
    receiver: mpsc::Receiver<Completion>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Worker {
    pub fn new(service: Service) -> anyhow::Result<Self> {
        Self::spawn(move |command| {
            let read_proxy = matches!(command, Command::Load | Command::SetProxy(_));
            let reload = match &command {
                Command::Switch { options, .. } => !options.dry_run,
                Command::SetProxy(_) => false,
                _ => true,
            };
            let result = perform(&service, command).map_err(|error| format!("{error:#}"));
            let proxy = read_proxy.then(|| service.request_proxy().map_err(|e| format!("{e:#}")));
            let snapshot = reload.then(|| snapshot(&service));
            Completion {
                result,
                snapshot,
                proxy,
            }
        })
    }

    fn spawn<F>(mut perform: F) -> anyhow::Result<Self>
    where
        F: FnMut(Command) -> Completion + Send + 'static,
    {
        let (sender, requests) = mpsc::channel();
        let (results, receiver) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("anti-switch-ui-worker".into())
            .spawn(move || {
                while let Ok(command) = requests.recv() {
                    let outcome =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| perform(command)));
                    let completion = match outcome {
                        Ok(value) => value,
                        Err(_) => Completion {
                            result: Err("后台操作异常中止；请检查备份与实际登录状态。".into()),
                            proxy: None,
                            snapshot: Some(Snapshot {
                                accounts_error: Some("后台操作异常，账号库状态未重新验证。".into()),
                                current_error: Some("操作异常，当前状态未验证。".into()),
                                ..Snapshot::default()
                            }),
                        },
                    };
                    if results.send(completion).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            receiver,
            handle: Some(handle),
        })
    }

    pub fn send(&self, command: Command) -> anyhow::Result<()> {
        self.sender
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("后台线程已关闭。"))?
            .send(command)
            .map_err(|_| anyhow::anyhow!("无法提交后台操作。"))
    }

    pub fn try_recv(&self) -> Result<Completion, mpsc::TryRecvError> {
        self.receiver.try_recv()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.sender.take();
        // A read-only keyring query may still be waiting on the OS. It must not
        // prevent exiting. App waits for every mutating operation before exit.
        if self
            .handle
            .as_ref()
            .is_some_and(|handle| handle.is_finished())
        {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

fn perform(service: &Service, command: Command) -> anyhow::Result<String> {
    match command {
        Command::Load => Ok("已读取本地账号与客户端配置。".into()),
        Command::SetProxy(proxy) => {
            service.save_request_proxy(&proxy)?;
            Ok(format!("已保存请求代理（{proxy}）。"))
        }
        Command::Save {
            name,
            target,
            replace,
        } => service.save_current(&name, target, replace),
        Command::ImportRt { input, offline } => {
            import_rt_with(&input, offline, |input, name, replace, offline| {
                service.import_rt(input, name, replace, offline)
            })
        }
        Command::Rename { old, new } => {
            service.rename(&old, &new)?;
            Ok(format!("已将 {old} 重命名为 {new}。"))
        }
        Command::Remove { name } => {
            service.remove(&name)?;
            Ok(format!("已删除本工具保存的账号 {name}。"))
        }
        Command::Switch {
            name,
            target,
            options,
        } => {
            let report = service.switch(&name, target, &options)?;
            Ok(report_text(report))
        }
        Command::Restore { id } => Ok(report_text(service.restore(&id, false)?)),
        Command::Check {
            name,
            probe_model,
            offline,
        } => check_account_with(
            &name,
            probe_model.as_deref(),
            offline,
            |name, model, offline| service.check_account(name, model, offline),
        ),
    }
}

fn import_rt_with(
    input: &SecretText,
    offline: bool,
    import: impl FnOnce(&str, Option<&str>, bool, bool) -> anyhow::Result<RtImportReport>,
) -> anyhow::Result<String> {
    let report = import(input.as_str(), None, false, offline)?;
    let summary = report.summary();
    if !report.failures.is_empty() {
        anyhow::bail!("{summary}");
    }
    Ok(summary)
}

fn check_account_with(
    name: &str,
    probe_model: Option<&str>,
    offline: bool,
    check: impl FnOnce(&str, Option<&str>, bool) -> anyhow::Result<AccountCheck>,
) -> anyhow::Result<String> {
    if offline {
        anyhow::bail!("离线模式无法查询额度或进行模型测活；未发送任何请求。");
    }
    if let Some(model) = probe_model {
        crate::quota::validate_probe_model(model)?;
    }
    let result = check(name, probe_model, offline)?;
    let requested_probe = probe_model.is_some();
    let failed = result
        .endpoints
        .iter()
        .any(|endpoint| endpoint.status != CheckStatus::Ok)
        || (requested_probe
            && result
                .probe
                .as_ref()
                .is_none_or(|probe| probe.status != CheckStatus::Ok));
    let mut message = format!(
        "{}\n{}\n\n{}",
        if requested_probe {
            "本次手动测活结果（已缓存）"
        } else {
            "本次额度查询结果（未发送模型请求；已缓存）"
        },
        result.summary(),
        result.detail()
    );
    if requested_probe && result.probe.is_none() {
        message.push_str("\n请求了模型实测，但没有收到实测结果。");
    }
    if failed {
        anyhow::bail!("{message}");
    }
    Ok(message)
}

fn report_text(report: crate::model::SwitchReport) -> String {
    let mut result = report.message;
    if let Some(id) = report.backup_id {
        result.push_str(&format!("\n备份：{id}"));
    }
    for path in report.changed_paths {
        result.push_str(&format!(
            "\n{}：{path}",
            if report.applied {
                "已处理"
            } else {
                "计划处理"
            }
        ));
    }
    for warning in report.warnings {
        result.push_str(&format!("\n提示：{warning}"));
    }
    result
}

fn snapshot(service: &Service) -> Snapshot {
    let mut result = Snapshot::default();
    match service.list() {
        Ok(accounts) => result.accounts = accounts,
        Err(error) => result.accounts_error = Some(format!("账号库读取失败：{error:#}")),
    }
    match service.current(Target::Both) {
        Ok(current) => result.current = current,
        Err(error) => result.current_error = Some(format!("读取当前账号失败：{error:#}")),
    }
    match service.backups() {
        Ok(backups) => result.backups = backups,
        Err(error) => result.warnings.push(format!("备份：{error:#}")),
    }
    result.checks = service.doctor();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_slow_operation_does_not_block_submission_or_the_event_loop() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = Worker::spawn(move |_| {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Completion {
                result: Ok("完成".into()),
                snapshot: Some(Snapshot::default()),
                proxy: None,
            }
        })
        .unwrap();
        let start = Instant::now();
        worker.send(Command::Load).unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(matches!(worker.try_recv(), Err(mpsc::TryRecvError::Empty)));
        release_tx.send(()).unwrap();
        let result = worker
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(result.result.unwrap(), "完成");
    }

    #[test]
    fn dry_run_is_not_a_mutating_operation() {
        let command = Command::Switch {
            name: "work".into(),
            target: Target::Cli,
            options: SwitchOptions {
                dry_run: true,
                ..SwitchOptions::default()
            },
        };
        assert!(!command.mutates());
        assert!(Command::Remove {
            name: "work".into()
        }
        .mutates());
    }

    #[test]
    fn rt_worker_passes_secret_text_directly_to_import_api_not_as_a_path() {
        let input = SecretText::new("1//first-fixture 1//second-fixture".into());
        let report = RtImportReport {
            added: vec!["first@example.test".into()],
            updated: vec!["work".into()],
            failures: Vec::new(),
            ..Default::default()
        };
        let expected = report.summary();
        let actual = import_rt_with(&input, false, |raw, name, replace, offline| {
            assert_eq!(raw, "1//first-fixture 1//second-fixture");
            assert_eq!(name, None);
            assert!(!replace);
            assert!(!offline);
            Ok(report)
        })
        .unwrap();
        assert_eq!(actual, expected);
        assert!(actual.contains("新增 1，更新 1，失败 0"));
        assert!(!actual.contains("first-fixture"));
    }

    #[test]
    fn rt_worker_reports_partial_success_as_an_error_with_all_batch_counts() {
        let input = SecretText::new("1//success 1//update 1//failed".into());
        let report = RtImportReport {
            added: vec!["new@example.test".into()],
            updated: vec!["personal".into()],
            failures: vec![crate::model::RtImportFailure {
                index: 3,
                message: "凭据已失效".into(),
            }],
            ..Default::default()
        };
        let error = import_rt_with(&input, false, |_, _, _, _| Ok(report)).unwrap_err();
        let summary = error.to_string();
        assert!(summary.contains("新增 1，更新 1，失败 1"));
        assert!(summary.contains("第 3 个 RT：凭据已失效"));
        assert!(!summary.contains("1//"));
    }

    #[test]
    fn rt_worker_forwards_offline_mode_and_preserves_its_clear_rejection() {
        let input = SecretText::new("1//offline-fixture".into());
        let error = import_rt_with(&input, true, |_, name, replace, offline| {
            assert!(offline);
            assert_eq!(name, None);
            assert!(!replace);
            anyhow::bail!("离线模式无法验证 RT，请关闭离线模式后重试。");
        })
        .unwrap_err();
        assert!(error.to_string().contains("离线模式无法验证 RT"));
        assert!(!error.to_string().contains("offline-fixture"));
    }

    #[test]
    fn rt_command_is_mutating_and_its_debug_output_is_redacted() {
        let command = Command::ImportRt {
            input: SecretText::new("1//WORKER_DEBUG_CANARY".into()),
            offline: false,
        };
        assert!(command.mutates());
        assert!(command.label().contains("RT"));
        assert!(!format!("{command:?}").contains("WORKER_DEBUG_CANARY"));
    }

    fn successful_metadata() -> AccountCheck {
        AccountCheck {
            checked_at: 2_000_000_000,
            endpoints: vec![crate::quota::EndpointResult {
                operation: "fetchAvailableModels".into(),
                status: CheckStatus::Ok,
                detail: "元数据查询成功".into(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn quota_worker_uses_no_probe_and_ignores_old_failed_probe_for_this_query_status() {
        let mut snapshot = successful_metadata();
        snapshot.probe = Some(crate::quota::ProbeResult {
            checked_at: 1_700_000_000,
            model: "old-catalog-model".into(),
            status: CheckStatus::Forbidden,
            detail: "上次请求失败".into(),
        });
        let response = check_account_with("work", None, false, |name, model, offline| {
            assert_eq!(name, "work");
            assert!(model.is_none());
            assert!(!offline);
            Ok(snapshot)
        })
        .unwrap();
        assert!(response.contains("未发送模型请求"));
        assert!(response.contains("old-catalog-model"));
        assert!(response.contains("上次"));
    }

    #[test]
    fn quota_worker_rejects_offline_before_invoking_any_api() {
        for model in [None, Some("catalog-model")] {
            let called = std::cell::Cell::new(false);
            let error = check_account_with("work", model, true, |_, _, _| {
                called.set(true);
                Ok(successful_metadata())
            })
            .unwrap_err();
            assert!(!called.get());
            assert!(error.to_string().contains("离线模式"));
            assert!(error.to_string().contains("未发送任何请求"));
        }
    }

    #[test]
    fn quota_worker_forwards_exact_manual_model_and_returns_failed_probe_details() {
        let mut snapshot = successful_metadata();
        snapshot.probe = Some(crate::quota::ProbeResult {
            checked_at: 2_000_000_001,
            model: "chosen-catalog-model".into(),
            status: CheckStatus::RateLimited,
            detail: "当前模型额度不足".into(),
        });
        let error = check_account_with(
            "work",
            Some("chosen-catalog-model"),
            false,
            |name, model, offline| {
                assert_eq!(name, "work");
                assert_eq!(model, Some("chosen-catalog-model"));
                assert!(!offline);
                Ok(snapshot)
            },
        )
        .unwrap_err();
        let report = error.to_string();
        assert!(report.contains("已缓存"));
        assert!(report.contains("当前模型额度不足"));
        assert!(report.contains("chosen-catalog-model"));
    }

    #[test]
    fn quota_worker_reports_metadata_failure_even_without_a_probe() {
        let mut snapshot = successful_metadata();
        snapshot.endpoints[0].status = CheckStatus::NetworkError;
        snapshot.endpoints[0].detail = "连接超时，结果未知".into();
        let error = check_account_with("work", None, false, |_, _, _| Ok(snapshot)).unwrap_err();
        assert!(error.to_string().contains("连接超时，结果未知"));
    }

    #[test]
    fn requested_probe_without_a_result_cannot_be_reported_as_success() {
        let error = check_account_with("work", Some("catalog-model"), false, |_, _, _| {
            Ok(successful_metadata())
        })
        .unwrap_err();
        assert!(error.to_string().contains("没有收到实测结果"));
    }

    #[test]
    fn an_empty_probe_model_never_reaches_the_api() {
        let error = check_account_with("work", Some("  "), false, |_, _, _| {
            panic!("空模型不应发出请求");
        })
        .unwrap_err();
        assert!(error.to_string().contains("模型 ID"));
    }
}
