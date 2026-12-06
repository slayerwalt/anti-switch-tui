# anti-switch-tui

在 Linux 终端里管理多个 Antigravity 账号：保存登录、一键切换、查看剩余额度。同时支持 Antigravity CLI（`agy`）和桌面客户端。

> **使用前请了解账号风险。** 这是非官方工具，与 Google 无关。导入 RT、续期登录、查询额度和模型测活会在官方程序之外使用 Antigravity 的登录凭据，[Antigravity 服务条款](https://antigravity.google/terms)禁止这种用法，账号的 Antigravity 使用权限可能因此被停用。请自行判断是否使用，尽量避免用于重要账号。

## 安装

支持 x86_64 的 Linux 和 WSL。

```bash
curl -fsSL https://github.com/slayerwalt/anti-switch-tui/releases/latest/download/install.sh | bash
```

安装完成后重新打开终端，输入 `anti-switch` 即可启动。想在当前终端立即使用，执行脚本最后打印的命令。

程序默认安装到 `~/.local/bin`。如果该目录不在 `PATH` 中，脚本会自动写入 Bash、Zsh 或 Fish 的启动配置。可以用 `ANTI_SWITCH_INSTALL_DIR` 指定其他安装目录，用 `ANTI_SWITCH_PROFILE` 指定要写入的 shell 配置文件。

**离线安装：** 从 [Releases](https://github.com/slayerwalt/anti-switch-tui/releases/latest) 下载 Linux x86_64 压缩包，解压后在包目录里运行 `bash ./install.sh`。

安装脚本依赖 Bash、tar、gzip、flock 和 GNU coreutils，在线安装还需要 curl。

## 快速上手

1. 运行 `anti-switch` 打开界面。
2. 用 `[` 或 `]` 选择要操作的目标：CLI、桌面客户端或两者，默认是 CLI。
3. 添加账号：按 `a` 保存本机已登录的账号，或按 `i` 粘贴刷新令牌（Refresh Token，简称 RT）导入。
4. 退出正在运行的 CLI 和桌面客户端，选中账号后按 `s` 切换，看到切换成功后再打开客户端。

账号列表中的常用按键如下，完整列表按 `?` 查看。

| 按键 | 作用 |
| --- | --- |
| `↑` `↓` | 选择账号 |
| `[` `]` | 选择目标：CLI、桌面客户端或两者 |
| `s` | 切换到选中的账号 |
| `a` | 保存本机当前登录的账号 |
| `i` | 用 RT 导入账号 |
| `u` | 刷新选中账号的额度 |
| `w` | 查看周额度估算 |
| `Enter` | 查看可用模型 |
| `e` / `d` | 修改别名 / 删除账号 |
| `r` | 重新读取本机登录状态 |
| `/` | 按别名或邮箱筛选 |
| `q` | 退出 |

## 添加账号

### 保存本机已有的登录

先用 `[` 或 `]` 选择目标，再按 `a`，直接回车即可保存，全程无需联网。新账号默认用邮箱命名，也可以先输入别名再回车。

### 用 RT 导入

按 `i`，粘贴 RT 后回车。程序会联网验证并取得邮箱，然后把账号加入列表。可以一次粘贴多个 RT，用空格或换行分隔。重复导入同一账号会更新原有记录，并保留别名。

如果需要通过代理访问 Google，按 `Tab` 切到左侧菜单，进入“设置”后按 `p` 填写代理地址。

## 切换账号

邮箱旁的 `[CLI]` 和 `[客户端]` 标签表示对应端当前正在使用该账号，两端共用时会同时显示。CLI 和桌面客户端可能共用同一份登录，因此只切换其中一端时，另一端也可能跟着改变。

每次切换前都会自动备份原来的登录。需要还原时，在左侧菜单进入“备份”，选中一项后按 `Enter`。

## 查看额度

选中账号后按 `u` 刷新。**Gemini** 和 **Claude & GPT** 各有 5 小时和周两项剩余额度，共四条进度条，其中 Claude 与 GPT 共用同一份额度。没有读数时显示“未知”。

### 周额度估算

按 `w` 可以查看整周和剩余的 Token 数量、折算的参考美元金额、样本量及估算可信度。命令行运行 `anti-switch check <账号>` 也会显示这些结果，`--json` 可输出结构化数据。

剩余比例来自 Antigravity，Token 数量则由工具根据本机用量推算，需要先积累数据：刷新一次额度，在本机正常使用该账号，再刷新一次。同一份周额度至少有 3 次请求、剩余比例下降至少 1 个百分点后，才会给出估算。数据不足时，页面会说明原因。

达到估算门槛后，可信度通常为“低”；有效样本达到 8 次请求、净降幅达到 5 个百分点且费率完整时为“中”。缺少费率时只显示 Token，可信度为“未知”；旧缓存未记录可信度时也会显示“未知”，可刷新后再查看。会话记录延迟保存时，后续刷新会尝试补齐近期样本。

估算仅供参考。同时在其他设备上使用同一账号会降低准确性。美元金额按标准 API 参考费率折算，不代表订阅可兑换的余额。查看缓存不发送模型请求。

## 命令行用法

所有主要功能都可以在脚本中调用。

```bash
anti-switch list                          # 列出已保存的账号
anti-switch current                       # 查看当前登录的账号
anti-switch save 工作                     # 保存当前登录，别名可省略
anti-switch import --stdin < tokens.txt   # 从文件导入 RT
anti-switch switch 工作                   # 切换账号
anti-switch switch 工作 --dry-run         # 只预览，不做改动
anti-switch check 工作                    # 刷新并查看额度
anti-switch check --all                   # 刷新所有账号的额度
anti-switch backup list                   # 列出切换备份
anti-switch doctor                        # 检查本机环境
```

命令默认操作 CLI。加上 `--target desktop` 操作桌面客户端，加上 `--target both` 同时操作两者，例如 `anti-switch --target desktop save`。

`list`、`current`、`switch`、`check` 和 `doctor` 支持用 `--json` 输出结构化结果。其他选项见 `anti-switch --help`。

## 更新

```bash
anti-switch update --check   # 查看是否有新版
anti-switch update           # 更新到最新版
```

更新只替换程序本身，账号、设置和备份都会保留。

## 常见问题

**提示钥匙环不可用**

如果桌面客户端的登录保存在本机文件或 `state.vscdb` 中，可以加上 `--keyring off` 跳过钥匙环，例如 `anti-switch --target desktop --keyring off save`。

**提示检测到正在运行的客户端**

切换前需要先退出 Antigravity CLI 和桌面客户端。程序不会自动结束它们。

**不确定问题出在哪里**

运行 `anti-switch doctor`，或在左侧菜单进入“诊断”，查看客户端路径、登录存储和钥匙环的检查结果。

## 许可

本项目以 [MIT-0](LICENSE) 许可发布。第三方许可见 [LICENSES](LICENSES) 目录。
