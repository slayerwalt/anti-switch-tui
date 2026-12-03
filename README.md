# anti-switch-tui

在 Linux 终端中保存和切换 Antigravity CLI（`agy`）与桌面客户端的账号，查看剩余额度。

> **使用前请了解账号风险。** 这是非官方工具，与 Google 无关。导入 RT、续期登录、查询额度和模型测活会在官方程序之外使用 Antigravity 的登录凭据，[Antigravity 服务条款](https://antigravity.google/terms)禁止这种用法，账号的 Antigravity 使用权限可能因此被停用。请自行判断是否使用，尽量避免用于重要账号。

## 安装

Linux x86_64 和 x86_64 WSL 可以直接安装最新稳定版。安装器使用 Bash、tar、gzip、flock 和 GNU coreutils，在线安装还需要 curl。

```bash
curl -fsSL https://github.com/slayerwalt/anti-switch-tui/releases/latest/download/install.sh | bash
```

也可以从 Release 下载 `anti-switch-v版本-linux-x86_64.tar.gz`，解压后进入包目录运行 `bash ./install.sh`。包内安装器可离线使用。[下载最新稳定版](https://github.com/slayerwalt/anti-switch-tui/releases/latest)

安装器默认将程序放到 `~/.local/bin`。如果安装目录尚未出现在 `PATH` 中，脚本会为当前用户的 Bash、Zsh 或 Fish 写入启动配置。重新打开终端即可输入 `anti-switch`，也可执行脚本最后打印的命令，让当前终端立即生效。直接下载文件后，需要运行一次安装脚本才能完成这一步。

自定义安装位置可设置 `ANTI_SWITCH_INSTALL_DIR`，自定义 shell 配置文件可设置 `ANTI_SWITCH_PROFILE`。

## 更新

```bash
anti-switch update --check   # 查看是否有新版
anti-switch update           # 有新版时下载并替换当前程序
```

从 **v0.1.5** 开始支持这两个命令。使用 v0.1.4 或更早版本时，先运行上面的安装脚本升级一次。更新器按版本号比较 GitHub 最新稳定版，只有发现更高版本才下载完整压缩包。校验新版能运行且版本号与标签一致后，才替换当前的可执行文件。账号、设置和备份均保存在原处。

## 使用

### 用已有 RT 导入账号

打开 `anti-switch`，按 `i`，粘贴已有的刷新令牌（Refresh Token，简称 RT），再按 `Enter`。发行包已配置匹配的 OAuth 客户端时，新机器上也只需输入 RT。程序会在后台向 Google 换取访问令牌、验证邮箱，然后把账号保存到列表。

命令行可以用 `anti-switch import --stdin` 从管道或重定向传入 RT。运行 `anti-switch doctor` 可以先查看“RT 导入配置”列出的客户端类型。

**v0.1.7 公开安装包缺少预置的 OAuth 客户端，请运行 `anti-switch update` 升级到 v0.1.8 或更高版本。** 使用 v0.1.7 时，单凭 RT 无法导入账号。已有账号在需要续期时也会停在 OAuth 步骤，额度显示“未知”。这条配置错误本身无法判断 RT 是否有效。

### 保存本机已有的登录

在账号列表按 `[` 或 `]` 选择 CLI、桌面客户端或两者，默认为 CLI。按 `a`，直接按 `Enter` 保存。新账号默认用邮箱命名，缺少邮箱时用“本机账号”，重名时自动加序号。也可以输入自选别名后再回车。

命令行中用 `anti-switch --target desktop current` 查看桌面客户端当前的登录，用 `anti-switch --target desktop save` 保存。读取和保存本机登录均可离线进行。省略别名会沿用同一账号已有的别名。v0.1.5 及更早版本需要填写别名，例如 `anti-switch --target desktop save 工作`。

如果终端提示钥匙环不可用，而桌面客户端的登录保存在本机文件或 `state.vscdb`，可在上述 `current` 或 `save` 命令中加上 `--keyring off`，单独读取文件和数据库。

### 切换到已导入或保存的账号

退出正在运行的目标客户端，在 `anti-switch` 里按 `[` 或 `]` 选择 CLI、桌面客户端或两者，用上下键选中账号后按 `s`。看到切换成功后再打开客户端。

邮箱旁的 `[CLI]` 和 `[客户端]` 标签表示对应端当前使用该账号。两端共用一个账号时会同时显示两个标签。按 `r` 可重新读取登录状态。

在账号列表按 `u` 刷新额度，按 `?` 查看快捷键。命令行用法见 `anti-switch --help`。

### 查看额度

选中账号，按 `u` 刷新。**Gemini** 和 **Claude & GPT** 各显示 5 小时和周剩余额度，共四条进度条。Claude 与 GPT 共用同一额度池。缺少读数时显示“未知”。按 `Enter` 可查看具体模型清单。

按 `w` 还可查看整周及剩余 Token 和参考美元金额。命令行运行 `anti-switch check <账号>` 可刷新并查看相同数据，`--json` 提供结构化结果。离线时可按 `w` 或运行 `anti-switch list --json` 查看缓存。

剩余比例取自 Antigravity。首次刷新后，在本机正常使用该账号，再次刷新即可积累样本。同一周额度池至少有 3 次可归属到该账号的请求、剩余比例净降至少 1 个百分点时，工具用这段时间的 Token 用量除以降幅估算整周额度，再乘以当前剩余比例估算余额。

模型金额按标准 API 参考费率折算。费率缺失时仍可估算 Token。账号归属不明或样本不足时，周额度页会给出等待原因。在另一台设备同时使用同一账号，会影响本机估算的准确性。

### RT 导入或续期时提示需要 OAuth 参数

如果提示“当前安装缺少 RT 导入与续期所需的 OAuth 客户端配置”，请向发行者确认适用于该 RT 的安装包。若 Google 拒绝 RT，请核对令牌是否仍有效，以及安装包是否支持其授权来源。

自己管理原授权应用的用户也可以在运行时覆盖对应的客户端配置。在 Bash 中逐行执行以下命令，在提示出现后填入该应用的值。

```bash
read -rp 'OAuth 客户端 ID：' ANTI_SWITCH_OAUTH_CLIENT_ID
read -rsp 'OAuth 客户端密钥：' ANTI_SWITCH_OAUTH_CLIENT_SECRET && echo
export ANTI_SWITCH_OAUTH_CLIENT_ID ANTI_SWITCH_OAUTH_CLIENT_SECRET
```

在同一个终端启动 `anti-switch`。如果 RT 最初是用 GCP / Vertex AI 专用客户端授权的，可使用 `ANTI_SWITCH_OAUTH_GCP_CLIENT_ID` 和 `ANTI_SWITCH_OAUTH_GCP_CLIENT_SECRET`。换用自己新建的 OAuth 客户端时，需要通过它重新授权取得对应的 RT。
