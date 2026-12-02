# anti-switch-tui

在 Linux 终端中保存和切换 Antigravity CLI（`agy`）与桌面客户端的账号，查看剩余额度。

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

运行 `anti-switch` 打开账号列表。

1. 按 `[` 或 `]` 选择 CLI、桌面客户端或两者，默认为 CLI。
2. 按 `i` 粘贴刷新令牌（Refresh Token），按 `Enter` 导入。也可以按 `a` 给客户端当前已登录的账号起个别名并保存。
3. 退出正在运行的 Antigravity 客户端，在账号列表用上下键选中账号，按 `s` 切换。看到成功提示后再打开客户端。

邮箱旁的 `[CLI]` 和 `[客户端]` 标签表示对应端当前使用该账号。两端共用一个账号时会同时显示两个标签。按 `r` 可重新读取登录状态。

在账号列表按 `u` 刷新额度，按 `?` 查看快捷键。命令行用法见 `anti-switch --help`。

### 查看额度

选中账号，按 `u` 刷新。**Gemini** 和 **Claude & GPT** 各显示 5 小时和周剩余额度，共四条进度条。Claude 与 GPT 共用同一额度池。缺少读数时显示“未知”。按 `Enter` 可查看具体模型清单。

按 `w` 还可查看整周及剩余 Token 和参考美元金额。命令行运行 `anti-switch check <账号>` 可刷新并查看相同数据，`--json` 提供结构化结果。离线时可按 `w` 或运行 `anti-switch list --json` 查看缓存。

剩余比例取自 Antigravity。首次刷新后，在本机正常使用该账号，再次刷新即可积累样本。同一周额度池至少有 3 次可归属到该账号的请求、剩余比例净降至少 1 个百分点时，工具用这段时间的 Token 用量除以降幅估算整周额度，再乘以当前剩余比例估算余额。

模型金额按标准 API 参考费率折算。费率缺失时仍可估算 Token。账号归属不明或样本不足时，周额度页会给出等待原因。在另一台设备同时使用同一账号，会影响本机估算的准确性。
