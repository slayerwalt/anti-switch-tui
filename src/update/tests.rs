use super::*;
use std::{cell::Cell, path::PathBuf};

struct Source {
    latest: Version,
    file: PathBuf,
    downloads: Cell<u32>,
}

impl Releases for Source {
    fn latest(&self) -> Result<Version> {
        Ok(self.latest.clone())
    }
    fn archive(&self, _: &Version, _: &str) -> Result<Box<dyn Read>> {
        self.downloads.set(self.downloads.get() + 1);
        Ok(Box::new(File::open(&self.file)?))
    }
}

fn program(version: &str) -> String {
    format!("#!/bin/sh\n[ \"$1\" = --version ] || exit 1\nprintf '%s\\n' 'anti-switch {version}'\n")
}

struct Fixture {
    root: tempfile::TempDir,
    target: PathBuf,
    original: Metadata,
    source: Source,
}

impl Fixture {
    fn new() -> Self {
        let root = crate::test_support::temp_dir();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let target = bin.join("anti-switch");
        fs::write(&target, program("0.1.9")).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
        let original = fs::metadata(&target).unwrap();
        let source = Source {
            latest: Version::new(0, 1, 10),
            file: root.path().join("release.tar.gz"),
            downloads: Cell::new(0),
        };
        Self {
            root,
            target,
            original,
            source,
        }
    }
    fn package(&self, member: &str, version: &str) {
        let name = format!("anti-switch-v{}-linux-x86_64", self.source.latest);
        let dir = self.root.path().join(&name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(member), program(version)).unwrap();
        assert!(Command::new("tar")
            .arg("-czf")
            .arg(&self.source.file)
            .arg("-C")
            .arg(self.root.path())
            .arg("--")
            .arg(&name)
            .status()
            .unwrap()
            .success());
    }
    fn update(&self, check: bool) -> Result<String> {
        update_at(
            &self.source,
            &Version::new(0, 1, 9),
            &self.target,
            &self.original,
            check,
        )
    }
    fn assert_original(&self) {
        assert_eq!(fs::read_to_string(&self.target).unwrap(), program("0.1.9"));
        assert_eq!(
            fs::read_dir(self.target.parent().unwrap()).unwrap().count(),
            1
        );
    }
}

#[test]
fn only_stable_release_tags_of_this_repository_are_accepted() {
    assert_eq!(
        release_version(&format!("{TAG_PREFIX}0.1.10")).unwrap(),
        Version::new(0, 1, 10)
    );
    for url in [
        LATEST.to_string(),
        format!("{TAG_PREFIX}0.1.10-rc.1"),
        format!("{TAG_PREFIX}0.1.10+local"),
        format!("{TAG_PREFIX}0.1.10/extra"),
        format!("{TAG_PREFIX}01.0.0"),
        "https://github.com/elsewhere/project/releases/tag/v0.1.10".into(),
    ] {
        assert!(release_version(&url).is_err());
    }
}

#[test]
fn check_only_equal_and_older_releases_never_download() {
    let mut f = Fixture::new();
    assert!(f.update(true).unwrap().contains("发现新版本 0.1.10"));
    f.source.latest = Version::new(0, 1, 9);
    assert!(f.update(false).unwrap().contains("已是最新"));
    f.source.latest = Version::new(0, 1, 8);
    assert!(f.update(false).unwrap().contains("高于"));
    assert_eq!(f.source.downloads.get(), 0);
    f.assert_original();
}

#[test]
fn upgrades_only_the_executable_and_preserves_permissions() {
    let f = Fixture::new();
    f.package("anti-switch", "0.1.10");
    let unrelated = f.target.with_file_name("unrelated");
    fs::write(&unrelated, "保留").unwrap();
    assert!(f.update(false).unwrap().contains("从 0.1.9 更新到 0.1.10"));
    assert_eq!(fs::read_to_string(&f.target).unwrap(), program("0.1.10"));
    assert_eq!(fs::metadata(&f.target).unwrap().mode() & 0o777, 0o750);
    assert_eq!(fs::read_to_string(unrelated).unwrap(), "保留");
    assert_eq!(fs::read_dir(f.target.parent().unwrap()).unwrap().count(), 2);
}

#[test]
fn broken_download_wrong_member_and_wrong_version_preserve_the_original() {
    let f = Fixture::new();
    assert!(f.update(false).is_err());
    f.assert_original();
    fs::write(&f.source.file, b"damaged").unwrap();
    assert!(f.update(false).is_err());
    f.assert_original();
    f.package("unexpected", "0.1.10");
    assert!(f.update(false).is_err());
    f.assert_original();
    f.package("anti-switch", "0.1.8");
    assert!(f
        .update(false)
        .unwrap_err()
        .to_string()
        .contains("发行标签"));
    f.assert_original();
}

#[test]
fn an_update_started_from_an_old_inode_cannot_replace_a_newer_installation() {
    let f = Fixture::new();
    f.package("anti-switch", "0.1.10");
    let newer = f.target.with_file_name("new");
    fs::write(&newer, program("0.2.0")).unwrap();
    fs::rename(&newer, &f.target).unwrap();
    assert!(f
        .update(false)
        .unwrap_err()
        .to_string()
        .contains("其他操作"));
    assert_eq!(fs::read_to_string(&f.target).unwrap(), program("0.2.0"));
}
