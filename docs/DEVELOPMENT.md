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

工具从 `--gemini-dir` 下的 `antigravity/conversations/` 和 `antigravity-cli/conversations/` 只读提取请求时间、模型和 Token 计数，并依据本机原生凭据文件的账号及修改时间判断用量归属。估算金额时使用模型对应的 API 参考费率。[参考实现和费率](https://github.com/WhiteBr1ck/agy-powertools/blob/3a647a0f1c1cd5b745c508c42ed7f9753d711b8c/lib/pricing.mjs#L7-L15)

`src/weekly.rs` 参考 [agy-powertools 的额度校准算法](https://github.com/WhiteBr1ck/agy-powertools/blob/main/lib/quota.mjs)，按账号和周额度桶分别采样。对能归属到该账号的连续区间，使用以下公式：

```text
整周 Token ≈ 区间内输入、缓存读取和输出 Token 总和 ÷ 周剩余比例的净降幅
整周参考金额 ≈ 区间内按模型费率折算的金额 ÷ 同一净降幅
剩余估值 ≈ 整周估值 × 当前周剩余比例
```

例如 3 次请求共 315 万 Token、参考费用 7.80 美元，周剩余比例从 97% 降至 91%，则整周约 5250 万 Token / 130 美元，剩余约 4777.5 万 Token / 118.30 美元。优先采用查询后的增量区间；只有本机用量来源覆盖整个本周区间时，才回退到从周起点累计的用量。无法解释的下跌会切断区间，后续请求不能补入之前的空缺。

至少 3 次请求、净降幅 1 个百分点才能给出估值。新增的 `weekly_estimate.confidence` 遵循参考实现的阈值：费率不完整时为 `unknown`，费率完整且有效样本达到 8 次请求和 5 个百分点时为 `medium`，其余可估算样本为 `low`。该值根据实际用于估算的区间计算，不使用被舍弃的历史请求，也不表示统计置信区间。旧快照缺少字段时按 `unknown` 读取，下次查询重新计算。CLI `check` 的文本、JSON 和 TUI `w` 共用同一快照。

每个桶保留最近 16 个区间，重扫同一时间范围以补收延迟保存的请求。`WeeklyTracker.prefix_start_ms` 记录初始周起点，使首次查询之前的迟到请求也可补收；读取范围截止于首次查询，后续请求不会被误算进初始用量。旧基线折入累计值时停止重扫该前缀，历史仍保持有界。跨周、提前重置或无法归属账号的用量不能被补入另一周期；旧历史缺少此字段时继续使用原校准值。

验证使用项目 `temp/` 下的合成会话数据库和模拟账号服务。相关用例位于 `src/weekly/tests.rs`、`src/service.rs` 和 `src/tui/tests.rs`，`tests/pty_smoke.py` 验证实际终端中的展示与离线缓存读取。
