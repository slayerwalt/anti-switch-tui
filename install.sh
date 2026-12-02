#!/usr/bin/env bash
set -euo pipefail

repository='https://github.com/slayerwalt/anti-switch-tui'

fail() {
    printf '安装失败：%s\n' "$1" >&2
    exit 1
}

valid_tag() {
    [[ $1 =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]
}

latest_tag() {
    local url
    url=$(curl -fsSLI --retry 2 --max-time 30 --proto '=https' --proto-redir '=https' \
        -o /dev/null -w '%{url_effective}' "$repository/releases/latest") ||
        fail '无法从 GitHub 查询最新稳定版。'
    [[ $url == "$repository/releases/tag/"* ]] || fail 'GitHub 尚未发布可用的正式 Release。'
    printf '%s' "${url#"$repository/releases/tag/"}"
}

# Produce one literal shell word, even for paths containing quotes or dollar signs.
shell_literal() {
    local value=$1
    if [[ $2 == fish ]]; then value=${value//\\/\\\\}; fi
    printf "'%s'" "${value//\'/\'\\\'\'}"
}

append_path_once() (
    local profile=$1 line=$2
    mkdir -p -- "$(dirname -- "$profile")" || fail '无法创建 shell 配置目录。'
    exec 9>>"$profile" || fail "无法写入 shell 配置文件 $profile。"
    flock -x 9 || fail '无法锁定 shell 配置文件。'
    if ! grep -Fxq -- "$line" "$profile"; then
        printf '\n%s\n' "$line" >&9 || fail '无法保存 PATH 配置。'
        printf '已配置 %s\n' "$profile"
    fi
)

configure_path() {
    local dir=$1 shell_name=$2 profile_root=$3 literal line login name profile
    local -a profiles
    case ":${PATH:-}:" in *:"$dir":*) return 0 ;; esac
    literal=$(shell_literal "$dir" "$shell_name")
    if [[ $shell_name == fish ]]; then
        line="if not contains -- $literal \$PATH; set -gx PATH $literal \$PATH; end # anti-switch"
    else
        line="case \":\$PATH:\" in *:$literal:*) ;; *) export PATH=$literal:\"\$PATH\" ;; esac # anti-switch"
    fi
    if [[ -n ${ANTI_SWITCH_PROFILE:-} ]]; then
        profiles=("$ANTI_SWITCH_PROFILE")
    else
        case "$shell_name" in
            bash)
                login="$profile_root/.profile"
                for name in .bash_profile .bash_login; do
                    if [[ -f "$profile_root/$name" ]]; then login="$profile_root/$name"; break; fi
                done
                profiles=("$profile_root/.bashrc" "$login") ;;
            zsh) profiles=("${ZDOTDIR:-$profile_root}/.zshrc") ;;
            fish) profiles=("${XDG_CONFIG_HOME:-$profile_root/.config}/fish/conf.d/anti-switch-path.fish") ;;
            *) profiles=("$profile_root/.profile") ;;
        esac
    fi
    for profile in "${profiles[@]}"; do append_path_once "$profile" "$line"; done
    printf '新开终端即可使用 anti-switch。当前终端也可执行下列命令。\n'
    if [[ $shell_name == fish ]]; then printf 'set -gx PATH %s $PATH\n' "$literal"
    else printf 'export PATH=%s:"$PATH"\n' "$literal"; fi
}

binary_version() {
    timeout -k 1 5 "$1" --version 2>/dev/null | head -c 256
}

main() (
    local dir="${ANTI_SWITCH_INSTALL_DIR:-$HOME/.local/bin}" script="${BASH_SOURCE[0]:-}"
    local bundled='' tag='' installed='' package source_dir shell_path stage
    [[ $(uname -s) == Linux && $(uname -m) == x86_64 ]] ||
        fail '当前发行包适用于 x86_64 Linux 和 WSL。'
    [[ $dir != *:* && $dir != *[[:cntrl:]]* ]] || fail '安装路径不能含冒号或控制字符。'
    if [[ $dir != /* ]]; then dir="$PWD/$dir"; fi
    if [[ -n $script && -f $script ]]; then
        source_dir=$(cd -- "$(dirname -- "$script")" && pwd -P)
        if [[ -f "$source_dir/VERSION" ]]; then
            tag=$(<"$source_dir/VERSION")
            bundled="$source_dir/anti-switch"
            [[ -f $bundled ]] || fail '发行包中缺少 anti-switch。'
        fi
    fi
    if [[ -z $bundled ]]; then tag=$(latest_tag); fi
    valid_tag "$tag" || fail '发行标签应为 v主版本.次版本.修订号。'
    mkdir -p -- "$dir" || fail '无法创建安装目录。'
    dir=$(cd -- "$dir" && pwd -P)
    [[ $dir != *:* && $dir != *[[:cntrl:]]* ]] || fail '安装路径不能含冒号或控制字符。'
    exec 8<"$dir" || fail '无法打开安装目录。'
    flock -x 8 || fail '无法锁定安装目录。'
    if [[ -x "$dir/anti-switch" ]]; then
        installed=$(binary_version "$dir/anti-switch") || installed=''
    fi
    if [[ $installed == 'anti-switch '* ]] && valid_tag "v${installed#anti-switch }" &&
       [[ $(printf '%s\n%s\n' "v${installed#anti-switch }" "$tag" | LC_ALL=C sort -V | tail -n 1) == "v${installed#anti-switch }" ]]; then
        printf '已安装 %s。\n' "$installed"
    else
        stage=$(mktemp -d -- "$dir/.anti-switch-install.XXXXXXXX") || fail '无法创建安装临时目录。'
        trap 'rm -rf -- "$stage"' EXIT
        trap 'exit 130' INT
        trap 'exit 143' TERM
        if [[ -n $bundled ]]; then
            cp -- "$bundled" "$stage/anti-switch" || fail '无法暂存发行包中的程序。'
        else
            package="anti-switch-${tag}-linux-x86_64"
            printf '正在下载 anti-switch %s…\n' "$tag"
            curl -fsSL --retry 2 --max-time 120 --max-filesize 67108864 --proto '=https' --proto-redir '=https' \
                -o "$stage/package.tar.gz" "$repository/releases/download/$tag/$package.tar.gz" ||
                fail '下载失败，请检查网络以及该 Release 的 Linux x86_64 附件。'
            TAR_OPTIONS= tar -xzOf "$stage/package.tar.gz" -- "$package/anti-switch" > "$stage/anti-switch" ||
                fail '无法从发行包中解出 anti-switch。'
        fi
        chmod 755 "$stage/anti-switch"
        installed=$(binary_version "$stage/anti-switch") || fail '新版程序无法在当前系统运行。'
        [[ $installed == "anti-switch ${tag#v}" ]] || fail '程序版本与发行标签不匹配。'
        mv -fT -- "$stage/anti-switch" "$dir/anti-switch" || fail '无法写入安装目录。'
        printf '已安装 %s 到 %s。\n' "$installed" "$dir/anti-switch"
    fi
    shell_path="${SHELL:-bash}"
    configure_path "$dir" "${shell_path##*/}" "$HOME"
)

if [[ -z ${BASH_SOURCE[0]:-} || ${BASH_SOURCE[0]} == "$0" ]]; then main "$@"; fi
