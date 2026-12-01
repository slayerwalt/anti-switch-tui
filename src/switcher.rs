//! Backed-up credential updates with verification and compensating rollback.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::{
    account::{client_project_id, native_payload},
    model::{AppConfig, BackupInfo, Credential, KeyringMode, SwitchOptions, SwitchReport, Target},
    platform::{self, Database, KeyringBackend, KeyringRecord, LOGIN_COLLECTION},
    protocol::{self, Rows, DB_KEYS},
    store::{atomic_write, private_dir},
};

#[derive(Clone, Serialize, Deserialize)]
struct FileSnapshot {
    path: PathBuf,
    data: Option<String>,
    mode: Option<u32>,
    /// Account store state participates in failure rollback, never manual undo.
    extra: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct DatabaseSnapshot {
    path: PathBuf,
    rows: Rows,
}

#[derive(Clone, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    id: String,
    created_at: i64,
    status: String,
    target: Target,
    files: Vec<FileSnapshot>,
    database: Option<DatabaseSnapshot>,
    keyring: Option<Vec<KeyringRecord>>,
    #[serde(default)]
    restoring_from: Option<String>,
}

struct FileWrite {
    path: PathBuf,
    data: Option<Vec<u8>>,
    mode: u32,
    extra: bool,
    expected: Option<Option<Vec<u8>>>,
}

struct DatabaseWrite {
    path: PathBuf,
    rows: Rows,
    expected: Option<Rows>,
}

struct Plan {
    target: Target,
    files: Vec<FileWrite>,
    database: Option<DatabaseWrite>,
    keyring: Option<Vec<KeyringRecord>>,
    keyring_expected: Option<Vec<KeyringRecord>>,
    restoring_from: Option<String>,
    intended_credential: Option<Credential>,
}

/// Per-resource advisory locks are independent of the account-store directory.
/// Never unlink a lock file: doing so would let waiters lock different inodes.
struct ResourceLocks {
    files: Vec<File>,
}

impl Drop for ResourceLocks {
    fn drop(&mut self) {
        for file in self.files.iter().rev() {
            let _ = FileExt::unlock(file);
        }
    }
}

fn keyring_runtime_dir() -> Result<PathBuf> {
    if let Some(value) = std::env::var_os("ANTI_SWITCH_RUNTIME_DIR") {
        let path = PathBuf::from(value);
        if !path.is_absolute() {
            bail!("ANTI_SWITCH_RUNTIME_DIR 必须是绝对路径。");
        }
        return platform::absolute(&path);
    }
    #[cfg(test)]
    {
        // Unit tests never touch a real session runtime or the user's home.
        Ok(Path::new(env!("CARGO_MANIFEST_DIR")).join("temp/keyring-runtime"))
    }
    #[cfg(not(test))]
    {
        if let Some(value) = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
            let path = PathBuf::from(value);
            if !path.is_absolute() {
                bail!("XDG_RUNTIME_DIR 必须是绝对路径。");
            }
            return platform::absolute(&path.join("anti-switch-cli"));
        }
        dirs::home_dir()
            .map(|home| home.join(".local/state/anti-switch-cli/runtime"))
            .ok_or_else(|| anyhow!("无法确定共享钥匙环锁目录，请指定 ANTI_SWITCH_RUNTIME_DIR。"))
    }
}

fn adjacent_lock_path(path: &Path) -> Result<PathBuf> {
    let path = platform::absolute(path)?;
    let filename = path
        .file_name()
        .ok_or_else(|| anyhow!("凭据文件路径无效。"))?;
    let mut name = std::ffi::OsString::from(".");
    name.push(filename);
    name.push(".anti-switch.lock");
    Ok(path.with_file_name(name))
}

impl ResourceLocks {
    fn acquire(plan: &Plan) -> Result<Self> {
        let mut paths = BTreeSet::new();
        for file in &plan.files {
            paths.insert(adjacent_lock_path(&file.path)?);
        }
        if let Some(database) = &plan.database {
            paths.insert(adjacent_lock_path(&database.path)?);
        }
        if plan.keyring.is_some() {
            paths.insert(keyring_runtime_dir()?.join("keyring.lock"));
        }
        Self::acquire_paths(paths, Duration::from_secs(10))
    }

    fn acquire_paths(paths: BTreeSet<PathBuf>, timeout: Duration) -> Result<Self> {
        let mut locks = Self { files: Vec::new() };
        let started = Instant::now();
        for path in paths {
            platform::validate_file_path(&path)?;
            let parent = path.parent().ok_or_else(|| anyhow!("凭据锁路径无效。"))?;
            // Preserve permissions of pre-existing client directories.
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .context("无法创建凭据锁目录。")?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
                .context("无法打开共享凭据锁。")?;
            let metadata = file.metadata().context("无法检查共享凭据锁。")?;
            if !metadata.is_file()
                || metadata.uid() != unsafe { libc::geteuid() }
                || metadata.nlink() != 1
            {
                bail!("共享凭据锁的类型或所有者无效。");
            }
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .context("无法设置共享凭据锁权限。")?;
            loop {
                match FileExt::try_lock_exclusive(&file) {
                    Ok(()) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if started.elapsed() >= timeout {
                            bail!("另一项账号切换或恢复正在使用同一凭据目标，请稍后重试。");
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => bail!("无法锁定共享凭据目标。"),
                }
            }
            locks.files.push(file);
        }
        Ok(locks)
    }
}

fn verify_credential(actual: &Credential, expected: &Credential) -> Result<()> {
    if actual.access_token != expected.access_token
        || actual.refresh_token != expected.refresh_token
        || actual.expires_at != expected.expires_at
        || actual.id_token != expected.id_token
        || actual.project_id.as_deref() != client_project_id(expected)
        || (!expected.email.is_empty() && actual.email != expected.email)
    {
        bail!("凭据回读仍指向不同账号或 Token，已停止报告切换成功。");
    }
    Ok(())
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value).context("无法序列化本次操作的数据。")?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn new_backup_id() -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间无效。")?;
    Ok(format!(
        "{}-{}-{}",
        now.as_secs(),
        now.subsec_nanos(),
        std::process::id()
    ))
}

fn valid_backup_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 100
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        bail!("备份编号无效。");
    }
    Ok(())
}

fn manifest_path(config: &AppConfig, id: &str) -> Result<PathBuf> {
    valid_backup_id(id)?;
    platform::absolute(
        &config
            .data_dir
            .join("backups")
            .join(id)
            .join("manifest.json"),
    )
}

fn save_manifest(config: &AppConfig, manifest: &Manifest) -> Result<()> {
    atomic_write(&manifest_path(config, &manifest.id)?, &encode(manifest)?)
}

fn load_manifest(config: &AppConfig, id: &str) -> Result<Manifest> {
    let path = manifest_path(config, id)?;
    let data = platform::read_optional_file_limit(&path, 128 * 1024 * 1024)?
        .ok_or_else(|| anyhow!("没有找到指定备份。"))?;
    let manifest: Manifest =
        serde_json::from_slice(&data).map_err(|_| anyhow!("备份清单损坏或格式不受支持。"))?;
    if manifest.version != 1 || manifest.id != id {
        bail!("备份版本或编号无效。");
    }
    Ok(manifest)
}

fn capture_file(path: &Path, extra: bool) -> Result<FileSnapshot> {
    let data = platform::read_optional_file(path)?;
    let mode = if data.is_some() {
        Some(
            fs::metadata(path)
                .context("无法读取文件权限。")?
                .permissions()
                .mode()
                & 0o777,
        )
    } else {
        None
    };
    Ok(FileSnapshot {
        path: path.to_path_buf(),
        data: data.map(|data| STANDARD.encode(data)),
        mode,
        extra,
    })
}

fn snapshot_data(snapshot: &FileSnapshot) -> Result<Option<Vec<u8>>> {
    snapshot
        .data
        .as_ref()
        .map(|data| {
            STANDARD
                .decode(data)
                .map_err(|_| anyhow!("备份文件数据损坏。"))
        })
        .transpose()
}

fn write_file(path: &Path, data: Option<&[u8]>, mode: u32) -> Result<()> {
    platform::validate_file_path(path)?;
    if let Some(data) = data {
        atomic_write(path, data)?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))
            .context("无法恢复凭据文件权限。")?;
        let actual =
            platform::read_optional_file(path)?.ok_or_else(|| anyhow!("写入后凭据文件不存在。"))?;
        if actual != data {
            bail!("凭据文件回读校验失败：{}", path.display());
        }
    } else {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => bail!("无法移除本次新建的凭据文件：{}", path.display()),
        }
        if path.exists() {
            bail!("凭据文件移除后仍然存在：{}", path.display());
        }
    }
    Ok(())
}

fn validate_records(records: &[KeyringRecord]) -> Result<()> {
    let mut collections = BTreeSet::new();
    for record in records {
        platform::validate_collection(&record.collection)?;
        if !collections.insert(&record.collection) {
            bail!("钥匙环备份包含重复集合。");
        }
        let value: serde_json::Value = serde_json::from_str(&record.secret)
            .map_err(|_| anyhow!("钥匙环备份凭据 JSON 无效。"))?;
        crate::account::parse_credential(&value).context("钥匙环备份凭据无效。")?;
    }
    Ok(())
}

fn records_equal(left: &[KeyringRecord], right: &[KeyringRecord]) -> Result<bool> {
    fn values(records: &[KeyringRecord]) -> Result<BTreeMap<String, serde_json::Value>> {
        validate_records(records)?;
        records
            .iter()
            .map(|record| {
                let value = serde_json::from_str(&record.secret)
                    .map_err(|_| anyhow!("钥匙环凭据 JSON 无效。"))?;
                Ok((record.collection.clone(), value))
            })
            .collect()
    }
    Ok(values(left)? == values(right)?)
}

fn replace_keyring(
    backend: &dyn KeyringBackend,
    desired: &[KeyringRecord],
    touched: &mut bool,
) -> Result<Vec<KeyringRecord>> {
    validate_records(desired)?;
    let current = backend.snapshot()?;
    let current_collections: BTreeSet<_> =
        current.iter().map(|record| &record.collection).collect();
    let desired_collections: BTreeSet<_> =
        desired.iter().map(|record| &record.collection).collect();
    if current_collections
        .iter()
        .any(|collection| !desired_collections.contains(collection))
    {
        *touched = true;
        backend.clear()?;
    }
    if !desired.is_empty() {
        *touched = true;
        backend.write(desired)?;
    }
    let actual = backend.snapshot()?;
    if !records_equal(&actual, desired)? {
        bail!("钥匙环回读校验失败，已停止报告切换成功。");
    }
    Ok(actual)
}

fn restore_failed_operation(
    manifest: &Manifest,
    database: &mut Option<Database>,
    keyring: Option<&dyn KeyringBackend>,
    keyring_touched: bool,
    files_touched: usize,
) -> Vec<String> {
    let mut failures = Vec::new();
    if let Some(database) = database {
        if database.rollback().is_err() {
            failures.push("数据库事务回滚失败".into());
        }
    }
    for snapshot in manifest.files.iter().take(files_touched).rev() {
        let result = snapshot_data(snapshot).and_then(|data| {
            if platform::read_optional_file(&snapshot.path)? == data {
                if let Some(mode) = snapshot.mode {
                    if fs::metadata(&snapshot.path)?.permissions().mode() & 0o777 == mode {
                        return Ok(());
                    }
                } else {
                    return Ok(());
                }
            }
            write_file(
                &snapshot.path,
                data.as_deref(),
                snapshot.mode.unwrap_or(0o600),
            )
        });
        if result.is_err() {
            failures.push(format!("文件恢复失败：{}", snapshot.path.display()));
        }
    }
    if keyring_touched {
        if let (Some(backend), Some(records)) = (keyring, &manifest.keyring) {
            if replace_keyring(backend, records, &mut false).is_err() {
                failures.push("钥匙环恢复失败".into());
            }
        }
    }
    failures
}

fn execute_plan<F>(
    config: &AppConfig,
    plan: Plan,
    keyring: Option<&dyn KeyringBackend>,
    mut after_file: F,
) -> Result<SwitchReport>
where
    F: FnMut(usize) -> Result<()>,
{
    // The guard spans snapshots, all writes, readback, compensating rollback,
    // and final backup status. Waiting plans are still checked against expected
    // values below and must abort when an earlier transaction has won.
    let _resource_locks = ResourceLocks::acquire(&plan)?;
    let mut seen = BTreeSet::new();
    for file in &plan.files {
        if !seen.insert(platform::absolute(&file.path)?) {
            bail!("本次操作包含重复的文件目标。");
        }
    }
    let mut database = plan
        .database
        .as_ref()
        .map(|write| Database::open(&write.path, true))
        .transpose()?;
    let database_before = database
        .as_ref()
        .map(|database| -> Result<_> {
            Ok(DatabaseSnapshot {
                path: database.path.clone(),
                rows: database.rows()?,
            })
        })
        .transpose()?;
    if let (Some(write), Some(before)) = (&plan.database, &database_before) {
        if write
            .expected
            .as_ref()
            .is_some_and(|expected| expected != &before.rows)
        {
            bail!("客户端数据库在准备期间发生变化，已停止操作，请退出客户端后重试。");
        }
    }
    let keyring_before = keyring.map(KeyringBackend::snapshot).transpose()?;
    if plan.keyring.is_some() != keyring_before.is_some() {
        bail!("钥匙环写入计划与可用后端不一致。");
    }
    if let Some(records) = &keyring_before {
        validate_records(records)?;
        if let Some(expected) = &plan.keyring_expected {
            if !records_equal(records, expected)? {
                bail!("钥匙环在准备期间发生变化，已停止操作，请稍后重试。");
            }
        }
    }
    let files = plan
        .files
        .iter()
        .map(|file| capture_file(&file.path, file.extra))
        .collect::<Result<Vec<_>>>()?;
    for (write, before) in plan.files.iter().zip(&files) {
        if let Some(expected) = &write.expected {
            if expected != &snapshot_data(before)? {
                bail!(
                    "凭据文件在准备期间发生变化：{}；已停止操作。",
                    write.path.display()
                );
            }
        }
    }
    let id = new_backup_id()?;
    let backup_dir = config.data_dir.join("backups").join(&id);
    private_dir(&config.data_dir.join("backups"))?;
    if backup_dir.exists() {
        bail!("备份编号发生冲突，请重试。");
    }
    private_dir(&backup_dir)?;
    let mut manifest = Manifest {
        version: 1,
        id: id.clone(),
        created_at: chrono::Utc::now().timestamp(),
        status: "prepared".into(),
        target: plan.target,
        files,
        database: database_before,
        keyring: keyring_before,
        restoring_from: plan.restoring_from.clone(),
    };
    save_manifest(config, &manifest)?;
    let mut keyring_touched = false;
    let mut files_touched = 0;
    let attempted = (|| -> Result<()> {
        if let (Some(database), Some(write)) = (database.as_ref(), plan.database.as_ref()) {
            database.write_rows(&write.rows)?;
            let actual_rows = database.rows()?;
            if actual_rows != write.rows {
                bail!("客户端数据库回读校验失败。");
            }
            if let Some(expected) = &plan.intended_credential {
                let actual = protocol::credential_from_rows(&actual_rows)?
                    .ok_or_else(|| anyhow!("写入后客户端数据库缺少登录凭据。"))?;
                verify_credential(&actual, expected)?;
            }
        }
        for (index, file) in plan.files.iter().enumerate() {
            files_touched = index + 1;
            write_file(&file.path, file.data.as_deref(), file.mode)?;
            if !file.extra {
                if let Some(expected) = &plan.intended_credential {
                    let (_, actual) = platform::read_native(&file.path)?
                        .ok_or_else(|| anyhow!("写入后原生凭据文件不存在。"))?;
                    verify_credential(&actual, expected)?;
                }
            }
            after_file(index)?;
        }
        if let (Some(backend), Some(desired)) = (keyring, &plan.keyring) {
            let actual_records = replace_keyring(backend, desired, &mut keyring_touched)?;
            if let Some(expected) = &plan.intended_credential {
                for source in platform::keyring_credentials(&actual_records)? {
                    verify_credential(&source.credential, expected)?;
                }
            }
        }
        if let Some(database) = database.as_mut() {
            database.commit()?;
        }
        Ok(())
    })();
    if let Err(error) = attempted {
        let failures = restore_failed_operation(
            &manifest,
            &mut database,
            keyring,
            keyring_touched,
            files_touched,
        );
        manifest.status = if failures.is_empty() {
            "rolled_back"
        } else {
            "rollback_failed"
        }
        .into();
        let manifest_written = save_manifest(config, &manifest).is_ok();
        if !failures.is_empty() {
            bail!(
                "操作失败：{error}；回滚未完整完成：{}。保留备份 {id}，请使用 restore 恢复。",
                failures.join("；")
            );
        }
        if !manifest_written {
            bail!("操作失败：{error}；凭据已回滚，但无法更新备份状态。备份编号：{id}。");
        }
        bail!("操作失败：{error}；已回滚原凭据。备份编号：{id}。");
    }
    manifest.status = "applied".into();
    let mut warnings = Vec::new();
    if save_manifest(config, &manifest).is_err() {
        warnings.push("凭据已写入并校验，但备份状态标记更新失败；恢复数据仍在原备份中。".into());
    }
    let mut changed_paths = plan
        .files
        .iter()
        .map(|file| file.path.display().to_string())
        .collect::<Vec<_>>();
    if let Some(write) = plan.database {
        changed_paths.push(write.path.display().to_string());
    }
    if plan.keyring.is_some() {
        changed_paths.push("Linux Secret Service：gemini / antigravity".into());
    }
    Ok(SwitchReport {
        applied: true,
        changed_paths,
        backup_id: Some(id),
        warnings,
        message: if plan.restoring_from.is_some() {
            "原凭据已恢复并回读校验。"
        } else {
            "目标凭据已写入并回读校验。"
        }
        .into(),
    })
}

/// Local validation only, suitable for running before an OAuth refresh.
pub fn preflight(config: &AppConfig, target: Target, allow_running: bool) -> Result<()> {
    platform::check_running(allow_running)?;
    for (path, _) in platform::credential_files(config, target)? {
        let _ = platform::read_native(&path)?;
    }
    if let Some(path) = platform::database_path(config, target)? {
        let database = Database::open(&path, false)?;
        let _ = protocol::credential_from_rows(&database.rows()?)?;
    }
    // Checking for the executable is local; no keyring process is started here.
    let _ = platform::keyring_backend(config.keyring)?;
    Ok(())
}

fn warnings(config: &AppConfig, target: Target, has_keyring: bool) -> Result<Vec<String>> {
    let mut warnings = vec!["CLI 与桌面端可能共用原生凭据；目标选项不保证两端独立登录。".into()];
    if !has_keyring {
        warnings.push(
            if config.keyring == KeyringMode::Off {
                "当前为明确的文件模式；钥匙环未读取或修改，客户端必须支持文件凭据。"
            } else {
                "未找到 secret-tool：只更新并校验文件凭据，无法确认已有钥匙环是否优先于文件。"
            }
            .into(),
        );
    }
    if target.includes_desktop() && platform::database_path(config, target)?.is_none() {
        warnings.push("桌面端按原生凭据模式处理，未更新 SQLite 数据库。".into());
    }
    Ok(warnings)
}

fn dry_run(
    config: &AppConfig,
    target: Target,
    extra_files: &[(PathBuf, Vec<u8>)],
) -> Result<SwitchReport> {
    let mut paths = Vec::new();
    for (path, _) in platform::credential_files(config, target)? {
        platform::validate_file_path(&path)?;
        paths.push(path.display().to_string());
    }
    if let Some(path) = platform::database_path(config, target)? {
        paths.push(path.display().to_string());
    }
    for (path, _) in extra_files {
        validate_extra(config, path)?;
        paths.push(platform::absolute(path)?.display().to_string());
    }
    if config.keyring != KeyringMode::Off {
        paths.push("Linux Secret Service：预览未连接".into());
    }
    Ok(SwitchReport {
        applied: false,
        changed_paths: paths,
        backup_id: None,
        warnings: vec!["预览仅检查路径元数据；未刷新 Token、读写钥匙环或写入文件。".into()],
        message: "切换预览，尚未应用。".into(),
    })
}

fn validate_extra(config: &AppConfig, path: &Path) -> Result<()> {
    if platform::absolute(path)? != platform::absolute(&config.data_dir.join("accounts.json"))? {
        bail!("附属事务文件必须是本工具的 accounts.json。");
    }
    platform::validate_file_path(path)
}

fn switch_with_backend<F>(
    config: &AppConfig,
    credential: &Credential,
    target: Target,
    extra_files: &[(PathBuf, Vec<u8>)],
    keyring: Option<&dyn KeyringBackend>,
    after_file: F,
) -> Result<SwitchReport>
where
    F: FnMut(usize) -> Result<()>,
{
    if credential.access_token.is_empty() || credential.refresh_token.is_empty() {
        bail!("切换前需要有效的 access_token 和 refresh_token。");
    }
    let mut files = Vec::new();
    for (path, _) in platform::credential_files(config, target)? {
        let expected = platform::read_optional_file(&path)?;
        let previous: Option<serde_json::Value> = expected
            .as_deref()
            .map(|bytes| serde_json::from_slice(bytes).map_err(|_| anyhow!("原生凭据 JSON 无效。")))
            .transpose()?;
        if let Some(value) = &previous {
            crate::account::parse_credential(value)?;
        }
        let payload = native_payload(credential, previous.as_ref())?;
        files.push(FileWrite {
            path,
            data: Some(encode(&payload)?),
            mode: 0o600,
            extra: false,
            expected: Some(expected),
        });
    }
    for (path, data) in extra_files {
        validate_extra(config, path)?;
        let expected = platform::read_optional_file(path)?;
        files.push(FileWrite {
            path: platform::absolute(path)?,
            data: Some(data.clone()),
            mode: 0o600,
            extra: true,
            expected: Some(expected),
        });
    }
    let database = platform::database_path(config, target)?
        .map(|path| -> Result<_> {
            let database = Database::open(&path, false)?;
            let expected = database.rows()?;
            Ok(DatabaseWrite {
                path,
                rows: protocol::updated_rows(&expected, credential)?,
                expected: Some(expected),
            })
        })
        .transpose()?;
    let mut keyring_expected = None;
    let keyring_writes = if let Some(backend) = keyring {
        let mut records = backend.snapshot()?;
        validate_records(&records)?;
        keyring_expected = Some(records.clone());
        if records.is_empty() {
            records.push(KeyringRecord {
                collection: LOGIN_COLLECTION.into(),
                label: "Antigravity".into(),
                secret: "{}".into(),
            });
        }
        for record in &mut records {
            let previous = serde_json::from_str(&record.secret)
                .map_err(|_| anyhow!("钥匙环原凭据 JSON 无效。"))?;
            record.secret = serde_json::to_string(&native_payload(credential, Some(&previous))?)
                .context("无法构建钥匙环凭据。")?;
        }
        Some(records)
    } else {
        None
    };
    let plan = Plan {
        target,
        files,
        database,
        keyring: keyring_writes,
        keyring_expected,
        restoring_from: None,
        intended_credential: Some(credential.clone()),
    };
    execute_plan(config, plan, keyring, after_file)
}

pub fn switch(
    config: &AppConfig,
    credential: &Credential,
    target: Target,
    options: &SwitchOptions,
    extra_files: &[(PathBuf, Vec<u8>)],
) -> Result<SwitchReport> {
    if options.dry_run {
        return dry_run(config, target, extra_files);
    }
    preflight(config, target, options.allow_running)?;
    let running_warnings = platform::check_running(options.allow_running)?;
    let backend = platform::keyring_backend(config.keyring)?;
    let keyring = backend
        .as_ref()
        .map(|backend| backend as &dyn KeyringBackend);
    let mut report =
        switch_with_backend(config, credential, target, extra_files, keyring, |_| Ok(()))?;
    report
        .warnings
        .extend(warnings(config, target, keyring.is_some())?);
    report.warnings.extend(running_warnings);
    Ok(report)
}

pub fn list_backups(config: &AppConfig) -> Result<Vec<BackupInfo>> {
    let root = config.data_dir.join("backups");
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for entry in fs::read_dir(root).context("无法读取备份目录。")? {
        let entry = entry.context("无法读取备份项。")?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let id = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow!("备份目录名称无效。"))?;
        let manifest =
            load_manifest(config, &id).with_context(|| format!("备份 {id} 无法读取。"))?;
        result.push(BackupInfo {
            id,
            created_at: manifest.created_at,
            status: manifest.status,
            target: manifest.target.label().into(),
        });
    }
    result.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });
    Ok(result)
}

fn restoration_plan(config: &AppConfig, manifest: &Manifest) -> Result<Plan> {
    let allowed_files: BTreeSet<_> = platform::credential_files(config, Target::Both)?
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    let mut files = Vec::new();
    for snapshot in &manifest.files {
        if snapshot.extra {
            validate_extra(config, &snapshot.path)?;
            continue;
        }
        if !allowed_files.contains(&platform::absolute(&snapshot.path)?) {
            bail!("备份凭据路径与当前配置不一致，请使用创建备份时的路径参数。");
        }
        files.push(FileWrite {
            path: snapshot.path.clone(),
            data: snapshot_data(snapshot)?,
            mode: snapshot.mode.unwrap_or(0o600),
            extra: false,
            expected: None,
        });
    }
    let database = if let Some(snapshot) = &manifest.database {
        if platform::database_path(config, Target::Desktop)?.as_ref() != Some(&snapshot.path) {
            bail!("备份数据库与当前配置不一致，请明确指定原数据库 --db-path。");
        }
        if snapshot.rows.len() != DB_KEYS.len()
            || snapshot
                .rows
                .keys()
                .any(|key| !DB_KEYS.contains(&key.as_str()))
        {
            bail!("备份数据库字段范围无效。");
        }
        Some(DatabaseWrite {
            path: snapshot.path.clone(),
            rows: snapshot.rows.clone(),
            expected: None,
        })
    } else {
        None
    };
    if let Some(records) = &manifest.keyring {
        validate_records(records)?;
    }
    if files.is_empty() && database.is_none() && manifest.keyring.is_none() {
        bail!("备份中没有可以恢复的客户端凭据。");
    }
    Ok(Plan {
        target: manifest.target,
        files,
        database,
        keyring: manifest.keyring.clone(),
        keyring_expected: None,
        restoring_from: Some(manifest.id.clone()),
        intended_credential: None,
    })
}

fn restore_with_backend(
    config: &AppConfig,
    id: &str,
    keyring: Option<&dyn KeyringBackend>,
) -> Result<SwitchReport> {
    let mut manifest = load_manifest(config, id)?;
    let plan = restoration_plan(config, &manifest)?;
    if plan.keyring.is_some() && keyring.is_none() {
        bail!("此备份包含钥匙环凭据，需要可用的 secret-tool，不能仅恢复其中的文件。");
    }
    let backend = if plan.keyring.is_some() {
        keyring
    } else {
        None
    };
    let mut report = execute_plan(config, plan, backend, |_| Ok(()))?;
    manifest.status = "restored".into();
    if save_manifest(config, &manifest).is_err() {
        report
            .warnings
            .push("恢复已完成，但原备份的状态标记更新失败。".into());
    }
    report
        .warnings
        .push("已恢复客户端凭据；本工具账号库及后来新增的账号保持原值。".into());
    Ok(report)
}

pub fn restore(config: &AppConfig, id: &str, allow_running: bool) -> Result<SwitchReport> {
    let running_warnings = platform::check_running(allow_running)?;
    let manifest = load_manifest(config, id)?;
    let backend = if manifest.keyring.is_some() {
        if config.keyring == KeyringMode::Off {
            bail!("此备份包含钥匙环凭据，请使用 --keyring required 恢复。");
        }
        platform::keyring_backend(KeyringMode::Required)?
    } else {
        None
    };
    let mut report = restore_with_backend(
        config,
        id,
        backend
            .as_ref()
            .map(|backend| backend as &dyn KeyringBackend),
    )?;
    report.warnings.extend(running_warnings);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{account::parse_credential, model::DesktopMode, test_support::temp_dir};
    use rusqlite::Connection;
    use std::cell::{Cell, RefCell};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Condvar, Mutex,
    };

    fn credential(name: &str) -> Credential {
        Credential {
            access_token: format!("access-{name}"),
            refresh_token: format!("refresh-{name}"),
            expires_at: 2_000_000_000,
            email: format!("{name}@example.test"),
            id_token: None,
            auth_method: "consumer".into(),
            oauth_client_key: None,
            project_id: None,
            is_gcp_tos: false,
        }
    }

    fn config(root: &Path) -> AppConfig {
        AppConfig {
            data_dir: root.join("data"),
            gemini_dir: root.join("gemini"),
            config_dir: root.join("config"),
            db_path: None,
            keyring: KeyringMode::Off,
            desktop_mode: DesktopMode::Auto,
        }
    }

    fn seed_file(path: &Path, credential: &Credential) {
        atomic_write(
            path,
            &encode(&native_payload(credential, None).unwrap()).unwrap(),
        )
        .unwrap();
    }

    fn seed_database(config: &AppConfig, old: &Credential) -> PathBuf {
        let path = config
            .config_dir
            .join("Antigravity/User/globalStorage/state.vscdb");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT); INSERT INTO ItemTable VALUES ('unrelated', 'keep'); INSERT INTO ItemTable VALUES ('antigravityOnboarding', 'original');").unwrap();
        for (key, value) in protocol::updated_rows(&Rows::new(), old).unwrap() {
            if let Some(value) = value {
                conn.execute("INSERT INTO ItemTable VALUES (?1, ?2)", [key, value])
                    .unwrap();
            }
        }
        path
    }

    struct FakeKeyring {
        records: RefCell<Vec<KeyringRecord>>,
        fail_next: Cell<bool>,
        fail_always: Cell<bool>,
    }
    impl KeyringBackend for FakeKeyring {
        fn snapshot(&self) -> Result<Vec<KeyringRecord>> {
            Ok(self.records.borrow().clone())
        }
        fn write(&self, desired: &[KeyringRecord]) -> Result<()> {
            for (index, desired) in desired.iter().enumerate() {
                let mut records = self.records.borrow_mut();
                records.retain(|existing| existing.collection != desired.collection);
                records.push(desired.clone());
                drop(records);
                if (index == 0 && self.fail_next.replace(false)) || self.fail_always.get() {
                    bail!("模拟钥匙环写入失败");
                }
            }
            Ok(())
        }
        fn clear(&self) -> Result<()> {
            self.records.borrow_mut().clear();
            Ok(())
        }
    }
    fn keyring_record(collection: &str, name: &str) -> KeyringRecord {
        KeyringRecord {
            collection: format!("/org/freedesktop/secrets/collection/{collection}"),
            label: name.into(),
            secret: serde_json::to_string(&native_payload(&credential(name), None).unwrap())
                .unwrap(),
        }
    }

    #[test]
    fn consumer_project_filter_covers_files_database_and_mock_keyring() {
        for (project, expected_project, is_gcp) in [
            ("aicode-consumers", None, false),
            ("custom-gcp-project", Some("custom-gcp-project"), true),
            ("legacy-gcp-project", Some("legacy-gcp-project"), false),
        ] {
            let temp = temp_dir();
            let config = config(temp.path());
            let mut old = credential("old");
            old.project_id = Some("old-project".into());
            let shared = config.gemini_dir.join("jetski-standalone-oauth-token");
            seed_file(&shared, &old);
            let database = seed_database(&config, &old);
            let keyring = FakeKeyring {
                records: RefCell::new(vec![keyring_record("default", "old")]),
                fail_next: Cell::new(false),
                fail_always: Cell::new(false),
            };
            let mut desired = credential("new");
            desired.project_id = Some(project.into());
            desired.is_gcp_tos = is_gcp;
            let report =
                switch_with_backend(&config, &desired, Target::Both, &[], Some(&keyring), |_| {
                    Ok(())
                })
                .unwrap();
            assert!(report.applied);
            for (path, _) in platform::credential_files(&config, Target::Both).unwrap() {
                let actual = platform::read_native(&path).unwrap().unwrap().1;
                assert_eq!(actual.project_id.as_deref(), expected_project);
                assert_eq!(actual.refresh_token, desired.refresh_token);
            }
            let db = Database::open(&database, false).unwrap();
            let actual = protocol::credential_from_rows(&db.rows().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(actual.project_id.as_deref(), expected_project);
            assert_eq!(actual.is_gcp_tos, is_gcp);
            for record in keyring.records.borrow().iter() {
                let actual =
                    parse_credential(&serde_json::from_str(&record.secret).unwrap()).unwrap();
                assert_eq!(actual.project_id.as_deref(), expected_project);
                assert_eq!(actual.refresh_token, desired.refresh_token);
            }
            assert_eq!(desired.project_id.as_deref(), Some(project));
        }
    }

    #[test]
    fn switches_both_targets_and_preserves_unrelated_storage() {
        let temp = temp_dir();
        let config = config(temp.path());
        let shared = config.gemini_dir.join("jetski-standalone-oauth-token");
        let cli = config
            .gemini_dir
            .join("antigravity-cli/antigravity-oauth-token");
        let mut value = native_payload(&credential("old"), None).unwrap();
        value["unrelated"] = serde_json::json!({"keep": true});
        atomic_write(&shared, &encode(&value).unwrap()).unwrap();
        let generic = config.gemini_dir.join("oauth_creds.json");
        atomic_write(&generic, b"untouched-gemini-token").unwrap();
        let database = seed_database(&config, &credential("old"));
        let report =
            switch_with_backend(&config, &credential("new"), Target::Both, &[], None, |_| {
                Ok(())
            })
            .unwrap();
        assert!(report.applied);
        assert_eq!(
            platform::read_native(&shared)
                .unwrap()
                .unwrap()
                .1
                .refresh_token,
            "refresh-new"
        );
        assert_eq!(
            platform::read_native(&cli)
                .unwrap()
                .unwrap()
                .1
                .refresh_token,
            "refresh-new"
        );
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(&shared).unwrap()).unwrap();
        assert_eq!(written["unrelated"]["keep"], true);
        assert_eq!(fs::read(generic).unwrap(), b"untouched-gemini-token");
        let db = Database::open(&database, false).unwrap();
        assert_eq!(
            protocol::credential_from_rows(&db.rows().unwrap())
                .unwrap()
                .unwrap()
                .email,
            "new@example.test"
        );
        let connection = Connection::open(database).unwrap();
        for (key, expected) in [("unrelated", "keep"), ("antigravityOnboarding", "original")] {
            let actual: String = connection
                .query_row("SELECT value FROM ItemTable WHERE key = ?1", [key], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(actual, expected);
        }
        assert_eq!(
            fs::metadata(shared).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(manifest_path(&config, report.backup_id.as_ref().unwrap()).unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn injected_file_failure_rolls_back_database_files_and_extra_store() {
        let temp = temp_dir();
        let config = config(temp.path());
        let shared = config.gemini_dir.join("jetski-standalone-oauth-token");
        seed_file(&shared, &credential("old"));
        let original = fs::read(&shared).unwrap();
        let database = seed_database(&config, &credential("old"));
        let account_store = config.data_dir.join("accounts.json");
        atomic_write(&account_store, b"original-store").unwrap();
        let error = switch_with_backend(
            &config,
            &credential("new"),
            Target::Both,
            &[(account_store.clone(), b"new-store".to_vec())],
            None,
            |index| {
                if index == 2 {
                    bail!("模拟文件阶段失败")
                } else {
                    Ok(())
                }
            },
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("已回滚"));
        assert_eq!(fs::read(shared).unwrap(), original);
        assert!(!config
            .gemini_dir
            .join("antigravity-cli/antigravity-oauth-token")
            .exists());
        assert_eq!(fs::read(account_store).unwrap(), b"original-store");
        let db = Database::open(&database, false).unwrap();
        assert_eq!(
            protocol::credential_from_rows(&db.rows().unwrap())
                .unwrap()
                .unwrap()
                .refresh_token,
            "refresh-old"
        );
    }

    #[test]
    fn partial_keyring_write_restores_each_collection_original_value() {
        let temp = temp_dir();
        let config = config(temp.path());
        let old = vec![
            keyring_record("login", "one"),
            keyring_record("default", "two"),
        ];
        let backend = FakeKeyring {
            records: RefCell::new(old.clone()),
            fail_next: Cell::new(true),
            fail_always: Cell::new(false),
        };
        let error = switch_with_backend(
            &config,
            &credential("new"),
            Target::Cli,
            &[],
            Some(&backend),
            |_| Ok(()),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("已回滚"));
        assert!(records_equal(&backend.snapshot().unwrap(), &old).unwrap());
        assert!(!config
            .gemini_dir
            .join("jetski-standalone-oauth-token")
            .exists());
        assert!(!error.contains("refresh-"));
    }

    #[test]
    fn rollback_failure_is_not_reported_as_success() {
        let temp = temp_dir();
        let config = config(temp.path());
        let backend = FakeKeyring {
            records: RefCell::new(vec![keyring_record("login", "old")]),
            fail_next: Cell::new(false),
            fail_always: Cell::new(true),
        };
        let error = switch_with_backend(
            &config,
            &credential("new"),
            Target::Cli,
            &[],
            Some(&backend),
            |_| Ok(()),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("回滚未完整完成"));
        let backups = list_backups(&config).unwrap();
        assert_eq!(backups[0].status, "rollback_failed");
    }

    #[test]
    fn manual_restore_preserves_accounts_saved_after_the_switch() {
        let temp = temp_dir();
        let config = config(temp.path());
        let shared = config.gemini_dir.join("jetski-standalone-oauth-token");
        seed_file(&shared, &credential("old"));
        let account_store = config.data_dir.join("accounts.json");
        atomic_write(&account_store, b"before").unwrap();
        let report = switch_with_backend(
            &config,
            &credential("new"),
            Target::Cli,
            &[(account_store.clone(), b"during".to_vec())],
            None,
            |_| Ok(()),
        )
        .unwrap();
        atomic_write(&account_store, b"later-added-account").unwrap();
        let restored =
            restore_with_backend(&config, report.backup_id.as_ref().unwrap(), None).unwrap();
        assert!(restored.applied);
        assert_eq!(fs::read(account_store).unwrap(), b"later-added-account");
        assert_eq!(
            platform::read_native(&shared)
                .unwrap()
                .unwrap()
                .1
                .refresh_token,
            "refresh-old"
        );
    }

    #[test]
    fn dry_run_does_not_create_state_or_invoke_keyring() {
        let temp = temp_dir();
        let mut config = config(temp.path());
        config.keyring = KeyringMode::Required;
        let options = SwitchOptions {
            dry_run: true,
            ..Default::default()
        };
        let report = switch(&config, &credential("new"), Target::Both, &options, &[]).unwrap();
        assert!(!report.applied);
        assert!(fs::read_dir(temp.path()).unwrap().next().is_none());
    }

    #[test]
    fn malformed_database_and_multiple_candidates_fail_before_writes() {
        let temp = temp_dir();
        let config = config(temp.path());
        let path = seed_database(&config, &credential("old"));
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE ItemTable SET value = 'invalid sensitive token' WHERE key = ?1",
                [protocol::OAUTH_KEY],
            )
            .unwrap();
        let error =
            switch_with_backend(&config, &credential("new"), Target::Both, &[], None, |_| {
                Ok(())
            })
            .err()
            .unwrap()
            .to_string();
        assert!(!error.contains("sensitive"));
        assert!(!config.data_dir.exists());
        let other = config
            .config_dir
            .join("Antigravity IDE/User/globalStorage/state.vscdb");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(other, b"anything").unwrap();
        assert!(platform::database_path(&config, Target::Desktop).is_err());
    }

    #[test]
    fn keyring_switch_and_restore_keep_original_per_collection_values() {
        let temp = temp_dir();
        let config = config(temp.path());
        let old = vec![
            keyring_record("login", "first"),
            keyring_record("default", "second"),
        ];
        let backend = FakeKeyring {
            records: RefCell::new(old.clone()),
            fail_next: Cell::new(false),
            fail_always: Cell::new(false),
        };
        let report = switch_with_backend(
            &config,
            &credential("new"),
            Target::Cli,
            &[],
            Some(&backend),
            |_| Ok(()),
        )
        .unwrap();
        for record in backend.snapshot().unwrap() {
            let credential =
                parse_credential(&serde_json::from_str(&record.secret).unwrap()).unwrap();
            assert_eq!(credential.refresh_token, "refresh-new");
        }
        restore_with_backend(&config, report.backup_id.as_ref().unwrap(), Some(&backend)).unwrap();
        assert!(records_equal(&backend.snapshot().unwrap(), &old).unwrap());
    }

    #[test]
    fn backup_restore_rejects_path_traversal_and_out_of_scope_files() {
        let temp = temp_dir();
        let config = config(temp.path());
        assert!(load_manifest(&config, "../../accounts").is_err());
        let report =
            switch_with_backend(&config, &credential("one"), Target::Cli, &[], None, |_| {
                Ok(())
            })
            .unwrap();
        let id = report.backup_id.unwrap();
        let mut manifest = load_manifest(&config, &id).unwrap();
        manifest.files[0].path = temp.path().join("unrelated");
        save_manifest(&config, &manifest).unwrap();
        assert!(restore_with_backend(&config, &id, None).is_err());
    }

    #[test]
    fn concurrent_file_change_is_preserved_and_stops_the_plan() {
        let temp = temp_dir();
        let config = config(temp.path());
        let path = config.gemini_dir.join("jetski-standalone-oauth-token");
        seed_file(&path, &credential("initial"));
        let expected = platform::read_optional_file(&path).unwrap();
        seed_file(&path, &credential("concurrent"));
        let plan = Plan {
            target: Target::Cli,
            files: vec![FileWrite {
                path: path.clone(),
                data: Some(b"would overwrite".to_vec()),
                mode: 0o600,
                extra: false,
                expected: Some(expected),
            }],
            database: None,
            keyring: None,
            keyring_expected: None,
            restoring_from: None,
            intended_credential: None,
        };
        let error = execute_plan(&config, plan, None, |_| Ok(()))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("准备期间发生变化"));
        assert_eq!(
            platform::read_native(&path)
                .unwrap()
                .unwrap()
                .1
                .refresh_token,
            "refresh-concurrent"
        );
        assert!(!config.data_dir.exists());
    }

    #[test]
    fn concurrent_database_change_is_not_overwritten() {
        let temp = temp_dir();
        let config = config(temp.path());
        let path = seed_database(&config, &credential("old"));
        let expected = Database::open(&path, false).unwrap().rows().unwrap();
        let desired = protocol::updated_rows(&expected, &credential("desired")).unwrap();
        let mut concurrent = Database::open(&path, true).unwrap();
        concurrent
            .write_rows(&protocol::updated_rows(&expected, &credential("concurrent")).unwrap())
            .unwrap();
        concurrent.commit().unwrap();
        let plan = Plan {
            target: Target::Desktop,
            files: Vec::new(),
            database: Some(DatabaseWrite {
                path: path.clone(),
                rows: desired,
                expected: Some(expected),
            }),
            keyring: None,
            keyring_expected: None,
            restoring_from: None,
            intended_credential: None,
        };
        assert!(execute_plan(&config, plan, None, |_| Ok(())).is_err());
        let rows = Database::open(&path, false).unwrap().rows().unwrap();
        assert_eq!(
            protocol::credential_from_rows(&rows)
                .unwrap()
                .unwrap()
                .refresh_token,
            "refresh-concurrent"
        );
        assert!(!config.data_dir.exists());
    }

    #[test]
    fn large_account_store_backups_remain_readable() {
        let temp = temp_dir();
        let config = config(temp.path());
        let path = config.data_dir.join("accounts.json");
        atomic_write(&path, &vec![b'x'; 13 * 1024 * 1024]).unwrap();
        let report = switch_with_backend(
            &config,
            &credential("one"),
            Target::Cli,
            &[(path, b"replacement".to_vec())],
            None,
            |_| Ok(()),
        )
        .unwrap();
        let manifest = load_manifest(&config, report.backup_id.as_ref().unwrap()).unwrap();
        assert!(manifest.files.iter().any(|snapshot| snapshot.extra));
        assert_eq!(list_backups(&config).unwrap().len(), 1);
    }

    struct ConcurrentKeyring {
        records: Arc<Mutex<Vec<KeyringRecord>>>,
        snapshot_ready: Option<mpsc::Sender<()>>,
        snapshot_sent: AtomicBool,
        write_started: Option<mpsc::Sender<()>>,
        fail_once: AtomicBool,
        a_done: Arc<(Mutex<bool>, Condvar)>,
    }
    impl KeyringBackend for ConcurrentKeyring {
        fn snapshot(&self) -> Result<Vec<KeyringRecord>> {
            let records = self.records.lock().unwrap().clone();
            if !self.snapshot_sent.swap(true, Ordering::SeqCst) {
                if let Some(sender) = &self.snapshot_ready {
                    let _ = sender.send(());
                }
            }
            Ok(records)
        }
        fn write(&self, records: &[KeyringRecord]) -> Result<()> {
            if self.fail_once.swap(false, Ordering::SeqCst) {
                if let Some(sender) = &self.write_started {
                    let _ = sender.send(());
                }
                let (done, condition) = &*self.a_done;
                let (done, timeout) = condition
                    .wait_timeout_while(done.lock().unwrap(), Duration::from_secs(5), |done| !*done)
                    .unwrap();
                if timeout.timed_out() && !*done {
                    bail!("测试同步超时");
                }
                bail!("模拟 B 写入失败");
            }
            *self.records.lock().unwrap() = records.to_vec();
            Ok(())
        }
        fn clear(&self) -> Result<()> {
            self.records.lock().unwrap().clear();
            Ok(())
        }
    }

    fn concurrent_transaction_regression(shared_files: bool) {
        let temp = temp_dir();
        let config_a = config(&temp.path().join("a"));
        let mut config_b = config(&temp.path().join("b"));
        if shared_files {
            config_b.gemini_dir = config_a.gemini_dir.clone();
        }
        seed_file(
            &config_a.gemini_dir.join("jetski-standalone-oauth-token"),
            &credential("old"),
        );
        if !shared_files {
            seed_file(
                &config_b.gemini_dir.join("jetski-standalone-oauth-token"),
                &credential("old"),
            );
        }
        let records = Arc::new(Mutex::new(vec![keyring_record("login", "old")]));
        let a_done = Arc::new((Mutex::new(false), Condvar::new()));
        let (a_ready_tx, a_ready_rx) = mpsc::channel();
        let (a_release_tx, a_release_rx) = mpsc::channel();
        let (b_snapshot_tx, b_snapshot_rx) = mpsc::channel();
        let (b_write_tx, b_write_rx) = mpsc::channel();
        let backend_a = ConcurrentKeyring {
            records: records.clone(),
            snapshot_ready: None,
            snapshot_sent: AtomicBool::new(false),
            write_started: None,
            fail_once: AtomicBool::new(false),
            a_done: a_done.clone(),
        };
        let backend_b = ConcurrentKeyring {
            records: records.clone(),
            snapshot_ready: Some(b_snapshot_tx),
            snapshot_sent: AtomicBool::new(false),
            write_started: Some(b_write_tx),
            fail_once: AtomicBool::new(true),
            a_done: a_done.clone(),
        };
        let thread_a_config = config_a.clone();
        let a = thread::spawn(move || {
            switch_with_backend(
                &thread_a_config,
                &credential("a"),
                Target::Cli,
                &[],
                Some(&backend_a),
                |index| {
                    if index == 0 {
                        a_ready_tx.send(()).unwrap();
                        a_release_rx
                            .recv_timeout(Duration::from_secs(5))
                            .context("等待测试释放 A 超时")?;
                    }
                    Ok(())
                },
            )
        });
        let ready = a_ready_rx.recv_timeout(Duration::from_secs(5));
        let b = thread::spawn(move || {
            switch_with_backend(
                &config_b,
                &credential("b"),
                Target::Cli,
                &[],
                Some(&backend_b),
                |_| Ok(()),
            )
        });
        let b_prepared = b_snapshot_rx.recv_timeout(Duration::from_secs(5));
        // B has captured a stale plan while A holds the resource lock. It must
        // not reach its intentionally failing keyring store until A is done.
        let b_wrote_early = b_write_rx.recv_timeout(Duration::from_millis(150)).is_ok();
        let _ = a_release_tx.send(());
        let a_result = a.join().unwrap();
        let (done, condition) = &*a_done;
        *done.lock().unwrap() = true;
        condition.notify_all();
        let b_result = b.join().unwrap();
        assert!(ready.is_ok() && b_prepared.is_ok());
        assert!(
            !b_wrote_early,
            "B entered shared keyring writes during A's transaction"
        );
        assert!(a_result.unwrap().applied);
        let b_error = b_result.err().unwrap().to_string();
        assert!(b_error.contains("准备期间发生变化"));
        let value: serde_json::Value =
            serde_json::from_str(&records.lock().unwrap()[0].secret).unwrap();
        assert_eq!(parse_credential(&value).unwrap().refresh_token, "refresh-a");
        assert_eq!(
            platform::read_native(&config_a.gemini_dir.join("jetski-standalone-oauth-token"))
                .unwrap()
                .unwrap()
                .1
                .refresh_token,
            "refresh-a"
        );
    }

    #[test]
    fn different_stores_sharing_files_cannot_rollback_a_successful_peer() {
        concurrent_transaction_regression(true);
    }

    #[test]
    fn different_file_roots_sharing_keyring_cannot_rollback_a_successful_peer() {
        concurrent_transaction_regression(false);
    }

    #[test]
    fn restore_waits_for_the_same_shared_credential_lock() {
        let temp = temp_dir();
        let config = config(temp.path());
        let path = config.gemini_dir.join("jetski-standalone-oauth-token");
        seed_file(&path, &credential("old"));
        let report =
            switch_with_backend(&config, &credential("new"), Target::Cli, &[], None, |_| {
                Ok(())
            })
            .unwrap();
        let id = report.backup_id.unwrap();
        let locks = ResourceLocks::acquire_paths(
            BTreeSet::from([adjacent_lock_path(&path).unwrap()]),
            Duration::from_secs(1),
        )
        .unwrap();
        let config_copy = config.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let restore_thread = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = restore_with_backend(&config_copy, &id, None);
            finished_tx.send(()).unwrap();
            result
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let completed_early = finished_rx.recv_timeout(Duration::from_millis(150)).is_ok();
        let while_locked = platform::read_native(&path)
            .unwrap()
            .unwrap()
            .1
            .refresh_token;
        drop(locks);
        let restored = restore_thread.join().unwrap().unwrap();
        assert!(!completed_early);
        assert_eq!(while_locked, "refresh-new");
        assert!(restored.applied);
        assert_eq!(
            platform::read_native(&path)
                .unwrap()
                .unwrap()
                .1
                .refresh_token,
            "refresh-old"
        );
    }

    #[test]
    fn semantic_readback_rejects_an_unchanged_nested_account_and_rolls_back() {
        let temp = temp_dir();
        let config = config(temp.path());
        let path = config.gemini_dir.join("jetski-standalone-oauth-token");
        seed_file(&path, &credential("old"));
        let before = fs::read(&path).unwrap();
        let mut payload = native_payload(&credential("new"), None).unwrap();
        payload["credentials"] = serde_json::to_value(credential("old")).unwrap();
        let plan = Plan {
            target: Target::Cli,
            files: vec![FileWrite {
                path: path.clone(),
                data: Some(encode(&payload).unwrap()),
                mode: 0o600,
                extra: false,
                expected: Some(Some(before.clone())),
            }],
            database: None,
            keyring: None,
            keyring_expected: None,
            restoring_from: None,
            intended_credential: Some(credential("new")),
        };
        let error = execute_plan(&config, plan, None, |_| Ok(()))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("凭据回读仍指向不同账号"));
        assert_eq!(fs::read(path).unwrap(), before);
    }
}
