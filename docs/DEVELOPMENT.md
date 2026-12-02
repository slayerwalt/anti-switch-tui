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

已有标签需要补发时，可在 Actions 的“发布 Linux x86_64 版本”工作流中选择“Run workflow”并填写标签。也可以在 `main` 推送一条标题为 `release: v0.1.5` 的提交，替换为要补发的版本号。两种入口均检出指定标签的源码，并与该标签的其他发布任务互斥。

打包脚本将仓库根目录的 `README.md` 原样收入压缩包。发布前确认其中只有最终用户需要的说明。[打包脚本](../scripts/package_release.py)

OAuth 客户端参数由最终用户在运行时设置，发布构建和测试均无需真实客户端凭据。测试使用合成参数和模拟传输。

## 周额度估算参考

工具从 `--gemini-dir` 下的 `antigravity/conversations/` 和 `antigravity-cli/conversations/` 只读提取请求时间、模型和 Token 计数，并依据本机原生凭据文件的账号及修改时间判断用量归属。估算金额时使用模型对应的 API 参考费率。[参考实现和费率](https://github.com/WhiteBr1ck/agy-powertools/blob/3a647a0f1c1cd5b745c508c42ed7f9753d711b8c/lib/pricing.mjs#L7-L15)
