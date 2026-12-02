# anti-switch-tui

在 Linux 终端中保存和切换 Antigravity CLI（`agy`）与桌面客户端的账号，查看剩余额度。

## 安装

准备好 Rust 1.91.1 和 C 编译工具链后，在项目根目录运行以下命令。

```bash
cargo install --path . --locked --root ~/.local --target-dir temp/target
```

## 使用

运行 `~/.local/bin/anti-switch` 打开账号列表。如果项目里已有编译好的 `bin/anti-switch`，也可以直接运行 `./bin/anti-switch`。

1. 按 `[` 或 `]` 选择 CLI、桌面客户端或两者，默认为 CLI。
2. 按 `i` 粘贴刷新令牌（Refresh Token），按 `Enter` 导入。也可以按 `a` 给客户端当前已登录的账号起个别名并保存。
3. 退出正在运行的 Antigravity 客户端，在账号列表用上下键选中账号，按 `s` 切换。看到成功提示后再打开客户端。

邮箱旁的 `[CLI]` 和 `[客户端]` 标签表示对应端当前使用该账号。两端共用一个账号时会同时显示两个标签。按 `r` 可重新读取登录状态。

在账号列表按 `u` 刷新额度，按 `?` 查看快捷键。命令行用法见 `~/.local/bin/anti-switch --help`。

### 查看额度

选中账号，按 `u` 刷新。**Gemini** 和 **Claude & GPT** 各显示 5 小时和周剩余额度，共四条进度条。Claude 与 GPT 共用同一额度池。缺少读数时显示“未知”。按 `Enter` 可查看具体模型清单。

按 `w` 还可查看整周及剩余 Token 和参考美元金额。命令行运行 `anti-switch check <账号>` 可刷新并查看相同数据，`--json` 提供结构化结果。离线时可按 `w` 或运行 `anti-switch list --json` 查看缓存。

剩余比例取自 Antigravity。首次刷新后，正常使用该账号，再次刷新即可积累样本。工具从 `--gemini-dir` 下的 `antigravity/conversations/` 和 `antigravity-cli/conversations/` 只读提取请求时间、模型和 Token 计数，并核对本机原生凭据文件的账号及修改时间。同一周额度池至少有 3 次可归属请求、额度净降至少 1 个百分点时，以用量除以降幅估算满额，再乘以当前剩余比例估算余额。

模型金额按内置标准 API 参考费率折算。费率缺失时仍可估算 Token。仅有接口百分比、账号归属不明或样本不足时，周额度页会给出等待原因。在另一台设备同时使用同一账号，会影响本机估算的准确性。[参考实现和费率](https://github.com/WhiteBr1ck/agy-powertools/blob/3a647a0f1c1cd5b745c508c42ed7f9753d711b8c/lib/pricing.mjs#L7-L15)
