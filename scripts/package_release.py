"""构建带安装器的 Linux x86_64 GitHub Release 附件。"""

import json
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-unknown-linux-musl"


def write_notices(destination):
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version=1", "--filter-platform", TARGET],
        cwd=ROOT,
    ))
    with destination.open("w", encoding="utf-8") as out:
        out.write("参考项目的许可见 LICENSES/，Rust 标准库的声明见 rust/。\n")
        for package in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
            if not package["source"]:
                continue
            crate = Path(package["manifest_path"]).parent
            out.write(f"\n=== {package['name']} {package['version']} ===\n")
            out.write(f"{package['license'] or ''}\n{package['repository'] or ''}\n")
            files = set()
            for path in crate.iterdir():
                if path.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE")):
                    if path.is_dir():
                        files.update(p for p in path.rglob("*") if p.is_file())
                    else:
                        files.add(path)
            if package["license_file"]:
                files.add(crate / package["license_file"])
            for path in sorted(files):
                out.write(f"\n{path.relative_to(crate)}\n")
                out.write(path.read_text(encoding="utf-8", errors="replace") + "\n")


def main(tag, binary):
    if not re.fullmatch(r"v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", tag):
        sys.exit("发行标签应为 v主版本.次版本.修订号。")
    version = subprocess.check_output([binary, "--version"], text=True, timeout=5).strip()
    if version != f"anti-switch {tag[1:]}":
        sys.exit(f"发行标签 {tag} 与程序版本 {version} 不匹配。")
    name = f"anti-switch-{tag}-linux-x86_64"
    releases = ROOT / "temp/releases"
    releases.mkdir(parents=True, exist_ok=True)
    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True, cwd=ROOT).strip()
    rust_docs = Path(sysroot) / "share/doc/rust"
    with tempfile.TemporaryDirectory(dir=releases) as tmp:
        stage = Path(tmp)
        (stage / "VERSION").write_text(tag + "\n", encoding="ascii")
        shutil.copy2(ROOT / "install.sh", stage / "install.sh")
        write_notices(stage / "THIRD-PARTY-NOTICES.txt")
        archive_path = stage / f"{name}.tar.gz"
        with tarfile.open(archive_path, "w:gz") as archive:
            archive.add(binary, f"{name}/anti-switch")
            for item in ("README.md", "LICENSE", "LICENSES"):
                archive.add(ROOT / item, f"{name}/{item}")
            for item in ("install.sh", "VERSION", "THIRD-PARTY-NOTICES.txt"):
                archive.add(stage / item, f"{name}/{item}")
            for item in ("COPYRIGHT-library.html", "licenses"):
                archive.add(rust_docs / item, f"{name}/rust/{item}")
        result = archive_path.replace(releases / archive_path.name)
        (stage / "install.sh").replace(releases / "install.sh")
        print(result)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("用法：python3 scripts/package_release.py <v版本> <程序路径>")
    main(sys.argv[1], Path(sys.argv[2]).resolve())
