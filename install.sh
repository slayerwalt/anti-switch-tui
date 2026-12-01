#!/usr/bin/env bash
set -euo pipefail

# 发布新版本时，把标签改为本次 Release 的标签。
repository='slayerwalt/anti-switch-tui'
tag='v0.1.4'

fail() {
    printf '安装失败：%s\n' "$1" >&2
    exit 1
}

main() {
    local install_dir="${ANTI_SWITCH_INSTALL_DIR:-$HOME/.local/bin}"
    local package="anti-switch-${tag}-linux-x86_64"
    local url="https://github.com/${repository}/releases/download/${tag}/${package}.tar.gz"
    local version

    [[ $(uname -s) == Linux && $(uname -m) == x86_64 ]] ||
        fail '这个发行包适用于 x86_64 Linux 或相同架构的 WSL。'
    mkdir -p -- "$install_dir" || fail '无法创建安装目录。'
    staging=$(mktemp -d -- "$install_dir/.anti-switch-install.XXXXXXXX") || fail '无法创建安装临时目录。'
    trap 'rm -rf -- "$staging"' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM

    printf '正在下载 anti-switch %s…\n' "$tag"
    curl -fsSL --retry 2 --proto '=https' --proto-redir '=https' -o "$staging/package.tar.gz" "$url" ||
        fail '下载失败，请检查网络以及该版本的 GitHub Release 附件。'
    tar -xzOf "$staging/package.tar.gz" -- "$package/anti-switch" > "$staging/anti-switch" ||
        fail '无法从发行包中解出 anti-switch。'
    chmod 755 "$staging/anti-switch"
    version=$("$staging/anti-switch" --version) ||
        fail '程序无法运行，请确认系统为 x86_64 Linux 且 glibc 为 2.28 或更高版本。'
    [[ $version == "anti-switch ${tag#v}" ]] || fail '程序版本与发行标签不匹配。'
    mv -fT -- "$staging/anti-switch" "$install_dir/anti-switch" || fail '无法写入安装目录。'
    printf '已安装 %s。启动命令为 %q\n' "$version" "$install_dir/anti-switch"
}

main "$@"
