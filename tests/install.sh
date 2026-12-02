#!/usr/bin/env bash
set -euo pipefail

root=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
mkdir -p "$root/temp/tests"
fixture=$(mktemp -d -- "$root/temp/tests/installer.XXXXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
export TMPDIR="$fixture"
cd "$fixture"
source "$root/install.sh"
unset ANTI_SWITCH_PROFILE ZDOTDIR XDG_CONFIG_HOME BASH_ENV
zsh_path=$(command -v zsh || true)
fish_path=$(command -v fish || true)
export PATH="$fixture/mock:/usr/bin:/bin" SHELL=/bin/bash
mkdir -p mock bundle profiles

program() {
    printf '#!/bin/sh\n[ "$1" = --version ] || exit 2\nprintf "anti-switch %s\\n"\n' "$2" > "$1"
    chmod +x "$1"
}

check_path() {
    "$1" -c '. "$1"; . "$1"; [ "$PATH" = "$2:$3" ] && [ "$(command -v anti-switch)" = "$2/anti-switch" ]' \
        sh "$2" "$ANTI_SWITCH_INSTALL_DIR" "$PATH"
}

export ANTI_SWITCH_INSTALL_DIR="$fixture/space 'quote' "'\ $(touch unintended) [dir]'
export ANTI_SWITCH_PROFILE="$fixture/profiles/custom"
printf '# 用户原有配置' > "$ANTI_SWITCH_PROFILE"
cp -- "$root/install.sh" bundle/
program bundle/anti-switch 0.1.10
printf 'v0.1.10\n' > bundle/VERSION

export CURL_LOG="$fixture/curl.log" MOCK_TAG=v0.1.11 MOCK_ARCHIVE="$fixture/release.tar.gz"
touch "$CURL_LOG"
cat > mock/curl <<'MOCK'
#!/usr/bin/env bash
set -eu
repo=https://github.com/slayerwalt/anti-switch-tui
url=${!#}
printf '%s\n' "$url" >> "$CURL_LOG"
case "$url" in
    "$repo/releases/latest") printf '%s' "${MOCK_REDIRECT:-$repo/releases/tag/$MOCK_TAG}" ;;
    "$repo/releases/download/$MOCK_TAG/anti-switch-$MOCK_TAG-linux-x86_64.tar.gz")
        while [[ $1 != -o ]]; do shift; done
        cp -- "$MOCK_ARCHIVE" "$2" ;;
    *) exit 2 ;;
esac
MOCK
chmod +x mock/curl

# The downloaded archive installs fully offline, and a second run keeps the profile intact.
bash bundle/install.sh
bash bundle/install.sh
[[ ! -s $CURL_LOG && $(grep -c '# anti-switch$' "$ANTI_SWITCH_PROFILE") == 1 ]]
grep -Fxq '# 用户原有配置' "$ANTI_SWITCH_PROFILE"
check_path bash "$ANTI_SWITCH_PROFILE"
check_path sh "$ANTI_SWITCH_PROFILE"
[[ ! -e unintended && $("$ANTI_SWITCH_INSTALL_DIR/anti-switch" --version) == 'anti-switch 0.1.10' ]]

# Both an interactive Bash and the existing highest-priority login profile are configured.
unset ANTI_SWITCH_PROFILE
mkdir bash-config
touch bash-config/.bash_login bash-config/.bash_profile
configure_path "$ANTI_SWITCH_INSTALL_DIR" bash "$fixture/bash-config"
check_path bash bash-config/.bashrc
check_path bash bash-config/.bash_profile
[[ ! -s bash-config/.bash_login && ! -e bash-config/.profile ]]
configure_path "$ANTI_SWITCH_INSTALL_DIR" sh "$fixture/sh-config"
check_path sh sh-config/.profile

ZDOTDIR="$fixture/zsh-config" configure_path "$ANTI_SWITCH_INSTALL_DIR" zsh "$fixture"
XDG_CONFIG_HOME="$fixture/fish-config" configure_path "$ANTI_SWITCH_INSTALL_DIR" fish "$fixture"
fish_profile="$fixture/fish-config/fish/conf.d/anti-switch-path.fish"
[[ -s zsh-config/.zshrc && -s $fish_profile ]]
if [[ -n $zsh_path ]]; then
    ZDOTDIR="$fixture/zsh-config" "$zsh_path" -f -c '. "$1"; . "$1"; [[ $PATH == "$2:$3" && $(command -v anti-switch) == "$2/anti-switch" ]]' \
        sh "$fixture/zsh-config/.zshrc" "$ANTI_SWITCH_INSTALL_DIR" "$PATH"
fi
if [[ -n $fish_path ]]; then
    mkdir -m 700 "$fixture/fish-runtime"
    XDG_RUNTIME_DIR="$fixture/fish-runtime" XDG_CONFIG_HOME="$fixture/fish-config" XDG_DATA_HOME="$fixture/fish-data" XDG_CACHE_HOME="$fixture/fish-cache" \
        "$fish_path" --no-config -c 'source $argv[1]; source $argv[1]; test (string join : -- $PATH) = "$argv[2]:$argv[3]"; and test (command -s anti-switch) = "$argv[2]/anti-switch"' \
        "$fish_profile" "$ANTI_SWITCH_INSTALL_DIR" "$PATH"
fi
[[ ! -e unintended ]]
ANTI_SWITCH_PROFILE="$fixture/already-on-path" PATH="$ANTI_SWITCH_INSTALL_DIR:$PATH" \
    configure_path "$ANTI_SWITCH_INSTALL_DIR" bash "$fixture"
[[ ! -e already-on-path ]]

# Feed the standalone installer through standard input, like curl | bash.
export ANTI_SWITCH_PROFILE="$fixture/profiles/custom"
package=anti-switch-$MOCK_TAG-linux-x86_64
mkdir "$package"
program "$package/anti-switch" 0.1.11
tar -czf "$MOCK_ARCHIVE" "$package/anti-switch"
bash < "$root/install.sh"
bash < "$root/install.sh"
[[ $("$ANTI_SWITCH_INSTALL_DIR/anti-switch" --version) == 'anti-switch 0.1.11' ]]
[[ $(grep -c '/releases/latest$' "$CURL_LOG") == 2 && $(grep -c '/releases/download/' "$CURL_LOG") == 1 ]]
bash bundle/install.sh
[[ $("$ANTI_SWITCH_INSTALL_DIR/anti-switch" --version) == 'anti-switch 0.1.11' ]]

ANTI_SWITCH_INSTALL_DIR="$fixture/fresh-bin" ANTI_SWITCH_PROFILE="$fixture/fresh-profile" bash < "$root/install.sh"
[[ $("$fixture/fresh-bin/anti-switch" --version) == 'anti-switch 0.1.11' && -s $fixture/fresh-profile ]]

reject_install() {
    if bash < "$root/install.sh" > "$fixture/error.log" 2>&1; then
        printf '预期安装失败。\n' >&2
        exit 1
    fi
    [[ $("$ANTI_SWITCH_INSTALL_DIR/anti-switch" --version) == 'anti-switch 0.1.11' ]]
    [[ -z $(find "$ANTI_SWITCH_INSTALL_DIR" -name '.anti-switch-*' -print -quit) ]]
}
MOCK_REDIRECT=https://example.test/releases/tag/v1.0.0 reject_install
MOCK_TAG=v0.2.0-rc.1 reject_install
MOCK_TAG=v0.1.12
reject_install
package=anti-switch-$MOCK_TAG-linux-x86_64
mkdir "$package"
program "$package/anti-switch" 0.1.99
tar -czf "$MOCK_ARCHIVE" "$package/anti-switch"
reject_install
printf '安装器验收通过。\n'
