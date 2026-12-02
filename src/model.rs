use std::{collections::BTreeMap, path::PathBuf};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Never derive Debug: this value contains live authentication secrets.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credential {
    #[serde(default)]
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at: i64,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default = "consumer")]
    pub auth_method: String,
    #[serde(default)]
    pub oauth_client_key: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub is_gcp_tos: bool,
}
fn consumer() -> String {
    "consumer".into()
}

impl Credential {
    pub(crate) fn same_account(&self, other: &Self) -> bool {
        if self.email.is_empty() || other.email.is_empty() {
            self.refresh_token == other.refresh_token
        } else {
            self.email.eq_ignore_ascii_case(&other.email)
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Account {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weekly_history: Vec<crate::weekly::WeeklyTracker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<crate::quota::AccountCheck>,
    pub name: String,
    pub credential: Credential,
    pub saved_at: i64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AccountStore {
    pub version: u32,
    pub accounts: BTreeMap<String, Account>,
}
impl Default for AccountStore {
    fn default() -> Self {
        Self {
            version: 1,
            accounts: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    Cli,
    Desktop,
    Both,
}
impl Target {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cli => "CLI",
            Self::Desktop => "桌面客户端",
            Self::Both => "两者",
        }
    }
    pub fn includes_cli(self) -> bool {
        matches!(self, Self::Cli | Self::Both)
    }
    pub fn includes_desktop(self) -> bool {
        matches!(self, Self::Desktop | Self::Both)
    }
    pub fn next(self) -> Self {
        match self {
            Self::Cli => Self::Desktop,
            Self::Desktop => Self::Both,
            Self::Both => Self::Cli,
        }
    }
    pub fn previous(self) -> Self {
        match self {
            Self::Cli => Self::Both,
            Self::Desktop => Self::Cli,
            Self::Both => Self::Desktop,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum KeyringMode {
    Auto,
    Required,
    Off,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum DesktopMode {
    Auto,
    Sqlite,
    Native,
}

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub data_dir: PathBuf,
    pub gemini_dir: PathBuf,
    pub config_dir: PathBuf,
    pub db_path: Option<PathBuf>,
    pub keyring: KeyringMode,
    pub desktop_mode: DesktopMode,
}
#[derive(Clone, Debug, Default)]
pub struct SwitchOptions {
    pub dry_run: bool,
    pub offline: bool,
    pub allow_running: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct AccountSummary {
    pub check: Option<crate::quota::AccountCheck>,
    pub name: String,
    pub email: String,
    pub expires_at: i64,
    pub saved_at: i64,
}
#[derive(Clone, Debug, Serialize)]
pub struct CurrentAccount {
    pub source: String,
    pub target: Target,
    pub name: Option<String>,
    pub email: String,
}
#[derive(Clone)]
pub struct CredentialSource {
    pub source: String,
    pub target: Target,
    pub credential: Credential,
}
#[derive(Clone, Debug, Default, Serialize)]
pub struct SwitchReport {
    pub applied: bool,
    pub changed_paths: Vec<String>,
    pub backup_id: Option<String>,
    pub warnings: Vec<String>,
    pub message: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackupInfo {
    pub id: String,
    pub created_at: i64,
    pub status: String,
    pub target: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct CheckItem {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// User-pasted secrets must never appear through derived debug output.
#[derive(Clone)]
pub struct SecretText(String);
impl SecretText {
    pub fn new(value: String) -> Self {
        Self(value)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Debug for SecretText {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretText([已隐藏])")
    }
}

pub const MAX_RT_IMPORT_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Default, Serialize)]
pub struct RtImportReport {
    pub checks: Vec<NamedAccountCheck>,
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub failures: Vec<RtImportFailure>,
}
#[derive(Clone, Debug, Serialize)]
pub struct NamedAccountCheck {
    pub name: String,
    pub check: crate::quota::AccountCheck,
}
#[derive(Clone, Debug, Serialize)]
pub struct RtImportFailure {
    pub index: usize,
    pub message: String,
}
impl RtImportReport {
    pub fn success_count(&self) -> usize {
        self.added.len() + self.updated.len()
    }
    pub fn summary(&self) -> String {
        let mut lines = vec![format!(
            "RT 导入完成：新增 {}，更新 {}，失败 {}。",
            self.added.len(),
            self.updated.len(),
            self.failures.len()
        )];
        if !self.added.is_empty() {
            lines.push(format!("新增：{}", self.added.join("、")));
        }
        if !self.updated.is_empty() {
            lines.push(format!("更新：{}", self.updated.join("、")));
        }
        for result in &self.checks {
            lines.push(format!("{}：{}", result.name, result.check.summary()));
        }
        for failure in &self.failures {
            lines.push(format!("第 {} 个 RT：{}", failure.index, failure.message));
        }
        lines.join("\n")
    }
}
