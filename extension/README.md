# P0 浏览器连接探针

v0.1，2026-10-31。仅用于验证 Native Messaging，尚未实现下载接管、Cookie 传递、媒体嗅探或 P4 的中转进程。

## 构建与离线检查

在仓库根目录运行：

```sh
cargo build -p od-nmhost -p od-app --locked
cargo run -p xtask --locked -- extension-probe
cargo test -p od-nmhost -p xtask --locked
node --test extension/tests/*.test.js
```

产物位于 `dist/p0-extension/chromium` 和 `dist/p0-extension/firefox`。Rust `xtask` 把四语 Fluent 资源编译为静态文案并生成清单；没有 Node 构建依赖。Node 只用于离线协议和连接生命周期测试。开发基线为 Chromium 128+、Firefox 128+。

生成主机清单时显式传入实际构建出的 `od-nmhost` 路径和输出文件：

```text
cargo run -p xtask --locked -- native-manifest --browser chromium --host <od-nmhost 可执行文件> --out <清单输出路径>
cargo run -p xtask --locked -- native-manifest --browser firefox --host <od-nmhost 可执行文件> --out <清单输出路径>
```

命令只写文件，不注册、不安装、不打开浏览器。清单内的绝对路径来自命令参数，生成文件不进 git。`oddlydownloader` 必须与 `od-nmhost` 位于同一目录，才能运行无窗口启动探针。

## 身份与隔离

- 独立测试主机名：`com.oddlydownloader.p0_probe`。
- Chromium 测试 ID：`mkpoijlnbmcacnchegnndemlhpikabpc`。`probe-identity.json` 只有稳定 ID 所需的公钥，没有私钥。
- Firefox 测试 ID：`p0-probe@oddlydownloader.local`。
- 仅接受扩展自身 `probe.html` 的连接；Native Messaging 主机再次验证调用者与协议。
- 每个探针页面拥有独立主机连接；关闭页面即断开。后台重启不恢复原连接，最近结果保存在 `storage.session`。
- 不读取用户网页、Cookie、凭据或下载文件，不向公网发送数据，不遥测。

## 实机清单（尚待执行）

操作共享电脑前，先由维护者安排一段不用电脑的时间。浏览器权限弹窗由维护者处理。注册主机可能改变注册表或浏览器配置，需要维护者明确同意；使用临时 profile，结束后仅移除本次探针自己的注册项。Chrome/Edge 可用 chrome-devtools MCP 安装、重载和检查扩展。

1. Windows 下核对 Chrome/Edge/Firefox 对应的 `HKCU\Software\<厂商>\<浏览器>\NativeMessagingHosts\com.oddlydownloader.p0_probe`（Firefox 是 `HKCU\Software\Mozilla\NativeMessagingHosts\…`），默认值指向生成的 JSON。其他平台路径见[架构设计](../docs/架构设计.md#65-原生消息清单注册)。先核对路径存在与原值，避免覆盖已有配置；未经同意不写入。
2. 加载对应浏览器产物，确认 ID、语言、权限和无后台报错。点击工具栏图标才打开探针页，安装时不会自动打开。
3. 点击连接，再发送 Ping，记录协议版本、主机进程号及耗时。此步通过只证明探针往返。
4. 测试发送 0、1,024、1,048,576、16,776,960 字节的合成数据，记录实际结果。主机接收上限含 JSON 为 16 MiB，预留信封空间；这不测量 Chrome 的 64 MiB 或 Firefox 的 4 GiB 发送上限。
5. 回复总大小输入 1,048,576，确认收到恰好 1 MiB；输入 1,048,577，确认返回 `reply_too_large`，且连接仍可 Ping。输入 1，确认 `reply_too_small`。
6. 关闭后台 DevTools，点击「等待 45 秒后发送 Ping」。期间不进行任何其他操作。确认前后 `host_pid` 一致、仍能往返；后台 DevTools 会影响 worker 生命周期，不能开着它取这项结论。Firefox 检查的是 event page，不是 service worker。
7. 点击无窗口启动检查，确认 `ready: true`。该命令仅启动 `oddlydownloader --native-probe` 后退出，不验证 GUI、托盘、单实例或 P4 IPC。
8. 开两个探针页，关闭其中一个，另一个应仍可 Ping。终止测试主机后页面应提示断开；重连应生成新主机进程。
9. 重新加载扩展并重启临时浏览器，确认没有私有数据落盘、上次 `storage.session` 摘要已清空。记录浏览器版本、操作系统、失败条件与结果到 `docs/调研/` 新文件。

## 上游资料

- [Chrome Native Messaging](https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging)：原生字节序长度帧、主机回复 1 MiB、浏览器发送 64 MiB。
- [Chrome service worker 生命周期](https://developer.chrome.com/docs/extensions/develop/concepts/service-workers/lifecycle)：Chrome 105+ 的 `connectNative`；普通扩展端口和原生连接不能混为一谈。
- [Firefox background 清单](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/manifest.json/background)：Firefox 使用 MV3 event page，尚不支持 `background.service_worker`。
- [Firefox Native Messaging](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Native_messaging)：两参数调用者形式、主机回复 1 MiB。

权限、数据处理和商店资料见 [CHROMEWEBSTORE.md](CHROMEWEBSTORE.md)。
