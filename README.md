# OddlyDownloader（怪下载）

[English](README.en.md) · [开发计划](docs/开发计划.md) · [文档索引](docs/README.md)

面向 Windows、macOS、Linux 的桌面下载器，使用 Rust、GPUI 和 librqbit。HTTP/FTP 下载能力对标 IDM，磁力与 BT 使用 librqbit，界面采用现代任务列表布局。

**目前正在开发 P2 真实任务界面，还不是可日常使用的完整桌面下载器。** P0 的实机与外部验收、P1 的性能及跨平台出口仍未完成。持久化 CLI 已接入 HTTP/FTP、SQLite 和当前用户本地通信；桌面正在接入同一服务，浏览器仍为独立探针。逐步结果见[开发日志](docs/开发日志.md)，完整功能与阶段出口见[开发计划](docs/开发计划.md)。

## 构建与验证

安装 [Rust](https://rustup.rs/) 后，在仓库目录运行。工具链版本由 `rust-toolchain.toml` 固定。

```sh
cargo run -p od-cli --locked -- info
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo deny --locked check advisories bans licenses sources
python scripts/check-headless-deps.py
node --test extension/tests/*.test.js
python scripts/verify-vendor.py
```

Linux 的 GPUI 构建依赖 X11、Wayland、xkbcommon、fontconfig 和 Vulkan 开发环境，CI 的安装命令见 [.github/workflows/ci.yml](.github/workflows/ci.yml)。Windows 需要 MSVC C++ 构建工具，macOS 需要 Xcode Command Line Tools。

`cargo run -p od-app --locked -- --locale zh-CN` 打开真实任务的桌面开发版；操作和待办见 [桌面使用说明](docs/桌面使用.md)。AI 操作开发机时，必须先由维护者安排不用电脑的时间，详见 [AGENTS.md](AGENTS.md)。CLI 与自动化测试无需打开窗口。独立合成探针使用 `--probe`，清单见 [P0 桌面验证](docs/P0桌面验证.md)。

追加 `--tray-probe` 可测试托盘菜单、关闭窗口后重新打开和退出。Linux 使用 KSNI / D-Bus 后端，需要桌面环境提供 StatusNotifier host；WSLg 不保证有托盘承载端。

构建输出位置和并行数可以写在不进 git 的 `.cargo/config.toml`。不要把本机绝对路径放进共享配置；不要运行不带 `-p` 的 `cargo clean`。

## 持久化 CLI

先运行 `cargo build -p od-cli --locked`，再从构建目录运行 `od-cli`。以下命令里的地址和任务编号需替换为实际值：

```sh
od-cli add "https://example.test/file.zip" --dir downloads --queued
od-cli list
od-cli resume 1
od-cli info 1
od-cli pause 1
od-cli refresh 1 "https://example.test/renewed-file.zip" --paused
od-cli remove 1
od-cli restore 1
od-cli settings --max-parallel 3 --connections 8
od-cli shutdown
```

CLI 在需要时自动启动无窗口后台进程；多个命令共享同一数据库。`--data-dir <目录>` 可隔离数据和配置，`--no-start` 要求已有后台。回复为 JSON，来源地址去掉查询串和凭据。`pause` 和 `shutdown` 等待写盘收尾。`remove` 默认保留文件；`--delete-files` 才删除文件。

支持 IDM 写法：`od-cli /d URL /p downloads /f file.zip /a` 只添加暂停任务，`od-cli /s` 启动默认队列，`/n` 关闭成功输出。兼容参数不区分大小写；`--data-dir` 等全局选项放在它们之前。默认队列沿用并发上限，不启动回收站和已完成任务。

持久化 HTTP/HTTPS 任务默认使用自适应连接数，共享每主机与全局连接限额，并跨重启保存主机经验；`--connections` 可以固定连接数。`refresh` 更新暂停或失败任务的地址，新资源的长度与强校验值匹配后续传，不匹配时保留已有部分文件；`--paused` 只保存地址。下载支持文件互斥、空间检查和 `--allocation sparse|full`。

省略 `--name` 时，开始下载后按服务器 Content-Disposition、最终 URL 和 MIME 确定文件名并自动编号避开重名；`--name` 和已有断点的路径会保留。分类随最终文件名更新。

`add` 和单任务 `http` 支持 `--checksum md5:<hex>|sha1:<hex>|sha256:<hex>`。摘要匹配后才发布文件，不匹配时保留部分文件。持久化任务在完成及恢复时写入系统来源标记；Windows 已验证，macOS/Linux 实机待验证。

请求头可用 `add --headers-stdin` / `--headers-file` 输入 JSON 对象，或用 `headers <任务编号>` 更新暂停任务；`headers <任务编号> --clear` 清除。所有手工头值加密保存，完成、删除和跨源刷新后清理密钥，跨源重定向不携带这些值。

`login set <URL前缀> <用户名> --password-stdin|--password-file` 保存站点账号，`login list` / `login remove <编号>` 查看与删除。密码只存系统钥匙串；HTTP 已支持 Basic/Digest。Linux 需要 Secret Service 和 libdbus 开发库才能构建对应后端，Windows 原生读写和清理已验证。

`settings --proxy system|direct|<代理URL>` 设置默认代理，`add --proxy` 可以单独选择；HTTP、HTTPS、`socks5`（本地 DNS）及 `socks5h`（代理 DNS）可用。`proxy-login set <代理URL> <用户名> --password-stdin|--password-file` 保存独立代理账号，另有 list/remove；代理 URL 不接受内嵌密码。已有任务保持创建时的代理选择。系统静态配置和 PAC 等边界见 [认证与代理验证](docs/调研/P1认证与代理-2026-10-31.md)。

持久化 `add` 支持 HTTP/HTTPS/FTP/FTPS；`ftps:` 使用显式 AUTH TLS（默认端口 21）。FTP 有已知长度、REST 和服务器 SHA-256 HASH 或用户期望摘要时才能多连接/续传，否则单流下载；控制和数据都遵守代理选择。匿名和站点账号可用，隐式 990 模式尚未支持。完整范围见 [FTP/FTPS 验证](docs/调研/P1FTP与FTPS-2026-10-31.md)。完整 GUI 与浏览器接管属于后续阶段，CLI 的独立依赖检查清空了 P0 的全部停止维护公告例外。

## P0 验证入口

```sh
# Loopback fixture: three runs each, byte verification and JSON output.
cargo run -p od-cli --locked -- http-bench --mib 64 --rate-mib 4 --runs 3
# Generate extension folders without opening a browser or installing a host.
cargo run -p xtask --locked -- extension-probe
```

`od-cli http <URL> --out <文件> --connections 4` 是保留的单任务实验入口，不使用任务数据库，不覆盖已有完成文件；自适应连接数控制器尚未接入此入口。

`od-cli bt-bench <磁力或种子URL> --profile matrix --runs 3 --seconds 60` 显式启动网络基准，依次对照原始参数、Tracker 注入、peer 数、超时、请求窗口和完整 fast 配置。每轮轮换顺序，使用独立临时目录，最后输出各配置的均值。入站监听、UPnP 和 uTP 需分别通过 `--listen`、`--upnp`、`--utp` 显式选择。

构建 `od-app` 和 `od-nmhost` 后，运行 `python scripts/check-native-probe.py --bin-dir <可执行文件目录>`，可验证真实进程的 Native Messaging 往返、1 MiB 回复、同目录应用的无窗口启动及主机连接连续性。此脚本不打开界面，不安装或注册浏览器集成。

扩展的四语构建、权限和手工验证见 [extension/README.md](extension/README.md)。Node 只用于离线测试；Python 用于 vendor 来源核对与无窗口进程验证，均不是应用运行依赖。源码核对需要 registry 原版或显式 `--upstream` 路径，见 [vendor/README.md](vendor/README.md)。

## 开发边界

- 网络测试使用本地服务器和合成数据；公网 BT 基准需要显式运行，结果放在 `docs/调研/`。
- 后台引擎通过命令/事件与界面通信，界面不直接访问下载引擎和数据库。
- 界面文案使用 fluent，目标语言为简体中文、English、繁體中文、日本語。
- 不做 DRM 绕过，不收集遥测，不自动运行下载的文件；日志不得包含 Cookie、Authorization、密码和 URL 查询串。
- ffmpeg、yt-dlp 作为外部工具调用，不随程序链接分发。

贡献前请阅读 [CONTRIBUTING.md](CONTRIBUTING.md)。项目暂未发布，也尚未推送到计划中的 `oddlylabs/oddlydownloader`。

## 协议

项目采用 [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE)，由使用者任选其一。第三方依赖保留各自协议，通过 `cargo deny` 检查。未修改的 MPL 间接依赖按包和版本限定例外，见[第三方许可](docs/第三方许可.md)；P0 的维护状态公告例外和 uTP 安全修复见[依赖审计](docs/调研/P0依赖审计-2026-10-31.md)。
