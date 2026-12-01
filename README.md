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

在账号列表按 `u` 刷新额度，按 `?` 查看快捷键。命令行用法见 `~/.local/bin/anti-switch --help`。
