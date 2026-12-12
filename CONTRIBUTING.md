# 参与贡献

感谢参与。仓库里同时有 Rust 客户端（Windows）、Rust agent + Swift 采集助手（macOS）和一批构建脚本。

## 提交前先跑一遍

```bash
bash scripts/build.sh all     # clippy + 测试 + 客户端 + 静态单文件版
```

CI 会跑 `cargo fmt --check`、`cargo clippy -D warnings` 和 `cargo test`，本地先跑通能省一轮。

## 开发环境

| 组件 | 需要 |
|---|---|
| 客户端 | Windows 10/11、Rust stable（`~/.cargo/bin`） |
| Mac 端 | macOS 13+、Xcode 命令行工具、Rust stable、签名证书 |
| 脚本 | Git Bash（Windows）/ bash（macOS） |

Mac 端只能在 macOS 上构建；Windows 上可以用 `bash scripts/build.sh mac-remote <user@host>` 远程构建（需要免密 SSH）。

## 提交规范

- 提交信息写“改了什么 + 为什么”，一行说清动机，中英文均可。
- 一次提交只做一件事；纯格式化（`cargo fmt`）单独提交。
- 改了协议（`crates/proto`）要同时更新客户端与 Mac 端，并说明兼容策略。

## 代码风格

- `cargo fmt --all`；`cargo clippy --workspace --all-targets -- -D warnings` 必须零告警。
- 注释解释“为什么”，不要复述代码。
- 新行为带测试；修 bug 先补一个能复现的测试。

## 文档

- 影响使用方式的改动，同步更新 `README.md` 与 `docs/使用手册.md`。
- 涉及部署、权限、安全的改动，在 `SECURITY.md` 里补一句。

## 不要提交的内容

真实内网 IP、账号、密码、证书私钥、地址簿（`hosts.json`）、构建产物。
文档和测试请用示例数据（`192.168.1.10`、`macuser`）。

## 报告问题

- 缺陷与需求：GitHub Issues（用模板）。
- 安全问题：见 `SECURITY.md`，不要开公开 Issue。
