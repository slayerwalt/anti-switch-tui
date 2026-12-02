//! Manually update the running Linux executable from the project's stable release.
use std::{
    cmp::Ordering,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use fs2::FileExt;
use reqwest::blocking::Client;
use semver::Version;

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
const LATEST: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/latest");
const TAG_PREFIX: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/tag/v");
const MAX_ARCHIVE: u64 = 64 * 1024 * 1024;
const MAX_BINARY: u64 = 128 * 1024 * 1024;

trait Releases {
    fn latest(&self) -> Result<Version>;
    fn archive(&self, version: &Version, package: &str) -> Result<Box<dyn Read>>;
}

fn release_version(url: &str) -> Result<Version> {
    url.strip_prefix(TAG_PREFIX)
        .and_then(|tag| Version::parse(tag).ok())
        .filter(|version| version.pre.is_empty() && version.build.is_empty())
        .context("GitHub 尚未提供可用的 v主版本.次版本.修订号 稳定发行版。")
}

impl Releases for Client {
    fn latest(&self) -> Result<Version> {
        let response = self
            .head(LATEST)
            .send()
            .map_err(|_| anyhow!("无法连接 GitHub 检查更新，请检查网络或代理。"))?;
        ensure!(
            response.status().is_success(),
            "查询 GitHub Release 失败（HTTP {}）。",
            response.status().as_u16()
        );
        release_version(response.url().as_str())
    }

    fn archive(&self, version: &Version, package: &str) -> Result<Box<dyn Read>> {
        let url = format!("{REPOSITORY}/releases/download/v{version}/{package}.tar.gz");
        let response = self
            .get(url)
            .send()
            .map_err(|_| anyhow!("无法下载新版发行包，请检查网络或代理。"))?;
        ensure!(
            response.status().is_success(),
            "下载发行包失败（HTTP {}），请检查该版本的 Linux x86_64 附件。",
            response.status().as_u16()
        );
        ensure!(
            response.content_length().is_none_or(|n| n <= MAX_ARCHIVE),
            "下载的发行包过大。"
        );
        Ok(Box::new(response))
    }
}

fn copy_bounded(reader: impl Read, output: &mut File, limit: u64) -> Result<()> {
    let copied = io::copy(&mut reader.take(limit + 1), output)
        .map_err(|_| anyhow!("无法完整读取或写入更新文件。"))?;
    ensure!(
        copied > 0 && copied <= limit,
        "更新文件为空或超出大小限制。"
    );
    Ok(())
}

fn extract(archive: &Path, member: &str, dest: &Path) -> Result<()> {
    let mut file = File::create_new(dest).context("无法创建新版程序临时文件。")?;
    // Only the named member is streamed to our file; archive paths are never unpacked.
    let mut tar = Command::new("tar")
        .arg("-xzOf")
        .arg(archive)
        .arg("--")
        .arg(member)
        .env_remove("TAR_OPTIONS")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("无法启动 tar 解包，请确认已安装 tar 和 gzip。")?;
    let copied = copy_bounded(
        tar.stdout.take().expect("piped stdout"),
        &mut file,
        MAX_BINARY,
    );
    if copied.is_err() {
        let _ = tar.kill();
    }
    let status = tar.wait().context("无法等待发行包解压完成。")?;
    ensure!(
        status.success(),
        "发行包损坏或缺少当前平台的 anti-switch 程序。"
    );
    copied?;
    file.sync_all().context("无法保存新版程序。")
}

fn verify_candidate(candidate: &Path, version: &Version) -> Result<()> {
    let mut child = Command::new("timeout")
        .args(["-k", "1", "5"])
        .arg(candidate)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("无法启动 timeout 验证新版程序。")?;
    let mut output = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("piped stdout")
        .take(256)
        .read_to_end(&mut output);
    let status = child.wait().context("无法等待新版程序完成版本检查。")?;
    read.context("无法读取新版程序版本。")?;
    ensure!(
        status.success()
            && output.len() < 256
            && String::from_utf8_lossy(&output).trim() == format!("anti-switch {version}"),
        "新版程序无法运行或版本与发行标签不一致，已保留原程序。"
    );
    Ok(())
}

fn update_at(
    source: &impl Releases,
    current: &Version,
    target: &Path,
    running: &Metadata,
    check_only: bool,
) -> Result<String> {
    let latest = source.latest()?;
    match latest.cmp_precedence(current) {
        Ordering::Equal => return Ok(format!("anti-switch {current} 已是最新稳定版。")),
        Ordering::Less => {
            return Ok(format!(
                "当前版本 {current} 高于 GitHub 最新稳定版 {latest}。"
            ))
        }
        Ordering::Greater if check_only => {
            return Ok(format!(
                "发现新版本 {latest}（当前 {current}），运行 anti-switch update 即可升级。"
            ))
        }
        Ordering::Greater => {}
    }
    let parent = target.parent().context("无法定位程序所在目录。")?;
    let dir = File::open(parent).context("无法打开程序所在目录。")?;
    let stage = tempfile::Builder::new()
        .prefix(".anti-switch-update.")
        .tempdir_in(parent)
        .context("无法在安装目录暂存更新，请确认当前用户有写入权限。")?;
    let package = format!("anti-switch-v{latest}-linux-x86_64");
    let archive = stage.path().join("package.tar.gz");
    let mut download = File::create_new(&archive).context("无法创建下载临时文件。")?;
    copy_bounded(
        source.archive(&latest, &package)?,
        &mut download,
        MAX_ARCHIVE,
    )?;
    drop(download);
    let candidate = stage.path().join("anti-switch");
    extract(&archive, &format!("{package}/anti-switch"), &candidate)?;
    fs::set_permissions(
        &candidate,
        fs::Permissions::from_mode(running.mode() & 0o777),
    )
    .context("无法设置新版程序权限。")?;
    verify_candidate(&candidate, &latest)?;

    // The installer uses the same directory lock. A process started from the old
    // executable must not overwrite a replacement installed while it downloaded.
    FileExt::lock_exclusive(&dir).context("无法锁定安装目录。")?;
    let installed =
        fs::symlink_metadata(target).context("当前程序路径已变化，请重新运行更新命令。")?;
    if (installed.dev(), installed.ino()) != (running.dev(), running.ino()) {
        bail!("当前程序已被其他操作替换，请重新运行 anti-switch update。");
    }
    fs::rename(&candidate, target).context("无法替换当前程序，请检查安装目录权限。")?;
    dir.sync_all().context("已替换程序，但同步安装目录失败。")?;
    Ok(format!("anti-switch 已从 {current} 更新到 {latest}。"))
}

pub fn run(check_only: bool) -> Result<String> {
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "当前发布的更新包适用于 x86_64 Linux 和 WSL。"
    );
    let target = std::env::current_exe().context("无法定位正在运行的程序。")?;
    let running = fs::metadata("/proc/self/exe").context("无法读取正在运行的程序信息。")?;
    let client = Client::builder()
        .https_only(true)
        .user_agent(concat!("anti-switch/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(90))
        .build()
        .map_err(|_| anyhow!("无法初始化 GitHub 更新连接。"))?;
    let current = Version::parse(env!("CARGO_PKG_VERSION")).context("当前程序版本无效。")?;
    update_at(&client, &current, &target, &running, check_only)
}

#[cfg(test)]
mod tests;
