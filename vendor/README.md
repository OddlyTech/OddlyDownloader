# 本地依赖补丁

v0.3，2026-10-31。

## librqbit-utp 0.7.0

- 上游：[ikatson/librqbit-utp](https://github.com/ikatson/librqbit-utp)，crate 发布源码对应提交 `c26f57b2debbe35ed0ace1ad419de529f7a5bf95`。
- 来源：registry 的 `librqbit-utp 0.7.0` 发布包；许可 Apache-2.0，原许可证保留在包内。
- 改动：仅将 `ringbuf` 从 `0.4.7` 升至 `0.5.2` 兼容版本范围，具体 diff 见 [patch](../patches/librqbit-utp-ringbuf.patch)。不修改 uTP 协议实现。
- 原因：[RUSTSEC-2026-0293](https://rustsec.org/advisories/RUSTSEC-2026-0293) 修复 `skip`/`clear` 中析构函数 panic 导致的重复释放。当前 uTP 缓冲元素是 `u8`，不具有会 panic 的析构函数；仍升级到已修复版本，避免依赖图保留该漏洞版本。
- 验证：由 `od-bt` 的 TCP/uTP 本地双会话测试验证实际使用路径，另运行 workspace clippy/test 和 `cargo deny`。实际通过状态见 P0 调研记录。
- 来源核对：`python scripts/verify-vendor.py` 与本机 registry 原版逐文件比对，确保只有两处依赖声明变化且保存的 patch 完全一致；缺少原版时加 `--fetch` 取回精确版本，或用 `--upstream` 指定解压源码。取回包的 SHA-256 固定为 `4f3bfdc73944bc76cab24d5690a98816770040a654c449edf5ff2b9ba22626aa`，与 crates.io 索引及原缓存一致；同时核对源码提交，不自动接受新版本。
- 移除条件：librqbit 可使用已升级 ringbuf 的 uTP 正式版本后，移除此补丁，重新跑回环测试。尚未向上游发送消息或 PR。

之前为减少 MPL 路径而做的 `rust-embed-impl` 临时补丁已撤回；MPL 许可按维护者批准的包和版本限定例外处理。

## suppaftp 12.2.1

- 上游：[veeso/suppaftp](https://github.com/veeso/suppaftp)，registry 包的源码对应提交 `18e0a88b0047dcffbf778c59ed5900b7e19251db`。原始 crate 的 SHA-256 为 `2b58fcf921745cca6f0127c9f822069947da8c6dbeff52e9004750bcc448171f`。
- 许可 MIT OR Apache-2.0。registry 包遗漏了声明的两个许可证文件，已从同一精确上游提交取回 [LICENSE-MIT](suppaftp/LICENSE-MIT) 与 [LICENSE-APACHE](suppaftp/LICENSE-APACHE)，核对脚本固定两者摘要。
- 改动：仅 Tokio 的控制/数据传输接口和 rustls 接口，五个已有文件和一个新增 socket 模块。允许已认证的 HTTP/HTTPS/SOCKS 隧道作为底层流，FTPS 可以在 HTTPS 代理 TLS 上再建立源站 TLS。协议状态机、应答边界和校验逻辑沿用上游；完整差异见 [补丁](../patches/suppaftp-tunnels.patch)。
- 兼容边界：原有 TcpStream 连接及被动回调入口仍可用；新增 TokioSocket 入口。rustls 包装的 InnerStream 类型改为 `TlsStream<TokioSocket>`，自定义后端默认拒绝不支持的外层隧道。其他项目不能把此本地包视作完全不变的上游 API。
- 核对：`python scripts/verify-ftp-vendor.py` 将 49 个文件逐一与 registry 原版比较，检查允许的文件清单、保存的补丁和两个许可证摘要；`--fetch` 仅在未缓存原版时取回并验证固定 archive。CI 已配置此检查，远端尚未运行。
- 验证：真实 FTP/FTPS 及代理组合由 `od-http` 和 CLI 的回环夹具覆盖，实际结果见开发日志；不能把接口编译通过代替隧道和证书验证。
- 移除条件：上游提供可承载代理隧道的同等接口时评估迁移并删除补丁，重跑控制/数据 TLS、代理、续传与依赖审计。未向上游发送消息或 PR。
