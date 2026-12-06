//! Shared application operations used by both CLI and TUI.

use std::collections::BTreeSet;
#[cfg(test)]
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::{
    account,
    model::{
        Account, AccountSummary, AppConfig, BackupInfo, CheckItem, Credential, CurrentAccount,
        NamedAccountCheck, RtImportFailure, RtImportReport, SwitchOptions, SwitchReport, Target,
    },
    network::RequestProxy,
    oauth, platform,
    quota::{self, AccountCheck, CheckStatus, EndpointResult, ProbeResult},
    store::{self, Store},
    switcher, weekly,
};

#[derive(Clone)]
pub struct Service {
    config: AppConfig,
}

impl Service {
    pub fn new(config: AppConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub(crate) fn request_proxy(&self) -> Result<RequestProxy> {
        RequestProxy::load(&self.config.data_dir)
    }

    pub(crate) fn save_request_proxy(&self, proxy: &RequestProxy) -> Result<()> {
        proxy.save(&self.config.data_dir)
    }

    fn online_proxy(&self, offline: bool) -> Result<RequestProxy> {
        if offline {
            return Ok(RequestProxy::default());
        }
        self.request_proxy()
    }

    fn store(&self) -> Store {
        Store::new(self.config.data_dir.clone())
    }

    pub fn list(&self) -> Result<Vec<AccountSummary>> {
        Ok(self
            .store()
            .load()?
            .accounts
            .into_values()
            .map(|a| AccountSummary {
                name: a.name,
                email: a.credential.email,
                expires_at: a.credential.expires_at,
                saved_at: a.saved_at,
                check: a.check,
            })
            .collect())
    }

    pub fn current(&self, target: Target) -> Result<Vec<CurrentAccount>> {
        let accounts = self.store().load()?.accounts;
        platform::inspect(&self.config, target)?
            .into_iter()
            .map(|source| {
                let matched = accounts
                    .values()
                    .find(|a| a.credential.refresh_token == source.credential.refresh_token);
                Ok(CurrentAccount {
                    source: source.source,
                    target: source.target,
                    name: matched.map(|a| a.name.clone()),
                    email: if source.credential.email.is_empty() {
                        matched.map_or_else(String::new, |a| a.credential.email.clone())
                    } else {
                        source.credential.email
                    },
                })
            })
            .collect()
    }

    /// An empty alias selects the saved identity or a new name based on the local login.
    pub fn save_current(&self, name: &str, target: Target, replace: bool) -> Result<String> {
        if !name.is_empty() {
            account::validate_name(name)?;
        } else if replace {
            bail!("要覆盖同名账号，请先指定账号别名。");
        }
        let store = self.store();
        let _lock = store.lock()?;
        let mut state = store.load()?;
        if state.accounts.contains_key(name) && !replace {
            bail!("账号 {name} 已存在；覆盖时请明确使用 --replace。");
        }
        let mut credential = platform::capture(&self.config, target)?;
        let name = if name.is_empty() {
            local_login_name(&state, &credential)?
        } else {
            name.to_owned()
        };
        let saved_at = chrono::Utc::now().timestamp();
        if let Some(old) = state
            .accounts
            .get_mut(&name)
            .filter(|old| old.credential.same_account(&credential))
        {
            if replace {
                old.check = None;
            } else if credential.refresh_token == old.credential.refresh_token {
                // A local login can contain only the refresh token. Keep the
                // usable metadata already saved for that same authorization.
                if credential.email.is_empty() {
                    credential.email.clone_from(&old.credential.email);
                }
                if credential.oauth_client_key.is_none() {
                    credential
                        .oauth_client_key
                        .clone_from(&old.credential.oauth_client_key);
                }
                if credential.access_token.is_empty() && !old.credential.access_token.is_empty() {
                    credential
                        .access_token
                        .clone_from(&old.credential.access_token);
                    credential.expires_at = old.credential.expires_at;
                }
            }
            old.credential = credential;
            old.saved_at = saved_at;
        } else {
            state.accounts.insert(
                name.clone(),
                Account {
                    weekly_history: Vec::new(),
                    check: None,
                    name: name.clone(),
                    credential,
                    saved_at,
                },
            );
        }
        store.write(&state)?;
        Ok(format!("已保存当前 {} 账号为 {name}。", target.label()))
    }

    /// Validate pasted Refresh Tokens online before admitting accounts to the store.
    pub fn import_rt(
        &self,
        input: &str,
        name: Option<&str>,
        replace: bool,
        offline: bool,
    ) -> Result<RtImportReport> {
        let proxy = self.online_proxy(offline)?;
        self.import_rt_with_checks(
            input,
            name,
            replace,
            offline,
            |rt| oauth::validate_refresh_token_with_proxy(rt, &proxy),
            |credential| quota::query_with_proxy(credential, &proxy),
        )
    }

    #[cfg(test)]
    pub(crate) fn import_rt_using(
        &self,
        input: &str,
        name: Option<&str>,
        replace: bool,
        offline: bool,
        validate: impl FnMut(&str) -> Result<Credential>,
    ) -> Result<RtImportReport> {
        self.import_rt_with_checks(input, name, replace, offline, validate, |_| {
            check_failure("测试未执行网络查询。".into())
        })
    }

    fn import_rt_with_checks(
        &self,
        input: &str,
        name: Option<&str>,
        replace: bool,
        offline: bool,
        mut validate: impl FnMut(&str) -> Result<Credential>,
        mut query: impl FnMut(&Credential) -> AccountCheck,
    ) -> Result<RtImportReport> {
        if offline {
            bail!("RT 导入需要联网验证并获取真实邮箱；请先关闭离线模式。");
        }
        let tokens = account::parse_refresh_tokens(input)?;
        if let Some(name) = name {
            account::validate_name(name)?;
            if tokens.len() != 1 {
                bail!("--name 只适用于单个 RT；批量导入使用验证后的邮箱。");
            }
        }
        let mut report = RtImportReport::default();
        for (index, token) in tokens.iter().enumerate() {
            let result = (|| -> Result<(Vec<String>, bool, AccountCheck)> {
                // Capture affected credentials before networking so a delayed import
                // cannot overwrite another operation's newer token for the same identity.
                let before = self.store().load()?;
                // Do not hold the account-file lock during a network request.
                let mut credential = validate(token)?;
                if credential.email.is_empty()
                    || credential.access_token.is_empty()
                    || credential.expires_at <= chrono::Utc::now().timestamp()
                {
                    bail!("RT 验证没有返回可用的账号身份与凭据，未保存。");
                }
                // A metadata failure is a saved observation, not a failed RT import.
                // This path never invokes a generation endpoint.
                let mut check = query(&credential);
                let mut history = before
                    .accounts
                    .values()
                    .filter(|entry| {
                        entry
                            .credential
                            .email
                            .eq_ignore_ascii_case(&credential.email)
                            || (entry.credential.email.is_empty()
                                && entry.credential.refresh_token == *token)
                    })
                    .max_by_key(|entry| entry.check.as_ref().map(|reading| reading.checked_at))
                    .map(|entry| entry.weekly_history.clone())
                    .unwrap_or_default();
                weekly::observe(&self.config, &credential, &mut check, &mut history);
                if let Some(project) = &check.project_id {
                    credential.project_id = Some(project.clone());
                }
                let store = self.store();
                let _lock = store.lock()?;
                let mut state = store.load()?;
                ensure_import_unchanged(&before, &state, token, &credential, name)?;
                let conflicts: Vec<&str> = state
                    .accounts
                    .values()
                    .filter(|existing| {
                        (existing.credential.refresh_token == *token
                            || existing.credential.refresh_token == credential.refresh_token)
                            && !existing.credential.email.is_empty()
                            && !existing
                                .credential
                                .email
                                .eq_ignore_ascii_case(&credential.email)
                    })
                    .map(|existing| existing.name.as_str())
                    .collect();
                if !conflicts.is_empty() {
                    bail!(
                        "RT 与已保存账号 {} 的邮箱不一致，未覆盖任何记录；请先核对原账号信息。",
                        conflicts.join("、")
                    );
                }
                let matching: Vec<String> = state
                    .accounts
                    .values()
                    .filter(|existing| {
                        existing.credential.refresh_token == *token
                            || existing.credential.refresh_token == credential.refresh_token
                            || (!existing.credential.email.is_empty()
                                && existing
                                    .credential
                                    .email
                                    .eq_ignore_ascii_case(&credential.email))
                    })
                    .map(|existing| existing.name.clone())
                    .collect();
                if !matching.is_empty() {
                    for alias in &matching {
                        let entry = state
                            .accounts
                            .get_mut(alias)
                            .expect("matched account exists");
                        let mut updated = credential.clone();
                        if updated.project_id.is_none() {
                            updated.project_id = entry.credential.project_id.clone();
                        }
                        entry.credential = updated;
                        entry.weekly_history = history.clone();
                        entry.check = Some(check.clone());
                        entry.saved_at = chrono::Utc::now().timestamp();
                    }
                    store.write(&state)?;
                    return Ok((matching, true, check));
                }
                let alias = match name {
                    Some(name) => name.to_string(),
                    None => default_account_name(&state, &credential.email)?,
                };
                account::validate_name(&alias)?;
                let existed = state.accounts.contains_key(&alias);
                if existed && !replace {
                    bail!("账号别名 {alias} 已用于其他账号；请更换别名或明确使用 --replace。");
                }
                state.accounts.insert(
                    alias.clone(),
                    Account {
                        weekly_history: history,
                        check: Some(check.clone()),
                        name: alias.clone(),
                        credential,
                        saved_at: chrono::Utc::now().timestamp(),
                    },
                );
                store.write(&state)?;
                Ok((vec![alias], existed, check))
            })();
            match result {
                Ok((names, updated, check)) => {
                    let destination = if updated {
                        &mut report.updated
                    } else {
                        &mut report.added
                    };
                    for name in names {
                        report.checks.retain(|item| item.name != name);
                        report.checks.push(NamedAccountCheck {
                            name: name.clone(),
                            check: check.clone(),
                        });
                        if !destination.contains(&name) {
                            destination.push(name);
                        }
                    }
                }
                Err(error) => {
                    let mut message = format!("{error:#}");
                    for secret in &tokens {
                        message = message.replace(secret, "[RT 已隐藏]");
                    }
                    report.failures.push(RtImportFailure {
                        index: index + 1,
                        message,
                    });
                }
            }
        }
        Ok(report)
    }

    /// Check metadata, and only probe a model when the caller explicitly selects one.
    pub fn check_account(
        &self,
        name: &str,
        probe_model: Option<&str>,
        offline: bool,
    ) -> Result<AccountCheck> {
        let proxy = self.online_proxy(offline)?;
        self.check_account_using(name, probe_model, offline, &proxy)
    }

    fn check_account_using(
        &self,
        name: &str,
        probe_model: Option<&str>,
        offline: bool,
        backend: &impl CheckBackend,
    ) -> Result<AccountCheck> {
        if offline {
            bail!("额度查询和模型测活需要联网；请关闭离线模式。账号详情可查看上次结果。");
        }
        if let Some(model) = probe_model {
            quota::validate_probe_model(model)?;
        }
        let store = self.store();
        let original = store
            .load()?
            .accounts
            .remove(name)
            .with_context(|| format!("没有保存名为 {name} 的账号。"))?;
        // No account-file lock while waiting for HTTP requests.
        let mut credential = original.credential.clone();
        let mut check = match backend.refresh(&credential, false) {
            Ok(next) => {
                ensure_same_identity(&credential, &next)?;
                credential = next;
                let first = backend.query(&credential);
                if first
                    .endpoints
                    .iter()
                    .any(|endpoint| endpoint.status == CheckStatus::AuthRequired)
                {
                    // Retry metadata once after a forced access-token refresh.
                    match backend.refresh(&credential, true) {
                        Ok(next) => {
                            ensure_same_identity(&credential, &next)?;
                            credential = next;
                            backend.query(&credential)
                        }
                        Err(error) => check_failure(redact_error(&error, &credential)),
                    }
                } else {
                    first
                }
            }
            Err(error) => check_failure(redact_error(&error, &credential)),
        };
        if let Some(project) = &check.project_id {
            credential.project_id = Some(project.clone());
        }
        if let Some(model) = probe_model {
            if check.endpoints.iter().any(|endpoint| {
                endpoint.operation == "OAuth" || endpoint.status == CheckStatus::AuthRequired
            }) {
                check.probe = Some(ProbeResult {
                    checked_at: chrono::Utc::now().timestamp(),
                    model: model.into(),
                    status: CheckStatus::AuthRequired,
                    detail: "认证检查未完成，本次未发送模型请求。".into(),
                });
            } else {
                check.probe = Some(backend.probe(&credential, model));
            }
        } else if let Some(previous) = &original.check {
            check.probe = previous.probe.clone();
        }
        let mut history = original.weekly_history.clone();
        weekly::observe(&self.config, &credential, &mut check, &mut history);
        let _lock = store.lock()?;
        let mut state = store.load()?;
        let current = state
            .accounts
            .get_mut(name)
            .context("检测期间账号已被删除或重命名；未写回结果，请重新选择账号。");
        let current = current?;
        if current.credential != original.credential || current.saved_at != original.saved_at {
            bail!("检测期间账号凭据已被其他操作更新；未覆盖新数据，请重新检测。");
        }
        // A more recent concurrent observation wins even when credentials did not change.
        if serde_json::to_value(&current.check)? != serde_json::to_value(&original.check)? {
            // Only the observation changed. Preserve that observation, but do not
            // throw away rotated credentials while the stored credentials still
            // match exactly the ones this refresh started with.
            if current.credential != credential {
                current.credential = credential;
                store.write(&state)?;
                bail!(
                    "检测期间结果已更新；已保存本次刷新凭据并保留其他操作的检测结果，请查看详情。"
                );
            }
            bail!("检测期间已有其他操作更新结果；未覆盖，请查看最新账号详情。");
        }
        current.credential = credential;
        current.weekly_history = history;
        current.check = Some(check.clone());
        store.write(&state)?;
        Ok(check)
    }

    pub fn rename(&self, old: &str, new: &str) -> Result<()> {
        account::validate_name(new)?;
        let store = self.store();
        let _lock = store.lock()?;
        let mut state = store.load()?;
        if old != new && state.accounts.contains_key(new) {
            bail!("账号名称 {new} 已被使用。");
        }
        let mut entry = state
            .accounts
            .remove(old)
            .with_context(|| format!("没有保存名为 {old} 的账号。"))?;
        entry.name = new.into();
        state.accounts.insert(new.into(), entry);
        store.write(&state)
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        let store = self.store();
        let _lock = store.lock()?;
        let mut state = store.load()?;
        if state.accounts.remove(name).is_none() {
            bail!("没有保存名为 {name} 的账号。");
        }
        store.write(&state)
    }

    pub fn switch(
        &self,
        name: &str,
        target: Target,
        options: &SwitchOptions,
    ) -> Result<SwitchReport> {
        let store = self.store();
        // A preview must not create the account directory or its lock file.
        let _lock = if options.dry_run {
            None
        } else {
            Some(store.lock()?)
        };
        let mut state = store.load()?;
        let entry = state
            .accounts
            .get(name)
            .with_context(|| format!("没有保存名为 {name} 的账号。"))?;
        let credential = entry.credential.clone();
        if options.dry_run {
            let mut report = switcher::switch(&self.config, &credential, target, options, &[])?;
            if oauth::needs_refresh(&credential) {
                report
                    .warnings
                    .push("正式切换前需要刷新 Token；预览没有请求网络。".into());
            }
            return Ok(report);
        }
        switcher::preflight(&self.config, target, options.allow_running)?;
        let refreshed = oauth::refresh_if_needed_with_proxy(&credential, options.offline, || {
            self.request_proxy()
        })?;
        state
            .accounts
            .get_mut(name)
            .expect("entry checked")
            .credential = refreshed.clone();
        let extra_files = vec![(store.path(), store::encode_store(&state)?)];
        let mut report = switcher::switch(&self.config, &refreshed, target, options, &extra_files)?;
        if report.applied {
            report.message = format!(
                "已将 {} 凭据切换为 {name}，并完成回读校验。",
                target.label()
            );
        }
        Ok(report)
    }

    pub fn backups(&self) -> Result<Vec<BackupInfo>> {
        switcher::list_backups(&self.config)
    }

    pub fn restore(&self, id: &str, allow_running: bool) -> Result<SwitchReport> {
        let store = self.store();
        let _lock = store.lock()?;
        switcher::restore(&self.config, id, allow_running)
    }

    pub fn doctor(&self) -> Vec<CheckItem> {
        let mut checks = platform::diagnose(&self.config);
        checks.push(oauth::client_check());
        checks
    }
}

trait CheckBackend {
    fn refresh(&self, credential: &Credential, force: bool) -> Result<Credential>;
    fn query(&self, credential: &Credential) -> AccountCheck;
    fn probe(&self, credential: &Credential, model: &str) -> ProbeResult;
}

impl CheckBackend for RequestProxy {
    fn refresh(&self, credential: &Credential, force: bool) -> Result<Credential> {
        let mut input = credential.clone();
        if force {
            input.expires_at = 0;
        }
        oauth::refresh_if_needed_with_proxy(&input, false, || Ok(self.clone()))
    }
    fn query(&self, credential: &Credential) -> AccountCheck {
        quota::query_with_proxy(credential, self)
    }
    fn probe(&self, credential: &Credential, model: &str) -> ProbeResult {
        quota::probe_with_proxy(credential, model, self)
    }
}

fn ensure_import_unchanged(
    before: &crate::model::AccountStore,
    current: &crate::model::AccountStore,
    input_rt: &str,
    verified: &Credential,
    explicit_name: Option<&str>,
) -> Result<()> {
    let relevant = |entry: &Account| {
        entry.credential.refresh_token == input_rt
            || entry.credential.refresh_token == verified.refresh_token
            || (!entry.credential.email.is_empty()
                && entry.credential.email.eq_ignore_ascii_case(&verified.email))
            || explicit_name == Some(entry.name.as_str())
    };
    let names: BTreeSet<_> = before
        .accounts
        .values()
        .chain(current.accounts.values())
        .filter(|entry| relevant(entry))
        .map(|entry| entry.name.as_str())
        .collect();
    for name in names {
        match (before.accounts.get(name), current.accounts.get(name)) {
            (Some(old), Some(new))
                if old.credential == new.credential
                    && old.saved_at == new.saved_at
                    && serde_json::to_value(&old.check)? == serde_json::to_value(&new.check)? => {}
            _ => bail!(
                "导入验证期间相关账号已被其他操作新增、删除或更新；未覆盖新数据，请重新导入。"
            ),
        }
    }
    Ok(())
}

fn ensure_same_identity(previous: &Credential, next: &Credential) -> Result<()> {
    account::validate_credential(next)?;
    if !previous.email.is_empty() && !previous.email.eq_ignore_ascii_case(&next.email) {
        bail!("刷新后的邮箱与保存账号不一致；已停止检测且未覆盖凭据。");
    }
    Ok(())
}

fn redact_error(error: &anyhow::Error, credential: &Credential) -> String {
    let mut message = format!("认证检查未完成：{error:#}");
    for secret in [
        Some(credential.refresh_token.as_str()),
        Some(credential.access_token.as_str()),
        credential.id_token.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !secret.is_empty() {
            message = message.replace(secret, "[凭据已隐藏]");
        }
    }
    message
        .chars()
        .filter(|c| !c.is_control())
        .take(500)
        .collect()
}

fn check_failure(message: String) -> AccountCheck {
    AccountCheck {
        checked_at: chrono::Utc::now().timestamp(),
        checked_at_ms: None,
        tier: None,
        project_id: None,
        models: vec![],
        groups: vec![],
        probe: None,
        endpoints: vec![EndpointResult {
            operation: "OAuth".into(),
            status: CheckStatus::Unknown,
            detail: message,
        }],
    }
}

fn local_login_name(state: &crate::model::AccountStore, login: &Credential) -> Result<String> {
    let same_token = |account: &Account| account.credential.refresh_token == login.refresh_token;
    let has_token_match = state.accounts.values().any(same_token);
    let has_email = account::is_email(&login.email);
    let mut matching = state.accounts.values().filter(|account| {
        if has_token_match {
            same_token(account)
        } else {
            has_email && account.credential.email.eq_ignore_ascii_case(&login.email)
        }
    });
    let Some(account) = matching.next() else {
        return default_account_name(state, &login.email);
    };
    if !account.credential.same_account(login) {
        bail!("本机登录的邮箱与相同凭据的已保存账号不一致，请核对账号。");
    }
    if matching.next().is_some() {
        bail!("此登录已有多个别名，请指定要更新的别名并启用覆盖。");
    }
    Ok(account.name.clone())
}

fn default_account_name(state: &crate::model::AccountStore, email: &str) -> Result<String> {
    let mut base: String = email
        .chars()
        .filter(|character| character.is_alphanumeric() || ".@+-_".contains(*character))
        .take(96)
        .collect();
    if !account::is_email(email) || account::validate_name(&base).is_err() {
        base = "本机账号".into();
    }
    for sequence in 0..=state.accounts.len() {
        let suffix = if sequence == 0 {
            String::new()
        } else {
            format!("-{sequence}")
        };
        let prefix: String = base.chars().take(96 - suffix.chars().count()).collect();
        let candidate = format!("{prefix}{suffix}");
        if !state.accounts.contains_key(&candidate) {
            account::validate_name(&candidate)?;
            return Ok(candidate);
        }
    }
    bail!("无法为账号生成可用别名，请指定账号别名。");
}

#[cfg(test)]
mod rt_import_tests {
    use super::*;
    use crate::model::{DesktopMode, KeyringMode, SecretText};
    use std::cell::RefCell;

    fn service(root: &Path) -> Service {
        Service::new(AppConfig {
            data_dir: root.join("store"),
            gemini_dir: root.join("gemini"),
            config_dir: root.join("config"),
            db_path: None,
            keyring: KeyringMode::Off,
            desktop_mode: DesktopMode::Native,
        })
    }
    fn verified(rt: &str, email: &str) -> Credential {
        Credential {
            access_token: "synthetic-access".into(),
            refresh_token: rt.into(),
            expires_at: chrono::Utc::now().timestamp() + 3600,
            email: email.into(),
            id_token: None,
            auth_method: "consumer".into(),
            oauth_client_key: Some("antigravity_enterprise".into()),
            project_id: None,
            is_gcp_tos: false,
        }
    }
    fn existing(service: &Service, alias: &str, credential: Credential) {
        let store = service.store();
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        state.accounts.insert(
            alias.into(),
            Account {
                weekly_history: vec![],
                check: None,
                name: alias.into(),
                credential,
                saved_at: 1,
            },
        );
        store.write(&state).unwrap();
    }

    #[test]
    fn raw_rt_import_saves_verified_identity_immediately() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        let report = service
            .import_rt_using("1//synthetic-alpha", None, false, false, |rt| {
                Ok(verified(rt, "verified@example.test"))
            })
            .unwrap();
        assert_eq!(report.added, vec!["verified@example.test"]);
        let state = service.store().load().unwrap();
        let account = &state.accounts["verified@example.test"];
        assert_eq!(account.credential.access_token, "synthetic-access");
        assert!(!oauth::needs_refresh(&account.credential));
        assert!(!service.config.gemini_dir.exists());
        assert!(!report.summary().contains("1//"));
    }

    #[test]
    fn batch_rt_import_deduplicates_and_keeps_only_verified_successes() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        let calls = RefCell::new(Vec::new());
        let report = service
            .import_rt_using(
                "1//alpha\n1//alpha\n1//bad\n1//beta",
                None,
                false,
                false,
                |rt| {
                    calls.borrow_mut().push(rt.to_string());
                    if rt == "1//bad" {
                        bail!("模拟失败包含 {rt}");
                    }
                    Ok(verified(
                        rt,
                        if rt == "1//alpha" {
                            "alpha@example.test"
                        } else {
                            "beta@example.test"
                        },
                    ))
                },
            )
            .unwrap();
        assert_eq!(*calls.borrow(), vec!["1//alpha", "1//bad", "1//beta"]);
        assert_eq!(report.success_count(), 2);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].index, 2);
        assert!(!report.summary().contains("1//bad"));
        assert_eq!(service.store().load().unwrap().accounts.len(), 2);
    }

    #[test]
    fn repeated_rt_identity_updates_existing_alias_without_duplicates() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        let mut previous = verified("1//old", "work@example.test");
        previous.project_id = Some("existing-project".into());
        existing(&service, "work", previous);
        let report = service
            .import_rt_using("1//new", Some("another-name"), false, false, |_| {
                Ok(verified("1//rotated", "WORK@example.test"))
            })
            .unwrap();
        assert!(report.added.is_empty());
        assert_eq!(report.updated, vec!["work"]);
        let state = service.store().load().unwrap();
        assert_eq!(state.accounts.len(), 1);
        assert_eq!(
            state.accounts["work"].credential.refresh_token,
            "1//rotated"
        );
        assert_eq!(
            state.accounts["work"].credential.project_id.as_deref(),
            Some("existing-project")
        );
    }

    #[test]
    fn failed_rt_validation_does_not_create_account_store() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        let report = service
            .import_rt_using("1//bad", None, false, false, |_| {
                bail!("模拟 invalid_grant")
            })
            .unwrap();
        assert_eq!(report.success_count(), 0);
        assert_eq!(report.failures.len(), 1);
        assert!(!service.config.data_dir.exists());
    }

    #[test]
    fn offline_rt_import_and_ambiguous_name_never_call_validator() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        assert!(service
            .import_rt_using("1//alpha", None, false, true, |_| panic!(
                "offline must not use network"
            ))
            .is_err());
        assert!(service
            .import_rt_using("1//alpha\n1//beta", Some("work"), false, false, |_| panic!(
                "invalid batch alias must not use network"
            ))
            .is_err());
        assert!(!service.config.data_dir.exists());
    }

    #[test]
    fn rt_alias_collision_requires_explicit_replacement() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        existing(&service, "work", verified("1//old", "other@example.test"));
        let report = service
            .import_rt_using("1//new", Some("work"), false, false, |rt| {
                Ok(verified(rt, "new@example.test"))
            })
            .unwrap();
        assert_eq!(report.failures.len(), 1);
        assert_eq!(
            service.store().load().unwrap().accounts["work"]
                .credential
                .email,
            "other@example.test"
        );
        let report = service
            .import_rt_using("1//new", Some("work"), true, false, |rt| {
                Ok(verified(rt, "new@example.test"))
            })
            .unwrap();
        assert_eq!(report.updated, vec!["work"]);
        assert_eq!(
            service.store().load().unwrap().accounts["work"]
                .credential
                .email,
            "new@example.test"
        );
    }

    #[test]
    fn rt_network_validation_does_not_hold_account_store_lock() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        existing(&service, "old", verified("1//old", "old@example.test"));
        let report = service
            .import_rt_using("1//new", None, false, false, |rt| {
                let store = service.store();
                let _lock = store.lock()?;
                Ok(verified(rt, "new@example.test"))
            })
            .unwrap();
        assert_eq!(report.added, vec!["new@example.test"]);
    }

    #[test]
    fn long_verified_email_gets_unique_alias_without_losing_identity() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        let first = format!("{}@{}.one.test", "a".repeat(60), "b".repeat(48));
        let second = format!("{}@{}.two.test", "a".repeat(60), "b".repeat(48));
        let one = service
            .import_rt_using("1//long-one", None, false, false, |rt| {
                Ok(verified(rt, &first))
            })
            .unwrap();
        let two = service
            .import_rt_using("1//long-two", None, false, false, |rt| {
                Ok(verified(rt, &second))
            })
            .unwrap();
        assert_eq!(one.added.len(), 1);
        assert_eq!(two.added.len(), 1);
        assert_ne!(one.added, two.added);
        let state = service.store().load().unwrap();
        assert_eq!(state.accounts[&one.added[0]].credential.email, first);
        assert_eq!(state.accounts[&two.added[0]].credential.email, second);
        assert!(state
            .accounts
            .keys()
            .all(|name| account::validate_name(name).is_ok()));
        let repeated = service
            .import_rt_using("1//long-rotated", None, false, false, |rt| {
                Ok(verified(rt, &first))
            })
            .unwrap();
        assert_eq!(repeated.updated, one.added);
        assert_eq!(service.store().load().unwrap().accounts.len(), 2);
    }

    #[test]
    fn conflicting_rt_and_email_matches_do_not_overwrite_either_identity() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        let mut alice = verified("1//alice", "alice@example.test");
        alice.project_id = Some("alice-project".into());
        existing(&service, "alice", alice);
        existing(&service, "bob", verified("1//bob", "bob@example.test"));
        let before = std::fs::read(service.store().path()).unwrap();
        let report = service
            .import_rt_using("1//alice", None, true, false, |_| {
                Ok(verified("1//rotated-bob", "bob@example.test"))
            })
            .unwrap();
        assert_eq!(report.success_count(), 0);
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].message.contains("邮箱不一致"));
        assert!(!report.summary().contains("1//alice"));
        assert_eq!(std::fs::read(service.store().path()).unwrap(), before);
    }

    #[test]
    fn generated_email_alias_does_not_overwrite_a_different_accounts_custom_alias() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        existing(
            &service,
            "bob@example.test",
            verified("1//alice", "alice@example.test"),
        );
        let report = service
            .import_rt_using("1//bob", None, false, false, |rt| {
                Ok(verified(rt, "bob@example.test"))
            })
            .unwrap();
        assert_eq!(report.added.len(), 1);
        assert_ne!(report.added[0], "bob@example.test");
        let state = service.store().load().unwrap();
        assert_eq!(
            state.accounts["bob@example.test"].credential.email,
            "alice@example.test"
        );
        assert_eq!(
            state.accounts[&report.added[0]].credential.email,
            "bob@example.test"
        );
    }

    #[test]
    fn secret_input_debug_never_shows_refresh_token() {
        let input = SecretText::new("1//never-log-this".into());
        assert_eq!(input.as_str(), "1//never-log-this");
        assert!(!format!("{input:?}").contains("never-log"));
    }

    fn observed(status: CheckStatus) -> AccountCheck {
        AccountCheck {
            checked_at: chrono::Utc::now().timestamp(),
            checked_at_ms: None,
            tier: Some("test-tier".into()),
            project_id: Some("test-project".into()),
            models: vec![quota::ModelQuota {
                id: "fixture-model".into(),
                display_name: "测试模型".into(),
                remaining_fraction: Some(0.42),
                reset_time: None,
                disabled: false,
            }],
            groups: vec![],
            probe: None,
            endpoints: vec![EndpointResult {
                operation: "fetchAvailableModels".into(),
                status,
                detail: "合成查询结果".into(),
            }],
        }
    }

    struct MockChecks<'a> {
        refresh_calls: RefCell<Vec<bool>>,
        query_calls: std::cell::Cell<usize>,
        probe_calls: std::cell::Cell<usize>,
        replies: RefCell<std::collections::VecDeque<AccountCheck>>,
        refresh_error: bool,
        on_query: Option<Box<dyn Fn() + 'a>>,
    }
    impl MockChecks<'_> {
        fn new(replies: Vec<AccountCheck>) -> Self {
            Self {
                refresh_calls: RefCell::new(vec![]),
                query_calls: std::cell::Cell::new(0),
                probe_calls: std::cell::Cell::new(0),
                replies: RefCell::new(replies.into()),
                refresh_error: false,
                on_query: None,
            }
        }
    }
    impl CheckBackend for MockChecks<'_> {
        fn refresh(&self, credential: &Credential, force: bool) -> Result<Credential> {
            self.refresh_calls.borrow_mut().push(force);
            if self.refresh_error {
                bail!(
                    "网络测试失败：{} {}",
                    credential.refresh_token,
                    credential.access_token
                );
            }
            let mut next = credential.clone();
            if force {
                next.access_token = "rotated-access".into();
                next.refresh_token = "1//rotated".into();
            }
            Ok(next)
        }
        fn query(&self, _: &Credential) -> AccountCheck {
            self.query_calls.set(self.query_calls.get() + 1);
            if let Some(callback) = &self.on_query {
                callback();
            }
            self.replies
                .borrow_mut()
                .pop_front()
                .expect("unexpected metadata retry")
        }
        fn probe(&self, _: &Credential, model: &str) -> ProbeResult {
            self.probe_calls.set(self.probe_calls.get() + 1);
            ProbeResult {
                checked_at: chrono::Utc::now().timestamp(),
                model: model.into(),
                status: CheckStatus::Ok,
                detail: "合成响应成功".into(),
            }
        }
    }

    #[test]
    fn rt_import_queries_without_store_lock_and_keeps_account_on_quota_failure() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        let calls = std::cell::Cell::new(0);
        let report = service
            .import_rt_with_checks(
                "1//quota",
                None,
                false,
                false,
                |rt| Ok(verified(rt, "quota@example.test")),
                |credential| {
                    assert_eq!(credential.email, "quota@example.test");
                    let store = service.store();
                    let _lock = store.lock().unwrap();
                    calls.set(calls.get() + 1);
                    observed(CheckStatus::NetworkError)
                },
            )
            .unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(report.success_count(), 1);
        assert!(report.failures.is_empty());
        assert_eq!(report.checks.len(), 1);
        let state = service.store().load().unwrap();
        let saved = &state.accounts["quota@example.test"];
        assert_eq!(saved.credential.project_id.as_deref(), Some("test-project"));
        let check = saved.check.as_ref().unwrap();
        assert!(check.has_failures());
        assert!(check.probe.is_none());
        assert!(!service.config.gemini_dir.exists());
    }

    #[test]
    fn weekly_usage_survives_import_checks_failures_and_rename() {
        use crate::weekly::tests::{conversations, reading, BASE};
        let dir = crate::test_support::temp_dir();
        let service = service(dir.path());
        let user = verified("1//quota-fixture", "quota@example.test");
        conversations(service.config(), &user);
        let reset = BASE + 6 * 86400;
        let import = service
            .import_rt_with_checks(
                "1//quota-fixture",
                Some("初始"),
                false,
                false,
                |_| Ok(user.clone()),
                |_| reading(BASE, 0.97, reset),
            )
            .unwrap();
        assert_eq!(import.added, ["初始"]);
        service.rename("初始", "工作").unwrap();
        let mut failed = observed(CheckStatus::NetworkError);
        failed.checked_at = BASE + 10;
        let backend = MockChecks::new(vec![failed, reading(BASE + 61, 0.91, reset)]);
        service
            .check_account_using("工作", None, false, &backend)
            .unwrap();
        let result = service
            .check_account_using("工作", None, false, &backend)
            .unwrap();
        assert_eq!(backend.probe_calls.get(), 0);
        assert_eq!(
            result.groups[0].buckets[0]
                .weekly_estimate
                .as_ref()
                .unwrap()
                .total_tokens,
            52_500_000
        );
        assert!(result.detail().contains("130.00 美元"));
        assert!(result.detail().contains("估算可信度：低"));
        let reimport = service
            .import_rt_with_checks(
                "1//quota-fixture",
                None,
                false,
                false,
                |_| Ok(user.clone()),
                |_| reading(BASE + 65, 0.91, reset),
            )
            .unwrap();
        assert_eq!(reimport.updated, ["工作"]);
        let snapshot = service.list().unwrap().remove(0).check.unwrap();
        assert_eq!(
            serde_json::to_value(&snapshot).unwrap()["groups"][0]["buckets"][0]["weekly_estimate"]
                ["confidence"],
            "low"
        );
        assert_eq!(
            serde_json::to_value(snapshot).unwrap()["groups"][0]["buckets"][0]["weekly_estimate"]
                ["remaining_tokens"],
            47_775_000
        );
    }

    #[test]
    fn failed_rt_authentication_never_queries_metadata() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        let report = service
            .import_rt_with_checks(
                "1//invalid",
                None,
                false,
                false,
                |_| bail!("合成认证失败"),
                |_| panic!("unverified RT must not reach quota API"),
            )
            .unwrap();
        assert_eq!(report.failures.len(), 1);
        assert!(report.checks.is_empty());
        assert!(!service.config.data_dir.exists());
    }

    #[test]
    fn metadata_401_refreshes_once_and_saves_rotated_credentials_without_probe() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        existing(&service, "work", verified("1//work", "work@example.test"));
        let fake = MockChecks::new(vec![
            observed(CheckStatus::AuthRequired),
            observed(CheckStatus::Ok),
        ]);
        let check = service
            .check_account_using("work", None, false, &fake)
            .unwrap();
        assert_eq!(*fake.refresh_calls.borrow(), vec![false, true]);
        assert_eq!(fake.query_calls.get(), 2);
        assert_eq!(fake.probe_calls.get(), 0);
        assert!(check.probe.is_none());
        assert!(!check.has_failures());
        let saved = service
            .store()
            .load()
            .unwrap()
            .accounts
            .remove("work")
            .unwrap();
        assert_eq!(saved.credential.refresh_token, "1//rotated");
        assert_eq!(saved.credential.access_token, "rotated-access");
        assert!(saved.check.is_some());
    }

    #[test]
    fn repeated_metadata_401_stops_and_does_not_send_requested_probe() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        existing(&service, "work", verified("1//work", "work@example.test"));
        let fake = MockChecks::new(vec![
            observed(CheckStatus::AuthRequired),
            observed(CheckStatus::AuthRequired),
        ]);
        let check = service
            .check_account_using("work", Some("fixture-model"), false, &fake)
            .unwrap();
        assert_eq!(*fake.refresh_calls.borrow(), vec![false, true]);
        assert_eq!(fake.query_calls.get(), 2);
        assert_eq!(fake.probe_calls.get(), 0);
        assert_eq!(check.probe.unwrap().status, CheckStatus::AuthRequired);
    }

    #[test]
    fn only_explicit_probe_calls_model_and_preserves_original_probe_time_on_refresh() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        existing(&service, "work", verified("1//work", "work@example.test"));
        let fake = MockChecks::new(vec![observed(CheckStatus::Ok), observed(CheckStatus::Ok)]);
        let tested = service
            .check_account_using("work", Some("fixture-model"), false, &fake)
            .unwrap();
        assert_eq!(fake.probe_calls.get(), 1);
        let prior = tested.probe.unwrap();
        let queried = service
            .check_account_using("work", None, false, &fake)
            .unwrap();
        assert_eq!(fake.probe_calls.get(), 1);
        let retained = queried.probe.unwrap();
        assert_eq!(retained.model, prior.model);
        assert_eq!(retained.checked_at, prior.checked_at);
    }

    #[test]
    fn offline_or_invalid_model_check_does_not_call_backend_or_write_store() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        let fake = MockChecks::new(vec![]);
        assert!(service
            .check_account_using("work", None, true, &fake)
            .is_err());
        assert!(service
            .check_account_using("work", Some("bad\nmodel"), false, &fake)
            .is_err());
        assert!(fake.refresh_calls.borrow().is_empty());
        assert_eq!(fake.query_calls.get(), 0);
        assert_eq!(fake.probe_calls.get(), 0);
        assert!(!service.config.data_dir.exists());
    }

    #[test]
    fn quota_check_does_not_overwrite_account_replaced_during_network() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        existing(&service, "work", verified("1//old", "old@example.test"));
        let mut fake = MockChecks::new(vec![observed(CheckStatus::Ok)]);
        fake.on_query = Some(Box::new(|| {
            existing(&service, "work", verified("1//new", "new@example.test"))
        }));
        let error = service
            .check_account_using("work", None, false, &fake)
            .unwrap_err();
        assert!(error.to_string().contains("未覆盖"));
        let saved = service
            .store()
            .load()
            .unwrap()
            .accounts
            .remove("work")
            .unwrap();
        assert_eq!(saved.credential.email, "new@example.test");
        assert!(saved.check.is_none());
    }

    #[test]
    fn auth_check_failure_is_saved_without_claiming_invalid_rt_or_exposing_secrets() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        existing(
            &service,
            "work",
            verified("1//sensitive", "work@example.test"),
        );
        let mut fake = MockChecks::new(vec![]);
        fake.refresh_error = true;
        let check = service
            .check_account_using("work", Some("fixture-model"), false, &fake)
            .unwrap();
        assert_eq!(fake.query_calls.get(), 0);
        assert_eq!(fake.probe_calls.get(), 0);
        assert_eq!(check.endpoints[0].status, CheckStatus::Unknown);
        let output = format!("{} {:?}", check.detail(), service.list().unwrap());
        assert!(!output.contains("1//sensitive"));
        assert!(!output.contains("synthetic-access"));
        assert_eq!(
            service.store().load().unwrap().accounts["work"]
                .credential
                .refresh_token,
            "1//sensitive"
        );
    }

    #[test]
    fn delayed_rt_import_cannot_overwrite_newer_credentials_for_same_email() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        existing(&service, "work", verified("1//before", "work@example.test"));
        let report = service
            .import_rt_with_checks(
                "1//incoming",
                None,
                false,
                false,
                |rt| Ok(verified(rt, "work@example.test")),
                |_| {
                    existing(&service, "work", verified("1//newest", "work@example.test"));
                    observed(CheckStatus::Ok)
                },
            )
            .unwrap();
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.success_count(), 0);
        assert_eq!(
            service.store().load().unwrap().accounts["work"]
                .credential
                .refresh_token,
            "1//newest"
        );
    }

    #[test]
    fn concurrent_observation_keeps_newer_result_without_discarding_rotated_rt() {
        let temp = crate::test_support::temp_dir();
        let service = service(temp.path());
        existing(&service, "work", verified("1//old", "work@example.test"));
        let mut fake = MockChecks::new(vec![
            observed(CheckStatus::AuthRequired),
            observed(CheckStatus::Ok),
        ]);
        fake.on_query = Some(Box::new(|| {
            let store = service.store();
            let _lock = store.lock().unwrap();
            let mut state = store.load().unwrap();
            let mut concurrent = observed(CheckStatus::RateLimited);
            concurrent.checked_at = 123;
            state.accounts.get_mut("work").unwrap().check = Some(concurrent);
            store.write(&state).unwrap();
        }));
        assert!(service
            .check_account_using("work", None, false, &fake)
            .is_err());
        let saved = service
            .store()
            .load()
            .unwrap()
            .accounts
            .remove("work")
            .unwrap();
        assert_eq!(saved.credential.refresh_token, "1//rotated");
        assert_eq!(saved.check.unwrap().checked_at, 123);
    }
}
