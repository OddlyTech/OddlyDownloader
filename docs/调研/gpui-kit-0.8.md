# gpui-kit 0.8 调研

- 日期：2026-10-31
- 资料来源：本机 cargo 缓存里的源码（`gpui-kit-0.8.1`、`gpui-component-0.8.1`、`gpui-pre-0.3.10`、`gpui-pre-windows-0.3.10`），以及一个先行写的界面探索程序（`crates/gx-ui`，不属于 P0 的正式交付，没有纳入版本控制）。

## 版本关系

| crate | 版本 | 说明 |
|---|---|---|
| `gpui-kit` | 0.8.1 | 应用只依赖它，GPUI 和组件库都通过它引入 |
| `gpui-component` | 0.8.1 | 组件库，Apache-2.0，由 Longbridge 维护 |
| `gpui-base` | 0.8.1 | 根视图、主题等基础层 |
| `gpui-pre` | 0.3.10 | Zed 的 GPUI 快照（zed@08cbb88，对应 Zed 内部的 gpui 0.2.2） |
| `gpui-pre-windows`、`-macos`、`-linux`、`-wgpu` | 0.3.10 | 各平台后端，由 `gpui-pre-platform` 按目标平台选择 |

兄弟项目（怪剪辑、怪贴贴等）用的是 crates.io 上的 `gpui` 0.2.2。它和 `gpui-pre` 是两个不同的包，所以：

- 编译产物不能共享；
- 怪贴贴对 gpui 0.2.2 打的 Windows 补丁不能直接套用。

## 用法要点

- 启动流程：
  1. `gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(|cx| { … })` 创建应用并加载 Lucide 图标资源；
  2. 在回调里先调用 `gpui_kit::init(cx)`；
  3. 再调用 `gpui_kit::open_window(options, cx, |window, cx| cx.new(…))` 打开窗口，它会自动挂上 `Root`。
- 写 GPUI 代码时统一用 `gpui_kit::*`，不要直接依赖 `gpui` 包；`actions!` 宏也由 `gpui_kit` 提供。
- 后台任务：用 `cx.spawn(async move |this, cx| …)`。定时器用 `cx.background_executor().timer(d)`。

## 下载器用得上的组件

- **任务表** `DataTable` + `TableDelegate`。架构设计后来决定，迅雷式的任务行改用虚拟列表来画（见[架构设计](../架构设计.md) 10.1 节），`DataTable` 留给 Peers、Trackers 这类多列明细表。它支持：
  - 虚拟滚动；
  - 列可排序、拖动调宽、拖动换序、固定在左侧；
  - 行选择和单元格选择；
  - 行右键菜单；
  - 双击列边界自动适配列宽；
  - 可见行变化回调，可用来只刷新可见行。
- **其他组件**：
  - 布局与导航：侧栏 `sidebar`、树 `tree`、标签页 `tab`、标题栏 `title_bar`、状态栏 `status_bar`、工具栏 `toolbar`；
  - 菜单与弹层：右键/弹出菜单 `menu`、原生菜单 `native_menu`、对话框 `dialog`、侧滑面板 `sheet`、气泡 `popover`、通知 `notification`；
  - 表单与输入：设置页 `setting`（`Settings` / `SettingPage` / `SettingGroup`）、日期 `date_picker` / `calendar`、数字输入 `NumberInput`、开关 `switch`、滑块 `slider`；
  - 展示：进度条 `progress`、图表 `chart`。

## Windows 实测（只编译，未启动窗口）

| 项目 | 结果 |
|---|---|
| `cargo check`（冷缓存，含界面 crate） | 3 分 21 秒，通过 |
| `cargo clippy -D warnings` | 通过 |
| release 构建（thin LTO，codegen-units=1） | 8 分 42 秒；可执行文件 17.9 MB（探索代码用旧名 `guaixiazai.exe`） |
| 依赖中的 `rustix` 1.1.6 | 经 `smol` → `async-io` 引入；它的构建脚本仍用 stdin 管道探测编译器，在本机正常 |

在 16 GB 内存的开发机上，release 构建的内存压力很大，因此把并行编译数限制为 6（本机设置见 `.local/本机环境.md`）。

## 已知风险（P0 需要确认）

- **字体回退崩溃**：怪贴贴在 gpui 0.2.2 上遇到过启动时选字体崩溃。在 0.3.10 的源码里，`direct_write.rs` 的字体查找改成了失败时返回 `None`，不再 `unwrap`，看起来已经修好，但还需要实际启动窗口才能确认。
- **还没有实际打开过窗口**：Windows、WSLg、macOS 上都还没有验证过渲染、DPI 缩放、输入法、托盘共存和 1 万行表格的滚动。
- **跨平台构建**：Linux 后端走 `gpui-pre-wgpu`，需要 Vulkan 等系统库；macOS 只能在 CI 上编译。
