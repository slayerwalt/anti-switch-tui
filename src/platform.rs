//! Linux credential locations and small, testable native adapters.

use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    os::unix::{fs::MetadataExt, fs::PermissionsExt, process::CommandExt},
    path::{Component, Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::{
    account::parse_credential,
    model::{AppConfig, CheckItem, Credential, CredentialSource, DesktopMode, KeyringMode, Target},
    protocol::{self, Rows, DB_KEYS},
};

const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_SECRET_OUTPUT: u64 = 2 * 1024 * 1024;
pub(crate) const LOGIN_COLLECTION: &str = "/org/freedesktop/secrets/collection/login";

pub(crate) fn absolute(path: &Path) -> Result<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("无法读取当前目录。")?
            .join(path)
    };
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => bail!("凭据路径不能含有 ..：{}", path.display()),
            Component::CurDir => {}
            _ => clean.push(part),
        }
    }
    Ok(clean)
}

pub(crate) fn validate_file_path(path: &Path) -> Result<()> {
    let path = absolute(path)?;
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    bail!("凭据路径不能经过符号链接：{}", current.display());
                }
                if current != path && !metadata.is_dir() {
                    bail!("凭据路径的父级不是目录：{}", current.display());
                }
                if current == path && !metadata.is_file() {
                    bail!("目标不是普通文件：{}", current.display());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => bail!("无法检查凭据路径：{}", current.display()),
        }
    }
    Ok(())
}

pub(crate) fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>> {
    read_optional_file_limit(path, MAX_FILE)
}

pub(crate) fn read_optional_file_limit(path: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    validate_file_path(path)?;
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => bail!("无法读取凭据文件：{}", path.display()),
    };
    if metadata.len() > limit {
        bail!("凭据文件过大：{}", path.display());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|_| anyhow!("无法读取凭据文件：{}", path.display()))?;
    if bytes.len() as u64 > limit {
        bail!("凭据文件过大：{}", path.display());
    }
    Ok(Some(bytes))
}

pub(crate) fn read_native(path: &Path) -> Result<Option<(serde_json::Value, Credential)>> {
    let Some(bytes) = read_optional_file(path)? else {
        return Ok(None);
    };
    let value = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow!("原生凭据 JSON 无效：{}", path.display()))?;
    let credential = parse_credential(&value)
        .with_context(|| format!("无法解析原生凭据：{}", path.display()))?;
    Ok(Some((value, credential)))
}

pub(crate) fn credential_files(
    config: &AppConfig,
    target: Target,
) -> Result<Vec<(PathBuf, Target)>> {
    let mut paths = vec![(
        absolute(&config.gemini_dir.join("jetski-standalone-oauth-token"))?,
        Target::Both,
    )];
    if target.includes_cli() {
        paths.push((
            absolute(
                &config
                    .gemini_dir
                    .join("antigravity-cli/antigravity-oauth-token"),
            )?,
            Target::Cli,
        ));
    }
    Ok(paths)
}

pub(crate) fn database_path(config: &AppConfig, target: Target) -> Result<Option<PathBuf>> {
    if !target.includes_desktop() {
        return Ok(None);
    }
    if config.desktop_mode == DesktopMode::Native {
        if config.db_path.is_some() {
            bail!("native 模式与 --db-path 不能同时指定。");
        }
        return Ok(None);
    }
    if let Some(path) = &config.db_path {
        let path = absolute(path)?;
        validate_file_path(&path)?;
        if !path.is_file() {
            bail!("指定的客户端数据库不存在：{}", path.display());
        }
        return Ok(Some(path));
    }
    let mut candidates = BTreeSet::new();
    for name in [
        "Antigravity",
        "Antigravity IDE",
        "antigravity-ide",
        "antigravity_ide",
        "antigravity",
    ] {
        let path = absolute(
            &config
                .config_dir
                .join(name)
                .join("User/globalStorage/state.vscdb"),
        )?;
        if path.exists() {
            validate_file_path(&path)?;
            candidates.insert(path);
        }
    }
    if candidates.len() > 1 {
        bail!("发现多个客户端数据库，请通过 --db-path 明确选择其中一个。");
    }
    if let Some(path) = candidates.into_iter().next() {
        return Ok(Some(path));
    }
    if config.desktop_mode == DesktopMode::Sqlite {
        bail!("没有发现客户端 SQLite 数据库；请先启动客户端，或指定 --db-path。");
    }
    Ok(None)
}

pub(crate) struct Database {
    pub(crate) path: PathBuf,
    connection: Connection,
    transaction: bool,
}

impl Database {
    pub(crate) fn open(path: &Path, write: bool) -> Result<Self> {
        validate_file_path(path)?;
        let flags = if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let connection = Connection::open_with_flags(path, flags)
            .map_err(|_| anyhow!("无法打开客户端数据库：{}", path.display()))?;
        connection.busy_timeout(Duration::from_secs(3))?;
        let columns: Vec<String> = {
            let mut statement = connection
                .prepare("PRAGMA table_info(ItemTable)")
                .map_err(|_| anyhow!("无法检查客户端数据库结构。"))?;
            let values = statement
                .query_map([], |row| row.get(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            values
        };
        if !columns.iter().any(|column| column == "key")
            || !columns.iter().any(|column| column == "value")
        {
            bail!("客户端数据库没有受支持的 ItemTable(key, value) 结构。");
        }
        if write {
            connection
                .execute_batch("BEGIN IMMEDIATE")
                .map_err(|_| anyhow!("客户端数据库正忙或无法写入，请先退出客户端。"))?;
        }
        Ok(Self {
            path: path.to_path_buf(),
            connection,
            transaction: write,
        })
    }

    pub(crate) fn rows(&self) -> Result<Rows> {
        let mut result = Rows::new();
        for key in DB_KEYS {
            let count: i64 = self
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM ItemTable WHERE key = ?1",
                    [key],
                    |row| row.get(0),
                )
                .map_err(|_| anyhow!("无法读取客户端登录记录。"))?;
            if count > 1 {
                bail!("客户端数据库包含重复登录字段，已停止操作。");
            }
            let value: Option<String> = self
                .connection
                .query_row("SELECT value FROM ItemTable WHERE key = ?1", [key], |row| {
                    row.get(0)
                })
                .optional()
                .map_err(|_| anyhow!("客户端登录字段的类型或格式无效。"))?;
            result.insert(key.to_owned(), value);
        }
        Ok(result)
    }

    pub(crate) fn write_rows(&self, rows: &Rows) -> Result<()> {
        if !self.transaction || rows.keys().any(|key| !DB_KEYS.contains(&key.as_str())) {
            bail!("数据库恢复范围无效。");
        }
        for key in DB_KEYS {
            match rows.get(key).and_then(|value| value.as_ref()) {
                Some(value) => {
                    self.connection
                        .execute("DELETE FROM ItemTable WHERE key = ?1", [key])
                        .map_err(|_| anyhow!("无法更新客户端登录记录。"))?;
                    self.connection
                        .execute(
                            "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
                            [key, value],
                        )
                        .map_err(|_| anyhow!("无法写入客户端登录记录。"))?;
                }
                None => {
                    self.connection
                        .execute("DELETE FROM ItemTable WHERE key = ?1", [key])
                        .map_err(|_| anyhow!("无法恢复客户端登录记录。"))?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn commit(&mut self) -> Result<()> {
        if self.transaction {
            self.connection
                .execute_batch("COMMIT")
                .map_err(|_| anyhow!("客户端数据库事务提交失败。"))?;
            self.transaction = false;
        }
        Ok(())
    }

    pub(crate) fn rollback(&mut self) -> Result<()> {
        if self.transaction {
            self.connection
                .execute_batch("ROLLBACK")
                .map_err(|_| anyhow!("客户端数据库事务回滚失败。"))?;
            self.transaction = false;
        }
        Ok(())
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if self.transaction {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct KeyringRecord {
    pub(crate) collection: String,
    pub(crate) label: String,
    pub(crate) secret: String,
}

pub(crate) trait KeyringBackend {
    fn snapshot(&self) -> Result<Vec<KeyringRecord>>;
    fn write(&self, records: &[KeyringRecord]) -> Result<()>;
    fn clear(&self) -> Result<()>;
}

pub(crate) struct SecretTool {
    executable: PathBuf,
    timeout: Duration,
}

struct ToolOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn executable_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(name))
        .find(|path| {
            fs::metadata(path)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

pub(crate) fn keyring_backend(mode: KeyringMode) -> Result<Option<SecretTool>> {
    if mode == KeyringMode::Off {
        return Ok(None);
    }
    if let Some(executable) = executable_path("secret-tool") {
        return Ok(Some(SecretTool {
            executable,
            timeout: Duration::from_secs(10),
        }));
    }
    if mode == KeyringMode::Required {
        bail!("未安装 secret-tool；钥匙环模式需要 libsecret-tools 和可用的 Secret Service 会话。");
    }
    Ok(None)
}

impl SecretTool {
    fn run(&self, args: &[&str], input: Option<&str>) -> Result<ToolOutput> {
        let mut command = Command::new(&self.executable);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The short-lived tool gets its own group so timeout cleanup cannot kill
        // the invoking shell and can close pipes held by its own child helpers.
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .map_err(|_| anyhow!("无法启动 secret-tool。"))?;
        let pid = child.id() as i32;
        let stdin = child.stdin.take();
        let input = input.map(|value| value.as_bytes().to_vec());
        let (finished_tx, finished_rx) = mpsc::channel();
        let input_finished = finished_tx.clone();
        let writer = thread::spawn(move || -> std::io::Result<()> {
            let result = if let (Some(mut stdin), Some(input)) = (stdin, input) {
                stdin.write_all(&input)
            } else {
                Ok(())
            };
            let _ = input_finished.send(());
            result
        });
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stdout_finished = finished_tx.clone();
        let stdout_reader = thread::spawn(move || {
            let mut result = Vec::new();
            let read = stdout
                .take(MAX_SECRET_OUTPUT + 1)
                .read_to_end(&mut result)
                .map(|_| result);
            let _ = stdout_finished.send(());
            read
        });
        let stderr_reader = thread::spawn(move || {
            let mut result = Vec::new();
            let read = stderr
                .take(MAX_SECRET_OUTPUT + 1)
                .read_to_end(&mut result)
                .map(|_| result);
            let _ = finished_tx.send(());
            read
        });
        let started = Instant::now();
        let waited = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if started.elapsed() < self.timeout => {
                    thread::sleep(Duration::from_millis(20))
                }
                _ => {
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(anyhow!(
                        "钥匙环操作超时或失败，请检查 D-Bus 会话与解锁状态。"
                    ));
                }
            }
        };
        let mut pipe_timeout = false;
        for _ in 0..3 {
            if finished_rx
                .recv_timeout(self.timeout.saturating_sub(started.elapsed()))
                .is_err()
            {
                // A completed secret-tool can leave a helper holding its pipes.
                // Include pipe drainage and stdin delivery in the same deadline.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                pipe_timeout = true;
                break;
            }
        }
        let input_result = writer.join().map_err(|_| anyhow!("钥匙环输入线程失败。"))?;
        let stdout = stdout_reader
            .join()
            .map_err(|_| anyhow!("钥匙环读取线程失败。"))?
            .map_err(|_| anyhow!("无法读取钥匙环响应。"))?;
        let stderr = stderr_reader
            .join()
            .map_err(|_| anyhow!("钥匙环读取线程失败。"))?
            .map_err(|_| anyhow!("无法读取钥匙环响应。"))?;
        let status = waited?;
        if pipe_timeout {
            bail!("钥匙环通信超时，已终止本次工具进程。");
        }
        if stdout.len() as u64 > MAX_SECRET_OUTPUT || stderr.len() as u64 > MAX_SECRET_OUTPUT {
            bail!("钥匙环响应过大，已停止操作。");
        }
        if status.success() && input_result.is_err() {
            bail!("无法完整传递钥匙环凭据。");
        }
        Ok(ToolOutput {
            status,
            stdout,
            stderr,
        })
    }
}

struct KeyringItem {
    collection: Option<String>,
    label: String,
    secret: String,
    credential: Credential,
}

fn parse_keyring_search(output: &[u8]) -> Result<Vec<KeyringItem>> {
    let text = std::str::from_utf8(output).map_err(|_| anyhow!("钥匙环响应不是有效文本。"))?;
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut sections: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if let Some(path) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            sections.push((path.to_string(), String::new()));
        } else if let Some((_, body)) = sections.last_mut() {
            body.push_str(line);
            body.push('\n');
        } else if !line.trim().is_empty() {
            bail!("无法识别钥匙环响应格式。");
        }
    }
    let mut seen = BTreeSet::new();
    let mut records = Vec::new();
    for (path, body) in sections {
        // libsecret may print just [/item_id], or [no path] for a non-D-Bus item.
        let collection = match path.rsplit_once('/') {
            Some(("", id))
                if !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
            {
                None
            }
            None if path == "no path" => None,
            Some((collection, _)) => {
                validate_collection(collection)?;
                if !seen.insert(collection.to_owned()) {
                    bail!("钥匙环同一集合中存在重复的 Antigravity 凭据，已停止操作。");
                }
                Some(collection.to_owned())
            }
            None => bail!("钥匙环条目路径无效。"),
        };
        let secret = body
            .strip_prefix("secret = ")
            .or_else(|| body.split_once("\nsecret = ").map(|(_, rest)| rest))
            .ok_or_else(|| anyhow!("无法读取钥匙环密钥，集合可能仍被锁定。"))?;
        let mut stream =
            serde_json::Deserializer::from_str(secret).into_iter::<serde_json::Value>();
        let value = stream
            .next()
            .ok_or_else(|| anyhow!("钥匙环凭据为空。"))?
            .map_err(|_| anyhow!("钥匙环凭据 JSON 格式无效。"))?;
        let credential =
            parse_credential(&value).context("钥匙环中不是受支持的 Antigravity 凭据。")?;
        let secret = secret[..stream.byte_offset()].to_string();
        let label = body
            .lines()
            .find_map(|line| line.strip_prefix("label = "))
            .unwrap_or("Antigravity")
            .to_string();
        records.push(KeyringItem {
            collection,
            label,
            secret,
            credential,
        });
    }
    if records.is_empty() {
        bail!("无法识别钥匙环响应中的账号条目。");
    }
    Ok(records)
}

pub(crate) fn validate_collection(collection: &str) -> Result<()> {
    let suffix = collection
        .strip_prefix("/org/freedesktop/secrets/collection/")
        .ok_or_else(|| anyhow!("钥匙环集合路径不受支持。"))?;
    if suffix.is_empty()
        || !suffix
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        bail!("钥匙环集合路径无效。");
    }
    Ok(())
}

impl SecretTool {
    fn search(&self) -> Result<Vec<KeyringItem>> {
        let output = self.run(
            &[
                "search",
                "--all",
                "--unlock",
                "service",
                "gemini",
                "username",
                "antigravity",
            ],
            None,
        )?;
        if !output.status.success() {
            if output.status.code() == Some(1)
                && output.stdout.is_empty()
                && output.stderr.is_empty()
            {
                return Ok(Vec::new());
            }
            bail!("钥匙环读取失败，请检查 Secret Service 是否可用且已解锁。");
        }
        parse_keyring_search(&output.stdout)
    }
}

impl KeyringBackend for SecretTool {
    fn snapshot(&self) -> Result<Vec<KeyringRecord>> {
        self.search()?
            .into_iter()
            .map(|item| {
                Ok(KeyringRecord {
                    collection: item.collection.context(
                        "secret-tool 未提供钥匙环集合的完整路径，无法创建可恢复的钥匙环备份。",
                    )?,
                    label: item.label,
                    secret: item.secret,
                })
            })
            .collect()
    }

    fn write(&self, records: &[KeyringRecord]) -> Result<()> {
        for record in records {
            validate_collection(&record.collection)?;
            let collection = format!("--collection={}", record.collection);
            let label = format!("--label={}", record.label);
            let output = self.run(
                &[
                    "store",
                    &collection,
                    &label,
                    "service",
                    "gemini",
                    "username",
                    "antigravity",
                ],
                Some(&record.secret),
            )?;
            if !output.status.success() {
                bail!("钥匙环凭据写入失败，请检查集合是否存在且已解锁。");
            }
        }
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        let output = self.run(
            &["clear", "service", "gemini", "username", "antigravity"],
            None,
        )?;
        if !output.status.success() {
            bail!("无法移除本次新建的 Antigravity 钥匙环凭据。");
        }
        Ok(())
    }
}

pub(crate) fn keyring_credentials(records: &[KeyringRecord]) -> Result<Vec<CredentialSource>> {
    records
        .iter()
        .map(|record| {
            let value = serde_json::from_str(&record.secret)
                .map_err(|_| anyhow!("钥匙环凭据 JSON 无效。"))?;
            Ok(CredentialSource {
                source: format!("钥匙环 {}", record.collection),
                target: Target::Both,
                credential: parse_credential(&value)?,
            })
        })
        .collect()
}

pub fn inspect(config: &AppConfig, target: Target) -> Result<Vec<CredentialSource>> {
    let mut sources = Vec::new();
    for (path, source_target) in credential_files(config, target)? {
        if let Some((_, credential)) = read_native(&path)? {
            sources.push(CredentialSource {
                source: path.display().to_string(),
                target: source_target,
                credential,
            });
        }
    }
    if let Some(path) = database_path(config, target)? {
        let database = Database::open(&path, false)?;
        if let Some(credential) = protocol::credential_from_rows(&database.rows()?)? {
            sources.push(CredentialSource {
                source: path.display().to_string(),
                target: Target::Desktop,
                credential,
            });
        }
    }
    if let Some(keyring) = keyring_backend(config.keyring)? {
        sources.extend(keyring.search()?.into_iter().map(|item| {
            CredentialSource {
                source: item
                    .collection
                    .map_or_else(|| "系统钥匙环".to_owned(), |path| format!("钥匙环 {path}")),
                target: Target::Both,
                credential: item.credential,
            }
        }));
    }
    Ok(sources)
}

pub fn capture(config: &AppConfig, target: Target) -> Result<Credential> {
    let sources = inspect(config, target)?;
    let Some(first) = sources.first() else {
        bail!("没有找到已登录的 Antigravity 凭据，请先在官方客户端完成登录。");
    };
    if sources
        .iter()
        .any(|source| source.credential.refresh_token != first.credential.refresh_token)
    {
        bail!("检测到不同来源的登录凭据不一致；请先统一客户端登录，或导入明确的凭据文件。");
    }
    let mut credential = sources
        .iter()
        .max_by_key(|source| source.credential.expires_at)
        .expect("non-empty sources")
        .credential
        .clone();
    if credential.email.is_empty() {
        credential.email = sources
            .iter()
            .find_map(|source| {
                (!source.credential.email.is_empty()).then(|| source.credential.email.clone())
            })
            .unwrap_or_default();
    }
    Ok(credential)
}

fn is_client_executable(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .trim_end_matches(" (deleted)");
    if [
        "agy",
        "agy_cli",
        "antigravity",
        "Antigravity",
        "antigravity-ide",
        "antigravity_ide",
    ]
    .contains(&name)
    {
        return true;
    }
    name.starts_with("language_server")
        && path.ancestors().any(|parent| {
            parent
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    [
                        "antigravity",
                        "Antigravity",
                        "Antigravity IDE",
                        "antigravity-ide",
                        ".antigravity",
                    ]
                    .contains(&name)
                })
        })
}

pub(crate) fn running_clients() -> Result<Vec<(u32, String)>> {
    let mut result = Vec::new();
    let current_uid = unsafe { libc::geteuid() };
    for entry in fs::read_dir("/proc").context("无法检查运行中的客户端进程。")? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.uid() != current_uid {
            continue;
        }
        let Ok(executable) = fs::read_link(entry.path().join("exe")) else {
            continue;
        };
        if is_client_executable(&executable) {
            result.push((
                pid,
                executable
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            ));
        }
    }
    result.sort();
    Ok(result)
}

pub(crate) fn check_running(allow_running: bool) -> Result<Vec<String>> {
    let running = running_clients()?;
    if running.is_empty() {
        return Ok(Vec::new());
    }
    if !allow_running {
        let entries = running
            .iter()
            .map(|(pid, name)| format!("{name}({pid})"))
            .collect::<Vec<_>>()
            .join("、");
        bail!("检测到正在运行的客户端：{entries}。请先退出；仅更新下次启动凭据时可使用 --allow-running。");
    }
    Ok(vec![
        "客户端仍在运行：本次只校验持久化凭据，现有会话可能继续使用或回写旧账号。".into(),
    ])
}

pub fn diagnose(config: &AppConfig) -> Vec<CheckItem> {
    let mut items = vec![
        CheckItem {
            name: "运行平台".into(),
            ok: cfg!(target_os = "linux"),
            detail: "首版支持 Linux / WSL。".into(),
        },
        CheckItem {
            name: "账号库".into(),
            ok: config.data_dir.join("accounts.json").is_file(),
            detail: config.data_dir.display().to_string(),
        },
        CheckItem {
            name: "原生凭据".into(),
            ok: config
                .gemini_dir
                .join("jetski-standalone-oauth-token")
                .is_file(),
            detail: config.gemini_dir.display().to_string(),
        },
        CheckItem {
            name: "secret-tool".into(),
            ok: executable_path("secret-tool").is_some(),
            detail: match config.keyring {
                KeyringMode::Off => "本次明确使用文件模式。".into(),
                KeyringMode::Auto => {
                    "auto：工具存在时使用钥匙环，缺少时会明确提示仅文件模式。".into()
                }
                KeyringMode::Required => {
                    "required：必须存在工具及可用的 Secret Service 会话。".into()
                }
            },
        },
    ];
    match database_path(config, Target::Desktop) {
        Ok(Some(path)) => items.push(CheckItem {
            name: "客户端数据库".into(),
            ok: true,
            detail: path.display().to_string(),
        }),
        Ok(None) => items.push(CheckItem {
            name: "客户端数据库".into(),
            ok: config.desktop_mode != DesktopMode::Sqlite,
            detail: "使用原生凭据模式，未选择 SQLite。".into(),
        }),
        Err(error) => items.push(CheckItem {
            name: "客户端数据库".into(),
            ok: false,
            detail: error.to_string(),
        }),
    }
    match running_clients() {
        Ok(running) => items.push(CheckItem {
            name: "客户端进程".into(),
            ok: running.is_empty(),
            detail: format!("检测到 {} 个相关进程。", running.len()),
        }),
        Err(_) => items.push(CheckItem {
            name: "客户端进程".into(),
            ok: false,
            detail: "无法读取进程状态。".into(),
        }),
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    #[test]
    fn secret_search_retains_separate_collection_values_without_logging_them() {
        let input = concat!(
            "[/org/freedesktop/secrets/collection/login/1]\nlabel = Original\nsecret = {\"refresh_token\":\"first\"}\ncreated = 1\n",
            "[/org/freedesktop/secrets/collection/default/2]\nlabel = Second\nsecret = {\"refresh_token\":\"second\"}\n"
        );
        let records = parse_keyring_search(input.as_bytes()).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].collection.as_deref(), Some(LOGIN_COLLECTION));
        assert_eq!(records[0].label, "Original");
        assert_ne!(records[0].secret, records[1].secret);
    }

    #[test]
    fn locked_or_duplicate_keyring_records_are_not_silently_ignored() {
        let locked =
            "[/org/freedesktop/secrets/collection/login/1]\nlabel = Login\nlocked = true\n";
        assert!(parse_keyring_search(locked.as_bytes()).is_err());
        let duplicate = "[/org/freedesktop/secrets/collection/login/1]\nsecret = {\"refresh_token\":\"a\"}\n[/org/freedesktop/secrets/collection/login/2]\nsecret = {\"refresh_token\":\"b\"}\n";
        assert!(parse_keyring_search(duplicate.as_bytes()).is_err());
    }

    #[test]
    fn short_keyring_ids_allow_reading_without_guessing_a_collection_for_backups() {
        let temp = temp_dir();
        let script = temp.path().join("secret-tool");
        fs::write(
            &script,
            r#"#!/bin/sh
[ "$*" = 'search --all --unlock service gemini username antigravity' ] || exit 1
echo '[/7]'
echo 'label = secret = sample'
echo 'secret = {"refresh_token":"mock-one","email":"first@example.test"}'
echo '[no path]'
echo 'secret = {"refresh_token":"mock-two","email":"second@example.test"}'
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let tool = SecretTool {
            executable: script,
            timeout: Duration::from_secs(2),
        };
        let items = tool.search().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|item| item.collection.is_none()));
        assert_eq!(items[0].credential.email, "first@example.test");
        assert_eq!(items[1].credential.email, "second@example.test");
        let error = tool.snapshot().err().unwrap().to_string();
        assert!(error.contains("集合的完整路径") && !error.contains("mock-"));
    }

    #[test]
    fn subprocess_secrets_use_stdin_and_timeouts_are_bounded() {
        let temp = temp_dir();
        let script = temp.path().join("secret-tool");
        fs::write(
            &script,
            "#!/bin/sh\ncase \"$*\" in *sensitive-token*) exit 92;; esac\ncat\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let tool = SecretTool {
            executable: script.clone(),
            timeout: Duration::from_millis(500),
        };
        let output = tool.run(&["store"], Some("sensitive-token")).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"sensitive-token");
        fs::write(&script, "#!/bin/sh\nsleep 5\n").unwrap();
        let started = Instant::now();
        assert!(tool.run(&["search"], None).is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
        fs::write(&script, "#!/bin/sh\nsleep 5 &\nexit 0\n").unwrap();
        let started = Instant::now();
        assert!(tool.run(&["search"], None).is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn matching_uses_executable_identity_not_arbitrary_command_line_text() {
        assert!(is_client_executable(Path::new("/opt/antigravity/agy")));
        assert!(is_client_executable(Path::new(
            "/opt/Antigravity/language_server_linux_x64"
        )));
        assert!(!is_client_executable(Path::new("/bin/bash")));
        assert!(!is_client_executable(Path::new(
            "/tmp/antigravity-tests/test_runner"
        )));
        assert!(!is_client_executable(Path::new(
            "/opt/other/language_server_linux_x64"
        )));
    }

    #[test]
    fn symlink_credentials_are_rejected() {
        let temp = temp_dir();
        let real = temp.path().join("real");
        fs::write(&real, b"{}").unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(real, &link).unwrap();
        assert!(read_optional_file(&link).is_err());
    }
}
