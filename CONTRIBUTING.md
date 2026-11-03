# 参与开发

先阅读 [AGENTS.md](AGENTS.md)、[文档索引](docs/README.md) 和[开发计划](docs/开发计划.md)。本机环境信息只放在不进 git 的 `.local/` 中。

## 提交范围

- 按当前阶段推进，把任务拆成可以单独验证的小项。P0 验证未完成时，不把探索工具描述为已发布的产品功能。
- 架构或行为发生变化时，先追加决策记录，再同步需求、架构和开发计划。调研记录保留历史，新的结果另写文件。
- 文档使用中文，代码、注释、提交信息使用英文。中英文 README 同步维护。界面文案放在四种语言的 fluent 资源中。
- 新增配置字段使用 `#[serde(default)]`，并测试旧配置的兼容性。
- 只引入符合项目许可证政策的依赖；引入后运行 `cargo deny`。

## 验证

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo deny --locked check advisories bans licenses sources
node --test extension/tests/*.test.js
python scripts/verify-vendor.py
```

HTTP、BT 和媒体自动化测试必须使用本地服务器或夹具，不依赖公网资源。性能基准不设置易受 CI 机器负载影响的时间断言；实测结果记录样本、参数、次数和局限。

持续开发时可用 `python scripts/validate-workspace.py --label <本次唯一标签> --audit --offline` 顺序运行最低检查及两套依赖审计；不加 `--offline` 时更新公告库。脚本逐项保存日志、退出码、耗时和源码摘要到 `.local/validation/`，不覆盖已有标签。如果验证期间源码改变，整轮不能记为通过。中断后先读取 `*-result.json` 并核对是否还有构建进程，再决定接续或重跑；最后把结果和下一步补到开发日志。

vendor 核对需要 registry 原版，或通过 `--upstream` 指定解压源码；见 [vendor 说明](vendor/README.md)。P0 的七条维护状态公告例外在 P1 前复审，不自动扩大到新公告；许可证例外也只适用于明确批准的包与版本。

GUI、托盘、输入法、浏览器权限弹窗由实机清单验收。操作共享电脑的 AI 必须先获得维护者安排的空闲时间；浏览器权限弹窗由维护者处理。浏览器集成优先使用临时 profile，未经明确同意不修改浏览器配置、注册表或系统设置。

## 交付说明

说明改了什么、实际运行过哪些验证，以及三平台、浏览器和真实网络中尚未覆盖的场景。不把编译通过等同于实机验证通过。

AI 只在维护者明确要求时提交；创建远端、推送和发布都需要维护者明确授权。仓库中不得包含真实用户数据、下载内容、Cookie 或凭据。
