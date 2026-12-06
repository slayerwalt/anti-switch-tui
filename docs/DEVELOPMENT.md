# 开发与发布

## 从源码安装

准备好 Rust 1.91.1 和 C 编译工具链后，在仓库根目录运行以下命令。

```bash
cargo install --path . --locked --root ~/.local --target-dir temp/target
```

安装后运行 `~/.local/bin/anti-switch`。如果项目里已有编译好的 `bin/anti-switch`，也可以直接运行 `./bin/anti-switch`。

## 发布版本

更新 `Cargo.toml` 和 `Cargo.lock` 中的项目版本并提交，再为该提交创建并推送对应的版本标签。例如，发布 0.1.5 时运行以下命令。

```bash
git tag v0.1.5
git push origin v0.1.5
```

版本标签会触发 GitHub Actions。测试通过后，工作流构建 Linux x86_64 程序，核对标签与程序版本，并将压缩包和独立的 `install.sh` 上传到 GitHub Release。[发布工作流](../.github/workflows/release.yml)

需要提供本版中文发行说明时，将说明保存到项目 `temp/` 下的文件，再使用 `git tag -a vX.Y.Z -F temp/release-notes.md` 创建附注标签。工作流会将标签说明用作新 Release 的正文；轻量标签使用中文更新提示和提交记录链接。

已有标签需要补发时，可在 Actions 的“发布 Linux x86_64 版本”工作流中选择“Run workflow”并填写标签。也可以在 `main` 推送一条标题为 `release: v0.1.5` 的提交，替换为要补发的版本号。两种入口均检出指定标签的源码，并与该标签的其他发布任务互斥。

打包脚本将仓库根目录的 `README.md` 原样收入压缩包。发布前确认其中只有最终用户需要的说明。[打包脚本](../scripts/package_release.py)

### 为 RT 导入预置桌面 OAuth 客户端

要发行用户只需粘贴 RT 的安装包，维护者在编译时提供与该 RT 原授权匹配、且获准随应用分发的桌面客户端参数。预置值可以从发行程序中读取。保密的服务端凭据和用户 RT 不适用于这些变量。

| 发行包支持的客户端 | 构建环境中的 ID | 构建环境中的密钥 |
| --- | --- | --- |
| 通用 | `ANTI_SWITCH_BUNDLED_OAUTH_CLIENT_ID` | `ANTI_SWITCH_BUNDLED_OAUTH_CLIENT_SECRET` |
| GCP / Vertex AI | `ANTI_SWITCH_BUNDLED_OAUTH_GCP_CLIENT_ID` | `ANTI_SWITCH_BUNDLED_OAUTH_GCP_CLIENT_SECRET` |

按需配置其中一组或两组，每组 ID 与密钥成对提供。将选定的变量导出到执行 `cargo build` 的本地环境即可打包。例如，已安装 musl 工具链时，在仓库根目录运行以下命令即可生成本地安装包。

```bash
CARGO_TARGET_DIR=temp/target CC_x86_64_unknown_linux_musl=musl-gcc CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc cargo build --locked --release --target x86_64-unknown-linux-musl
python3 scripts/package_release.py v0.1.8 temp/target/x86_64-unknown-linux-musl/release/anti-switch
```

GitHub 发布工作流在编译步骤从同名 Actions secrets 读取这四项，便于在日志中遮罩参数。每个新版本都需要相应的构建配置。新终端里清除运行时 OAuth 覆盖后，发行程序的 `doctor` 会列出已配置的客户端类型。未预置的构建也支持完整的运行时配置。运行时设置按客户端类型成对覆盖，仅设置一半会报错。测试使用合成参数和模拟传输。

对于支持发行预置的版本（从 0.1.7 起），当前工作流会从压缩包安装程序，清除运行时 OAuth 覆盖，使用隔离路径和关闭的钥匙环执行 `doctor --json`。至少一类 RT 客户端配置就绪才进入 GitHub Release 发布步骤。此项检查验证配置已进入最终产物，具体 RT 是否匹配仍由 Google 在换取访问令牌时验证。

补齐 v0.1.7 公开包缺失的客户端配置后，应递增补丁版本再发布。补发工作流会保留正式版本已有的同名附件，已安装 v0.1.7 的用户也要通过更高版本号才能收到更新。

### 运行时覆盖 OAuth 客户端

自己管理原授权应用的用户可以在运行时覆盖对应的客户端配置。在 Bash 中逐行执行以下命令，在提示出现后填入该应用的值，再从同一个终端启动 `anti-switch`。

```bash
read -rp 'OAuth 客户端 ID：' ANTI_SWITCH_OAUTH_CLIENT_ID
read -rsp 'OAuth 客户端密钥：' ANTI_SWITCH_OAUTH_CLIENT_SECRET && echo
export ANTI_SWITCH_OAUTH_CLIENT_ID ANTI_SWITCH_OAUTH_CLIENT_SECRET
```

如果 RT 最初是用 GCP / Vertex AI 专用客户端授权的，改用 `ANTI_SWITCH_OAUTH_GCP_CLIENT_ID` 和 `ANTI_SWITCH_OAUTH_GCP_CLIENT_SECRET`。换用自己新建的 OAuth 客户端时，需要通过它重新授权取得对应的 RT。

## 周额度估算参考

工具从 `--gemini-dir` 下的 `antigravity/conversations/` 和 `antigravity-cli/conversations/` 只读 `steps` 表的步骤元数据。每次模型调用在字段 9（压缩调用在字段 28.2）记录模型编号、Token 计数和请求 ID，字段 8、7、1 记录时间。`gen_metadata` 的生成记录带有完整提示词，单条可超过 16 MiB，只在遇到未知模型编号时用来查模型名。单条无法解码的记录会被跳过。用量归属依据本机原生凭据文件的账号及修改时间，金额按模型的 API 参考费率折算。[参考实现和费率](https://github.com/WhiteBr1ck/agy-powertools/blob/3a647a0f1c1cd5b745c508c42ed7f9753d711b8c/lib/pricing.mjs#L7-L15)

```text
整周 ≈ 本机用量 ÷ 这些用量对应的剩余比例降幅
剩余 ≈ 整周 × 当前剩余比例
```

[agy-powertools](https://github.com/WhiteBr1ck/agy-powertools/blob/main/lib/quota.mjs) 在客户端内每分钟和每轮对话后采样，本工具只在刷新时采样，因此以周期起点为主要基线。周期从第一次请求开始，持续 7 天，重置时间减 7 天即周期起点。`src/weekly.rs` 为每个周额度桶保存本周期的刷新读数（时间和剩余比例），每次刷新都重新读取本机记录并计算：

1. 本机凭据在周期起点前已登录该账号时，以周期起点（剩余 100%）为第一个读数；否则从换登录后的第一个读数开始。上一周期在本周期起点之后才结束（提前重置），或本周期内出现 100% 的读数时，也不使用周期起点。
2. 相邻读数之间剩余比例下降超过 0.1 个百分点却没有本机请求，或含有无法对应额度桶的模型时，该区间视为其他设备的用量，整段排除。
3. 其余连续区间按净降幅累计。至少 3 次请求、净降幅 1 个百分点才给出估算，否则返回样本的请求数和降幅。

延迟保存的请求会在下次刷新时计入其计费时间所在的区间。每个桶最多保留 64 个读数。

例如本周 3 次请求共 3.15M Token、参考费用 $7.80。第一次刷新时剩余 97%，这 3% 没有本机请求，予以排除；第二次刷新时剩余 91%，则整周约 52.5M Token / $130，剩余约 47.8M Token / $118。

验证使用项目 `temp/` 下的合成会话数据库和模拟账号服务。相关用例位于 `src/weekly/tests.rs`、`src/weekly/usage.rs`、`src/service.rs` 和 `src/tui/tests.rs`，`tests/pty_smoke.py` 验证实际终端中的展示与离线缓存读取。
