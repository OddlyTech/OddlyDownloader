# 补充的上游许可材料

v0.2，2026-11-03。

部分 registry 包未携带完整的原版权声明。这里按其精确上游提交或锁定 registry 归档保存原文；版本、来源和 SHA-256 记录在 [supplemental.json](supplemental.json)。构建脚本同时核对包名、版本、来源身份和文件摘要，不能把补充材料自动用于升级后的依赖。

- assert_cfg 0.1.0：上游 `LICENSE-ZLIB.md`。
- governor 0.10.4：仓库根目录 `LICENSE`，保留原 MIT 版权声明。
- lazy-regex-proc_macros 3.6.2：所属仓库根目录 `LICENSE`。
- librqbit 9.1.0 及同一提交的工作区子包：根目录 `LICENSE` 是带作者版权的 Apache 使用声明，按原样保存；打包时另附完整 Apache-2.0 文本。
- 桌面依赖再补 24 个包，包括 AccessKit、Fluent、GPUI、lyon、profiling、rust-i18n、taffy 与图像相关包；合计 38 个包，逐包来源见清单。
- `seahash`、`simd_helpers` 的原发布提交未附完整 MIT 文本，使用同一上游明确后补的文件，补充提交及时间差写在清单中。
- `mac 0.1.1` 无 VCS 元数据，核对锁定 `.crate` 的实际 SHA-256 及原 README 成员；保留作者和双许可声明，选择 Apache-2.0 并附完整条款。

其他依赖直接从此次构建实际用到的 registry 或 vendor 包收集许可证及 NOTICE。完整清单和对应源码说明在每个 CLI/桌面包中生成；此目录不代替 `cargo deny`，也不新增许可证例外。
