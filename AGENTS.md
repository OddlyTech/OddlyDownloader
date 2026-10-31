# OddlyDownloader（怪下载）AI 开发约定

本文件适用于整个仓库。接手前按顺序阅读：

1. 本文件。
2. [`docs/README.md`](docs/README.md)：文档索引，再从这里进入开发计划、需求说明、架构设计、决策记录。
3. `.local/本机环境.md`（如果存在；不进 git）：开发机的磁盘、构建目录、工具版本等本机信息。

## 项目身份

- 名称：产品名 OddlyDownloader，中文名「怪下载」。
- 代码标识：
  - 可执行文件：`oddlydownloader`、`od-cli`、`od-nmhost`
  - crate 前缀：`od-`
  - bundle ID：`com.oddlydownloader.app`
- 仓库：`oddlylabs/oddlydownloader`。计划中，还没有推送。
- 定位：三平台（Windows、macOS、Linux）桌面下载器。HTTP/FTP 下载能力对标 IDM，磁力/BT 基于 librqbit，界面现代、布局参考迅雷。
- 技术栈：Rust 2024、gpui-kit / gpui-component 0.8.1（底层是 gpui-pre 0.3.10）、tokio、librqbit 9.1、SQLite。
- 协议：MIT OR Apache-2.0。
  - 依赖只用宽松协议，由 `cargo deny` 把关。
  - GPL 项目只参考设计，不复制代码。
  - ffmpeg、yt-dlp 只作为用户自行安装的外部程序来调用。

## 当前阶段

- 文档已定稿（开发计划 v0.2），P0 还没有开始。
- 工作区里的 `crates/`，以及根目录的 `Cargo.toml`、`Cargo.lock`，是先行写的探索代码，用的还是旧前缀 `gx-`。它们不算正式成果，也不纳入版本控制。P0 开工时会迁移并改名，不要在它上面直接叠加正式功能。

## 约定

- **语言**：
  - 文档用中文。
  - 代码、注释、提交信息用英文。
  - 界面文案全部走 fluent（`zh-CN`、`en-US`、`zh-TW`、`ja-JP`），不要在代码里硬编码界面文字。
- **线程与边界**：
  - 后台线程不得直接修改 GPUI 实体，结果一律通过命令/事件通道回到界面。
  - 界面不直接调用下载引擎，也不直接读写数据库。
- **子进程**：兄弟项目怪贴贴曾在受限环境里遇到「禁止父进程持有写端的管道」（`ERROR_PIPE_BUSY 231`）。本项目的开发机实测 stdin 管道正常。如果遇到 231，改用文件或命令行参数传入数据。
- **日志与隐私**：
  - 日志里不得出现 Cookie、Authorization、密码。
  - URL 的查询部分（常含签名令牌）不得写进日志。
- **测试**：网络相关的测试一律使用本地服务器和夹具，可离线运行、结果可重复。公网基准测试只记在 `docs/调研/` 里，不进 CI。
- **合规**：不做 DRM 绕过；抓站默认遵守 robots.txt；BT 使用自有客户端标识，不伪装成其他客户端。
- **配置兼容**：新增的配置字段必须带 `#[serde(default)]`，并加一个「旧配置仍可加载」的测试。
- **可移植**：不要把本机专用的绝对路径写进代码、配置或文档。本机信息只放在 `.local/`。

## 构建

- 工具链见 `rust-toolchain.toml`。
- 构建目录可以在本地的 `.cargo/config.toml`（不进 git）里改到其他磁盘。开发机的具体设置见 `.local/本机环境.md`。
- **不要运行不带 `-p` 的 `cargo clean`**。开发机上可能会回落到与兄弟项目共用的构建缓存，不带 `-p` 会把它整个清空。

## 完成改动前的最低验证

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

交付时说明三件事：

- 改了什么；
- 跑过哪些验证；
- 哪些真实场景还没有覆盖（三平台、浏览器、真实网络）。

## 不要做的事

- **用户在用电脑时，不要打开演示窗口或浏览器**，它们会抢走键盘焦点。需要做界面、托盘、浏览器的实机冒烟时，先请用户给出一段不用电脑的时间。
- 未经用户明确同意，不要修改用户的浏览器配置、注册表或系统设置。测试浏览器集成时，优先使用临时 profile。
- Git：仓库在 2026-10-31 初始化，主分支 `main`，暂无远端。
  - 只在用户明确要求时才提交。
  - 未经同意，不要创建远端、不要推送。
- 不要把真实用户数据、下载的文件、Cookie 或凭据放进仓库。
