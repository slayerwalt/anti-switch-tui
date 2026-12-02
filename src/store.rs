//! Private account storage. The caller holds StoreLock across read/modify/write.

use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{anyhow, bail, Context, Result};
use fs2::FileExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

use crate::{
    account::{validate_credential, validate_name},
    model::AccountStore,
};

const MAX_STORE_BYTES: u64 = 16 * 1024 * 1024;

fn reject_symlinks(path: &Path) -> Result<()> {
    for component in path.ancestors() {
        if component.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(component) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!("凭据路径不能经过符号链接。");
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => bail!("无法检查凭据路径。"),
        }
    }
    Ok(())
}

fn ensure_directory(path: &Path, tighten: bool) -> Result<()> {
    reject_symlinks(path)?;
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path).context("无法创建私有数据目录。")?;
    if !path.is_dir() {
        bail!("数据目录不是普通目录。");
    }
    #[cfg(unix)]
    if tighten {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .context("无法设置数据目录权限。")?;
    }
    Ok(())
}

pub fn private_dir(path: &Path) -> Result<()> {
    ensure_directory(path, true)
}

pub(crate) fn read_private_file(path: &Path, label: &str, limit: u64) -> Result<Option<Vec<u8>>> {
    reject_symlinks(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => bail!("无法读取{label}。"),
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("无法读取{label}信息。"))?;
    if !metadata.is_file() {
        bail!("{label}不是普通文件。");
    }
    if metadata.len() > limit {
        bail!("{label}超过大小限制（{limit} 字节）。");
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("无法读取{label}。"))?;
    if bytes.len() as u64 > limit {
        bail!("{label}超过大小限制（{limit} 字节）。");
    }
    Ok(Some(bytes))
}

pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    atomic_commit(path, data, false)
}

/// Publish a complete private file only if its name is still unoccupied.
/// The final commit, rather than an earlier existence check, enforces this.
pub fn atomic_create(path: &Path, data: &[u8]) -> Result<()> {
    atomic_commit(path, data, true)
}

fn atomic_commit(path: &Path, data: &[u8], create_new: bool) -> Result<()> {
    reject_symlinks(path)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => bail!("写入目标不是普通文件。"),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => bail!("无法检查写入目标。"),
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Do not chmod a pre-existing client directory or the user's home directory.
    ensure_directory(parent, false)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".anti-switch-")
        .tempfile_in(parent)
        .context("无法创建原子写入文件。")?;
    #[cfg(unix)]
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .context("无法设置凭据文件权限。")?;
    temporary.write_all(data).context("无法写入凭据文件。")?;
    temporary
        .as_file()
        .sync_all()
        .context("无法同步凭据文件。")?;
    if create_new {
        temporary.persist_noclobber(path).map_err(|error| {
            if error.error.kind() == std::io::ErrorKind::AlreadyExists {
                anyhow!("目标文件已存在，未覆盖。")
            } else {
                anyhow!("无法完成凭据文件原子创建。")
            }
        })?;
    } else {
        temporary
            .persist(path)
            .map_err(|_| anyhow!("无法完成凭据文件原子替换。"))?;
    }
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .context("无法同步凭据目录。")?;
    Ok(())
}

fn validate_state(state: &AccountStore) -> Result<()> {
    if state.version != 1 {
        bail!("账号库版本不受支持。");
    }
    for (name, account) in &state.accounts {
        validate_name(name)?;
        if name != &account.name {
            bail!("账号库中的别名索引不一致。");
        }
        if account.saved_at < 0 {
            bail!("账号库中的保存时间无效。");
        }
        validate_credential(&account.credential)?;
    }
    Ok(())
}

pub fn encode_store(state: &AccountStore) -> Result<Vec<u8>> {
    validate_state(state)?;
    let mut data = serde_json::to_vec_pretty(state).map_err(|_| anyhow!("无法编码账号库。"))?;
    data.push(b'\n');
    if data.len() as u64 > MAX_STORE_BYTES {
        bail!("账号库超过 16 MiB 限制。");
    }
    Ok(data)
}

pub struct Store {
    directory: PathBuf,
}

pub struct StoreLock {
    file: File,
}
impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

impl Store {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    pub fn path(&self) -> PathBuf {
        self.directory.join("accounts.json")
    }

    pub fn load(&self) -> Result<AccountStore> {
        let Some(bytes) = read_private_file(&self.path(), "账号库", MAX_STORE_BYTES)? else {
            return Ok(AccountStore::default());
        };
        let state: AccountStore = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow!("账号库格式无效，原文件已保留；请从备份恢复。"))?;
        validate_state(&state)?;
        Ok(state)
    }

    pub fn lock(&self) -> Result<StoreLock> {
        private_dir(&self.directory)?;
        let path = self.directory.join(".lock");
        reject_symlinks(&path)?;
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = options.open(path).context("无法打开账号库锁。")?;
        if !file.metadata().context("无法检查账号库锁。")?.is_file() {
            bail!("账号库锁不是普通文件。");
        }
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .context("无法设置账号库锁权限。")?;
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(StoreLock { file }),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                bail!("另一个 anti-switch 操作正在运行，请稍后重试。");
            }
            Err(_) => bail!("无法取得账号库锁。"),
        }
    }

    pub fn write(&self, state: &AccountStore) -> Result<()> {
        // Do not silently replace a corrupt existing store with a new empty one.
        self.load()?;
        private_dir(&self.directory)?;
        atomic_write(&self.path(), &encode_store(state)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{account::parse_credential, model::Account};
    use serde_json::json;

    fn state() -> AccountStore {
        let mut value = AccountStore::default();
        value.accounts.insert(
            "工作".into(),
            Account {
                weekly_history: vec![],
                check: None,
                name: "工作".into(),
                saved_at: 10,
                credential: parse_credential(
                    &json!({"email":"test@example.test","refresh_token":"fixture-refresh"}),
                )
                .unwrap(),
            },
        );
        value
    }

    #[test]
    fn empty_store_reads_without_creating_files() {
        let temp = crate::test_support::temp_dir();
        let store = Store::new(temp.path().join("absent"));
        assert!(store.load().unwrap().accounts.is_empty());
        assert!(!store.directory.exists());
    }

    #[test]
    fn private_roundtrip_and_exclusive_lock() {
        let temp = crate::test_support::temp_dir();
        let store = Store::new(temp.path().join("store"));
        let lock = store.lock().unwrap();
        store.write(&state()).unwrap();
        assert!(store.lock().is_err());
        assert_eq!(
            store.load().unwrap().accounts["工作"]
                .credential
                .refresh_token,
            "fixture-refresh"
        );
        #[cfg(unix)]
        {
            assert_eq!(
                fs::metadata(&store.directory).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(store.path()).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(lock);
        assert!(store.lock().is_ok());
    }

    #[test]
    fn damaged_store_is_not_overwritten_and_errors_are_redacted() {
        let temp = crate::test_support::temp_dir();
        let store = Store::new(temp.path().to_owned());
        let bad = b"{\"refresh_token\":\"sensitive-fixture-value\"";
        fs::write(store.path(), bad).unwrap();
        let message = store.write(&state()).err().unwrap().to_string();
        assert!(!message.contains("sensitive-fixture-value"));
        assert_eq!(fs::read(store.path()).unwrap(), bad);
    }

    #[test]
    fn invalid_new_state_preserves_existing_store() {
        let temp = crate::test_support::temp_dir();
        let store = Store::new(temp.path().to_owned());
        store.write(&state()).unwrap();
        let before = fs::read(store.path()).unwrap();
        let mut invalid = state();
        invalid.version = 999;
        assert!(store.write(&invalid).is_err());
        assert_eq!(fs::read(store.path()).unwrap(), before);
    }

    #[test]
    fn typed_store_cannot_bypass_normalized_auth_fields() {
        let temp = crate::test_support::temp_dir();
        let store = Store::new(temp.path().to_owned());
        let mut encoded = serde_json::to_value(state()).unwrap();
        encoded["accounts"]["工作"]["credential"]["auth_method"] = json!("");
        fs::write(store.path(), encoded.to_string()).unwrap();
        assert!(store.load().is_err());
    }

    #[test]
    fn concurrent_atomic_create_has_one_winner_without_overwrite() {
        use std::sync::{Arc, Barrier};

        let temp = crate::test_support::temp_dir();
        let path = temp.path().join("export.json");
        let barrier = Arc::new(Barrier::new(3));
        let handles: Vec<_> = [b'A', b'B']
            .into_iter()
            .map(|marker| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let data = vec![marker; 512 * 1024];
                    barrier.wait();
                    (marker, atomic_create(&path, &data).is_ok())
                })
            })
            .collect();
        barrier.wait();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        let winners: Vec<_> = results.iter().filter(|(_, success)| *success).collect();
        assert_eq!(winners.len(), 1);
        let winner = winners[0].0;
        let saved = fs::read(&path).unwrap();
        assert_eq!(saved.len(), 512 * 1024);
        assert!(saved.iter().all(|byte| *byte == winner));
        assert!(atomic_create(&path, b"must not replace").is_err());
        assert!(fs::read(&path).unwrap() == saved);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_destination_and_parent_are_rejected() {
        use std::os::unix::fs::symlink;
        let temp = crate::test_support::temp_dir();
        let original = temp.path().join("original");
        fs::write(&original, b"untouched").unwrap();
        let destination = temp.path().join("link");
        symlink(&original, &destination).unwrap();
        assert!(atomic_write(&destination, b"new").is_err());
        assert!(atomic_create(&destination, b"new").is_err());
        assert_eq!(fs::read(&original).unwrap(), b"untouched");
        let actual = temp.path().join("actual");
        fs::create_dir(&actual).unwrap();
        let linked_dir = temp.path().join("linked-dir");
        symlink(&actual, &linked_dir).unwrap();
        assert!(atomic_write(&linked_dir.join("secret"), b"new").is_err());
        assert!(!actual.join("secret").exists());
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_does_not_chmod_existing_client_directory() {
        let temp = crate::test_support::temp_dir();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let path = temp.path().join("secret.json");
        atomic_write(&path, b"one").unwrap();
        atomic_write(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(
            fs::metadata(temp.path()).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
